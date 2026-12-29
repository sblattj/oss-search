//! Word search over PyPI packages, through ecosyste.ms.
//!
//! PyPI has no word search for programs: its old search call answers "PyPI no
//! longer supports 'pip search'", robots.txt closes `/search`, and the
//! documented APIs (https://docs.pypi.org/api/) offer none. ecosyste.ms copies
//! PyPI and documents a package search
//! (https://packages.ecosyste.ms/docs, 5000 requests an hour).
//!
//! What it cannot find: a package whose name, description and keywords lack
//! one of the words, and one so new that ecosyste.ms has not read it yet.

use serde::Deserialize;

use crate::error::{FacadeError, Result};
use crate::http::Http;
use crate::packages::{get_json, rows, text, Repeat, PACKAGE_TIMEOUT};
use crate::{skipped_reason, Cooldown, PackageHit, PackageOrder, PackagePage, Registry};

const SERVICE: &str = "ecosyste.ms package search";
/// Longer searches are refused; the limit counts bytes.
const MAX_BYTES: usize = 256;

#[derive(Clone)]
pub struct PypiClient {
    http: Http,
    base: String,
    cooldown: Cooldown,
    /// Of the package lookups at the same service.
    lookups: Cooldown,
}

#[derive(Deserialize)]
struct Row {
    name: String,
    description: Option<String>,
    status: Option<String>,
    dependent_packages_count: Option<u64>,
    latest_release_number: Option<String>,
}

impl PypiClient {
    /// `base` is the address of ecosyste.ms packages, [`crate::PACKAGES_BASE`].
    pub fn with_base(base: impl Into<String>) -> Self {
        Self::after(base, Cooldown::new(), &Http::new())
    }

    /// Also waits while `lookups`, another client of the service, has to, and
    /// shares its web client.
    pub(crate) fn after(base: impl Into<String>, lookups: Cooldown, http: &Http) -> Self {
        Self {
            http: http.with_limit(PACKAGE_TIMEOUT),
            base: base.into(),
            cooldown: Cooldown::new(),
            lookups,
        }
    }

    /// The words from the start that fit into one search.
    pub fn fitting(words: &[String]) -> Vec<String> {
        whole_words(&words.join(" "), MAX_BYTES).split_whitespace().map(str::to_string).collect()
    }

    /// Every word must match, so few words find more.
    pub async fn search(&self, words: &str, limit: u32, order: PackageOrder) -> Result<PackagePage> {
        let sort = match order {
            PackageOrder::Relevance => "relevance",
            PackageOrder::Downloads => "downloads",
            PackageOrder::Dependents => "dependent_packages_count",
        };
        if let Some(left) = self.lookups.remaining() {
            return Err(FacadeError::Packages(skipped_reason(SERVICE, left)));
        }
        let params = [
            ("q", whole_words(words, MAX_BYTES)),
            ("ecosystem", "pypi".to_string()),
            ("per_page", limit.to_string()),
            ("sort", sort.to_string()),
        ];
        let mut answer =
            get_json(&self.http, &self.cooldown, SERVICE, &self.base, "/api/v1/search", &params, Repeat::Quickly)
                .await?;
        let total = answer["total"].as_u64();
        let rows = rows::<Row>(SERVICE, &mut answer, "results")?;
        // Packages that are gone are no matches.
        let gone = rows.iter().filter(|row| is_gone(row.status.as_deref())).count() as u64;
        let total = total.map(|total| total.saturating_sub(gone));
        let hits = rows
            .into_iter()
            .filter(|row| !is_gone(row.status.as_deref()))
            .map(|row| PackageHit {
                registry: Registry::Pypi,
                url: Registry::Pypi.package_url(&row.name),
                name: row.name,
                description: text(row.description),
                keywords: Vec::new(),
                repository: None,
                downloads: None,
                dependents: row.dependent_packages_count,
                latest_version: text(row.latest_release_number),
            })
            .collect();
        Ok(PackagePage { hits, total })
    }
}

/// Is a package with this `status` at ecosyste.ms no longer to be had?
pub fn is_gone(status: Option<&str>) -> bool {
    matches!(status, Some("removed" | "unpublished"))
}

/// As many whole words from the start as fit into `max` bytes.
fn whole_words(words: &str, max: usize) -> String {
    let mut out = String::new();
    for word in words.split_whitespace() {
        if out.len() + usize::from(!out.is_empty()) + word.len() > max {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::whole_words;

    #[test]
    fn a_long_search_is_cut_between_words() {
        assert_eq!(whole_words("  zorb   parser ", 256), "zorb parser");
        assert_eq!(whole_words("zorb parser", 10), "zorb");
        assert_eq!(whole_words("żorb żorb", 5), "żorb");
        assert_eq!(whole_words("żorb", 4), "");
    }
}
