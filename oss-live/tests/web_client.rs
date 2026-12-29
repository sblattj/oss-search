//! Making a web client reads the system's certificates, which is slow. Alone in
//! its file: it counts what the whole process makes.

use std::sync::atomic::Ordering;

use oss_core::call_tool;
use oss_facade::CLIENTS_MADE;
use oss_live::{LiveEngine, LiveEngineConfig};
use serde_json::json;
use wiremock::matchers::{any, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

#[tokio::test(flavor = "multi_thread")]
async fn no_client_at_the_start_and_one_for_all_services() {
    let server = MockServer::start().await;
    let answer = |at: &'static str, body: serde_json::Value| {
        Mock::given(path_regex(at)).respond_with(ResponseTemplate::new(200).set_body_json(body)).mount(&server)
    };
    answer("^/api/v1/(hosts/.*|repositories/lookup)", json!({"full_name": "acme/tiny", "stargazers_count": 5})).await;
    // A hit without its line number: the file itself is asked for.
    let hit = json!({
        "name": "a.rs", "path": "src/a.rs", "sha": "1", "score": 1.0,
        "html_url": format!("https://github.com/acme/tiny/blob/{SHA}/src/a.rs"),
        "repository": {"full_name": "acme/tiny", "html_url": "https://github.com/acme/tiny"},
        "text_matches": [{"fragment": "fn tiny_parser() {}", "matches": [{"text": "tiny_parser", "indices": [3, 14]}]}]
    });
    answer("^/search/code", json!({"total_count": 1, "incomplete_results": false, "items": [hit]})).await;
    let search = format!("{}/query", server.uri());
    answer("^/v3/index.json", json!({"resources": [{"@id": search, "@type": "SearchQueryService"}]})).await;
    Mock::given(any()).respond_with(ResponseTemplate::new(404)).with_priority(9).mount(&server).await;
    let mut config = LiveEngineConfig::all_at(server.uri());
    config.package_search = true;
    let made = || CLIENTS_MADE.load(Ordering::Relaxed);
    tokio::task::spawn_blocking(move || {
        let engine = LiveEngine::with_config(config);
        assert_eq!(made(), 0, "at the start");
        for (tool, args) in [
            ("oss_search_repos", json!({"query": "tiny parser"})),
            ("oss_search_code", json!({"probes": ["tiny_parser"], "wait_seconds": 5})),
            ("oss_repo_profile", json!({"repo": "acme/tiny"})),
            ("oss_repo_tree", json!({"repo": "acme/tiny"})),
            ("oss_fetch_file", json!({"repo": "acme/tiny", "path": "README.md"})),
            ("oss_fetch_docs", json!({"repo": "acme/tiny"})),
        ] {
            // Whatever the answer is, the requests were sent.
            let _ = call_tool(&engine, tool, Some(args));
        }
        // crates.io has its own: it must not follow redirects.
        assert_eq!(made(), 2, "after a call of each tool");
    })
    .await
    .unwrap();
    let asked = server.received_requests().await.unwrap();
    let raw = format!("/acme/tiny/{SHA}/src/a.rs");
    for service in [
        "/search/repositories",          // GitHub
        "/repos/acme/tiny/contents/README.md",
        &raw,                            // files as plain text
        "/",                             // grep.app
        "/.api/search/stream",           // Sourcegraph
        "/v2/search",                    // npms
        "/api/v1/repositories/lookup",   // ecosyste.ms
        "/v3/systems/npm/packages/tiny", // deps.dev
        "/api/v1/search",                // PyPI
        "/query",                        // NuGet
        "/api/v1/crates",
    ] {
        assert!(asked.iter().any(|r| r.url.path() == service), "{service} was not asked");
    }
}
