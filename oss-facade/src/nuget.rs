//! NuGet package search. The address of the search service is not fixed: the
//! docs ask clients to read it from the service list at `/v3/index.json`
//! (https://learn.microsoft.com/en-us/nuget/api/search-query-service-resource).
//! It names more than one; the next is asked when one is down.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use tokio::time::Instant;

use crate::error::{FacadeError, Result};
use crate::http::Http;
use crate::packages::{get_json, rows, text, Repeat, PACKAGE_TIMEOUT};
use crate::{Cooldown, PackageHit, PackagePage, Registry};

pub const NUGET_BASE: &str = "https://api.nuget.org";
const SERVICE: &str = "nuget";
/// How long the service list is good for.
const LIST_TTL: Duration = Duration::from_secs(3600);

/// When the service list was read, and the search addresses it gave.
type KnownAddresses = (Instant, Vec<String>);

#[derive(Clone)]
pub struct NugetClient {
    http: Http,
    base: String,
    cooldown: Cooldown,
    addresses: Arc<Mutex<Option<KnownAddresses>>>,
}

#[derive(Deserialize)]
struct Resource {
    #[serde(rename = "@id")]
    id: String,
    #[serde(rename = "@type")]
    kind: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    id: String,
    version: Option<String>,
    description: Option<String>,
    project_url: Option<String>,
    tags: Option<Vec<String>>,
    total_downloads: Option<u64>,
}

impl NugetClient {
    /// Sends its requests through a client that others use too.
    pub fn sharing(mut self, client: &crate::WebClient) -> Self {
        self.http = self.http.sharing(client);
        self
    }

    pub fn with_base(base: impl Into<String>) -> Self {
        Self {
            http: Http::with_timeout(PACKAGE_TIMEOUT),
            base: base.into(),
            cooldown: Cooldown::new(),
            addresses: Arc::default(),
        }
    }

    /// Where to search. A list that cannot be renewed is used once more rather
    /// than losing the search.
    async fn addresses(&self) -> Result<Vec<String>> {
        let known = self.addresses.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((read, list)) = &known
            && read.elapsed() < LIST_TTL
        {
            return Ok(list.clone());
        }
        match self.read_addresses().await {
            Ok(list) => {
                *self.addresses.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((Instant::now(), list.clone()));
                Ok(list)
            }
            Err(e) => known.map(|(_, list)| list).ok_or(e),
        }
    }

    async fn read_addresses(&self) -> Result<Vec<String>> {
        let failed = |e: FacadeError| FacadeError::Packages(format!("service list: {e}"));
        let mut answer = get_json(&self.http, &self.cooldown, SERVICE, &self.base, "/v3/index.json", &[], Repeat::Quickly)
            .await
            .map_err(failed)?;
        let list: Vec<String> = rows::<Resource>(SERVICE, &mut answer, "resources")
            .map_err(failed)?
            .into_iter()
            .filter(|r| r.kind == "SearchQueryService")
            .map(|r| r.id)
            .collect();
        if list.is_empty() {
            return Err(FacadeError::Packages("service list names no search address".to_string()));
        }
        Ok(list)
    }

    pub async fn search(&self, words: &str, limit: u32) -> Result<PackagePage> {
        let params = [
            ("q", words.to_string()),
            ("take", limit.to_string()),
            ("prerelease", "false".to_string()),
            // Without it NuGet hides packages with newer version numbers.
            ("semVerLevel", "2.0.0".to_string()),
        ];
        let mut last = None;
        for address in self.addresses().await? {
            match get_json(&self.http, &self.cooldown, SERVICE, &address, "", &params, Repeat::Quickly).await {
                Ok(mut answer) => {
                    let total = answer["totalHits"].as_u64();
                    let hits = rows::<Row>(SERVICE, &mut answer, "data")?
                        .into_iter()
                        .map(|row| PackageHit {
                            registry: Registry::Nuget,
                            url: Registry::Nuget.package_url(&row.id),
                            name: row.id,
                            description: text(row.description),
                            keywords: row.tags.unwrap_or_default(),
                            repository: text(row.project_url),
                            downloads: row.total_downloads,
                            dependents: None,
                            latest_version: text(row.version),
                        })
                        .collect();
                    return Ok(PackagePage { hits, total });
                }
                // Asked to wait: the other address is the same service.
                Err(e @ FacadeError::RateLimited { .. }) => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| FacadeError::Packages("no search address".to_string())))
    }
}
