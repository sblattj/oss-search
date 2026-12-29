//! oss-live: the production [`SearchEngine`] backing the 7-tool surface with
//! real backends.
//!
//! Trait methods on [`oss_core::SearchEngine`] are synchronous, so
//! [`LiveEngine`] owns a private tokio runtime and blocks on its async
//! internals. That means LiveEngine methods must NOT be called from inside an
//! async context — wrap the call in `tokio::task::spawn_blocking` when
//! driving the engine from async code (oss-mcp does exactly that; oss-cli and
//! other sync callers can call directly).
//!
//! Backend truthfulness rules:
//! * every backend consulted for a call gets an entry in `backend_status`
//!   for that tool (recorded per call; `backend_status()` returns the most
//!   recent state);
//! * `partial` is true whenever any consulted backend degraded or was
//!   unavailable — an empty result set from a failing backend is never
//!   presented as a negative finding;
//! * backends the query plan selected but this engine cannot dispatch
//!   (the local index) are reported as Unavailable rather than
//!   silently dropped.

mod code_search;
mod content;
mod direction;
mod docs;
mod evidence;
mod guide;
pub mod hotset;
mod known_project;
mod package_search;
mod profile;
mod repo_search;
pub mod select;
mod shorter_search;
mod status;
mod util;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use oss_core::{EngineOutput, SearchEngine};
use oss_core::{BackendState, BackendStatus};
use oss_core::ToolError;
use oss_core::{
    FetchDocsParams, FetchFileParams, GuideParams, RepoProfileParams, RepoTreeParams,
    SearchCodeParams, SearchReposParams,
};
use oss_facade::{
    DepsDevClient, EcosystemsClient, GitHubSearchClient, GithubContentClient, McpGrepAppClient,
    NpmsClient, RawFileClient, SourcegraphClient, CRATES_IO_BASE, DEPS_DEV_BASE, GITHUB_API_BASE,
    GITHUB_RAW_BASE, MCP_GREP_APP_BASE, NPMS_BASE, NUGET_BASE, PACKAGES_BASE, REPOS_BASE,
    SOURCEGRAPH_BASE,
};
use oss_rank::Ranker;

/// Where each backend lives. All fields default to the real production
/// endpoints; tests point them at wiremock servers.
#[derive(Debug, Clone)]
pub struct LiveEngineConfig {
    pub github_api_base: String,
    /// GitHub's raw file server: finds the lines of a match and reads the pages
    /// of a docs folder.
    pub github_raw_base: String,
    /// Base of the supported grep.app MCP endpoint (`mcp.grep.app`), not the
    /// legacy bot-gated `grep.app/api/search`.
    pub grep_app_base: String,
    pub sourcegraph_base: String,
    pub npms_base: String,
    pub ecosystems_repos_base: String,
    /// Docs sites answered by another server (tests only): host name to base
    /// address. Every other host keeps every safety check.
    pub docs_site_stand_ins: HashMap<String, String>,
    pub ecosystems_packages_base: String,
    pub deps_dev_base: String,
    pub crates_io_base: String,
    pub nuget_base: String,
    /// Ask crates.io, NuGet and PyPI in `oss_search_repos`.
    pub package_search: bool,
    /// Time the package registries get for their searches; half as much again
    /// for the lookups of what they found. Never more than what is left of
    /// `repo_search_deadline`.
    pub package_search_limit: std::time::Duration,
    pub github_token: Option<String>,
    /// Optional shell command printing a GitHub token (`GITHUB_TOKEN_COMMAND`).
    /// Supplies the token when `github_token` is unset and is re-run after a
    /// GitHub 401, so a rotated credential heals without a restart.
    pub github_token_command: Option<String>,
    /// Optional Sourcegraph token (`SOURCEGRAPH_TOKEN`); anonymous when unset.
    pub sourcegraph_token: Option<String>,
    /// Skip client-side rate-limit pacing (tests only: uncapped pacers).
    pub uncapped_limiters: bool,
    /// Total time one `oss_search_repos` call may take, retries included.
    /// Sources still unanswered by then are reported as timed out.
    pub repo_search_deadline: std::time::Duration,
    /// How long `oss_search_code` waits for a source, unless the caller says
    /// `wait_seconds`. A slower one is left out and named.
    pub code_search_wait: std::time::Duration,
}

/// Default for [`LiveEngineConfig::code_search_wait`]. GitHub takes 1.3 to 1.8
/// seconds and grep.app half a second (December 2026), so this is about three
/// times the normal answer.
pub const CODE_SEARCH_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Default for [`LiveEngineConfig::repo_search_deadline`]: room for four
/// searches and the lookups after them, even when some answers are slow.
pub const REPO_SEARCH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// Default for [`LiveEngineConfig::package_search_limit`]. The registries
/// answer in one or two seconds; a slow one must not hold up the others.
pub const PACKAGE_SEARCH_LIMIT: std::time::Duration = std::time::Duration::from_secs(6);

impl Default for LiveEngineConfig {
    fn default() -> Self {
        Self {
            github_api_base: GITHUB_API_BASE.to_string(),
            github_raw_base: GITHUB_RAW_BASE.to_string(),
            grep_app_base: MCP_GREP_APP_BASE.to_string(),
            sourcegraph_base: SOURCEGRAPH_BASE.to_string(),
            npms_base: NPMS_BASE.to_string(),
            ecosystems_repos_base: REPOS_BASE.to_string(),
            docs_site_stand_ins: HashMap::new(),
            ecosystems_packages_base: PACKAGES_BASE.to_string(),
            deps_dev_base: DEPS_DEV_BASE.to_string(),
            crates_io_base: CRATES_IO_BASE.to_string(),
            nuget_base: NUGET_BASE.to_string(),
            package_search: true,
            package_search_limit: PACKAGE_SEARCH_LIMIT,
            github_token: std::env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty()),
            github_token_command: std::env::var(oss_facade::GITHUB_TOKEN_COMMAND_ENV)
                .ok()
                .filter(|t| !t.trim().is_empty()),
            sourcegraph_token: std::env::var("SOURCEGRAPH_TOKEN").ok().filter(|t| !t.is_empty()),
            uncapped_limiters: false,
            repo_search_deadline: REPO_SEARCH_DEADLINE,
            code_search_wait: CODE_SEARCH_WAIT,
        }
    }
}

impl LiveEngineConfig {
    /// Point every backend at one server (wiremock) with uncapped pacers.
    pub fn all_at(base: impl Into<String>) -> Self {
        let base = base.into();
        Self {
            github_api_base: base.clone(),
            github_raw_base: base.clone(),
            grep_app_base: base.clone(),
            sourcegraph_base: base.clone(),
            npms_base: base.clone(),
            ecosystems_repos_base: base.clone(),
            docs_site_stand_ins: HashMap::new(),
            ecosystems_packages_base: base.clone(),
            deps_dev_base: base.clone(),
            crates_io_base: base.clone(),
            nuget_base: base,
            // Off here: a test that wants the registries turns them on and
            // gives them answers.
            package_search: false,
            package_search_limit: PACKAGE_SEARCH_LIMIT,
            github_token: Some("test-token".to_string()),
            github_token_command: None,
            sourcegraph_token: None,
            uncapped_limiters: true,
            repo_search_deadline: REPO_SEARCH_DEADLINE,
            code_search_wait: CODE_SEARCH_WAIT,
        }
    }
}

pub(crate) struct Inner {
    pub github: GitHubSearchClient,
    pub grep_app: McpGrepAppClient,
    pub sourcegraph: SourcegraphClient,
    pub raw_files: RawFileClient,
    /// The one that the clients here share.
    pub web: oss_facade::WebClient,
    pub github_content: GithubContentClient,
    pub npms: NpmsClient,
    pub ecosystems: EcosystemsClient,
    pub deps_dev: DepsDevClient,
    pub registries: Option<package_search::Registries>,
    pub ranker: Ranker,
    pub repo_search_deadline: std::time::Duration,
    pub code_search_wait: std::time::Duration,
    pub github_token: oss_facade::GithubToken,
    pub last_status: Mutex<HashMap<String, Vec<BackendStatus>>>,
    pub code_answers: Mutex<code_search::Recent>,
    pub pages: oss_facade::PageFetcher,
    pub github_raw_base: String,
    pub docs_read: Mutex<docs::Recent>,
    /// The engine's private runtime. Dropping a runtime blocks (joins its
    /// worker threads), which panics inside an async context — `Drop for
    /// Inner` moves the teardown to a dedicated thread instead.
    pub runtime: Option<tokio::runtime::Runtime>,
}

impl Inner {
    /// Runs a call to its end. The web client is made first: that blocks, and
    /// inside the call it would count against the time limit of every source.
    fn run<F: Future>(&self, call: F) -> F::Output {
        self.web.make_ready();
        self.runtime.as_ref().expect("runtime present until drop").block_on(call)
    }

    pub fn record(&self, tool: &str, statuses: Vec<BackendStatus>) {
        if let Ok(mut map) = self.last_status.lock() {
            map.insert(tool.to_string(), statuses);
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(rt) = self.runtime.take() {
            std::thread::spawn(move || drop(rt));
        }
    }
}

/// Production [`SearchEngine`] over live backends. Clone-safe; see the crate
/// docs for the sync/async calling contract.
#[derive(Clone)]
pub struct LiveEngine {
    inner: Arc<Inner>,
}

impl LiveEngine {
    pub fn new() -> Self {
        Self::with_config(LiveEngineConfig::default())
    }

    pub fn with_config(config: LiveEngineConfig) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("live engine runtime");
        // RateLimiter::new spawns its pacer task on the ambient runtime, so
        // the rate-limited clients MUST be constructed inside our own
        // runtime's context (block_on here runs the closure on it). The
        // runtime itself is attached afterwards (Runtime is not Clone).
        let token = oss_facade::GithubToken::new(
            config.github_token.clone(),
            config.github_token_command.clone(),
        );
        let mut inner = rt.block_on(async {
            let github = if config.uncapped_limiters {
                GitHubSearchClient::with_token_source(
                    &config.github_api_base,
                    token.clone(),
                    oss_facade::RateLimiter::uncapped(),
                )
            } else {
                GitHubSearchClient::with_token_source(
                    &config.github_api_base,
                    token.clone(),
                    oss_facade::RateLimiter::burst(
                        oss_facade::GITHUB_CODE_SEARCH_RPM,
                        oss_facade::GITHUB_CODE_SEARCH_WINDOW,
                    ),
                )
                .with_own_repo_limit()
            };
            let github_content = if config.uncapped_limiters {
                GithubContentClient::with_token_source(
                    &config.github_api_base,
                    token.clone(),
                    oss_facade::RateLimiter::uncapped(),
                )
            } else {
                GithubContentClient::with_token_source(
                    &config.github_api_base,
                    token.clone(),
                    oss_facade::RateLimiter::new(
                        oss_facade::GITHUB_CONTENT_RPM,
                        std::time::Duration::from_secs(60),
                    ),
                )
            };
            let web = oss_facade::WebClient::default();
            let github = github.sharing(&web);
            let github_content = github_content.sharing(&web);
            let ecosystems = EcosystemsClient::with_bases(
                &config.ecosystems_repos_base,
                &config.ecosystems_packages_base,
            )
            .sharing(&web);
            Inner {
                github,
                grep_app: McpGrepAppClient::sharing(&config.grep_app_base, &web),
                sourcegraph: SourcegraphClient::with_base(
                    &config.sourcegraph_base,
                    config.sourcegraph_token.clone(),
                )
                .sharing(&web),
                raw_files: RawFileClient::with_base(
                    &config.github_raw_base,
                    evidence::LOOKUP_TIME,
                )
                .sharing(&web),
                github_content,
                npms: NpmsClient::with_base(&config.npms_base).sharing(&web),
                deps_dev: DepsDevClient::with_base(&config.deps_dev_base).sharing(&web),
                registries: config
                    .package_search
                    .then(|| package_search::Registries::new(&config, &ecosystems, &web)),
                ecosystems,
                web,
                ranker: Ranker::new(repo_search::signal_weights()),
                repo_search_deadline: config.repo_search_deadline,
                code_search_wait: config.code_search_wait,
                github_token: token,
                last_status: Mutex::new(HashMap::new()),
                code_answers: Mutex::default(),
                pages: oss_facade::PageFetcher::with_stand_ins(config.docs_site_stand_ins),
                github_raw_base: config.github_raw_base,
                docs_read: Mutex::default(),
                runtime: None,
            }
        });
        inner.runtime = Some(rt);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// True when neither GITHUB_TOKEN nor GITHUB_TOKEN_COMMAND is configured;
    /// callers use this to emit a startup warning (GitHub code search
    /// requires authentication).
    pub fn github_token_absent(&self) -> bool {
        !self.inner.github_token.is_configured()
    }
}

impl LiveEngine {
    /// One group of code search matches, for the engine that adds local rows.
    pub(crate) fn code_group(
        &self,
        params: &SearchCodeParams,
        cursor: &code_search::Cursor,
    ) -> Result<code_search::Group, ToolError> {
        self.inner.run(code_search::group(&self.inner, params, cursor))
    }

    /// Finds the matching lines the sources did not send, for a page of rows.
    pub(crate) fn look_up_lines(&self, rows: &mut [serde_json::Value], params: &SearchCodeParams) {
        self.inner.run(evidence::look_up(&self.inner.raw_files, rows, params.mode))
    }
}

impl Default for LiveEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Statuses reported for a tool that has not been called yet in this
/// process: honest placeholders naming the backends that WOULD be consulted.
fn untouched_status(tool: &str) -> Vec<BackendStatus> {
    let backends: &[&str] = match tool {
        "oss_search_repos" => &["npms.io", "github", "ecosyste.ms", "pypi", "crates.io", "nuget"],
        "oss_search_code" => &["github", "grep.app", "sourcegraph"],
        "oss_repo_profile" => &["ecosyste.ms", "deps.dev"],
        "oss_repo_tree" | "oss_fetch_file" => &["github-contents"],
        "oss_fetch_docs" => &["ecosyste.ms", "github-contents", "docs-site"],
        _ => &[],
    };
    backends
        .iter()
        .map(|b| BackendStatus {
            backend: (*b).to_string(),
            status: BackendState::Ok,
            detail: Some("no call yet; statuses are recorded per call".to_string()),
        })
        .collect()
}

impl SearchEngine for LiveEngine {
    fn backend_status(&self, tool: &str) -> Vec<BackendStatus> {
        if let Ok(map) = self.inner.last_status.lock()
            && let Some(v) = map.get(tool)
        {
            return v.clone();
        }
        untouched_status(tool)
    }

    fn search_repos(&self, params: &SearchReposParams) -> Result<EngineOutput, ToolError> {
        if let Some(registries) = &self.inner.registries {
            registries.make_ready();
        }
        self.inner.run(repo_search::run(&self.inner, params))
    }

    fn search_code(&self, params: &SearchCodeParams) -> Result<EngineOutput, ToolError> {
        self.inner.run(code_search::run(&self.inner, params))
    }

    fn repo_profile(&self, params: &RepoProfileParams) -> Result<EngineOutput, ToolError> {
        self.inner.run(profile::run(&self.inner, params))
    }

    fn repo_tree(&self, params: &RepoTreeParams) -> Result<EngineOutput, ToolError> {
        self.inner.run(content::run_tree(&self.inner, params))
    }

    fn fetch_file(&self, params: &FetchFileParams) -> Result<EngineOutput, ToolError> {
        self.inner.run(content::run_file(&self.inner, params))
    }

    fn fetch_docs(&self, params: &FetchDocsParams) -> Result<EngineOutput, ToolError> {
        self.inner.run(docs::run(&self.inner, params))
    }

    fn guide(&self, _params: &GuideParams) -> Result<EngineOutput, ToolError> {
        Ok(EngineOutput::complete(vec![guide::guide_document()]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Else a slow start of the client looks like services that do not answer.
    #[test]
    fn the_web_client_is_made_before_any_time_limit_starts() {
        let inner = LiveEngine::with_config(LiveEngineConfig::all_at("http://127.0.0.1:9".to_string())).inner.clone();
        assert!(!inner.web.is_ready(), "at the start");
        assert!(inner.run(async { inner.web.is_ready() }), "when a call begins");
    }
}
