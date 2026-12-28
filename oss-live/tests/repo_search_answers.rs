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

/// The `q` of every GitHub repository search the engine sent, in order,
/// without the one extra look-up (see `known_projects.rs`).
async fn github_queries(server: &MockServer) -> Vec<String> {
    let mut sent = all_github_queries(server).await;
    sent.retain(|q| !q.contains(" in:readme"));
    sent
}

async fn all_github_queries(server: &MockServer) -> Vec<String> {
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
            "zorblat quux testing natural",
            "zorblat quux"
        ])
    );
    assert_eq!(github_queries(&server).await.len(), 4, "one search plus three retries");
}

/// A repository hit with its own words.
fn told_repo(full_name: &str, stars: u64, description: &str, topics: &[&str]) -> Value {
    let mut hit = gh_repo(full_name, stars, false);
    hit["description"] = json!(description);
    hit["topics"] = json!(topics);
    hit
}

#[tokio::test]
async fn a_shorter_search_keeps_the_telling_words_and_uses_the_language() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "docx run", vec![gh_repo("acme/file-manager", 3000, false)]).await;
    github(&server, "docx properties language:Rust", vec![gh_repo("acme/docx-kit", 90, false)]).await;
    github_otherwise_empty(&server).await;

    let out = search(&server, json!({"query": "docx run properties rust"})).await;

    assert_eq!(repos(&out), ["acme/docx-kit"], "{out}");
    assert_eq!(out["fewer_words"]["used"], json!("docx properties language:Rust"));
    let asked = |name: &str| out["backend_status"].as_array().unwrap().iter().any(|s| s["backend"] == name);
    assert!(asked("npms.io") && asked("github"), "npm was asked for the search as typed: {out}");
    assert_eq!(
        github_queries(&server).await,
        [
            "docx run properties rust",
            "docx run properties language:Rust",
            "docx properties language:Rust"
        ]
    );
}

#[tokio::test]
async fn a_language_that_was_given_wins_over_one_in_the_words() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github_otherwise_empty(&server).await;
    search(&server, json!({"query": "zorblat quux rust", "language": "python"})).await;
    let sent = github_queries(&server).await;
    assert!(sent.iter().all(|q| q.ends_with("language:python")), "{sent:?}");
}

#[tokio::test]
async fn the_next_page_keeps_the_language_of_the_shorter_search() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    let hits = vec![gh_repo("acme/one", 90, false), gh_repo("acme/two", 10, false)];
    github(&server, "zorblat quux language:Rust", hits).await;
    github_otherwise_empty(&server).await;
    let query = "zorblat quux rust";
    let first = search(&server, json!({"query": query, "limit": 1})).await;
    let cursor = first["next_cursor"].as_str().unwrap();
    let before = github_queries(&server).await.len();
    let second = search(&server, json!({"query": query, "limit": 1, "cursor": cursor})).await;
    assert_eq!(repos(&second), ["acme/two"]);
    assert_eq!(github_queries(&server).await[before..], ["zorblat quux language:Rust"]);
}

#[tokio::test]
async fn tools_for_the_other_way_go_below() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    let hits = vec![
        told_repo("acme/word-to-markdown", 9000, "Convert Word documents to Markdown", &[]),
        told_repo("acme/anydoc", 8000, "Turns PDF, DOCX and HTML into clean Markdown", &[]),
        told_repo("acme/reader", 7000, "Reads documents", &["docx-to-markdown"]),
        told_repo("acme/universal", 50, "DOCX to Markdown and Markdown to DOCX", &[]),
        told_repo("acme/md2docx", 40, "Writes office files", &[]),
        told_repo("acme/office-kit", 30, "Everything for office files", &[]),
    ];
    github(&server, "markdown to docx converter", hits).await;

    let out = search(&server, json!({"query": "markdown to docx converter"})).await;

    let order = repos(&out);
    let mut first = order[..3].to_vec();
    first.sort();
    assert_eq!(first, ["acme/md2docx", "acme/office-kit", "acme/universal"], "{order:?}");
    assert_eq!(order.len(), 6, "nothing is dropped");
}

#[tokio::test]
async fn a_used_project_named_like_the_words_leads() {
    let server = MockServer::start().await;
    npms(&server, &[("react-diff-viewer", "https://github.com/acme/react-diff-viewer")]).await;
    package(&server, "react-diff-viewer", 150, "https://github.com/acme/react-diff-viewer").await;
    repo_meta(&server, "acme/react-diff-viewer", 1500).await;
    let mut hits: Vec<Value> =
        (0..6).map(|n| gh_repo(&format!("acme/big-diff-{n}"), 40_000, false)).collect();
    hits.push(gh_repo("copycat/react-diff-viewer", 8, false));
    hits.push(gh_repo("acme/react-diff-viewer", 1500, false));
    github(&server, "react diff viewer", hits).await;

    let out = search(&server, json!({"query": "react diff viewer"})).await;

    assert_eq!(repos(&out)[0], "acme/react-diff-viewer", "{out}");
    assert_eq!(out["results"][0]["name_match"], json!("words"));
    let copy = out["results"].as_array().unwrap().iter().find(|r| r["repo"] == "copycat/react-diff-viewer");
    assert!(copy.unwrap().get("name_match").is_none(), "{out}");
}

#[tokio::test]
async fn a_small_or_dead_project_named_like_the_words_does_not_lead() {
    let old = |mut hit: Value| {
        hit["pushed_at"] = json!("2019-01-01T00:00:00Z");
        hit
    };
    let namesakes = [
        gh_repo("acme/zorb-kit", 90, false),
        gh_repo("acme/zorb-kit", 5000, true),
        old(gh_repo("acme/zorb_kit", 700, false)),
    ];
    for namesake in namesakes {
        let server = MockServer::start().await;
        npms(&server, &[]).await;
        github(&server, "zorb kit", vec![gh_repo("acme/real", 9000, false), namesake]).await;
        let out = search(&server, json!({"query": "zorb kit"})).await;
        assert_eq!(repos(&out)[0], "acme/real", "{out}");
    }
}

#[tokio::test]
async fn a_package_of_a_big_repo_does_not_lead_by_its_words() {
    // The stars belong to the repo, not to the one package named like the words.
    for name in ["@acme/zorb-kit", "zorb-kit"] {
        let server = MockServer::start().await;
        npms(&server, &[(name, "https://github.com/acme/toolbox")]).await;
        package(&server, name, 20, "https://github.com/acme/toolbox").await;
        repo_meta(&server, "acme/toolbox", 20_000).await;
        github(
            &server,
            "zorb kit",
            vec![gh_repo("acme/real", 9000, false), gh_repo("acme/toolbox", 20_000, false)],
        )
        .await;
        let out = search(&server, json!({"query": "zorb kit"})).await;
        let row = out["results"].as_array().unwrap().iter().find(|r| r["repo"] == "acme/toolbox");
        assert!(row.unwrap().get("name_match").is_none(), "{name}: {out}");
    }
}

#[tokio::test]
async fn an_unused_package_named_like_the_words_does_not_stand_for_its_repo() {
    let server = MockServer::start().await;
    let repo = "https://github.com/acme/toolbox";
    npms(&server, &[("zorb-kit", repo), ("toolbox-core", repo)]).await;
    package(&server, "zorb-kit", 20, repo).await;
    package(&server, "toolbox-core", 50_000, repo).await;
    repo_meta(&server, "acme/toolbox", 20_000).await;
    github_otherwise_empty(&server).await;
    let out = search(&server, json!({"query": "zorb kit"})).await;
    assert_eq!(out["results"][0]["package"], json!("toolbox-core"), "{out}");
    assert!(out["results"][0].get("name_match").is_none(), "{out}");
}

#[tokio::test]
async fn a_search_without_a_direction_keeps_its_order() {
    for query in ["markdown docx converter", "how to convert docx"] {
        let server = MockServer::start().await;
        npms(&server, &[]).await;
        let hits = vec![
            told_repo("acme/word-to-markdown", 9000, "Convert Word documents to Markdown", &[]),
            told_repo("acme/md2docx", 40, "Markdown to DOCX", &[]),
        ];
        github(&server, query, hits).await;
        let out = search(&server, json!({"query": query})).await;
        assert_eq!(repos(&out), ["acme/word-to-markdown", "acme/md2docx"], "{query}");
    }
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
        // Not a 429: the client's own cooldown would hide a second request.
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let out = search(&server, json!({"query": "zorblat file format parser"})).await;

    let mut sent = github_queries(&server).await;
    sent.dedup(); // the HTTP client repeats a 500 by itself
    assert_eq!(sent, ["zorblat file format parser"], "no shorter search after a failure");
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
        .filter(|r| r.url.path() == "/api/v1/repositories/lookup" && !r.url.as_str().contains("zorb"))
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
    let note = out["fewer_words"]["note"].as_str().unwrap();
    assert!(note.contains("did not get a full answer") && !note.contains("found nothing"), "{note}");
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
            Some(json!({"query": "zorblat file format parser", "cursor": "off:1:words:1:00000000"})),
        )
        .unwrap_err()
    })
    .await
    .unwrap();
    assert_eq!(err.code(), "invalid_value");
}

// ------------------------------------------------------- 5. only known facts

/// `gh_repo` last pushed on `pushed`.
fn gh_repo_pushed(full_name: &str, stars: u64, pushed: &str) -> Value {
    let mut repo = gh_repo(full_name, stars, false);
    repo["pushed_at"] = json!(pushed);
    repo
}

/// Repository metadata with a push date and language.
async fn repo_meta_with(server: &MockServer, full_name: &str, stars: u64, pushed: &str, lang: &str) {
    Mock::given(method("GET"))
        .and(path("/api/v1/repositories/lookup"))
        .and(query_param("url", format!("https://github.com/{full_name}")))
        .respond_with(ok(json!({
            "full_name": full_name,
            "stargazers_count": stars,
            "pushed_at": pushed,
            "archived": false,
            "language": lang,
            "html_url": format!("https://github.com/{full_name}")
        })))
        .mount(server)
        .await;
}

async fn requests_to(server: &MockServer, prefix: &str) -> usize {
    let requests = server.received_requests().await.unwrap();
    requests.iter().filter(|r| r.url.path().starts_with(prefix)).count()
}

const OLD: &str = "2020-01-01T00:00:00Z";
const NEW: &str = "2999-01-01T00:00:00Z";

/// `n` packages `prefix0..`, each from its own repo with the given data.
async fn many_packages(server: &MockServer, n: usize, stars: u64, lang: &str) {
    let names: Vec<(String, String)> = (0..n)
        .map(|i| (format!("zorb-{i}"), format!("https://github.com/acme/zorb-{i}")))
        .collect();
    let refs: Vec<(&str, &str)> = names.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    npms(server, &refs).await;
    for (name, repo) in &names {
        package(server, name, 5, repo).await;
        repo_meta_with(server, &format!("acme/{name}"), stars, NEW, lang).await;
    }
}

#[tokio::test]
async fn namesakes_past_the_lookup_cap_do_not_win_unchecked() {
    let server = MockServer::start().await;
    let mut names: Vec<(String, String)> = (0..19)
        .map(|i| (format!("@s{i}/zorblat"), format!("https://github.com/s{i}/mono")))
        .collect();
    names.push(("quux".into(), "https://github.com/s99/zorblat".into()));
    let refs: Vec<(&str, &str)> = names.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    npms(&server, &refs).await;
    for (i, (name, repo)) in names.iter().enumerate() {
        package(&server, name, 0, repo).await;
        repo_meta(&server, &format!("s{i}/mono"), 1).await;
    }
    github(&server, "zorblat", vec![gh_repo("big/real", 90_000, false)]).await;

    let out = search(&server, json!({"query": "zorblat"})).await;

    assert_eq!(repos(&out)[0], "big/real");
    let marked = out["results"].as_array().unwrap().iter().filter(|r| r.get("name_match").is_some());
    assert_eq!(marked.count(), 0, "nobody checked these: {out}");
}

/// Who leads for `zorblat`: the exact GitHub repo, or `x/zorblat-tutorial`?
async fn leads_against_a_tutorial(repo: Value, query: &str) -> String {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, query, vec![repo, gh_repo("x/zorblat-tutorial", 900, false)]).await;
    repos(&search(&server, json!({"query": query})).await)[0].clone()
}

#[tokio::test]
async fn a_quiet_but_popular_exact_name_is_not_dead() {
    let popular = gh_repo_pushed("acme/zorblat", 30_000, OLD);
    assert_eq!(leads_against_a_tutorial(popular, "zorblat").await, "acme/zorblat");
}

#[tokio::test]
async fn dead_namesakes_do_not_lead_unless_spelled_out() {
    let stale = gh_repo_pushed("acme/zorblat", 90, OLD);
    let tiny = gh_repo("acme/zorblat", 3, false);
    for dead in [stale, tiny] {
        assert_eq!(leads_against_a_tutorial(dead.clone(), "zorblat").await, "x/zorblat-tutorial");
        assert_eq!(leads_against_a_tutorial(dead, "acme/zorblat").await, "acme/zorblat");
    }
}

/// `zorblat` (old, 90 stars) next to a livelier `zorblat-helper`.
async fn old_package(dependents: u64, failing: Option<&str>) -> Value {
    let server = MockServer::start().await;
    npms(
        &server,
        &[
            ("zorblat", "https://github.com/acme/zorb-mono"),
            ("zorblat-helper", "https://github.com/x/helper"),
        ],
    )
    .await;
    github_otherwise_empty(&server).await;
    if let Some(p) = failing {
        let mut mock = Mock::given(method("GET")).and(path(p));
        if p.ends_with("lookup") {
            mock = mock.and(query_param("url", "https://github.com/acme/zorb-mono"));
        }
        mock.respond_with(ResponseTemplate::new(500)).with_priority(1).mount(&server).await;
    }
    package(&server, "zorblat", dependents, "https://github.com/acme/zorb-mono").await;
    package(&server, "zorblat-helper", 50, "https://github.com/x/helper").await;
    repo_meta_with(&server, "acme/zorb-mono", 90, OLD, "JavaScript").await;
    repo_meta(&server, "x/helper", 900).await;
    search(&server, json!({"query": "zorblat"})).await
}

#[tokio::test]
async fn an_old_package_many_depend_on_is_not_dead() {
    assert_eq!(repos(&old_package(5_000, None).await)[0], "acme/zorb-mono");
    assert_eq!(repos(&old_package(5, None).await)[0], "x/helper", "control: few dependents");
}

#[tokio::test]
async fn a_failed_lookup_never_makes_a_project_look_dead() {
    for failing in [
        "/api/v1/registries/npmjs.org/packages/zorblat",
        "/api/v1/repositories/lookup",
    ] {
        let out = old_package(0, Some(failing)).await;
        assert_eq!(repos(&out)[0], "acme/zorb-mono", "{failing}");
        assert_eq!(out["partial"], json!(true), "{failing}");
    }
}

#[tokio::test]
async fn a_failed_direct_lookup_of_a_scoped_name_is_reported() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github_otherwise_empty(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/registries/npmjs.org/packages/@acme%2Fzorblat"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let out = search(&server, json!({"query": "@acme/zorblat"})).await;
    assert_eq!(out["partial"], json!(true));
    assert!(out["incomplete"].as_str().unwrap().contains("ecosyste.ms"));
}

#[tokio::test]
async fn a_self_hosted_repository_keeps_its_data() {
    let server = MockServer::start().await;
    let link = "https://git.zorb.example/acme/zorblat";
    npms(&server, &[("zorblat", link)]).await;
    package(&server, "zorblat", 0, link).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/repositories/lookup"))
        .and(query_param("url", link))
        .respond_with(ok(json!({
            "full_name": "acme/zorblat", "stargazers_count": 7000, "pushed_at": NEW, "html_url": link
        })))
        .mount(&server)
        .await;
    github_otherwise_empty(&server).await;

    let out = search(&server, json!({"query": "zorblat"})).await;

    assert_eq!(out["results"][0]["stars"], json!(7000));
    assert_eq!(out["results"][0]["url"], json!(link));
    assert_eq!(out["results"][0]["name_match"], json!("exact"));
}

#[tokio::test]
async fn a_web_page_link_is_not_taken_for_an_exact_repo_name() {
    let server = MockServer::start().await;
    npms(&server, &[("quux", "https://shop.example/products/zorblat")]).await;
    github_otherwise_empty(&server).await;
    let out = search(&server, json!({"query": "zorblat"})).await;
    assert_eq!(repos(&out), ["quux"]);
    assert!(out["results"][0].get("name_match").is_none(), "{out}");
}

// ----------------------------------------------------- 6. requests and paging

#[tokio::test]
async fn retries_do_not_look_up_the_same_package_twice() {
    let server = MockServer::start().await;
    many_packages(&server, 12, 50, "JavaScript").await;
    github_otherwise_empty(&server).await;

    let query = "zorblat agent for quux web testing with natural language";
    let out = search(&server, json!({"query": query, "language": "rust"})).await;

    assert_eq!(repos(&out).len(), 0);
    assert_eq!(github_queries(&server).await.len(), 4);
    assert_eq!(requests_to(&server, "/api/v1/registries").await, 12);
    assert_eq!(requests_to(&server, "/api/v1/repositories").await, 12);
}

#[tokio::test]
async fn a_star_filter_checks_every_candidate() {
    let server = MockServer::start().await;
    many_packages(&server, 20, 5_000, "JavaScript").await;
    github_otherwise_empty(&server).await;
    let args = json!({"query": "zorb kit", "min_stars": 100, "limit": 30});
    assert_eq!(repos(&search(&server, args).await).len(), 20);
}

#[tokio::test]
async fn a_search_too_long_for_github_starts_with_one_that_fits() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "zorblat parser", vec![gh_repo("acme/zorb", 90, false)]).await;
    github_otherwise_empty(&server).await;
    let query = format!("zorblat parser {}", "reading very long descriptions ".repeat(20));

    let out = search(&server, json!({"query": query})).await;

    assert_eq!(repos(&out), ["acme/zorb"]);
    assert_eq!(out["fewer_words"]["used"], json!("zorblat parser"));
    assert!(out["fewer_words"]["note"].as_str().unwrap().contains("longer than"));
    assert_eq!(out["partial"], json!(false));
    assert!(github_queries(&server).await.iter().all(|q| q.chars().count() <= 256));

    // One word, so there is nothing to drop.
    let out = search(&server, json!({"query": "z".repeat(300)})).await;
    assert_eq!(out["partial"], json!(true));
    assert!(out["incomplete"].as_str().unwrap().contains("use fewer words"), "{out}");
}

/// Follow the cursors to the end (at most 10 pages).
async fn all_pages(server: &MockServer, limit: u64) -> Vec<String> {
    let (mut seen, mut cursor) = (Vec::new(), Value::Null);
    for _ in 0..10 {
        let out = search(server, json!({"query": "zorb kit", "limit": limit, "cursor": cursor})).await;
        seen.extend(repos(&out));
        cursor = out["next_cursor"].clone();
        assert_eq!(out["has_more"], json!(!cursor.is_null()));
        if cursor.is_null() {
            return seen;
        }
    }
    panic!("paging never ended: {seen:?}");
}

#[tokio::test]
async fn paging_ends_and_says_when_a_source_had_more() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    let items: Vec<Value> = (0..10).map(|i| gh_repo(&format!("a/r{i}"), 10 + i, false)).collect();
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(ok(json!({"total_count": 500, "incomplete_results": false, "items": items})))
        .mount(&server)
        .await;
    assert_eq!(all_pages(&server, 5).await.len(), 10);
    let out = search(&server, json!({"query": "zorb kit", "limit": 5})).await;
    assert!(out["backend_status"].to_string().contains("more matches than were ranked"), "{out}");
}

#[tokio::test]
async fn rows_dropped_by_the_size_cap_are_on_the_next_page() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    let items = (0..30)
        .map(|i| {
            let mut repo = gh_repo(&format!("some-owner/some-repo-{i:02}"), 100 + i, false);
            repo["description"] = json!("d".repeat(500));
            repo
        })
        .collect();
    github(&server, "zorb kit", items).await;
    for limit in [25, 30] {
        let mut seen = all_pages(&server, limit).await;
        assert_eq!(seen.len(), 30, "limit {limit}: none twice");
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 30, "limit {limit}: none skipped");
    }
}

#[tokio::test]
async fn a_renamed_repo_past_the_cap_joins_its_row() {
    let server = MockServer::start().await;
    let mut names: Vec<(String, String)> = (0..12)
        .map(|i| (format!("zorb-{i}"), format!("https://github.com/acme/zorb-{i}")))
        .collect();
    names[0].1 = "https://github.com/old/mono".into();
    names.push(("zorb-z".into(), "https://github.com/old/mono".into()));
    let refs: Vec<(&str, &str)> = names.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    npms(&server, &refs).await;
    for (name, repo) in &names {
        package(&server, name, 5, repo).await;
    }
    Mock::given(method("GET"))
        .and(path("/api/v1/repositories/lookup"))
        .and(query_param("url", "https://github.com/old/mono"))
        .respond_with(ok(json!({
            "full_name": "new/mono", "stargazers_count": 70, "pushed_at": NEW,
            "html_url": "https://github.com/new/mono"
        })))
        .mount(&server)
        .await;
    github_otherwise_empty(&server).await;
    let out = search(&server, json!({"query": "zorb kit", "limit": 30})).await;
    let mono: Vec<String> = repos(&out).into_iter().filter(|r| r.contains("mono")).collect();
    assert_eq!(mono, ["new/mono"]);
}

#[tokio::test]
async fn a_non_ascii_error_body_does_not_panic() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/search"))
        .respond_with(ResponseTemplate::new(400).set_body_string(format!("a{}", "\u{e9}".repeat(200))))
        .mount(&server)
        .await;
    github_otherwise_empty(&server).await;
    assert_eq!(search(&server, json!({"query": "zorb"})).await["partial"], json!(true));
}

/// Measured against GitHub itself: it takes 28 six-letter words (195
/// characters) or 42 three-letter ones (167), and refuses one word more.
#[tokio::test]
async fn short_words_reach_the_github_limit_sooner() {
    for (word, longest) in [("zorbla", 28), ("zor", 42)] {
        for (words, sent_whole) in [(longest, true), (longest + 1, false)] {
            let server = MockServer::start().await;
            npms(&server, &[]).await;
            github_otherwise_empty(&server).await;
            let query = vec![word; words].join(" ");
            search(&server, json!({"query": query})).await;
            assert_eq!(github_queries(&server).await.contains(&query), sent_whole, "{words} x {word}");
        }
    }
}

#[tokio::test]
async fn qualifiers_do_not_count_towards_the_length() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    let repos_asked: Vec<String> = (0..14).map(|i| format!("repo:some-owner/project-{i:02}")).collect();
    let query = format!("parser {}", repos_asked.join(" "));
    assert!(query.len() > 256);
    github(&server, &query, vec![gh_repo("some-owner/project-01", 90, false)]).await;
    let out = search(&server, json!({"query": query})).await;
    assert_eq!(repos(&out), ["some-owner/project-01"]);
    assert_eq!(out["partial"], json!(false));
}

#[tokio::test]
async fn npms_down_never_makes_a_project_look_dead() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/search"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let quiet = gh_repo_pushed("acme/zorblat", 800, OLD);
    github(&server, "zorblat", vec![quiet, gh_repo("x/zorblat-tutorial", 900, false)]).await;
    let out = search(&server, json!({"query": "zorblat"})).await;
    assert_eq!(repos(&out)[0], "acme/zorblat");
    assert_eq!(out["results"][0]["name_match"], json!("exact"));
    assert!(out["incomplete"].as_str().unwrap().contains("npms.io"));
}

/// GitHub code search only serves whole pages, so a cursor inside a page
/// would show the rows before it twice.
struct CodePages(usize);
impl wiremock::Respond for CodePages {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let number = |key: &str| -> usize {
            request.url.query_pairs().find(|(k, _)| k == key).unwrap().1.parse().unwrap()
        };
        let (size, page) = (number("per_page"), number("page"));
        let items: Vec<Value> = ((page - 1) * size..(page * size).min(self.0))
            .map(|i| {
                let file = format!("{i:03}/{}", "deep-directory/".repeat(14));
                json!({
                    "name": "x",
                    "path": file,
                    "html_url": format!("https://github.com/a/b/blob/main/{file}"),
                    "repository": {"full_name": "a/b"},
                    "score": 1.0,
                    "text_matches": [{"fragment": "spawn_worker \"q\" ".repeat(20), "matches": [], "property": "content"}]
                })
            })
            .collect();
        ok(json!({"total_count": self.0, "incomplete_results": false, "items": items}))
    }
}

#[tokio::test]
async fn code_search_pages_never_repeat_rows() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/search/code")).respond_with(CodePages(60)).mount(&server).await;
    let (mut seen, mut cursor, mut capped) = (Vec::new(), Value::Null, false);
    for _ in 0..5 {
        let (config, args) = (
            LiveEngineConfig::all_at(server.uri()),
            json!({"probes": ["spawn_worker"], "mode": "snippets", "limit": 30, "cursor": cursor}),
        );
        let out = tokio::task::spawn_blocking(move || {
            call_tool(&LiveEngine::with_config(config), "oss_search_code", Some(args)).unwrap()
        })
        .await
        .unwrap();
        capped |= out["truncated"] == json!(true);
        for row in out["results"].as_array().unwrap() {
            seen.push(row["path"].as_str().unwrap()[..3].to_string());
        }
        cursor = out["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    assert!(capped && seen.len() > 30, "the cap was hit and a second page read");
    let shown = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), shown, "rows shown twice");
}

#[tokio::test]
async fn a_failed_lookup_of_one_package_does_not_make_its_project_dead() {
    let server = MockServer::start().await;
    let link = "https://github.com/acme/zorblat";
    npms(
        &server,
        &[("zorb-core", link), ("zorb-cli", link), ("zorblat-helper", "https://github.com/x/helper")],
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/registries/npmjs.org/packages/zorb-core"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    package(&server, "zorb-cli", 3, link).await;
    package(&server, "zorblat-helper", 50, "https://github.com/x/helper").await;
    repo_meta_with(&server, "acme/zorblat", 800, OLD, "JavaScript").await;
    repo_meta(&server, "x/helper", 900).await;
    github_otherwise_empty(&server).await;
    let out = search(&server, json!({"query": "zorblat"})).await;
    assert_eq!(repos(&out)[0], "acme/zorblat", "zorb-core may have thousands of dependents");
    assert_eq!(out["partial"], json!(true));
}

// ------------------------------------------- 6. source order, several wordings

#[tokio::test]
async fn the_order_of_github_decides_between_equal_projects() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    let hits = ["zed/right", "mid/other", "acme/last"].map(|r| gh_repo(r, 50, false));
    github(&server, "quux parser", hits.to_vec()).await;

    let out = search(&server, json!({"query": "quux parser"})).await;

    assert_eq!(repos(&out), ["zed/right", "mid/other", "acme/last"]);
}

#[tokio::test]
async fn scores_a_live_search_never_has_are_not_counted_or_shown() {
    let server = MockServer::start().await;
    npms(&server, &[("zorblat-kit", "https://github.com/acme/kit")]).await;
    package(&server, "zorblat-kit", 700, "https://github.com/acme/kit").await;
    repo_meta(&server, "acme/kit", 900).await;
    github(&server, "quux parser", vec![gh_repo("acme/kit", 900, true)]).await;

    let out = search(&server, json!({"query": "quux parser"})).await;

    let row = &out["results"][0];
    let parts = row["contributions"].as_object().unwrap();
    for gone in ["centrality", "awesome_list", "hn_mentions"] {
        assert!(!parts.contains_key(gone), "{gone}: {row}");
    }
    let sum: f64 = parts.values().map(|v| v.as_f64().unwrap()).sum();
    let score = row["score"].as_f64().unwrap();
    assert!((sum - score).abs() < 1e-4, "the parts still add up: {sum} {score}");
}

#[tokio::test]
async fn a_project_several_wordings_find_beats_one_found_once() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    let (first_a, first_b, both) =
        (gh_repo("aaa/once", 50, false), gh_repo("bbb/once", 50, false), gh_repo("zed/both", 50, false));
    github(&server, "quux parser", vec![first_a, both.clone()]).await;
    github(&server, "read quux", vec![first_b, both]).await;

    let out = search(&server, json!({"query": "quux parser", "wordings": ["read quux"]})).await;

    assert_eq!(repos(&out), ["zed/both", "aaa/once", "bbb/once"], "{out}");
    assert_eq!(out["results"][0]["wordings_matched"], json!(2));
    assert_eq!(out["results"][1]["wordings_matched"], json!(1));
    assert_eq!(out["partial"], json!(false));

    let one = search(&server, json!({"query": "quux parser"})).await;
    assert!(one["results"][0].get("wordings_matched").is_none(), "one wording: nothing to agree on");
}

#[tokio::test]
async fn only_the_query_can_be_a_name() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    let (namesake, right) = (gh_repo("aaa/quux", 50, false), gh_repo("zed/right", 50, false));
    github(&server, "quux parser", vec![right.clone()]).await;
    github(&server, "quux", vec![right, namesake]).await;

    let out = search(&server, json!({"query": "quux parser", "wordings": ["quux"]})).await;
    assert_eq!(repos(&out), ["zed/right", "aaa/quux"]);
    assert!(out["results"][1].get("name_match").is_none(), "{out}");
}

#[tokio::test]
async fn a_wording_github_did_not_answer_is_named() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "quux parser", vec![gh_repo("acme/quuxer", 50, false)]).await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
        .with_priority(100)
        .mount(&server)
        .await;

    let out = search(
        &server,
        json!({"query": "quux parser", "wordings": ["read quux", "quux reader"]}),
    )
    .await;

    assert_eq!(repos(&out), ["acme/quuxer"], "the wording that worked still counts");
    assert_eq!(out["partial"], json!(true));
    let text = out["incomplete"].as_str().unwrap();
    assert!(text.contains("`read quux`") && text.contains("`quux reader`"), "{text}");
    assert!(!text.contains("`quux parser`"), "{text}");
    assert_eq!(
        github_queries(&server).await,
        ["quux parser", "read quux"],
        "after a rate limit GitHub is left alone"
    );
}

#[tokio::test]
async fn one_call_never_costs_more_than_four_github_searches_and_a_look_up() {
    for (wordings, sent) in [
        (json!(["quux b", "quux c", "quux d"]), 4),
        (json!(["quux b"]), 4),
        (json!(["Zorblat File Format Parser "]), 3), // the query again: searched once
    ] {
        let server = MockServer::start().await;
        npms(&server, &[]).await;
        github_otherwise_empty(&server).await;
        let args = json!({"query": "zorblat file format parser", "wordings": wordings});
        let out = search(&server, args).await;
        assert_eq!(repos(&out).len(), 0);
        assert_eq!(github_queries(&server).await.len(), sent, "{wordings}");
        assert_eq!(all_github_queries(&server).await.len(), sent + 1, "{wordings}");
    }
}

#[tokio::test]
async fn a_cursor_belongs_to_its_wordings() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    let hits = vec![gh_repo("acme/one", 90, false), gh_repo("acme/two", 10, false)];
    github(&server, "zorblat parser", hits).await;
    github_otherwise_empty(&server).await;
    let args = json!({"query": "zorblat file format parser", "wordings": ["quux"], "limit": 1});
    let first = search(&server, args.clone()).await;
    let mut next = args;
    next["cursor"] = first["next_cursor"].clone();
    assert_eq!(repos(&search(&server, next.clone()).await), ["acme/two"]);

    next["wordings"] = json!(["other"]);
    let engine = LiveEngineConfig::all_at(server.uri());
    let refused = tokio::task::spawn_blocking(move || {
        call_tool(&LiveEngine::with_config(engine), "oss_search_repos", Some(next))
    });
    assert!(refused.await.unwrap().is_err(), "other wordings, other rows");
}

#[tokio::test]
async fn a_package_many_use_and_few_star_is_not_pushed_down_by_starred_lists() {
    let server = MockServer::start().await;
    npms(&server, &[("quux-match", "https://github.com/acme/quux-match")]).await;
    package(&server, "quux-match", 30_000, "https://github.com/acme/quux-match").await;
    repo_meta(&server, "acme/quux-match", 300).await;
    let mut hits: Vec<Value> =
        (0..8).map(|i| gh_repo(&format!("fan/list-{i}"), 20_000, false)).collect();
    hits.push(gh_repo("acme/quux-match", 300, false));
    github(&server, "matching quux", hits).await;

    let out = search(&server, json!({"query": "matching quux"})).await;

    assert_eq!(repos(&out)[0], "acme/quux-match", "{out}");
}

/// A source answers one text with these packages; anything else is up to others.
async fn npms_for(server: &MockServer, q: &str, names: &[String]) {
    let results: Vec<Value> = names
        .iter()
        .map(|n| {
            let links = json!({ "npm": format!("https://www.npmjs.com/package/{n}") });
            json!({ "package": { "name": n, "description": "a package", "links": links }, "score": { "final": 0.5 } })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/v2/search"))
        .and(query_param("q", q))
        .respond_with(ok(json!({ "total": results.len(), "results": results })))
        .with_priority(1)
        .mount(server)
        .await;
}

async fn status_for(server: &MockServer, at: &str, q: &str, code: u16) {
    Mock::given(method("GET"))
        .and(path(at))
        .and(query_param("q", q))
        .respond_with(ResponseTemplate::new(code).insert_header("retry-after", "60"))
        .with_priority(1)
        .mount(server)
        .await;
}

fn names(prefix: &str, n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{prefix}-{i}")).collect()
}

#[tokio::test]
async fn many_wordings_look_at_a_bounded_number_of_packages_and_keep_the_named_one() {
    let server = MockServer::start().await;
    let mut first = names("a", 12);
    first.push("zorblat".into());
    npms_for(&server, "zorblat", &first).await;
    for w in ["b", "c", "d"] {
        npms_for(&server, w, &names(w, 20)).await;
    }
    npms(&server, &[]).await;
    github_otherwise_empty(&server).await;

    let args = json!({"query": "zorblat", "wordings": ["b", "c", "d"], "limit": 30, "response_format": "detailed"});
    let out = search(&server, args).await;

    assert_eq!(out["results"][0]["package"], json!("zorblat"), "{out}");
    assert_eq!(out["results"][0]["name_match"], json!("exact"));
    assert_eq!(out["total"], json!(25));
}

#[tokio::test]
async fn every_unsearched_wording_is_named_with_its_reason() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "quux", vec![gh_repo("acme/quuxer", 50, false)]).await;
    let long = |c: &str| vec![c; 200].join(" ");
    let (b, c) = (long("bb"), long("cc"));
    status_for(&server, "/search/repositories", "other quux with quite a few more words", 429).await;
    let wordings = json!([b, c, "other quux with quite a few more words"]);
    let out = search(&server, json!({"query": "quux", "wordings": wordings})).await;

    let text = out["incomplete"].as_str().unwrap();
    for part in ["`bb bb", "`cc cc", "`other quux", "longer than it accepts", "rate limit"] {
        assert!(text.contains(part), "{part}: {text}");
    }
}

#[tokio::test]
async fn a_cut_short_query_and_a_skipped_wording_each_keep_their_reason() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .and(query_param("q", "quux"))
        .respond_with(ok(json!({
            "total_count": 1, "incomplete_results": true, "items": [gh_repo("acme/quuxer", 50, false)]
        })))
        .mount(&server)
        .await;
    status_for(&server, "/search/repositories", "other", 429).await;
    let out = search(&server, json!({"query": "quux", "wordings": ["other"]})).await;

    let text = out["incomplete"].as_str().unwrap();
    assert!(text.contains("not searched: `other` (") && text.contains("rate limit"), "{text}");
    assert!(text.contains("cut short: `quux` (") && text.contains("incomplete_results"), "{text}");
}

#[tokio::test]
async fn a_failed_other_wording_does_not_revive_a_dead_namesake() {
    let server = MockServer::start().await;
    npms_for(&server, "zorblat", &[]).await;
    status_for(&server, "/v2/search", "other", 429).await;
    let hits = vec![gh_repo("old/zorblat", 3, true), gh_repo("acme/live-tool", 9_000, false)];
    github(&server, "zorblat", hits).await;
    github_otherwise_empty(&server).await;

    let args = json!({"query": "zorblat", "wordings": ["other"], "response_format": "detailed"});
    let out = search(&server, args).await;

    assert_eq!(repos(&out), ["acme/live-tool", "old/zorblat"], "{out}");
    assert_eq!(out["partial"], json!(true));
    let dead = out["results"][1]["contributions"]["github_order"].as_f64();
    assert_eq!(dead, Some(0.0), "found for its name only, so its place says nothing");
}

#[tokio::test]
async fn a_query_too_long_for_github_is_shortened_next_to_its_wordings() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "zorblat parser", vec![gh_repo("acme/zorb", 50, false)]).await;
    github_otherwise_empty(&server).await;
    let query = format!("zorblat parser {}", vec!["word"; 60].join(" "));

    let out = search(&server, json!({"query": query, "wordings": ["other"]})).await;

    assert_eq!(repos(&out), ["acme/zorb"], "{out}");
    assert_eq!(out["partial"], json!(false));
    assert!(out["fewer_words"]["note"].as_str().unwrap().contains("longer than GitHub"), "{out}");
    assert!(out["fewer_words"]["used"].as_str().unwrap().starts_with("zorblat parser"), "{out}");
    let sent = github_queries(&server).await;
    assert!(sent.len() <= 4 && sent.contains(&"other".to_string()), "{sent:?}");
}

#[tokio::test]
async fn a_shorter_search_never_repeats_a_wording() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github_otherwise_empty(&server).await;
    search(&server, json!({"query": "zorblat parser", "wordings": ["Zorblat"]})).await;
    assert_eq!(github_queries(&server).await, ["zorblat parser", "Zorblat"]);
}

#[tokio::test]
async fn a_wording_github_never_answered_does_not_dilute_its_order() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "quux parser", vec![gh_repo("acme/top", 50, false)]).await;
    status_for(&server, "/search/repositories", "other", 429).await;
    let args = json!({"query": "quux parser", "wordings": ["other"], "response_format": "detailed"});
    let out = search(&server, args).await;
    let order = out["results"][0]["contributions"]["github_order"].as_f64().unwrap();
    assert!((order - 0.3).abs() < 1e-6, "first in the only answer: {order}");
}

#[tokio::test]
async fn the_maintenance_gate_covers_the_order_too() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "quux parser", vec![gh_repo("acme/top", 50, true)]).await;
    let out = search(&server, json!({"query": "quux parser", "response_format": "detailed"})).await;
    let row = &out["results"][0];
    let parts = row["contributions"].as_object().unwrap();
    let before: f64 =
        parts.iter().filter(|(k, _)| *k != "maintenance_gate").map(|(_, v)| v.as_f64().unwrap()).sum();
    let gate = row["maintenance_gate"].as_f64().unwrap();
    assert!(gate < 1.0 && parts["github_order"].as_f64().unwrap() > 0.0, "{row}");
    assert!((row["score"].as_f64().unwrap() - before * gate).abs() < 1e-3, "{row}");
}

#[tokio::test]
async fn concise_answers_say_how_many_wordings_agreed() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "quux", vec![gh_repo("acme/top", 50, false)]).await;
    github_otherwise_empty(&server).await;
    let args = json!({"query": "quux", "wordings": ["other"], "response_format": "concise"});
    assert_eq!(search(&server, args).await["results"][0]["wordings_matched"], json!(1));
}

#[tokio::test]
async fn used_names_only_words_that_found_something() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .and(query_param("q", "other"))
        .respond_with(ok(json!({
            "total_count": 1, "incomplete_results": false, "items": [gh_repo("acme/unrelated", 50, false)]
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    github_otherwise_empty(&server).await;
    let query = format!("zorblat parser {}", vec!["word"; 60].join(" "));
    let out = search(&server, json!({"query": query, "wordings": ["other"]})).await;
    assert_eq!(repos(&out), ["acme/unrelated"], "{out}");
    assert_eq!(out["fewer_words"].get("used"), None, "{out}");
}

#[tokio::test]
async fn a_short_form_that_is_also_a_wording_is_searched_once() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github_otherwise_empty(&server).await;
    let query = format!("zorblat parser {}", vec!["word"; 200].join(" "));
    let out = search(&server, json!({"query": query, "wordings": ["Zorblat parser"]})).await;
    assert_eq!(out["partial"], json!(false), "{out}");
    assert_eq!(github_queries(&server).await, ["zorblat parser"]);
}

#[tokio::test]
async fn different_reasons_are_each_told() {
    let server = MockServer::start().await;
    npms(&server, &[]).await;
    github(&server, "quux", vec![gh_repo("acme/quuxer", 50, false)]).await;
    status_for(&server, "/search/repositories", "bad one", 422).await;
    status_for(&server, "/search/repositories", "limited one", 429).await;
    let out = search(&server, json!({"query": "quux", "wordings": ["bad one", "limited one"]})).await;
    let text = out["incomplete"].as_str().unwrap();
    assert!(text.contains("`bad one` (") && text.contains("422"), "{text}");
    assert!(text.contains("`limited one` (") && text.contains("rate limit"), "{text}");

    // Nothing answered at all: still every reason, not only the first.
    let out = search(&server, json!({"query": "bad one", "wordings": ["limited one"]})).await;
    let text = out["incomplete"].as_str().unwrap();
    assert!(text.contains("422") && text.contains("rate limit"), "{text}");
}

#[tokio::test]
async fn a_project_known_by_its_repository_name_is_looked_up_among_many_hits() {
    let server = MockServer::start().await;
    let hit = |name: &str, repo: &str| {
        let links = json!({ "npm": format!("https://www.npmjs.com/package/{name}"), "repository": repo });
        json!({ "package": { "name": name, "description": "x", "links": links }, "score": { "final": 0.5 } })
    };
    let mut results: Vec<Value> = names("a", 14).iter().map(|n| hit(n, "")).collect();
    results.push(hit("zorblat-core", "https://github.com/acme/zorblat"));
    Mock::given(method("GET"))
        .and(path("/v2/search"))
        .respond_with(ok(json!({ "total": results.len(), "results": results })))
        .mount(&server)
        .await;
    package(&server, "zorblat-core", 5_000, "https://github.com/acme/zorblat").await;
    github(&server, "zorblat", vec![gh_repo_pushed("acme/zorblat", 400, OLD)]).await;
    let out = search(&server, json!({"query": "zorblat", "response_format": "detailed"})).await;
    let first = &out["results"][0];
    assert_eq!(first["name_match"], json!("exact"), "{first}");
    assert_eq!(first["repo"], json!("acme/zorblat"));
    assert_eq!(first["dependents"], json!(5000), "{first}");
}

#[tokio::test]
async fn a_project_past_the_lookup_cap_is_not_called_dead() {
    let server = MockServer::start().await;
    let hit = |i: usize| {
        let links = json!({
            "npm": format!("https://www.npmjs.com/package/a-{i}"),
            "repository": format!("https://github.com/owner{i}/zorblat")
        });
        json!({ "package": { "name": format!("a-{i}"), "description": "x", "links": links }, "score": { "final": 0.5 } })
    };
    let results: Vec<Value> = (0..13).map(hit).collect();
    Mock::given(method("GET"))
        .and(path("/v2/search"))
        .respond_with(ok(json!({ "total": 13, "results": results })))
        .mount(&server)
        .await;
    github(&server, "zorblat", vec![gh_repo_pushed("owner12/zorblat", 400, OLD)]).await;
    let args = json!({"query": "zorblat", "limit": 20, "response_format": "detailed"});
    let out = search(&server, args).await;
    let rows = out["results"].as_array().unwrap();
    let last = rows.iter().find(|r| r["repo"] == json!("owner12/zorblat")).unwrap();
    assert_eq!(last["name_match"], json!("exact"), "its dependents were never asked for: {last}");
}

/// Our own pace must not hold a call up until its time is over: GitHub is left
/// out with the true reason, and the lookups keep their time.
#[tokio::test]
async fn used_up_github_searches_do_not_stall_the_call() {
    let server = MockServer::start().await;
    let github = json!({"total_count": 1, "incomplete_results": false, "items": [
        {"full_name": "acme/one", "html_url": "https://github.com/acme/one", "stargazers_count": 5, "archived": false}]});
    let npm = json!({"total": 1, "results": [{"package": {"name": "zorb", "description": "d",
        "links": {"repository": "https://github.com/acme/zorb", "npm": "https://www.npmjs.com/package/zorb"}},
        "score": {"final": 0.5, "detail": {}}}]});
    for (at, body) in [("/search/repositories", github), ("/v2/search", npm)] {
        let answer = ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method("GET")).and(path(at)).respond_with(answer).mount(&server).await;
    }
    let mut config = LiveEngineConfig::all_at(server.uri());
    config.uncapped_limiters = false;
    config.github_token = None;
    let engine = tokio::task::spawn_blocking(move || std::sync::Arc::new(LiveEngine::with_config(config))).await.unwrap();
    let mut last = json!(null);
    for i in 0..3 {
        let engine = engine.clone();
        let args = json!({"query": format!("spawn zorb{i}"), "wordings": [format!("w{i} a"), format!("w{i} b"), format!("w{i} c")]});
        let started = std::time::Instant::now();
        last = tokio::task::spawn_blocking(move || call_tool(&*engine, "oss_search_repos", Some(args)))
            .await
            .unwrap()
            .unwrap();
        assert!(started.elapsed().as_secs() < 9, "call {i}: {:?}", started.elapsed());
    }
    let text = last["incomplete"].as_str().unwrap();
    assert!(text.contains("10 GitHub searches a minute") && !text.contains("no answer within"), "{text}");
    assert!(text.contains("w2 b") && text.contains("w2 c"), "{text}");
    let github = last["backend_status"].as_array().unwrap().iter().find(|s| s["backend"] == "github").unwrap();
    assert_eq!(github["status"], "degraded", "{github}");
}
