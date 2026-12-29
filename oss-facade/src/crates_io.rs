//! crates.io package search (`GET /api/v1/crates`).
//!
//! Rules from https://crates.io/data-access: at most one request a second and
//! a User-Agent that says who is asking. Whoever needs the whole catalogue
//! should take the daily dump; this client only asks for what one search needs.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use tokio::time::Instant;

use crate::error::Result;
use crate::http::Http;
use crate::packages::{get_json, rows, text, Repeat, PACKAGE_TIMEOUT};
use crate::{Cooldown, PackageHit, PackageOrder, PackagePage, Registry};

pub const CRATES_IO_BASE: &str = "https://crates.io";
/// Time between two requests: the second they ask for, and a little for the
/// way there.
pub const CRATES_IO_SPACING: Duration = Duration::from_millis(1050);
const SERVICE: &str = "crates.io";
const MAX_PER_PAGE: u32 = 100;

/// Clones share the turns.
#[derive(Clone)]
pub struct CratesIoClient {
    http: Http,
    base: String,
    spacing: Duration,
    /// When the next request may go out.
    next: Arc<Mutex<Option<Instant>>>,
    cooldown: Cooldown,
}

#[derive(Deserialize)]
struct Row {
    name: String,
    description: Option<String>,
    downloads: Option<u64>,
    repository: Option<String>,
    homepage: Option<String>,
    max_version: Option<String>,
    max_stable_version: Option<String>,
    keywords: Option<Vec<String>>,
}

impl CratesIoClient {
    /// Makes its web client, before the time limit of a search starts.
    pub fn make_ready(&self) {
        self.http.make_ready();
    }

    pub fn with_base(base: impl Into<String>, spacing: Duration) -> Self {
        Self {
            http: Http::without_redirects(PACKAGE_TIMEOUT),
            base: base.into(),
            spacing,
            next: Arc::default(),
            cooldown: Cooldown::new(),
        }
    }

    fn next_turn(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.next.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many requests made now would go out before `until`.
    pub fn turns_before(&self, until: Instant) -> usize {
        let now = Instant::now();
        let first = self.next_turn().map_or(now, |next| next.max(now));
        if first >= until {
            return 0;
        }
        match self.spacing.as_nanos() {
            0 => usize::MAX,
            spacing => (until - first).as_nanos().div_ceil(spacing) as usize,
        }
    }

    async fn turn(&self) {
        let now = Instant::now();
        let mine = {
            let mut next = self.next_turn();
            let mine = next.map_or(now, |next| next.max(now));
            *next = Some(mine + self.spacing);
            mine
        };
        tokio::time::sleep_until(mine).await;
    }

    pub async fn search(&self, words: &str, limit: u32, order: PackageOrder) -> Result<PackagePage> {
        // A service in cooldown is not called, so it needs no turn either.
        if self.cooldown.remaining().is_none() {
            self.turn().await;
        }
        let sort = match order {
            PackageOrder::Relevance => "relevance",
            _ => "downloads",
        };
        let params = [
            ("q", words.to_string()),
            ("per_page", limit.clamp(1, MAX_PER_PAGE).to_string()),
            ("sort", sort.to_string()),
        ];
        let mut answer =
            get_json(&self.http, &self.cooldown, SERVICE, &self.base, "/api/v1/crates", &params, Repeat::Never)
                .await?;
        let total = answer["meta"]["total"].as_u64();
        let hits = rows::<Row>(SERVICE, &mut answer, "crates")?
            .into_iter()
            .map(|row| PackageHit {
                registry: Registry::CratesIo,
                url: Registry::CratesIo.package_url(&row.name),
                name: row.name,
                description: text(row.description),
                keywords: row.keywords.unwrap_or_default(),
                repository: text(row.repository).or(text(row.homepage)),
                downloads: row.downloads,
                dependents: None,
                latest_version: text(row.max_stable_version).or(text(row.max_version)),
            })
            .collect();
        Ok(PackagePage { hits, total })
    }
}
