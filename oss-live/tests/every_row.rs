//! Following `next_cursor` to the end shows every row the tool has exactly
//! once, and always ends. Made-up rows, wiremock sources, the real tool call.

use std::collections::BTreeSet;

use oss_core::{call_tool, ToolError};
use oss_live::{LiveEngine, LiveEngineConfig};
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const CAP: usize = 25_000;

async fn call(server: &MockServer, tool: &'static str, args: Value) -> Result<Value, ToolError> {
    let config = LiveEngineConfig::all_at(server.uri());
    tokio::task::spawn_blocking(move || {
        call_tool(&LiveEngine::with_config(config), tool, Some(args))
    })
    .await
    .unwrap()
}

/// Follow the cursors to the end; a walk that does not end fails.
async fn walk(server: &MockServer, tool: &'static str, args: Value) -> Vec<Value> {
    let mut pages: Vec<Value> = Vec::new();
    let mut args = args;
    for _ in 0..400 {
        let out = call(server, tool, args.clone()).await.unwrap();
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
    let all = files(0..28, 600);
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
async fn tree_labels_folders_and_submodules() {
    let server = MockServer::start().await;
    let all = [("lib".to_string(), "tree"), ("lib/a.rs".to_string(), "blob"), ("vendor".to_string(), "commit")];
    tree(&server, &all, false).await;
    let pages = walk(&server, "oss_repo_tree", json!({"repo": "acme/zorblat"})).await;
    assert_eq!(column(&pages, "type"), ["tree", "blob", "commit"]);
}
