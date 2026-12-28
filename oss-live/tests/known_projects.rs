//! `oss_search_repos` finds a well-known project that the search itself does
//! not bring up: by its owner and name, and by its name plus what it is. One
//! extra look-up per call at most. All names here are invented.

use std::time::{Duration, Instant};

use oss_core::call_tool;
use oss_live::{LiveEngine, LiveEngineConfig};
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SEARCH: &str = "/search/repositories";
const LOOKUP: &str = "/api/v1/repositories/lookup";

async fn search(server: &MockServer, args: Value) -> Value {
    timed_search(server, args).await.0
}

/// The answer and how long the call took, without the time to build the engine.
async fn timed_search(server: &MockServer, args: Value) -> (Value, Duration) {
    let config = LiveEngineConfig::all_at(server.uri());
    tokio::task::spawn_blocking(move || {
        let engine = LiveEngine::with_config(config);
        let start = Instant::now();
        (call_tool(&engine, "oss_search_repos", Some(args)).unwrap(), start.elapsed())
    })
    .await
    .unwrap()
}

fn repo(full_name: &str, stars: u64, description: &str, topics: &[&str]) -> Value {
    json!({
        "full_name": full_name,
        "html_url": format!("https://github.com/{full_name}"),
        "description": description,
        "language": "C",
        "stargazers_count": stars,
        "forks_count": 1,
        "pushed_at": "2999-01-01T00:00:00Z",
        "archived": false,
        "topics": topics
    })
}

async fn answer(server: &MockServer, at: &str, key: &str, value: &str, reply: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(at))
        .and(query_param(key, value))
        .respond_with(reply)
        .with_priority(1)
        .mount(server)
        .await;
}

async fn github(server: &MockServer, q: &str, items: Vec<Value>) {
    let body = json!({"total_count": items.len(), "incomplete_results": false, "items": items});
    answer(server, SEARCH, "q", q, ResponseTemplate::new(200).set_body_json(body)).await;
}

/// ecosyste.ms knows this repository.
async fn known(server: &MockServer, asked: &str, found: Value) {
    let url = format!("https://github.com/{asked}");
    answer(server, LOOKUP, "url", &url, ResponseTemplate::new(200).set_body_json(found)).await;
}

/// Every other GitHub and npm search finds nothing; unknown look-ups are 404.
async fn server() -> MockServer {
    let server = MockServer::start().await;
    for (at, body) in [
        (SEARCH, json!({"total_count": 0, "incomplete_results": false, "items": []})),
        ("/v2/search", json!({"total": 0, "results": []})),
    ] {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .with_priority(100)
            .mount(&server)
            .await;
    }
    server
}

fn repos(out: &Value) -> Vec<&str> {
    out["results"].as_array().unwrap().iter().map(|r| r["repo"].as_str().unwrap()).collect()
}

/// The values of `key` in every request to `at`.
async fn asked(server: &MockServer, at: &str, key: &str) -> Vec<String> {
    let sent = server.received_requests().await.unwrap();
    let of = |r: &wiremock::Request| r.url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.to_string());
    sent.iter().filter(|r| r.url.path() == at).filter_map(of).collect()
}

fn lists() -> Vec<Value> {
    vec![
        repo("one/awesome-quux", 900, "a list", &[]),
        repo("two/quux-book", 300, "a book", &[]),
        repo("three/quux-tutorial", 200, "a tutorial", &[]),
        repo("four/quux-notes", 100, "notes", &[]),
    ]
}

// ------------------------------------------------------------ owner and name

#[tokio::test]
async fn an_owner_and_a_name_find_that_project() {
    let server = server().await;
    github(&server, "acme quux", lists()).await;
    known(&server, "acme/quux", repo("acme/quux", 19000, "a thing", &[])).await;
    let out = search(&server, json!({"query": "acme quux"})).await;
    assert_eq!(repos(&out)[0], "acme/quux", "{out}");
    assert_eq!(repos(&out).len(), 5, "the others stay: {out}");
    assert_eq!(out["results"][0]["name_match"], json!("exact"));
    assert_eq!(asked(&server, SEARCH, "q").await, ["acme quux"], "no extra GitHub search");
}

#[tokio::test]
async fn a_small_project_is_found_by_owner_and_name_too() {
    let server = server().await;
    github(&server, "tiny quux", vec![repo("acme/quux", 19000, "a thing", &[])]).await;
    known(&server, "tiny/quux", repo("tiny/quux", 12, "a small thing", &[])).await;
    let out = search(&server, json!({"query": "tiny quux"})).await;
    assert_eq!(repos(&out), ["tiny/quux", "acme/quux"], "{out}");
}

/// "zorb server" is the name of a project, not the owner `zorb`.
#[tokio::test]
async fn a_small_owner_does_not_beat_the_project_named_like_both_words() {
    let server = server().await;
    github(&server, "zorb server", vec![repo("acme/zorb-server", 7000, "serves zorb", &[])]).await;
    known(&server, "zorb/server", repo("zorb/server", 40, "mine", &[])).await;
    let out = search(&server, json!({"query": "zorb server"})).await;
    assert_eq!(repos(&out), ["acme/zorb-server", "zorb/server"], "{out}");
}

#[tokio::test]
async fn a_look_up_that_finds_nothing_or_fails_keeps_the_other_rows() {
    for (code, partial) in [(404, false), (500, true), (429, true)] {
        let server = server().await;
        github(&server, "acme quux", lists()).await;
        let url = "https://github.com/acme/quux";
        answer(&server, LOOKUP, "url", url, ResponseTemplate::new(code)).await;
        let out = search(&server, json!({"query": "acme quux"})).await;
        assert_eq!(repos(&out).len(), 4, "{code}: {out}");
        assert_eq!(out["partial"], json!(partial), "{code}: {out}");
        let text = out["incomplete"].as_str().unwrap_or("");
        assert_eq!(text.contains("acme/quux"), partial, "{code}: {text}");
    }
}

#[tokio::test]
async fn an_empty_search_still_tries_fewer_words_next_to_the_look_up() {
    let server = server().await;
    github(&server, "zorblat", vec![repo("one/zorblat-kit", 90, "a kit", &[])]).await;
    known(&server, "zorblat/quux", repo("zorblat/quux", 700, "a thing", &[])).await;
    let out = search(&server, json!({"query": "zorblat quux"})).await;
    assert_eq!(repos(&out), ["zorblat/quux", "one/zorblat-kit"], "{out}");
    assert_eq!(out["fewer_words"]["used"], json!("zorblat"), "{out}");
}

#[tokio::test]
async fn filters_hold_for_the_looked_up_project() {
    let server = server().await;
    known(&server, "acme/quux", repo("acme/quux", 40, "a thing", &[])).await;
    let out = search(&server, json!({"query": "acme quux", "min_stars": 50})).await;
    assert_eq!(repos(&out).len(), 0, "{out}");
    let out = search(&server, json!({"query": "acme quux", "language": "go"})).await;
    assert_eq!(repos(&out).len(), 0, "{out}");
}

/// The look-up knows nothing of the filters, so they are checked here, and
/// exactly: C is not C++, and Java is not JavaScript.
#[tokio::test]
async fn a_looked_up_project_in_another_language_is_not_added() {
    for (asked, written_in, found) in [
        ("typescript", "C", false),
        ("js", "C", false),
        ("js", "TypeScript", true),
        ("java", "JavaScript", false),
        ("c", "C++", false),
        ("c", "C", true),
    ] {
        let server = server().await;
        let mut quux = repo("acme/quux", 900, "a thing", &[]);
        quux["language"] = json!(written_in);
        known(&server, "acme/quux", quux).await;
        let out = search(&server, json!({"query": "acme quux", "language": asked})).await;
        assert_eq!(repos(&out).len(), usize::from(found), "{asked} {written_in}: {out}");
    }
}

/// Two plain words do not spell out an owner: what is dead or unknown at that
/// address stays in the list and does not lead it.
#[tokio::test]
async fn a_dead_or_unknown_project_at_the_address_does_not_lead() {
    let mut archived = repo("acme/quux", 400, "a thing", &[]);
    archived["archived"] = json!(true);
    let mut old = repo("acme/quux", 400, "a thing", &[]);
    old["pushed_at"] = json!("2001-01-01T00:00:00Z");
    for found in [archived, old, repo("acme/quux", 0, "a thing", &[])] {
        let server = server().await;
        github(&server, "acme quux", lists()).await;
        known(&server, "acme/quux", found).await;
        let out = search(&server, json!({"query": "acme quux"})).await;
        assert_ne!(repos(&out)[0], "acme/quux", "{out}");
        assert!(repos(&out).contains(&"acme/quux"), "{out}");
        assert!(!out["results"].to_string().contains("exact"), "{out}");
    }
}

#[tokio::test]
async fn a_project_the_search_and_the_look_up_find_is_one_row() {
    let server = server().await;
    let mut hits = lists();
    hits.push(repo("Acme/Quux", 19000, "a thing", &[]));
    github(&server, "acme quux", hits).await;
    known(&server, "acme/quux", repo("acme/quux", 18000, "a thing", &[])).await;
    let out = search(&server, json!({"query": "acme quux"})).await;
    assert_eq!(repos(&out).len(), 5, "{out}");
    assert_eq!(repos(&out)[0], "Acme/Quux", "{out}");
}

#[tokio::test]
async fn a_look_up_is_one_request_whatever_the_answer() {
    for code in [500, 429, 404] {
        let server = server().await;
        github(&server, "acme quux", lists()).await;
        let reply = ResponseTemplate::new(code).insert_header("retry-after", "1");
        answer(&server, LOOKUP, "url", "https://github.com/acme/quux", reply).await;
        search(&server, json!({"query": "acme quux"})).await;
        assert_eq!(asked(&server, LOOKUP, "url").await.len(), 1, "{code}");
    }
}

#[tokio::test]
async fn a_slow_or_broken_look_up_costs_no_row() {
    let ok = || ResponseTemplate::new(200);
    let slow = ok().set_body_json(repo("acme/quux", 900, "a thing", &[])).set_delay(Duration::from_secs(12));
    for reply in [slow, ok().set_body_string("<html>")] {
        let server = server().await;
        github(&server, "acme quux", lists()).await;
        answer(&server, LOOKUP, "url", "https://github.com/acme/quux", reply).await;
        let (out, took) = timed_search(&server, json!({"query": "acme quux"})).await;
        assert!(took < Duration::from_secs(9), "waited {took:?}: {out}");
        assert_eq!(repos(&out).len(), 4, "{out}");
        assert_eq!(out["partial"], json!(true), "{out}");
    }
}

#[tokio::test]
async fn the_note_on_looser_matches_leaves_out_the_looked_up_project() {
    let server = server().await;
    github(&server, "zorblat", vec![repo("one/zorblat-kit", 90, "a kit", &[])]).await;
    known(&server, "zorblat/quux", repo("zorblat/quux", 700, "a thing", &[])).await;
    let out = search(&server, json!({"query": "zorblat quux"})).await;
    let note = out["fewer_words"]["note"].as_str().unwrap();
    assert!(note.contains("`zorblat/quux`"), "{note}");
}

// ------------------------------------------------------- name and what it is

const README: &str = "quux programming language in:readme";

#[tokio::test]
async fn a_known_project_is_found_by_its_name_and_what_it_is() {
    let server = server().await;
    github(&server, "quux programming language", lists()).await;
    let famous = repo("acme/quux", 19000, "A fast one", &["programming-language"]);
    github(&server, README, vec![famous]).await;
    let out = search(&server, json!({"query": "quux programming language"})).await;
    assert_eq!(repos(&out)[0], "acme/quux", "{out}");
    assert_eq!(repos(&out).len(), 5, "{out}");
    let mut sent = asked(&server, SEARCH, "q").await;
    sent.sort();
    assert_eq!(sent, ["quux programming language", README], "one extra search");
    assert!(asked(&server, LOOKUP, "url").await.is_empty(), "three words are no owner and name");
}

/// Stars alone lift nobody: the name must be a telling word of the search, and
/// the project must say of itself what the other words ask for.
#[tokio::test]
async fn a_famous_project_that_is_something_else_is_not_added() {
    let server = server().await;
    github(&server, "quux chart library", lists()).await;
    let hits = vec![
        repo("acme/quux", 200_000, "Build user interfaces", &["frontend"]),
        repo("acme/chartist", 90_000, "quux chart library", &[]),
        repo("acme/library", 90_000, "a quux chart", &[]),
        repo("small/chart", 20, "a quux chart library", &[]),
    ];
    github(&server, "quux chart library in:readme", hits).await;
    let out = search(&server, json!({"query": "quux chart library"})).await;
    assert_eq!(repos(&out).len(), 4, "{out}");
    assert!(repos(&out).iter().all(|r| !r.starts_with("acme/") && !r.starts_with("small/")), "{out}");
}

#[tokio::test]
async fn a_failed_readme_search_keeps_the_other_rows_and_is_named() {
    let server = server().await;
    github(&server, "quux programming language", lists()).await;
    answer(&server, SEARCH, "q", README, ResponseTemplate::new(500)).await;
    let out = search(&server, json!({"query": "quux programming language"})).await;
    assert_eq!(repos(&out).len(), 4, "{out}");
    assert_eq!(out["partial"], json!(true), "{out}");
    assert!(out["incomplete"].as_str().unwrap().contains("README"), "{out}");
    assert_eq!(asked(&server, SEARCH, "q").await.len(), 2, "the extra search is not repeated");
}

/// GitHub refuses a search that starts with `@`.
#[tokio::test]
async fn an_at_sign_is_left_out_of_the_readme_search() {
    let server = server().await;
    github(&server, "acme quux parser", lists()).await;
    search(&server, json!({"query": "@acme quux parser"})).await;
    let mut sent = asked(&server, SEARCH, "q").await;
    sent.sort();
    assert_eq!(sent, ["acme quux parser", "acme quux parser in:readme"]);
}

#[tokio::test]
async fn a_readme_search_github_did_not_finish_is_named_and_its_rows_kept() {
    let server = server().await;
    github(&server, "quux programming language", lists()).await;
    let famous = repo("acme/quux", 19000, "A fast one", &["programming-language"]);
    let body = json!({"total_count": 1, "incomplete_results": true, "items": [famous]});
    answer(&server, SEARCH, "q", README, ResponseTemplate::new(200).set_body_json(body)).await;
    let out = search(&server, json!({"query": "quux programming language"})).await;
    assert_eq!(repos(&out)[0], "acme/quux", "{out}");
    assert_eq!(out["partial"], json!(true), "{out}");
    assert!(out["incomplete"].as_str().unwrap().contains("README"), "{out}");
}

#[tokio::test]
async fn an_order_or_a_topic_that_a_look_up_cannot_follow_goes_without() {
    let server = server().await;
    search(&server, json!({"query": "quux programming language", "sort": "stars"})).await;
    search(&server, json!({"query": "acme quux", "topic": "tool"})).await;
    assert!(asked(&server, LOOKUP, "url").await.is_empty());
    assert!(!asked(&server, SEARCH, "q").await.iter().any(|q| q.contains("in:readme")));
}

/// GitHub puts a project first that its README is about. Further down it only
/// has the words somewhere.
#[tokio::test]
async fn only_the_first_rows_of_the_readme_search_count() {
    let server = server().await;
    github(&server, "quux programming language", lists()).await;
    let mut hits: Vec<Value> = (0..3).map(|i| repo(&format!("some/list{i}"), 9000, "a list", &[])).collect();
    hits.push(repo("acme/quux", 19000, "A fast one", &["programming-language"]));
    github(&server, README, hits).await;
    let out = search(&server, json!({"query": "quux programming language"})).await;
    assert_eq!(repos(&out).len(), 4, "{out}");
}

/// The extra search never takes a permit the searches themselves may need.
#[tokio::test]
async fn the_extra_search_is_left_out_when_few_searches_are_left() {
    let server = server().await;
    let mut config = LiveEngineConfig::all_at(server.uri());
    config.uncapped_limiters = false;
    config.github_token = None;
    let engine = tokio::task::spawn_blocking(move || std::sync::Arc::new(LiveEngine::with_config(config))).await.unwrap();
    for i in 0..6 {
        let q = format!("quux{i} programming language");
        github(&server, &q, lists()).await;
        let engine = engine.clone();
        let out = tokio::task::spawn_blocking(move || {
            call_tool(&*engine, "oss_search_repos", Some(json!({"query": q}))).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(repos(&out).len(), 4, "call {i}: {out}");
        assert_eq!(out["partial"], json!(false), "call {i}: {out}");
    }
    let sent = asked(&server, SEARCH, "q").await;
    let extra = sent.iter().filter(|q| q.ends_with("in:readme")).count();
    assert_eq!((sent.len() - extra, extra), (6, 2), "half of the ten stay for others: {sent:?}");
}

#[tokio::test]
async fn deliberate_searches_get_no_look_up() {
    for query in ["\"acme quux\"", "acme/quux", "user:acme quux", "quux", "\"quux programming\" language", "a b; c d"] {
        let server = server().await;
        search(&server, json!({"query": query})).await;
        assert!(asked(&server, LOOKUP, "url").await.is_empty(), "{query}");
        assert!(!asked(&server, SEARCH, "q").await.iter().any(|q| q.contains("in:readme")), "{query}");
    }
}
