use std::time::Duration;

use serde::Deserialize;

use crate::error::{FacadeError, Result};
use crate::cooldown::{skipped_reason, Cooldown};
use crate::http::{
    build_url, error_chain, header_value, is_html, is_rate_limited, rate_limit_wait, Http,
};
use crate::types::{
    BackendResponse, Capabilities, Filters, Hit, Line, LineRange, Status,
};
use crate::BackendClient;

pub const GREP_APP_BASE: &str = "https://grep.app";
pub const MCP_GREP_APP_BASE: &str = "https://mcp.grep.app";

#[derive(Clone)]
pub struct GrepAppClient {
    http: Http,
    base: String,
    cooldown: Cooldown,
}

impl Default for GrepAppClient {
    fn default() -> Self {
        Self::new()
    }
}

impl GrepAppClient {
    pub fn new() -> Self {
        Self::with_base(GREP_APP_BASE)
    }

    pub fn with_base(base: impl Into<String>) -> Self {
        Self {
            http: Http::new(),
            base: base.into(),
            cooldown: Cooldown::new(),
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LegacySearchResponse {
    hits: LegacyHitsOuter,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LegacyHitsOuter {
    total: Option<u64>,
    hits: Vec<LegacyHit>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LegacyHit {
    content: LegacyContent,
    score: Option<f64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LegacyContent {
    snippet: Option<String>,
    repo: Option<String>,
    path: Option<String>,
    license: Option<String>,
    branch: Option<String>,
}

pub fn clean_snippet(raw: &str) -> String {
    raw.replace("<mark>", "")
        .replace("</mark>", "")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

#[async_trait::async_trait]
impl BackendClient for GrepAppClient {
    async fn search_code(&self, query: &str, filters: &Filters) -> Result<BackendResponse> {
        let start = tokio::time::Instant::now();
        if let Some(rem) = self.cooldown.remaining() {
            return Ok(BackendResponse::unavailable(
                skipped_reason("grep.app (legacy)", rem),
                start.elapsed(),
            ));
        }
        let from = filters.offset.unwrap_or(0).to_string();
        let params = [
            ("q", query.to_string()),
            (
                "regexp",
                if filters.regexp { "true" } else { "false" }.to_string(),
            ),
            ("from", from),
        ];
        let extras = [
            filters.language.as_ref().map(|v| ("filter[lang][0]", v.clone())),
            filters
                .repo
                .as_ref()
                .map(|v| ("filter[repo.name][0]", v.clone())),
            filters
                .path
                .as_ref()
                .map(|v| ("filter[path.case][0]", v.clone())),
        ];
        let mut all: Vec<(&str, String)> = params.to_vec();
        for (k, v) in extras.into_iter().flatten() {
            all.push((k, v));
        }
        let url = build_url(&self.base, "/api/search", &all)?;
        let resp = match self.http.get(&url, &[]).await {
            Ok(resp) => resp,
            Err(FacadeError::RateLimited { retry_after }) => {
                self.cooldown.trip(retry_after);
                return Ok(BackendResponse::unavailable(
                    format!(
                        "grep.app legacy endpoint rate limited or bot-challenged (429, retry_after={retry_after:?}); the endpoint is undocumented and gated by Vercel; prefer McpGrepAppClient at {MCP_GREP_APP_BASE}"
                    ),
                    start.elapsed(),
                ));
            }
            Err(e) => return Err(e),
        };
        if is_html(&resp) {
            return Ok(BackendResponse::unavailable(
                "grep.app legacy endpoint returned an HTML bot-challenge page; prefer McpGrepAppClient",
                start.elapsed(),
            ));
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(FacadeError::GrepApp(format!(
                "status {status}: {}",
                truncate(&body, 200)
            )));
        }
        let parsed: LegacySearchResponse = resp
            .json()
            .await
            .map_err(|e| FacadeError::Decode {
                backend: "grep.app",
                detail: e.to_string(),
            })?;
        let hits: Vec<Hit> = parsed
            .hits
            .hits
            .into_iter()
            .map(|h| Hit {
                repository: None,
                backend: "grep.app",
                repo: h.content.repo,
                path: h.content.path,
                url: None,
                line_ranges: Vec::new(),
                lines: Vec::new(),
                snippet: clean_snippet(h.content.snippet.as_deref().unwrap_or_default()),
                license: h.content.license,
                score: h.score,
            })
            .collect();
        let total = parsed.hits.total;
        let shown = u64::from(filters.offset.unwrap_or(0)) + hits.len() as u64;
        let has_more = total.is_some_and(|t| shown < t);
        Ok(BackendResponse {
            hits,
            total,
            has_more,
            partial: false,
            status: Status::Ok,
            warnings: Vec::new(),
            elapsed: start.elapsed(),
        })
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            name: "grep.app",
            regex: true,
            language_filter: true,
            repo_filter: true,
            org_filter: false,
            path_filter: true,
            max_results: None,
            rate_limit_per_minute: None,
            auth_required: false,
            line_numbers: false,
            notes: &[
                "undocumented legacy JSON endpoint; frequently gated by Vercel bot challenges (HTTP 429)",
                "corpus is ~1M popular GitHub repositories, default branch only",
                "McpGrepAppClient is the supported preferred path",
            ],
        }
    }
}

/// The streamable-HTTP MCP transport rejects POSTs (406) without both types.
fn mcp_accept() -> (&'static str, String) {
    ("accept", "application/json, text/event-stream".to_string())
}

#[derive(Clone)]
pub struct McpGrepAppClient {
    inner: std::sync::Arc<McpGrepAppInner>,
}

struct McpGrepAppInner {
    http: Http,
    base: String,
    /// `None` = not initialized; `Some(None)` = initialized, stateless server
    /// (the live endpoint issues no `mcp-session-id`); `Some(Some(id))` = session.
    session: tokio::sync::Mutex<Option<Option<String>>>,
    next_id: std::sync::atomic::AtomicU64,
    cooldown: Cooldown,
}

impl Default for McpGrepAppClient {
    fn default() -> Self {
        Self::new()
    }
}

impl McpGrepAppClient {
    pub fn new() -> Self {
        Self::with_base(MCP_GREP_APP_BASE)
    }

    pub fn with_base(base: impl Into<String>) -> Self {
        Self::on(base, Http::new())
    }

    /// Sends its requests through a client that others use too.
    pub fn sharing(base: impl Into<String>, client: &crate::WebClient) -> Self {
        Self::on(base, Http::new().sharing(client))
    }

    fn on(base: impl Into<String>, http: Http) -> Self {
        Self {
            inner: std::sync::Arc::new(McpGrepAppInner {
                http,
                base: base.into(),
                session: tokio::sync::Mutex::new(None),
                next_id: std::sync::atomic::AtomicU64::new(1),
                cooldown: Cooldown::new(),
            }),
        }
    }

    fn next_id(&self) -> u64 {
        self.inner
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    async fn ensure_session(&self, http: &Http) -> Result<()> {
        let mut guard = self.inner.session.lock().await;
        if guard.is_some() {
            return Ok(());
        }
        let endpoint = format!("{}/", self.inner.base.trim_end_matches('/'));
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": self.next_id(),
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "oss-facade", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        let resp = http.post_json(&endpoint, &body, &[mcp_accept()]).await?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(FacadeError::McpGrepApp(format!(
                "initialize failed with status {status}"
            )));
        }
        // The production endpoint is stateless and sends no session header;
        // a session id is optional and echoed back only when issued.
        let session_id = header_value(&resp, "mcp-session-id");
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        let mut notify_headers: Vec<(&'static str, String)> = vec![mcp_accept()];
        if let Some(sid) = session_id.clone() {
            notify_headers.push(("mcp-session-id", sid));
        }
        http.post_json(&endpoint, &notification, &notify_headers).await?;
        *guard = Some(session_id);
        Ok(())
    }

    async fn tools_call_search(
        &self,
        http: &Http,
        query: &str,
        filters: &Filters,
    ) -> std::result::Result<ToolsCallOutcome, FacadeError> {
        self.ensure_session(http).await?;
        let sid = self
            .inner
            .session
            .lock()
            .await
            .clone()
            .expect("session ensured above");
        let mut arguments = serde_json::json!({
            "query": query,
            "useRegexp": filters.regexp,
        });
        if let Some(language) = &filters.language {
            arguments["language"] = serde_json::json!([language]);
        }
        if let Some(repo) = &filters.repo {
            arguments["repo"] = serde_json::json!(repo);
        } else if let Some(owner) = filters.org.as_ref().or(filters.user.as_ref()) {
            arguments["repo"] = serde_json::json!(format!("{owner}/"));
        }
        if let Some(path) = &filters.path {
            arguments["path"] = serde_json::json!(path);
        }
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": self.next_id(),
            "method": "tools/call",
            "params": { "name": "searchGitHub", "arguments": arguments }
        });
        let endpoint = format!("{}/", self.inner.base.trim_end_matches('/'));
        let mut headers: Vec<(&'static str, String)> = vec![mcp_accept()];
        if let Some(sid) = sid {
            headers.push(("mcp-session-id", sid));
        }
        let resp = http.post_json_once(&endpoint, &body, &headers).await?;
        let status = resp.status();
        if status.as_u16() == 404 || status.as_u16() == 400 {
            return Ok(ToolsCallOutcome::SessionExpired);
        }
        if is_rate_limited(status, resp.headers()) {
            return Err(FacadeError::RateLimited {
                retry_after: rate_limit_wait(resp.headers()),
            });
        }
        if !status.is_success() {
            return Err(FacadeError::McpGrepApp(format!(
                "tools/call failed with status {status}"
            )));
        }
        let rpc = parse_rpc_response(resp).await?;
        if let Some(error) = rpc.error {
            return Err(FacadeError::McpGrepApp(format!(
                "json-rpc error {}: {}",
                error.code.unwrap_or_default(),
                error.message.unwrap_or_default()
            )));
        }
        let result = rpc.result.unwrap_or_default();
        if result.is_error.unwrap_or(false) {
            return Ok(ToolsCallOutcome::IsError(join_text(&result.content)));
        }
        Ok(ToolsCallOutcome::Text(join_text(&result.content)))
    }
}

enum ToolsCallOutcome {
    Text(String),
    IsError(String),
    SessionExpired,
}

fn join_text(content: &[RpcContent]) -> String {
    content
        .iter()
        .filter(|c| c.kind.as_deref().unwrap_or("text") == "text")
        .filter_map(|c| c.text.as_deref())
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RpcResponse {
    result: Option<RpcResult>,
    error: Option<RpcError>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RpcResult {
    content: Vec<RpcContent>,
    #[serde(rename = "isError")]
    is_error: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RpcContent {
    #[serde(rename = "type")]
    kind: Option<String>,
    text: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RpcError {
    code: Option<i64>,
    message: Option<String>,
}

async fn parse_rpc_response(resp: reqwest::Response) -> Result<RpcResponse> {
    let content_type = header_value(&resp, "content-type").unwrap_or_default();
    let text = resp
        .text()
        .await
        .map_err(|e| FacadeError::Transport(error_chain(&e)))?;
    if content_type.to_ascii_lowercase().contains("text/event-stream") {
        for line in text.lines() {
            if let Some(data) = line.strip_prefix("data:")
                && let Ok(parsed) = serde_json::from_str::<RpcResponse>(data.trim())
                && (parsed.result.is_some() || parsed.error.is_some())
            {
                return Ok(parsed);
            }
        }
        return Err(FacadeError::Decode {
            backend: "mcp grep.app",
            detail: "no json-rpc payload found in event-stream response".to_string(),
        });
    }
    serde_json::from_str(&text).map_err(|e| FacadeError::Decode {
        backend: "mcp grep.app",
        detail: e.to_string(),
    })
}

fn parse_github_blob_url(line: &str) -> Option<(String, String, String)> {
    let rest = line.trim().strip_prefix("https://github.com/")?;
    let mut segments = rest.trim_end_matches('/').split('/');
    let owner = segments.next()?;
    let repo = segments.next()?;
    if segments.next()? != "blob" {
        return None;
    }
    let branch = segments.next()?;
    let path = segments.collect::<Vec<_>>().join("/");
    Some((
        format!("{owner}/{repo}"),
        path.clone(),
        format!("https://github.com/{owner}/{repo}/blob/{branch}/{path}"),
    ))
}

/// `12│ code`, the number and what follows the separator.
fn parse_numbered_line(line: &str) -> Option<Line> {
    let line = line.trim_start();
    let (digits, rest) = line.split_at(line.find(|c: char| !c.is_ascii_digit())?);
    let text = rest.strip_prefix(['│', '|', ':', '\t', ' '])?;
    Some(Line { number: digits.parse().ok()?, text: text.to_string() })
}

/// Parse the block format the production endpoint returns:
/// `Repository:` / `Path:` / `URL:` / `License:` then `--- Snippet N (Line L) ---`
/// sections, one block per file.
fn parse_repository_blocks(text: &str) -> Vec<Hit> {
    fn finish(
        hits: &mut Vec<Hit>,
        repo: Option<String>,
        path: Option<String>,
        url: Option<String>,
        license: Option<String>,
        (snippet, lines): (String, Vec<Line>),
        range: Option<(u64, u64)>,
    ) {
        let (Some(repo), Some(path)) = (repo, path) else { return };
        hits.push(Hit {
            repository: None,
            backend: "mcp-grep-app",
            url: url.or_else(|| Some(format!("https://github.com/{repo}/blob/HEAD/{path}"))),
            repo: Some(repo),
            path: Some(path),
            line_ranges: range
                .map(|(start, end)| vec![LineRange { start, end }])
                .unwrap_or_default(),
            lines,
            snippet: snippet.trim().to_string(),
            license: license.filter(|l| !l.eq_ignore_ascii_case("unknown")),
            score: None,
        });
    }
    let mut hits = Vec::new();
    let (mut repo, mut path, mut url, mut license) = (None, None, None, None);
    let mut snippet = String::new();
    let mut lines: Vec<Line> = Vec::new();
    let mut range: Option<(u64, u64)> = None;
    let mut cur_start: Option<u64> = None;
    let mut cur_lines = 0u64;
    let close_snippet = |range: &mut Option<(u64, u64)>, start: &mut Option<u64>, n: &mut u64| {
        if let Some(st) = start.take() {
            let end = st + n.saturating_sub(1);
            *range = Some(match *range {
                Some((a, b)) => (a.min(st), b.max(end)),
                None => (st, end),
            });
        }
        *n = 0;
    };
    for line in text.lines() {
        if let Some(r) = line.strip_prefix("Repository: ") {
            close_snippet(&mut range, &mut cur_start, &mut cur_lines);
            finish(
                &mut hits,
                repo.take(),
                path.take(),
                url.take(),
                license.take(),
                (std::mem::take(&mut snippet), std::mem::take(&mut lines)),
                range.take(),
            );
            repo = Some(r.trim().to_string());
        } else if repo.is_some() && cur_start.is_none() && snippet.is_empty() && line.starts_with("Path: ") {
            path = Some(line["Path: ".len()..].trim().to_string());
        } else if repo.is_some() && cur_start.is_none() && snippet.is_empty() && line.starts_with("URL: ") {
            url = Some(line["URL: ".len()..].trim().to_string());
        } else if repo.is_some() && cur_start.is_none() && snippet.is_empty() && line.starts_with("License: ") {
            license = Some(line["License: ".len()..].trim().to_string());
        } else if let Some(rest) = line
            .strip_prefix("--- Snippet ")
            .and_then(|r| r.split("(Line ").nth(1))
        {
            close_snippet(&mut range, &mut cur_start, &mut cur_lines);
            cur_start = rest.trim_end_matches(" ---").trim_end_matches(')').trim().parse().ok();
        } else if let Some(first) = cur_start {
            lines.push(Line { number: first + cur_lines, text: line.to_string() });
            snippet.push_str(line);
            snippet.push('\n');
            cur_lines += 1;
        }
    }
    close_snippet(&mut range, &mut cur_start, &mut cur_lines);
    finish(&mut hits, repo, path, url, license, (snippet, lines), range);
    hits
}

/// Whether this is grep.app's "nothing matched" answer. Its first line must be
/// exactly that: any wording we do not know stays a failure.
fn found_nothing(text: &str) -> bool {
    text.lines().next().map(str::trim) == Some("No results found for your query.")
}

pub fn parse_hits_from_text(text: &str) -> (Vec<Hit>, usize) {
    if text.lines().any(|l| l.starts_with("Repository: ")) {
        return (parse_repository_blocks(text), 0);
    }
    struct Partial {
        repo: String,
        path: String,
        url: String,
        license: Option<String>,
        snippet: String,
        lines: Vec<Line>,
    }
    let mut hits: Vec<Hit> = Vec::new();
    let mut current: Option<Partial> = None;
    let mut unparsed = 0usize;
    let flush = |current: &mut Option<Partial>, hits: &mut Vec<Hit>| {
        if let Some(p) = current.take() {
            hits.push(Hit {
                repository: None,
                backend: "mcp-grep-app",
                repo: Some(p.repo),
                path: Some(p.path),
                url: Some(p.url),
                line_ranges: p
                    .lines
                    .iter()
                    .map(|l| l.number)
                    .min()
                    .zip(p.lines.iter().map(|l| l.number).max())
                    .map(|(start, end)| vec![LineRange { start, end }])
                    .unwrap_or_default(),
                lines: p.lines,
                snippet: p.snippet.trim().to_string(),
                license: p
                    .license
                    .filter(|l| !l.eq_ignore_ascii_case("unknown")),
                score: None,
            });
        }
    };
    for line in text.lines() {
        if let Some((repo, path, url)) = parse_github_blob_url(line) {
            flush(&mut current, &mut hits);
            current = Some(Partial {
                repo,
                path,
                url,
                license: None,
                snippet: String::new(),
                lines: Vec::new(),
            });
            continue;
        }
        if let Some(license) = line.trim().strip_prefix("License:") {
            if let Some(p) = current.as_mut() {
                p.license = Some(license.trim().to_string());
            } else {
                unparsed += 1;
            }
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        if let Some(p) = current.as_mut() {
            p.snippet.push_str(line);
            p.snippet.push('\n');
            if let Some(line) = parse_numbered_line(line) {
                p.lines.push(line);
            }
        } else {
            unparsed += 1;
        }
    }
    flush(&mut current, &mut hits);
    (hits, unparsed)
}

#[async_trait::async_trait]
impl BackendClient for McpGrepAppClient {
    async fn search_code(&self, query: &str, filters: &Filters) -> Result<BackendResponse> {
        let start = tokio::time::Instant::now();
        if let Some(rem) = self.inner.cooldown.remaining() {
            return Ok(BackendResponse::unavailable(
                skipped_reason("grep.app", rem),
                start.elapsed(),
            ));
        }
        let http = match filters.timeout {
            // Longer than ours, so that the limit is always told the same way.
            Some(limit) => self.inner.http.with_limit(limit + Duration::from_secs(1)),
            None => self.inner.http.clone(),
        };
        let attempt = async {
            match self.tools_call_search(&http, query, filters).await {
                Ok(ToolsCallOutcome::SessionExpired) => {
                    *self.inner.session.lock().await = None;
                    match self.tools_call_search(&http, query, filters).await {
                        Ok(ToolsCallOutcome::SessionExpired) => {
                            Err(FacadeError::McpGrepApp(
                                "session expired twice; server rejected re-initialization"
                                    .to_string(),
                            ))
                        }
                        other => other,
                    }
                }
                other => other,
            }
        };
        let attempt = match filters.timeout {
            None => attempt.await,
            Some(limit) => match tokio::time::timeout(limit, attempt).await {
                Ok(attempt) => attempt,
                Err(_) => return Ok(BackendResponse::too_slow(limit, false)),
            },
        };
        let outcome = match attempt {
            Ok(other) => other,
            Err(FacadeError::RateLimited { retry_after }) => {
                self.inner.cooldown.trip(retry_after);
                return Ok(BackendResponse::unavailable(
                    format!(
                        "mcp.grep.app rate limited (429, retry_after={retry_after:?})"
                    ),
                    start.elapsed(),
                ));
            }
            Err(e) => return Err(e),
        };
        match outcome {
            // Finding nothing is an answer. grep.app marks it `isError` when
            // the query has several words, and sends plain text otherwise.
            ToolsCallOutcome::IsError(text) | ToolsCallOutcome::Text(text)
                if found_nothing(&text) =>
            {
                Ok(BackendResponse {
                    hits: Vec::new(),
                    total: None,
                    has_more: false,
                    partial: false,
                    status: Status::Ok,
                    warnings: Vec::new(),
                    elapsed: start.elapsed(),
                })
            }
            ToolsCallOutcome::IsError(text) => Ok(BackendResponse::unavailable(
                format!(
                    "mcp.grep.app searchGitHub returned an error: {}",
                    truncate(&text, 300)
                ),
                start.elapsed(),
            )),
            ToolsCallOutcome::Text(text) => {
                let (hits, unparsed) = parse_hits_from_text(&text);
                let mut warnings = Vec::new();
                // Not the "nothing matched" answer, yet no hit in it: a shape
                // we do not know, never a silent "no results".
                if hits.is_empty() {
                    return Ok(BackendResponse {
                        status: Status::Degraded {
                            reason: format!(
                                "unrecognized mcp.grep.app response format: {unparsed} unparsed lines and no hits"
                            ),
                        },
                        warnings: vec![truncate(&text, 300)],
                        hits,
                        total: None,
                        has_more: false,
                        partial: false,
                        elapsed: start.elapsed(),
                    });
                }
                if unparsed > 0 {
                    warnings.push(format!(
                        "{unparsed} lines of the mcp.grep.app response could not be attributed to a hit"
                    ));
                }
                Ok(BackendResponse {
                    hits,
                    total: None,
                    has_more: false,
                    partial: false,
                    status: Status::Ok,
                    warnings,
                    elapsed: start.elapsed(),
                })
            }
            ToolsCallOutcome::SessionExpired => unreachable!("handled above"),
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            name: "mcp-grep-app",
            regex: true,
            language_filter: true,
            repo_filter: true,
            org_filter: false,
            path_filter: true,
            max_results: None,
            rate_limit_per_minute: None,
            auth_required: false,
            line_numbers: true,
            notes: &[
                "official supported grep.app interface; preferred over the legacy endpoint",
                "corpus is 1M+ pre-indexed repos plus on-demand indexing of any public repo",
                "default branch only",
            ],
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn unavailable_reason(resp: &BackendResponse) -> &str {
        match &resp.status {
            Status::Unavailable { reason } => reason.as_str(),
            other => panic!("expected unavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn mcp_429_trips_cooldown_and_sends_nothing_next_time() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "initialize"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": 1, "result": {}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "notifications/initialized"})))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "tools/call"})))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
            .expect(1)
            .mount(&server)
            .await;
        let client = McpGrepAppClient::with_base(server.uri());
        let first = client.search_code("x_y_z", &Filters::default()).await.unwrap();
        assert!(unavailable_reason(&first).contains("rate limited"));
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        // A clone shares the cooldown; nothing at all is sent.
        let second = client
            .clone()
            .search_code("x_y_z", &Filters::default())
            .await
            .unwrap();
        let reason = unavailable_reason(&second);
        assert!(reason.contains("not called"), "{reason}");
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn mcp_429_on_session_init_skips_everything_next_time() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
            .expect(1)
            .mount(&server)
            .await;
        let client = McpGrepAppClient::with_base(server.uri());
        let first = client.search_code("x_y_z", &Filters::default()).await.unwrap();
        assert!(unavailable_reason(&first).contains("rate limited"));
        let second = client.search_code("x_y_z", &Filters::default()).await.unwrap();
        assert!(unavailable_reason(&second).contains("not called"));
    }

    #[tokio::test]
    async fn legacy_429_trips_cooldown_and_skips_next_call() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/search"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
            .expect(1)
            .mount(&server)
            .await;
        let client = GrepAppClient::with_base(server.uri());
        let first = client.search_code("x_y_z", &Filters::default()).await.unwrap();
        assert!(unavailable_reason(&first).contains("rate limited"));
        let second = client.search_code("x_y_z", &Filters::default()).await.unwrap();
        let reason = unavailable_reason(&second);
        assert!(reason.contains("not called"), "{reason}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[test]
    fn cleans_snippet_markup() {
        assert_eq!(
            clean_snippet("a &lt;b&gt; <mark>useFetch</mark>(); &amp;&amp; &#39;q&#39;"),
            "a <b> useFetch(); && 'q'"
        );
    }

    #[test]
    fn parses_line_numbers() {
        let parse = |line| parse_numbered_line(line).map(|l| (l.number, l.text));
        assert_eq!(parse("  12│fn main() {"), Some((12, "fn main() {".to_string())));
        assert_eq!(parse("7:  let x = 1;"), Some((7, "  let x = 1;".to_string())));
        assert_eq!(parse("no digits here"), None);
        assert_eq!(parse("fn main() {}"), None);
    }

    #[test]
    fn parses_github_blob_urls() {
        let (repo, path, url) =
            parse_github_blob_url("https://github.com/o/r/blob/main/src/lib.rs").unwrap();
        assert_eq!(repo, "o/r");
        assert_eq!(path, "src/lib.rs");
        assert!(url.ends_with("src/lib.rs"));
        assert!(parse_github_blob_url("https://example.com/x").is_none());
        assert!(parse_github_blob_url("https://github.com/o/r/tree/main").is_none());
    }

    #[test]
    fn parses_mcp_text_into_hits() {
        let text = "unmatched preamble line\n\
                    https://github.com/owner/repo/blob/main/src/lib.rs\n\n\
                    10│fn main() {\n\
                    11│    useFetch();\n\
                    12│}\n\n\
                    License: MIT\n\n\
                    https://github.com/o2/r2/blob/main/a.rs\n\
                    3│pub fn x() {}\n\n\
                    License: Unknown\n";
        let (hits, unparsed) = parse_hits_from_text(text);
        assert_eq!(unparsed, 1);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].repo.as_deref(), Some("owner/repo"));
        assert_eq!(hits[0].path.as_deref(), Some("src/lib.rs"));
        assert_eq!(hits[0].license.as_deref(), Some("MIT"));
        assert_eq!(hits[0].line_ranges, vec![LineRange { start: 10, end: 12 }]);
        assert!(hits[0].snippet.contains("useFetch"));
        assert_eq!(hits[1].license, None);
    }

    #[tokio::test]
    async fn legacy_parses_hits_and_totals() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "hits": {
                    "total": 42,
                    "hits": [{
                        "content": {
                            "snippet": "let x = <mark>useFetch</mark>();",
                            "repo": "owner/repo",
                            "path": "src/main.rs",
                            "branch": "main",
                            "language": "Rust",
                            "license": "MIT"
                        },
                        "score": 1.23
                    }]
                }
            })))
            .mount(&server)
            .await;
        let client = GrepAppClient::with_base(server.uri());
        let resp = client
            .search_code("useFetch", &Filters::default())
            .await
            .unwrap();
        assert_eq!(resp.status, Status::Ok);
        assert_eq!(resp.total, Some(42));
        assert!(resp.has_more);
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(resp.hits[0].repo.as_deref(), Some("owner/repo"));
        assert_eq!(resp.hits[0].snippet, "let x = useFetch();");
        assert_eq!(resp.hits[0].license.as_deref(), Some("MIT"));
        assert_eq!(resp.hits[0].backend, "grep.app");
    }

    #[tokio::test]
    async fn legacy_429_is_unavailable_not_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/search"))
            .respond_with(ResponseTemplate::new(429).set_body_string("Vercel Security Checkpoint"))
            .mount(&server)
            .await;
        let client = GrepAppClient::with_base(server.uri());
        let resp = client
            .search_code("useFetch", &Filters::default())
            .await
            .unwrap();
        assert!(matches!(resp.status, Status::Unavailable { .. }));
        assert!(resp.hits.is_empty());
        if let Status::Unavailable { reason } = resp.status {
            assert!(reason.contains("bot-challenged") || reason.contains("rate limited"));
        }
    }

    #[tokio::test]
    async fn legacy_html_challenge_is_unavailable() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/search"))
            .respond_with(ResponseTemplate::new(403).set_body_raw(
                "<html>challenge</html>".to_owned().into_bytes(),
                "text/html",
            ))
            .mount(&server)
            .await;
        let client = GrepAppClient::with_base(server.uri());
        let resp = client
            .search_code("useFetch", &Filters::default())
            .await
            .unwrap();
        assert!(matches!(resp.status, Status::Unavailable { .. }));
    }

    #[tokio::test]
    async fn mcp_initializes_then_searches() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "tools/call"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": {
                    "content": [{
                        "type": "text",
                        "text": "https://github.com/owner/repo/blob/main/src/lib.rs\n\n10│fn main() {\n11│    useFetch();\n12│}\n\nLicense: Apache-2.0\n"
                    }],
                    "isError": false
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "notifications/initialized"})))
            .respond_with(ResponseTemplate::new(202))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "initialize"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("mcp-session-id", "sess-1")
                    .set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": { "protocolVersion": "2025-06-18", "capabilities": {} }
                    })),
            )
            .mount(&server)
            .await;
        let client = McpGrepAppClient::with_base(server.uri());
        let resp = client
            .search_code("useFetch", &Filters::default())
            .await
            .unwrap();
        assert_eq!(resp.status, Status::Ok);
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(resp.hits[0].repo.as_deref(), Some("owner/repo"));
        assert_eq!(resp.hits[0].license.as_deref(), Some("Apache-2.0"));
        assert_eq!(resp.hits[0].line_ranges, vec![LineRange { start: 10, end: 12 }]);
        assert_eq!(resp.hits[0].backend, "mcp-grep-app");
        let requests = server.received_requests().await.unwrap();
        let initialize = requests
            .iter()
            .any(|r| String::from_utf8_lossy(&r.body).contains("\"initialize\""));
        assert!(initialize);
        let tools_call = requests
            .iter()
            .any(|r| String::from_utf8_lossy(&r.body).contains("searchGitHub"));
        assert!(tools_call);
        let session_headers = requests
            .iter()
            .any(|r| r.headers.get("mcp-session-id").is_some());
        assert!(session_headers);
    }

    #[test]
    fn parses_production_repository_blocks() {
        let text = "Repository: flutter/flutter\nPath: a/b.mm\nURL: https://github.com/flutter/flutter/blob/master/a/b.mm\nLicense: BSD-3-Clause\n\nSnippets:\n--- Snippet 1 (Line 39) ---\n\nstruct S {\n  int x;\n\n--- Snippet 2 (Line 168) ---\nfoo();\nbar();\n\nRepository: o/r2\nPath: c.js\nURL: https://github.com/o/r2/blob/main/c.js\nLicense: Unknown\n\nSnippets:\n--- Snippet 1 (Line 3) ---\nuseState();\n";
        let (hits, unparsed) = parse_hits_from_text(text);
        assert_eq!(unparsed, 0);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].repo.as_deref(), Some("flutter/flutter"));
        assert_eq!(hits[0].path.as_deref(), Some("a/b.mm"));
        assert_eq!(hits[0].license.as_deref(), Some("BSD-3-Clause"));
        assert_eq!(hits[0].line_ranges[0].start, 39);
        assert!(hits[0].snippet.contains("foo();"));
        assert_eq!(hits[1].repo.as_deref(), Some("o/r2"));
        assert_eq!(hits[1].license, None);
        assert_eq!(hits[1].line_ranges[0].start, 3);
    }

    #[tokio::test]
    async fn mcp_tool_error_is_unavailable() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "tools/call"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": {
                    "content": [{ "type": "text", "text": "upstream search failed" }],
                    "isError": true
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "notifications/initialized"})))
            .respond_with(ResponseTemplate::new(202))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "initialize"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("mcp-session-id", "sess-2")
                    .set_body_json(json!({ "jsonrpc": "2.0", "id": 1, "result": {} })),
            )
            .mount(&server)
            .await;
        let client = McpGrepAppClient::with_base(server.uri());
        let resp = client.search_code("useFetch", &Filters::default()).await.unwrap();
        assert!(matches!(resp.status, Status::Unavailable { .. }));
        assert!(resp.hits.is_empty());
    }

    #[tokio::test]
    async fn mcp_stateless_server_without_session_header_works() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": "tools/call"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": 2,
                "result": { "content": [{ "type": "text", "text": "https://github.com/o/r/blob/main/a.rs\n\n1│x\n\nLicense: MIT\n" }], "isError": false }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "jsonrpc": "2.0", "id": 1, "result": {} })))
            .mount(&server)
            .await;
        let client = McpGrepAppClient::with_base(server.uri());
        let resp = client.search_code("x", &Filters::default()).await.unwrap();
        assert_eq!(resp.status, Status::Ok);
        assert_eq!(resp.hits.len(), 1);
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.headers.get("mcp-session-id").is_none()));
        assert!(requests.iter().all(|r| {
            r.headers
                .get("accept")
                .is_some_and(|v| v.to_str().unwrap_or("").contains("text/event-stream"))
        }));
    }
}
