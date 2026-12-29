//! A code search row shows the line that matches, a phrase is searched as a
//! phrase, and a source that is too slow is named instead of waited for.
//! Made-up rows in the shape the real sources answer; no live network.

use std::sync::Arc;
use std::time::{Duration, Instant};

use oss_core::{call_tool, SearchEngine, ToolError};
use oss_index::TrigramIndex;
use oss_live::hotset::{HotsetEngine, MergedEngine};
use oss_live::{LiveEngine, LiveEngineConfig};
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

type Engine = Arc<dyn SearchEngine>;

async fn live(server: &MockServer) -> Engine {
    let config = LiveEngineConfig::all_at(server.uri());
    tokio::task::spawn_blocking(move || Arc::new(LiveEngine::with_config(config))).await.unwrap()
}

async fn ask(engine: &Engine, args: Value) -> Result<Value, ToolError> {
    let engine = engine.clone();
    tokio::task::spawn_blocking(move || call_tool(&*engine, "oss_search_code", Some(args)))
        .await
        .unwrap()
}

async fn search(server: &MockServer, args: Value) -> Value {
    ask(&live(server).await, args).await.unwrap()
}

/// (repository, path, fragments) as GitHub code search answers.
fn github_answer(files: &[(&str, &str, &[&str])]) -> ResponseTemplate {
    let items: Vec<Value> = files
        .iter()
        .map(|(repo, file, fragments)| {
            json!({
                "name": file.rsplit('/').next().unwrap(),
                "path": file,
                "html_url": format!("https://github.com/{repo}/blob/{SHA}/{file}"),
                "repository": {"full_name": repo},
                "score": 1.0,
                "text_matches": fragments.iter().map(|f| json!({
                    "object_type": "FileContent", "property": "content", "fragment": f, "matches": []
                })).collect::<Vec<_>>()
            })
        })
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({
        "total_count": items.len(), "incomplete_results": false, "items": items
    }))
}

async fn github(server: &MockServer, answer: ResponseTemplate) {
    Mock::given(method("GET")).and(path("/search/code")).respond_with(answer).mount(server).await;
}

/// The whole file, where GitHub serves it as plain text.
async fn raw_file(server: &MockServer, repo: &str, file: &str, answer: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(format!("/{repo}/{SHA}/{file}")))
        .respond_with(answer)
        .mount(server)
        .await;
}

fn grep_answer(text: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "jsonrpc": "2.0", "id": 2, "result": {"content": [{"type": "text", "text": text}], "isError": false}
    }))
}

async fn grep(server: &MockServer, answer: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(answer)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": {}})))
        .with_priority(200)
        .mount(server)
        .await;
}

fn sourcegraph_events(events: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(format!("{events}event: done\ndata: {{}}\n\n"))
}

/// One file; `line_number` counts from 0, as Sourcegraph does.
fn sourcegraph_match(repo: &str, file: &str, line: &str, line_number: u64) -> ResponseTemplate {
    let hits = json!([{
        "type": "content", "path": file, "repository": format!("github.com/{repo}"), "commit": SHA,
        "lineMatches": [{"line": line, "lineNumber": line_number, "offsetAndLengths": [[0, 1]]}]
    }]);
    sourcegraph_events(&format!("event: matches\ndata: {hits}\n\n"))
}

async fn sourcegraph(server: &MockServer, answer: ResponseTemplate) {
    Mock::given(method("GET")).and(path("/.api/search/stream")).respond_with(answer).mount(server).await;
}

const NOTHING: &str = "No results found for your query.";

/// The sources a test does not care about find nothing.
async fn others_find_nothing(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/search/code"))
        .respond_with(github_answer(&[]))
        .with_priority(100)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(grep_answer(NOTHING))
        .with_priority(100)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": {}})))
        .with_priority(200)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/.api/search/stream"))
        .respond_with(sourcegraph_events(""))
        .with_priority(100)
        .mount(server)
        .await;
}

fn status<'a>(out: &'a Value, backend: &str) -> &'a Value {
    out["backend_status"].as_array().unwrap().iter().find(|s| s["backend"] == json!(backend)).unwrap()
}

fn detail(out: &Value, backend: &str) -> String {
    status(out, backend)["detail"].as_str().unwrap_or_default().to_string()
}

async fn sent_queries(server: &MockServer, to: &str) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == to)
        .map(|r| r.url.query_pairs().find(|(k, _)| k == "q").unwrap().1.to_string())
        .collect()
}

async fn sent_to_grep(server: &MockServer) -> Vec<(String, bool)> {
    let requests = server.received_requests().await.unwrap();
    let calls = requests.iter().filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok());
    calls
        .filter(|b| b["method"] == json!("tools/call"))
        .map(|b| {
            let args = &b["params"]["arguments"];
            (args["query"].as_str().unwrap().to_string(), args["useRegexp"].as_bool().unwrap())
        })
        .collect()
}

const FILE: &str = "// Copyright the zorblat authors\nuse std::io;\n\n/// Starts one.\npub fn spawn_zorb(n: u8) {}\n";
const FRAGMENT: &str = "use std::io;\n\n/// Starts one.\npub fn spawn_zorb(n: u8) {}";

// ------------------------------------------------------------ the matching line

#[tokio::test]
async fn github_row_shows_the_matching_line_with_its_number() {
    let server = MockServer::start().await;
    github(&server, github_answer(&[("acme/zorblat", "src/a.rs", &["// Copyright", FRAGMENT])])).await;
    raw_file(&server, "acme/zorblat", "src/a.rs", ResponseTemplate::new(200).set_body_string(FILE)).await;
    others_find_nothing(&server).await;

    let out = search(&server, json!({"probes": ["spawn_zorb"]})).await;
    assert_eq!(
        out["results"][0]["sample_evidence"],
        json!("src/a.rs:5 pub fn spawn_zorb(n: u8) {} <- probe 'spawn_zorb'")
    );
    let out = search(&server, json!({"probes": ["SPAWN_ZORB"], "mode": "snippets"})).await;
    let row = &out["results"][0];
    assert_eq!(row["snippet"], json!("pub fn spawn_zorb(n: u8) {}"));
    assert_eq!(row["match_line"], json!(5));
    assert_eq!(row["locator"], json!("src/a.rs:5"));
    assert_eq!(row["path"], json!("src/a.rs"));
}

#[tokio::test]
async fn row_without_a_line_number_says_so() {
    let server = MockServer::start().await;
    github(&server, github_answer(&[("acme/zorblat", "src/a.rs", &[FRAGMENT])])).await;
    raw_file(&server, "acme/zorblat", "src/a.rs", ResponseTemplate::new(503)).await;
    others_find_nothing(&server).await;

    let out = search(&server, json!({"probes": ["spawn_zorb"]})).await;
    assert_eq!(
        out["results"][0]["sample_evidence"],
        json!("src/a.rs (line number unknown) pub fn spawn_zorb(n: u8) {} <- probe 'spawn_zorb'")
    );
    let out = search(&server, json!({"probes": ["spawn_zorb"], "mode": "snippets"})).await;
    let row = &out["results"][0];
    assert_eq!(row["snippet"], json!("pub fn spawn_zorb(n: u8) {}"));
    assert_eq!(row["match_line"], Value::Null);
    assert_eq!(row["locator"], json!("src/a.rs"));
    assert!(row["note"].as_str().unwrap().contains("line number unknown"), "{row}");
}

#[tokio::test]
async fn row_whose_text_cannot_be_shown_says_so() {
    let server = MockServer::start().await;
    let elsewhere: &[&str] = &["// Copyright the zorblat authors"];
    github(&server, github_answer(&[("acme/zorblat", "src/a.rs", elsewhere)])).await;
    others_find_nothing(&server).await;

    let out = search(&server, json!({"probes": ["spawn_zorb"]})).await;
    let text = out["results"][0]["sample_evidence"].as_str().unwrap();
    assert!(text.starts_with("src/a.rs (matching line not shown"), "{text}");
    assert!(!text.contains("Copyright"), "a line that does not match is no evidence: {text}");
    let out = search(&server, json!({"probes": ["spawn_zorb"], "mode": "snippets"})).await;
    let row = &out["results"][0];
    assert_eq!(row["snippet"], Value::Null);
    assert!(row["note"].as_str().unwrap().contains("matching line not shown"), "{row}");
}

/// GitHub names the file but sends another part of it.
#[tokio::test]
async fn matching_line_is_found_in_the_file_when_the_source_sent_another_part() {
    let server = MockServer::start().await;
    github(&server, github_answer(&[("acme/zorblat", "src/a.rs", &["// Copyright"])])).await;
    raw_file(&server, "acme/zorblat", "src/a.rs", ResponseTemplate::new(200).set_body_string(FILE)).await;
    others_find_nothing(&server).await;
    for probe in ["spawn_zorb", "/spawn_z[a-z]+\\(/"] {
        let out = search(&server, json!({"probes": [probe], "mode": "snippets"})).await;
        assert_eq!(out["results"][0]["locator"], json!("src/a.rs:5"), "{probe}");
        assert_eq!(out["results"][0]["snippet"], json!("pub fn spawn_zorb(n: u8) {}"), "{probe}");
    }
}

#[tokio::test]
async fn slow_file_does_not_hold_the_answer() {
    let server = MockServer::start().await;
    github(&server, github_answer(&[("acme/zorblat", "src/a.rs", &[FRAGMENT])])).await;
    let slow = ResponseTemplate::new(200).set_body_string(FILE).set_delay(Duration::from_secs(60));
    raw_file(&server, "acme/zorblat", "src/a.rs", slow).await;
    others_find_nothing(&server).await;
    let engine = live(&server).await;
    let start = Instant::now();
    let out = ask(&engine, json!({"probes": ["spawn_zorb"]})).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(7), "took {:?}", start.elapsed());
    let text = out["results"][0]["sample_evidence"].as_str().unwrap();
    assert!(text.contains("(line number unknown) pub fn spawn_zorb"), "{text}");
}

/// The host of the files turns some requests away when it is busy.
#[tokio::test]
async fn file_turned_away_once_is_asked_for_again() {
    let server = MockServer::start().await;
    github(&server, github_answer(&[("acme/zorblat", "src/a.rs", &[FRAGMENT])])).await;
    Mock::given(method("GET"))
        .and(path(format!("/acme/zorblat/{SHA}/src/a.rs")))
        .respond_with(ResponseTemplate::new(503).set_body_string("Backend.max_conn reached"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    raw_file(&server, "acme/zorblat", "src/a.rs", ResponseTemplate::new(200).set_body_string(FILE)).await;
    others_find_nothing(&server).await;
    let out = search(&server, json!({"probes": ["spawn_zorb"], "mode": "snippets"})).await;
    assert_eq!(out["results"][0]["match_line"], json!(5), "{}", out["results"][0]);
}

#[tokio::test]
async fn grep_app_row_shows_the_matching_line_of_the_right_snippet() {
    let server = MockServer::start().await;
    let text = "Repository: acme/zorblat\nPath: src/b.rs\nURL: https://github.com/acme/zorblat/blob/main/src/b.rs\nLicense: Unknown\n\nSnippets:\n--- Snippet 1 (Line 39) ---\n\nstruct S {\n  int x;\n\n--- Snippet 2 (Line 168) ---\n// first\n  let z = spawn_zorb(3);\n\n";
    grep(&server, grep_answer(text)).await;
    others_find_nothing(&server).await;
    let out = search(&server, json!({"probes": ["spawn_zorb"]})).await;
    assert_eq!(
        out["results"][0]["sample_evidence"],
        json!("src/b.rs:169 (line may have moved) let z = spawn_zorb(3); <- probe 'spawn_zorb'")
    );
}

#[tokio::test]
async fn sourcegraph_line_numbers_count_from_one() {
    let server = MockServer::start().await;
    sourcegraph(&server, sourcegraph_match("acme/zorblat", "src/c.rs", "  spawn_zorb(4);", 70)).await;
    others_find_nothing(&server).await;
    let out = search(&server, json!({"probes": ["spawn_zorb"], "mode": "snippets"})).await;
    assert_eq!(out["results"][0]["locator"], json!("src/c.rs:71"));
    assert_eq!(out["results"][0]["snippet"], json!("spawn_zorb(4);"));
}

/// The row of a file two sources found carries the better evidence, and the
/// probe it names is the one whose text it shows.
#[tokio::test]
async fn row_of_two_sources_shows_the_one_with_the_line() {
    let server = MockServer::start().await;
    github(&server, github_answer(&[("acme/zorblat", "src/c.rs", &["// Copyright"])])).await;
    sourcegraph(&server, sourcegraph_match("acme/zorblat", "src/c.rs", "spawn_zorb(4);", 6)).await;
    others_find_nothing(&server).await;
    let out = search(&server, json!({"probes": ["absent_probe", "spawn_zorb"], "mode": "snippets"})).await;
    let row = &out["results"][0];
    assert_eq!(row["locator"], json!("src/c.rs:7"));
    assert_eq!(row["probe"], json!("spawn_zorb"));
    assert_eq!(row["backends"], json!(["github", "sourcegraph"]));
}

#[tokio::test]
async fn long_line_is_cut_around_the_match() {
    let server = MockServer::start().await;
    let line = format!("{}spawn_zorb(5){}", "a\u{e9}".repeat(400), "b".repeat(800));
    github(&server, github_answer(&[("acme/zorblat", "min.js", &[&line])])).await;
    others_find_nothing(&server).await;
    let out = search(&server, json!({"probes": ["spawn_zorb"], "mode": "snippets"})).await;
    let shown = out["results"][0]["snippet"].as_str().unwrap();
    assert!(shown.contains("spawn_zorb(5)"), "{shown}");
    assert!(shown.chars().count() <= 210, "{}", shown.chars().count());
}

// ---------------------------------------------------------------------- phrases

#[tokio::test]
async fn phrase_is_searched_as_a_phrase_on_every_source() {
    for probe in ["pub fn spawn_zorb", "\"pub fn spawn_zorb\""] {
        let server = MockServer::start().await;
        github(&server, github_answer(&[("acme/zorblat", "src/a.rs", &[FRAGMENT])])).await;
        raw_file(&server, "acme/zorblat", "src/a.rs", ResponseTemplate::new(200).set_body_string(FILE)).await;
        others_find_nothing(&server).await;
        let out = search(&server, json!({"probes": [probe]})).await;
        assert_eq!(sent_queries(&server, "/search/code").await, ["\"pub fn spawn_zorb\""]);
        let sourcegraph = sent_queries(&server, "/.api/search/stream").await;
        assert!(sourcegraph[0].starts_with("content:\"pub fn spawn_zorb\" patternType:literal"), "{sourcegraph:?}");
        assert_eq!(sent_to_grep(&server).await, [("pub fn spawn_zorb".to_string(), false)]);
        let text = out["results"][0]["sample_evidence"].as_str().unwrap();
        assert!(text.starts_with("src/a.rs:5 pub fn spawn_zorb(n: u8) {}"), "{text}");
    }
}

/// GitHub ignores punctuation, so quotes inside a phrase are of no use to it.
#[tokio::test]
async fn quotes_inside_a_phrase_do_not_end_it() {
    let server = MockServer::start().await;
    others_find_nothing(&server).await;
    search(&server, json!({"probes": ["say \"hi\" to \\zorb"], "language": "rust"})).await;
    let sent = sent_queries(&server, "/search/code").await;
    assert_eq!(sent, ["\"say  hi  to  zorb\" language:rust"]);
    assert_eq!(sent_to_grep(&server).await, [("say \"hi\" to \\zorb".to_string(), false)]);
}

#[tokio::test]
async fn answer_says_that_github_cannot_search_phrases_exactly_or_regexes() {
    let server = MockServer::start().await;
    others_find_nothing(&server).await;
    let out = search(&server, json!({"probes": ["pub fn spawn_zorb"]})).await;
    assert!(detail(&out, "github").contains("ignores punctuation"), "{}", out["backend_status"]);
    let out = search(&server, json!({"probes": ["/spawn_z[a-z]+/"]})).await;
    assert!(detail(&out, "github").contains("no regex search"), "{}", out["backend_status"]);
    let out = search(&server, json!({"probes": ["spawn_zorb"]})).await;
    assert_eq!(detail(&out, "github"), "");
}

#[tokio::test]
async fn plain_probe_next_to_a_regex_stays_plain() {
    let server = MockServer::start().await;
    others_find_nothing(&server).await;
    search(&server, json!({"probes": ["spawn_zorb(", "/spawn_z[a-z]+/"]})).await;
    assert_eq!(
        sent_to_grep(&server).await,
        [("spawn_zorb(".to_string(), false), ("spawn_z[a-z]+".to_string(), true)]
    );
    let sent = sent_queries(&server, "/.api/search/stream").await;
    assert!(sent[0].contains("patternType:literal"), "{sent:?}");
    assert!(sent[1].contains("patternType:regexp"), "{sent:?}");
}

// ---------------------------------------------------------------- one owner only

/// `vercel/` is what the tool's own description offers: every source gets it,
/// and a row of another owner is not shown.
#[tokio::test]
async fn owner_filter_reaches_every_source() {
    for filter in ["vercel/", "vercel"] {
        let server = MockServer::start().await;
        let found: &[(&str, &str, &[&str])] =
            &[("Vercel/one", "1.rs", &["spawn_zorb"]), ("notvercel/two", "2.rs", &["spawn_zorb"])];
        github(&server, github_answer(found)).await;
        others_find_nothing(&server).await;

        let out = search(&server, json!({"probes": ["spawn_zorb"], "repo_filter": filter})).await;

        assert_eq!(sent_queries(&server, "/search/code").await, ["spawn_zorb user:vercel"], "{filter}");
        let sourcegraph = sent_queries(&server, "/.api/search/stream").await;
        assert!(sourcegraph[0].contains(r"repo:^github\.com/vercel/"), "{filter}: {sourcegraph:?}");
        let requests = server.received_requests().await.unwrap();
        let bodies = requests.iter().filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok());
        let grep_repos: Vec<Value> = bodies
            .filter(|b| b["method"] == json!("tools/call"))
            .map(|b| b["params"]["arguments"]["repo"].clone())
            .collect();
        assert_eq!(grep_repos, [json!("vercel/")], "{filter}");
        let rows = out["results"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{filter}: {rows:?}");
        assert!(rows[0].to_string().contains("Vercel/one"), "{filter}: {rows:?}");
    }
}

/// The filter as it is told to callers: an owner or one whole repository, in
/// any case. Every source gets it, and rows of other repositories stay out.
#[tokio::test]
async fn repository_filter_means_that_repository_only() {
    let server = MockServer::start().await;
    let found = |repo: &str| sourcegraph_match(repo, "3.rs", "spawn_zorb", 0);
    sourcegraph(&server, found("acme/three-native")).await;
    others_find_nothing(&server).await;
    let out = search(&server, json!({"probes": ["spawn_zorb"], "repo_filter": " Acme/Three "})).await;
    assert_eq!(out["results"], json!([]), "a part of a name is not the name");
    assert_eq!(sent_queries(&server, "/search/code").await, ["spawn_zorb repo:Acme/Three"]);
    let sent = sent_queries(&server, "/.api/search/stream").await;
    assert!(sent[0].contains(r"repo:^github\.com/Acme/Three$"), "{sent:?}");
}

/// Anything else would search everywhere, or go to a source as its syntax.
#[tokio::test]
async fn unusable_repository_filter_is_refused() {
    let server = MockServer::start().await;
    others_find_nothing(&server).await;
    let engine = live(&server).await;
    for filter in ["/", "//", "a/b/c", "/vercel", "foo bar", "vercel language:rust", "a/b*"] {
        let refused = ask(&engine, json!({"probes": ["spawn_zorb"], "repo_filter": filter})).await;
        let error = refused.expect_err(filter).to_json().to_string();
        assert!(error.contains("repo_filter") && error.contains("vercel/"), "{filter}: {error}");
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn local_index_takes_the_whole_owner_name_too() {
    let server = MockServer::start().await;
    others_find_nothing(&server).await;
    let text = "fn spawn_zorb() {}\n";
    let files = [("openai/x", "a.rs", text), ("ai/y", "b.rs", text), ("ai/yy", "b.rs", text), ("other/main", "c.rs", text)];
    for (filter, wanted) in [("ai/", vec!["ai/y", "ai/yy"]), ("AI", vec!["ai/y", "ai/yy"]), ("ai/Y", vec!["ai/y"])] {
        let dir = tempfile::tempdir().unwrap();
        let engine = merged(&server, local(&dir, &files)).await;
        let args = json!({"probes": ["spawn_zorb"], "mode": "repos", "repo_filter": filter});
        let out = ask(&engine, args).await.unwrap();
        let mut repos: Vec<&str> = out["results"].as_array().unwrap().iter().map(|r| r["repo"].as_str().unwrap()).collect();
        repos.sort();
        assert_eq!(repos, wanted, "{filter}");
    }
}

/// The same search made anew in between must not change what an older cursor
/// goes on with.
#[tokio::test]
async fn cursor_goes_on_with_the_answers_it_was_made_from() {
    let server = MockServer::start().await;
    let repos = |names: &[&str]| -> ResponseTemplate {
        let files: Vec<(&str, &str, &[&str])> = names.iter().map(|n| (*n, "1.rs", &["spawn_zorb"][..])).collect();
        github_answer(&files)
    };
    let get = |answer: ResponseTemplate| Mock::given(method("GET")).and(path("/search/code")).respond_with(answer);
    get(repos(&["acme/one", "acme/two", "acme/three"])).up_to_n_times(1).with_priority(1).mount(&server).await;
    get(repos(&["acme/a", "acme/b", "acme/one", "acme/two", "acme/three"])).with_priority(2).mount(&server).await;
    others_find_nothing(&server).await;
    let engine = live(&server).await;
    let args = json!({"probes": ["spawn_zorb"], "mode": "repos", "limit": 1});
    let first = ask(&engine, args.clone()).await.unwrap();
    let anew = ask(&engine, args.clone()).await.unwrap();
    for (start, wanted) in [(first, vec!["acme/one", "acme/two", "acme/three"]),
                            (anew, vec!["acme/a", "acme/b", "acme/one", "acme/two", "acme/three"])] {
        let (mut seen, mut page) = (Vec::new(), start);
        loop {
            seen.push(page["results"][0]["repo"].as_str().unwrap().to_string());
            if page["next_cursor"].is_null() {
                break;
            }
            let mut next = args.clone();
            next["cursor"] = page["next_cursor"].clone();
            page = ask(&engine, next).await.unwrap();
        }
        // Equally good repositories come by name.
        let mut wanted = wanted;
        wanted.sort();
        seen.sort();
        assert_eq!(seen, wanted);
    }
}

async fn names_to_the_end(engine: &Engine, args: &Value, mut page: Value) -> Vec<String> {
    let mut names = Vec::new();
    loop {
        names.extend(page["results"].as_array().unwrap().iter().map(|r| r["path"].as_str().unwrap().to_string()));
        if page["next_cursor"].is_null() {
            return names;
        }
        let mut next = args.clone();
        next["cursor"] = page["next_cursor"].clone();
        page = ask(engine, next).await.unwrap();
    }
}

/// The same, when only a later page of GitHub has other files now.
#[tokio::test]
async fn cursor_keeps_the_later_pages_it_was_made_from() {
    let server = MockServer::start().await;
    let files = |names: Vec<String>| {
        let items: Vec<Value> = names
            .iter()
            .map(|n| json!({"name": n, "path": n, "html_url": format!("https://github.com/acme/one/blob/{SHA}/{n}"),
                "repository": {"full_name": format!("acme/{n}")}, "score": 1.0,
                "text_matches": [{"object_type": "FileContent", "property": "content", "fragment": "spawn_zorb", "matches": []}]}))
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({"total_count": 160, "incomplete_results": false, "items": items}))
    };
    let names = |prefix: &str, range: std::ops::Range<usize>| range.map(|i| format!("{prefix}{i:03}.rs")).collect::<Vec<_>>();
    let page = |n: &str, answer: ResponseTemplate| {
        Mock::given(method("GET")).and(path("/search/code")).and(wiremock::matchers::query_param("page", n)).respond_with(answer)
    };
    page("1", files(names("a", 0..100))).mount(&server).await;
    page("2", files(names("b", 0..60))).up_to_n_times(1).with_priority(1).mount(&server).await;
    let changed = [names("new", 0..10), names("b", 0..60)].concat();
    page("2", files(changed)).with_priority(2).mount(&server).await;
    others_find_nothing(&server).await;
    let engine = live(&server).await;
    let args = json!({"probes": ["spawn_zorb"], "limit": 40, "mode": "snippets"});

    let mut names_seen = Vec::new();
    let mut at = ask(&engine, args.clone()).await.unwrap();
    // Up to the first page of the second group.
    loop {
        let later = at["results"][0]["path"].as_str().unwrap().starts_with('b');
        if later {
            break;
        }
        names_seen.extend(at["results"].as_array().unwrap().iter().map(|r| r["path"].as_str().unwrap().to_string()));
        let mut next = args.clone();
        next["cursor"] = at["next_cursor"].clone();
        at = ask(&engine, next).await.unwrap();
    }
    ask(&engine, args.clone()).await.unwrap();
    names_seen.extend(names_to_the_end(&engine, &args, at).await);
    assert_eq!(names_seen, [names("a", 0..100), names("b", 0..60)].concat());
}

/// A search starts from the answers it has just got, not from those that an
/// older cursor with the same number fetched again in between.
#[tokio::test]
async fn search_made_anew_uses_its_own_answers() {
    let list = |range: std::ops::Range<usize>| range.map(|i| format!("a{i:03}.rs")).collect::<Vec<_>>();
    let answer = |names: &[String]| {
        let repos: Vec<String> = names.iter().map(|n| format!("acme/{n}")).collect();
        let files: Vec<(&str, &str, &[&str])> = names.iter().zip(&repos).map(|(n, repo)| (repo.as_str(), n.as_str(), &["spawn_zorb"][..])).collect();
        github_answer(&files)
    };
    let args = json!({"probes": ["spawn_zorb"], "limit": 40, "mode": "snippets"});
    let server = MockServer::start().await;
    github(&server, answer(&list(0..60))).await;
    others_find_nothing(&server).await;
    let mut older = args.clone();
    older["cursor"] = ask(&live(&server).await, args.clone()).await.unwrap()["next_cursor"].clone();

    for changed in [list(5..60), [list(500..505), list(0..60)].concat()] {
        let restarted = live(&server).await;
        server.reset().await;
        github(&server, answer(&changed)).await;
        others_find_nothing(&server).await;
        // Refused or not, it may leave its answers behind.
        let _ = ask(&restarted, older.clone()).await;
        server.reset().await;
        github(&server, answer(&list(0..60))).await;
        others_find_nothing(&server).await;
        let first = ask(&restarted, args.clone()).await.unwrap();
        assert_eq!(names_to_the_end(&restarted, &args, first).await, list(0..60));
    }
}

/// The same, when a source that found nothing fails the second time.
#[tokio::test]
async fn cursor_does_not_take_over_a_failure_of_the_same_search_made_anew() {
    let server = MockServer::start().await;
    let names: Vec<String> = (0..60).map(|i| format!("a{i:03}.rs")).collect();
    let repos: Vec<String> = names.iter().map(|n| format!("acme/{n}")).collect();
    let files: Vec<(&str, &str, &[&str])> = names.iter().zip(&repos).map(|(n, repo)| (repo.as_str(), n.as_str(), &["spawn_zorb"][..])).collect();
    github(&server, github_answer(&files)).await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(grep_answer(NOTHING))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    grep(&server, ResponseTemplate::new(500)).await;
    others_find_nothing(&server).await;
    let engine = live(&server).await;
    let args = json!({"probes": ["spawn_zorb"], "limit": 40, "mode": "snippets"});
    let first = ask(&engine, args.clone()).await.unwrap();
    assert!(first["next_cursor"].is_string(), "{first}");
    let anew = ask(&engine, args.clone()).await.unwrap();
    assert_ne!(status(&anew, "grep.app")["status"], "ok", "the second answer must have failed");
    assert_eq!(names_to_the_end(&engine, &args, first).await, names);
}

/// An index from before 0.6.0 has `zod` where it should have `colinhacks/zod`.
#[tokio::test]
async fn local_index_without_owner_names_says_what_it_left_out() {
    let server = MockServer::start().await;
    others_find_nothing(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = merged(&server, local(&dir, &[("zod", "a.ts", "spawn_zorb();\n")])).await;
    for (filter, rows, told) in [("zod", 1, false), ("colinhacks/zod", 0, true), ("colinhacks/", 0, true), ("acme/other", 0, false)] {
        let out = ask(&engine, json!({"probes": ["spawn_zorb"], "repo_filter": filter})).await.unwrap();
        assert_eq!(out["results"].as_array().unwrap().len(), rows, "{filter}");
        let index = status(&out, "local_index");
        let detail = index["detail"].as_str().unwrap();
        assert_eq!(index["status"] == "degraded" && detail.contains("hotset build"), told, "{filter}: {index}");
        assert_eq!(out["partial"] == true, told, "{filter}: {out}");
    }
}

// ----------------------------------------------------------------- slow sources

const HANGS: Duration = Duration::from_secs(120);

/// Every source in turn hangs, with two probes: the answer comes within the
/// limit, has the rows of the others, and names the one left out.
#[tokio::test]
async fn source_that_hangs_is_named_and_not_waited_for() {
    for slow in ["github", "grep.app", "sourcegraph"] {
        let server = MockServer::start().await;
        let answer = |name: &str, answer: ResponseTemplate| {
            if name == slow { answer.set_delay(HANGS) } else { answer }
        };
        github(&server, answer("github", github_answer(&[("acme/one", "1.rs", &["spawn_zorb spawn_blarg"])]))).await;
        grep(&server, answer("grep.app", grep_answer("Repository: acme/two\nPath: 2.rs\n--- Snippet 1 (Line 3) ---\nspawn_zorb spawn_blarg\n"))).await;
        sourcegraph(&server, answer("sourcegraph", sourcegraph_match("acme/three", "3.rs", "spawn_zorb spawn_blarg", 0))).await;

        // Not timed: building the engine, and its web client at the first
        // call, takes seconds on a busy machine.
        let engine = live(&server).await;
        let first = engine.clone();
        let _ = tokio::task::spawn_blocking(move || call_tool(&*first, "oss_repo_tree", Some(json!({"repo": "acme/none"})))).await.unwrap();
        let start = Instant::now();
        let out = ask(&engine, json!({"probes": ["spawn_zorb", "spawn_blarg"]})).await.unwrap();
        let took = start.elapsed();
        assert!(took < Duration::from_secs(9), "{slow}: took {took:?}");
        let asked = match slow {
            "github" => sent_queries(&server, "/search/code").await.len(),
            "sourcegraph" => sent_queries(&server, "/.api/search/stream").await.len(),
            _ => sent_to_grep(&server).await.len(),
        };
        assert_eq!(asked, 1, "{slow}: asked again after it was too slow");
        assert_eq!(out["results"].as_array().unwrap().len(), 2, "{slow}");
        assert_eq!(status(&out, slow)["status"], json!("error"), "{slow}");
        let told = detail(&out, slow);
        assert!(told.starts_with("too slow: no answer within 5 s"), "{slow}: {told}");
        let incomplete = out["incomplete"].as_str().unwrap();
        assert!(incomplete.contains(slow) && incomplete.contains("wait_seconds: 30"), "{slow}: {incomplete}");
        for name in ["github", "grep.app", "sourcegraph"].iter().filter(|n| **n != slow) {
            assert_eq!(status(&out, name)["status"], json!("ok"), "{slow}: {name}");
        }
    }
}

/// Failed answers take time too: five of them are not five waits.
#[tokio::test]
async fn source_that_fails_slowly_for_every_probe_is_cut_off() {
    let server = MockServer::start().await;
    sourcegraph(&server, ResponseTemplate::new(504).set_delay(Duration::from_secs(4))).await;
    others_find_nothing(&server).await;
    let engine = live(&server).await;
    let start = Instant::now();
    let probes = ["zorb_one", "zorb_two", "zorb_three", "zorb_four", "zorb_five"];
    let out = ask(&engine, json!({"probes": probes})).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(13), "took {:?}", start.elapsed());
    assert_eq!(status(&out, "sourcegraph")["status"], json!("error"));
}

/// The usual case: GitHub and grep.app have nothing, Sourcegraph is slow.
#[tokio::test]
async fn nothing_found_is_not_final_while_a_source_was_left_out() {
    let server = MockServer::start().await;
    sourcegraph(&server, ResponseTemplate::new(200).set_delay(HANGS)).await;
    others_find_nothing(&server).await;
    let engine = live(&server).await;
    for mode in ["repos", "snippets"] {
        for format in ["concise", "detailed"] {
            let args = json!({"probes": ["spawn_zorb"], "mode": mode, "response_format": format});
            let out = ask(&engine, args).await.unwrap();
            assert_eq!((&out["results"], &out["partial"]), (&json!([]), &json!(true)));
            let told = out["incomplete"].as_str().unwrap();
            for part in ["incomplete", "sourcegraph", "too slow", "wait_seconds: 30", "before concluding something does not exist"] {
                assert!(told.contains(part), "{part}: {told}");
            }
        }
    }
}

/// Rows were shown already: starting over would cost them.
#[tokio::test]
async fn slow_later_page_is_asked_for_with_the_same_cursor() {
    let server = MockServer::start().await;
    github(&server, ResponseTemplate::new(200).set_delay(HANGS)).await;
    others_find_nothing(&server).await;
    let args = json!({"probes": ["spawn_zorb"], "mode": "snippets", "cursor": "off:0:group:2:after:100"});
    let out = search(&server, args).await;
    let told = detail(&out, "github");
    assert!(told.contains("pass the same cursor again with wait_seconds: 30"), "{told}");
    assert!(!told.contains("start over"), "{told}");
}

/// What the answer says to do does bring the rows, also over 10 seconds.
#[tokio::test]
async fn waiting_longer_brings_the_rows_of_a_slow_source() {
    let server = MockServer::start().await;
    let late = Duration::from_secs(12);
    github(&server, github_answer(&[("acme/one", "1.rs", &["spawn_zorb"])]).set_delay(late)).await;
    sourcegraph(&server, sourcegraph_match("acme/three", "3.rs", "spawn_zorb", 0).set_delay(late)).await;
    others_find_nothing(&server).await;
    let engine = live(&server).await;
    let out = ask(&engine, json!({"probes": ["spawn_zorb"]})).await.unwrap();
    assert_eq!(out["results"], json!([]));
    assert!(out["incomplete"].is_string(), "not the same as nothing found: {out}");
    let out = ask(&engine, json!({"probes": ["spawn_zorb"], "wait_seconds": 30})).await.unwrap();
    assert_eq!(out["results"].as_array().unwrap().len(), 2, "{}", out["backend_status"]);
    assert_eq!(out["incomplete"], Value::Null);
}

#[tokio::test]
async fn wait_seconds_has_bounds() {
    let server = MockServer::start().await;
    others_find_nothing(&server).await;
    for wait in [0, 51] {
        let err = ask(&live(&server).await, json!({"probes": ["spawn_zorb"], "wait_seconds": wait})).await.unwrap_err();
        let err = err.to_json().to_string();
        assert!(err.contains("wait_seconds") && err.contains("1 to 50"), "{err}");
    }
}

/// Paging goes on without the slow source, and every page says so.
#[tokio::test]
async fn walk_goes_on_without_the_slow_source() {
    let server = MockServer::start().await;
    github(&server, github_answer(&[("acme/a", "1.rs", &["spawn_zorb"]), ("acme/b", "2.rs", &["spawn_zorb"])])).await;
    sourcegraph(&server, sourcegraph_match("acme/three", "3.rs", "spawn_zorb", 0).set_delay(HANGS)).await;
    others_find_nothing(&server).await;
    let engine = live(&server).await;
    let first = ask(&engine, json!({"probes": ["spawn_zorb"], "limit": 1})).await.unwrap();
    let start = Instant::now();
    let cursor = first["next_cursor"].clone();
    let second = ask(&engine, json!({"probes": ["spawn_zorb"], "limit": 1, "cursor": cursor})).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(2), "asked the slow source again");
    assert_eq!(second["results"][0]["repo"], json!("acme/b"));
    assert!(second["incomplete"].as_str().unwrap().contains("wait_seconds: 30"), "{}", second["incomplete"]);
}

/// Sourcegraph's own time limit: it answers 200, with an alert and no rows.
#[tokio::test]
async fn time_limit_of_sourcegraph_is_not_nothing_found() {
    let server = MockServer::start().await;
    let events = "event: progress\ndata: {\"done\":true,\"matchCount\":0,\"durationMs\":9770,\"skipped\":[]}\n\nevent: alert\ndata: {\"title\":\"Timed out while searching\",\"description\":\"We weren't able to find any results in 10s.\"}\n\n";
    sourcegraph(&server, sourcegraph_events(events)).await;
    others_find_nothing(&server).await;
    let out = search(&server, json!({"probes": ["spawn_zorb"]})).await;
    assert_eq!(status(&out, "sourcegraph")["status"], json!("error"));
    assert!(detail(&out, "sourcegraph").contains("Timed out while searching"), "{}", out["backend_status"]);
}

// ---------------------------------------------------------- older copies

/// grep.app counts the lines of its own copy but links to the branch, where
/// lines were added since: the number is the one in the linked file.
#[tokio::test]
async fn number_of_an_older_copy_is_corrected_from_the_file() {
    let server = MockServer::start().await;
    let text = "Repository: acme/two\nPath: 2.rs\nURL: https://github.com/acme/two/blob/main/2.rs\n--- Snippet 1 (Line 4) ---\n    spawn_zorb(2);\n";
    grep(&server, grep_answer(text)).await;
    Mock::given(method("GET"))
        .and(path("/acme/two/main/2.rs"))
        .respond_with(ResponseTemplate::new(200).set_body_string("spawn_zorb(1);\n\n\nspawn_zorb(3);\n\nspawn_zorb(2);\n"))
        .mount(&server)
        .await;
    others_find_nothing(&server).await;
    let out = search(&server, json!({"probes": ["spawn_zorb"], "mode": "snippets"})).await;
    let row = &out["results"][0];
    assert_eq!(row["locator"], json!("2.rs:6"), "{row}");
    assert_eq!(row["snippet"], json!("spawn_zorb(2);"));
    assert!(row["note"].is_null(), "{row}");
}

#[tokio::test]
async fn number_of_an_older_copy_that_cannot_be_checked_says_so() {
    let text = "Repository: acme/two\nPath: 2.rs\nURL: https://github.com/acme/two/blob/main/2.rs\n--- Snippet 1 (Line 4) ---\nspawn_zorb(2);\n";
    for file in [ResponseTemplate::new(404), ResponseTemplate::new(200).set_body_string("changed\n")] {
        let server = MockServer::start().await;
        grep(&server, grep_answer(text)).await;
        Mock::given(method("GET")).and(path("/acme/two/main/2.rs")).respond_with(file).mount(&server).await;
        others_find_nothing(&server).await;
        let out = search(&server, json!({"probes": ["spawn_zorb"], "mode": "snippets"})).await;
        let row = &out["results"][0];
        assert_eq!((&row["match_line"], &row["snippet"]), (&json!(4), &json!("spawn_zorb(2);")), "{row}");
        assert!(row["note"].as_str().unwrap_or_default().contains("may have moved"), "{row}");
        let out = search(&server, json!({"probes": ["spawn_zorb"], "mode": "snippets", "response_format": "concise"})).await;
        let row = &out["results"][0];
        assert_eq!(row["match_line"], json!(4), "{row}");
        assert!(row["note"].is_string(), "the warning goes with the number: {row}");
        assert_eq!(row["snippet"], json!("spawn_zorb(2);"));
        let out = search(&server, json!({"probes": ["spawn_zorb"]})).await;
        assert_eq!(
            out["results"][0]["sample_evidence"],
            json!("2.rs:4 (line may have moved) spawn_zorb(2); <- probe 'spawn_zorb'")
        );
    }
}

// ------------------------------------------------------------- local index

fn local(dir: &tempfile::TempDir, files: &[(&str, &str, &str)]) -> HotsetEngine {
    let docs: Vec<(String, String, Vec<u8>)> = files
        .iter()
        .map(|(repo, file, text)| (repo.to_string(), file.to_string(), text.as_bytes().to_vec()))
        .collect();
    let index = dir.path().join("index");
    TrigramIndex::build(docs).unwrap().save(&index).unwrap();
    HotsetEngine::open(&index).unwrap()
}

async fn merged(server: &MockServer, local: HotsetEngine) -> Engine {
    let config = LiveEngineConfig::all_at(server.uri());
    tokio::task::spawn_blocking(move || Arc::new(MergedEngine::new(local, LiveEngine::with_config(config))))
        .await
        .unwrap()
}

/// The local copy of the file is older and lacks the line: its text must not
/// stand next to the line number of the version on GitHub.
#[tokio::test]
async fn row_of_a_source_never_gets_the_text_of_the_local_copy() {
    let server = MockServer::start().await;
    sourcegraph(&server, sourcegraph_match("acme/zorblat", "src/a.rs", "pub fn spawn_zorb() {}", 1)).await;
    others_find_nothing(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = merged(&server, local(&dir, &[("acme/zorblat", "src/a.rs", "// old\n// older\n// oldest\n")])).await;
    let out = ask(&engine, json!({"probes": ["spawn_zorb"], "mode": "snippets"})).await.unwrap();
    let row = &out["results"][0];
    assert_eq!(row["locator"], json!("src/a.rs:2"), "{row}");
    assert_eq!(row["snippet"], json!("pub fn spawn_zorb() {}"));
    assert!(row["lines"].is_null(), "{row}");
}

/// Both have the file: the line shown is the one of the linked version.
#[tokio::test]
async fn line_of_a_source_beats_the_one_of_the_local_copy() {
    let server = MockServer::start().await;
    sourcegraph(&server, sourcegraph_match("acme/zorblat", "src/a.rs", "pub fn spawn_zorb(n: u8) {}", 6)).await;
    others_find_nothing(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = merged(&server, local(&dir, &[("acme/zorblat", "src/a.rs", "pub fn spawn_zorb() {}\n")])).await;
    let out = ask(&engine, json!({"probes": ["spawn_zorb"], "mode": "snippets"})).await.unwrap();
    let row = &out["results"][0];
    assert_eq!(row["backends"], json!(["local_index", "sourcegraph"]), "{row}");
    assert_eq!((&row["locator"], &row["match_line"]), (&json!("src/a.rs:7"), &json!(7)), "{row}");
    assert_eq!(row["snippet"], json!("pub fn spawn_zorb(n: u8) {}"));
    assert!(row["note"].is_null() && row["lines"].is_null() && row["_lookup"].is_null(), "{row}");
    assert!(!row["url"].as_str().unwrap().contains("/blob/main/"), "{row}");
    let out = ask(&engine, json!({"probes": ["spawn_zorb"]})).await.unwrap();
    assert_eq!(
        out["results"][0]["sample_evidence"],
        json!("src/a.rs:7 pub fn spawn_zorb(n: u8) {} <- probe 'spawn_zorb'")
    );
}

#[tokio::test]
async fn local_row_names_the_probe_its_line_matches() {
    let dir = tempfile::tempdir().unwrap();
    let engine: Engine = Arc::new(local(&dir, &[("acme/zorblat", "a.rs", "fn zorb_loop() {}\nfn blarg_init() {}\n")]));
    let probes = json!(["zorb_loop", "blarg_init"]);
    let out = ask(&engine, json!({"probes": probes})).await.unwrap();
    assert_eq!(out["results"][0]["sample_evidence"], json!("a.rs:1 (line may have moved) fn zorb_loop() {} <- probe 'zorb_loop'"));
    let out = ask(&engine, json!({"probes": probes, "mode": "snippets"})).await.unwrap();
    assert_eq!(out["results"][0]["match_line"], json!(1));
    assert_eq!(out["results"][0]["probe"], json!("zorb_loop"));
    assert_eq!(out["results"][0]["snippet"], json!("fn zorb_loop() {}"));
    assert_eq!(out["results"][0]["locator"], json!("a.rs:1"));
    // The index holds an older copy than the branch the row links to.
    assert_eq!(out["results"][0]["note"], json!("line may have moved"));
}

#[tokio::test]
async fn quoted_probe_counts_once_over_the_local_index_and_the_sources() {
    let server = MockServer::start().await;
    sourcegraph(&server, sourcegraph_match("acme/zorblat", "b.rs", "pub fn spawn_zorb() {}", 1)).await;
    others_find_nothing(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = merged(&server, local(&dir, &[("acme/zorblat", "a.rs", "pub fn spawn_zorb() {}\n")])).await;
    let out = ask(&engine, json!({"probes": ["\"pub fn spawn_zorb\""]})).await.unwrap();
    let row = &out["results"][0];
    assert_eq!(row["hit_files"], json!(2), "{row}");
    assert_eq!(row["probes_hit"], json!(["\"pub fn spawn_zorb\""]), "{row}");
    assert_eq!(row["probe_breadth"], json!(1), "{row}");
}

/// The index cuts long lines at the end, the match can be behind that.
#[tokio::test]
async fn long_local_line_is_cut_around_the_match() {
    let dir = tempfile::tempdir().unwrap();
    let line = format!("{}spawn_zorb();\n", "x ".repeat(400));
    let engine: Engine = Arc::new(local(&dir, &[("acme/zorblat", "a.js", &line)]));
    for (mode, field) in [("repos", "sample_evidence"), ("snippets", "snippet")] {
        let out = ask(&engine, json!({"probes": ["spawn_zorb"], "mode": mode})).await.unwrap();
        let shown = out["results"][0][field].as_str().unwrap();
        assert!(shown.contains("x x spawn_zorb();") && shown.len() < 320, "{mode}: {shown}");
    }
}

// ------------------------------------------- paging over a cut-off answer

/// Sourcegraph's answer with these repositories, complete or not.
fn sourcegraph_repos(repos: &[&str], complete: bool) -> ResponseTemplate {
    let hits: Vec<Value> = repos
        .iter()
        .map(|repo| {
            json!({
                "type": "content", "path": "3.rs", "repository": format!("github.com/{repo}"), "commit": SHA,
                "lineMatches": [{"line": "spawn_zorb", "lineNumber": 0, "offsetAndLengths": [[0, 10]]}]
            })
        })
        .collect();
    let skipped = json!([{"reason": "shard-timeout", "title": "search timed out", "severity": "warn"}]);
    let progress = json!({"done": true, "skipped": if complete { json!([]) } else { skipped }});
    sourcegraph_events(&format!("event: matches\ndata: {}\n\nevent: progress\ndata: {progress}\n\n", json!(hits)))
}

/// The first page from one process, the second from another, which has to ask
/// Sourcegraph again.
async fn second_page_elsewhere(mode: &str, first: ResponseTemplate, again: ResponseTemplate) -> Result<Value, ToolError> {
    let mut args = json!({"probes": ["spawn_zorb"], "mode": mode, "limit": 1});
    let mut answer = Ok(Value::Null);
    for events in [first, again] {
        let server = MockServer::start().await;
        sourcegraph(&server, events).await;
        github(&server, github_answer(&[("acme/one", "1.rs", &["spawn_zorb"])])).await;
        others_find_nothing(&server).await;
        answer = ask(&live(&server).await, args.clone()).await;
        if let Ok(page) = &answer {
            args["cursor"] = page["next_cursor"].clone();
        }
    }
    answer
}

#[tokio::test]
async fn walk_goes_on_elsewhere_when_a_cut_off_answer_comes_back_the_same() {
    for mode in ["repos", "snippets"] {
        for complete in [false, true] {
            let cut = || sourcegraph_repos(&["acme/three"], false);
            let again = sourcegraph_repos(&["acme/three"], complete);
            let page = second_page_elsewhere(mode, cut(), again).await.unwrap();
            assert_eq!(page["total"], json!(2), "{mode}: {page}");
            assert_eq!(page["results"].as_array().unwrap().len(), 1, "{mode}: {page}");
        }
    }
}

/// Other rows would move the pages: some rows twice, others never.
#[tokio::test]
async fn walk_does_not_go_on_over_other_rows() {
    let (few, many): (&[&str], &[&str]) = (&["acme/three"], &["acme/a", "acme/three"]);
    for mode in ["repos", "snippets"] {
        for (first, again) in [
            (sourcegraph_repos(few, false), sourcegraph_repos(many, true)),
            (sourcegraph_repos(few, false), sourcegraph_repos(many, false)),
            (sourcegraph_repos(many, true), sourcegraph_repos(few, false)),
        ] {
            let ToolError::InvalidValue { field, message, correction, .. } =
                second_page_elsewhere(mode, first, again).await.unwrap_err()
            else {
                panic!("not an invalid value")
            };
            assert_eq!(field, "cursor");
            assert!(message.contains("sourcegraph"), "{message}");
            assert!(correction.contains("wait_seconds: 30"), "{correction}");
        }
    }
}
