//! GitHub REST contents/trees client for `oss_repo_tree` / `oss_fetch_file`.
//!
//! The contents family is not code search: it reads exact paths from an exact
//! repo/ref. GitHub budgets it generously (5000 requests/hour authenticated,
//! 60/hour anonymous), so the client reuses the same token-bucket pacer
//! pattern as code search but paced to the contents budget. A 404 is a typed
//! `Ok(None)` (repo/ref/path genuinely absent); transport and auth failures
//! are errors the caller can surface as a degraded backend status.

use base64::Engine as _;
use serde::Deserialize;

use crate::page_fetch::encode_path;
use crate::cooldown::{skipped_reason, Cooldown};
use crate::error::{FacadeError, Result};
use crate::http::{build_url, is_rate_limited, rate_limit_wait, Http, DEFAULT_TIMEOUT};
use crate::rate::RateLimiter;
use crate::token::GithubToken;

pub const GITHUB_CONTENT_RPH: u32 = 5000;
/// Pacer equivalent of [`GITHUB_CONTENT_RPH`]: 5000/hour ≈ 83/minute.
pub const GITHUB_CONTENT_RPM: u32 = 83;
/// Most files [`GithubContentClient::texts`] asks for in one request.
pub const TEXTS_PER_REQUEST: usize = 100;
/// A hundred files take 2 to 4 seconds.
const TEXTS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const MAX_TEXTS_BYTES: usize = 24 * 1024 * 1024;

#[derive(Clone)]
pub struct GithubContentClient {
    http: Http,
    base: String,
    token: GithubToken,
    limiter: RateLimiter,
    /// One bucket for every contents/trees request.
    cooldown: Cooldown,
    /// GraphQL has a quota of its own.
    texts_http: Http,
    texts_cooldown: Cooldown,
}

impl GithubContentClient {
    pub fn from_env() -> Self {
        Self::with_token_source(
            crate::github::GITHUB_API_BASE,
            GithubToken::from_env(),
            RateLimiter::new(GITHUB_CONTENT_RPM, std::time::Duration::from_secs(60)),
        )
    }

    pub fn with_base(base: impl Into<String>, token: Option<String>) -> Self {
        Self::with_base_and_limiter(base, token, RateLimiter::uncapped())
    }

    pub fn with_base_and_limiter(
        base: impl Into<String>,
        token: Option<String>,
        limiter: RateLimiter,
    ) -> Self {
        Self::with_token_source(base, GithubToken::fixed(token), limiter)
    }

    /// Construct over a shared, refreshable token source.
    pub fn with_token_source(
        base: impl Into<String>,
        token: GithubToken,
        limiter: RateLimiter,
    ) -> Self {
        Self {
            http: Http::with_timeout(DEFAULT_TIMEOUT),
            base: base.into(),
            token,
            limiter,
            cooldown: Cooldown::new(),
            texts_http: Http::with_timeout(TEXTS_TIMEOUT),
            texts_cooldown: Cooldown::new(),
        }
    }

    /// Sends its requests through a client that others use too.
    pub fn sharing(mut self, client: &crate::WebClient) -> Self {
        self.http = self.http.sharing(client);
        self.texts_http = self.texts_http.sharing(client);
        self
    }

    /// Whether requests carry a token.
    pub async fn has_token(&self) -> bool {
        self.token.get().await.is_some()
    }

    fn headers(token: Option<&str>) -> Vec<(&'static str, String)> {
        let mut headers: Vec<(&'static str, String)> = vec![
            ("Accept", "application/vnd.github+json".to_string()),
            ("X-GitHub-Api-Version", "2022-11-28".to_string()),
        ];
        if let Some(token) = token {
            headers.push(("Authorization", format!("Bearer {token}")));
        }
        headers
    }

    /// One paced GET. On a 401, refreshes the token source and, if that
    /// produced a different token, retries exactly once.
    async fn send(&self, url: &str) -> Result<reqwest::Response> {
        self.limiter.acquire().await;
        let sent = self.token.get().await;
        let resp = self.http.get_once(url, &Self::headers(sent.as_deref())).await?;
        if resp.status().as_u16() == 401
            && self.token.refresh_after_unauthorized(sent.as_deref()).await
        {
            self.limiter.acquire().await;
            let fresh = self.token.get().await;
            return self.http.get_once(url, &Self::headers(fresh.as_deref())).await;
        }
        Ok(resp)
    }

    /// Error for a call skipped because the contents bucket is cooling down.
    fn skipped(&self, what: &str) -> Option<FacadeError> {
        let rem = self.cooldown.remaining()?;
        Some(FacadeError::GitHub(format!(
            "{what} request rate limited: {}",
            skipped_reason("github contents", rem)
        )))
    }

    /// Recursively list a repo tree. `ref_or_sha` may be a branch, tag, or
    /// commit SHA ("HEAD" works). `Ok(None)` = repo or ref does not exist.
    pub async fn tree(
        &self,
        owner: &str,
        repo: &str,
        ref_or_sha: &str,
        recursive: bool,
    ) -> Result<Option<GhTree>> {
        let path = format!(
            "/repos/{owner}/{repo}/git/trees/{}",
            crate::http::encode_segment(ref_or_sha)
        );
        let params: Vec<(&str, String)> = if recursive {
            vec![("recursive", "1".to_string())]
        } else {
            Vec::new()
        };
        let url = build_url(&self.base, &path, &params)?;
        if let Some(e) = self.skipped("tree") {
            return Err(e);
        }
        let resp = self.send(&url).await?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(self.error_status(resp, "tree").await);
        }
        let parsed: RawTree = resp
            .json()
            .await
            .map_err(|e| FacadeError::Decode {
                backend: "github",
                detail: e.to_string(),
            })?;
        Ok(Some(GhTree {
            sha: parsed.sha.unwrap_or_default(),
            truncated: parsed.truncated.unwrap_or(false),
            entries: parsed
                .tree
                .into_iter()
                .filter_map(|e| {
                    let path = e.path?;
                    Some(GhTreeEntry {
                        path,
                        kind: e.kind.unwrap_or_else(|| "blob".into()),
                        size: e.size,
                    })
                })
                .collect(),
        }))
    }

    /// Read one file's contents (base64-decoded). `Ok(None)` = path absent
    /// at that ref. Files over 1 MB are rejected by this API; the error
    /// message says so and points at `download_url` (the raw endpoint).
    pub async fn file_contents(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        ref_: Option<&str>,
    ) -> Result<Option<GhFileContent>> {
        let api_path = format!("/repos/{owner}/{repo}/contents/{}", encode_path(path));
        let params: Vec<(&str, String)> = ref_
            .map(|r| vec![("ref", r.to_string())])
            .unwrap_or_default();
        self.contents(path, build_url(&self.base, &api_path, &params)?).await
    }

    /// Read many files at HEAD in one GraphQL request, in the order asked.
    /// An entry is `None` when the file is absent, binary or cut by GitHub.
    /// At most [`TEXTS_PER_REQUEST`] paths; GraphQL needs a token.
    pub async fn texts(&self, owner: &str, repo: &str, paths: &[&str]) -> Result<Vec<Option<String>>> {
        if let Some(rem) = self.texts_cooldown.remaining() {
            return Err(FacadeError::GitHub(skipped_reason("github graphql", rem)));
        }
        let Some(token) = self.token.get().await else {
            return Err(FacadeError::GitHub("reading many files at once needs a GitHub token".into()));
        };
        // Paths go in as variables, never into the query text.
        let paths = &paths[..paths.len().min(TEXTS_PER_REQUEST)];
        let mut variables = serde_json::json!({ "owner": owner, "repo": repo });
        let (mut declared, mut fields) = (String::new(), String::new());
        for (i, path) in paths.iter().enumerate() {
            variables[format!("p{i}")] = format!("HEAD:{path}").into();
            declared.push_str(&format!(",$p{i}:String!"));
            fields.push_str(&format!("f{i}:object(expression:$p{i}){{...on Blob{{text isTruncated}}}}"));
        }
        let query =
            format!("query($owner:String!,$repo:String!{declared}){{repository(owner:$owner,name:$repo){{{fields}}}}}");
        let body = serde_json::json!({ "query": query, "variables": variables });
        let url = format!("{}/graphql", self.base.trim_end_matches('/'));
        let mut resp = self.texts_http.post_json_once(&url, &body, &Self::headers(Some(&token))).await?;
        let status = resp.status();
        let wait = rate_limit_wait(resp.headers());
        if is_rate_limited(status, resp.headers()) {
            self.texts_cooldown.trip(wait);
        }
        if !status.is_success() {
            return Err(FacadeError::GitHub(format!("graphql: unexpected status {status}")));
        }
        let decode = |detail: String| FacadeError::Decode { backend: "github", detail };
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| decode(e.to_string()))? {
            if bytes.len() + chunk.len() > MAX_TEXTS_BYTES {
                return Err(decode(format!("graphql: more than {MAX_TEXTS_BYTES} bytes")));
            }
            bytes.extend_from_slice(&chunk);
        }
        let mut parsed: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| decode(e.to_string()))?;
        let found = parsed["data"]["repository"].take();
        if !found.is_object() {
            let error = &parsed["errors"][0];
            // A spent quota comes with status 200.
            if error["type"].as_str().is_some_and(|t| t.starts_with("RATE_LIMIT")) {
                self.texts_cooldown.trip(wait);
            }
            let why = error["message"].as_str().unwrap_or("no repository in the answer");
            return Err(FacadeError::GitHub(format!("graphql: {}", crate::error_snippet(why))));
        }
        let text = |i: usize| {
            let file = &found[format!("f{i}")];
            let whole = file["isTruncated"] == false;
            file["text"].as_str().filter(|_| whole).map(str::to_string)
        };
        Ok((0..paths.len()).map(text).collect())
    }

    /// Read the README GitHub shows for a repo, whatever its file name.
    /// `Ok(None)` = it has none.
    pub async fn readme(&self, owner: &str, repo: &str) -> Result<Option<GhFileContent>> {
        let api_path = format!("/repos/{owner}/{repo}/readme");
        self.contents("README", build_url(&self.base, &api_path, &[])?).await
    }

    /// One contents answer; `path` is used when the answer names none.
    async fn contents(&self, path: &str, url: String) -> Result<Option<GhFileContent>> {
        if let Some(e) = self.skipped("contents") {
            return Err(e);
        }
        let resp = self.send(&url).await?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(self.error_status(resp, "contents").await);
        }
        let parsed: RawContents = resp
            .json()
            .await
            .map_err(|e| FacadeError::Decode {
                backend: "github",
                detail: e.to_string(),
            })?;
        let content = match (&parsed.encoding, &parsed.content) {
            (Some(enc), Some(raw)) if enc.eq_ignore_ascii_case("base64") => {
                let cleaned: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
                base64::engine::general_purpose::STANDARD
                    .decode(cleaned.as_bytes())
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .map_err(|e| FacadeError::Decode {
                        backend: "github",
                        detail: format!("contents base64 decode failed: {e}"),
                    })?
            }
            // How a file of 1 to 100 MB is answered: its size and no text.
            (Some(enc), _) if enc.eq_ignore_ascii_case("none") => {
                return Err(too_large("contents"));
            }
            (_, Some(raw)) => raw.clone(),
            _ => String::new(),
        };
        Ok(Some(GhFileContent {
            path: parsed.path.unwrap_or_else(|| path.to_string()),
            html_url: parsed.html_url,
            size: parsed.size.unwrap_or(content.len() as u64),
            text: content,
            encoding: parsed.encoding,
        }))
    }

    async fn error_status(&self, resp: reqwest::Response, what: &str) -> FacadeError {
        let status = resp.status();
        let limited = is_rate_limited(status, resp.headers());
        let wait = rate_limit_wait(resp.headers());
        let body = resp.text().await.unwrap_or_default();
        let detail = crate::error_snippet(&body);
        if status.as_u16() == 401 {
            return FacadeError::GitHub(format!(
                "{what} request unauthorized (401): GITHUB_TOKEN is missing or invalid"
            ));
        }
        if status.as_u16() == 403 && body.contains("too_large") {
            return too_large(what);
        }
        if status.as_u16() == 403 || status.as_u16() == 429 {
            if limited {
                self.cooldown.trip(wait);
            }
            return FacadeError::GitHub(format!(
                "{what} request rate limited ({status}): contents budget is {GITHUB_CONTENT_RPH}/hour authenticated, 60/hour anonymous; back off"
            ));
        }
        FacadeError::GitHub(format!("unexpected status {status}: {detail}"))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GhTree {
    pub sha: String,
    pub truncated: bool,
    pub entries: Vec<GhTreeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhTreeEntry {
    pub path: String,
    pub kind: String,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhFileContent {
    pub path: String,
    pub html_url: Option<String>,
    pub size: u64,
    pub encoding: Option<String>,
    pub text: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawTree {
    sha: Option<String>,
    truncated: Option<bool>,
    tree: Vec<RawTreeEntry>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawTreeEntry {
    path: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    size: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawContents {
    path: Option<String>,
    html_url: Option<String>,
    size: Option<u64>,
    encoding: Option<String>,
    content: Option<String>,
}

fn too_large(what: &str) -> FacadeError {
    FacadeError::GitHub(format!(
        "{what} request rejected: file too large for the contents API (>1 MB); fetch via the raw download_url instead"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    #[tokio::test]
    async fn tree_parses_entries_and_truncation() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/trees/HEAD"))
            .and(query_param("recursive", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sha": "abc123",
                "truncated": true,
                "tree": [
                    { "path": "src", "mode": "040000", "type": "tree", "sha": "t1" },
                    { "path": "src/main.rs", "mode": "100644", "type": "blob", "size": 120, "sha": "b1" },
                    { "path": "README.md", "mode": "100644", "type": "blob", "size": 10, "sha": "b2" }
                ]
            })))
            .mount(&server)
            .await;
        let client = GithubContentClient::with_base(server.uri(), Some("tok".into()));
        let tree = client.tree("o", "r", "HEAD", true).await.unwrap().unwrap();
        assert!(tree.truncated);
        assert_eq!(tree.entries.len(), 3);
        assert_eq!(tree.entries[1].path, "src/main.rs");
        assert_eq!(tree.entries[0].kind, "tree");
        assert_eq!(tree.entries[1].kind, "blob");
        assert_eq!(tree.entries[1].size, Some(120));
    }

    #[tokio::test]
    async fn many_files_come_in_one_request() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"repository": {
                "f0": {"text": "one", "isTruncated": false},
                "f1": null,
                "f2": {"text": "cut", "isTruncated": true}
            }}})))
            .expect(1)
            .mount(&server)
            .await;
        let client = GithubContentClient::with_base(server.uri(), Some("tok".into()));
        let odd = "docs/a\"){evil}.md";
        let texts = client.texts("o", "r", &[odd, "docs/b.md", "docs/c.md"]).await.unwrap();
        assert_eq!(texts, [Some("one".to_string()), None, None]);
        let sent = &server.received_requests().await.unwrap()[0];
        let sent: serde_json::Value = sent.body_json().unwrap();
        assert!(!sent["query"].as_str().unwrap().contains("evil"), "a path never becomes query text");
        assert_eq!(sent["variables"]["p0"], format!("HEAD:{odd}"));
        // Without a token nothing is sent.
        assert!(GithubContentClient::with_base(server.uri(), None).texts("o", "r", &["a.md"]).await.is_err());
    }

    #[tokio::test]
    async fn a_spent_graphql_quota_is_not_asked_again() {
        let server = MockServer::start().await;
        let spent = json!({"errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded"}]});
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(spent))
            .expect(1)
            .mount(&server)
            .await;
        let client = GithubContentClient::with_base(server.uri(), Some("tok".into()));
        for _ in 0..2 {
            assert!(client.texts("o", "r", &["a.md"]).await.is_err());
        }
    }

    #[tokio::test]
    async fn tree_404_is_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/missing/git/trees/HEAD"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let client = GithubContentClient::with_base(server.uri(), None);
        assert!(client.tree("o", "missing", "HEAD", true).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn contents_decodes_base64_with_embedded_newlines() {
        let server = MockServer::start().await;
        let encoded = b64("fn main() {\n    println!(\"hi\");\n}\n");
        let pretty = encoded
            .as_bytes()
            .chunks(16)
            .map(|chunk| std::str::from_utf8(chunk).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        Mock::given(method("GET"))
            .and(path("/repos/o/r/contents/src/main.rs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "main.rs",
                "path": "src/main.rs",
                "size": encoded.len(),
                "encoding": "base64",
                "content": pretty,
                "html_url": "https://github.com/o/r/blob/main/src/main.rs"
            })))
            .mount(&server)
            .await;
        let client = GithubContentClient::with_base(server.uri(), None);
        let file = client
            .file_contents("o", "r", "src/main.rs", None)
            .await
            .unwrap()
            .unwrap();
        assert!(file.text.starts_with("fn main()"));
        assert_eq!(file.size, encoded.len() as u64);
        assert_eq!(
            file.html_url.as_deref(),
            Some("https://github.com/o/r/blob/main/src/main.rs")
        );
    }

    #[tokio::test]
    async fn contents_404_is_none_and_401_is_typed_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/contents/nope.rs"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/contents/secret.rs"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let client = GithubContentClient::with_base(server.uri(), None);
        assert!(client
            .file_contents("o", "r", "nope.rs", None)
            .await
            .unwrap()
            .is_none());
        let err = client
            .file_contents("o", "r", "secret.rs", None)
            .await
            .unwrap_err();
        assert!(matches!(err, FacadeError::GitHub(_)));
        assert!(err.to_string().contains("GITHUB_TOKEN"));
    }

    #[tokio::test]
    async fn a_file_answered_without_its_text_is_too_large_not_empty() {
        let server = MockServer::start().await;
        let body = serde_json::json!({"path": "big.md", "size": 3_000_000, "encoding": "none", "content": ""});
        Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_json(body)).mount(&server).await;
        let client = GithubContentClient::with_base(server.uri(), None);
        let err = client.file_contents("o", "r", "big.md", None).await.unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
    }

    #[tokio::test]
    async fn odd_file_names_reach_the_api_whole() {
        let server = MockServer::start().await;
        let client = GithubContentClient::with_base(server.uri(), None);
        let _ = client.file_contents("o", "r", "docs/c# 100%?.md", None).await;
        let asked = server.received_requests().await.unwrap();
        assert_eq!(asked[0].url.path(), "/repos/o/r/contents/docs/c%23%20100%25%3F.md");
        assert_eq!(asked[0].url.query().unwrap_or(""), "");
    }

    #[tokio::test]
    async fn too_large_403_names_the_raw_fallback() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/contents/big.bin"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_string(r#"{"message":"This file is too_large to display"}"#),
            )
            .mount(&server)
            .await;
        let client = GithubContentClient::with_base(server.uri(), None);
        let err = client
            .file_contents("o", "r", "big.bin", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("too large"));
        assert!(err.to_string().contains("download_url"));
    }

    #[tokio::test]
    async fn ref_is_passed_as_query_param() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/contents/lib.rs"))
            .and(query_param("ref", "v1.2.3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "path": "lib.rs", "size": 3, "encoding": "base64", "content": b64("abc")
            })))
            .mount(&server)
            .await;
        let client = GithubContentClient::with_base(server.uri(), None);
        let file = client
            .file_contents("o", "r", "lib.rs", Some("v1.2.3"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(file.text, "abc");
    }

    #[tokio::test]
    async fn rate_limited_contents_cools_down_and_skips_next_call() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/contents/a.txt"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
            .expect(1)
            .mount(&server)
            .await;
        let client = GithubContentClient::with_base(server.uri(), Some("tok".into()));
        let first = client.file_contents("o", "r", "a.txt", None).await.unwrap_err();
        assert!(first.to_string().contains("rate limited"), "{first}");
        let second = client.file_contents("o", "r", "a.txt", None).await.unwrap_err();
        assert!(second.to_string().contains("not called"), "{second}");
        // Same bucket covers trees too.
        let tree = client.tree("o", "r", "HEAD", true).await.unwrap_err();
        assert!(tree.to_string().contains("not called"), "{tree}");
    }

    #[tokio::test]
    async fn too_large_403_does_not_trip_contents_cooldown() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/contents/big.bin"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_string(r#"{"message":"This file is too_large to display"}"#),
            )
            .expect(2)
            .mount(&server)
            .await;
        let client = GithubContentClient::with_base(server.uri(), Some("tok".into()));
        for _ in 0..2 {
            let e = client.file_contents("o", "r", "big.bin", None).await.unwrap_err();
            assert!(e.to_string().contains("too large"), "{e}");
        }
    }
}
