//! What the package search clients (crates.io, NuGet, PyPI) share: the row
//! they give, the name they send, and one careful way to fetch JSON.

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::{FacadeError, Result};
use crate::http::{build_url, is_rate_limited, rate_limit_wait, Http};
use crate::{skipped_reason, Cooldown};

/// Who is asking. crates.io refuses callers that do not say so and wants a way
/// to reach them (https://crates.io/data-access); the project's public address
/// is that way.
pub const PACKAGE_USER_AGENT: &str = concat!(
    "oss-search/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/sblattj/oss-search)"
);

/// One request may take this long; a registry never holds up a whole answer.
pub(crate) const PACKAGE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Registry {
    Pypi,
    CratesIo,
    Nuget,
}

impl Registry {
    pub const ALL: [Registry; 3] = [Registry::Pypi, Registry::CratesIo, Registry::Nuget];

    /// The name used in answers.
    pub fn label(self) -> &'static str {
        match self {
            Registry::Pypi => "pypi",
            Registry::CratesIo => "crates.io",
            Registry::Nuget => "nuget",
        }
    }

    /// The name ecosyste.ms knows it by.
    pub fn ecosystems_name(self) -> &'static str {
        match self {
            Registry::Pypi => "pypi.org",
            Registry::CratesIo => "crates.io",
            Registry::Nuget => "nuget.org",
        }
    }

    pub fn package_url(self, name: &str) -> String {
        match self {
            Registry::Pypi => format!("https://pypi.org/project/{name}/"),
            Registry::CratesIo => format!("https://crates.io/crates/{name}"),
            Registry::Nuget => format!("https://www.nuget.org/packages/{name}"),
        }
    }
}

/// Order a service gives its matches in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageOrder {
    Relevance,
    Downloads,
    Dependents,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PackageHit {
    pub registry: Registry,
    pub name: String,
    pub description: Option<String>,
    pub keywords: Vec<String>,
    /// The package's page on its registry.
    pub url: String,
    /// The link the package gives for its project: a repository or any page.
    pub repository: Option<String>,
    pub downloads: Option<u64>,
    /// How many packages depend on it, where the service says.
    pub dependents: Option<u64>,
    pub latest_version: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PackagePage {
    pub hits: Vec<PackageHit>,
    /// How many matches the service has in all.
    pub total: Option<u64>,
}

/// What happens after a server error or a very short rate limit.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Repeat {
    Quickly,
    Never,
}

/// GET one JSON answer. Rate limits start the cooldown and are errors here.
pub(crate) async fn get_json(
    http: &Http,
    cooldown: &Cooldown,
    service: &'static str,
    base: &str,
    path: &str,
    params: &[(&str, String)],
    repeat: Repeat,
) -> Result<Value> {
    if let Some(left) = cooldown.remaining() {
        return Err(FacadeError::Packages(skipped_reason(service, left)));
    }
    let url = build_url(base, path, params)?;
    let headers = [("user-agent", PACKAGE_USER_AGENT.to_string())];
    let answer = match repeat {
        Repeat::Quickly => http.get(&url, &headers).await,
        Repeat::Never => http.get_unrepeated(&url, &headers).await,
    };
    let resp = match answer {
        Ok(resp) => resp,
        Err(e) => {
            if let FacadeError::RateLimited { retry_after } = e {
                cooldown.trip(retry_after);
            }
            return Err(e);
        }
    };
    let status = resp.status();
    if is_rate_limited(status, resp.headers()) {
        let retry_after = rate_limit_wait(resp.headers());
        cooldown.trip(retry_after);
        return Err(FacadeError::RateLimited { retry_after });
    }
    let body = resp.text().await.map_err(|e| {
        if e.is_timeout() {
            FacadeError::Timeout(http.timeout())
        } else {
            FacadeError::Transport(e.to_string())
        }
    })?;
    if !status.is_success() {
        return Err(FacadeError::Packages(format!(
            "{service} answered {status}: {}",
            crate::error_snippet(&body)
        )));
    }
    serde_json::from_str(&body).map_err(|e| FacadeError::Decode {
        backend: service,
        detail: e.to_string(),
    })
}

/// The rows under `key`. A row that cannot be read is left out; an answer
/// without that list, or with only unreadable rows, is an error, so it is
/// never taken for "nothing found".
pub(crate) fn rows<T: DeserializeOwned>(
    service: &'static str,
    answer: &mut Value,
    key: &str,
) -> Result<Vec<T>> {
    let odd = |detail: String| FacadeError::Decode { backend: service, detail };
    let Some(Value::Array(list)) = answer.get_mut(key).map(Value::take) else {
        return Err(odd(format!("no `{key}` list in the answer")));
    };
    let count = list.len();
    let mut reason = None;
    let mut out = Vec::with_capacity(count);
    for row in list {
        match serde_json::from_value(row) {
            Ok(row) => out.push(row),
            Err(e) => reason = Some(e.to_string()),
        }
    }
    match reason {
        Some(reason) if out.is_empty() => Err(odd(format!("none of {count} rows readable: {reason}"))),
        _ => Ok(out),
    }
}

/// An absent, empty or blank text is no text.
pub(crate) fn text(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}
