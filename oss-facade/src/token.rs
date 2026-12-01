//! Shared, refreshable GitHub token.
//!
//! A long-running server that reads `GITHUB_TOKEN` once keeps a dead token
//! after the credential is rotated, and every GitHub call then answers 401
//! until a restart. [`GithubToken`] holds the current token plus an optional
//! token command (`GITHUB_TOKEN_COMMAND`, e.g. `gh auth token`). The command
//! supplies the token on first use when none is set, and is re-run after a
//! 401 so the caller can retry once with the fresh token.
//!
//! Clones share state: one refresh fixes every client holding the source.
//! The token value never appears in `Debug` output, logs, or errors.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

/// Env var naming a shell command whose stdout is a GitHub token.
pub const GITHUB_TOKEN_COMMAND_ENV: &str = "GITHUB_TOKEN_COMMAND";
/// Wall-clock limit on one run of the token command.
pub const TOKEN_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// After a refresh that yields no new token, skip re-running the command for
/// this long, so a truly dead credential does not spawn a process per call.
pub const REFRESH_NEGATIVE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub struct GithubToken {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    current: Mutex<Option<String>>,
    command: Option<String>,
    /// Serializes command runs so concurrent 401s refresh once.
    refresh_lock: tokio::sync::Mutex<()>,
    /// When the last refresh failed to produce a new token.
    last_failed: Mutex<Option<Instant>>,
}

impl std::fmt::Debug for GithubToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubToken")
            .field("token_set", &self.peek().is_some())
            .field("command_set", &self.inner.command.is_some())
            .finish()
    }
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

impl GithubToken {
    /// A fixed token (or none) that never refreshes.
    pub fn fixed(token: Option<String>) -> Self {
        Self::new(token, None)
    }

    /// A token plus an optional command that re-reads it.
    pub fn new(token: Option<String>, command: Option<String>) -> Self {
        Self {
            inner: Arc::new(Inner {
                current: Mutex::new(non_empty(token)),
                command: non_empty(command),
                ..Default::default()
            }),
        }
    }

    /// `GITHUB_TOKEN` plus `GITHUB_TOKEN_COMMAND` from the environment.
    pub fn from_env() -> Self {
        Self::new(
            std::env::var("GITHUB_TOKEN").ok(),
            std::env::var(GITHUB_TOKEN_COMMAND_ENV).ok(),
        )
    }

    /// True when a token is set or a command can supply one.
    pub fn is_configured(&self) -> bool {
        self.peek().is_some() || self.inner.command.is_some()
    }

    /// The cached token, without running the command.
    pub fn peek(&self) -> Option<String> {
        self.inner
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The token to send now. With no cached token and a command set, runs
    /// the command first (subject to the negative cache).
    pub async fn get(&self) -> Option<String> {
        if let Some(t) = self.peek() {
            return Some(t);
        }
        if self.inner.command.is_some() {
            self.refresh(None).await;
        }
        self.peek()
    }

    /// Call after GitHub answered 401 to a request sent with `sent`. Returns
    /// true when a different token is now cached and the request is worth one
    /// retry: either another caller already refreshed, or the command produced
    /// a new token. Returns false with no command, on a negative-cache hit, or
    /// when the command fails or returns the same token.
    pub async fn refresh_after_unauthorized(&self, sent: Option<&str>) -> bool {
        self.refresh(sent).await
    }

    async fn refresh(&self, sent: Option<&str>) -> bool {
        let Some(command) = self.inner.command.clone() else {
            return false;
        };
        let _guard = self.inner.refresh_lock.lock().await;
        let now_cached = self.peek();
        if now_cached.is_some() && now_cached.as_deref() != sent {
            // Someone refreshed while we waited for the lock.
            return true;
        }
        if let Some(at) = *self
            .inner
            .last_failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            && at.elapsed() < REFRESH_NEGATIVE_TTL
        {
            return false;
        }
        let fresh = run_token_command(&command).await;
        match fresh {
            Some(tok) if Some(tok.as_str()) != sent => {
                *self.inner.current.lock().unwrap_or_else(|e| e.into_inner()) = Some(tok);
                *self
                    .inner
                    .last_failed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                true
            }
            _ => {
                *self
                    .inner
                    .last_failed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                false
            }
        }
    }
}

/// Run `sh -c <command>` with a timeout; trimmed stdout on exit 0, else None.
/// stderr is discarded and stdout is never logged.
async fn run_token_command(command: &str) -> Option<String> {
    let child = tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let out = tokio::time::timeout(TOKEN_COMMAND_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    non_empty(String::from_utf8(out.stdout).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fixed_token_never_refreshes() {
        let t = GithubToken::fixed(Some("a".into()));
        assert_eq!(t.get().await.as_deref(), Some("a"));
        assert!(!t.refresh_after_unauthorized(Some("a")).await);
        assert!(t.is_configured());
        assert!(!GithubToken::fixed(None).is_configured());
        assert!(!GithubToken::fixed(Some("  ".into())).is_configured());
    }

    #[tokio::test]
    async fn command_supplies_token_on_first_use() {
        let t = GithubToken::new(None, Some("printf 'fresh\\n'".into()));
        assert!(t.is_configured());
        assert_eq!(t.peek(), None);
        assert_eq!(t.get().await.as_deref(), Some("fresh"));
    }

    #[tokio::test]
    async fn refresh_swaps_in_new_token() {
        let t = GithubToken::new(Some("dead".into()), Some("echo fresh".into()));
        assert!(t.refresh_after_unauthorized(Some("dead")).await);
        assert_eq!(t.peek().as_deref(), Some("fresh"));
    }

    #[tokio::test]
    async fn same_token_from_command_means_no_retry_and_negative_cache() {
        let dir = std::env::temp_dir().join(format!("oss-tok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let counter = dir.join("runs");
        let _ = std::fs::remove_file(&counter);
        let cmd = format!("echo x >> '{}'; echo dead", counter.display());
        let t = GithubToken::new(Some("dead".into()), Some(cmd));
        assert!(!t.refresh_after_unauthorized(Some("dead")).await);
        assert!(!t.refresh_after_unauthorized(Some("dead")).await);
        let runs = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(runs, 1, "negative cache must suppress the second run");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failing_or_empty_command_yields_none() {
        assert!(
            GithubToken::new(None, Some("exit 3".into()))
                .get()
                .await
                .is_none()
        );
        assert!(
            GithubToken::new(None, Some("true".into()))
                .get()
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn another_callers_refresh_counts() {
        let t = GithubToken::new(Some("new".into()), Some("exit 1".into()));
        // We sent "old"; the cache already holds a different token.
        assert!(t.refresh_after_unauthorized(Some("old")).await);
    }

    #[test]
    fn debug_never_prints_the_token() {
        let t = GithubToken::fixed(Some("s3cr3t-value".into()));
        let d = format!("{t:?}");
        assert!(!d.contains("s3cr3t-value"), "{d}");
        assert!(d.contains("token_set: true"));
    }
}
