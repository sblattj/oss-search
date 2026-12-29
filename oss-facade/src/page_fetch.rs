//! Reads text pages from web addresses a project names itself.
//!
//! Such an address is untrusted: whoever controls the repository picks it. So
//! only `https` on its normal port, only host names (no bare IP address), only
//! hosts whose every address is public, the same checks again after each
//! redirect, no proxy, no credentials, and hard limits on size, time and
//! number of requests. The address check sits in the resolver the connection
//! itself uses, so a name cannot answer differently between check and use.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use reqwest::{Client, Url};

use crate::http::{error_chain, header_value, make_client, MadeClient};

/// Longest one page may take, redirects included.
pub const PAGE_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_REDIRECTS: usize = 3;
const NOT_PUBLIC: &str = "its address is not public";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    /// Where the text came from, after redirects.
    pub url: String,
    pub text: String,
}

/// How a [`PageError::Failed`] for a 5xx answer begins.
const SERVER_ERROR: &str = "the server answered 5";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PageError {
    #[error("not found")]
    NotFound,
    /// Not read on purpose: unsafe, too big, or not text.
    #[error("refused: {0}")]
    Refused(String),
    #[error("an HTML page, only text and markdown are read")]
    Html,
    #[error("failed: {0}")]
    Failed(String),
}

/// The `https` form of an address a project gives, without query or fragment;
/// a bare host name is fine. `None` when it is no web address.
pub fn web_address(text: &str) -> Option<String> {
    let text = text.trim();
    let full = match text.split_once("://") {
        Some(("https", _)) => text.to_string(),
        Some(("http", rest)) => format!("https://{rest}"),
        Some(_) => return None,
        None => format!("https://{text}"),
    };
    let mut url = Url::parse(&full).ok()?;
    url.host_str()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

/// Where `link` on the page `from` leads, without its fragment.
pub fn follow_link(from: &str, link: &str) -> Option<String> {
    let mut url = Url::parse(from).ok()?.join(link).ok()?;
    url.set_fragment(None);
    Some(url.to_string())
}

/// The path of a file as it goes into an address: `c#.md` as `c%23.md`.
pub fn encode_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for c in path.chars() {
        if c.is_control() || " \"#%<>?[\\]^`{|}".contains(c) {
            c.encode_utf8(&mut [0; 4]).bytes().for_each(|b| encoded += &format!("%{b:02X}"));
        } else {
            encoded.push(c);
        }
    }
    encoded
}

/// Whether two addresses are on one site: the same host, or one of its
/// subdomains.
pub fn same_site(site: &str, other: &str) -> bool {
    let host = |text: &str| {
        let host = Url::parse(text).ok()?.host_str()?.to_ascii_lowercase();
        Some(host.strip_prefix("www.").unwrap_or(&host).to_string())
    };
    match (host(site), host(other)) {
        (Some(site), Some(other)) => other == site || other.ends_with(&format!(".{site}")),
        _ => false,
    }
}

/// How many more requests one lookup may send, redirects included.
#[derive(Debug)]
pub struct RequestBudget(AtomicUsize);

impl RequestBudget {
    pub fn new(requests: usize) -> Self {
        Self(AtomicUsize::new(requests))
    }

    fn is_spent(&self) -> bool {
        self.0.load(Ordering::SeqCst) == 0
    }

    /// Takes one request, or says that none is left.
    pub fn take_one(&self) -> bool {
        let mut left = self.0.load(Ordering::SeqCst);
        while left > 0 {
            match self.0.compare_exchange_weak(left, left - 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return true,
                Err(now) => left = now,
            }
        }
        false
    }

    fn take(&self) -> Result<(), PageError> {
        let spent = || PageError::Refused("the request limit of this lookup is used up".into());
        self.take_one().then_some(()).ok_or_else(spent)
    }
}

#[derive(Clone)]
pub struct PageFetcher {
    client: Arc<OnceLock<MadeClient>>,
    /// Hosts answered by a stand-in server, for tests. Every other host keeps
    /// every check; there is no switch that turns the checks off.
    stand_ins: Arc<HashMap<String, String>>,
    timeout: Duration,
}

impl Default for PageFetcher {
    fn default() -> Self {
        Self::with_stand_ins(HashMap::new())
    }
}

impl PageFetcher {
    /// `stand_ins` maps a host name to the base address that answers for it.
    pub fn with_stand_ins(stand_ins: HashMap<String, String>) -> Self {
        Self { client: Arc::default(), stand_ins: Arc::new(stand_ins), timeout: PAGE_TIMEOUT }
    }

    /// Its own client, never the one the services share: that one follows
    /// redirects and connects to private addresses.
    fn client(&self) -> Result<&Client, PageError> {
        let made = self.client.get_or_init(|| {
            make_client(
                Client::builder()
                    .redirect(Policy::none())
                    // A proxy would resolve the name itself, past the address check.
                    .no_proxy()
                    .dns_resolver(Arc::new(PublicOnly)),
            )
        });
        made.as_ref().map_err(|e| PageError::Failed(e.clone()))
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Read an untrusted address.
    pub async fn get(
        &self,
        url: &str,
        max_bytes: usize,
        budget: &RequestBudget,
    ) -> Result<Page, PageError> {
        self.in_time(self.follow(url, max_bytes, budget)).await
    }

    /// Read a repository file at its default branch from GitHub's raw file
    /// server. That costs none of the few API requests, and no token is sent,
    /// so files of a private repository are "not found". `base` is
    /// configuration, never text from a project.
    pub async fn github_file(
        &self,
        base: &str,
        repo: &str,
        path: &str,
        max_bytes: usize,
        budget: &RequestBudget,
    ) -> Result<Page, PageError> {
        let url = format!("{base}/{}/HEAD/{}", encode_path(repo), encode_path(path));
        let mut read = self.get_trusted(&url, max_bytes, budget).await;
        // When busy it answers 503 at once to many requests, and the next try
        // often works.
        for wait in [100, 300, 700, 1500] {
            let busy = matches!(&read, Err(PageError::Failed(why)) if why.starts_with(SERVER_ERROR));
            if !busy || budget.is_spent() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(wait)).await;
            read = self.get_trusted(&url, max_bytes, budget).await;
        }
        read
    }

    async fn get_trusted(
        &self,
        url: &str,
        max_bytes: usize,
        budget: &RequestBudget,
    ) -> Result<Page, PageError> {
        self.in_time(async {
            budget.take()?;
            let resp = self.send(url).await?;
            if resp.status().is_redirection() {
                return Err(PageError::Refused("an unexpected redirect".into()));
            }
            Ok(Page { url: url.to_string(), text: read_text(resp, max_bytes).await? })
        })
        .await
    }

    async fn in_time(
        &self,
        work: impl Future<Output = Result<Page, PageError>>,
    ) -> Result<Page, PageError> {
        tokio::time::timeout(self.timeout, work)
            .await
            .unwrap_or_else(|_| Err(PageError::Failed(format!("no answer within {:?}", self.timeout))))
    }

    async fn follow(
        &self,
        url: &str,
        max_bytes: usize,
        budget: &RequestBudget,
    ) -> Result<Page, PageError> {
        let mut url = Url::parse(url).map_err(|e| PageError::Refused(format!("not a web address: {e}")))?;
        for _ in 0..=MAX_REDIRECTS {
            check_url(&url)?;
            budget.take()?;
            let stand_in = url.host_str().and_then(|host| self.stand_ins.get(host));
            let resp = match stand_in {
                Some(base) => {
                    let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
                    self.send(&format!("{base}{}{query}", url.path())).await?
                }
                None => self.send(url.as_str()).await?,
            };
            if resp.status().is_redirection() {
                let to = header_value(&resp, "location")
                    .ok_or_else(|| PageError::Failed("a redirect without a target".into()))?;
                url = url
                    .join(&to)
                    .map_err(|e| PageError::Refused(format!("a redirect to a bad address: {e}")))?;
                continue;
            }
            url.set_fragment(None);
            return Ok(Page { text: read_text(resp, max_bytes).await?, url: url.to_string() });
        }
        Err(PageError::Refused(format!("more than {MAX_REDIRECTS} redirects")))
    }

    async fn send(&self, url: &str) -> Result<reqwest::Response, PageError> {
        self.client()?
            .get(url)
            .header("Accept", "text/markdown, text/plain;q=0.9, */*;q=0.1")
            .send()
            .await
            .map_err(|e| {
                let text = error_chain(&e.without_url());
                if text.contains(NOT_PUBLIC) {
                    PageError::Refused(NOT_PUBLIC.into())
                } else {
                    PageError::Failed(text)
                }
            })
    }
}

/// Whether an address looks like a page on the public web. The name is not
/// looked up here, only by a request.
pub fn is_public_page(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| check_url(&url).is_ok())
}

/// The checks that need no lookup.
fn check_url(url: &Url) -> Result<(), PageError> {
    let refuse = |why: &str| Err(PageError::Refused(why.to_string()));
    if url.scheme() != "https" {
        return refuse("not an https address");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return refuse("the address holds a user name or password");
    }
    if url.port().is_some() {
        return refuse("not the normal https port");
    }
    let host = url.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
    if host.starts_with('[') || host.parse::<IpAddr>().is_ok() {
        return refuse("a bare IP address");
    }
    let local = [".localhost", ".local", ".internal", ".lan", ".home.arpa", ".onion"];
    if !host.contains('.') || local.iter().any(|end| host.ends_with(end)) {
        return refuse("a local host name");
    }
    Ok(())
}

async fn read_text(mut resp: reqwest::Response, max_bytes: usize) -> Result<String, PageError> {
    let status = resp.status();
    if matches!(status.as_u16(), 404 | 410) {
        return Err(PageError::NotFound);
    }
    if !status.is_success() {
        return Err(PageError::Failed(format!("the server answered {}", status.as_u16())));
    }
    if let Some(kind) = header_value(&resp, "content-type").map(|k| k.to_ascii_lowercase()) {
        if kind.contains("html") {
            return Err(PageError::Html);
        }
        if ["image/", "audio/", "video/", "font/", "application/pdf", "application/zip"]
            .iter()
            .any(|binary| kind.starts_with(binary))
        {
            return Err(PageError::Refused("not a text page".into()));
        }
    }
    if header_value(&resp, "content-encoding").is_some_and(|e| !e.eq_ignore_ascii_case("identity")) {
        return Err(PageError::Refused("a compressed answer that was not asked for".into()));
    }
    let too_big = || PageError::Refused(format!("over the size limit of {} KB", max_bytes / 1024));
    if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
        return Err(too_big());
    }
    // The stated length can be missing or wrong, so count what arrives.
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| PageError::Failed(error_chain(&e.without_url())))?
    {
        if body.len() + chunk.len() > max_bytes {
            return Err(too_big());
        }
        body.extend_from_slice(&chunk);
    }
    if body.contains(&0) {
        return Err(PageError::Refused("not a text page".into()));
    }
    let text = String::from_utf8_lossy(&body).into_owned();
    let start: String = text.trim_start().chars().take(15).collect::<String>().to_ascii_lowercase();
    if start.starts_with("<!doctype html") || start.starts_with("<html") {
        return Err(PageError::Html);
    }
    Ok(text)
}

/// Resolves a name only when all its addresses are public.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            Ok(Box::new(only_public(found)?.into_iter()) as Addrs)
        })
    }
}

fn only_public(found: Vec<SocketAddr>) -> std::io::Result<Vec<SocketAddr>> {
    if found.iter().all(|addr| is_public(addr.ip())) {
        Ok(found)
    } else {
        Err(std::io::Error::other(NOT_PUBLIC))
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || a == 0
        || a >= 224
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (18..20).contains(&b)))
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let last_v4 = || {
        let [.., a, b, c, d] = ip.octets();
        Ipv4Addr::new(a, b, c, d)
    };
    // NAT64: the real address is the IPv4 one inside.
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return is_public_v4(last_v4());
    }
    // Only 2000::/3 is handed out for public use; inside it, leave out Teredo
    // and the other special 2001::/23 blocks, documentation, and 6to4.
    (s[0] & 0xe000) == 0x2000
        && !(s[0] == 0x2001 && s[1] < 0x200)
        && !(s[0] == 0x2001 && s[1] == 0xdb8)
        && !(s[0] == 0x3fff && s[1] < 0x1000)
        && s[0] != 0x2002
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use wiremock::matchers::{any, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const KB: usize = 1024;

    async fn site() -> (MockServer, PageFetcher) {
        let server = MockServer::start().await;
        let hosts = HashMap::from([("docs.zorb.example".to_string(), server.uri())]);
        (server, PageFetcher::with_stand_ins(hosts))
    }

    async fn get(fetcher: &PageFetcher, url: &str) -> Result<Page, PageError> {
        fetcher.get(url, 64 * KB, &RequestBudget::new(10)).await
    }

    fn refused(result: Result<Page, PageError>) -> String {
        match result {
            Err(PageError::Refused(why)) => why,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn addresses_are_joined_and_compared() {
        assert_eq!(web_address("docs.zorb.example").unwrap(), "https://docs.zorb.example/");
        assert_eq!(web_address("http://zorb.example/a?b#c").unwrap(), "https://zorb.example/a");
        assert_eq!(web_address("javascript://x"), None);
        assert_eq!(web_address(""), None);
        let from = "https://zorb.example/docs/llms.txt";
        assert_eq!(follow_link(from, "/guide.md#top").unwrap(), "https://zorb.example/guide.md");
        assert_eq!(follow_link(from, "guide.md").unwrap(), "https://zorb.example/docs/guide.md");
        assert!(same_site("https://www.zorb.example/", "https://docs.zorb.example/x"));
        assert!(!same_site("https://zorb.example/", "https://evilzorb.example/"));
        assert!(!same_site("https://docs.zorb.example/", "https://zorb.example.evil.example/"));
    }

    #[test]
    fn the_default_has_no_stand_ins() {
        assert!(PageFetcher::default().stand_ins.is_empty());
    }

    #[test]
    fn only_public_addresses_count_as_public() {
        for ip in ["1.1.1.1", "140.82.112.3", "2606:4700::1111", "64:ff9b::101:101"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "0.0.0.0", "10.1.2.3", "100.64.0.1", "100.127.255.255", "127.0.0.1", "127.8.8.8",
            "169.254.169.254", "172.16.0.1", "172.31.0.1", "192.0.0.1", "192.168.1.1", "198.18.0.1",
            "198.51.100.1", "203.0.113.9", "224.0.0.1", "240.0.0.1", "255.255.255.255", "::", "::1",
            "::ffff:127.0.0.1", "::ffff:1.1.1.1", "::7f00:1", "64:ff9b::7f00:1", "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::1", "fc00::1", "fd12::1", "fe80::1", "fec0::1", "ff02::1", "2001::1",
            "2001:db8::1", "2002:7f00:1::", "3fff::1", "100::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn one_private_address_among_public_ones_refuses_the_name() {
        let addr = |ip: &str| SocketAddr::new(ip.parse().unwrap(), 0);
        assert_eq!(only_public(vec![addr("1.1.1.1")]).unwrap().len(), 1);
        assert!(only_public(vec![addr("1.1.1.1"), addr("10.0.0.1")]).is_err());
    }

    #[tokio::test]
    async fn unsafe_addresses_are_refused_before_any_request() {
        let budget = RequestBudget::new(10);
        let fetcher = PageFetcher::default();
        for url in [
            "http://docs.zorb.example/llms.txt",
            "ftp://docs.zorb.example/llms.txt",
            "file:///etc/passwd",
            "https://docs.zorb.example:8443/",
            "https://me:pw@docs.zorb.example/",
            "https://127.0.0.1/",
            "https://2130706433/",
            "https://0x7f.1/",
            "https://[::1]/",
            "https://[::ffff:10.0.0.1]/",
            "https://169.254.169.254/latest/meta-data/",
            "https://1.1.1.1/",
            "https://localhost/",
            "https://LOCALHOST./",
            "https://printer.local/",
            "https://metadata.google.internal/",
            "https://intranet/",
            "not an address",
        ] {
            refused(fetcher.get(url, KB, &budget).await);
        }
        assert_eq!(budget.0.load(Ordering::SeqCst), 10, "a refused address must cost no request");
    }

    /// The connection's own resolver refuses, not only the check on the text.
    #[tokio::test]
    async fn the_resolver_refuses_a_name_that_points_home() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://localhost:{port}/");
        let result = PageFetcher::default().send(&url).await;
        assert_eq!(result.unwrap_err(), PageError::Refused(NOT_PUBLIC.into()));
        assert!(listener.accept().is_err(), "nothing may have connected");
        // The control: without the resolver the same name does connect.
        let plain = Client::builder().no_proxy().timeout(Duration::from_millis(300)).build().unwrap();
        let _ = plain.get(&url).send().await;
        assert!(listener.accept().is_ok(), "the control must connect");
    }

    #[tokio::test]
    async fn redirects_are_followed_on_public_https_only() {
        let (server, fetcher) = site().await;
        let private = MockServer::start().await;
        Mock::given(any()).respond_with(ResponseTemplate::new(200)).expect(0).mount(&private).await;
        let private_port = private.address().port();
        let targets = [
            ("/plain", private.uri()),
            ("/ip", "https://127.0.0.1/secret".to_string()),
            ("/port", format!("https://127.0.0.1:{private_port}/secret")),
            ("/meta", "https://169.254.169.254/latest/meta-data/".to_string()),
            ("/name", "https://localhost/secret".to_string()),
            ("/scheme", "//127.0.0.1/secret".to_string()),
        ];
        for (from, to) in &targets {
            Mock::given(path(*from))
                .respond_with(ResponseTemplate::new(302).insert_header("location", to.as_str()))
                .expect(1)
                .mount(&server)
                .await;
            refused(get(&fetcher, &format!("https://docs.zorb.example{from}")).await);
        }
        Mock::given(path("/old"))
            .respond_with(ResponseTemplate::new(301).insert_header("location", "/new#part"))
            .mount(&server)
            .await;
        Mock::given(path("/new"))
            .respond_with(ResponseTemplate::new(200).set_body_string("# New"))
            .mount(&server)
            .await;
        let page = get(&fetcher, "https://docs.zorb.example/old").await.unwrap();
        assert_eq!(page.url, "https://docs.zorb.example/new");
        assert_eq!(page.text, "# New");
    }

    /// The file server gives files itself, so no redirect of it is needed.
    #[tokio::test]
    async fn the_file_server_may_not_send_us_elsewhere() {
        let server = MockServer::start().await;
        // An address that a docs page may well lead to.
        let (site, fetcher) = site().await;
        Mock::given(any()).respond_with(ResponseTemplate::new(200)).expect(0).mount(&site).await;
        let away = ResponseTemplate::new(302).insert_header("location", "https://docs.zorb.example/a.md");
        Mock::given(any()).respond_with(away).expect(1).mount(&server).await;
        let budget = RequestBudget::new(5);
        refused(fetcher.github_file(&server.uri(), "acme/zorb", "a.md", 100, &budget).await);
    }

    #[test]
    fn file_names_are_encoded_once() {
        assert_eq!(encode_path("docs/c# (100%)?.md"), "docs/c%23%20(100%25)%3F.md");
        assert_eq!(encode_path("docs/\u{e9}t\u{e9}.md"), "docs/\u{e9}t\u{e9}.md");
    }

    #[tokio::test]
    async fn a_redirect_loop_ends() {
        let (server, fetcher) = site().await;
        Mock::given(path("/loop"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop"))
            .expect(1 + MAX_REDIRECTS as u64)
            .mount(&server)
            .await;
        let why = refused(get(&fetcher, "https://docs.zorb.example/loop").await);
        assert!(why.contains("redirects"), "{why}");
    }

    #[tokio::test]
    async fn the_request_budget_counts_redirects() {
        let (server, fetcher) = site().await;
        Mock::given(path("/a"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/b"))
            .mount(&server)
            .await;
        Mock::given(path("/b")).respond_with(ResponseTemplate::new(200)).expect(0).mount(&server).await;
        let budget = RequestBudget::new(1);
        let why = refused(fetcher.get("https://docs.zorb.example/a", KB, &budget).await);
        assert!(why.contains("request limit"), "{why}");
    }

    #[tokio::test]
    async fn huge_pages_are_refused() {
        let (server, fetcher) = site().await;
        for (at, size) in [("/fits", 64 * KB), ("/huge", 64 * KB + 1)] {
            Mock::given(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(size)))
                .mount(&server)
                .await;
        }
        assert!(get(&fetcher, "https://docs.zorb.example/fits").await.is_ok());
        let why = refused(get(&fetcher, "https://docs.zorb.example/huge").await);
        assert!(why.contains("size limit"), "{why}");
    }

    /// A server that never stops: `chunk` forever, `pause` between chunks.
    fn endless(chunk: &'static [u8], pause: Duration) -> PageFetcher {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let _ = stream.read(&mut [0u8; 2048]);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\n\r\n");
            while stream.write_all(chunk).is_ok() {
                std::thread::sleep(pause);
            }
        });
        PageFetcher::with_stand_ins(HashMap::from([("docs.zorb.example".to_string(), base)]))
    }

    #[tokio::test]
    async fn endless_pages_are_cut_off_by_size_or_by_time() {
        let fast = endless(&[b'x'; 8192], Duration::ZERO);
        let why = refused(get(&fast, "https://docs.zorb.example/").await);
        assert!(why.contains("size limit"), "{why}");

        let slow = endless(b"x", Duration::from_millis(20)).timeout(Duration::from_millis(400));
        let started = std::time::Instant::now();
        let result = get(&slow, "https://docs.zorb.example/").await;
        assert!(matches!(&result, Err(PageError::Failed(why)) if why.contains("no answer within")), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn a_busy_file_server_is_asked_again_within_the_budget() {
        let server = MockServer::start().await;
        Mock::given(path("/acme/zorb/HEAD/a%20b.md"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(path("/acme/zorb/HEAD/a%20b.md"))
            .respond_with(ResponseTemplate::new(200).set_body_string("text"))
            .mount(&server)
            .await;
        Mock::given(path("/acme/zorb/HEAD/down.md"))
            .respond_with(ResponseTemplate::new(503))
            .expect(2)
            .mount(&server)
            .await;
        let fetcher = PageFetcher::default();
        let budget = RequestBudget::new(5);
        let read = fetcher.github_file(&server.uri(), "acme/zorb", "a b.md", 100, &budget).await;
        assert_eq!(read.unwrap().text, "text");
        let read = fetcher.github_file(&server.uri(), "acme/zorb", "down.md", 100, &budget).await;
        assert_eq!(read, Err(PageError::Failed("the server answered 503".into())));
    }

    #[tokio::test]
    async fn html_binary_and_missing_pages_are_told_apart() {
        let (server, fetcher) = site().await;
        let answers = [
            ("/page", ResponseTemplate::new(200).set_body_raw("<p>hi", "text/html; charset=utf-8")),
            ("/soft", ResponseTemplate::new(200).set_body_raw("\n<!DOCTYPE html><p>", "text/plain")),
            ("/zip", ResponseTemplate::new(200).set_body_raw("PK\0\0", "application/octet-stream")),
            ("/pdf", ResponseTemplate::new(200).set_body_raw("%PDF", "application/pdf")),
            ("/packed", ResponseTemplate::new(200).set_body_raw("x", "text/plain").insert_header("content-encoding", "gzip")),
            ("/gone", ResponseTemplate::new(404)),
            ("/down", ResponseTemplate::new(503)),
        ];
        for (at, answer) in answers {
            Mock::given(path(at)).respond_with(answer).expect(1).mount(&server).await;
        }
        let at = |p: &str| format!("https://docs.zorb.example{p}");
        assert_eq!(get(&fetcher, &at("/page")).await, Err(PageError::Html));
        assert_eq!(get(&fetcher, &at("/soft")).await, Err(PageError::Html));
        for bad in ["/zip", "/pdf", "/packed"] {
            refused(get(&fetcher, &at(bad)).await);
        }
        assert_eq!(get(&fetcher, &at("/gone")).await, Err(PageError::NotFound));
        assert!(matches!(get(&fetcher, &at("/down")).await, Err(PageError::Failed(_))));
    }
}
