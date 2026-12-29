//! Following `next_cursor` to the end shows every row the tool has exactly
//! once, and always ends. Made-up rows, wiremock sources, the real tool call.

use std::collections::BTreeSet;
use std::sync::Arc;

use oss_core::{call_tool, SearchEngine, StubEngine, ToolError};
use oss_index::TrigramIndex;
use oss_live::hotset::{HotsetEngine, MergedEngine};
use oss_live::{LiveEngine, LiveEngineConfig};
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const CAP: usize = 25_000;

type Engine = Arc<dyn SearchEngine>;

async fn live(server: &MockServer) -> Engine {
    let config = LiveEngineConfig::all_at(server.uri());
    tokio::task::spawn_blocking(move || Arc::new(LiveEngine::with_config(config))).await.unwrap()
}

/// One call on an engine that remembers nothing, like a new process.
async fn call(server: &MockServer, tool: &'static str, args: Value) -> Result<Value, ToolError> {
    ask(&live(server).await, tool, args).await
}

async fn ask(engine: &Engine, tool: &'static str, args: Value) -> Result<Value, ToolError> {
    let engine = engine.clone();
    tokio::task::spawn_blocking(move || call_tool(&*engine, tool, Some(args))).await.unwrap()
}

/// Every page from a new engine, then all from one engine: the same rows.
async fn walk(server: &MockServer, tool: &'static str, args: Value) -> Vec<Value> {
    let fresh = walk_on(None, server, tool, args.clone()).await;
    let kept = walk_on(Some(live(server).await), server, tool, args).await;
    assert_eq!(rows(&fresh), rows(&kept), "an engine that remembers shows other rows");
    kept
}

/// Follow the cursors to the end; a walk that does not end fails.
async fn walk_on(
    engine: Option<Engine>,
    server: &MockServer,
    tool: &'static str,
    args: Value,
) -> Vec<Value> {
    let mut pages: Vec<Value> = Vec::new();
    let mut args = args;
    for _ in 0..400 {
        let out = match &engine {
            Some(engine) => ask(engine, tool, args.clone()).await.unwrap(),
            None => call(server, tool, args.clone()).await.unwrap(),
        };
        assert!(serde_json::to_vec(&out).unwrap().len() <= CAP);
        assert_eq!(
            out["has_more"] == json!(true),
            out["next_cursor"].is_string(),
            "has_more needs a way to get more: {}",
            json!({"has_more": out["has_more"], "next_cursor": out["next_cursor"], "note": out["note"]})
        );
        let next = out["next_cursor"].clone();
        pages.push(out);
        if next.is_null() {
            return pages;
        }
        assert_ne!(next, args["cursor"], "the cursor must move");
        args["cursor"] = next;
    }
    panic!("the walk does not end");
}

fn rows(pages: &[Value]) -> Vec<Value> {
    pages.iter().flat_map(|p| p["results"].as_array().unwrap().clone()).collect()
}

fn column(pages: &[Value], key: &str) -> Vec<String> {
    rows(pages).iter().map(|r| r[key].as_str().unwrap().to_string()).collect()
}

#[track_caller]
fn assert_each_once(seen: &[String], wanted: &BTreeSet<String>) {
    let shown: BTreeSet<String> = seen.iter().cloned().collect();
    let missing: Vec<_> = wanted.difference(&shown).take(3).collect();
    assert!(
        missing.is_empty(),
        "{} of {} rows never shown, e.g. {missing:?}",
        wanted.difference(&shown).count(),
        wanted.len()
    );
    assert_eq!(seen.len(), shown.len(), "rows shown twice");
    assert_eq!(&shown, wanted);
}

// ---------------------------------------------------------------- code search

/// GitHub code search: whole pages only, never past 1,000 results.
struct Github {
    files: Vec<(String, String)>,
}

impl Respond for Github {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let number = |key: &str| -> usize {
            request.url.query_pairs().find(|(k, _)| k == key).unwrap().1.parse().unwrap()
        };
        let (size, page) = (number("per_page"), number("page"));
        if page * size > 1000 {
            return ResponseTemplate::new(422)
                .set_body_json(json!({"message": "Only the first 1000 search results are available"}));
        }
        let items: Vec<Value> = self
            .files
            .iter()
            .skip((page - 1) * size)
            .take(size)
            .map(|(repo, file)| {
                json!({
                    "name": "x",
                    "path": file,
                    "html_url": format!("https://github.com/{repo}/blob/main/{file}"),
                    "repository": {"full_name": repo},
                    "score": 1.0,
                    "text_matches": [{"fragment": "spawn_worker()", "matches": [], "property": "content"}]
                })
            })
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({
            "total_count": self.files.len(), "incomplete_results": false, "items": items
        }))
    }
}

async fn github(server: &MockServer, files: Vec<(String, String)>) {
    Mock::given(method("GET"))
        .and(path("/search/code"))
        .respond_with(Github { files })
        .mount(server)
        .await;
}

/// grep.app gives the same answer to every call: it knows no pages.
async fn grep(server: &MockServer, files: &[(String, String)]) {
    let text: String = files
        .iter()
        .map(|(repo, file)| {
            format!("https://github.com/{repo}/blob/main/{file}\n\n1\u{2502}spawn_worker();\n\nLicense: MIT\n\n")
        })
        .collect();
    let answer = |result: Value| {
        ResponseTemplate::new(200).set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
    };
    for (rpc, response) in [
        ("initialize", answer(json!({"protocolVersion": "2025-06-18", "capabilities": {}}))),
        ("notifications/initialized", ResponseTemplate::new(202)),
        ("tools/call", answer(json!({"content": [{"type": "text", "text": text}], "isError": false}))),
    ] {
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_partial_json(json!({"method": rpc})))
            .respond_with(response)
            .mount(server)
            .await;
    }
}

/// Sourcegraph has no pages either: it stops after `count:` matches.
struct Sourcegraph {
    files: Vec<(String, String)>,
}

impl Respond for Sourcegraph {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let q = request.url.query_pairs().find(|(k, _)| k == "q").unwrap().1.to_string();
        let count: usize = q.split("count:").nth(1).unwrap().trim().parse().unwrap();
        let hits: Vec<Value> = self
            .files
            .iter()
            .take(count)
            .map(|(repo, file)| {
                json!({"type": "content", "path": file, "repository": format!("github.com/{repo}"),
                       "lineMatches": [{"line": "spawn_worker();", "lineNumber": 1}]})
            })
            .collect();
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!("event: matches\ndata: {}\n\nevent: done\ndata: {{}}\n\n", json!(hits)))
    }
}

async fn sourcegraph(server: &MockServer, files: Vec<(String, String)>) {
    Mock::given(method("GET"))
        .and(path("/.api/search/stream"))
        .respond_with(Sourcegraph { files })
        .mount(server)
        .await;
}

fn files(range: std::ops::Range<usize>, width: usize) -> Vec<(String, String)> {
    range.map(|i| ("acme/zorblat".to_string(), format!("{i:04}/{}", "d".repeat(width)))).collect()
}

fn paths(files: &[(String, String)]) -> BTreeSet<String> {
    files.iter().map(|(_, file)| file.clone()).collect()
}

fn snippets(limit: u64) -> Value {
    json!({"probes": ["spawn_worker"], "mode": "snippets", "limit": limit, "response_format": "detailed"})
}

#[tokio::test]
async fn code_search_rows_cut_by_the_size_cap_come_on_the_next_page() {
    let server = MockServer::start().await;
    let all = files(0..60, 400);
    github(&server, all.clone()).await;
    let pages = walk(&server, "oss_search_code", snippets(30)).await;
    assert_eq!(pages[0]["truncated"], json!(true), "the cap must be hit");
    assert_each_once(&column(&pages, "path"), &paths(&all));
}

#[tokio::test]
async fn code_search_cut_by_the_cap_on_the_only_page_still_gives_a_cursor() {
    let server = MockServer::start().await;
    let all = files(0..28, 450);
    github(&server, all.clone()).await;
    let pages = walk(&server, "oss_search_code", snippets(30)).await;
    assert_eq!(pages[0]["truncated"], json!(true), "the cap must be hit");
    assert_each_once(&column(&pages, "path"), &paths(&all));
}

#[tokio::test]
async fn code_search_sources_without_pages_do_not_repeat_their_rows() {
    let server = MockServer::start().await;
    let (gh, gr, sg) = (files(0..250, 10), files(240..262, 10), files(255..300, 10));
    github(&server, gh.clone()).await;
    grep(&server, &gr).await;
    sourcegraph(&server, sg.clone()).await;
    let pages = walk(&server, "oss_search_code", snippets(40)).await;
    let wanted: BTreeSet<String> = [paths(&gh), paths(&gr), paths(&sg)].into_iter().flatten().collect();
    assert_each_once(&column(&pages, "path"), &wanted);
}

#[tokio::test]
async fn code_search_ends_when_sourcegraph_has_more_than_it_gives() {
    let server = MockServer::start().await;
    sourcegraph(&server, files(0..500, 10)).await;
    let pages = walk(&server, "oss_search_code", snippets(40)).await;
    assert_each_once(&column(&pages, "path"), &paths(&files(0..100, 10)));
}

#[tokio::test]
async fn code_search_lists_a_repository_once() {
    let server = MockServer::start().await;
    let all: Vec<_> =
        (0..90).map(|i| (format!("acme/repo-{:02}", i % 45), format!("src/{i}.rs"))).collect();
    github(&server, all.clone()).await;
    let args = json!({"probes": ["spawn_worker"], "limit": 10});
    let pages = walk(&server, "oss_search_code", args).await;
    let wanted: BTreeSet<String> = all.iter().map(|(repo, _)| repo.clone()).collect();
    assert_each_once(&column(&pages, "repo"), &wanted);
    for row in rows(&pages) {
        assert_eq!(row["hit_files"], json!(2), "{row}");
    }
}

async fn requests(server: &MockServer, to: &str) -> usize {
    let all = server.received_requests().await.unwrap();
    all.iter()
        .filter(|r| r.url.path() == to)
        .filter(|r| to != "/" || String::from_utf8_lossy(&r.body).contains("tools/call"))
        .count()
}

#[tokio::test]
async fn code_search_asks_each_source_for_each_group_once() {
    let server = MockServer::start().await;
    let all = files(0..250, 10);
    github(&server, all.clone()).await;
    grep(&server, &all[0..5]).await;
    sourcegraph(&server, all[0..5].to_vec()).await;
    let pages = walk_on(Some(live(&server).await), &server, "oss_search_code", snippets(7)).await;
    assert_each_once(&column(&pages, "path"), &paths(&all));
    assert!(pages.len() > 30);
    assert_eq!(requests(&server, "/search/code").await, 3);
    assert_eq!(requests(&server, "/").await, 1);
    assert_eq!(requests(&server, "/.api/search/stream").await, 1);
    assert_eq!(pages.last().unwrap()["total"], json!(250));

    // Without that memory a page costs one request per source, never more.
    server.reset().await;
    github(&server, all.clone()).await;
    let args = snippets(7);
    let first = call(&server, "oss_search_code", args.clone()).await.unwrap();
    let mut next = args;
    next["cursor"] = first["next_cursor"].clone();
    call(&server, "oss_search_code", next).await.unwrap();
    assert_eq!(requests(&server, "/search/code").await, 2);
}

#[tokio::test]
async fn code_search_page_edges() {
    for (hits, limit) in [(0, 10), (1, 1), (10, 10), (20, 10), (99, 33), (100, 25), (101, 25), (200, 40), (201, 40)] {
        let server = MockServer::start().await;
        let all = files(0..hits, 10);
        github(&server, all.clone()).await;
        let pages = walk(&server, "oss_search_code", snippets(limit)).await;
        assert_each_once(&column(&pages, "path"), &paths(&all));
        if hits > 0 {
            let last = pages.last().unwrap()["results"].as_array().unwrap().len();
            assert!(last > 0, "{hits} hits by {limit}: the last page is empty");
        }
    }
}

#[tokio::test]
async fn code_search_stops_at_the_limit_of_github_and_says_so() {
    let server = MockServer::start().await;
    github(&server, files(0..1200, 10)).await;
    let pages = walk(&server, "oss_search_code", snippets(40)).await;
    assert_each_once(&column(&pages, "path"), &paths(&files(0..1000, 10)));
    let status = pages.last().unwrap()["backend_status"][0].to_string();
    assert!(status.contains("first 1000 of up to 1200 matches"), "{status}");
}

/// The same repositories turn up on every GitHub page, new ones too.
#[tokio::test]
async fn code_search_repositories_come_once_over_all_github_pages() {
    let server = MockServer::start().await;
    let all: Vec<_> = (0..1200)
        .map(|i| (format!("acme/repo-{:03}", if i % 3 == 0 { i / 3 } else { i % 7 }), format!("src/{i}.rs")))
        .collect();
    github(&server, all.clone()).await;
    grep(&server, &all[950..955]).await;
    let reachable: BTreeSet<String> = all[..1000].iter().map(|(repo, _)| repo.clone()).collect();
    let args = json!({"probes": ["spawn_worker"], "limit": 40});
    let pages = walk(&server, "oss_search_code", args.clone()).await;
    assert_each_once(&column(&pages, "repo"), &reachable);
    let status = pages.last().unwrap()["backend_status"][0].to_string();
    assert!(status.contains("first 1000 of up to 1200 matches"), "{status}");

    server.reset().await;
    github(&server, all).await;
    walk_on(Some(live(&server).await), &server, "oss_search_code", args).await;
    assert_eq!(requests(&server, "/search/code").await, 10);
}

#[tokio::test]
async fn code_search_with_several_probes_shares_the_github_pages() {
    for (probes, reach) in [(2, 500), (3, 300), (5, 200)] {
        let server = MockServer::start().await;
        let all = files(0..600, 10);
        github(&server, all.clone()).await;
        let probes: Vec<String> = (0..probes).map(|i| format!("spawn_worker_{i}")).collect();
        let args = json!({"probes": probes, "mode": "snippets", "limit": 40});
        let pages = walk(&server, "oss_search_code", args.clone()).await;
        assert_each_once(&column(&pages, "path"), &paths(&all[..reach]));
        let status = pages[0]["backend_status"][0].to_string();
        assert!(status.contains("one probe at a time"), "{status}");

        // The last page alone, from a new process: a minute's worth at most.
        let mut last = args;
        last["cursor"] = json!(format!("off:0:group:{}:after:100", reach / 100));
        server.reset().await;
        github(&server, all).await;
        call(&server, "oss_search_code", last).await.unwrap();
        assert!(requests(&server, "/search/code").await <= 10);
    }
}

#[tokio::test]
async fn code_search_page_that_fails_can_be_asked_for_again() {
    let server = MockServer::start().await;
    let all = files(0..150, 10);
    let engine = live(&server).await;
    github(&server, all.clone()).await;
    let mut args = snippets(40);
    let mut seen = Vec::new();
    for _ in 0..3 {
        let out = ask(&engine, "oss_search_code", args.clone()).await.unwrap();
        args["cursor"] = out["next_cursor"].clone();
        seen.extend(column(&[out], "path"));
    }
    assert!(args["cursor"].as_str().unwrap().contains(":group:2:"));
    server.reset().await;
    let out = ask(&engine, "oss_search_code", args.clone()).await.unwrap();
    assert_eq!(out["partial"], json!(true));
    assert!(out["next_cursor"].is_null() && out["results"].as_array().unwrap().is_empty());
    github(&server, all.clone()).await;
    loop {
        let out = ask(&engine, "oss_search_code", args.clone()).await.unwrap();
        args["cursor"] = out["next_cursor"].clone();
        seen.extend(column(&[out], "path"));
        if args["cursor"].is_null() {
            break;
        }
    }
    assert_each_once(&seen, &paths(&all));
}

#[tokio::test]
async fn bad_cursors_are_refused_and_far_ones_end() {
    let server = MockServer::start().await;
    github(&server, files(0..150, 10)).await;
    tree(&server, &blobs(5, 5), false).await;
    let repos = json!({"probes": ["a_b", "b_c", "c_d", "d_e"], "cursor": "off:0:group:3:after:100"});
    let mut calls = vec![("oss_search_code", repos)];
    for bad in ["", "off:", "off:-1", "off:+1", "off:x", "7", "off:99999999999999999999999", "off:0:group:1:after:0",
                "off:0:group:11:after:0", "off:0:group:+2:after:+0", "off:0:without:", "off:0:without:x1@1",
                "off:0:without:g0@1", "off:0:without:g2@1", "off:0:without:g1@2", "off:0:without:g+1@1", "off:0:group:2:after:0:without:a1@2", "off:0:group:2", "off:0:group:2:after:x", "off::group:2:after:1"] {
        let mut args = snippets(10);
        args["cursor"] = json!(bad);
        calls.push(("oss_search_code", args));
        calls.push(("oss_repo_tree", json!({"repo": "acme/zorblat", "cursor": bad})));
    }
    calls.push(("oss_search_code", snippets(0)));
    calls.push(("oss_repo_tree", json!({"repo": "acme/zorblat", "limit": 0})));
    calls.push(("oss_search_repos", json!({"query": "zorblat", "limit": 0})));
    for (tool, args) in calls {
        let error = call(&server, tool, args.clone()).await.expect_err(&args.to_string());
        assert_eq!(error.code(), "invalid_value", "{args}");
    }
    for far in ["off:18446744073709551615", "off:18446744073709551615:group:10:after:18446744073709551615"] {
        let mut args = snippets(10);
        args["cursor"] = json!(far);
        let out = call(&server, "oss_search_code", args).await.unwrap();
        assert!(out["results"].as_array().unwrap().is_empty());
    }
    let far = json!({"repo": "acme/zorblat", "cursor": "off:18446744073709551615"});
    let out = call(&server, "oss_repo_tree", far).await.unwrap();
    assert!(out["results"].as_array().unwrap().is_empty() && out["next_cursor"].is_null());
}

// ------------------------------------------------------- local index and stub

fn hotset(dir: &tempfile::TempDir, files: &[(String, String)]) -> HotsetEngine {
    let docs: Vec<(String, String, Vec<u8>)> = files
        .iter()
        .map(|(repo, file)| (repo.clone(), file.clone(), b"fn spawn_worker() {}\n".to_vec()))
        .collect();
    let index = dir.path().join("index");
    TrigramIndex::build(docs).unwrap().save(&index).unwrap();
    HotsetEngine::open(&index).unwrap()
}

#[tokio::test]
async fn local_index_shows_every_row_once() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut all = files(0..120, 300);
    all.extend((0..60).map(|i| (format!("acme/repo-{i:02}"), "a.rs".to_string())));
    let engine: Engine = Arc::new(hotset(&dir, &all));
    let walk = |tool, args| walk_on(Some(engine.clone()), &server, tool, args);

    let seen: Vec<String> = rows(&walk("oss_search_code", snippets(40)).await)
        .iter()
        .map(|r| format!("{}/{}", r["repo"].as_str().unwrap(), r["path"].as_str().unwrap()))
        .collect();
    let every: BTreeSet<String> = all.iter().map(|(r, p)| format!("{r}/{p}")).collect();
    assert_each_once(&seen, &every);

    let repos: BTreeSet<String> = all.iter().map(|(r, _)| r.clone()).collect();
    let pages = walk("oss_search_code", json!({"probes": ["spawn_worker"], "limit": 7})).await;
    assert_each_once(&column(&pages, "repo"), &repos);
    let pages = walk("oss_search_repos", json!({"query": "acme", "limit": 7})).await;
    assert_each_once(&column(&pages, "repo"), &repos);
    let pages = walk("oss_repo_tree", json!({"repo": "acme/zorblat", "limit": 100})).await;
    assert_each_once(&column(&pages, "path"), &paths(&all[..120]));
}

#[tokio::test]
async fn local_and_remote_rows_come_once_together() {
    let server = MockServer::start().await;
    let (local, remote) = (files(80..160, 10), files(0..250, 10));
    github(&server, remote.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let config = LiveEngineConfig::all_at(server.uri());
    let hotset = hotset(&dir, &local);
    let engine: Engine = tokio::task::spawn_blocking(move || {
        Arc::new(MergedEngine::new(hotset, LiveEngine::with_config(config)))
    })
    .await
    .unwrap();
    let pages = walk_on(Some(engine), &server, "oss_search_code", snippets(40)).await;
    assert_each_once(&column(&pages, "path"), &paths(&remote));
}

#[tokio::test]
async fn sample_data_shows_every_row_once() {
    let server = MockServer::start().await;
    let engine: Engine = Arc::new(StubEngine::new());
    for (tool, args) in [
        ("oss_search_repos", json!({"query": "a", "limit": 30})),
        ("oss_search_code", json!({"probes": ["e", "a"], "limit": 40})),
        ("oss_search_code", json!({"probes": ["e", "a"], "mode": "snippets", "limit": 40})),
        ("oss_repo_tree", json!({"repo": "helix/edge-sdk", "limit": 500})),
    ] {
        let whole = rows(&walk_on(Some(engine.clone()), &server, tool, args.clone()).await);
        let mut args = args;
        args["limit"] = json!(1);
        assert!(whole.len() > 1, "{tool}");
        assert_eq!(rows(&walk_on(Some(engine.clone()), &server, tool, args).await), whole, "{tool}");
    }
}

// ---------------------------------------------------------------------- tree

async fn tree(server: &MockServer, entries: &[(String, &str)], truncated: bool) {
    let entries: Vec<Value> =
        entries.iter().map(|(p, kind)| json!({"path": p, "type": kind, "sha": "s"})).collect();
    Mock::given(method("GET"))
        .and(path("/repos/acme/zorblat/git/trees/HEAD"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sha": "s", "truncated": truncated, "tree": entries
        })))
        .mount(server)
        .await;
}

fn blobs(count: usize, width: usize) -> Vec<(String, &'static str)> {
    (0..count).map(|i| (format!("{i:05}-{}", "f".repeat(width)), "blob")).collect()
}

fn names(entries: &[(String, &str)]) -> BTreeSet<String> {
    entries.iter().map(|(p, _)| p.clone()).collect()
}

#[tokio::test]
async fn tree_cursor_is_accepted_and_reaches_every_row() {
    let server = MockServer::start().await;
    let all = blobs(900, 5);
    tree(&server, &all, false).await;
    let pages = walk(&server, "oss_repo_tree", json!({"repo": "acme/zorblat"})).await;
    assert_each_once(&column(&pages, "path"), &names(&all));
}

#[tokio::test]
async fn tree_rows_cut_by_the_size_cap_are_not_skipped() {
    let server = MockServer::start().await;
    tree(&server, &blobs(900, 90), false).await;
    let out = call(&server, "oss_repo_tree", json!({"repo": "acme/zorblat", "limit": 500})).await.unwrap();
    let shown = out["results"].as_array().unwrap().len();
    assert!(shown < 500 && out["truncated"] == json!(true), "the cap must be hit");
    assert_eq!(out["next_cursor"], json!(format!("off:{shown}")));
}

#[tokio::test]
async fn tree_page_edges() {
    for (count, limit) in [(0, 10), (1, 1), (499, 500), (500, 500), (501, 500), (1000, 500)] {
        let server = MockServer::start().await;
        let all = blobs(count, 5);
        tree(&server, &all, false).await;
        let pages = walk(&server, "oss_repo_tree", json!({"repo": "acme/zorblat", "limit": limit})).await;
        assert_each_once(&column(&pages, "path"), &names(&all));
        assert_eq!(pages.len(), count.div_ceil(limit).max(1));
    }
}

#[tokio::test]
async fn tree_cut_by_github_ends_and_says_so_on_every_page() {
    let server = MockServer::start().await;
    let all = blobs(30, 5);
    tree(&server, &all, true).await;
    let pages = walk(&server, "oss_repo_tree", json!({"repo": "acme/zorblat", "limit": 20})).await;
    assert_each_once(&column(&pages, "path"), &names(&all));
    for page in pages {
        assert!(page["incomplete"].as_str().unwrap().contains("GitHub cut this list short"));
    }
}

#[tokio::test]
async fn tree_labels_folders_and_submodules() {
    let server = MockServer::start().await;
    let all = [("lib".to_string(), "tree"), ("lib/a.rs".to_string(), "blob"), ("vendor".to_string(), "commit")];
    tree(&server, &all, false).await;
    let pages = walk(&server, "oss_repo_tree", json!({"repo": "acme/zorblat"})).await;
    assert_eq!(column(&pages, "type"), ["tree", "blob", "commit"]);
}

// ------------------------------------------- order, failed answers and limits

async fn merged(server: &MockServer, dir: &tempfile::TempDir, local: &[(String, String)]) -> Engine {
    let config = LiveEngineConfig::all_at(server.uri());
    let hotset = hotset(dir, local);
    tokio::task::spawn_blocking(move || Arc::new(MergedEngine::new(hotset, LiveEngine::with_config(config)))).await.unwrap()
}

/// A probe with no text for the index to look up: the sources that can take it
/// still answer, and the local index says why it did not.
#[tokio::test]
async fn a_probe_the_index_cannot_look_up_still_asks_the_others() {
    let server = MockServer::start().await;
    github(&server, files(0..3, 10)).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = merged(&server, &dir, &files(5..8, 10)).await;
    let ask = |engine: Engine, probe: &str| {
        let args = json!({"probes": [probe], "mode": "snippets", "limit": 40});
        tokio::task::spawn_blocking(move || oss_core::call_tool(&*engine, "oss_search_code", Some(args)))
    };
    let out = ask(engine.clone(), r"/[a-z]{100,200}|\p{Greek}+/").await.unwrap().unwrap();
    let local = out["backend_status"].as_array().unwrap().iter().find(|b| b["backend"] == "local_index").unwrap();
    assert_eq!(local["status"], json!("degraded"));
    assert!(local["detail"].as_str().unwrap().contains("no 3 characters in a row"), "{local}");
    assert!(out["backend_status"].as_array().unwrap().len() > 1, "{out}");
    let error = ask(engine, "/(((/").await.unwrap().unwrap_err();
    assert_eq!(error.code(), "invalid_value");
    let alone: Engine = Arc::new(HotsetEngine::open(&dir.path().join("index")).unwrap());
    assert_eq!(ask(alone, r"/[a-z]{100,200}/").await.unwrap().unwrap_err().code(), "invalid_value");
}

#[tokio::test]
async fn best_matches_of_a_source_come_first() {
    // GitHub's best 5 matches are z0..z4, followed by 95 weaker a-files.
    let server = MockServer::start().await;
    let mut all: Vec<_> = (0..5).map(|i| ("acme/zorblat".to_string(), format!("z{i}.rs"))).collect();
    all.extend((0..95).map(|i| ("acme/zorblat".to_string(), format!("a{i:02}.rs"))));
    github(&server, all).await;
    let out = call(&server, "oss_search_code", snippets(5)).await.unwrap();
    let got = column(&[out], "path");
    assert!(got.iter().all(|p| p.starts_with('z')), "best matches not on page 1: {got:?}");
}

#[tokio::test]
async fn best_matches_of_the_local_index_come_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut docs: Vec<(String, String, Vec<u8>)> = (0..50)
        .map(|i| ("acme/zorblat".to_string(), format!("a{i:02}/deep/tests/x.rs"), b"// spawn_worker\n".to_vec())).collect();
    docs.extend((0..5).map(|i| ("acme/zorblat".to_string(), format!("z{i}.rs"),
        b"fn spawn_worker() {}\nspawn_worker();\nspawn_worker();\nspawn_worker();\n".to_vec())));
    let index = dir.path().join("index");
    let ix = TrigramIndex::build(docs).unwrap();
    let best: Vec<String> = ix.search_literal("spawn_worker", &Default::default(), 5).unwrap().results.iter().map(|r| r.path.clone()).collect();
    ix.save(&index).unwrap();
    let engine: Engine = Arc::new(HotsetEngine::open(&index).unwrap());
    let got = column(&[ask(&engine, "oss_search_code", snippets(5)).await.unwrap()], "path");
    let (mut b, mut g) = (best, got); b.sort(); g.sort();
    assert_eq!(b, g);
}

#[tokio::test]
async fn best_local_repositories_come_first() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut all: Vec<_> = (0..20).map(|i| (format!("acme/a-{i:02}"), "x.rs".to_string())).collect();
    all.extend((0..5).map(|i| ("acme/zorblat".to_string(), format!("{i}.rs"))));
    let engine: Engine = Arc::new(hotset(&dir, &all));
    let args = json!({"probes": ["spawn_worker"], "limit": 5});
    let pages = walk_on(Some(engine), &server, "oss_search_code", args).await;
    assert_eq!(pages[0]["results"][0]["repo"], json!("acme/zorblat"));
}

/// Later groups add rows, so the first page does not claim to know the total.
#[tokio::test]
async fn total_says_that_it_can_grow() {
    let server = MockServer::start().await;
    github(&server, files(0..250, 10)).await;
    let pages = walk(&server, "oss_search_code", snippets(40)).await;
    let notes: Vec<_> = pages.iter().map(|p| p["note"].as_str().unwrap_or_default()).collect();
    assert!(notes[0].contains("40 of at least 100"), "{notes:?}");
    assert!(notes[6].contains("40 of 250"), "{notes:?}");

    let server = MockServer::start().await;
    github(&server, files(0..250, 400)).await;
    let first = call(&server, "oss_search_code", snippets(40)).await.unwrap();
    assert!(first["truncated"] == json!(true) && first["note"].as_str().unwrap().contains("of at least 100"));
}

#[tokio::test]
async fn cap_holds_with_the_longer_cursor_of_the_next_group() {
    async fn one(e: usize) -> Value {
        let server = MockServer::start().await;
        let mut all = files(0..150, 340);
        all[99].1.push_str(&"e".repeat(e));
        github(&server, all).await;
        let mut args = snippets(40);
        args["cursor"] = json!("off:80");
        call(&server, "oss_search_code", args).await.unwrap()
    }
    let size = |v: &Value| serde_json::to_vec(v).unwrap().len();
    let base = size(&one(0).await);
    let e = (CAP - base) / 3 + 1;
    let out = one(e).await;
    assert!(size(&out) <= CAP, "{} bytes", size(&out));
}

#[tokio::test]
async fn tools_without_a_cursor_never_promise_more() {
    let dir = tempfile::tempdir().unwrap();
    let text: String = (0..100).map(|i| format!("spawn_worker {i} {}\n", "x".repeat(450))).collect();
    let docs: Vec<(String, String, Vec<u8>)> = (0..6).map(|i| ("acme/zorblat".to_string(), format!("d{i}.md"),
        (0..20).map(|_| format!("spawn_worker {}\n", "y".repeat(400))).collect::<String>().into_bytes()))
        .chain([("acme/zorblat".to_string(), "big.rs".to_string(), text.into_bytes())]).collect();
    let index = dir.path().join("index");
    TrigramIndex::build(docs).unwrap().save(&index).unwrap();
    let engine: Engine = Arc::new(HotsetEngine::open(&index).unwrap());
    let mut bad = false;
    for (tool, args) in [("oss_fetch_file", json!({"repo":"acme/zorblat","path":"big.rs"})), ("oss_fetch_docs", json!({"repo":"acme/zorblat","pattern":"spawn_worker"}))] {
        let out = ask(&engine, tool, args).await.unwrap();
        bad |= out["has_more"] == json!(true) && out["next_cursor"].is_null();
    }
    assert!(!bad);
}

struct Odd { incomplete: bool }
impl Respond for Odd {
    fn respond(&self, r: &Request) -> ResponseTemplate {
        let q = r.url.query_pairs().find(|(k, _)| k == "q").unwrap().1.to_string();
        if q.contains("zorb_loop") { return ResponseTemplate::new(422).set_body_json(json!({"message": "bad"})); }
        let items: Vec<Value> = files(0..100, 5).iter().map(|(repo, f)| json!({"path": f, "html_url": "u", "repository": {"full_name": repo}, "text_matches": []})).collect();
        ResponseTemplate::new(200).set_body_json(json!({"total_count": if self.incomplete {100} else {5000}, "incomplete_results": self.incomplete, "items": items}))
    }
}

#[tokio::test]
async fn github_timeouts_are_told() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/search/code")).respond_with(Odd { incomplete: true }).mount(&server).await;
    grep(&server, &files(0..2, 5)).await;
    sourcegraph(&server, files(0..2, 5)).await;
    let out = call(&server, "oss_search_code", snippets(5)).await.unwrap();
    assert_eq!(out["partial"], json!(true));
}

#[tokio::test]
async fn limit_is_told_when_a_probe_fails_too() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/search/code")).respond_with(Odd { incomplete: false }).mount(&server).await;
    let out = call(&server, "oss_search_code", json!({"probes": ["spawn_worker", "zorb_loop"]})).await.unwrap();
    assert!(out["backend_status"][0].to_string().contains("one probe at a time"));
}

#[tokio::test]
async fn every_tree_row_has_a_type() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let local: Engine = Arc::new(hotset(&dir, &files(0..2, 3)));
    let dir2 = tempfile::tempdir().unwrap();
    let both = merged(&server, &dir2, &files(0..2, 3)).await;
    let stub: Engine = Arc::new(StubEngine::new());
    let mut ok = true;
    for (_, e, repo) in [("hotset", local, "acme/zorblat"), ("merged", both, "acme/zorblat"), ("stub", stub, "helix/edge-sdk")] {
        let out = ask(&e, "oss_repo_tree", json!({"repo": repo})).await.unwrap();
        ok &= out["results"][0]["type"].is_string();
    }
    assert!(ok);
}

#[tokio::test]
async fn line_with_a_number_wins_over_one_without() {
    let server = MockServer::start().await;
    github(&server, files(0..1, 5)).await;
    grep(&server, &files(0..1, 5)).await;
    let out = call(&server, "oss_search_code", snippets(5)).await.unwrap();
    // GitHub sends "spawn_worker()" without a number, grep.app this with one.
    assert_eq!(out["results"][0]["snippet"], json!("spawn_worker();"));
    assert_eq!(out["results"][0]["match_line"], json!(1));
}

#[tokio::test]
async fn limit_of_sourcegraph_is_told() {
    let server = MockServer::start().await;
    sourcegraph(&server, files(0..500, 10)).await;
    let out = call(&server, "oss_search_code", snippets(5)).await.unwrap();
    let status = out["backend_status"][2].to_string();
    assert!(status.contains("limit of 100 matches"), "{status}");
}

/// Row 0120 comes from grep.app in group 1 and from GitHub in group 2. A new
/// process that cannot ask grep.app again must not show it twice.
#[tokio::test]
async fn page_that_cannot_be_rebuilt_is_refused_not_repeated() {
    let server = MockServer::start().await;
    let all = files(0..150, 5);
    github(&server, all.clone()).await;
    grep(&server, &all[120..121]).await;
    let mut args = snippets(40);
    let mut seen = Vec::new();
    let mut refused = 0;
    for _ in 0..20 {
        if args["cursor"].as_str().is_some_and(|c| c.contains("group")) && refused == 0 {
            server.reset().await;
            github(&server, all.clone()).await;
            let out = call(&server, "oss_search_code", args.clone()).await.unwrap();
            assert!(out["results"].as_array().unwrap().is_empty() && out["next_cursor"].is_null());
            assert!(out["backend_status"][1].to_string().contains("pass the same cursor again"));
            refused += 1;
            grep(&server, &all[120..121]).await;
        }
        let out = call(&server, "oss_search_code", args.clone()).await.unwrap();
        args["cursor"] = out["next_cursor"].clone();
        seen.extend(column(&[out], "path"));
        if args["cursor"].is_null() {
            break;
        }
    }
    assert_eq!(refused, 1);
    assert_each_once(&seen, &paths(&all));
}

#[tokio::test]
async fn two_searches_on_one_engine_do_not_mix() {
    let server = MockServer::start().await;
    struct ByLang;
    impl Respond for ByLang {
        fn respond(&self, r: &Request) -> ResponseTemplate {
            let q = r.url.query_pairs().find(|(k, _)| k == "q").unwrap().1.to_string();
            let set = if q.contains("language:rust") { files(0..60, 5) } else { files(500..560, 5) };
            Github { files: set }.respond(r)
        }
    }
    Mock::given(method("GET")).and(path("/search/code")).respond_with(ByLang).mount(&server).await;
    let e = live(&server).await;
    let mut a = snippets(40); a["language"] = json!("rust");
    let mut b = snippets(40); b["language"] = json!("go");
    let pa = ask(&e, "oss_search_code", a.clone()).await.unwrap();
    let pb = ask(&e, "oss_search_code", b.clone()).await.unwrap();
    a["cursor"] = pa["next_cursor"].clone(); b["cursor"] = pb["next_cursor"].clone();
    let qa = ask(&e, "oss_search_code", a).await.unwrap();
    let qb = ask(&e, "oss_search_code", b).await.unwrap();
    assert_each_once(&column(&[pa, qa], "path"), &paths(&files(0..60, 5)));
    assert_each_once(&column(&[pb, qb], "path"), &paths(&files(500..560, 5)));
}

#[tokio::test]
async fn local_and_remote_repositories_come_once_over_all_groups() {
    let server = MockServer::start().await;
    let remote: Vec<_> = (0..450).map(|i| (format!("acme/repo-{:02}", if i < 90 { i % 45 } else { i / 4 }), format!("src/{i}.rs"))).collect();
    github(&server, remote.clone()).await;
    let local: Vec<_> = (30..70).map(|i| (format!("acme/repo-{i:02}"), "l.rs".to_string())).collect();
    let dir = tempfile::tempdir().unwrap();
    let e = merged(&server, &dir, &local).await;
    let wanted: BTreeSet<String> = remote.iter().chain(&local).map(|(r, _)| r.clone()).collect();
    let pages = walk_on(Some(e), &server, "oss_search_code", json!({"probes": ["spawn_worker"], "limit": 7})).await;
    assert_each_once(&column(&pages, "repo"), &wanted);
}

/// Two probes with 250 matches each. The second is refused on GitHub page
/// `page`: always, or only the first time.
struct Refusing {
    page: &'static str,
    once: bool,
    refused: std::sync::atomic::AtomicBool,
}

impl Respond for Refusing {
    fn respond(&self, r: &Request) -> ResponseTemplate {
        let get = |key: &str| r.url.query_pairs().find(|(k, _)| k == key).unwrap().1.to_string();
        if !get("q").contains("zorb_loop") {
            return Github { files: files(0..250, 5) }.respond(r);
        }
        if get("page") == self.page
            && !(self.refused.swap(true, std::sync::atomic::Ordering::SeqCst) && self.once)
        {
            return ResponseTemplate::new(422).set_body_json(json!({"message": "bad"}));
        }
        Github { files: files(1000..1250, 5) }.respond(r)
    }
}

/// The other probe's rows all come, the failed one is named on every page from
/// there on, and nothing moves: with or without memory, back up or not.
#[tokio::test]
async fn probe_that_fails_is_named_and_does_not_stop_the_others() {
    for (page, reached) in [("1", 0), ("2", 100), ("3", 200)] {
        for (once, new_process) in [(true, false), (true, true), (false, false), (false, true)] {
            let server = MockServer::start().await;
            let refusing = Refusing { page, once, refused: Default::default() };
            Mock::given(method("GET")).and(path("/search/code")).respond_with(refusing).mount(&server).await;
            grep(&server, &files(0..1, 5)).await;
            sourcegraph(&server, files(0..1, 5)).await;
            let engine = if new_process { None } else { Some(live(&server).await) };
            let args = json!({"probes": ["spawn_worker", "zorb_loop"], "mode": "snippets", "limit": 40});
            let pages = walk_on(engine, &server, "oss_search_code", args).await;
            let mut wanted = files(0..250, 5);
            wanted.extend(files(1000..1000 + reached, 5));
            assert_each_once(&column(&pages, "path"), &paths(&wanted));
            let first_named = pages.iter().position(|p| p["partial"] == json!(true)).unwrap();
            assert_eq!(column(&pages[..first_named], "path").len(), reached * 2);
            for p in &pages[first_named..] {
                assert!(p["incomplete"].is_string());
                let status = p["backend_status"][0].to_string();
                assert!(status.contains("left out of the rest of this walk: probe 2 (zorb_loop)"), "{status}");
            }
        }
    }
}

/// 1,000 matches, all in one repository: the pages without a new one say why.
#[tokio::test]
async fn pages_without_a_new_repository_say_so() {
    let server = MockServer::start().await;
    github(&server, files(0..1000, 5)).await;
    let engine = live(&server).await;
    let args = json!({"probes": ["spawn_worker"]});
    let pages = walk_on(Some(engine), &server, "oss_search_code", args).await;
    assert_eq!((pages.len(), rows(&pages).len()), (10, 1));
    for page in &pages[1..9] {
        let status = page["backend_status"][0].to_string();
        assert!(status.contains("every match of this page is in a row already shown"), "{status}");
    }
}

#[tokio::test]
async fn page_without_a_new_repository_next_to_the_local_index_says_so() {
    let server = MockServer::start().await;
    let mut all = files(0..100, 5);
    all.extend((0..100).map(|i| (format!("acme/local-{}", i % 5), format!("{i}.rs"))));
    all.extend((0..50).map(|i| (format!("acme/late-{}", i % 5), format!("{i}.rs"))));
    github(&server, all).await;
    let dir = tempfile::tempdir().unwrap();
    let local: Vec<_> = (0..5).map(|i| (format!("acme/local-{i}"), "l.rs".to_string())).collect();
    let engine = merged(&server, &dir, &local).await;
    let args = json!({"probes": ["spawn_worker"], "limit": 40});
    let pages = walk_on(Some(engine), &server, "oss_search_code", args).await;
    let empty: Vec<_> =
        pages.iter().filter(|p| p["results"].as_array().unwrap().is_empty()).collect();
    assert_eq!(empty.len(), 1);
    assert!(empty[0]["backend_status"].to_string().contains("in a row already shown"));
}

/// The failed probe works again and a new search remembers its answer; the old
/// cursor still leaves it out, says so, and does not page through its matches.
#[tokio::test]
async fn probe_left_out_by_the_cursor_stays_out_and_is_told() {
    struct Uneven(std::sync::atomic::AtomicBool);
    impl Respond for Uneven {
        fn respond(&self, r: &Request) -> ResponseTemplate {
            let q = r.url.query_pairs().find(|(k, _)| k == "q").unwrap().1.to_string();
            if !q.contains("zorb_loop") {
                return Github { files: files(0..50, 5) }.respond(r);
            }
            if !self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return ResponseTemplate::new(422).set_body_json(json!({"message": "bad"}));
            }
            Github { files: files(1000..2200, 5) }.respond(r)
        }
    }
    let server = MockServer::start().await;
    let uneven = Uneven(Default::default());
    Mock::given(method("GET")).and(path("/search/code")).respond_with(uneven).mount(&server).await;
    grep(&server, &files(0..1, 5)).await;
    sourcegraph(&server, files(0..1, 5)).await;
    let engine = live(&server).await;
    let mut args = json!({"probes": ["spawn_worker", "zorb_loop"], "mode": "snippets", "limit": 40});
    let first = ask(&engine, "oss_search_code", args.clone()).await.unwrap();
    let again = ask(&engine, "oss_search_code", args.clone()).await.unwrap();
    assert_eq!(again["partial"], json!(false), "the control: the probe works again");
    args["cursor"] = first["next_cursor"].clone();
    let rest = walk_on(Some(engine), &server, "oss_search_code", args).await;
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0]["partial"], json!(true));
    assert!(rest[0]["incomplete"].as_str().unwrap().contains("left out"));
    assert_each_once(&column(&[first, rest[0].clone()], "path"), &paths(&files(0..50, 5)));
}

#[tokio::test]
async fn cap_holds_when_long_probes_fail() {
    let server = MockServer::start().await; // every source answers 404
    let probes: Vec<String> = (0..5).map(|i| format!("p{i}{}", "\u{e9}".repeat(5000))).collect();
    let out = call(&server, "oss_search_code", json!({"probes": probes})).await.unwrap();
    let size = serde_json::to_vec(&out).unwrap().len();
    assert!(size <= CAP, "{size} bytes");
    assert!(out["backend_status"].to_string().contains("probe 5 (p4"));
}

/// Nobody answers at all: the error quotes the URL with the probe in it.
#[tokio::test]
async fn cap_holds_when_the_network_is_down() {
    for (count, text) in [(1, "x".repeat(13_000)), (5, "\u{e9}".repeat(5_000))] {
        let probes: Vec<String> = (0..count).map(|i| format!("p{i}{text}")).collect();
        let config = LiveEngineConfig::all_at("http://127.0.0.1:1".to_string());
        let engine: Engine =
            tokio::task::spawn_blocking(move || Arc::new(LiveEngine::with_config(config))).await.unwrap();
        let out = ask(&engine, "oss_search_code", json!({"probes": probes})).await.unwrap();
        let size = serde_json::to_vec(&out).unwrap().len();
        assert!(size <= CAP, "{size} bytes");
        assert_eq!(out["partial"], json!(true));
    }
}

/// Whatever the caller sends can be quoted back; no answer or error may grow
/// past the limit with it.
#[tokio::test]
async fn cap_holds_for_any_long_argument() {
    let server = MockServer::start().await;
    let none = [
        ("/v2/search", json!({"total": 0, "results": []})),
        ("/search/repositories", json!({"total_count": 0, "incomplete_results": false, "items": []})),
    ];
    for (at, body) in none {
        let answer = ResponseTemplate::new(200).set_body_json(body);
        Mock::given(path(at)).respond_with(answer).mount(&server).await;
    }
    for long in ["x".repeat(30_000), "x\n".repeat(15_000), "\u{1}\u{e9}".repeat(15_000)] {
        let calls = [
            ("oss_search_repos", json!({"query": "pool", "language": long})),
            ("oss_search_repos", json!({"query": format!("abc; {long}")})),
            ("oss_search_repos", json!({"query": "pool", "topic": long})),
            ("oss_search_code", json!({"probes": ["spawn_worker"], "repo_filter": long})),
            ("oss_search_code", json!({"probes": vec!["y"; 9_000]})),
            ("oss_fetch_file", json!({"repo": "acme/zorblat", "path": long})),
            ("oss_repo_tree", json!({"repo": "acme/zorblat", "ref": long})),
            ("oss_repo_tree", json!({"repo": long})),
            ("oss_fetch_docs", json!({"repo": "acme/zorblat", "pattern": long})),
            ("oss_repo_profile", json!({"repo": format!("acme/{long}")})),
            ("oss_guide", json!({long.clone(): long})),
            ("oss_guide", json!({"nope": vec!["y"; 9_000]})),
        ];
        for (tool, args) in calls {
            let out = call(&server, tool, args).await.unwrap_or_else(|e| e.to_json());
            let size = serde_json::to_vec(&out).unwrap().len();
            assert!(size <= CAP, "{tool}: {size} bytes");
        }
    }
}

/// `incomplete` quotes only the start of a source's detail.
#[tokio::test]
async fn left_out_probe_is_named_before_the_paging_limit() {
    struct OneFails;
    impl Respond for OneFails {
        fn respond(&self, r: &Request) -> ResponseTemplate {
            let q = r.url.query_pairs().find(|(k, _)| k == "q").unwrap().1.to_string();
            if q.contains("zorb_loop") {
                return ResponseTemplate::new(422).set_body_json(json!({"message": "bad"}));
            }
            Github { files: files(0..1200, 5) }.respond(r)
        }
    }
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/search/code")).respond_with(OneFails).mount(&server).await;
    grep(&server, &files(0..1, 5)).await;
    sourcegraph(&server, files(0..1, 5)).await;
    let args = json!({"probes": ["spawn_worker", "zorb_loop"], "mode": "snippets", "limit": 40});
    let first = call(&server, "oss_search_code", args.clone()).await.unwrap();
    let mut next = args;
    next["cursor"] = first["next_cursor"].clone();
    let second = call(&server, "oss_search_code", next).await.unwrap();
    let detail = second["backend_status"][0]["detail"].as_str().unwrap();
    let left_out = detail.find("left out of the rest").expect(detail);
    assert!(left_out < detail.find("paging reaches").expect(detail), "{detail}");
    assert!(second["incomplete"].as_str().unwrap().contains("left out of the rest"));
}

/// In the middle of a group, in a new process, with grep.app down: its rows
/// would be missing from the order, so the page waits for it.
#[tokio::test]
async fn page_in_the_middle_of_a_group_waits_for_a_source_that_is_down() {
    let server = MockServer::start().await;
    let all = files(0..90, 5);
    github(&server, all[..60].to_vec()).await;
    grep(&server, &all[60..]).await;
    let first = call(&server, "oss_search_code", snippets(40)).await.unwrap();
    let mut args = snippets(40);
    args["cursor"] = first["next_cursor"].clone();
    server.reset().await;
    github(&server, all[..60].to_vec()).await;
    let down = call(&server, "oss_search_code", args.clone()).await.unwrap();
    assert!(down["results"].as_array().unwrap().is_empty() && down["next_cursor"].is_null());
    assert!(down["incomplete"].as_str().unwrap().contains("pass the same cursor again"));
    grep(&server, &all[60..]).await;
    let mut pages = walk_on(None, &server, "oss_search_code", args).await;
    pages.push(first);
    assert_each_once(&column(&pages, "path"), &paths(&all));
}

/// Only one probe has a second hundred, and GitHub fails for it there once.
#[tokio::test]
async fn later_group_whose_only_probe_fails_can_be_asked_for_again() {
    struct OnlyOne(std::sync::atomic::AtomicBool);
    impl Respond for OnlyOne {
        fn respond(&self, r: &Request) -> ResponseTemplate {
            let get = |key: &str| r.url.query_pairs().find(|(k, _)| k == key).unwrap().1.to_string();
            if !get("q").contains("zorb_loop") {
                return Github { files: files(0..50, 5) }.respond(r);
            }
            if get("page") == "2" && !self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return ResponseTemplate::new(422).set_body_json(json!({"message": "bad"}));
            }
            Github { files: files(1000..1250, 5) }.respond(r)
        }
    }
    let server = MockServer::start().await;
    let once = OnlyOne(Default::default());
    Mock::given(method("GET")).and(path("/search/code")).respond_with(once).mount(&server).await;
    grep(&server, &files(0..1, 5)).await;
    sourcegraph(&server, files(0..1, 5)).await;
    let engine = live(&server).await;
    let mut args = json!({"probes": ["spawn_worker", "zorb_loop"], "mode": "snippets", "limit": 40});
    let (mut pages, mut refused) = (Vec::new(), 0);
    for _ in 0..20 {
        let out = ask(&engine, "oss_search_code", args.clone()).await.unwrap();
        if out["incomplete"].as_str().is_some_and(|t| t.contains("pass the same cursor again")) {
            assert!(out["results"].as_array().unwrap().is_empty() && out["next_cursor"].is_null());
            refused += 1;
            continue;
        }
        args["cursor"] = out["next_cursor"].clone();
        pages.push(out);
        if args["cursor"].is_null() {
            break;
        }
    }
    assert_eq!(refused, 1);
    let mut wanted = files(0..50, 5);
    wanted.extend(files(1000..1250, 5));
    assert_each_once(&column(&pages, "path"), &paths(&wanted));
}
