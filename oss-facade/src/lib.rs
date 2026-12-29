pub mod cooldown;
mod crates_io;
mod deps_dev;
mod ecosystems;
mod error;
mod github;
mod github_content;
mod grep_app;
mod http;
mod npms;
mod nuget;
mod packages;
mod page_fetch;
mod pypi;
mod rate;
mod raw_file;
mod sourcegraph;
mod token;
mod types;

/// The start of an error body for a message, cut between characters.
pub(crate) fn error_snippet(body: &str) -> String {
    body.chars().take(200).collect()
}

pub use cooldown::{format_wait, skipped_reason, Cooldown, DEFAULT_COOLDOWN, MAX_COOLDOWN, SHORT_RETRY_MAX};
pub use crates_io::{CratesIoClient, CRATES_IO_BASE, CRATES_IO_SPACING};
pub use deps_dev::{DepsAdvisory, DepsDevClient, DepsVersionDetails, DepsVersionInfo, DEPS_DEV_BASE};
pub use ecosystems::{
    EcosystemsClient, EcosystemsPackage, EcosystemsPackageMeta, EcosystemsRepo, EcosystemsRepoMeta,
    PACKAGES_BASE, REPOS_BASE,
};
pub use error::{FacadeError, Result};
pub use github::{
    build_repo_query, GitHubRepoHit, GitHubRepoSearchResponse, GitHubSearchClient, RepoSearchFilters,
    RepoSort, GITHUB_API_BASE, GITHUB_CODE_SEARCH_RPM, GITHUB_CODE_SEARCH_WINDOW,
    GITHUB_REPO_SEARCH_RPM, GITHUB_REPO_SEARCH_RPM_ANONYMOUS,
    GITHUB_RESULT_CAP, LEFT_OUT,
};
pub use github_content::{
    GithubContentClient, GhFileContent, GhTree, GhTreeEntry, GITHUB_CONTENT_RPH, GITHUB_CONTENT_RPM,
    TEXTS_PER_REQUEST,
};
pub use grep_app::{GrepAppClient, McpGrepAppClient, GREP_APP_BASE, MCP_GREP_APP_BASE};
#[doc(hidden)]
pub use http::CLIENTS_MADE;
pub use http::{is_rate_limited, rate_limit_wait, WebClient, DEFAULT_TIMEOUT};
pub use npms::{NpmsClient, NpmsPackageScore, NPMS_BASE};
pub use nuget::{NugetClient, NUGET_BASE};
pub use packages::{PackageHit, PackageOrder, PackagePage, Registry, PACKAGE_USER_AGENT};
pub use pypi::{is_gone, PypiClient};
pub use page_fetch::{
    encode_path, follow_link, is_public_page, same_site, web_address, Page, PageError, PageFetcher, RequestBudget, PAGE_TIMEOUT,
};
pub use rate::RateLimiter;
pub use raw_file::{RawFileClient, GITHUB_RAW_BASE};
pub use sourcegraph::{SourcegraphClient, SOURCEGRAPH_BASE, SOURCEGRAPH_DEADLINE};
pub use token::{
    GithubToken, GITHUB_TOKEN_COMMAND_ENV, REFRESH_NEGATIVE_TTL, TOKEN_COMMAND_TIMEOUT,
};
pub use types::{BackendResponse, Capabilities, Filters, Hit, Line, LineRange, Status};

#[async_trait::async_trait]
pub trait BackendClient: Send + Sync {
    async fn search_code(&self, query: &str, filters: &Filters) -> Result<BackendResponse>;
    fn capabilities(&self) -> Capabilities;
}
