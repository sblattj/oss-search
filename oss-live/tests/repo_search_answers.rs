//! `oss_search_repos`: fewer-word retries, exact names first, one row per
//! project, and failed sources that say so. Every backend is one wiremock
//! server; all project names here are invented.

use oss_core::call_tool;
use oss_live::{LiveEngine, LiveEngineConfig};
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn search(server: &MockServer, args: Value) -> Value {
    search_with(LiveEngineConfig::all_at(server.uri()), args).await
}

async fn search_with(config: LiveEngineConfig, args: Value) -> Value {
    timed_search(config, args).await.0
}

/// The answer and how long the call took, engine construction not counted.
async fn timed_search(config: LiveEngineConfig, args: Value) -> (Value, std::time::Duration) {
    tokio::task::spawn_blocking(move || {
        let engine = LiveEngine::with_config(config);
        let started = std::time::Instant::now();
        let out = call_tool(&engine, "oss_search_repos", Some(args)).unwrap();
        (out, started.elapsed())
    })
    .await
    .unwrap()
}

fn ok(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

/// (name, description, repository link)
async fn npms(server: &MockServer, packages: &[(&str, &str)]) {
    let results: Vec<Value> = packages
        .iter()
        .map(|(name, repo)| {
            json!({
                "package": {
                    "name": name,
                    "description": format!("{name} package"),
                    "links": {
                        "npm": format!("https://www.npmjs.com/package/{name}"),
                        "repository": repo
                    },
                    "license": "MIT"
                },
                "score": { "final": 0.5 }
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/v2/search"))
        .respond_with(ok(json!({ "total": results.len(), "results": results })))
        .mount(server)
        .await;
}

async fn package(server: &MockServer, name: &str, dependents: u64, repo: &str) {
    let encoded = name.replace('/', "%2F");
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/registries/npmjs.org/packages/{encoded}")))
        .respond_with(ok(json!({
            "name": name,
            "dependent_packages_count": dependents,
            "repository_url": repo,
            "normalized_licenses": ["MIT"]
        })))
        .mount(server)
        .await;
}

async fn repo_meta(server: &MockServer, full_name: &str, stars: u64) {
    Mock::given(method("GET"))
        .and(path("/api/v1/repositories/lookup"))
        .and(query_param("url", format!("https://github.com/{full_name}")))
        .respond_with(ok(json!({
            "full_name": full_name,
            "stargazers_count": stars,
            "forks_count": 1,
            "pushed_at": "2999-01-01T00:00:00Z",
            "archived": false,
            "html_url": format!("https://github.com/{full_name}")
        })))
        .mount(server)
        .await;
}

fn gh_repo(full_name: &str, stars: u64, archived: bool) -> Value {
    json!({
        "full_name": full_name,
        "html_url": format!("https://github.com/{full_name}"),
        "description": "a repo",
        "language": "TypeScript",
        "stargazers_count": stars,
        "forks_count": 1,
        "pushed_at": "2999-01-01T00:00:00Z",
        "archived": archived,
        "license": { "spdx_id": "MIT" },
        "topics": []
    })
}

/// GitHub answers `q` with `items`; anything else gets an empty answer.
async fn github(server: &MockServer, q: &str, items: Vec<Value>) {
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .and(query_param("q", q))
        .respond_with(ok(json!({
            "total_count": items.len(), "incomplete_results": false, "items": items
        })))
        .with_priority(1)
        .mount(server)
        .await;
}

async fn github_otherwise_empty(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(ok(json!({
            "total_count": 0, "incomplete_results": false, "items": []
        })))
        .with_priority(100)
        .mount(server)
        .await;
}

/// The `q` of every GitHub repository search the engine sent, in order.
async fn github_queries(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/search/repositories")
        .map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "q")
                .map(|(_, v)| v.to_string())
                .unwrap()
        })
        .collect()
}

fn repos(out: &Value) -> Vec<String> {
    out["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["repo"].as_str().unwrap_or("").to_string())
        .collect()
}

// ------------------------------------------------------------ 1. fewer words

#[tokio::test]
async fn nothing_found_retries_with_fewer_words_and_says_which() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "zorblat parser", vec![gh_repo("acme/zorb.rs", 90, false)]).await;
    github_otherwise_empty(&server).await;

    let out = search(&server, json!({"query": "zorblat file format parser"})).await;

    assert_eq!(repos(&out), ["acme/zorb.rs"]);
    assert_eq!(out["fewer_words"]["used"], json!("zorblat parser"));
    assert!(
        out["fewer_words"]["note"].as_str().unwrap().contains("looser"),
        "{out}"
    );
    assert_eq!(out["partial"], json!(false));
    assert_eq!(
        github_queries(&server).await,
        ["zorblat file format parser", "zorblat parser"]
    );
}

#[tokio::test]
async fn retries_are_bounded_and_a_true_nothing_lists_what_was_tried() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github_otherwise_empty(&server).await;

    let out = search(
        &server,
        json!({"query": "zorblat agent for quux web testing with natural language"}),
    )
    .await;

    assert_eq!(repos(&out).len(), 0);
    assert_eq!(out["fewer_words"]["used"], Value::Null);
    assert_eq!(
        out["fewer_words"]["tried"],
        json!([
            "zorblat agent quux web testing natural language",
            "zorblat agent quux web",
            "zorblat agent"
        ])
    );
    assert_eq!(github_queries(&server).await.len(), 4, "one search plus three retries");
}

#[tokio::test]
async fn a_full_match_is_not_marked_as_looser() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "zorblat file parser", vec![gh_repo("acme/zorb", 9, false)]).await;
    github_otherwise_empty(&server).await;

    let out = search(&server, json!({"query": "zorblat file parser"})).await;

    assert_eq!(repos(&out), ["acme/zorb"]);
    assert!(out.get("fewer_words").is_none(), "{out}");
    assert_eq!(github_queries(&server).await.len(), 1);
}

#[tokio::test]
async fn a_failed_source_is_not_taken_for_nothing_found() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
        .mount(&server)
        .await;

    let out = search(&server, json!({"query": "zorblat file format parser"})).await;

    assert_eq!(github_queries(&server).await.len(), 1, "no retry into a rate limit");
    assert_eq!(out["partial"], json!(true));
    let text = out["incomplete"].as_str().expect("incomplete is spelled out");
    assert!(text.contains("github"), "{text}");
}

#[tokio::test]
async fn the_next_page_stays_on_the_words_that_found_something() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(
        &server,
        "zorblat parser",
        vec![gh_repo("acme/one", 90, false), gh_repo("acme/two", 10, false)],
    )
    .await;
    github_otherwise_empty(&server).await;

    let query = "zorblat file format parser";
    let first = search(&server, json!({"query": query, "limit": 1})).await;
    let cursor = first["next_cursor"].as_str().unwrap();
    let before = github_queries(&server).await.len();
    let second = search(&server, json!({"query": query, "limit": 1, "cursor": cursor})).await;

    assert_eq!(repos(&first), ["acme/one"]);
    assert_eq!(repos(&second), ["acme/two"]);
    assert_eq!(second["fewer_words"]["used"], json!("zorblat parser"));
    assert_eq!(github_queries(&server).await[before..], ["zorblat parser"]);
}

#[tokio::test]
async fn quoted_and_qualified_searches_are_never_loosened() {
    for query in ["\"zorblat file parser\"", "zorblat parser user:acme", "zorblat NOT parser"] {
        let server = MockServer::start().await;
        npms(&server, &[]).await;
        github_otherwise_empty(&server).await;
        let out = search(&server, json!({"query": query})).await;
        assert_eq!(github_queries(&server).await.len(), 1, "{query}");
        assert!(out.get("fewer_words").is_none(), "{query}");
    }
}

// ------------------------------------------------------------ 2. exact names

#[tokio::test]
async fn a_project_named_exactly_like_the_search_comes_first() {
    let server = MockServer::start().await;
    npms(&server, &[("zorblat-helpers", "https://github.com/bigco/mono")]).await;
    package(&server, "zorblat-helpers", 90_000, "https://github.com/bigco/mono").await;
    repo_meta(&server, "bigco/mono", 200_000).await;
    github(
        &server,
        "Zorblat",
        vec![gh_repo("acme/zorblat", 400, false), gh_repo("old/zorblat", 3, true)],
    )
    .await;

    let out = search(&server, json!({"query": "Zorblat"})).await;

    assert_eq!(
        repos(&out),
        ["acme/zorblat", "bigco/mono", "old/zorblat"],
        "the exact name wins, the archived namesake does not"
    );
    assert_eq!(out["results"][0]["name_match"], json!("exact"));
    assert!(out["results"][1].get("name_match").is_none());
}

#[tokio::test]
async fn a_scoped_package_name_is_found_and_first_even_when_npms_misses_it() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    package(&server, "@acme/zorblat", 5, "https://github.com/acme/zorb-mono").await;
    repo_meta(&server, "acme/zorb-mono", 40).await;
    github(&server, "acme/zorblat", vec![gh_repo("fan/zorblat-demo", 9_000, false)]).await;

    let out = search(&server, json!({"query": "@acme/zorblat"})).await;

    assert_eq!(repos(&out), ["acme/zorb-mono", "fan/zorblat-demo"]);
    assert_eq!(out["results"][0]["name_match"], json!("exact"));
    assert_eq!(
        github_queries(&server).await,
        ["acme/zorblat"],
        "GitHub rejects a leading @"
    );
    assert_eq!(out["partial"], json!(false));
}

#[tokio::test]
async fn a_scoped_package_with_that_base_name_beats_unrelated_projects() {
    let server = MockServer::start().await;
    npms(
        &server,
        &[
            ("quux", "https://github.com/bigco/quux-mono"),
            ("@acme/zorblat", "https://github.com/acme/zorb-mono"),
            ("@types/zorblat", "https://github.com/typed/definitely"),
        ],
    )
    .await;
    package(&server, "quux", 90_000, "https://github.com/bigco/quux-mono").await;
    package(&server, "@acme/zorblat", 50, "https://github.com/acme/zorb-mono").await;
    package(&server, "@types/zorblat", 9_000, "https://github.com/typed/definitely").await;
    repo_meta(&server, "bigco/quux-mono", 90_000).await;
    repo_meta(&server, "acme/zorb-mono", 40).await;
    repo_meta(&server, "typed/definitely", 50_000).await;
    github_otherwise_empty(&server).await;

    let out = search(&server, json!({"query": "zorblat"})).await;

    assert_eq!(repos(&out)[0], "acme/zorb-mono");
    assert_eq!(out["results"][0]["name_match"], json!("scoped"));
}

// ------------------------------------------------------------ 3. one row each

#[tokio::test]
async fn packages_of_one_repo_share_one_row() {
    let server = MockServer::start().await;
    npms(
        &server,
        &[
            ("zorb-a", "https://github.com/acme/mono"),
            ("zorb-b", "https://github.com/Acme/Mono/tree/main/packages/b"),
            ("zorb-c", "git+https://github.com/acme/mono.git"),
        ],
    )
    .await;
    package(&server, "zorb-a", 3, "https://github.com/acme/mono").await;
    package(&server, "zorb-b", 700, "https://github.com/Acme/Mono/tree/main/packages/b").await;
    package(&server, "zorb-c", 1, "git+https://github.com/acme/mono.git").await;
    repo_meta(&server, "acme/mono", 500).await;
    github(&server, "zorb kit", vec![gh_repo("Acme/mono", 500, false)]).await;

    let out = search(&server, json!({"query": "zorb kit", "response_format": "detailed"})).await;

    assert_eq!(repos(&out), ["acme/mono"]);
    assert_eq!(out["total"], json!(1));
    let row = &out["results"][0];
    assert_eq!(row["package"], json!("zorb-b"), "the most depended-on package leads");
    assert_eq!(row["other_packages"], json!(["zorb-a", "zorb-c"]));
    let lookups = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/api/v1/repositories/lookup")
        .count();
    assert_eq!(lookups, 1, "one repo is looked up once");
}

// ------------------------------------------------------------ 4. failures say so

#[tokio::test]
async fn every_enrichment_lookup_failing_marks_the_answer_incomplete() {
    let server = MockServer::start().await;
    npms(&server, &[("zorb-a", "https://github.com/acme/mono")]).await;
    github_otherwise_empty(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/registries/npmjs.org/packages/zorb-a"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&server)
        .await;

    let out = search(&server, json!({"query": "zorb"})).await;

    assert_eq!(out["partial"], json!(true));
    assert!(out["incomplete"].as_str().unwrap().contains("ecosyste.ms"));
}

#[tokio::test]
async fn a_failed_repo_lookup_is_not_swallowed() {
    let server = MockServer::start().await;
    npms(&server, &[("zorb-a", "https://github.com/acme/mono")]).await;
    package(&server, "zorb-a", 3, "https://github.com/acme/mono").await;
    github_otherwise_empty(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/repositories/lookup"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&server)
        .await;

    let out = search(&server, json!({"query": "zorb"})).await;

    assert_eq!(repos(&out), ["acme/mono"], "the row survives, named by its repo");
    assert_eq!(out["partial"], json!(true));
    assert!(out["incomplete"].as_str().unwrap().contains("ecosyste.ms"));
}

#[tokio::test]
async fn a_complete_answer_carries_no_incomplete_text() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "zorb", vec![gh_repo("acme/zorb", 9, false)]).await;
    let out = search(&server, json!({"query": "zorb"})).await;
    assert_eq!(out["partial"], json!(false));
    assert!(out.get("incomplete").is_none());
}

#[tokio::test]
async fn a_source_failing_during_a_retry_is_reported() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "zorblat file format parser", vec![]).await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .and(query_param("q", "zorblat parser"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
        .mount(&server)
        .await;

    let out = search(&server, json!({"query": "zorblat file format parser"})).await;

    assert_eq!(github_queries(&server).await.len(), 2, "the retry stops at the failure");
    assert_eq!(out["partial"], json!(true));
    assert!(out["incomplete"].as_str().unwrap().contains("github"));
    assert_eq!(out["fewer_words"]["tried"], json!(["zorblat parser"]));
}

#[tokio::test]
async fn the_total_time_limit_ends_the_call_and_says_so() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(
            ok(json!({"total_count": 0, "incomplete_results": false, "items": []}))
                .set_delay(std::time::Duration::from_secs(5)),
        )
        .mount(&server)
        .await;
    let mut config = LiveEngineConfig::all_at(server.uri());
    config.repo_search_deadline = std::time::Duration::from_millis(400);

    let (out, took) = timed_search(config, json!({"query": "zorblat file format parser"})).await;

    assert!(took < std::time::Duration::from_secs(4), "{took:?}");
    assert_eq!(out["partial"], json!(true));
    let text = out["incomplete"].as_str().unwrap();
    assert!(text.contains("github") && text.contains("limit"), "{text}");
}

#[tokio::test]
async fn a_cursor_from_another_query_is_refused() {
    let server = MockServer::start().await;
    let base = server.uri();
    let err = tokio::task::spawn_blocking(move || {
        let engine = LiveEngine::with_config(LiveEngineConfig::all_at(base));
        call_tool(
            &engine,
            "oss_search_repos",
            Some(json!({"query": "zorblat", "cursor": "off:1:words:2"})),
        )
        .unwrap_err()
    })
    .await
    .unwrap();
    assert_eq!(err.code(), "invalid_value");
}
