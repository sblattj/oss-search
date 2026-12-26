//! Python, Rust and .NET packages in `oss_search_repos`: what they look like,
//! how they meet GitHub and npm, and that a registry in trouble costs only its
//! own rows. One wiremock server plays every service; all names are invented.

use std::time::{Duration, Instant};

use oss_core::call_tool;
use oss_live::{LiveEngine, LiveEngineConfig};
use serde_json::{json, Value};
use wiremock::matchers::{method, path, path_regex, query_param, query_param_contains};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PYPI: &str = "/api/v1/search";
const CRATES: &str = "/api/v1/crates";
const NUGET_LIST: &str = "/v3/index.json";
const NUGET: &str = "/query";

async fn search(server: &MockServer, args: Value) -> Value {
    let mut config = LiveEngineConfig::all_at(server.uri());
    config.package_search = true;
    config.package_search_limit = Duration::from_secs(2);
    search_with(config, args).await.0
}

async fn search_with(config: LiveEngineConfig, args: Value) -> (Value, Duration) {
    tokio::task::spawn_blocking(move || {
        let engine = LiveEngine::with_config(config);
        let started = Instant::now();
        let out = call_tool(&engine, "oss_search_repos", Some(args)).unwrap();
        (out, started.elapsed())
    })
    .await
    .unwrap()
}

fn ok(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

async fn answer(server: &MockServer, at: &str, priority: u8, with: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(with)
        .with_priority(priority)
        .mount(server)
        .await;
}

fn pypi_rows(rows: &[(&str, &str, u64)]) -> ResponseTemplate {
    let rows: Vec<Value> = rows
        .iter()
        .map(|(name, what, used)| {
            json!({"name": name, "description": what, "status": null,
                   "dependent_packages_count": used, "latest_release_number": "1.0"})
        })
        .collect();
    ok(json!({"total": rows.len(), "results": rows}))
}

fn crate_rows(rows: &[(&str, &str, u64)]) -> ResponseTemplate {
    let rows: Vec<Value> = rows
        .iter()
        .map(|(name, what, used)| {
            json!({"name": name, "description": what, "downloads": used,
                   "repository": format!("https://github.com/acme/{name}")})
        })
        .collect();
    ok(json!({"crates": rows, "meta": {"total": rows.len()}}))
}

fn nuget_rows(rows: &[(&str, &str, u64)]) -> ResponseTemplate {
    let rows: Vec<Value> = rows
        .iter()
        .map(|(name, what, used)| {
            json!({"id": name, "description": what, "totalDownloads": used,
                   "projectUrl": "https://zorblat.example"})
        })
        .collect();
    ok(json!({"totalHits": rows.len(), "data": rows}))
}

/// The lookup of one package at ecosyste.ms, its repository included.
async fn lookup(server: &MockServer, registry: &str, name: &str, dependents: u64, repo: &str, stars: u64) {
    let body = json!({
        "name": name,
        "dependent_packages_count": dependents,
        "repository_url": format!("https://github.com/{repo}"),
        "normalized_licenses": ["MIT"],
        "repo_metadata": {
            "full_name": repo,
            "html_url": format!("https://github.com/{repo}"),
            "repository_url": "https://repos.example/api/v1/repositories/1",
            "stargazers_count": stars,
            "forks_count": 1,
            "pushed_at": "2999-01-01T00:00:00Z",
            "archived": false,
            "language": "C++"
        }
    });
    let at = format!("/api/v1/registries/{registry}/packages/{name}");
    answer(server, &at, 1, ok(body)).await;
}

async fn github(server: &MockServer, repos: &[(&str, u64)]) {
    let items: Vec<Value> = repos
        .iter()
        .map(|(name, stars)| {
            json!({"full_name": name, "html_url": format!("https://github.com/{name}"),
                   "description": "a repo", "language": "Rust", "stargazers_count": stars,
                   "forks_count": 1, "pushed_at": "2999-01-01T00:00:00Z", "archived": false,
                   "license": {"spdx_id": "MIT"}, "topics": []})
        })
        .collect();
    let body = json!({"total_count": items.len(), "incomplete_results": false, "items": items});
    answer(server, "/search/repositories", 5, ok(body)).await;
}

async fn npms(server: &MockServer, packages: &[(&str, &str)]) {
    let results: Vec<Value> = packages
        .iter()
        .map(|(name, repo)| {
            json!({"package": {"name": name, "description": "an npm package", "license": "MIT",
                   "links": {"repository": repo}}, "score": {"final": 0.5}})
        })
        .collect();
    answer(server, "/v2/search", 5, ok(json!({"total": results.len(), "results": results}))).await;
}

/// Every service up. "zorblat parser" is known everywhere.
async fn all_well() -> MockServer {
    let server = MockServer::start().await;
    let what = "A zorblat parser";
    answer(&server, PYPI, 5, pypi_rows(&[("pyzorb", what, 500)])).await;
    answer(&server, CRATES, 5, crate_rows(&[("rzorb", what, 5_000_000)])).await;
    let list = json!({"resources": [
        {"@id": format!("{}{NUGET}", server.uri()), "@type": "SearchQueryService"}
    ]});
    answer(&server, NUGET_LIST, 5, ok(list)).await;
    answer(&server, NUGET, 5, nuget_rows(&[("NZorb", what, 5_000_000)])).await;
    github(&server, &[("acme/ghzorb", 50)]).await;
    npms(&server, &[("jzorb", "https://github.com/acme/jzorb")]).await;
    lookup(&server, "pypi.org", "pyzorb", 500, "acme/pyzorb", 900).await;
    lookup(&server, "crates.io", "rzorb", 300, "acme/rzorb", 900).await;
    lookup(&server, "nuget.org", "nzorb", 200, "acme/nzorb", 900).await;
    server
}

fn names(out: &Value) -> Vec<String> {
    out["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["package"].as_str().or(r["repo"].as_str()).unwrap().to_string())
        .collect()
}

fn row<'a>(out: &'a Value, name: &str) -> &'a Value {
    out["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["package"] == name || r["repo"] == name)
        .unwrap_or_else(|| panic!("{name} missing in {:?}", names(out)))
}

fn backend<'a>(out: &'a Value, name: &str) -> Option<&'a Value> {
    out["backend_status"].as_array().unwrap().iter().find(|s| s["backend"] == name)
}

async fn asked(server: &MockServer, at: &str) -> usize {
    let all = server.received_requests().await.unwrap();
    all.iter().filter(|r| r.url.path() == at).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn rows_name_their_registry_and_link_to_the_source() {
    let server = all_well().await;
    let out = search(&server, json!({"query": "zorblat parser"})).await;
    for (name, registry, repo, dependents) in [
        ("pyzorb", "pypi", "acme/pyzorb", 500),
        ("rzorb", "crates.io", "acme/rzorb", 300),
        ("NZorb", "nuget", "acme/nzorb", 200),
    ] {
        let row = row(&out, name);
        assert_eq!(row["registry"], registry);
        assert_eq!(row["repo"], repo);
        assert_eq!(row["url"], format!("https://github.com/{repo}"));
        assert_eq!(row["stars"], 900);
        assert_eq!(row["dependents"], dependents);
        assert_eq!(row["what"], "A zorblat parser");
        assert_eq!(row["license"], "MIT");
        assert_eq!(backend(&out, registry).unwrap()["status"], "ok");
    }
    assert_eq!(row(&out, "jzorb")["registry"], "npm");
    assert_eq!(row(&out, "acme/ghzorb")["registry"], Value::Null);
    assert_eq!(out["partial"], false);
}

/// The heart of it: any registry service, in any kind of trouble.
#[tokio::test(flavor = "multi_thread")]
async fn a_registry_in_trouble_costs_only_its_own_rows() {
    type Trouble = (&'static str, fn() -> ResponseTemplate);
    let troubles: [Trouble; 4] = [
        ("down", || ResponseTemplate::new(503)),
        ("slow", || ResponseTemplate::new(200).set_delay(Duration::from_secs(60))),
        ("rubbish", || ResponseTemplate::new(200).set_body_string("<html>hello</html>")),
        ("other JSON", || ok(json!({"message": "moved"}))),
    ];
    let services = [
        (PYPI, "pypi", "pyzorb"),
        (CRATES, "crates.io", "rzorb"),
        (NUGET, "nuget", "NZorb"),
        (NUGET_LIST, "nuget", "NZorb"),
    ];
    for (at, registry, lost) in services {
        for (trouble, response) in troubles {
            let case = format!("{at} {trouble}");
            let server = all_well().await;
            answer(&server, at, 1, response()).await;
            let mut config = LiveEngineConfig::all_at(server.uri());
            config.package_search = true;
            config.package_search_limit = Duration::from_secs(2);
            let (out, took) = search_with(config, json!({"query": "zorblat parser"})).await;
            let rows = names(&out);
            for name in ["pyzorb", "rzorb", "NZorb", "jzorb", "acme/ghzorb"] {
                assert_eq!(rows.iter().any(|r| r == name), name != lost, "{case}: {name} in {rows:?}");
            }
            let status = backend(&out, registry).unwrap();
            assert_eq!(status["status"], "error", "{case}: {status}");
            assert!(status["detail"].as_str().unwrap().contains("failed"), "{case}: {status}");
            assert_eq!(out["partial"], true, "{case}");
            assert!(took < Duration::from_secs(15), "{case} took {took:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn all_registries_down_leave_github_and_npm() {
    let server = all_well().await;
    for at in [PYPI, CRATES, NUGET_LIST] {
        answer(&server, at, 1, ResponseTemplate::new(503)).await;
    }
    let out = search(&server, json!({"query": "zorblat parser"})).await;
    let mut rows = names(&out);
    rows.sort();
    assert_eq!(rows, ["acme/ghzorb", "jzorb"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn packages_come_when_github_and_npm_are_down() {
    let server = all_well().await;
    for at in ["/v2/search", "/search/repositories"] {
        answer(&server, at, 1, ResponseTemplate::new(503)).await;
    }
    let out = search(&server, json!({"query": "zorblat parser"})).await;
    let mut rows = names(&out);
    rows.sort();
    assert_eq!(rows, ["NZorb", "pyzorb", "rzorb"]);
    assert_eq!(out["partial"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_lookups_keep_the_rows_and_say_so() {
    let server = all_well().await;
    Mock::given(path_regex("^/api/v1/registries/(pypi|crates|nuget).*"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .mount(&server)
        .await;
    // Mounted later with the same priority: the working lookups go first, so
    // ask for a package that has none.
    answer(&server, PYPI, 1, pypi_rows(&[("other-zorb", "A zorblat parser", 40)])).await;
    let out = search(&server, json!({"query": "zorblat parser", "language": "python"})).await;
    let row = row(&out, "other-zorb");
    assert_eq!(row["dependents"], 40, "known from the search itself");
    let status = backend(&out, "pypi").unwrap();
    assert_eq!(status["status"], "degraded");
    assert!(status["detail"].as_str().unwrap().contains("1 of 1 package lookups"), "{status}");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_language_asks_only_its_services() {
    for (language, row_name, used, unused) in [
        ("python", "pyzorb", PYPI, [CRATES, NUGET_LIST, "/v2/search"]),
        ("rust", "rzorb", CRATES, [PYPI, NUGET_LIST, "/v2/search"]),
        ("C#", "NZorb", NUGET_LIST, [PYPI, CRATES, "/v2/search"]),
    ] {
        let server = all_well().await;
        let out = search(&server, json!({"query": "zorblat parser", "language": language})).await;
        // The repository is C++: the registry, not GitHub, makes it that language.
        row(&out, row_name);
        assert!(asked(&server, used).await > 0, "{language}");
        for at in unused {
            assert_eq!(asked(&server, at).await, 0, "{language} asked {at}");
        }
        assert!(backend(&out, "npms.io").is_none(), "{language}");
    }
    let server = all_well().await;
    let out = search(&server, json!({"query": "zorblat parser", "language": "typescript"})).await;
    row(&out, "jzorb");
    for at in [PYPI, CRATES, NUGET_LIST] {
        assert_eq!(asked(&server, at).await, 0, "typescript asked {at}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_found_twice_is_one_row() {
    let server = all_well().await;
    github(&server, &[]).await;
    answer(
        &server,
        "/search/repositories",
        1,
        ok(json!({"total_count": 1, "incomplete_results": false, "items": [
            {"full_name": "Acme/RZorb", "html_url": "https://github.com/Acme/RZorb",
             "description": "from GitHub", "language": "Rust", "stargazers_count": 1234,
             "forks_count": 1, "pushed_at": "2999-01-01T00:00:00Z", "archived": false,
             "license": null, "topics": []}
        ]})),
    )
    .await;
    // The npm package of the same repository, less used than the crate.
    answer(
        &server,
        "/v2/search",
        1,
        ok(json!({"total": 1, "results": [{"package": {"name": "rzorb-js", "description": "x",
            "links": {"repository": "https://github.com/acme/rzorb"}}, "score": {"final": 0.5}}]})),
    )
    .await;
    let out = search(&server, json!({"query": "zorblat parser"})).await;
    let row = row(&out, "rzorb");
    assert_eq!(row["registry"], "crates.io");
    assert_eq!(row["stars"], 1234, "GitHub's own number");
    assert_eq!(row["other_packages"], json!(["rzorb-js (npm)"]));
    let sources = row["sources"].as_array().unwrap();
    for source in ["github", "npms.io", "crates.io", "ecosyste.ms"] {
        assert!(sources.contains(&json!(source)), "{sources:?}");
    }
    assert_eq!(names(&out).len(), 3, "{:?}", names(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_exact_name_is_first_in_its_language() {
    let server = all_well().await;
    // Its registry's search hides it behind better known ones, and its
    // repository has few stars.
    let many: Vec<(String, &str, u64)> =
        (0..30).map(|i| (format!("quux-{i}"), "quux things", 9_000)).collect();
    let many: Vec<(&str, &str, u64)> = many.iter().map(|(n, w, u)| (n.as_str(), *w, *u)).collect();
    answer(&server, PYPI, 1, pypi_rows(&many)).await;
    lookup(&server, "pypi.org", "quux", 0, "acme/quux", 2).await;
    let out = search(&server, json!({"query": "Quux", "language": "python"})).await;
    let first = &out["results"][0];
    assert_eq!(first["repo"], "acme/quux", "{:?}", names(&out));
    assert_eq!(first["name_match"], "exact");
    // With no language, a namesake nobody uses does not lead.
    let out = search(&server, json!({"query": "Quux", "limit": 30})).await;
    assert_ne!(out["results"][0]["repo"], "acme/quux");
    assert_eq!(row(&out, "acme/quux")["registry"], "pypi");

    // A famous project of that name on GitHub does not take its place.
    github_one(&server, "big/quux", 50_000).await;
    let out = search(&server, json!({"query": "quux", "language": "python"})).await;
    assert_eq!(names(&out)[..2], ["quux", "big/quux"]);
}

async fn github_one(server: &MockServer, name: &str, stars: u64) {
    let body = json!({"total_count": 1, "incomplete_results": false, "items": [
        {"full_name": name, "html_url": format!("https://github.com/{name}"), "description": "other",
         "language": "Python", "stargazers_count": stars, "forks_count": 1,
         "pushed_at": "2999-01-01T00:00:00Z", "archived": false, "license": null, "topics": []}]});
    answer(server, "/search/repositories", 1, ok(body)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_projects_on_one_web_page_stay_two() {
    let server = all_well().await;
    let page = |id: u8| format!("https://corp.example/products/view?id={id}");
    let rows = json!({"totalHits": 2, "data": [
        {"id": "ZorbA", "description": "A zorblat parser", "totalDownloads": 5_000_000, "projectUrl": page(1)},
        {"id": "ZorbB", "description": "Another zorblat parser", "totalDownloads": 6_000_000, "projectUrl": page(2)}]});
    answer(&server, NUGET, 1, ok(rows)).await;
    let out = search(&server, json!({"query": "zorblat parser", "language": "C#"})).await;
    assert_eq!(row(&out, "ZorbA")["url"], page(1));
    assert_eq!(row(&out, "ZorbB")["url"], page(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registry_that_is_down_does_not_make_a_project_look_dead() {
    let server = all_well().await;
    github_one(&server, "acme/quux", 5).await;
    answer(&server, PYPI, 1, ResponseTemplate::new(503)).await;
    let gone = ResponseTemplate::new(503);
    answer(&server, "/api/v1/registries/pypi.org/packages/quux", 1, gone).await;
    let out = search(&server, json!({"query": "quux", "language": "python"})).await;
    assert_eq!(row(&out, "acme/quux")["name_match"], "exact");
}

#[tokio::test(flavor = "multi_thread")]
async fn four_wordings_fit_crates_ios_pace() {
    let server = all_well().await;
    answer(&server, CRATES, 1, crate_rows(&[])).await;
    let mut config = LiveEngineConfig::all_at(server.uri());
    config.package_search = true;
    config.uncapped_limiters = false;
    let args = json!({"query": "zorblat parser with glimmer support", "language": "rust",
                      "wordings": ["glimmer widget frob", "snark gizmo", "wibble thing"]});
    let (out, _) = search_with(config, args).await;
    let status = backend(&out, "crates.io").unwrap();
    assert_eq!(status["status"], "ok", "{status}");
    assert!(asked(&server, CRATES).await >= 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_was_left_out_is_said() {
    let server = all_well().await;
    let many: Vec<String> = (0..20).map(|i| format!("zorb-{i}")).collect();
    let rows: Vec<(&str, &str, u64)> =
        many.iter().map(|n| (n.as_str(), "A zorblat parser", 9_000)).collect();
    answer(&server, CRATES, 1, crate_rows(&rows)).await;
    let detail = |out: &Value| backend(out, "crates.io").unwrap()["detail"].to_string();
    let out = search(&server, json!({"query": "zorblat parser"})).await;
    assert!(detail(&out).contains("more matches than were ranked"), "{}", detail(&out));
    // Nobody knows the stars of these.
    let out = search(&server, json!({"query": "zorblat parser", "language": "rust", "min_stars": 1})).await;
    assert!(detail(&out).contains("min_stars left out 15 packages"), "{}", detail(&out));
    let out = search(
        &server,
        json!({"query": "zorb a1; zorb b1; zorb c1", "wordings": ["zorb d1", "zorb e1"]}),
    )
    .await;
    assert!(detail(&out).contains("not searched: `zorb e1`"), "{}", detail(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn rows_say_how_many_wordings_found_them_and_keep_their_registry_when_concise() {
    let server = all_well().await;
    let args = json!({"query": "zorblat parser", "wordings": ["parser zorblat"], "language": "rust"});
    let out = search(&server, args).await;
    assert_eq!(row(&out, "acme/rzorb")["wordings_matched"], 2);
    let args = json!({"query": "zorblat parser", "language": "rust", "response_format": "concise"});
    let out = search(&server, args).await;
    assert_eq!(row(&out, "acme/rzorb")["registry"], "crates.io");
    assert_eq!(row(&out, "acme/rzorb")["package"], "rzorb");
}

#[tokio::test(flavor = "multi_thread")]
async fn githubs_search_syntax_is_not_sent_to_the_registries() {
    let server = all_well().await;
    let out = search(&server, json!({"query": "zorblat user:acme"})).await;
    for (at, name) in [(PYPI, "pypi"), (CRATES, "crates.io"), (NUGET_LIST, "nuget")] {
        assert_eq!(asked(&server, at).await, 0);
        let detail = backend(&out, name).unwrap()["detail"].as_str().unwrap();
        assert!(detail.contains("not asked"), "{detail}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn registry_rows_do_not_stop_githubs_shorter_searches() {
    let server = all_well().await;
    answer(&server, "/v2/search", 1, ok(json!({"total": 0, "results": []}))).await;
    let nothing = json!({"total_count": 0, "incomplete_results": false, "items": []});
    Mock::given(path("/search/repositories"))
        .and(query_param_contains("q", "glimmer"))
        .respond_with(ok(nothing))
        .with_priority(1)
        .mount(&server)
        .await;
    let out = search(&server, json!({"query": "zorblat parser glimmer"})).await;
    row(&out, "acme/ghzorb");
    row(&out, "rzorb");
    let note = out["fewer_words"]["note"].as_str().unwrap();
    assert!(note.contains("package registries"), "{note}");
}

#[tokio::test(flavor = "multi_thread")]
async fn filler_words_are_not_searched() {
    let server = all_well().await;
    Mock::given(path(CRATES))
        .and(query_param("q", "zorblat parser"))
        .respond_with(crate_rows(&[("found-it", "A zorblat parser", 9_000)]))
        .with_priority(1)
        .mount(&server)
        .await;
    let out = search(&server, json!({"query": "a zorblat parser library for rust"})).await;
    row(&out, "found-it");
    assert_eq!(asked(&server, PYPI).await, 0, "rust is named in the search");
}

#[test]
fn registries_are_on_by_default() {
    let config = LiveEngineConfig::default();
    assert!(config.package_search);
    assert_eq!(config.crates_io_base, "https://crates.io");
    assert_eq!(config.nuget_base, "https://api.nuget.org");
}

async fn queries(server: &MockServer, at: &str) -> Vec<String> {
    let all = server.received_requests().await.unwrap();
    let text = |r: &wiremock::Request| r.url.query_pairs().find(|(k, _)| k == "q").map(|(_, v)| v.to_string());
    all.iter().filter(|r| r.url.path() == at).filter_map(text).collect()
}

/// GitHub finds something only without the word "glimmer".
async fn nothing_with_glimmer(server: &MockServer) {
    Mock::given(path("/search/repositories"))
        .and(query_param_contains("q", "glimmer"))
        .respond_with(ok(json!({"total_count": 0, "incomplete_results": false, "items": []})))
        .with_priority(1)
        .mount(server)
        .await;
}

async fn two_nuget_packages(server: &MockServer, link: &str) {
    let rows = json!({"totalHits": 2, "data": [
        {"id": "ZorbA", "description": "A zorblat parser", "totalDownloads": 5_000_000, "projectUrl": link},
        {"id": "ZorbB", "description": "Another zorblat parser", "totalDownloads": 6_000_000, "projectUrl": link}]});
    answer(server, NUGET, 1, ok(rows)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_is_no_repository_joins_nothing() {
    let args = json!({"query": "zorblat parser", "language": "C#"});
    let server = all_well().await;
    two_nuget_packages(&server, "https://github.com/orgs/acme/repositories").await;
    let out = search(&server, args.clone()).await;
    row(&out, "ZorbA");
    row(&out, "ZorbB");
    // A lookup that knows no repository says so with an empty object.
    let server = all_well().await;
    let page = "https://corp.example/products/view";
    two_nuget_packages(&server, page).await;
    for name in ["zorba", "zorbb"] {
        let body = json!({"name": name, "repository_url": page, "repo_metadata": {}});
        answer(&server, &format!("/api/v1/registries/nuget.org/packages/{name}"), 1, ok(body)).await;
    }
    let out = search(&server, args).await;
    row(&out, "ZorbA");
    row(&out, "ZorbB");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_path_on_another_forge_is_another_project() {
    let server = all_well().await;
    github_one(&server, "acme/glzorb", 5_000).await;
    let link = "https://gitlab.com/acme/glzorb";
    let rows = json!({"crates": [{"name": "glzorb", "description": "A zorblat parser",
                                  "downloads": 5_000_000, "repository": link}], "meta": {"total": 1}});
    answer(&server, CRATES, 1, ok(rows)).await;
    // A lookup may give the path without saying on which forge.
    let body = json!({"name": "glzorb", "repository_url": link,
                      "repo_metadata": {"full_name": "acme/glzorb", "stargazers_count": 3}});
    answer(&server, "/api/v1/registries/crates.io/packages/glzorb", 1, ok(body)).await;
    let out = search(&server, json!({"query": "zorblat parser"})).await;
    let rows = out["results"].as_array().unwrap();
    let package = rows.iter().find(|r| r["package"] == "glzorb").unwrap();
    assert_eq!(package["stars"], 3, "{package}");
    assert!(package["url"].as_str().unwrap().contains("gitlab.com"), "{package}");
    assert!(rows.iter().any(|r| r["repo"] == "acme/glzorb" && r["stars"] == 5_000), "{rows:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limited_pypi_search_leaves_the_other_lookups_alone() {
    let server = all_well().await;
    let limited = ResponseTemplate::new(429).insert_header("retry-after", "60");
    answer(&server, PYPI, 1, limited).await;
    let late = Duration::from_millis(300);
    let what = "A zorblat parser";
    answer(&server, CRATES, 1, crate_rows(&[("rzorb", what, 5_000_000)]).set_delay(late)).await;
    answer(&server, NUGET, 1, nuget_rows(&[("NZorb", what, 5_000_000)]).set_delay(late)).await;
    let out = search(&server, json!({"query": "zorblat parser", "min_stars": 1})).await;
    row(&out, "rzorb");
    row(&out, "NZorb");
    assert!(out["incomplete"].as_str().unwrap().contains("pypi"), "{}", out["incomplete"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_package_stays_away() {
    let server = all_well().await;
    let gone = json!({"name": "quux", "status": "removed", "description": "gone"});
    answer(&server, PYPI, 1, ok(json!({"total": 1, "results": [gone.clone()]}))).await;
    answer(&server, "/api/v1/registries/pypi.org/packages/quux", 1, ok(gone)).await;
    let out = search(&server, json!({"query": "quux", "language": "python"})).await;
    assert!(!names(&out).contains(&"quux".to_string()), "{:?}", names(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn wordings_a_registry_did_not_search_are_named() {
    let server = all_well().await;
    let args = json!({"query": "zorblat parser", "wordings": ["gizmo user:acme"]});
    let out = search(&server, args).await;
    assert!(out["incomplete"].as_str().unwrap().contains("`gizmo user:acme`"), "{}", out["incomplete"]);
    let args = json!({"query": "zorb a1; zorb b1; zorb c1", "wordings": ["zorb d1", "zorb e1"]});
    let out = search(&server, args).await;
    assert_eq!(out["partial"], true);
    assert!(out["incomplete"].as_str().unwrap().contains("`zorb e1`"), "{}", out["incomplete"]);
    // One wording fails: it is the one that is named.
    let server = all_well().await;
    Mock::given(path(NUGET))
        .and(query_param_contains("q", "gizmo"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .mount(&server)
        .await;
    let args = json!({"query": "zorblat parser", "wordings": ["snark gizmo"], "language": "C#"});
    let out = search(&server, args).await;
    let status = backend(&out, "nuget").unwrap()["detail"].to_string();
    assert!(status.contains("for `snark gizmo`"), "{status}");
}

#[tokio::test(flavor = "multi_thread")]
async fn notes_only_say_what_is_so() {
    let args = json!({"query": "zorblat parser glimmer", "language": "rust"});
    let server = all_well().await;
    nothing_with_glimmer(&server).await;
    let out = search(&server, args).await;
    let note = out["fewer_words"]["note"].as_str().unwrap();
    assert!(note.contains("GitHub had nothing") && !note.contains("npm"), "{note}");
    // The stars leave no row of a registry, so the note has none either.
    let server = all_well().await;
    nothing_with_glimmer(&server).await;
    answer(&server, "/v2/search", 1, ok(json!({"total": 0, "results": []}))).await;
    github_one(&server, "acme/famous", 5_000).await;
    nothing_with_glimmer(&server).await;
    let out = search(&server, json!({"query": "zorblat parser glimmer", "min_stars": 1_000})).await;
    let note = out["fewer_words"]["note"].as_str().unwrap_or("");
    assert!(!note.contains("package registries"), "{note}");
    // Zero stars leave nothing out.
    let server = all_well().await;
    answer(&server, CRATES, 1, crate_rows(&[("nostars", "A zorblat parser", 5_000_000)])).await;
    let args = json!({"query": "zorblat parser", "language": "rust", "min_stars": 0});
    let out = search(&server, args).await;
    row(&out, "nostars");
    assert!(!backend(&out, "crates.io").unwrap()["detail"].to_string().contains("min_stars"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scoped_name_asks_npm_only_where_npm_is_asked() {
    for (language, wanted) in [(Some("rust"), 0), (None, 1)] {
        let server = all_well().await;
        let mut args = json!({"query": "@acme/zorb"});
        if let Some(language) = language {
            args["language"] = json!(language);
        }
        search(&server, args).await;
        let all = server.received_requests().await.unwrap();
        let npm = all.iter().filter(|r| r.url.path().contains("npmjs.org")).count();
        assert_eq!(npm.min(1), wanted, "{language:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn joined_words_are_found() {
    let server = all_well().await;
    github(&server, &[]).await;
    answer(&server, NUGET, 1, nuget_rows(&[("NZorb", "Helpers for ASP.NET", 500_000_000)])).await;
    let out = search(&server, json!({"query": "asp.net", "language": "C#"})).await;
    row(&out, "NZorb");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_language_that_is_the_subject_is_searched() {
    let server = all_well().await;
    search(&server, json!({"query": "python interpreter", "language": "rust"})).await;
    // Once by relevance, once by downloads.
    assert_eq!(queries(&server, CRATES).await, ["python interpreter"; 2]);
    let server = all_well().await;
    search(&server, json!({"query": "zorblat parser", "wordings": ["rust zorblat"]})).await;
    assert!(asked(&server, PYPI).await > 0 && asked(&server, NUGET).await > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn quoted_words_are_never_loosened() {
    let server = all_well().await;
    let args = json!({"query": "\"zorblat parser glimmer\"", "language": "rust"});
    search(&server, args).await;
    // Once by relevance, once by downloads.
    assert_eq!(queries(&server, CRATES).await, ["zorblat parser glimmer"; 2]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_too_long_for_pypi_says_so() {
    let server = all_well().await;
    let words: Vec<String> = (0..45).map(|i| format!("word{i:02}x")).collect();
    let out = search(&server, json!({"query": words.join(" "), "language": "python"})).await;
    let status = backend(&out, "pypi").unwrap();
    assert!(status["detail"].to_string().contains("only its first 32 words"), "{status}");
    let server = all_well().await;
    let out = search(&server, json!({"query": "z".repeat(300), "language": "python"})).await;
    assert_eq!(asked(&server, PYPI).await, 0, "nothing to send");
    let status = backend(&out, "pypi").unwrap();
    assert!(status["detail"].to_string().contains("longer than it accepts"), "{status}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_lookup_does_not_make_a_package_look_dead() {
    let server = all_well().await;
    github(&server, &[]).await;
    answer(&server, PYPI, 1, pypi_rows(&[("quux", "quux tool", 0)])).await;
    let at = "/api/v1/registries/pypi.org/packages/quux";
    answer(&server, at, 1, ResponseTemplate::new(503)).await;
    let out = search(&server, json!({"query": "quux"})).await;
    assert_eq!(row(&out, "quux")["name_match"], "exact");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_exact_npm_name_is_first_in_its_language() {
    let server = all_well().await;
    let hit = json!({"package": {"name": "quux", "links": {"repository": "https://github.com/acme/quux"}},
                     "score": {"final": 0.5}});
    answer(&server, "/v2/search", 1, ok(json!({"total": 1, "results": [hit]}))).await;
    lookup(&server, "npmjs.org", "quux", 0, "acme/quux", 2).await;
    github_one(&server, "big/quux", 50_000).await;
    let out = search(&server, json!({"query": "quux", "language": "typescript"})).await;
    assert_eq!(names(&out)[0], "quux", "{:?}", names(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_package_that_is_gone_is_no_further_match() {
    let server = all_well().await;
    let rows = json!([{"name": "pyzorb", "description": "A zorblat parser"},
                      {"name": "oldzorb", "description": "A zorblat parser", "status": "removed"}]);
    answer(&server, PYPI, 1, ok(json!({"total": 2, "results": rows}))).await;
    let out = search(&server, json!({"query": "zorblat parser", "language": "python"})).await;
    let detail = backend(&out, "pypi").unwrap()["detail"].to_string();
    assert!(!detail.contains("more matches"), "{detail}");
}

#[tokio::test(flavor = "multi_thread")]
async fn every_failed_wording_is_named_with_its_own_reason() {
    let server = all_well().await;
    for word in ["prompts", "gizmo", "wibble"] {
        Mock::given(path(CRATES))
            .and(query_param_contains("q", word))
            .respond_with(ResponseTemplate::new(503).set_body_string("down ".repeat(80)))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    let limited = ResponseTemplate::new(429).insert_header("retry-after", "60");
    answer(&server, "/api/v1/registries/crates.io/packages/newzorb", 1, limited).await;
    answer(&server, CRATES, 2, crate_rows(&[("newzorb", "A zorblat parser", 5_000_000)])).await;
    let args = json!({"query": "zorblat parser", "language": "rust",
                      "wordings": ["interactive menu prompts", "snark gizmo", "wibble thing"]});
    let out = search(&server, args).await;
    let said = out["incomplete"].as_str().unwrap();
    for part in ["`interactive", "`snark gizmo`", "`wibble thing`", "lookups at ecosyste.ms failed"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    // A word nobody can send is one reason, a broken service another.
    let server = all_well().await;
    Mock::given(path(PYPI))
        .and(query_param_contains("q", "gizmo"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .mount(&server)
        .await;
    let args = json!({"query": "z".repeat(300), "wordings": ["snark gizmo"], "language": "python"});
    let out = search(&server, args).await;
    let said = backend(&out, "pypi").unwrap()["detail"].as_str().unwrap();
    let gizmo = said.split("; ").find(|part| part.contains("snark gizmo")).unwrap();
    assert!(gizmo.contains("503") && !gizmo.contains("longer"), "{said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_first_part_is_not_a_failure() {
    let server = all_well().await;
    let words: Vec<String> = (0..45).map(|i| format!("word{i:02}x")).collect();
    let query = format!("{} with backoff", words.join(" "));
    let out = search(&server, json!({"query": query, "language": "python"})).await;
    let detail = backend(&out, "pypi").unwrap()["detail"].to_string();
    assert!(detail.contains("first 32 words") && !detail.contains("failed"), "{detail}");
}

#[tokio::test(flavor = "multi_thread")]
async fn several_wordings_in_githubs_syntax_are_named() {
    let server = all_well().await;
    let args = json!({"query": "zorblat user:acme", "wordings": ["gizmo user:acme"]});
    let out = search(&server, args).await;
    assert!(out["incomplete"].as_str().unwrap().contains("`gizmo user:acme`"), "{}", out["incomplete"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quoted_search_ignores_lone_signs() {
    let server = all_well().await;
    answer(&server, NUGET, 1, nuget_rows(&[("NDrag", "Drag & drop for grids", 5_000_000)])).await;
    let out = search(&server, json!({"query": "\"drag & drop\"", "language": "C#"})).await;
    row(&out, "NDrag");
}

#[tokio::test(flavor = "multi_thread")]
async fn many_reasons_hide_no_wording() {
    let server = all_well().await;
    for (word, code) in [("zorblat", 500), ("picker", 502), ("prompts", 503)] {
        Mock::given(path(PYPI))
            .and(query_param_contains("q", word))
            .respond_with(ResponseTemplate::new(code))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    let args = json!({"query": "zorblat parser; terminal picker widget; selection menu prompts",
                      "wordings": ["fuzzy line finder", "interactive filter", "gizmo user:acme"],
                      "language": "python"});
    let out = search(&server, args).await;
    let said = out["incomplete"].as_str().unwrap();
    for part in ["500", "502", "503", "`interactive  ... lter`", "`gizmo user:acme`"] {
        assert!(said.contains(part), "{part}: {said}");
    }
}

/// Everything slow at once: GitHub needs its time for each of four wordings
/// and a registry hangs. One limit holds for all of it, and the answer has what
/// came in time and names what did not.
#[tokio::test(flavor = "multi_thread")]
async fn slow_wordings_and_a_hung_registry_share_one_limit() {
    let server = all_well().await;
    let hit = json!({"full_name": "acme/ghzorb", "html_url": "https://github.com/acme/ghzorb",
                     "description": "a repo", "language": "Rust", "stargazers_count": 50, "forks_count": 1,
                     "pushed_at": "2999-01-01T00:00:00Z", "archived": false, "topics": []});
    let slow = ok(json!({"total_count": 1, "incomplete_results": false, "items": [hit]}));
    answer(&server, "/search/repositories", 1, slow.set_delay(Duration::from_millis(1_400))).await;
    answer(&server, CRATES, 1, crate_rows(&[]).set_delay(Duration::from_secs(60))).await;
    let mut config = LiveEngineConfig::all_at(server.uri());
    config.package_search = true;
    config.package_search_limit = Duration::from_secs(2);
    config.repo_search_deadline = Duration::from_secs(4);

    let args = json!({"query": "zorblat parser", "wordings": ["parse zorblat", "zorblat reader", "zorblat grammar"]});
    let (out, took) = search_with(config, args).await;

    assert!(took < Duration::from_secs(7), "took {took:?}");
    let names = names(&out);
    for name in ["acme/ghzorb", "pyzorb", "NZorb"] {
        assert!(names.iter().any(|n| n.contains(name)), "{name}: {names:?}");
    }
    let said = out["incomplete"].as_str().unwrap();
    assert!(said.contains("github") && said.contains("crates.io"), "{said}");
    assert!(said.contains("zorblat grammar"), "{said}");
}

/// Long texts full of quotes from every source at once, and reasons for what is
/// missing: the answer stays under the limit and paging still shows every row.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_answer_of_every_source_stays_under_the_size_limit() {
    let server = all_well().await;
    let what = "zorblat parser \"\\\" ".repeat(400);
    let named = |start: &str| -> Vec<String> { (0..15).map(|n| format!("{start}{n}")).collect() };
    let (py, rs, net) = (named("pyz"), named("rz"), named("NZ"));
    let rows = |of: &[String]| -> Vec<(String, u64)> { of.iter().map(|n| (n.clone(), 5_000)).collect() };
    let (py, rs, net) = (rows(&py), rows(&rs), rows(&net));
    let with_text = |of: &[(String, u64)]| -> Vec<(String, String, u64)> {
        of.iter().map(|(n, u)| (n.clone(), what.clone(), *u)).collect()
    };
    let (py, rs, net) = (with_text(&py), with_text(&rs), with_text(&net));
    fn refs(of: &[(String, String, u64)]) -> Vec<(&str, &str, u64)> {
        of.iter().map(|(n, w, u)| (n.as_str(), w.as_str(), *u)).collect()
    }
    answer(&server, PYPI, 2, pypi_rows(&refs(&py))).await;
    answer(&server, CRATES, 2, crate_rows(&refs(&rs))).await;
    answer(&server, NUGET, 2, nuget_rows(&refs(&net))).await;
    let wordings = json!(["zorblat reader", "gizmo user:acme", "snark user:acme"]);
    let (mut seen, mut cursor) = (Vec::new(), Value::Null);
    for page in 0.. {
        assert!(page < 20, "no end: {seen:?}");
        let mut args = json!({"query": "zorblat parser", "wordings": wordings, "limit": 30});
        if !cursor.is_null() {
            args["cursor"] = cursor;
        }
        let out = search(&server, args).await;
        let bytes = oss_core::wire_len(&out);
        assert!(bytes <= oss_core::BYTE_CAP, "page {page}: {bytes} bytes");
        seen.extend(names(&out));
        cursor = out["next_cursor"].clone();
        if cursor.is_null() {
            assert_eq!(seen.len() as u64, out["total"].as_u64().unwrap(), "{seen:?}");
            break;
        }
    }
    let every = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), every, "a row came twice");
    assert!(every > 20, "{every} rows");
}

/// A well used package with only one of the words must not pass one that GitHub
/// found by the whole search.
async fn popular_with_one_of_the_words(server: &MockServer) {
    answer(server, NUGET, 1, nuget_rows(&[("NBig", "A parser", 5_000_000)])).await;
    answer(server, PYPI, 1, pypi_rows(&[])).await;
    answer(server, CRATES, 1, crate_rows(&[])).await;
    let project = json!({"full_name": "acme/ghzorb", "html_url": "https://github.com/acme/ghzorb",
        "description": "a repo", "language": "Rust", "stargazers_count": 2000, "forks_count": 1,
        "pushed_at": "2999-01-01T00:00:00Z", "archived": false, "topics": []});
    let found = json!({"total_count": 1, "incomplete_results": false, "items": [project]});
    answer(server, "/search/repositories", 1, ok(found)).await;
    answer(server, "/v2/search", 1, ok(json!({"total": 0, "results": []}))).await;
    lookup(server, "nuget.org", "nbig", 5_000, "acme/nbig", 9_000).await;
}

fn assert_parts_make_the_score(row: &Value) {
    let parts: f64 = row["contributions"].as_object().unwrap().values().map(|v| v.as_f64().unwrap()).sum();
    assert!((parts - row["score"].as_f64().unwrap()).abs() < 0.001, "{row}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_popular_package_with_one_of_the_words_stays_behind_the_project() {
    let server = all_well().await;
    popular_with_one_of_the_words(&server).await;
    let out = search(&server, json!({"query": "zorblat parser"})).await;
    assert_eq!(names(&out), ["acme/ghzorb", "NBig"]);
    assert_parts_make_the_score(row(&out, "NBig"));
}

#[tokio::test(flavor = "multi_thread")]
async fn with_a_language_a_popular_package_keeps_its_full_weight() {
    let server = all_well().await;
    popular_with_one_of_the_words(&server).await;
    let any = search(&server, json!({"query": "zorblat parser"})).await;
    let dotnet = search(&server, json!({"query": "zorblat parser", "language": "csharp"})).await;
    let popularity = |out: &Value| row(out, "NBig")["contributions"]["popularity"].as_f64().unwrap();
    assert!(popularity(&any) < 0.8 * popularity(&dotnet), "{} {}", popularity(&any), popularity(&dotnet));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_package_with_every_word_keeps_its_full_weight() {
    let server = all_well().await;
    let any = search(&server, json!({"query": "zorblat parser"})).await;
    let python = search(&server, json!({"query": "zorblat parser", "language": "python"})).await;
    let (any, python) = (row(&any, "pyzorb"), row(&python, "pyzorb"));
    assert_eq!(any["contributions"], python["contributions"]);
    assert_parts_make_the_score(any);
}

/// One wording of several fits the package: it counts for that one only.
#[tokio::test(flavor = "multi_thread")]
async fn a_package_found_by_one_of_three_wordings_gets_a_third() {
    let server = all_well().await;
    let args = json!({"query": "zorblat parser", "language": "csharp"});
    let one = search(&server, args).await;
    let args = json!({"query": "zorblat parser", "wordings": ["glimmer tool", "frobnicate files"],
                      "language": "csharp"});
    let three = search(&server, args).await;
    let order = |out: &Value| row(out, "NZorb")["contributions"]["package_order"].as_f64().unwrap();
    let share = order(&three) / order(&one);
    assert!((share - 1.0 / 3.0).abs() < 0.01, "{share}");
}

/// Another package of the same repository does not lend its words, be it
/// little used or used almost as much.
#[tokio::test(flavor = "multi_thread")]
async fn a_popular_package_does_not_borrow_the_words_of_another_one() {
    let server = all_well().await;
    popular_with_one_of_the_words(&server).await;
    let alone = search(&server, json!({"query": "zorblat parser"})).await;
    for downloads in [10, 4_000_000] {
        let server = all_well().await;
        let both = nuget_rows(&[
            ("NBig", "A parser", 5_000_000),
            ("NBig.Other", "A zorblat parser", downloads),
        ]);
        answer(&server, NUGET, 1, both).await;
        popular_with_one_of_the_words(&server).await;
        lookup(&server, "nuget.org", "nbig.other", 0, "acme/nbig", 9_000).await;
        let out = search(&server, json!({"query": "zorblat parser"})).await;
        assert_eq!(names(&out), ["acme/ghzorb", "NBig"], "{downloads}");
        assert_eq!(row(&out, "NBig")["other_packages"], json!(["NBig.Other"]));
        assert_eq!(row(&out, "NBig")["contributions"], row(&alone, "NBig")["contributions"], "{downloads}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_package_github_found_too_keeps_its_full_weight() {
    let server = all_well().await;
    popular_with_one_of_the_words(&server).await;
    let alone = search(&server, json!({"query": "zorblat parser"})).await;
    let server = all_well().await;
    let found = json!({"total_count": 1, "incomplete_results": false, "items": [
        {"full_name": "acme/nbig", "html_url": "https://github.com/acme/nbig", "description": "a repo",
         "language": "C#", "stargazers_count": 9000, "forks_count": 1,
         "pushed_at": "2999-01-01T00:00:00Z", "archived": false, "topics": []}]});
    answer(&server, "/search/repositories", 1, ok(found)).await;
    popular_with_one_of_the_words(&server).await;
    let too = search(&server, json!({"query": "zorblat parser"})).await;
    let popularity = |out: &Value| row(out, "NBig")["contributions"]["popularity"].as_f64().unwrap();
    assert!(popularity(&alone) < 0.8 * popularity(&too), "{} {}", popularity(&alone), popularity(&too));
}

/// A wording the registry did not answer says nothing about the package, and
/// two phrases of one search are one search.
#[tokio::test(flavor = "multi_thread")]
async fn only_answered_searches_count_against_a_package() {
    let order = |out: &Value| row(out, "NZorb")["contributions"]["package_order"].as_f64().unwrap();
    let server = all_well().await;
    let one = order(&search(&server, json!({"query": "zorblat parser", "language": "csharp"})).await);
    let phrases = json!({"query": "zorblat parser; glimmer tool", "language": "csharp"});
    assert!((order(&search(&server, phrases).await) - one).abs() < 0.001);
    Mock::given(method("GET"))
        .and(path(NUGET))
        .and(query_param_contains("q", "glimmer"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .mount(&server)
        .await;
    let failed = json!({"query": "zorblat parser", "wordings": ["glimmer glimmery"], "language": "csharp"});
    assert!((order(&search(&server, failed).await) - one).abs() < 0.001);
}
