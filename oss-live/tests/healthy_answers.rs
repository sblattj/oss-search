//! An answer says it is incomplete when a source failed, and only then.
//! Every backend is one wiremock server; no live network.

use std::sync::Arc;
use std::time::Duration;

use oss_core::{call_tool, SearchEngine};
use oss_live::hotset::BrokenIndexEngine;
use oss_live::{LiveEngine, LiveEngineConfig};
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// What grep.app answers for one word nobody uses (`isError: false`).
const GREP_NOTHING: &str = "No results found for your query.";
/// What it answers for several words nobody uses together (`isError: true`).
const GREP_NOTHING_WITH_ADVICE: &str = "No results found for your query.\n\nIMPORTANT: This tool searches for literal code patterns that would appear in files, not keywords or natural language queries. For example:\n- Instead of 'react hook state', search for 'useState('\n- Instead of 'error handling', search 'catch ('";

fn github_ok() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "total_count": 0, "incomplete_results": false, "items": []
    }))
}

fn grep_answer(text: &str, is_error: bool) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "jsonrpc": "2.0", "id": 2,
        "result": { "content": [{ "type": "text", "text": text }], "isError": is_error }
    }))
}

fn sourcegraph_answer(events: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(events.to_string())
}

fn sourcegraph_ok() -> ResponseTemplate {
    sourcegraph_answer("event: done\ndata: {}\n\n")
}

async fn code_search(github: ResponseTemplate, grep: ResponseTemplate, sourcegraph: ResponseTemplate) -> Value {
    code_search_with(github, grep, sourcegraph, None).await
}

async fn code_search_with(
    github: ResponseTemplate,
    grep: ResponseTemplate,
    sourcegraph: ResponseTemplate,
    broken_index: Option<&'static str>,
) -> Value {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/search/code")).respond_with(github).mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/.api/search/stream"))
        .respond_with(sourcegraph)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(grep)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "jsonrpc": "2.0", "id": 1, "result": {} })),
        )
        .with_priority(200)
        .mount(&server)
        .await;
    let base = server.uri();
    tokio::task::spawn_blocking(move || {
        let mut engine: Arc<dyn SearchEngine> =
            Arc::new(LiveEngine::with_config(LiveEngineConfig::all_at(base)));
        if let Some(reason) = broken_index {
            engine = Arc::new(BrokenIndexEngine::new(engine, reason));
        }
        call_tool(engine.as_ref(), "oss_search_code", Some(json!({"probes": ["zorbleflux"]}))).unwrap()
    })
    .await
    .unwrap()
}

fn statuses(out: &Value) -> Vec<(String, String)> {
    out["backend_status"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["backend"].as_str().unwrap().into(), s["status"].as_str().unwrap().into()))
        .collect()
}

fn assert_healthy(out: &Value) {
    assert_eq!(out["partial"], json!(false), "{out}");
    assert!(out.get("incomplete").is_none_or(Value::is_null), "{out}");
    let ok = |b: &str| (b.to_string(), "ok".to_string());
    assert_eq!(statuses(out), vec![ok("github"), ok("grep.app"), ok("sourcegraph")], "{out}");
}

#[tokio::test]
async fn no_local_index_is_not_a_failed_source() {
    let one_hit = grep_answer("https://github.com/o/r/blob/main/a.rs\n\n1\u{2502}zorbleflux\n\nLicense: MIT\n", false);
    assert_healthy(&code_search(github_ok(), one_hit, sourcegraph_ok()).await);
}

#[tokio::test]
async fn a_broken_local_index_is_named_and_nothing_else_is() {
    let out = code_search_with(
        github_ok(),
        grep_answer(GREP_NOTHING, false),
        sourcegraph_ok(),
        Some("parse manifest.json: expected value"),
    )
    .await;
    assert_eq!(out["partial"], json!(true), "{out}");
    let text = out["incomplete"].as_str().unwrap();
    assert!(text.contains("local_index (the index exists but could not be read: parse manifest.json"), "{text}");
    for healthy in ["github", "grep.app", "sourcegraph"] {
        assert!(!text.contains(healthy), "{healthy} did not fail: {text}");
    }
}

#[tokio::test]
async fn grep_app_finding_nothing_is_not_a_failed_source() {
    assert_healthy(&code_search(github_ok(), grep_answer(GREP_NOTHING, false), sourcegraph_ok()).await);
    assert_healthy(
        &code_search(github_ok(), grep_answer(GREP_NOTHING_WITH_ADVICE, true), sourcegraph_ok()).await,
    );
}

#[tokio::test]
async fn grep_app_failing_is_still_a_failed_source() {
    // Wording we have never seen counts as a failure, however close it is.
    for (text, is_error) in [
        ("upstream search failed", true),
        ("upstream search failed", false),
        ("No results found: the index is being rebuilt", true),
        ("No results found: the index is being rebuilt", false),
        ("Search timed out.\nNo results found for your query.", true),
        ("{\"hits\":[]}", false),
        ("Repository: (none)", false),
        ("", false),
    ] {
        let out = code_search(github_ok(), grep_answer(text, is_error), sourcegraph_ok()).await;
        assert_eq!(out["partial"], json!(true), "{text}: {out}");
        assert!(out["incomplete"].as_str().unwrap().contains("grep.app"), "{text}: {out}");
    }
}

#[tokio::test]
async fn a_failed_github_code_search_is_named_and_nothing_else_is() {
    let refused = |code: u16, message: &str| {
        ResponseTemplate::new(code).set_body_json(json!({ "message": message }))
    };
    for (why, answer) in [
        ("401", refused(401, "Requires authentication")),
        ("403", refused(403, "Resource not accessible")),
        ("timeout", github_ok().set_delay(Duration::from_secs(60))),
    ] {
        let out = code_search(answer, grep_answer(GREP_NOTHING, false), sourcegraph_ok()).await;
        assert_eq!(out["partial"], json!(true), "{why}: {out}");
        let text = out["incomplete"].as_str().unwrap_or_else(|| panic!("{why}: no sentence: {out}"));
        assert!(text.contains("github ("), "{why}: {text}");
        for healthy in ["local_index", "grep.app", "sourcegraph"] {
            assert!(!text.contains(healthy), "{why}: {healthy} did not fail: {text}");
        }
    }
}

#[tokio::test]
async fn sourcegraph_searching_without_some_of_its_backends_is_said() {
    let progress = |skipped: Value| {
        format!(
            "event: progress\ndata: {}\n\nevent: done\ndata: {{}}\n\n",
            json!({ "done": true, "skipped": skipped })
        )
    };
    let always_there = json!({ "reason": "repository-fork", "title": "282 forked", "severity": "info" });

    let out = code_search(
        github_ok(),
        grep_answer(GREP_NOTHING, false),
        sourcegraph_answer(&progress(json!([always_there]))),
    )
    .await;
    assert_healthy(&out);

    for (reason, title) in [("backend-missing", "1 backend unavailable"), ("shard-timeout", "2 timed out")] {
        let missing = json!({ "reason": reason, "title": title, "severity": "warn" });
        let out = code_search(
            github_ok(),
            grep_answer(GREP_NOTHING, false),
            sourcegraph_answer(&progress(json!([always_there, missing]))),
        )
        .await;
        assert_eq!(out["partial"], json!(true), "{out}");
        let text = out["incomplete"].as_str().unwrap();
        assert!(text.contains("sourcegraph") && text.contains(title), "{text}");
    }
}

/// ecosyste.ms knows the repo but lists no README for it.
async fn docs_of_repo_without_listed_readme(readme: ResponseTemplate) -> Value {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/repositories/lookup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "full_name": "acme/undoc", "metadata": { "files": {} }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/undoc/readme"))
        .respond_with(readme)
        .mount(&server)
        .await;
    let base = server.uri();
    tokio::task::spawn_blocking(move || {
        let engine = LiveEngine::with_config(LiveEngineConfig::all_at(base));
        let args = json!({"repo": "acme/undoc", "pattern": "install"});
        call_tool(&engine, "oss_fetch_docs", Some(args)).unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_repo_without_a_readme_is_not_a_failed_source() {
    let out = docs_of_repo_without_listed_readme(ResponseTemplate::new(404)).await;
    assert_eq!(out["results"], json!([]));
    assert_eq!(out["partial"], json!(false), "{out}");
    assert!(out.get("incomplete").is_none_or(Value::is_null), "{out}");
    assert!(out["backend_status"].to_string().contains("no README"), "{out}");
}

#[tokio::test]
async fn a_readme_the_listing_misses_is_found_whatever_its_name() {
    let out = docs_of_repo_without_listed_readme(ResponseTemplate::new(200).set_body_json(json!({
        "path": "docs/README.rst", "size": 11, "content": "install it\n"
    })))
    .await;
    assert_eq!(out["partial"], json!(false), "{out}");
    assert_eq!(out["results"][0]["page"], json!("docs/README.rst"), "{out}");
}

#[tokio::test]
async fn failing_to_look_for_a_readme_is_a_failed_source() {
    let out = docs_of_repo_without_listed_readme(ResponseTemplate::new(500)).await;
    assert_eq!(out["partial"], json!(true), "{out}");
    assert!(out["incomplete"].as_str().unwrap().contains("github-contents"), "{out}");
}

async fn profile(deps_dev: ResponseTemplate, package: ResponseTemplate) -> Value {
    let server = MockServer::start().await;
    let mount = |at: &'static str, answer: ResponseTemplate| {
        Mock::given(method("GET")).and(path_regex(at)).respond_with(answer).mount(&server)
    };
    mount("repositories/lookup$", ResponseTemplate::new(200).set_body_json(json!({"full_name": "acme/lib"}))).await;
    mount("^/v3/", deps_dev).await;
    mount("registries/npmjs.org/packages/", package).await;
    let base = server.uri();
    tokio::task::spawn_blocking(move || {
        let engine = LiveEngine::with_config(LiveEngineConfig::all_at(base));
        let args = json!({"repo": "acme/lib", "deep_docs": true});
        call_tool(&engine, "oss_repo_profile", Some(args)).unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_profile_says_which_source_failed() {
    let absent = || ResponseTemplate::new(404);
    let down = || ResponseTemplate::new(500);

    let out = profile(absent(), absent()).await;
    assert_eq!(out["partial"], json!(false), "no package is not a failure: {out}");

    let out = profile(down(), absent()).await;
    assert!(out["incomplete"].as_str().is_some_and(|t| t.contains("deps.dev (")), "{out}");

    let out = profile(absent(), down()).await;
    assert!(out["incomplete"].as_str().is_some_and(|t| t.contains("ecosyste.ms (package lookup failed")), "{out}");
}
