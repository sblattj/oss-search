//! stdio for the server: rmcp's own line reader and writer, with a check on
//! each side of it.
//!
//! * A request rmcp would drop without a word (nested too deep to parse, say)
//!   or could only answer with a line over the size limit (a very long id) is
//!   answered here with an error.
//! * Errors that rmcp raises itself quote the caller's text. They get the same
//!   cleaning and shortening as ours.

use std::future::Future;
use std::pin::Pin;

use oss_core::{sanitize_str, shorten, SanitizeReport, MAX_REQUEST_ID};
use rmcp::model::{ErrorData, JsonRpcMessage, RequestId};
use rmcp::service::{RoleServer, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::Transport;
use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::mpsc;

/// Characters of an error message that is not our own.
const MESSAGE_CAP: usize = 500;

type Reply = TxJsonRpcMessage<RoleServer>;
type Sending = Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>;

pub struct GuardedStdio<W: AsyncWrite> {
    inner: AsyncRwTransport<RoleServer, DuplexStream, W>,
    refusals: mpsc::Receiver<Reply>,
    /// A refusal on its way out. `receive` can be cancelled at any await, so
    /// it is kept here until it is sent.
    sending: Option<Sending>,
}

impl<W: AsyncWrite + Send + Unpin + 'static> GuardedStdio<W> {
    /// Needs a running tokio runtime.
    pub fn new(read: impl AsyncRead + Send + Unpin + 'static, write: W) -> Self {
        let (to_rmcp, lines) = tokio::io::duplex(64 * 1024);
        let (refuse, refusals) = mpsc::channel(1);
        tokio::spawn(pass_lines(read, to_rmcp, refuse));
        Self { inner: AsyncRwTransport::new_server(lines, write), refusals, sending: None }
    }
}

/// Hands on every line rmcp can answer and refuses the others. Returning drops
/// `to_rmcp`, which rmcp reads as the end of the input; every refusal is in the
/// channel by then.
async fn pass_lines(
    read: impl AsyncRead + Unpin,
    mut to_rmcp: DuplexStream,
    refuse: mpsc::Sender<Reply>,
) {
    let mut read = BufReader::new(read);
    let mut line = Vec::new();
    while matches!(read.read_until(b'\n', &mut line).await, Ok(n) if n > 0) {
        let handed_on = match refusal(&line) {
            Some(reply) => refuse.send(reply).await.is_ok(),
            None => to_rmcp.write_all(&line).await.is_ok(),
        };
        if !handed_on {
            return;
        }
        line.clear();
    }
}

/// The two fields that say whether a line wants an answer. Skipping the rest
/// works at any depth, unlike parsing it.
#[derive(Deserialize)]
struct Head {
    id: Option<Value>,
    method: Option<IgnoredAny>,
}

/// The error for a request that would otherwise get no answer, or one over the
/// size limit. `None` for every other line.
fn refusal(line: &[u8]) -> Option<Reply> {
    let line = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line);
    let (id, problem) = match serde_json::from_slice::<Value>(line) {
        Ok(message) => {
            message.get("method")?;
            (message.get("id")?.clone(), None)
        }
        Err(e) => {
            // A list also reads as a `Head`, by position.
            if line.trim_ascii_start().first() != Some(&b'{') {
                return None;
            }
            let head: Head = serde_json::from_slice(line).ok()?;
            head.method?;
            (head.id?, Some(e.to_string()))
        }
    };
    if id.to_string().len() > MAX_REQUEST_ID {
        let text = format!("the request id is too long: at most {MAX_REQUEST_ID} bytes can be sent back");
        return Some(Reply::error(ErrorData::invalid_request(text, None), None));
    }
    let problem = problem?;
    let text = if problem.starts_with("recursion limit exceeded") {
        "the request is nested too deep: at most 127 lists and objects inside each other can be read. \
         No tool here needs more than a few levels; oss_guide explains them"
            .to_string()
    } else {
        format!("the request could not be read: {problem}")
    };
    let id: Option<RequestId> = serde_json::from_value(id).ok();
    Some(Reply::error(ErrorData::invalid_request(text, None), id))
}

fn clean(error: &mut ErrorData) {
    let text = sanitize_str(&error.message, &mut SanitizeReport::default());
    error.message = shorten(&text, MESSAGE_CAP).into();
}

impl<W: AsyncWrite + Send + Unpin + 'static> Transport<RoleServer> for GuardedStdio<W> {
    type Error = std::io::Error;

    fn send(&mut self, mut item: Reply) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        if let JsonRpcMessage::Error(error) = &mut item {
            clean(&mut error.error);
        }
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        loop {
            if let Some(sending) = &mut self.sending {
                let sent = sending.await;
                self.sending = None;
                sent.ok()?;
            }
            let refused = tokio::select! {
                biased;
                Some(reply) = self.refusals.recv() => reply,
                message = self.inner.receive() => match message {
                    Some(message) => return Some(message),
                    // The input ended, perhaps right after a refusal.
                    None => self.refusals.try_recv().ok()?,
                },
            };
            self.sending = Some(Box::pin(self.send(refused)));
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.inner.close().await
    }
}
