//! `oss_search_repos` over live backends. Candidates come from two sources:
//! npms.io (npm packages) and GitHub repository search (any language). npm
//! candidates are enriched via ecosyste.ms (dependents, stars, staleness), all
//! candidates of one repository become one row, and everything is scored by
//! oss-rank's `Ranker` with the per-signal contribution map on every row.
//!
//! The score has two parts. One is the ranker's signals: dependents, stars
//! and forks, maintenance, license (see [`signal_weights`]). GitHub-only
//! candidates have no registry data, so their `dependents` is 0. The other is
//! the order the sources answered in, mostly GitHub's (see [`order_score`]):
//! they read the README and topics, which no signal here does.
//!
//! One call may carry several wordings of a need. Each is searched, and a
//! project that several of them find gets a share from each. A wording a
//! source did not answer is named in the answer.
//!
//! Beside all this goes at most one extra look-up, for a project the search
//! means but does not bring up (see [`crate::known_project`]).
//!
//! Exact names (fitness order only) come before that score, see [`NameMatch`].
//!
//! When every source answered and nothing matched, up to three shorter
//! searches follow (see [`crate::shorter_search`]); the answer then names the
//! words it used. A failed source never triggers a retry: it marks the answer
//! as incomplete instead. One deadline covers the whole call.

use std::collections::{BTreeMap, HashMap, HashSet};

use oss_core::shorten;
use oss_core::{BackendState, BackendStatus};
use oss_core::EngineOutput;
use oss_core::FewerWords;
use oss_core::ToolError;
use oss_core::{SearchReposParams, SortMode};
use oss_facade::{
    BackendClient, EcosystemsPackageMeta, EcosystemsRepoMeta, Filters, GitHubRepoHit, Registry, Hit,
    RepoSearchFilters, RepoSort, LEFT_OUT,
};
use oss_rank::{Candidate, CandidateSource, RankResult, RankerConfig, RepoSignals};
use serde_json::{json, Value};
use tokio::time::{timeout_at, Instant};

use crate::known_project::{self, LookUp};
use crate::package_search::{self, registry_of_language, same_name, Package};
use crate::direction::{Direction, Way};
use crate::shorter_search::{is_deliberate, shorter_searches, Step, MAX_SHORTER};
use crate::status;
use crate::util::{
    activity, days_since, is_forge_page, is_known_forge, license_class, repo_from_link, star_tier,
};
use crate::Inner;

/// ecosyste.ms registry slug for npm (the live registry name).
const NPM_REGISTRY: &str = "npmjs.org";
/// Cap on ecosyste.ms enrichment candidates per search (2 lookups each),
/// staying far below the 5000/hour budget.
const MAX_ENRICHED: usize = 12;
/// Cap on npm packages one call ranks, over all wordings.
const MAX_NPM_ROWS: usize = 25;
/// GitHub answers 422 to a longer search; see `fits_github` for what counts.
const GITHUB_MAX_CHARS: usize = 256;

/// How a row's name relates to the search as typed (never to a shortened one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NameMatch {
    /// The search is the repo name, `owner/name` (or `owner name`), or the full
    /// package name.
    Exact,
    /// The search is a scoped package's name without its scope.
    Scoped,
    /// The words of the search, written as one name: "react diff viewer" and
    /// `react-diff-viewer`. Counts only for a project people use, see
    /// [`is_used`].
    Words,
    None,
}

/// What the sources' own order counts for in a score that adds up to 1. The
/// rest is [`signal_weights`]. Tuned on recorded answers; nearby values rank
/// the same projects first.
const GITHUB_ORDER: f64 = 0.3;
const NPMS_ORDER: f64 = 0.1;
/// How much a registry package's fit with the search counts for, within the
/// share of the two above.
const PACKAGE_ORDER: f64 = 0.3;

/// The place (from 0) that is worth half of the first place.
const HALF_WAY: f64 = 5.0;

/// The ranker's weights for a live search. Centrality, awesome lists and
/// Hacker News have no live source, so they get no weight instead of taking
/// points nobody can earn.
pub(crate) fn signal_weights() -> RankerConfig {
    RankerConfig {
        weight_centrality: 0.0,
        weight_awesome_list: 0.0,
        weight_hn_mentions: 0.0,
        weight_dependents: 0.17,
        weight_popularity: 0.22,
        weight_maintenance: 0.13,
        weight_quality: 0.08,
        ..Default::default()
    }
}

/// One place in one source's answer to one wording, both counted from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Place {
    wording: usize,
    at: usize,
}

/// How high a source put a project, from 0 (not at all) to 1 (first for every
/// wording). Each wording adds its share, so a project several wordings agree
/// on beats one that only a single wording put just as high. `asked` counts
/// the wordings this source answered.
fn order_score(places: &[Place], asked: usize) -> f64 {
    let mut best: BTreeMap<usize, usize> = BTreeMap::new();
    for p in places {
        let at = best.entry(p.wording).or_insert(p.at);
        *at = p.at.min(*at);
    }
    // Folded from 0.0: an empty `sum` is -0.0, and that would show.
    let sum = best.values().fold(0.0, |sum, &at| sum + HALF_WAY / (HALF_WAY + at as f64));
    // The README search may add a wording that the source did not answer.
    (sum / asked.max(1) as f64).min(1.0)
}

struct CandidateRow {
    /// Package name; `None` for GitHub-only candidates.
    package: Option<String>,
    /// The registry of `package`; `None` is npm.
    registry: Option<Registry>,
    /// Further packages published from the same repository.
    other_packages: Vec<(Option<Registry>, String)>,
    /// How well the package fits by [`package_search`]; 0 for npm packages.
    package_fit: f64,
    /// The same over all wordings, see [`Package::fit_to_all`].
    package_fit_to_all: f64,
    /// The share of the searched words the package has; 0 for npm packages.
    package_words: f64,
    /// The searches of the call whose words a package registry found it by.
    package_wordings: Vec<usize>,
    /// Named exactly like the search, in the language that was asked for.
    asked_by_name: bool,
    /// The search is its owner and its name, see [`known_project`].
    at_the_address: bool,
    description: Option<String>,
    /// The package's page on its registry.
    package_url: Option<String>,
    /// The page the package calls its project, when that is no known repository.
    project_page: Option<String>,
    npm_license: Option<String>,
    npms_score: Option<f64>,
    package_meta: Option<EcosystemsPackageMeta>,
    repo_meta: Option<EcosystemsRepoMeta>,
    /// `(host, owner/name)` of the repository, if any source knows it.
    repo: Option<(String, String)>,
    sources: Vec<&'static str>,
    /// Where npms.io and GitHub put it in their own answers.
    npms_places: Vec<Place>,
    github_places: Vec<Place>,
    rank: Option<RankResult>,
    /// Past the lookup cap: nobody asked for its dependents and stars.
    skipped: bool,
    /// The package lookup failed, so its dependents are unknown, not zero.
    package_unknown: bool,
}

/// GitHub language qualifier for the aliases this tool accepts.
fn github_language(lang: &str) -> String {
    match lang.trim().to_ascii_lowercase().as_str() {
        "js" | "node" | "nodejs" | "npm" => "JavaScript".to_string(),
        "ts" => "TypeScript".to_string(),
        "py" | "python3" | "pypi" | "pip" => "Python".to_string(),
        "rs" | "crate" | "crates" | "crates.io" | "cargo" => "Rust".to_string(),
        "cs" | "csharp" | ".net" | "dotnet" | "nuget" => "C#".to_string(),
        "fsharp" => "F#".to_string(),
        "vb" | "vb.net" | "visual basic" => "Visual Basic .NET".to_string(),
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
/// npm holds nothing for a language that has a registry of its own.
fn asks_npm(inner: &Inner, params: &SearchReposParams) -> bool {
    inner.registries.is_none()
        || params.language.as_deref().and_then(registry_of_language).is_none()
}

/// Languages whose packages are on npm.
fn is_npm_language(language: &str) -> bool {
    let npm = ["javascript", "js", "typescript", "ts", "node", "nodejs", "npm"];
    npm.contains(&github_language(language).to_ascii_lowercase().as_str())
}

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
        None if is_words_as_name(&package, wanted) => NameMatch::Words,
        _ => NameMatch::None,
    }
}

/// Is `name` the words of the search put together, with or without signs
/// between them? A single word is compared as it is, never like this.
fn is_words_as_name(name: &str, wanted: &str) -> bool {
    let joined = |text: &str| -> String {
        text.chars().filter(|c| !c.is_whitespace() && !"-_.".contains(*c)).flat_map(char::to_lowercase).collect()
    };
    wanted.split_whitespace().nth(1).is_some() && !name.is_empty() && joined(name) == joined(wanted)
}

/// Used and alive: at least 100 packages depend on it, or the repo has the
/// name and 500 stars (a big repo's stars say nothing about one package in
/// it). It is not archived, and it had a push within two years or has 1000 stars.
/// Several words are more often a need than a name, so a small project that
/// took them as its name does not lead.
fn is_used(row: &CandidateRow, wanted: &str) -> bool {
    let dependents = row.package_meta.as_ref().and_then(|p| p.dependent_packages_count).unwrap_or(0);
    let repo = row.repo_meta.as_ref();
    let stars = repo.and_then(|m| m.stargazers_count).unwrap_or(0);
    let days = repo.and_then(|m| m.pushed_at.as_deref()).and_then(days_since);
    let repo_has_the_name =
        row.repo.as_ref().is_some_and(|(_, full)| is_words_as_name(full.rsplit('/').next().unwrap_or(""), wanted));
    (dependents >= 100 || (repo_has_the_name && stars >= 500))
        && repo.and_then(|m| m.archived) != Some(true)
        && (stars >= 1000 || days.is_none_or(|d| d <= 730))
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
    // Often used without being a dependency: tools, and most of NuGet.
    if row.package_fit > 0.65 {
        return false;
    }
    let Some(repo) = &row.repo_meta else {
        return row.registry.is_some() && dependents == 0;
    };
    let stars_under = |n: u64| repo.stargazers_count.is_some_and(|s| s < n);
    let days = repo.pushed_at.as_deref().and_then(days_since);
    repo.archived == Some(true)
        || (days.is_some_and(|d| d > 730) && stars_under(1000))
        || (dependents == 0 && stars_under(10))
}

/// Named like the search, but not allowed to win on that name. A source that
/// puts it high does so for the same name, so its place says nothing either.
fn is_refused_namesake(row: &CandidateRow, wanted: &str) -> bool {
    name_match(row, wanted) == NameMatch::None && bare_name_match(row, wanted) < NameMatch::Words
}

/// What to look up first: packages named like the search, then one package of
/// each repository named like it.
fn lookup_keys<'a>(hits: impl Iterator<Item = &'a Hit>, wanted: &str) -> Vec<(NameMatch, bool)> {
    let mut seen = HashSet::new();
    hits.map(|hit| {
        let named = repo_of(None, None, Some(hit)).is_some_and(|repo| {
            let full = repo.1.to_lowercase();
            let name = full.rsplit('/').next().unwrap_or("");
            (full == wanted || name == wanted || is_words_as_name(name, wanted)) && seen.insert(repo_key(&repo))
        });
        (package_match(hit.repo.as_deref().unwrap_or(""), wanted), !named)
    })
    .collect()
}

/// [`package_match`], with the names each registry takes for the same.
fn package_match_in(registry: Option<Registry>, package: &str, wanted: &str) -> NameMatch {
    match registry {
        Some(registry) if same_name(registry, package, wanted) => NameMatch::Exact,
        Some(_) if is_words_as_name(package, wanted) => NameMatch::Words,
        Some(_) => NameMatch::None,
        None => package_match(package, wanted),
    }
}

/// How much the package's name speaks for showing it for its repo. One named
/// like the words does not take the place of one that more people use.
fn lead_match(row: &CandidateRow, wanted: &str) -> NameMatch {
    match package_match_in(row.registry, row.package.as_deref().unwrap_or(""), wanted) {
        NameMatch::Words => NameMatch::None,
        other => other,
    }
}

fn bare_name_match(row: &CandidateRow, wanted: &str) -> NameMatch {
    let mut best = NameMatch::None;
    let lead_words = package_match_in(row.registry, row.package.as_deref().unwrap_or(""), wanted);
    let lead = row.package.iter().map(|name| (row.registry, name));
    for (registry, name) in lead.chain(row.other_packages.iter().map(|(r, name)| (*r, name))) {
        best = best.min(package_match_in(registry, name, wanted));
    }
    // The dependents are those of the package shown.
    if best == NameMatch::Words && lead_words != NameMatch::Words {
        best = NameMatch::None;
    }
    // On an unknown host the link may be any web page, not a repository.
    let is_repo = |host: &str| is_known_forge(host) || row.repo_meta.is_some();
    if let Some((_, full)) = row.repo.as_ref().filter(|(host, _)| is_repo(host)) {
        let full = full.to_lowercase();
        let name = full.rsplit('/').next().unwrap_or("");
        if full == wanted || name == wanted {
            best = NameMatch::Exact;
        } else if is_words_as_name(name, wanted) {
            best = best.min(NameMatch::Words);
        }
    }
    best
}

fn name_match(row: &CandidateRow, wanted: &str) -> NameMatch {
    if row.at_the_address {
        return NameMatch::Exact;
    }
    let best = bare_name_match(row, wanted);
    if best == NameMatch::Words {
        return if is_used(row, wanted) { best } else { NameMatch::None };
    }
    // Owner or scope spelled out: there is only one such project, dead or not.
    let spelled_out = best == NameMatch::Exact && (wanted.contains('/') || row.asked_by_name);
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
    ) + &params.wordings.iter().map(|w| format!("\n{w}")).collect::<String>();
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
    steps: &[Step],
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
                "pass the next_cursor value unmodified, together with the same query, wordings and filters it came from"
                    .into(),
        });
    };
    let offset = oss_core::cursor_offset(&plain, input)?;
    Ok((usize::try_from(offset).unwrap_or(usize::MAX), step))
}

/// One search over all sources, ranked and filtered.
struct Found {
    rows: Vec<CandidateRow>,
    asked: Asked,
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

pub(crate) fn quoted(words: &[String]) -> String {
    words.iter().map(|w| format!("`{w}`")).collect::<Vec<_>>().join(", ")
}

/// What the search of the repositories gave: rows, and whether it failed
/// somewhere. `who` was asked.
struct Repositories {
    who: &'static str,
    found: bool,
    partial: bool,
}

/// Say what was searched when the answer is not for the search as typed.
fn fewer_words(sent: &[String], from: &Repositories, too_long: bool, with_packages: bool) -> FewerWords {
    let who = from.who;
    let why = if too_long {
        "The search is longer than GitHub accepts, so it was not sent whole.".to_string()
    } else if with_packages {
        format!("{who} had nothing for all the words.")
    } else {
        "Nothing matched all the words.".to_string()
    };
    let last = sent.last().cloned().unwrap_or_default();
    let some_or_all = "Rows from package registries match some or all of the words";
    let (used, note) = if from.found {
        let note = if with_packages {
            format!("{why} {some_or_all}; rows from {who} are looser matches, found with only: `{last}`.")
        } else {
            format!("{why} These are looser matches, found with only: `{last}`.")
        };
        (Some(last), note)
    } else if from.partial {
        let mut note = format!("{why} The shorter search `{last}` did not get a full answer.");
        if sent.len() > 1 {
            note += &format!(" These found nothing: {}.", quoted(&sent[..sent.len() - 1]));
        }
        (None, note)
    } else if with_packages {
        (None, format!("{why} {some_or_all}. These shorter searches found nothing at {who}: {}.", quoted(sent)))
    } else {
        (None, format!("{why} These shorter searches found nothing: {}.", quoted(sent)))
    };
    FewerWords { used, tried: sent.to_vec(), note }
}

pub(crate) async fn run(inner: &Inner, params: &SearchReposParams) -> Result<EngineOutput, ToolError> {
    let input = serde_json::to_value(params).unwrap_or(Value::Null);
    let as_typed = wordings(params);
    let mut asked = as_typed.clone();
    let mut steps = shorter_steps(params, asked.len() == 1 || fits_github(&asked[0]));
    // A query GitHub would reject is replaced by its first shorter form that
    // fits: next to the other wordings, or alone as the first step.
    let fitting = steps.iter().position(|s| fits_github(&s.words)).filter(|_| !fits_github(&asked[0]));
    let too_long = fitting.is_some();
    let mut replaced: Option<String> = None;
    if let Some(at) = fitting.filter(|_| asked.len() > 1) {
        asked[0] = steps.remove(at).words;
        steps.drain(..at);
        let short = asked[0].clone();
        let mut at = 0;
        asked.retain(|w| {
            at += 1;
            at == 1 || !same_words(w, &short)
        });
        replaced = Some(short);
    }
    // A wording that is searched anyway need not be searched again.
    steps.retain(|s| !asked.iter().any(|w| same_words(&s.words, w)));
    // Every wording and every shorter search is one GitHub search; together
    // they stay within what one call may cost.
    steps.truncate((1 + MAX_SHORTER).saturating_sub(asked.len()));
    let (offset, first) = parse_cursor(params, &steps, &input)?;
    let deadline = Instant::now() + inner.repo_search_deadline;

    // Step 0 is the search as typed; a cursor stays on the step it came from.
    let first = match fitting {
        Some(at) if first == 0 && replaced.is_none() => 1 + at,
        _ => first,
    };
    let mut step = first;
    let mut lookups = Lookups::default();
    let repositories = async {
        let mut earlier: Vec<BackendStatus> = Vec::new();
        loop {
            let mut found = if step == 0 {
                search_once(inner, params, &asked, None, deadline, &mut lookups).await
            } else {
                let Step { words, language } = &steps[step - 1];
                search_once(inner, params, std::slice::from_ref(words), *language, deadline, &mut lookups).await
            };
            let answered_nothing = found.rows.is_empty() && !found.partial;
            // A step limited to a language does not ask npm; one before did.
            earlier.retain(|e| !found.statuses.iter().any(|s| s.backend == e.backend));
            found.statuses.append(&mut earlier);
            if !answered_nothing || params.cursor.is_some() || step == steps.len() {
                break found;
            }
            earlier = found.statuses;
            step += 1;
        }
    };
    // The registries shorten the search their own way, so they are asked once,
    // beside the loop: neither waits for the other or changes what it does.
    let (mut found, packages, looked_up) = tokio::join!(
        repositories,
        package_search::search(
            inner.registries.as_ref(),
            &inner.ecosystems,
            &as_typed,
            params.language.as_deref(),
            deadline,
        ),
        look_up(inner, params, deadline),
    );
    let from = Repositories {
        who: if asks_npm(inner, params) && steps.iter().all(|s| s.language.is_none()) { "GitHub and npm" } else { "GitHub" },
        found: !found.rows.is_empty(),
        partial: found.partial,
    };
    add_packages(inner, params, &mut found, packages);
    let extra = add_looked_up(inner, params, &mut found, looked_up);
    let with_packages = found.rows.iter().any(|r| r.registry.is_some());

    let fewer_words = match (&replaced, step) {
        (None, 0) => None,
        (Some(short), 0) => Some(FewerWords {
            used: found.rows.iter().any(found_by_query).then(|| short.clone()),
            tried: vec![short.clone()],
            note: format!(
                "The query is longer than GitHub accepts, so `{short}` was searched in its place, next to the other wordings."
            ),
        }),
        _ => {
            // A later page sends only the search it belongs to.
            let mut sent: Vec<String> = replaced.into_iter().filter(|_| first == 0).collect();
            sent.extend(steps[first.max(1) - 1..step].iter().map(Step::to_string));
            let mut fewer = fewer_words(&sent, &from, too_long, with_packages);
            for name in extra {
                fewer.note += &format!(" `{name}` is not one of those: the search as typed names it.");
            }
            Some(fewer)
        }
    };

    // Page over the final ordered list.
    let total = found.rows.len();
    let start = offset.min(total);
    let end = start.saturating_add(params.limit as usize).min(total);
    let wanted = wanted_name(params);
    let page: Vec<Value> = found.rows[start..end]
        .iter()
        .map(|r| row_json(r, name_match(r, &wanted), if step == 0 { asked.len() } else { 1 }))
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
        ..EngineOutput::default()
    })
}

/// Found by the query itself, not only by the other wordings.
fn found_by_query(row: &CandidateRow) -> bool {
    row.npms_places.iter().chain(&row.github_places).any(|p| p.wording == 0)
}

fn same_words(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Merge what the package registries found into the rows of GitHub and npm.
fn add_packages(
    inner: &Inner,
    params: &SearchReposParams,
    found: &mut Found,
    packages: package_search::Found,
) {
    let mut statuses = packages.statuses;
    if params.topic.is_some() {
        for status in &mut statuses {
            add_note(status, "topic filter is not supported here; applied to GitHub results only");
        }
    }
    found.statuses.extend(statuses);
    found.partial |= packages.partial;
    if packages.name_unknown {
        // The package that would show a project is alive may be the missing one.
        for row in found.rows.iter_mut().filter(|r| r.package.is_none()) {
            row.package_unknown = true;
        }
    }
    let wanted = wanted_name(params);
    if packages.packages.is_empty() {
        if packages.name_unknown {
            rank_and_filter(inner, params, &wanted, found.asked, &mut found.rows);
        }
        return;
    }
    let mut rows = std::mem::take(&mut found.rows);
    for package in packages.packages {
        let mut row = package_row(package);
        row.asked_by_name =
            params.language.is_some() && lead_match(&row, &wanted) == NameMatch::Exact;
        rows.push(row);
    }
    found.rows = one_row_per_repo(rows, &wanted);
    if params.min_stars.is_some_and(|min| min > 0) {
        for registry in Registry::ALL {
            let unknown = |r: &&CandidateRow| {
                r.registry == Some(registry)
                    && r.repo_meta.as_ref().is_none_or(|m| m.stargazers_count.is_none())
            };
            let count = found.rows.iter().filter(unknown).count();
            let status = found.statuses.iter_mut().find(|s| s.backend == registry.label());
            if let Some(status) = status.filter(|_| count > 0) {
                let packages = if count == 1 { "package" } else { "packages" };
                add_note(status, &format!("min_stars left out {count} {packages} whose stars are unknown"));
            }
        }
    }
    rank_and_filter(inner, params, &wanted, found.asked, &mut found.rows);
}

/// How long the extra look-up may take: the call does not wait longer for it.
const LOOK_UP_TIME: std::time::Duration = std::time::Duration::from_secs(4);

/// What the extra look-up gave. It is asked beside the searches, so its rows
/// never stop the shorter searches and its failure never costs a row.
#[derive(Default)]
struct LookedUp {
    /// The project at the address the search names.
    address: Option<EcosystemsRepoMeta>,
    /// Projects the search calls by their name, see [`known_project::is_meant`].
    meant: Vec<GitHubRepoHit>,
    /// The source and what went wrong there.
    trouble: Option<(&'static str, String)>,
    /// Not asked, to keep GitHub searches for the calls that need them.
    left_out: bool,
}

async fn look_up(inner: &Inner, params: &SearchReposParams, deadline: Instant) -> LookedUp {
    let mut found = LookedUp::default();
    let until = deadline.min(Instant::now() + LOOK_UP_TIME);
    let too_slow = || format!("no answer within {} s", LOOK_UP_TIME.as_secs());
    match known_project::look_up_for(&params.query) {
        // ecosyste.ms does not know its topics the way GitHub filters them.
        Some(LookUp::Address(name)) if params.topic.is_none() => {
            let url = format!("https://github.com/{name}");
            let failed = match timeout_at(until, inner.ecosystems.repository_lookup_once(&url)).await {
                Ok(Ok(meta)) => {
                    found.address = meta.filter(|m| m.full_name.is_some());
                    return found;
                }
                Ok(Err(e)) => e.to_string(),
                Err(_) => too_slow(),
            };
            found.trouble = Some(("ecosyste.ms", format!("look-up of {name} failed: {failed}")));
        }
        Some(LookUp::Readme(text)) if params.sort == SortMode::Fitness && fits_github(&params.query) => {
            let filters = RepoSearchFilters {
                language: params.language.as_deref().map(github_language),
                min_stars: params.min_stars,
                topic: params.topic.clone(),
                sort: RepoSort::BestMatch,
                limit: Some(LOOK_UP_ROWS as u32),
                permit_by: None,
                leave: Some(1 + MAX_SHORTER),
            };
            let failed = match timeout_at(until, inner.github.search_repos(&github_text(&text), &filters)).await {
                Ok(Ok(r)) => match r.status {
                    oss_facade::Status::Unavailable { reason } if reason == LEFT_OUT => {
                        found.left_out = true;
                        return found;
                    }
                    oss_facade::Status::Unavailable { reason } => reason,
                    status => {
                        found.meant = r.hits;
                        found.meant.truncate(LOOK_UP_ROWS);
                        found.meant.retain(|hit| known_project::is_meant(hit, &params.query));
                        match status {
                            oss_facade::Status::Degraded { reason } => reason,
                            _ => return found,
                        }
                    }
                },
                Ok(Err(e)) => e.to_string(),
                Err(_) => too_slow(),
            };
            found.trouble = Some(("github", format!("search of the READMEs gave no full answer: {failed}")));
        }
        _ => {}
    }
    found
}

/// Rows of the README search that are looked at. A project its README is about
/// comes first or second there; those further down only have the words.
const LOOK_UP_ROWS: usize = 3;

/// Is it written in the language that was asked for? The look-up was not told
/// of it. npm packages are written in either of two.
fn is_written_in(meta: &EcosystemsRepoMeta, asked: &str) -> bool {
    let written_in = meta.language.as_deref().unwrap_or("");
    if is_npm_language(asked) {
        return is_npm_language(written_in);
    }
    written_in.eq_ignore_ascii_case(&github_language(asked))
}

/// Add what the look-up found to the rows of the searches. Returns the names
/// of the projects it found.
fn add_looked_up(inner: &Inner, params: &SearchReposParams, found: &mut Found, looked_up: LookedUp) -> Vec<String> {
    if let Some((backend, why)) = looked_up.trouble {
        found.partial = true;
        match found.statuses.iter_mut().find(|s| s.backend == backend) {
            Some(status) => {
                if status.status == BackendState::Ok {
                    status.status = BackendState::Degraded;
                }
                add_note(status, &why);
            }
            None => found.statuses.push(status::degraded(backend, why)),
        }
    }
    if let Some(status) = found.statuses.iter_mut().find(|s| looked_up.left_out && s.backend == "github") {
        add_note(status, "READMEs were not searched, to keep GitHub searches for later calls");
        // The page before may have had a row from there, and all moved up by one.
        found.partial |= params.cursor.is_some();
    }
    if looked_up.address.is_none() && looked_up.meant.is_empty() {
        return Vec::new();
    }
    let wanted = wanted_name(params);
    let mut names = Vec::new();
    // The README search puts a project it is about first, wherever the search
    // itself had it.
    for hit in looked_up.meant {
        let first = Place { wording: 0, at: 0 };
        let row = row_for(&mut found.rows, ("github.com".to_string(), hit.full_name.clone()), "github");
        row.repo_meta = Some(merge_github(row.repo_meta.take(), &hit));
        row.description = row.description.take().or(hit.description);
        row.github_places.push(first);
        names.push(hit.full_name);
    }
    if let Some(meta) = looked_up.address {
        let repo = repo_of(None, Some(&meta), None).unwrap_or_default();
        let key = repo_key(&repo);
        let is_it = |r: &CandidateRow| r.repo.as_ref().map(repo_key).as_ref() == Some(&key);
        // A registry may have it under this language, whatever it is written in.
        let fits = params.language.as_deref().is_none_or(|l| is_written_in(&meta, l)) || found.rows.iter().any(is_it);
        if fits {
            let namesakes = found.rows.iter().filter(|r| !is_it(r) && bare_name_match(r, &wanted) != NameMatch::None);
            let known = |r: &CandidateRow| {
                let dependents = r.package_meta.as_ref().and_then(|p| p.dependent_packages_count);
                (r.repo_meta.as_ref().and_then(|m| m.stargazers_count), dependents.unwrap_or(0))
            };
            let leads = known_project::address_leads(&meta, namesakes.map(known));
            names.extend(meta.full_name.clone());
            let row = row_for(&mut found.rows, repo, "ecosyste.ms");
            row.description = row.description.take().or_else(|| meta.description.clone());
            row.repo_meta.get_or_insert(meta);
            // Two plain words do not spell out an owner the way `owner/name` does.
            row.at_the_address = leads && !is_dead_namesake(row);
        }
    }
    rank_and_filter(inner, params, &wanted, found.asked, &mut found.rows);
    // A filter may have taken one out again.
    names.retain(|n| found.rows.iter().any(|r| r.repo.as_ref().is_some_and(|(_, full)| full.eq_ignore_ascii_case(n))));
    names
}

/// The row of this repository, a new one if there is none.
fn row_for<'a>(rows: &'a mut Vec<CandidateRow>, repo: (String, String), source: &'static str) -> &'a mut CandidateRow {
    let key = repo_key(&repo);
    let at = rows.iter().position(|r| r.repo.as_ref().is_some_and(|r| repo_key(r) == key)).unwrap_or_else(|| {
        rows.push(CandidateRow {
            package: None,
            registry: None,
            other_packages: Vec::new(),
            package_fit: 0.0,
            package_fit_to_all: 0.0,
            package_words: 0.0,
            package_wordings: Vec::new(),
            asked_by_name: false,
            at_the_address: false,
            description: None,
            package_url: None,
            project_page: None,
            npm_license: None,
            npms_score: None,
            package_meta: None,
            repo_meta: None,
            repo: Some(repo),
            sources: Vec::new(),
            npms_places: Vec::new(),
            github_places: Vec::new(),
            rank: None,
            skipped: false,
            package_unknown: false,
        });
        rows.len() - 1
    });
    let row = &mut rows[at];
    if !row.sources.contains(&source) {
        row.sources.push(source);
    }
    row
}

fn package_row(package: Package) -> CandidateRow {
    let Package { hit, meta, unknown, fit, fit_to_all, words, wordings, .. } = package;
    let mut sources = vec![hit.registry.label()];
    if meta.is_some() || hit.registry == Registry::Pypi {
        sources.push("ecosyste.ms");
    }
    let mut meta = meta.unwrap_or_else(|| EcosystemsPackageMeta {
        latest_release_number: hit.latest_version.clone(),
        ..EcosystemsPackageMeta::default()
    });
    meta.dependent_packages_count = meta.dependent_packages_count.or(hit.dependents);
    let known = |repo: &EcosystemsRepoMeta| repo.full_name.is_some() || repo.html_url.is_some();
    let repo_meta = meta.repo_metadata.take().filter(known).map(|mut repo| {
        // There it is the address of an API, not of the repository.
        repo.repository_url = repo.html_url.clone();
        repo
    });
    // NuGet's link may be any web page, and two projects can share one.
    let links = [meta.repository_url.as_deref(), hit.repository.as_deref()];
    let full_name = repo_meta.as_ref().and_then(|m| m.full_name.as_deref());
    let same_path = |path: &str| full_name.is_some_and(|name| name.eq_ignore_ascii_case(path));
    let repo = match repo_meta.as_ref().and_then(|m| m.html_url.as_deref()) {
        Some(link) => repo_from_link(link)
            .filter(|(host, path)| same_path(path) || (is_known_forge(host) && !is_forge_page(host, path))),
        // Without its address a name alone does not say on which forge it is.
        None => links.into_iter().flatten().filter_map(repo_from_link).find(|(host, path)| {
            is_known_forge(host) && !is_forge_page(host, path) && (full_name.is_none() || same_path(path))
        }),
    };
    let project_page = links
        .into_iter()
        .flatten()
        .find(|link| link.starts_with("http") && repo_from_link(link).is_some())
        .filter(|_| repo.is_none())
        .map(str::to_string);
    CandidateRow {
        package: Some(hit.name),
        registry: Some(hit.registry),
        other_packages: Vec::new(),
        package_fit: fit,
        package_fit_to_all: fit_to_all,
        package_words: words,
        package_wordings: wordings,
        asked_by_name: false,
        at_the_address: false,
        description: hit.description,
        package_url: Some(hit.url),
        project_page,
        npm_license: None,
        npms_score: None,
        package_unknown: unknown && meta.dependent_packages_count.unwrap_or(0) == 0,
        package_meta: Some(meta),
        repo_meta,
        repo,
        sources,
        npms_places: Vec::new(),
        github_places: Vec::new(),
        rank: None,
        skipped: false,
    }
}

/// The query and the other wordings, each once.
fn wordings(params: &SearchReposParams) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for text in std::iter::once(&params.query).chain(&params.wordings) {
        if !all.iter().any(|t| same_words(t, text)) {
            all.push(text.clone());
        }
    }
    all
}

/// The name a project must have to count as asked for by name. Only the query
/// can be one: the other wordings describe a need, and a project that happens
/// to be called `queue` is not the answer to that.
fn wanted_name(params: &SearchReposParams) -> String {
    params.query.trim().to_lowercase()
}

/// One source's answer to one wording.
struct Answer<H> {
    hits: Vec<H>,
    has_more: bool,
    /// What went wrong. With `down` nothing was searched at all.
    trouble: Option<String>,
    down: bool,
    notes: Vec<String>,
}

impl<H> Answer<H> {
    fn down(reason: String) -> Self {
        Answer { hits: Vec::new(), has_more: false, trouble: Some(reason), down: true, notes: Vec::new() }
    }

    fn new(status: oss_facade::Status, hits: Vec<H>, has_more: bool, notes: Vec<String>) -> Self {
        let trouble = match status {
            oss_facade::Status::Unavailable { reason } => return Self::down(reason),
            // Only for a request with its own time limit; these have none.
            oss_facade::Status::TooSlow { .. } => return Self::down("too slow".to_string()),
            oss_facade::Status::Degraded { reason } => Some(reason),
            oss_facade::Status::Ok => None,
        };
        Answer { hits, has_more, trouble, down: false, notes }
    }
}

/// How long after its start a call still waits for our own limit of GitHub
/// searches a minute. A permit can take a minute to come back, and the lookups
/// need the time.
const PERMIT_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

const TOO_LONG: &str = "not asked: the search is longer than it accepts, use fewer words";

/// One status for a source over all wordings; it names the wordings that were
/// not searched, so the caller knows whose agreement is missing.
fn source_status<H>(
    backend: &str,
    words: &[String],
    answers: &[Answer<H>],
    fine: Option<String>,
) -> BackendStatus {
    let Some(why) = answers.iter().find_map(|a| a.trouble.clone()) else {
        return match fine {
            Some(detail) => status::ok_with(backend, detail),
            None => status::ok(backend),
        };
    };
    // One part per reason, wordings that were not searched first.
    let mut parts: Vec<(bool, &str, Vec<String>)> = Vec::new();
    for down in [true, false] {
        for (word, answer) in words.iter().zip(answers).filter(|(_, a)| a.down == down) {
            let Some(reason) = answer.trouble.as_deref() else { continue };
            let name = shorten(word, 19);
            match parts.iter_mut().find(|p| p.0 == down && p.1 == reason) {
                Some(part) => part.2.push(name),
                None => parts.push((down, reason, vec![name])),
            }
        }
    }
    let all_down = answers.iter().all(|a| a.down);
    let text = if answers.len() == 1 || (all_down && parts.len() == 1) {
        why
    } else {
        // Names and reasons are cut one by one, so that every wording is named
        // and every reason shows. All parts together take at most about 330
        // characters: four names 112, and around each reason 24.
        let room = 218 / parts.len() - 24;
        let part = |(down, reason, names): &(bool, &str, Vec<String>)| {
            let label = if *down { "not searched" } else { "cut short" };
            format!("{label}: {} ({})", quoted(names), shorten(reason, room))
        };
        parts.iter().map(part).collect::<Vec<_>>().join("; ")
    };
    if all_down {
        status::unavailable(backend, text)
    } else {
        status::degraded(backend, text)
    }
}

/// All hits of a source, each project once, with its places. The one with
/// the best places over all wordings comes first.
fn merge_answers<H: Clone>(
    answers: &[Answer<H>],
    key: impl Fn(&H) -> String,
) -> Vec<(H, Vec<Place>)> {
    let mut merged: Vec<(H, Vec<Place>)> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (wording, answer) in answers.iter().enumerate() {
        for (at, hit) in answer.hits.iter().enumerate() {
            let i = *seen.entry(key(hit)).or_insert_with(|| {
                merged.push((hit.clone(), Vec::new()));
                merged.len() - 1
            });
            merged[i].1.push(Place { wording, at });
        }
    }
    merged.sort_by(|a, b| order_score(&b.1, 1).total_cmp(&order_score(&a.1, 1)));
    merged
}

/// The shorter searches of a call. A language in the query limits them, unless
/// the caller asked for another one.
fn shorter_steps(params: &SearchReposParams, with_language: bool) -> Vec<Step> {
    let steps = shorter_searches(&params.query, with_language);
    let given = params.language.as_deref().map(github_language);
    let conflicts = |step: &Step| given.as_deref().zip(step.language).is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b));
    if steps.iter().any(conflicts) {
        return shorter_searches(&params.query, false);
    }
    // The same language given twice is sent once, as the given one.
    let given = given.is_some();
    steps.into_iter().map(|s| Step { language: s.language.filter(|_| !given), ..s }).collect()
}

/// Does the project's own text say that it goes the other way than the search?
fn goes_the_other_way(row: &CandidateRow, direction: Option<&Direction>) -> bool {
    let Some(direction) = direction else { return false };
    let meta = row.repo_meta.as_ref();
    let mut texts: Vec<&str> = Vec::new();
    texts.extend(row.package.as_deref());
    texts.extend(row.other_packages.iter().map(|(_, name)| name.as_str()));
    texts.extend(row.description.as_deref());
    texts.extend(row.repo.as_ref().and_then(|(_, path)| path.rsplit('/').next()));
    texts.extend(meta.and_then(|m| m.description.as_deref()));
    texts.extend(meta.iter().flat_map(|m| m.topics.iter().map(String::as_str)));
    direction.way(texts) == Way::Other
}

async fn search_once(
    inner: &Inner,
    params: &SearchReposParams,
    words: &[String],
    language: Option<&str>,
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
        language: language.map(str::to_string).or_else(|| params.language.as_deref().map(github_language)),
        min_stars: params.min_stars,
        topic: params.topic.clone(),
        sort: match params.sort {
            SortMode::Fitness => RepoSort::BestMatch,
            SortMode::Stars => RepoSort::Stars,
            SortMode::Updated => RepoSort::Updated,
        },
        limit: Some(pool),
        permit_by: Some(deadline - inner.repo_search_deadline + PERMIT_WAIT),
        leave: None,
    };
    // npm has no search by language, and none of these are its own.
    let ask_npm = asks_npm(inner, params) && language.is_none();
    // Each source answers one wording after the other; the query goes first,
    // so a limit hits the other wordings before it.
    let (npms_answers, gh_answers) = tokio::join!(
        async {
            let mut answers: Vec<Answer<Hit>> = Vec::new();
            for text in words.iter().filter(|_| ask_npm) {
                let asked = inner.npms.search_code(text, &npms_filters);
                answers.push(match timeout_at(deadline, asked).await {
                    Err(_) => Answer::down(timed_out()),
                    Ok(Err(e)) => Answer::down(e.to_string()),
                    Ok(Ok(mut r)) => {
                        r.hits.retain(|h| h.repo.as_deref().is_some_and(|n| !n.is_empty()));
                        Answer::new(r.status, r.hits, r.has_more, Vec::new())
                    }
                });
            }
            answers
        },
        async {
            let mut answers: Vec<Answer<GitHubRepoHit>> = Vec::new();
            for text in words {
                if !fits_github(text) {
                    answers.push(Answer::down(TOO_LONG.to_string()));
                    continue;
                }
                let text = github_text(text);
                let asked = inner.github.search_repos(&text, &gh_filters);
                answers.push(match timeout_at(deadline, asked).await {
                    Err(_) => Answer::down(timed_out()),
                    Ok(Err(e)) => Answer::down(e.to_string()),
                    Ok(Ok(r)) => Answer::new(r.status, r.hits, r.has_more, r.warnings),
                });
            }
            answers
        },
    );

    let npms_note = if let Some(lang) = &params.language {
        Some(format!(
            "language filter `{lang}` applied from ecosyste.ms repository metadata where known"
        ))
    } else {
        params.topic.as_ref().map(|_| {
            "topic filter is not supported by npms.io search; applied to GitHub results only".to_string()
        })
    };
    let npms_status = source_status("npms.io", words, &npms_answers, npms_note);
    let npms_failed = npms_answers.iter().any(|a| a.trouble.is_some());
    // The first page of every wording is merged; what a call looks at stays
    // bounded, however many wordings it has.
    let npms_merged = merge_answers(&npms_answers, |h| h.repo.clone().unwrap_or_default());
    let npms_has_more = npms_answers.iter().any(|a| a.has_more) || npms_merged.len() > MAX_NPM_ROWS;
    // The package named like the search must survive the cut.
    let wanted = wanted_name(params);
    let keys = lookup_keys(npms_merged.iter().map(|(h, _)| h), &wanted);
    let mut keyed: Vec<_> = keys.into_iter().zip(npms_merged).collect();
    keyed.sort_by_key(|(key, _)| *key);
    let mut npms_merged: Vec<_> = keyed.into_iter().map(|(_, hit)| hit).collect();
    npms_merged.truncate(MAX_NPM_ROWS);
    let (mut npms_hits, mut npms_places): (Vec<Hit>, Vec<Vec<Place>>) = npms_merged.into_iter().unzip();

    let mut gh_notes: Vec<String> = Vec::new();
    for note in gh_answers.iter().flat_map(|a| &a.notes) {
        if !gh_notes.contains(note) {
            gh_notes.push(note.clone());
        }
    }
    let gh_note = (!gh_notes.is_empty()).then(|| gh_notes.join("; "));
    let gh_status = source_status("github", words, &gh_answers, gh_note);
    let gh_failed = gh_answers.iter().any(|a| a.trouble.is_some());
    let gh_has_more = gh_answers.iter().any(|a| a.has_more);
    let gh_hits = merge_answers(&gh_answers, |h| h.full_name.to_lowercase());
    let answered = |downs: Vec<bool>| downs.iter().filter(|down| !**down).count();
    let asked = Asked {
        npms: answered(npms_answers.iter().map(|a| a.down).collect()),
        github: answered(gh_answers.iter().map(|a| a.down).collect()),
    };

    let npms_status = note_more(npms_status, npms_has_more);
    let gh_status = note_more(gh_status, gh_has_more);

    // Lookups against ecosyste.ms: sequential, bounded, one per package and
    // one per repository. `failed` counts packages with a failed lookup.
    let (mut looked_up, mut failed, mut package_failed) = (0usize, 0usize, 0usize);
    let mut first_error: Option<String> = None;
    let Lookups { packages, repos } = lookups;

    // npms.io does not index every package. A full scoped name is specific
    // enough to ask the registry data for it directly.
    if asks_npm(inner, params)
        && is_scoped_name(&wanted)
        && !npms_hits
            .iter()
            .any(|h| h.repo.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(&wanted)))
    {
        match timeout_at(deadline, inner.ecosystems.package_metadata(NPM_REGISTRY, &wanted)).await {
            Ok(Ok(Some(meta))) => {
                npms_places.push(Vec::new());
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
    // Repositories named like it already come next, from the cut above.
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
            registry: None,
            package_fit: 0.0,
            package_fit_to_all: 0.0,
            package_words: 0.0,
            package_wordings: Vec::new(),
            asked_by_name: false,
            at_the_address: false,
            other_packages: Vec::new(),
            description: Some(hit.snippet.clone()).filter(|d| !d.is_empty()),
            package_url: hit.url.clone(),
            project_page: None,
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
            npms_places: std::mem::take(&mut npms_places[i]),
            github_places: Vec::new(),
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
    let key_of = |row: &CandidateRow| row.repo.as_ref().map(repo_key);
    let checked: HashSet<_> = rows.iter().filter(|r| !r.skipped).filter_map(key_of).collect();
    for row in rows.iter_mut().filter(|r| r.skipped) {
        // Nobody asked how many packages depend on this project.
        row.package_unknown = !key_of(row).is_some_and(|k| checked.contains(&k));
        let known = row.repo.as_ref().and_then(|r| repos.get(&repo_key(r)));
        if let Some(Ok(Some(meta))) = known {
            row.repo = repo_of(None, Some(meta), None).or(row.repo.take());
            row.repo_meta = Some(meta.clone());
        }
    }
    let why = first_error.unwrap_or_default();
    let nobody_answered = npms_answers.iter().all(|a| a.trouble.is_some())
        && gh_answers.iter().all(|a| a.trouble.is_some());
    let eco_status = if nobody_answered && gh_hits.is_empty() && looked_up == 0 {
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
    for (gh, places) in gh_hits {
        let repo = ("github.com".to_string(), gh.full_name.clone());
        let key = repo_key(&repo);
        if let Some(row) = rows
            .iter_mut()
            .find(|r| r.repo.as_ref().is_some_and(|r| repo_key(r) == key))
        {
            row.repo_meta = Some(merge_github(row.repo_meta.take(), &gh));
            if !row.sources.contains(&"github") {
                row.sources.push("github");
            }
            row.github_places.extend(places);
            continue;
        }
        rows.push(CandidateRow {
            package: None,
            registry: None,
            package_fit: 0.0,
            package_fit_to_all: 0.0,
            package_words: 0.0,
            package_wordings: Vec::new(),
            asked_by_name: false,
            at_the_address: false,
            other_packages: Vec::new(),
            description: gh.description.clone(),
            package_url: None,
            project_page: None,
            npm_license: None,
            npms_score: None,
            package_meta: None,
            repo_meta: Some(merge_github(None, &gh)),
            repo: Some(repo),
            sources: vec!["github"],
            npms_places: Vec::new(),
            github_places: places,
            rank: None,
            skipped: false,
            // Without an answer to the search itself nobody knows whether it
            // has a package of that name; the other wordings don't matter.
            package_unknown: npms_answers.first().is_some_and(|a| a.trouble.is_some()),
        });
    }

    if params.language.as_deref().is_some_and(is_npm_language) {
        for row in &mut rows {
            let name = row.package.as_deref().unwrap_or("");
            row.asked_by_name = package_match(name, &wanted) == NameMatch::Exact;
        }
    }
    rank_and_filter(inner, params, &wanted, asked, &mut rows);
    Found {
        rows,
        partial: npms_failed || gh_failed || failed > 0,
        asked,
        statuses: if ask_npm {
            vec![npms_status, gh_status, eco_status]
        } else {
            vec![gh_status]
        },
    }
}

/// Only the first page of each source is ranked; say so when there was more.
fn note_more(mut status: BackendStatus, more: bool) -> BackendStatus {
    if more {
        add_note(&mut status, "has more matches than were ranked; narrow the search to see others");
    }
    status
}

fn add_note(status: &mut BackendStatus, note: &str) {
    status.detail = Some(match status.detail.take() {
        Some(d) => format!("{d}; {note}"),
        None => note.to_string(),
    });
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
                        group[i].package.is_none(),
                        lead_match(&group[i], wanted),
                        std::cmp::Reverse(signals_for(&group[i]).dependents_count),
                    )
                })
                .unwrap_or(0);
            let mut row = group.remove(lead);
            for other in group {
                row.other_packages.extend(other.package.map(|name| (other.registry, name)));
                row.other_packages.extend(other.other_packages);
                row.npms_places.extend(other.npms_places);
                // GitHub's own numbers are fresher than a copy of them.
                if other.sources.contains(&"github") && !row.sources.contains(&"github") {
                    row.repo_meta = other.repo_meta.clone().or(row.repo_meta.take());
                }
                row.github_places.extend(other.github_places);
                row.package_fit = row.package_fit.max(other.package_fit);
                // Only npms.io's rows have none of their own; a registry package
                // does not take another one's words.
                if row.registry.is_none() {
                    row.package_fit_to_all = row.package_fit_to_all.max(other.package_fit_to_all);
                }
                row.package_wordings.extend(other.package_wordings);
                row.asked_by_name |= other.asked_by_name;
                row.description = row.description.take().or(other.description);
                for source in other.sources {
                    if !row.sources.contains(&source) {
                        row.sources.push(source);
                    }
                }
                row.package_unknown |= other.package_unknown;
                if row.repo_meta.is_none() {
                    row.repo_meta = other.repo_meta;
                }
            }
            row
        })
        .collect()
}

/// How many wordings each source answered.
#[derive(Clone, Copy)]
struct Asked {
    npms: usize,
    github: usize,
}

/// Add the sources' own order to a signal score. The contributions still sum
/// to the score, and the maintenance gate covers all of it.
fn add_source_order(rank: &mut RankResult, github: f64, npms: f64, packages: f64) {
    let c = &mut rank.contributions;
    for never_known in ["centrality", "awesome_list", "hn_mentions", "maintenance_gate"] {
        c.remove(never_known);
    }
    c.insert("github_order".into(), github);
    c.insert("npms_order".into(), npms);
    if packages > 0.0 {
        // All sources together count for no more than the first place in each.
        let left = GITHUB_ORDER + NPMS_ORDER - github - npms;
        c.insert("package_order".into(), packages.min(left));
    }
    let whole: f64 = c.values().sum();
    c.insert("maintenance_gate".into(), whole * (rank.maintenance_gate - 1.0));
    rank.score = c.values().sum();
}

fn rank_and_filter(
    inner: &Inner,
    params: &SearchReposParams,
    wanted: &str,
    asked: Asked,
    rows: &mut Vec<CandidateRow>,
) {
    // Score each row with the ranker, add the sources' order, sort by both.
    for row in rows.iter_mut() {
        let repo_url = row
            .repo_meta
            .as_ref()
            .and_then(|m| m.repository_url.clone())
            .or_else(|| row.repo.as_ref().map(|(host, path)| format!("https://{host}/{path}")))
            .unwrap_or_else(|| {
                row.package_url.clone().filter(|_| row.registry.is_some()).unwrap_or_else(|| {
                    format!(
                        "https://www.npmjs.com/package/{}",
                        row.package.clone().unwrap_or_default()
                    )
                })
            });
        let cand = Candidate::new(repo_url)
            .with_signals(signals_for(row))
            .with_source(CandidateSource::RegistrySearch);
        let mut rank = inner.ranker.score(&cand);
        // Nothing but a registry knows this row, and without a language it stands
        // beside projects that were found by the whole search. What is known about
        // the package (its use, stars, upkeep) then counts for as much as it has
        // of the words.
        let only_a_package =
            row.registry.is_some() && row.github_places.is_empty() && row.npms_places.is_empty();
        if only_a_package && params.language.is_none() {
            for part in rank.contributions.values_mut() {
                *part *= row.package_words;
            }
        }
        let known = f64::from(!is_refused_namesake(row, wanted));
        add_source_order(
            &mut rank,
            known * GITHUB_ORDER * order_score(&row.github_places, asked.github),
            known * NPMS_ORDER * order_score(&row.npms_places, asked.npms),
            known * PACKAGE_ORDER * row.package_fit_to_all,
        );
        row.rank = Some(rank);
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
        let own_registry = registry_of_language(lang);
        let lang = github_language(lang).to_ascii_lowercase();
        if !is_npm_language(&lang) {
            rows.retain(|r| {
                // A Python package may well be written in Rust.
                if r.registry.is_some() && r.registry == own_registry {
                    return true;
                }
                r.repo_meta
                    .as_ref()
                    .and_then(|m| m.language.clone())
                    .is_some_and(|l| l.to_ascii_lowercase().contains(&lang))
            });
        }
    }
    match params.sort {
        // Stable: within exact, scoped and other names the score decides.
        // A package of that name in the language asked for goes before others
        // that only share the name.
        // For "X to Y", projects that say "Y to X" go below all others.
        SortMode::Fitness => {
            let direction = Direction::of(&params.query);
            rows.sort_by_cached_key(|r| {
                (name_match(r, wanted), goes_the_other_way(r, direction.as_ref()), !r.asked_by_name)
            });
        }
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

fn row_json(row: &CandidateRow, name_match: NameMatch, asked: usize) -> Value {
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
            .or_else(|| row.project_page.clone())
            .or_else(|| row.package_url.clone()),
        "sources": row.sources,
    });
    match name_match {
        NameMatch::Exact => out["name_match"] = json!("exact"),
        NameMatch::Scoped => out["name_match"] = json!("scoped"),
        NameMatch::Words => out["name_match"] = json!("words"),
        NameMatch::None => {}
    }
    if asked > 1 {
        let mut by: Vec<usize> =
            row.npms_places.iter().chain(&row.github_places).map(|p| p.wording).collect();
        by.extend(&row.package_wordings);
        by.sort_unstable();
        by.dedup();
        out["wordings_matched"] = json!(by.len());
    }
    let registry_name = |registry: Option<Registry>| registry.map_or("npm", Registry::label);
    if row.package.is_some() {
        out["registry"] = json!(registry_name(row.registry));
    }
    if !row.other_packages.is_empty() {
        let names = row.other_packages.iter().map(|(registry, name)| {
            if *registry == row.registry {
                name.clone()
            } else {
                format!("{name} ({})", registry_name(*registry))
            }
        });
        out["other_packages"] = names.collect();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_counts_less_the_lower_it_is_and_wordings_add_up() {
        let at = |wording, at| Place { wording, at };
        assert_eq!(order_score(&[], 2), 0.0);
        assert_eq!(order_score(&[at(0, 0)], 1), 1.0);
        assert_eq!(order_score(&[at(0, HALF_WAY as usize)], 1), 0.5);
        assert_eq!(order_score(&[at(0, 0), at(1, 0)], 2), 1.0);
        assert!(order_score(&[at(0, 2), at(1, 2)], 2) > order_score(&[at(0, 0)], 2));
        // Two packages of one repository in one answer are not two wordings.
        assert_eq!(order_score(&[at(0, 5), at(0, 0)], 2), order_score(&[at(0, 0)], 2));
    }

    #[test]
    fn the_weights_add_up_to_one() {
        let w = signal_weights();
        let signals =
            w.weight_dependents + w.weight_popularity + w.weight_maintenance + w.weight_quality;
        assert!((signals + GITHUB_ORDER + NPMS_ORDER - 1.0).abs() < 1e-9);
    }
}
