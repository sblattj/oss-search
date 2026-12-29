//! The text of a file named by a `github.com/.../blob/...` link, from the host
//! that serves files as plain text. No token, and no GitHub API request.

use std::time::Duration;

use crate::error::{FacadeError, Result};
use crate::http::{error_chain, Http};

pub const GITHUB_RAW_BASE: &str = "https://raw.githubusercontent.com";

/// GitHub code search has no files over 384 KB; other sources can name some.
const MAX_BYTES: usize = 2 * 1024 * 1024;

/// The host turns some requests away at once when it is busy (503 "max_conn
/// reached"); the next one mostly gets through.
const RETRY_PAUSES: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(300)];

#[derive(Clone)]
pub struct RawFileClient {
    http: Http,
    base: String,
}

impl RawFileClient {
    /// Sends its requests through a client that others use too.
    pub fn sharing(mut self, client: &crate::WebClient) -> Self {
        self.http = self.http.sharing(client);
        self
    }

    pub fn with_base(base: impl Into<String>, timeout: Duration) -> Self {
        Self { http: Http::with_timeout(timeout), base: base.into() }
    }

    /// Bytes that are not UTF-8 are replaced.
    pub async fn text(&self, blob_url: &str) -> Result<String> {
        let failed = |why: String| FacadeError::GitHub(format!("raw file: {why}"));
        let path = raw_path(blob_url).ok_or_else(|| failed(format!("not a file link: {blob_url}")))?;
        let url = format!("{}/{path}", self.base.trim_end_matches('/'));
        let mut resp = self.http.get_once(&url, &[]).await?;
        for pause in RETRY_PAUSES {
            if !resp.status().is_server_error() {
                break;
            }
            tokio::time::sleep(pause).await;
            resp = self.http.get_once(&url, &[]).await?;
        }
        if !resp.status().is_success() {
            return Err(failed(format!("status {}", resp.status())));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) =
            resp.chunk().await.map_err(|e| FacadeError::Transport(error_chain(&e)))?
        {
            if bytes.len() + chunk.len() > MAX_BYTES {
                return Err(failed(format!("over {MAX_BYTES} bytes")));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// `owner/name/<ref>/path`, escaped as in the link.
fn raw_path(blob_url: &str) -> Option<String> {
    let rest = blob_url.strip_prefix("https://github.com/")?.split(['#', '?']).next()?;
    let mut parts = rest.splitn(4, '/');
    let (owner, name, kind, file) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    (kind == "blob").then(|| format!("{owner}/{name}/{file}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn raw_path_of_file_links_only() {
        let link = "https://github.com/acme/blob/blob/0a1b/src/a%20b.rs#L3";
        assert_eq!(raw_path(link).as_deref(), Some("acme/blob/0a1b/src/a%20b.rs"));
        for link in ["https://github.com/acme/zorb", "https://example.com/a/b/blob/c/d", ""] {
            assert_eq!(raw_path(link), None, "{link}");
        }
    }

    #[tokio::test]
    async fn too_big_or_missing_is_an_error() {
        let server = MockServer::start().await;
        let big = "x".repeat(MAX_BYTES + 1);
        Mock::given(method("GET"))
            .and(path("/acme/zorb/main/big"))
            .respond_with(ResponseTemplate::new(200).set_body_string(big))
            .mount(&server)
            .await;
        let client = RawFileClient::with_base(server.uri(), Duration::from_secs(5));
        for file in ["big", "missing"] {
            let link = format!("https://github.com/acme/zorb/blob/main/{file}");
            assert!(client.text(&link).await.is_err(), "{file}");
        }
    }
}
