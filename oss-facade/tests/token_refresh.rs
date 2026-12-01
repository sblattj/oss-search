//! A rotated GitHub token heals without a restart: on a 401 the client
//! re-runs the token command and retries once with the fresh token
//! (issue #10). Every GitHub path is covered: code search, repository
//! search, tree, and contents.

use base64::Engine as _;
use oss_facade::BackendClient;
use oss_facade::{
    Filters, GitHubSearchClient, GithubContentClient, GithubToken, RateLimiter, RepoSearchFilters,
    Status,
};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DEAD: &str = "dead-token-value";
const FRESH: &str = "fresh-token-value";

/// 401 for the dead token, `ok` for the fresh one, on one path.
async fn mount(server: &MockServer, p: &str, ok: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path(p))
        .and(header("Authorization", format!("Bearer {DEAD}").as_str()))
        .respond_with(ResponseTemplate::new(401))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(p))
        .and(header("Authorization", format!("Bearer {FRESH}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok))
        .mount(server)
        .await;
}

fn healing() -> GithubToken {
    GithubToken::new(Some(DEAD.into()), Some(format!("echo {FRESH}")))
}

fn stuck() -> GithubToken {
    // The command hands back the same dead token: no new credential exists.
    GithubToken::new(Some(DEAD.into()), Some(format!("echo {DEAD}")))
}

fn search(server: &MockServer, t: GithubToken) -> GitHubSearchClient {
    GitHubSearchClient::with_token_source(server.uri(), t, RateLimiter::uncapped())
}

fn content(server: &MockServer, t: GithubToken) -> GithubContentClient {
    GithubContentClient::with_token_source(server.uri(), t, RateLimiter::uncapped())
}

fn code_body() -> serde_json::Value {
    json!({"total_count": 1, "incomplete_results": false, "items": [
        {"path": "a.rs", "html_url": "https://github.com/o/r/blob/main/a.rs",
         "repository": {"full_name": "o/r"}, "score": 1.0, "text_matches": []}
    ]})
}

fn repo_body() -> serde_json::Value {
    json!({"total_count": 1, "incomplete_results": false, "items": [
        {"full_name": "o/r", "stargazers_count": 5}
    ]})
}

fn tree_body() -> serde_json::Value {
    json!({"sha": "abc", "truncated": false, "tree": [{"path": "a.rs", "type": "blob", "size": 3}]})
}

fn contents_body() -> serde_json::Value {
    json!({"path": "a.rs", "size": 3, "encoding": "base64",
           "content": base64::engine::general_purpose::STANDARD.encode("hi\n")})
}

#[tokio::test]
async fn code_search_recovers_after_token_rotation() {
    let server = MockServer::start().await;
    mount(&server, "/search/code", code_body()).await;
    let resp = search(&server, healing())
        .search_code("x", &Filters::default())
        .await
        .unwrap();
    assert_eq!(resp.status, Status::Ok, "{:?}", resp.status);
    assert_eq!(resp.hits.len(), 1);
}

#[tokio::test]
async fn repo_search_recovers_after_token_rotation() {
    let server = MockServer::start().await;
    mount(&server, "/search/repositories", repo_body()).await;
    let resp = search(&server, healing())
        .search_repos("x", &RepoSearchFilters::default())
        .await
        .unwrap();
    assert_eq!(resp.status, Status::Ok, "{:?}", resp.status);
    assert_eq!(resp.hits[0].full_name, "o/r");
}

#[tokio::test]
async fn tree_recovers_after_token_rotation() {
    let server = MockServer::start().await;
    mount(&server, "/repos/o/r/git/trees/HEAD", tree_body()).await;
    let tree = content(&server, healing())
        .tree("o", "r", "HEAD", true)
        .await
        .unwrap()
        .expect("tree");
    assert_eq!(tree.entries.len(), 1);
}

#[tokio::test]
async fn contents_recovers_after_token_rotation() {
    let server = MockServer::start().await;
    mount(&server, "/repos/o/r/contents/a.rs", contents_body()).await;
    let file = content(&server, healing())
        .file_contents("o", "r", "a.rs", None)
        .await
        .unwrap()
        .expect("file");
    assert_eq!(file.text, "hi\n");
}

#[tokio::test]
async fn token_command_alone_supplies_the_first_token() {
    let server = MockServer::start().await;
    mount(&server, "/repos/o/r/contents/a.rs", contents_body()).await;
    let t = GithubToken::new(None, Some(format!("echo {FRESH}")));
    let file = content(&server, t)
        .file_contents("o", "r", "a.rs", None)
        .await
        .unwrap();
    assert!(file.is_some());
}

#[tokio::test]
async fn one_refresh_serves_every_client_sharing_the_source() {
    let server = MockServer::start().await;
    mount(&server, "/search/code", code_body()).await;
    mount(&server, "/repos/o/r/contents/a.rs", contents_body()).await;
    let t = healing();
    let s = search(&server, t.clone());
    let c = content(&server, t.clone());
    assert_eq!(
        s.search_code("x", &Filters::default())
            .await
            .unwrap()
            .status,
        Status::Ok
    );
    assert_eq!(t.peek().as_deref(), Some(FRESH));
    assert!(
        c.file_contents("o", "r", "a.rs", None)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn same_token_from_command_reports_401_once_without_leaking() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/o/r/contents/a.rs"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1) // the stuck command yields no new token, so no retry
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    let t = stuck();
    let err = content(&server, t.clone())
        .file_contents("o", "r", "a.rs", None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("401"), "{err}");
    assert!(!err.contains(DEAD), "token leaked into error: {err}");
    let resp = search(&server, t)
        .search_repos("x", &RepoSearchFilters::default())
        .await
        .unwrap();
    assert!(
        matches!(resp.status, Status::Unavailable { .. }),
        "{:?}",
        resp.status
    );
    assert!(!format!("{:?}", resp.status).contains(DEAD));
}

#[tokio::test]
async fn fixed_token_keeps_old_behavior() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search/code"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    let resp = GitHubSearchClient::with_base(server.uri(), Some(DEAD.into()))
        .search_code("x", &Filters::default())
        .await
        .unwrap();
    assert!(matches!(resp.status, Status::Unavailable { .. }));
}
