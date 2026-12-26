//! `oss_fetch_docs` against recorded pages: Vite's `llms.txt` and one page it
//! lists, one page of axum's docs folder (both MIT licensed), and small
//! made-up pages for the refusals.

use std::collections::HashMap;

use oss_core::call_tool;
use oss_live::{LiveEngine, LiveEngineConfig};
use serde_json::{json, Value};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const VITE_INDEX: &str = include_str!("pages/vite-llms.txt");
const VITE_HMR: &str = include_str!("pages/vite-api-hmr.md");
const AXUM_STATE: &str = include_str!("pages/axum-with-state.md");

/// GitHub and ecosyste.ms on one server, the docs site on another.
struct World {
    github: MockServer,
    site: MockServer,
}

fn text(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.to_string(), "text/plain; charset=utf-8")
}

async fn on(server: &MockServer, at: &str, answer: ResponseTemplate) {
    Mock::given(method("GET")).and(path(at)).respond_with(answer).mount(server).await;
}

impl World {
    async fn new(homepage: &str, files: &[(&str, &str)]) -> Self {
        let world = World { github: MockServer::start().await, site: MockServer::start().await };
        let meta = json!({
            "full_name": "acme/zorb", "html_url": "https://github.com/acme/zorb",
            "homepage": homepage, "metadata": { "files": {} }
        });
        on(&world.github, "/api/v1/repositories/lookup", ResponseTemplate::new(200).set_body_json(meta)).await;
        let tree: Vec<Value> =
            files.iter().map(|(p, t)| json!({"path": p, "type": "blob", "size": t.len()})).collect();
        let tree = json!({"sha": "x", "truncated": false, "tree": tree});
        on(&world.github, "/repos/acme/zorb/git/trees/HEAD", ResponseTemplate::new(200).set_body_json(tree)).await;
        for (at, body) in files {
            on(&world.github, &format!("/acme/zorb/HEAD/{at}"), text(body)).await;
        }
        world
    }

    async fn engine(&self) -> LiveEngine {
        let mut config = LiveEngineConfig::all_at(self.github.uri());
        config.docs_site_stand_ins = HashMap::from([("docs.zorb.example".to_string(), self.site.uri())]);
        tokio::task::spawn_blocking(move || LiveEngine::with_config(config)).await.unwrap()
    }

    async fn ask(&self, pattern: &str) -> Value {
        ask(&self.engine().await, json!({"repo": "acme/zorb", "pattern": pattern})).await.unwrap()
    }

    async fn site_requests(&self) -> Vec<String> {
        self.site.received_requests().await.unwrap().iter().map(|r| r.url.path().to_string()).collect()
    }
}

async fn ask(engine: &LiveEngine, args: Value) -> Result<Value, oss_core::ToolError> {
    let engine = engine.clone();
    tokio::task::spawn_blocking(move || call_tool(&engine, "oss_fetch_docs", Some(args))).await.unwrap()
}

fn not_read(out: &Value) -> String {
    out["not_read"].to_string()
}

#[tokio::test]
async fn an_answer_comes_from_a_page_listed_in_llms_txt() {
    let world = World::new("https://docs.zorb.example", &[]).await;
    on(&world.site, "/llms.txt", text(VITE_INDEX)).await;
    on(&world.site, "/guide/api-hmr.md", text(VITE_HMR)).await;
    for pattern in ["hmr dispose side effects", "How do I clean up side effects of a module during HMR?"] {
        let out = world.ask(pattern).await;
        let row = &out["results"][0];
        assert_eq!(row["source"], "docs site", "{pattern}: {out}");
        assert_eq!(row["source_url"], "https://docs.zorb.example/guide/api-hmr.md");
        assert!(row["heading"].as_str().unwrap().starts_with("HMR API > "), "{row}");
        assert!(row["quote"].as_str().unwrap().contains("dispose"), "{row}");
        assert!(VITE_HMR.contains(row["quote"].as_str().unwrap()), "the quote must be the page's own text");
    }
}

#[tokio::test]
async fn an_answer_comes_from_the_docs_folder() {
    let files = [
        ("axum/src/docs/routing/with_state.md", AXUM_STATE),
        ("axum/src/lib.rs", "fn main() {}"),
        ("docs/zh/with_state.md", "translated"),
    ];
    let world = World::new("", &files).await;
    let out = world.ask("share application state with handlers").await;
    let row = &out["results"][0];
    assert_eq!(row["source"], "docs folder", "{out}");
    assert_eq!(row["page"], "axum/src/docs/routing/with_state.md");
    assert!(row["source_url"].as_str().unwrap().starts_with("https://github.com/acme/zorb/blob/HEAD/axum/src/docs/"));
    assert!(out["results"].to_string().contains("with_state("));
    assert_eq!(out["partial"], false);
    assert!(world.site_requests().await.is_empty());
}

#[tokio::test]
async fn only_github_can_say_that_a_repository_is_not_there() {
    let world = World::new("", &[("docs/pool.md", "# Pool\n\nSet the pool size.")]).await;
    world.github.reset().await;
    on(&world.github, "/api/v1/repositories/lookup", ResponseTemplate::new(404)).await;
    let engine = world.engine().await;
    let args = json!({"repo": "acme/zorb", "pattern": "pool size"});
    let missing = ask(&engine, args.clone()).await.unwrap_err();
    assert!(matches!(missing, oss_core::ToolError::NotFound { .. }), "{missing:?}");

    let tree = json!({"sha": "x", "truncated": false, "tree": [{"path": "docs/pool.md", "type": "blob", "size": 30}]});
    on(&world.github, "/repos/acme/zorb/git/trees/HEAD", ResponseTemplate::new(200).set_body_json(tree)).await;
    on(&world.github, "/acme/zorb/HEAD/docs/pool.md", text("# Pool\n\nSet the pool size.")).await;
    let out = ask(&world.engine().await, args).await.unwrap();
    assert_eq!(out["results"][0]["page"], "docs/pool.md", "{out}");
    assert!(out.to_string().contains("does not know this repository"), "{out}");
}

#[tokio::test]
async fn a_homepage_that_points_inside_is_never_contacted() {
    let private = MockServer::start().await;
    Mock::given(method("GET")).respond_with(text("- [Secret](/secret.md)")).expect(0).mount(&private).await;
    let port = private.address().port();
    for homepage in [
        format!("http://127.0.0.1:{port}"),
        format!("https://127.0.0.1:{port}"),
        "https://localhost".into(),
        "https://169.254.169.254/latest".into(),
        "https://[::1]/".into(),
        "https://user:pw@docs.zorb.example/".into(),
    ] {
        let world = World::new(&homepage, &[("docs/a.md", "# A\n\nsecret things")]).await;
        let out = world.ask("secret").await;
        assert!(not_read(&out).contains("refused"), "{homepage}: {out}");
        assert_eq!(out["results"].as_array().unwrap().len(), 1, "the repository still answers");
        assert!(world.site_requests().await.is_empty());
    }
}

#[tokio::test]
async fn redirects_and_links_that_leave_the_site_are_not_followed() {
    let world = World::new("https://docs.zorb.example", &[]).await;
    let index = "# Zorb\n\n- [Pool settings](/pool.md)\n- [Pool secrets](https://169.254.169.254/pool.md)\n- [Pool of others](https://other.example/pool.md)\n- [Pool moved](/moved.md)\n";
    on(&world.site, "/llms.txt", text(index)).await;
    on(&world.site, "/pool.md", text("# Pool\n\nThe pool holds ten.")).await;
    let home = ResponseTemplate::new(302).insert_header("location", "https://127.0.0.1/pool.md");
    on(&world.site, "/moved.md", home).await;
    let out = world.ask("pool").await;
    assert!(out["results"].to_string().contains("The pool holds ten."));
    let said = not_read(&out);
    assert!(said.contains("2 links in llms.txt that leave"), "{said}");
    assert!(said.contains("moved.md: refused: a bare IP address"), "{said}");
}

#[tokio::test]
async fn big_and_html_pages_are_named_as_not_read() {
    let world = World::new("https://docs.zorb.example", &[]).await;
    on(&world.site, "/llms.txt", text("- [Pool big](/pool-big.md)\n- [Pool web](/pool-web)\n- [Pool all](/llms-full.txt)\n")).await;
    on(&world.site, "/pool-big.md", text(&"pool ".repeat(300_000))).await;
    on(&world.site, "/pool-web", ResponseTemplate::new(200).set_body_raw("<html>pool", "text/html")).await;
    let out = world.ask("pool").await;
    let said = not_read(&out);
    assert!(said.contains("pool-big.md: refused: over the size limit"), "{said}");
    assert!(said.contains("pool-web: an HTML page"), "{said}");
    assert!(!world.site_requests().await.contains(&"/llms-full.txt".to_string()));
    assert!(!out["results"].to_string().contains("<html>"));
}

#[tokio::test]
async fn a_lookup_sends_few_requests_and_a_second_one_fewer() {
    let files: Vec<(String, String)> =
        (0..80).map(|i| (format!("docs/pool/part{i}.md"), format!("# Part {i}\n\npool number {i}"))).collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let world = World::new("https://docs.zorb.example", &files).await;
    let index: String = (0..80).map(|i| format!("- [Pool {i}](/pool/{i})\n")).collect();
    on(&world.site, "/llms.txt", text(&index)).await;
    Mock::given(path_regex("^/pool/.*md$")).respond_with(text("# Pool\n\npool page")).mount(&world.site).await;
    let engine = world.engine().await;
    let out = ask(&engine, json!({"repo": "acme/zorb", "pattern": "pool"})).await.unwrap();
    assert!(not_read(&out).contains("68 of 80 docs files"), "{out}");
    assert!(not_read(&out).contains("74 of 80 pages"), "{out}");
    let requests = || async {
        (world.github.received_requests().await.unwrap().len(), world.site.received_requests().await.unwrap().len())
    };
    // ecosyste.ms, README, file list, a big request that fails, 12 files; two places for llms.txt, 6 pages.
    assert_eq!(requests().await, (16, 8));
    ask(&engine, json!({"repo": "acme/zorb", "pattern": "pool", "limit": 20})).await.unwrap();
    assert_eq!(requests().await, (17, 8), "the same pages are not fetched twice");
}

#[tokio::test]
async fn more_pages_are_read_when_the_first_ones_do_not_answer() {
    let mut files: Vec<(String, String)> =
        (0..15).map(|i| (format!("docs/pool{i}.md"), "# Pool\n\nAbout the pool.".into())).collect();
    files.push(("docs/settings.md".into(), "# Settings\n\nThe pool drains with `drain`.".into()));
    let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let world = World::new("", &files).await;
    let out = world.ask("drain pool").await;
    assert_eq!(out["results"][0]["page"], "docs/settings.md", "{out}");
    assert!(out.get("not_read").is_none(), "{out}");
}

#[tokio::test]
async fn a_large_docs_folder_is_searched_by_its_text() {
    // No name says which file has the answer.
    let files: Vec<(String, String)> = (0..150).map(|i| (format!("docs/part{i:03}.md"), String::new())).collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let world = World::new("", &files).await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(|request: &wiremock::Request| {
            let sent: Value = request.body_json().unwrap();
            let mut found = serde_json::Map::new();
            for i in 0..100 {
                let Some(path) = sent["variables"][format!("p{i}")].as_str() else { break };
                let text = if path == "HEAD:docs/part149.md" { "# Limits\n\nThe pool drains at ten." } else { "# Part\n\nText." };
                found.insert(format!("f{i}"), json!({"text": text, "isTruncated": false}));
            }
            ResponseTemplate::new(200).set_body_json(json!({"data": {"repository": found}}))
        })
        .mount(&world.github)
        .await;
    let engine = world.engine().await;
    for limit in [5, 6] {
        let args = json!({"repo": "acme/zorb", "pattern": "when does the pool drain", "limit": limit});
        let out = ask(&engine, args).await.unwrap();
        assert_eq!(out["results"][0]["page"], "docs/part149.md", "{out}");
        assert!(out.get("not_read").is_none(), "{out}");
    }
    let sent = world.github.received_requests().await.unwrap();
    // ecosyste.ms, README, file list and two big requests, for both lookups.
    assert_eq!(sent.len(), 5);
}

#[tokio::test]
async fn an_index_of_a_shared_host_must_name_the_project() {
    for (index, counts) in [("# Host\n\nPages of many projects.", false), ("# Host\n\n- [zorb](/zorb/pool.md)", true)] {
        let world = World::new("https://docs.zorb.example/zorb", &[]).await;
        on(&world.site, "/llms.txt", text(index)).await;
        on(&world.site, "/zorb/pool.md", text("# Pool\n\nThe pool holds ten.")).await;
        let out = world.ask("pool projects").await;
        assert_eq!(out["results"].as_array().is_some_and(|rows| !rows.is_empty()), counts, "{out}");
    }
}

#[tokio::test]
async fn a_file_the_file_server_does_not_give_comes_from_the_api() {
    let world = World::new("", &[]).await;
    let tree = json!({"sha": "x", "truncated": false, "tree": [{"path": "docs/pool.md", "type": "blob"}]});
    world.github.reset().await;
    on(&world.github, "/repos/acme/zorb/git/trees/HEAD", ResponseTemplate::new(200).set_body_json(tree)).await;
    let file = json!({"path": "docs/pool.md", "size": 9, "encoding": "base64", "content": "cG9vbCBvZiB0ZW4="});
    let answer = ResponseTemplate::new(200).set_body_json(file);
    on(&world.github, "/repos/acme/zorb/contents/docs/pool.md", answer).await;
    on(&world.github, "/acme/zorb/HEAD/docs/pool.md", ResponseTemplate::new(503)).await;
    // ecosyste.ms knows the project but no homepage.
    let meta = json!({"full_name": "acme/zorb", "metadata": {"files": {}}});
    on(&world.github, "/api/v1/repositories/lookup", ResponseTemplate::new(200).set_body_json(meta)).await;
    let out = world.ask("pool").await;
    assert_eq!(out["results"][0]["quote"], "pool of ten", "{out}");
    assert_eq!(out["partial"], false);
}

#[tokio::test]
async fn paging_shows_every_passage_once() {
    let body: String = (0..30).map(|i| format!("## Pool {i}\n\npool text {i} {}\n\n", "more ".repeat(300))).collect();
    let world = World::new("", &[("docs/pool.md", &body)]).await;
    let engine = world.engine().await;
    let (mut seen, mut cursor) = (Vec::new(), None::<String>);
    loop {
        let mut args = json!({"repo": "acme/zorb", "pattern": "pool", "limit": 20});
        if let Some(c) = &cursor {
            args["cursor"] = json!(c);
        }
        let out = ask(&engine, args).await.unwrap();
        assert!(out.to_string().len() <= oss_core::BYTE_CAP);
        seen.extend(out["results"].as_array().unwrap().iter().map(|r| r["line"].as_u64().unwrap()));
        cursor = out["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    let count = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!((count, seen.len()), (30, 30));
    for bad in ["off:5", "off:5~00000000", "nope"] {
        let args = json!({"repo": "acme/zorb", "pattern": "pool", "cursor": bad});
        assert_eq!(ask(&engine, args).await.unwrap_err().code(), "invalid_value", "{bad}");
    }
}

#[tokio::test]
async fn docs_host_is_used_instead_of_the_homepage() {
    let world = World::new("https://elsewhere.example", &[]).await;
    on(&world.site, "/llms.txt", text("# Zorb\n\nThe pool holds ten.\n")).await;
    let engine = world.engine().await;
    let args = json!({"repo": "acme/zorb", "pattern": "pool", "docs_host": "docs.zorb.example"});
    let out = ask(&engine, args).await.unwrap();
    assert_eq!(out["results"][0]["source_url"], "https://docs.zorb.example/llms.txt");
    let args = json!({"repo": "acme/zorb", "pattern": "pool", "docs_host": "127.0.0.1"});
    let out = ask(&engine, args).await.unwrap();
    assert!(not_read(&out).contains("refused"), "{out}");
}

#[tokio::test]
async fn a_failed_source_is_said_and_the_others_still_answer() {
    let world = World::new("https://docs.zorb.example", &[("docs/pool.md", "# Pool\n\npool of ten")]).await;
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(500)).mount(&world.site).await;
    let out = world.ask("pool").await;
    assert_eq!(out["results"].as_array().unwrap().len(), 1);
    assert_eq!(out["partial"], true);
    assert!(out["incomplete"].as_str().unwrap().contains("docs-site"), "{out}");
}

#[tokio::test]
async fn a_weak_or_empty_answer_names_pages_to_open() {
    let mut files: Vec<(String, String)> = (0..40)
        .map(|i| (format!("docs/part{i}.md"), format!("# Part {i}\n\nThe pool is a thing of part {i}.")))
        .collect();
    files.push(("docs/eviction.md".into(), "# Eviction\n\nOld things go first.".into()));
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    let world = World::new("", &files).await;

    // Weak: one common word is found, the rare ones are not.
    let args = json!({"repo": "acme/zorb", "pattern": "pool quiesce backpressure hysteresis", "limit": 2});
    let engine = world.engine().await;
    let out = ask(&engine, args.clone()).await.unwrap();
    let pages = out["other_pages"]["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 15, "{out}");
    let shown: Vec<&Value> = out["results"].as_array().unwrap().iter().map(|r| &r["page"]).collect();
    assert!(pages.iter().all(|p| !shown.contains(&&p["page"])), "{out}");
    assert!(pages[0]["title"].as_str().unwrap().starts_with("Part "), "{out}");
    let note = out["other_pages"]["note"].as_str().unwrap();
    assert!(note.starts_with("15 of ") && note.contains("oss_fetch_file"), "{note}");
    assert!(out["warnings"].to_string().contains("does not show that the docs lack it"), "{out}");

    // Only the first page of an answer has them.
    let mut second = args;
    second["cursor"] = out["next_cursor"].clone();
    let second = ask(&engine, second).await.unwrap();
    assert!(second.get("other_pages").is_none(), "{second}");

    // Empty: nothing matches, and the pages are still named. The site's own
    // titles are cleaned like any other text.
    let small = World::new("https://docs.zorb.example", &[("docs/pool.md", "# Pool\n\nIt holds ten.")]).await;
    let index: String = (0..20).map(|i| format!("- [Lease \u{202e}{i}](/lease{i}.md)\n")).collect();
    on(&small.site, "/llms.txt", text(&index)).await;
    let out = small.ask("hysteresis").await;
    assert_eq!(out["results"].as_array().unwrap().len(), 0);
    assert!(out["warnings"].to_string().contains("no match in the "), "{out}");
    let named = out["other_pages"].to_string();
    assert!(named.contains("https://docs.zorb.example/lease1"), "{named}");
    assert!(named.contains("Lease <U+202E>"), "{named}");
    assert!(!named.contains('\u{202e}'), "{named}");

    // A clear answer needs none.
    let out = world.ask("eviction").await;
    assert_eq!(out["results"][0]["page"], "docs/eviction.md", "{out}");
    assert!(out.get("other_pages").is_none(), "{out}");
}

#[tokio::test]
async fn a_page_that_leads_to_another_site_is_not_the_projects_page() {
    let world = World::new("https://docs.zorb.example", &[]).await;
    let other = MockServer::start().await;
    on(&other, "/pool.md", text("# Pool\n\nThe pool holds forty.")).await;
    let index = "# Zorb\n\n- [Pool](/pool.md)\n- [Home of the pool](https://docs.zorb.example/)\n";
    on(&world.site, "/llms.txt", text(index)).await;
    let away = ResponseTemplate::new(302).insert_header("location", "https://other.example/pool.md");
    on(&world.site, "/pool.md", away).await;
    let mut config = LiveEngineConfig::all_at(world.github.uri());
    // `docs.zorb.example.md` is what the front page's address plus `.md` would be.
    config.docs_site_stand_ins = HashMap::from([
        ("docs.zorb.example".to_string(), world.site.uri()),
        ("other.example".to_string(), other.uri()),
        ("docs.zorb.example.md".to_string(), other.uri()),
    ]);
    let engine = tokio::task::spawn_blocking(move || LiveEngine::with_config(config)).await.unwrap();
    let out = ask(&engine, json!({"repo": "acme/zorb", "pattern": "pool"})).await.unwrap();
    assert!(!out["results"].to_string().contains("forty"), "{out}");
    assert!(not_read(&out).contains("leads to another site"), "{out}");
    let asked: Vec<String> =
        other.received_requests().await.unwrap().iter().map(|r| r.url.path().to_string()).collect();
    assert_eq!(asked, ["/pool.md"], "only the redirect may reach the other host");
}

#[tokio::test]
async fn the_token_goes_to_the_api_only() {
    let world = World::new("https://docs.zorb.example", &[("docs/pool.md", "# Pool\n\nIt holds ten.")]).await;
    on(&world.site, "/llms.txt", text("# Zorb\n\n- [Lease](/lease.md)\n")).await;
    on(&world.site, "/lease.md", text("# Lease\n\nA pool lease.")).await;
    world.ask("pool lease").await;
    let has_token = |r: &wiremock::Request| r.headers.contains_key("authorization");
    let site = world.site.received_requests().await.unwrap();
    assert!(site.len() >= 2 && !site.iter().any(has_token));
    let github = world.github.received_requests().await.unwrap();
    let raw: Vec<_> = github.iter().filter(|r| r.url.path().starts_with("/acme/zorb/HEAD/")).collect();
    assert!(!raw.is_empty() && !raw.into_iter().any(has_token));
    assert!(github.iter().filter(|r| r.url.path().starts_with("/repos/")).any(has_token), "the control");
}

#[tokio::test]
async fn what_was_not_read_is_named() {
    let big = format!("# Zorb\n\n{}", "pool ".repeat(300_000));
    let files = [("README.md", big.as_str()), ("docs/c# pool.md", "# Pool\n\nIt holds ten."), ("docs/zh/pool.md", "x")];
    let world = World::new("", &files).await;
    // The file asked for has an encoded name.
    on(&world.github, "/acme/zorb/HEAD/docs/c%23%20pool.md", text("# Pool\n\nIt holds ten.")).await;
    let out = world.ask("pool holds").await;
    assert!(not_read(&out).contains("README.md: refused"), "{out}");
    assert!(not_read(&out).contains("tests or copies: 1"), "{out}");
    assert!(!out["backend_status"].to_string().contains("README"), "{out}");
    let row = &out["results"][0];
    assert_eq!(row["source_url"], "https://github.com/acme/zorb/blob/HEAD/docs/c%23%20pool.md#pool", "{out}");
}

#[tokio::test]
async fn a_code_host_is_no_docs_site() {
    let world = World::new("", &[]).await;
    let args = json!({"repo": "acme/zorb", "pattern": "pool", "docs_host": "github.com"});
    let error = ask(&world.engine().await, args).await.unwrap_err();
    assert_eq!(error.code(), "invalid_value");
    assert!(world.github.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_hostile_index_costs_little_and_is_cut() {
    let world = World::new("https://docs.zorb.example", &[]).await;
    let index = format!("# Zorb\n\n{}", "](/a.md)".repeat(100_000));
    on(&world.site, "/llms.txt", text(&index)).await;
    let started = std::time::Instant::now();
    let out = world.ask("pool").await;
    // Seconds at most; the room is for a busy machine.
    assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    assert!(not_read(&out).contains("after the first 5000"), "{out}");
    assert!(out.to_string().len() <= oss_core::BYTE_CAP);
}

/// A page that is not read is named by its address, and a site can list
/// addresses of up to 1,000 characters.
#[tokio::test]
async fn long_addresses_do_not_break_the_size_limit() {
    let world = World::new("https://docs.zorb.example", &[]).await;
    let links: String =
        (0..12).map(|n| format!("- [Pool {n}](https://docs.zorb.example/pool-{n}-{}.md)\n", "a".repeat(950))).collect();
    on(&world.site, "/llms.txt", text(&format!("# Zorb\n\n{links}"))).await;
    let out = world.ask("pool").await;
    assert!(oss_core::wire_len(&out) <= oss_core::BYTE_CAP, "{} bytes", oss_core::wire_len(&out));
    assert!(not_read(&out).contains("docs.zorb.example/pool-"), "{out}");
}

#[tokio::test]
async fn the_page_named_like_the_search_leads_the_list() {
    // Tried first, but only a web page; the other links are named otherwise.
    let world = World::new("https://docs.zorb.example", &[]).await;
    let mut index = String::from("- [Quiesce a pool](/quiesce)\n- [Trap](https://me:pw@docs.zorb.example:8443/quiesce)\n");
    index.extend((0..20).map(|i| format!("- [Part {i}](/part{i})\n")));
    on(&world.site, "/llms.txt", text(&index)).await;
    let html = ResponseTemplate::new(200).set_body_raw("<p>x", "text/html");
    Mock::given(method("GET")).and(path_regex("^/(quiesce|part[0-9]+)$")).respond_with(html).mount(&world.site).await;
    let out = world.ask("quiesce hysteresis").await;
    let pages = &out["other_pages"]["pages"];
    assert_eq!(pages[0]["page"], "https://docs.zorb.example/quiesce", "{out}");
    assert_eq!(pages[0]["title"], "Quiesce a pool");
    assert!(!pages.to_string().contains("pw@"), "{out}");

    // An unread file that fits comes before links that do not.
    let files: Vec<(String, String)> =
        (0..40).map(|i| (format!("docs/quiesce{i}.md"), "# Part\n\nText.".to_string())).collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    let world = World::new("https://docs.zorb.example", &files).await;
    let index: String = (0..30).map(|i| format!("- [Part {i}](/part{i}.md)\n")).collect();
    on(&world.site, "/llms.txt", text(&index)).await;
    let out = world.ask("quiesce hysteresis").await;
    let pages = out["other_pages"]["pages"].as_array().unwrap();
    assert!(pages[0]["page"].as_str().unwrap().starts_with("docs/quiesce"), "{out}");
}
