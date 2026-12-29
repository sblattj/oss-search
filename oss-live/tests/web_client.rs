//! Making a web client reads the system's certificates, which is slow. Alone in
//! its file: it counts what the whole process makes.

use std::sync::atomic::Ordering;

use oss_core::call_tool;
use oss_facade::CLIENTS_MADE;
use oss_live::{LiveEngine, LiveEngineConfig};
use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test(flavor = "multi_thread")]
async fn no_client_at_the_start_and_one_for_all_services() {
    let server = MockServer::start().await;
    Mock::given(any()).respond_with(ResponseTemplate::new(404)).mount(&server).await;
    let mut config = LiveEngineConfig::all_at(server.uri());
    // crates.io has its own: it must not follow redirects.
    config.package_search = false;
    let made = || CLIENTS_MADE.load(Ordering::Relaxed);
    tokio::task::spawn_blocking(move || {
        let engine = LiveEngine::with_config(config);
        assert_eq!(made(), 0, "at the start");
        for (tool, args) in [
            ("oss_search_repos", json!({"query": "tiny parser"})),
            ("oss_search_code", json!({"probes": ["tiny_parser"], "wait_seconds": 5})),
            ("oss_repo_profile", json!({"repo": "acme/tiny"})),
            ("oss_repo_tree", json!({"repo": "acme/tiny"})),
        ] {
            // Whatever the answer is, the requests were sent.
            let _ = call_tool(&engine, tool, Some(args));
        }
        assert_eq!(made(), 1, "after a call of each tool");
    })
    .await
    .unwrap();
    let asked = server.received_requests().await.unwrap();
    let services: std::collections::BTreeSet<&str> = asked.iter().map(|r| r.url.path()).collect();
    assert!(services.len() >= 4, "{services:?}");
}
