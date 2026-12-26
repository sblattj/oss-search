//! `oss_search_repos` over live backends. Candidates come from two sources:
//! npms.io (npm packages) and GitHub repository search (any language). npm
//! candidates are enriched via ecosyste.ms (dependents, stars, staleness), all
//! candidates of one repository become one row, and everything is scored by
//! oss-rank's `Ranker` with the per-signal contribution map on every row.
//!
//! How GitHub-only candidates are scored: the GitHub payload supplies stars,
//! forks, last push, archived and license, so they get real popularity,
//! maintenance and license contributions. They have no registry data, so
//! `dependents` is 0 (and centrality is 0 for every row: there is no
//! dependency graph here). The ranking model is unchanged; a GitHub-only
//! repo therefore cannot outrank an equally healthy package that other
//! packages depend on, which is the intended "load-bearing" bias.
//!
//! Exact names (fitness order only) come before that score, see [`NameMatch`].
//!
//! When every source answered and nothing matched, up to three shorter
//! searches follow (see [`crate::shorter_search`]); the answer then names the
//! words it used. A failed source never triggers a retry: it marks the answer
//! as incomplete instead. One deadline covers the whole call.

use std::collections::{BTreeMap, HashMap};

use oss_core::BackendStatus;
use oss_core::EngineOutput;
use oss_core::FewerWords;
use oss_core::ToolError;
use oss_core::{SearchReposParams, SortMode};
use oss_facade::{
    BackendClient, EcosystemsPackageMeta, EcosystemsRepoMeta, Filters, GitHubRepoHit, Hit,
    RepoSearchFilters, RepoSort,
};
use oss_rank::{Candidate, CandidateSource, RankResult, RepoSignals};
use serde_json::{json, Value};
use tokio::time::{timeout_at, Instant};

use crate::shorter_search::{is_deliberate, shorter_searches};
use crate::status;
use crate::util::{
    activity, days_since, is_known_forge, license_class, repo_from_link, star_tier,
};
use crate::Inner;

/// ecosyste.ms registry slug for npm (the live registry name).
const NPM_REGISTRY: &str = "npmjs.org";
/// Cap on ecosyste.ms enrichment candidates per search (2 lookups each),
/// staying far below the 5000/hour budget.
const MAX_ENRICHED: usize = 12;
/// GitHub answers 422 to a longer search; see `fits_github` for what counts.
const GITHUB_MAX_CHARS: usize = 256;

/// How a row's name relates to the search as typed (never to a shortened one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NameMatch {
    /// The search is the repo name, `owner/name`, or the full package name.
    Exact,
    /// The search is a scoped package's name without its scope.
    Scoped,
    None,
}

struct CandidateRow {
    /// npm package name; `None` for GitHub-only candidates.
    package: Option<String>,
    /// Further npm packages published from the same repository.
    other_packages: Vec<String>,
    description: Option<String>,
    npm_url: Option<String>,
    npm_license: Option<String>,
    npms_score: Option<f64>,
    package_meta: Option<EcosystemsPackageMeta>,
    repo_meta: Option<EcosystemsRepoMeta>,
    /// `(host, owner/name)` of the repository, if any source knows it.
    repo: Option<(String, String)>,
    sources: Vec<&'static str>,
    rank: Option<RankResult>,
    /// Past the lookup cap: nobody asked for its dependents and stars.
    skipped: bool,
    /// The package lookup failed, so its dependents are unknown, not zero.
    package_unknown: bool,
}

/// GitHub language qualifier for the npm-flavoured aliases this tool accepts.
fn github_language(lang: &str) -> String {
    match lang.to_ascii_lowercase().as_str() {
        "js" | "node" | "nodejs" | "npm" => "JavaScript".to_string(),
        "ts" => "TypeScript".to_string(),
        _ => lang.to_string(),
    }
}

/// Fold a GitHub payload into (possibly absent) ecosyste.ms repo metadata.
/// Live GitHub values win for the volatile signals (stars, forks, last push,
/// archived); descriptive fields only fill gaps.
fn merge_github(meta: Option<EcosystemsRepoMeta>, gh: &GitHubRepoHit) -> EcosystemsRepoMeta {
    let mut m = meta.unwrap_or_default();
    m.stargazers_count = Some(gh.stars);
    m.forks_count = Some(gh.forks);
    m.archived = Some(gh.archived);
    if gh.pushed_at.is_some() {
        m.pushed_at = gh.pushed_at.clone();
    }
    let url = gh
        .html_url
        .clone()
        .unwrap_or_else(|| format!("https://github.com/{}", gh.full_name));
    m.full_name.get_or_insert_with(|| gh.full_name.clone());
    if m.description.is_none() {
        m.description = gh.description.clone();
    }
    if m.license.as_deref().is_none_or(str::is_empty) {
        m.license = gh.license.clone();
    }
    if m.language.is_none() {
        m.language = gh.language.clone();
    }
    if m.topics.is_empty() {
        m.topics = gh.topics.clone();
    }
    m.html_url.get_or_insert_with(|| url.clone());
    m.repository_url.get_or_insert(url);
    m
}

/// The repository behind a row: what the metadata says now (a moved repo has a
/// new name there), else the link in the package.
fn repo_of(
    package_meta: Option<&EcosystemsPackageMeta>,
    repo_meta: Option<&EcosystemsRepoMeta>,
    hit: Option<&Hit>,
) -> Option<(String, String)> {
    repo_meta
        .and_then(|m| {
            m.html_url
                .as_deref()
                .and_then(repo_from_link)
                .or_else(|| m.repository_url.as_deref().and_then(repo_from_link))
                .or_else(|| m.full_name.clone().map(|n| ("github.com".to_string(), n)))
        })
        .or_else(|| {
            package_meta
                .and_then(|p| p.repository_url.as_deref())
                .and_then(repo_from_link)
        })
        .or_else(|| hit.and_then(|h| h.repository.as_deref()).and_then(repo_from_link))
        .or_else(|| hit.and_then(|h| h.url.as_deref()).and_then(repo_from_link))
}

fn repo_key(repo: &(String, String)) -> String {
    format!("{}/{}", repo.0, repo.1).to_ascii_lowercase()
}

/// Is `name` a full scoped npm name, `@scope/name`?
fn is_scoped_name(name: &str) -> bool {
    name.strip_prefix('@')
        .and_then(|n| n.split_once('/'))
        .is_some_and(|(scope, base)| {
            !scope.is_empty()
                && !base.is_empty()
                && !base.contains('/')
                && !name.contains(char::is_whitespace)
        })
}

/// Compare one npm package name with the search, both lowercase.
/// `@types/x` only describes `x`, so it never stands in for it.
fn package_match(package: &str, wanted: &str) -> NameMatch {
    let package = package.to_lowercase();
    if package == wanted {
        return NameMatch::Exact;
    }
    match package.strip_prefix('@').and_then(|p| p.split_once('/')) {
        Some((scope, base)) if base == wanted && scope != "types" => NameMatch::Scoped,
        _ => NameMatch::None,
    }
}

/// A namesake nobody uses any more must not win on its name alone. Plainly
/// dead: under 100 packages depend on it, and it is archived, or had no push
/// for two years and has under 1000 stars, or has under ten stars and no
/// dependents at all. A project no source has a package for has no dependents.
/// Only known values count: a failed source never makes a project look dead.
fn is_dead_namesake(row: &CandidateRow) -> bool {
    let dependents = match row.package_meta.as_ref().and_then(|p| p.dependent_packages_count) {
        Some(n) if n >= 100 => return false,
        _ if row.package_unknown => return false,
        known => known.unwrap_or(0),
    };
    let Some(repo) = &row.repo_meta else { return false };
    let stars_under = |n: u64| repo.stargazers_count.is_some_and(|s| s < n);
    let days = repo.pushed_at.as_deref().and_then(days_since);
    repo.archived == Some(true)
        || (days.is_some_and(|d| d > 730) && stars_under(1000))
        || (dependents == 0 && stars_under(10))
}

fn name_match(row: &CandidateRow, wanted: &str) -> NameMatch {
    let mut best = NameMatch::None;
    for package in row.package.iter().chain(&row.other_packages) {
        best = best.min(package_match(package, wanted));
    }
    // On an unknown host the link may be any web page, not a repository.
    let is_repo = |host: &str| is_known_forge(host) || row.repo_meta.is_some();
    if let Some((_, full)) = row.repo.as_ref().filter(|(host, _)| is_repo(host)) {
        let full = full.to_lowercase();
        if full == wanted || full.rsplit('/').next() == Some(wanted) {
            best = NameMatch::Exact;
        }
    }
    // Owner or scope spelled out: there is only one such project, dead or not.
    let spelled_out = wanted.contains('/') && best == NameMatch::Exact;
    let unchecked = row.skipped && row.package_meta.is_none() && row.repo_meta.is_none();
    if best != NameMatch::None && !spelled_out && (unchecked || is_dead_namesake(row)) {
        return NameMatch::None;
    }
    best
}

fn signals_for(row: &CandidateRow) -> RepoSignals {
    let mut signals = RepoSignals {
        dependents_count: row
            .package_meta
            .as_ref()
            .and_then(|p| p.dependent_packages_count)
            .unwrap_or(0),
        ..RepoSignals::default()
    };
    if let Some(m) = &row.repo_meta {
        signals.stars = m.stargazers_count.unwrap_or(0);
        signals.forks = m.forks_count.unwrap_or(0);
        signals.last_push_days_ago = m.pushed_at.as_deref().and_then(days_since);
        signals.archived = m.archived.unwrap_or(false);
    }
    signals.license_present = row.npm_license.as_deref().is_some_and(|l| !l.is_empty())
        || row
            .package_meta
            .as_ref()
            .is_some_and(|p| p.normalized_licenses.iter().any(|l| !l.is_empty()))
        || row
            .repo_meta
            .as_ref()
            .and_then(|m| m.license.clone())
            .is_some_and(|l| !l.is_empty());
    signals
}

/// GitHub answers 422 to a search that starts with `@`; the name without it
/// finds the same projects.
fn github_text(query: &str) -> String {
    query
        .split_whitespace()
        .map(|w| w.strip_prefix('@').filter(|r| !r.is_empty()).unwrap_or(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Short fingerprint of everything that decides which rows a search gives, so
/// a cursor for shortened words only works with the search it came from.
fn fingerprint(params: &SearchReposParams) -> String {
    let text = format!(
        "{}\n{:?}\n{:?}\n{:?}\n{:?}",
        params.query, params.language, params.min_stars, params.topic, params.sort
    );
    // FNV-1a: the same in every build, unlike the std hasher.
    let hash = text
        .bytes()
        .fold(0x811c_9dc5_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    format!("{hash:08x}")
}

/// Position in the answer: `off:N`, or `off:N:words:K:F` when the results came
/// from the K-th shorter search (F = [`fingerprint`]), so the next page asks
/// for the same words.
fn parse_cursor(
    params: &SearchReposParams,
    steps: &[String],
    input: &Value,
) -> Result<(usize, usize), ToolError> {
    let (plain, step) = match params.cursor.as_deref().and_then(|c| c.split_once(":words:")) {
        Some((plain, step)) => (
            Some(plain.to_string()),
            step.split_once(':')
                .filter(|(_, print)| *print == fingerprint(params))
                .and_then(|(k, _)| k.parse().ok())
                .filter(|k| (1..=steps.len()).contains(k)),
        ),
        None => (params.cursor.clone(), Some(0)),
    };
    let Some(step) = step else {
        return Err(ToolError::InvalidValue {
            field: "cursor".into(),
            message: format!(
                "cursor `{}` does not belong to this query",
                params.cursor.clone().unwrap_or_default()
            ),
            input: input.clone(),
            correction:
                "pass the next_cursor value unmodified, together with the same query it came from"
                    .into(),
        });
    };
    let offset = oss_core::cursor_offset(&plain, input)?;
    Ok((usize::try_from(offset).unwrap_or(usize::MAX), step))
}

/// One search over all sources, ranked and filtered.
struct Found {
    rows: Vec<CandidateRow>,
    partial: bool,
    statuses: Vec<BackendStatus>,
}

/// Answers of ecosyste.ms kept for one call: the retries often meet the same
/// packages and repositories again.
#[derive(Default)]
struct Lookups {
    packages: HashMap<String, Option<EcosystemsPackageMeta>>,
    repos: HashMap<String, Result<Option<EcosystemsRepoMeta>, ()>>,
}

/// Would GitHub take this search? Measured on 2026-12-24: a plain search costs
/// its characters plus two for every word (one word alone costs only its
/// characters), so many short words hit the limit at 170 characters.
/// Qualifiers are free, and quotes and operators count differently; those
/// searches cannot be shortened anyway, so GitHub is left to judge them.
fn fits_github(words: &str) -> bool {
    if is_deliberate(words) {
        return true;
    }
    let text = github_text(words);
    let count = text.split(' ').count();
    let extra = if count > 1 { 2 * count } else { 0 };
    text.chars().count() + extra <= GITHUB_MAX_CHARS
}

fn quoted(words: &[String]) -> String {
    words.iter().map(|w| format!("`{w}`")).collect::<Vec<_>>().join(", ")
}

/// Say what was searched when the answer is not for the search as typed.
fn fewer_words(sent: &[String], found: &Found, too_long: bool) -> FewerWords {
    let why = if too_long {
        "The search is longer than GitHub accepts, so it was not sent whole.".to_string()
    } else {
        "Nothing matched all the words.".to_string()
    };
    let last = sent.last().cloned().unwrap_or_default();
    let (used, note) = if !found.rows.is_empty() {
        let note = format!("{why} These are looser matches, found with only: `{last}`.");
        (Some(last), note)
    } else if found.partial {
        let mut note = format!("{why} The shorter search `{last}` did not get a full answer.");
        if sent.len() > 1 {
            note += &format!(" These found nothing: {}.", quoted(&sent[..sent.len() - 1]));
        }
        (None, note)
    } else {
        (None, format!("{why} These shorter searches found nothing: {}.", quoted(sent)))
    };
    FewerWords { used, tried: sent.to_vec(), note }
}

pub(crate) async fn run(inner: &Inner, params: &SearchReposParams) -> Result<EngineOutput, ToolError> {
    let input = serde_json::to_value(params).unwrap_or(Value::Null);
    let steps = shorter_searches(&params.query);
    let (offset, first) = parse_cursor(params, &steps, &input)?;
    let deadline = Instant::now() + inner.repo_search_deadline;

    // Step 0 is the search as typed; a cursor stays on the step it came from.
    // A text GitHub would reject starts at the first shorter search that fits.
    let too_long = !fits_github(&params.query) && steps.iter().any(|s| fits_github(s));
    let first = if first == 0 && too_long {
        1 + steps.iter().position(|s| fits_github(s)).unwrap_or(0)
    } else {
        first
    };
    let mut step = first;
    let mut lookups = Lookups::default();
    let mut found = loop {
        let words = if step == 0 { &params.query } else { &steps[step - 1] };
        let found = search_once(inner, params, words, deadline, &mut lookups).await;
        let answered_nothing = found.rows.is_empty() && !found.partial;
        if !answered_nothing || params.cursor.is_some() || step == steps.len() {
            break found;
        }
        step += 1;
    };

    let fewer_words =
        (step > 0).then(|| fewer_words(&steps[first.max(1) - 1..step], &found, too_long));

    // Page over the final ordered list.
    let total = found.rows.len();
    let start = offset.min(total);
    let end = start.saturating_add(params.limit as usize).min(total);
    let wanted = params.query.trim().to_lowercase();
    let page: Vec<Value> = found.rows[start..end]
        .iter()
        .map(|r| row_json(r, name_match(r, &wanted)))
        .collect();
    // Only rows this call can really page to; more matches upstream are noted
    // in the source's status.
    let has_more = end < total;
    let end_cursor = match step {
        0 => format!("off:{end}"),
        k => format!("off:{end}:words:{k}:{}", fingerprint(params)),
    };
    let statuses = std::mem::take(&mut found.statuses);
    inner.record("oss_search_repos", statuses.clone());
    Ok(EngineOutput {
        results: page,
        total: total as u64,
        total_grows: false,
        has_more,
        partial: found.partial,
        next_cursor: has_more.then(|| end_cursor.clone()),
        end_cursor: Some(end_cursor),
        fewer_words,
        statuses: Some(statuses),
    })
}

async fn search_once(
    inner: &Inner,
    params: &SearchReposParams,
    words: &str,
    deadline: Instant,
    lookups: &mut Lookups,
) -> Found {
    let timed_out = || {
        format!(
            "no answer within the {} s limit for one repository search",
            inner.repo_search_deadline.as_secs_f32()
        )
    };
    let pool = (params.limit as usize * 2).clamp(10, 25) as u32;
    let npms_filters = Filters {
        limit: Some(pool),
        ..Filters::default()
    };
    let gh_filters = RepoSearchFilters {
        language: params.language.as_deref().map(github_language),
        min_stars: params.min_stars,
        topic: params.topic.clone(),
        sort: match params.sort {
            SortMode::Fitness => RepoSort::BestMatch,
            SortMode::Stars => RepoSort::Stars,
            SortMode::Updated => RepoSort::Updated,
        },
        limit: Some(pool),
    };
    let gh_words = github_text(words);
    let (npms_resp, gh_resp) = tokio::join!(
        timeout_at(deadline, inner.npms.search_code(words, &npms_filters)),
        async {
            if fits_github(words) {
                Some(timeout_at(deadline, inner.github.search_repos(&gh_words, &gh_filters)).await)
            } else {
                None
            }
        },
    );

    let npms_down = |reason: String| (Vec::new(), false, status::unavailable("npms.io", reason), true);
    let (mut npms_hits, npms_has_more, npms_status, npms_failed) = match npms_resp {
        Err(_) => npms_down(timed_out()),
        Ok(Err(e)) => npms_down(e.to_string()),
        Ok(Ok(resp)) => match resp.status {
            oss_facade::Status::Unavailable { reason } => npms_down(reason),
            // Only for a request with its own time limit; this one has none.
            oss_facade::Status::TooSlow { .. } => npms_down("too slow".to_string()),
            oss_facade::Status::Degraded { reason } => (
                resp.hits,
                resp.has_more,
                status::degraded("npms.io", reason),
                true,
            ),
            oss_facade::Status::Ok => {
                let st = if let Some(lang) = &params.language {
                    status::ok_with(
                        "npms.io",
                        format!(
                            "language filter `{lang}` applied from ecosyste.ms repository metadata where known"
                        ),
                    )
                } else if params.topic.is_some() {
                    status::ok_with(
                        "npms.io",
                        "topic filter is not supported by npms.io search; applied to GitHub results only",
                    )
                } else {
                    status::ok("npms.io")
                };
                (resp.hits, resp.has_more, st, false)
            }
        },
    };

    let gh_down = |reason: String| (Vec::new(), false, status::unavailable("github", reason), true);
    let (gh_hits, gh_has_more, gh_status, gh_failed) = match gh_resp {
        None => gh_down("not asked: the search is longer than it accepts, use fewer words".to_string()),
        Some(Err(_)) => gh_down(timed_out()),
        Some(Ok(Err(e))) => gh_down(e.to_string()),
        Some(Ok(Ok(resp))) => match resp.status {
            oss_facade::Status::Unavailable { reason } => gh_down(reason),
            // Only for a request with its own time limit; this one has none.
            oss_facade::Status::TooSlow { .. } => gh_down("too slow".to_string()),
            oss_facade::Status::Degraded { reason } => (
                resp.hits,
                resp.has_more,
                status::degraded("github", reason),
                true,
            ),
            oss_facade::Status::Ok => {
                let st = if resp.warnings.is_empty() {
                    status::ok("github")
                } else {
                    status::ok_with("github", resp.warnings.join("; "))
                };
                (resp.hits, resp.has_more, st, false)
            }
        },
    };

    let npms_status = note_more(npms_status, npms_has_more);
    let gh_status = note_more(gh_status, gh_has_more);
    npms_hits.retain(|h| h.repo.as_deref().is_some_and(|n| !n.is_empty()));
    let wanted = params.query.trim().to_lowercase();

    // Lookups against ecosyste.ms: sequential, bounded, one per package and
    // one per repository. `failed` counts packages with a failed lookup.
    let (mut looked_up, mut failed, mut package_failed) = (0usize, 0usize, 0usize);
    let mut first_error: Option<String> = None;
    let Lookups { packages, repos } = lookups;

    // npms.io does not index every package. A full scoped name is specific
    // enough to ask the registry data for it directly.
    if is_scoped_name(&wanted)
        && !npms_hits
            .iter()
            .any(|h| h.repo.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(&wanted)))
    {
        match timeout_at(deadline, inner.ecosystems.package_metadata(NPM_REGISTRY, &wanted)).await {
            Ok(Ok(Some(meta))) => {
                npms_hits.push(Hit {
                    backend: "ecosyste.ms",
                    repo: Some(wanted.clone()),
                    path: None,
                    url: Some(format!("https://www.npmjs.com/package/{wanted}")),
                    repository: meta.repository_url.clone(),
                    line_ranges: Vec::new(),
                    lines: Vec::new(),
                    snippet: meta.description.clone().unwrap_or_default(),
                    license: None,
                    score: None,
                });
                packages.insert(wanted.clone(), Some(meta));
            }
            Ok(Ok(None)) => {}
            other => {
                looked_up += 1;
                failed += 1;
                package_failed += 1;
                first_error = Some(match other {
                    Ok(Err(e)) => e.to_string(),
                    _ => timed_out(),
                });
            }
        }
    }

    // Packages named like the search are looked up first, so the cap cannot
    // leave them without the data that tells a live project from a dead one.
    let mut order: Vec<usize> = (0..npms_hits.len()).collect();
    order.sort_by_key(|&i| package_match(npms_hits[i].repo.as_deref().unwrap_or(""), &wanted));
    // Filters and sorts on stars, language or age need the data of every row
    // (at most 25); the fitness order can live with the first ones.
    let needs_all =
        params.min_stars.is_some() || params.language.is_some() || params.sort != SortMode::Fitness;
    if !needs_all {
        order.truncate(MAX_ENRICHED);
    }
    let mut rows: Vec<CandidateRow> = Vec::new();
    for (i, hit) in npms_hits.iter().enumerate() {
        rows.push(CandidateRow {
            package: hit.repo.clone(),
            other_packages: Vec::new(),
            description: Some(hit.snippet.clone()).filter(|d| !d.is_empty()),
            npm_url: hit.url.clone(),
            npm_license: hit.license.clone(),
            npms_score: hit.score,
            package_meta: None,
            repo_meta: None,
            repo: repo_of(None, None, Some(hit)),
            sources: if hit.backend != "npms.io" {
                vec!["ecosyste.ms"]
            } else if order.contains(&i) {
                vec!["npms.io", "ecosyste.ms"]
            } else {
                vec!["npms.io"]
            },
            rank: None,
            skipped: !order.contains(&i),
            package_unknown: false,
        });
    }
    for &i in &order {
        let hit = &npms_hits[i];
        let name = hit.repo.clone().unwrap_or_default();
        looked_up += 1;
        let (mut this_failed, mut package_unknown) = (false, false);
        let mut fail = |reason: String| {
            this_failed = true;
            first_error.get_or_insert(reason);
        };
        let package_meta = match packages.get(&name) {
            Some(known) => known.clone(),
            None => {
                let answer =
                    timeout_at(deadline, inner.ecosystems.package_metadata(NPM_REGISTRY, &name)).await;
                if let Ok(Ok(meta)) = answer {
                    packages.insert(name.clone(), meta.clone());
                    meta
                } else {
                    fail(match answer {
                        Ok(Err(e)) => e.to_string(),
                        _ => timed_out(),
                    });
                    package_failed += 1;
                    package_unknown = true;
                    None
                }
            }
        };
        let mut repo_meta = None;
        if let Some(repo) = repo_of(package_meta.as_ref(), None, Some(hit)) {
            let key = repo_key(&repo);
            if !repos.contains_key(&key) {
                let url = format!("https://{}/{}", repo.0, repo.1);
                let answer = match timeout_at(deadline, inner.ecosystems.repository_lookup(&url)).await {
                    Ok(Ok(meta)) => Ok(meta),
                    Ok(Err(e)) => {
                        first_error.get_or_insert(e.to_string());
                        Err(())
                    }
                    Err(_) => {
                        first_error.get_or_insert_with(timed_out);
                        Err(())
                    }
                };
                repos.insert(key.clone(), answer);
            }
            match &repos[&key] {
                Ok(meta) => repo_meta = meta.clone(),
                Err(()) => this_failed = true,
            }
        }
        failed += usize::from(this_failed);
        let row = &mut rows[i];
        row.repo = repo_of(package_meta.as_ref(), repo_meta.as_ref(), Some(hit));
        if row.description.is_none() {
            row.description = package_meta
                .as_ref()
                .and_then(|p| p.description.clone())
                .or_else(|| repo_meta.as_ref().and_then(|m| m.description.clone()));
        }
        row.package_meta = package_meta;
        row.repo_meta = repo_meta;
        row.package_unknown = package_unknown;
    }
    // Rows past the cap get what is already known about their repository, so a
    // renamed one still meets its other packages under one name.
    for row in rows.iter_mut().filter(|r| r.skipped) {
        let known = row.repo.as_ref().and_then(|r| repos.get(&repo_key(r)));
        if let Some(Ok(Some(meta))) = known {
            row.repo = repo_of(None, Some(meta), None).or(row.repo.take());
            row.repo_meta = Some(meta.clone());
        }
    }
    let why = first_error.unwrap_or_default();
    let eco_status = if npms_failed && gh_failed && gh_hits.is_empty() && looked_up == 0 {
        status::unavailable("ecosyste.ms", "skipped: no candidates to enrich")
    } else if failed == 0 && npms_hits.len() > order.len() {
        status::ok_with(
            "ecosyste.ms",
            format!(
                "looked up {} of {} npm packages; the others are ranked without dependents and stars",
                order.len(),
                npms_hits.len()
            ),
        )
    } else if failed == 0 {
        status::ok("ecosyste.ms")
    } else if package_failed == looked_up {
        status::unavailable("ecosyste.ms", format!("all enrichment lookups failed: {why}"))
    } else {
        status::degraded(
            "ecosyste.ms",
            format!("{failed} of {looked_up} enrichment lookup(s) failed: {why}"),
        )
    };

    let mut rows = one_row_per_repo(rows, &wanted);

    // Merge GitHub hits: a repo already present as an npm candidate gains the
    // GitHub source and fresh signals; anything else becomes a GitHub-only
    // candidate.
    for gh in &gh_hits {
        let repo = ("github.com".to_string(), gh.full_name.clone());
        let key = repo_key(&repo);
        if let Some(row) = rows
            .iter_mut()
            .find(|r| r.repo.as_ref().is_some_and(|r| repo_key(r) == key))
        {
            row.repo_meta = Some(merge_github(row.repo_meta.take(), gh));
            if !row.sources.contains(&"github") {
                row.sources.push("github");
            }
            continue;
        }
        rows.push(CandidateRow {
            package: None,
            other_packages: Vec::new(),
            description: gh.description.clone(),
            npm_url: None,
            npm_license: None,
            npms_score: None,
            package_meta: None,
            repo_meta: Some(merge_github(None, gh)),
            repo: Some(repo),
            sources: vec!["github"],
            rank: None,
            skipped: false,
            // With npms.io down nobody knows whether it has a package.
            package_unknown: npms_failed,
        });
    }

    rank_and_filter(inner, params, &wanted, &mut rows);
    Found {
        rows,
        partial: npms_failed || gh_failed || failed > 0,
        statuses: vec![npms_status, gh_status, eco_status],
    }
}

/// Only the first page of each source is ranked; say so when there was more.
fn note_more(mut status: BackendStatus, more: bool) -> BackendStatus {
    if more {
        let note = "has more matches than were ranked; narrow the search to see others";
        status.detail = Some(match status.detail.take() {
            Some(d) => format!("{d}; {note}"),
            None => note.to_string(),
        });
    }
    status
}

/// Fold packages published from one repository into one row. The package that
/// speaks for the repo is the one named like the search, else the one most
/// others depend on, else the first; the rest are listed on the row. Signals
/// are not summed: they stay those of the package shown.
fn one_row_per_repo(rows: Vec<CandidateRow>, wanted: &str) -> Vec<CandidateRow> {
    let mut groups: Vec<Vec<CandidateRow>> = Vec::new();
    let mut by_repo: HashMap<String, usize> = HashMap::new();
    for row in rows {
        match row.repo.as_ref().map(repo_key) {
            Some(key) => match by_repo.get(&key) {
                Some(&g) => groups[g].push(row),
                None => {
                    by_repo.insert(key, groups.len());
                    groups.push(vec![row]);
                }
            },
            None => groups.push(vec![row]),
        }
    }
    groups
        .into_iter()
        .map(|mut group| {
            let lead = (0..group.len())
                .min_by_key(|&i| {
                    (
                        package_match(group[i].package.as_deref().unwrap_or(""), wanted),
                        std::cmp::Reverse(signals_for(&group[i]).dependents_count),
                    )
                })
                .unwrap_or(0);
            let mut row = group.remove(lead);
            for other in group {
                row.other_packages.extend(other.package);
                row.package_unknown |= other.package_unknown;
                if row.repo_meta.is_none() {
                    row.repo_meta = other.repo_meta;
                }
            }
            row
        })
        .collect()
}

fn rank_and_filter(
    inner: &Inner,
    params: &SearchReposParams,
    wanted: &str,
    rows: &mut Vec<CandidateRow>,
) {
    // Score each row with the ranker (centrality 0: no dependency graph here
    // — the contribution map shows that honestly), then order by fitness.
    for row in rows.iter_mut() {
        let repo_url = row
            .repo_meta
            .as_ref()
            .and_then(|m| m.repository_url.clone())
            .or_else(|| row.repo.as_ref().map(|(host, path)| format!("https://{host}/{path}")))
            .unwrap_or_else(|| {
                format!(
                    "https://www.npmjs.com/package/{}",
                    row.package.clone().unwrap_or_default()
                )
            });
        let cand = Candidate::new(repo_url)
            .with_signals(signals_for(row))
            .with_source(CandidateSource::RegistrySearch);
        row.rank = Some(inner.ranker.score(&cand));
    }
    rows.sort_by(|a, b| {
        let (ra, rb) = (a.rank.as_ref().unwrap(), b.rank.as_ref().unwrap());
        rb.score
            .total_cmp(&ra.score)
            .then_with(|| ra.repo_url.cmp(&rb.repo_url))
    });

    // Filters applied truthfully where the data supports them.
    if let Some(min) = params.min_stars {
        rows.retain(|r| {
            r.repo_meta
                .as_ref()
                .and_then(|m| m.stargazers_count)
                .unwrap_or(0)
                >= min
        });
    }
    if let Some(lang) = &params.language {
        let lang = lang.to_ascii_lowercase();
        let npm_langs = ["javascript", "js", "typescript", "ts", "node", "nodejs", "npm"];
        if !npm_langs.contains(&lang.as_str()) {
            rows.retain(|r| {
                r.repo_meta
                    .as_ref()
                    .and_then(|m| m.language.clone())
                    .is_some_and(|l| l.to_ascii_lowercase().contains(&lang))
            });
        }
    }
    match params.sort {
        // Stable: within exact, scoped and other names the score decides.
        SortMode::Fitness => rows.sort_by_key(|r| name_match(r, wanted)),
        SortMode::Stars => rows.sort_by_key(|r| {
            std::cmp::Reverse(
                r.repo_meta
                    .as_ref()
                    .and_then(|m| m.stargazers_count)
                    .unwrap_or(0),
            )
        }),
        SortMode::Updated => rows.sort_by_key(|r| {
            r.repo_meta
                .as_ref()
                .and_then(|m| m.pushed_at.as_deref().and_then(days_since))
                .unwrap_or(u32::MAX)
        }),
    }
}

fn row_json(row: &CandidateRow, name_match: NameMatch) -> Value {
    // rows and ranked come from the same candidate list, so every row has a
    // rank; the fallback only exists for structural safety.
    let rank = row.rank.clone().unwrap_or(RankResult {
        repo_url: String::new(),
        score: 0.0,
        contributions: BTreeMap::new(),
        maintenance_gate: 1.0,
        provenance: vec![],
    });
    let stars = row
        .repo_meta
        .as_ref()
        .and_then(|m| m.stargazers_count)
        .unwrap_or(0);
    let days = row
        .repo_meta
        .as_ref()
        .and_then(|m| m.pushed_at.as_deref().and_then(days_since));
    let repo_name = row
        .repo_meta
        .as_ref()
        .and_then(|m| m.full_name.clone())
        .or_else(|| {
            row.repo
                .as_ref()
                .filter(|(host, _)| is_known_forge(host))
                .map(|(_, path)| path.clone())
        });
    let license = row
        .npm_license
        .clone()
        .or_else(|| {
            row.package_meta
                .as_ref()
                .and_then(|p| p.normalized_licenses.first().cloned())
        })
        .or_else(|| row.repo_meta.as_ref().and_then(|m| m.license.clone()))
        .map(|l| l.to_ascii_uppercase());
    let mut out = json!({
        "repo": repo_name.clone().or_else(|| row.package.clone()),
        "package": row.package,
        "what": row.description,
        "score": (rank.score * 10_000.0).round() / 10_000.0,
        "contributions": rank.contributions,
        "maintenance_gate": rank.maintenance_gate,
        "stars": stars,
        "star_tier": star_tier(stars),
        "dependents": row.package_meta.as_ref().and_then(|p| p.dependent_packages_count),
        "license": license,
        "license_class": license.as_deref().map(license_class),
        "last_push": row.repo_meta.as_ref().and_then(|m| m.pushed_at.clone()),
        "days_since_activity": days,
        "activity": days.map(|d| activity(u64::from(d))),
        "npms_score": row.npms_score,
        "latest_release": row.package_meta.as_ref().and_then(|p| p.latest_release_number.clone()),
        "url": row
            .repo_meta
            .as_ref()
            .and_then(|m| m.html_url.clone().or_else(|| m.repository_url.clone()))
            .or_else(|| row.repo.as_ref().map(|(host, path)| format!("https://{host}/{path}")))
            .or_else(|| row.npm_url.clone()),
        "sources": row.sources,
    });
    match name_match {
        NameMatch::Exact => out["name_match"] = json!("exact"),
        NameMatch::Scoped => out["name_match"] = json!("scoped"),
        NameMatch::None => {}
    }
    if !row.other_packages.is_empty() {
        out["other_packages"] = json!(row.other_packages);
    }
    out
}
