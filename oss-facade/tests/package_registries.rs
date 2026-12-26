//! The three package search clients against recorded answers (trimmed to the
//! fields that are read), and against services that are down, rate limited or
//! answering something else than they should.

use std::time::Duration;

use oss_facade::{
    CratesIoClient, FacadeError, NugetClient, PackageHit, PackageOrder, PypiClient, Registry,
    PACKAGE_USER_AGENT,
};
use serde_json::{json, Value};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CRATES: &str = include_str!("data/crates_io_search.json");
const NUGET: &str = include_str!("data/nuget_search.json");
const NUGET_INDEX: &str = include_str!("data/nuget_index.json");
const PYPI: &str = include_str!("data/ecosystems_pypi_search.json");

fn recorded(text: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::from_str::<Value>(text).unwrap())
}

fn named<'a>(hits: &'a [PackageHit], name: &str) -> &'a PackageHit {
    hits.iter().find(|h| h.name == name).unwrap_or_else(|| panic!("{name} missing"))
}

/// The recorded service list, with its search addresses on this server.
fn nuget_index(server: &MockServer) -> ResponseTemplate {
    recorded(
        &NUGET_INDEX
            .replace("https://azuresearch-usnc.nuget.org", &format!("{}/first", server.uri()))
            .replace("https://azuresearch-ussc.nuget.org", &format!("{}/second", server.uri())),
    )
}

async fn mount_nuget_index(server: &MockServer, times: u64) {
    Mock::given(path("/v3/index.json"))
        .respond_with(nuget_index(server))
        .expect(times)
        .mount(server)
        .await;
}

#[tokio::test]
async fn crates_io_names_itself_and_reads_the_recorded_answer() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/crates"))
        .and(query_param("q", "command line argument parser"))
        .and(query_param("per_page", "5"))
        .and(query_param("sort", "relevance"))
        .and(header("user-agent", PACKAGE_USER_AGENT))
        .respond_with(recorded(CRATES))
        .expect(1)
        .mount(&server)
        .await;
    let client = CratesIoClient::with_base(server.uri(), Duration::ZERO);
    let page = client
        .search("command line argument parser", 5, PackageOrder::Relevance)
        .await
        .unwrap();
    assert_eq!(page.total, Some(3080));
    assert_eq!(page.hits.len(), 5);
    let clap = named(&page.hits, "clap");
    assert_eq!(clap.registry, Registry::CratesIo);
    assert_eq!(clap.repository.as_deref(), Some("https://github.com/clap-rs/clap"));
    assert_eq!(clap.url, "https://crates.io/crates/clap");
    assert_eq!(clap.latest_version.as_deref(), Some("4.6.10"));
    assert!(clap.downloads.unwrap() > 1_000_000_000);
    // No finished release: the newest version there is.
    assert_eq!(
        named(&page.hits, "clap_cryo").latest_version.as_deref(),
        Some("4.3.21-cryo")
    );
}

#[test]
fn the_name_we_give_is_the_projects_public_address() {
    assert!(PACKAGE_USER_AGENT.starts_with("oss-search/"));
    assert!(PACKAGE_USER_AGENT.ends_with("(https://github.com/sblattj/oss-search)"));
    assert!(!PACKAGE_USER_AGENT.contains('@'));
}

#[tokio::test]
async fn crates_io_is_asked_at_most_once_a_second() {
    let server = MockServer::start().await;
    Mock::given(path("/api/v1/crates"))
        .respond_with(recorded(CRATES))
        .mount(&server)
        .await;
    let client = CratesIoClient::with_base(server.uri(), oss_facade::CRATES_IO_SPACING);
    // Time spent idle buys nothing: the second counts from the last request.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = std::time::Instant::now();
    for _ in 0..3 {
        client.search("x", 1, PackageOrder::Downloads).await.unwrap();
    }
    assert!(started.elapsed() >= Duration::from_millis(2000), "{:?}", started.elapsed());
    let soon = tokio::time::Instant::now() + Duration::from_millis(2500);
    assert_eq!(client.turns_before(soon), 2);
}

#[tokio::test]
async fn a_failed_crates_io_request_is_not_repeated_behind_the_pacer() {
    for refused in [
        ResponseTemplate::new(503),
        ResponseTemplate::new(429).insert_header("retry-after", "0"),
        ResponseTemplate::new(403).insert_header("retry-after", "0"),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/api/v1/crates")).respond_with(refused).expect(1).mount(&server).await;
        let client = CratesIoClient::with_base(server.uri(), Duration::ZERO);
        client.search("x", 1, PackageOrder::Downloads).await.unwrap_err();
    }
}

#[tokio::test]
async fn a_refusal_that_says_when_to_come_back_is_a_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(403).insert_header("retry-after", "60"))
        .expect(1)
        .mount(&server)
        .await;
    let ecosystems = oss_facade::EcosystemsClient::with_bases(server.uri(), server.uri());
    let pypi = ecosystems.pypi_search();
    let refused = pypi.search("x", 5, PackageOrder::Relevance).await.unwrap_err();
    assert!(matches!(refused, FacadeError::RateLimited { .. }), "{refused:?}");
    pypi.search("x", 5, PackageOrder::Relevance).await.unwrap_err();
    assert_eq!(server.received_requests().await.unwrap().len(), 1, "it pauses");
    // The lookups serve every registry, so they find out for themselves ...
    let limited = ResponseTemplate::new(429).insert_header("retry-after", "60");
    Mock::given(path("/api/v1/registries/pypi.org/packages/x")).respond_with(limited).mount(&server).await;
    ecosystems.package_metadata("pypi.org", "x").await.unwrap_err();
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    // ... and once refused, a fresh search waits for them.
    ecosystems.pypi_search().search("x", 5, PackageOrder::Relevance).await.unwrap_err();
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn crates_io_redirects_are_not_followed_behind_the_pacer() {
    let server = MockServer::start().await;
    let moved = ResponseTemplate::new(302).insert_header("location", "/moved");
    Mock::given(path("/api/v1/crates")).respond_with(moved).mount(&server).await;
    let client = CratesIoClient::with_base(server.uri(), Duration::ZERO);
    client.search("x", 1, PackageOrder::Downloads).await.unwrap_err();
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn nuget_asks_the_address_its_service_list_gives_and_keeps_it() {
    let server = MockServer::start().await;
    mount_nuget_index(&server, 1).await;
    Mock::given(path("/first/query"))
        .and(query_param("q", "mocking library"))
        .and(query_param("take", "4"))
        .and(query_param("prerelease", "false"))
        .and(query_param("semVerLevel", "2.0.0"))
        .and(header("user-agent", PACKAGE_USER_AGENT))
        .respond_with(recorded(NUGET))
        .expect(2)
        .mount(&server)
        .await;
    let client = NugetClient::with_base(server.uri());
    for _ in 0..2 {
        let page = client.search("mocking library", 4).await.unwrap();
        assert_eq!(page.hits.len(), 4);
        let moq = named(&page.hits, "Moq");
        assert_eq!(moq.registry, Registry::Nuget);
        assert_eq!(moq.repository.as_deref(), Some("https://github.com/moq/moq"));
        assert_eq!(moq.url, "https://www.nuget.org/packages/Moq");
        assert!(moq.keywords.contains(&"mocking".to_string()));
        assert!(moq.downloads.unwrap() > 1_000_000_000);
    }
}

#[tokio::test]
async fn nuget_tries_the_second_address_when_the_first_is_down() {
    let server = MockServer::start().await;
    mount_nuget_index(&server, 1).await;
    Mock::given(path("/first/query"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    Mock::given(path("/second/query"))
        .respond_with(recorded(NUGET))
        .expect(1)
        .mount(&server)
        .await;
    let page = NugetClient::with_base(server.uri()).search("x", 4).await.unwrap();
    assert_eq!(page.hits.len(), 4);
}

#[tokio::test]
async fn nuget_without_its_service_list_says_so() {
    let server = MockServer::start().await;
    let client = NugetClient::with_base(server.uri());
    let err = client.search("x", 4).await.unwrap_err().to_string();
    assert!(err.contains("service list") && err.contains("404"), "{err}");

    Mock::given(path("/v3/index.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"resources": []})))
        .mount(&server)
        .await;
    let err = client.search("x", 4).await.unwrap_err().to_string();
    assert!(err.contains("no search address"), "{err}");
}

#[tokio::test]
async fn pypi_is_searched_through_ecosystems() {
    let server = MockServer::start().await;
    let mut answer: Value = serde_json::from_str(PYPI).unwrap();
    let mut gone = answer["results"][0].clone();
    gone["name"] = json!("zorblat-gone");
    gone["status"] = json!("removed");
    answer["results"].as_array_mut().unwrap().push(gone);
    Mock::given(path("/api/v1/search"))
        .and(query_param("ecosystem", "pypi"))
        .and(query_param("q", "retry backoff"))
        .and(query_param("per_page", "5"))
        .and(query_param("sort", "dependent_packages_count"))
        .and(header("user-agent", PACKAGE_USER_AGENT))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .expect(1)
        .mount(&server)
        .await;
    let page = PypiClient::with_base(server.uri())
        .search("retry backoff", 5, PackageOrder::Dependents)
        .await
        .unwrap();
    assert_eq!(page.hits.len(), 4, "a removed package is left out");
    let backoff = named(&page.hits, "backoff");
    assert_eq!(backoff.registry, Registry::Pypi);
    assert_eq!(backoff.url, "https://pypi.org/project/backoff/");
    assert!(backoff.dependents.unwrap() > 1000);
    assert_eq!(backoff.repository, None);
}

/// One search on each client, all three on the same server.
async fn all_three(server: &MockServer) -> [Result<usize, FacadeError>; 3] {
    let crates = CratesIoClient::with_base(server.uri(), Duration::ZERO);
    let nuget = NugetClient::with_base(server.uri());
    let pypi = PypiClient::with_base(server.uri());
    [
        crates.search("x", 5, PackageOrder::Relevance).await.map(|p| p.hits.len()),
        nuget.search("x", 5).await.map(|p| p.hits.len()),
        pypi.search("x", 5, PackageOrder::Relevance).await.map(|p| p.hits.len()),
    ]
}

#[tokio::test]
async fn an_answer_of_another_shape_is_an_error_not_nothing_found() {
    for body in ["<html>blocked</html>", "{}", "[]", r#"{"crates":[{"no":"name"}],"data":[{"no":"id"}],"results":[{"no":"name"}]}"#] {
        let server = MockServer::start().await;
        mount_nuget_index(&server, 1).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .with_priority(9)
            .mount(&server)
            .await;
        for answer in all_three(&server).await {
            assert!(matches!(answer, Err(FacadeError::Decode { .. })), "{body}: {answer:?}");
        }
    }
}

#[tokio::test]
async fn one_odd_row_does_not_cost_the_others() {
    let server = MockServer::start().await;
    mount_nuget_index(&server, 1).await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "crates": [{"name": 7}, {"name": "zorb", "description": null}],
            "data": [{"id": null}, {"id": "Zorb", "tags": null}],
            "results": [{"name": null}, {"name": "zorb", "status": null}]
        })))
        .with_priority(9)
        .mount(&server)
        .await;
    for answer in all_three(&server).await {
        assert_eq!(answer.unwrap(), 1);
    }
}

#[tokio::test]
async fn a_rate_limited_service_is_left_alone_afterwards() {
    let server = MockServer::start().await;
    Mock::given(path("/api/v1/crates"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
        .expect(1)
        .mount(&server)
        .await;
    let client = CratesIoClient::with_base(server.uri(), Duration::ZERO);
    let first = client.search("x", 5, PackageOrder::Relevance).await.unwrap_err();
    assert!(matches!(first, FacadeError::RateLimited { .. }), "{first:?}");
    let second = client.search("x", 5, PackageOrder::Relevance).await.unwrap_err();
    assert!(second.to_string().contains("not called"), "{second}");
}
