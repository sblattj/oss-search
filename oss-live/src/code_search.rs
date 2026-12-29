//! `oss_search_code` over live backends: per-probe `Query` construction via
//! oss-query, plan-informed fan-out to GitHub + grep.app with `tokio::join`,
//! per-backend attribution merge, truthful partial/has_more.
//!
//! Paging contract: rows come in groups, and a cursor names a group and a row
//! in it, so following the cursors shows every row once. Group 1 is the first
//! 100 GitHub matches per probe plus everything the other sources gave (they
//! have no pages: asking again returns the same matches). Every further group
//! is the next 100 GitHub matches per probe, without the files (or, with
//! mode=repos, the repositories) of the groups before it. GitHub serves 1,000
//! matches of one search; several probes share those ten pages.
//!
//! Within a group the best matches of every probe and source come first.
//!
//! A probe or source that fails is left out of the rest of the walk, and the
//! cursor names it (`without:g2@1`): the other rows keep their places, and
//! every later page still says what is missing. A source that was cut off with
//! some rows can give others when asked again. The cursor has a checksum of those
//! rows (`cut:s1@N`), and is turned down when asking again gave other ones.
//!
//! A source gets `wait_seconds` per question. After that it is left out like
//! one that failed, and its other probes are not asked either.
//!
//! Requests: the answers are remembered for the next page, so a call makes at
//! most one request per probe and source. Without that memory (a new process)
//! a later group needs the GitHub pages before it to know which rows were
//! shown: ten requests at most, GitHub's limit for a minute. A snippets search
//! with one probe does not need them, its pages have no file in common.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use oss_core::{BackendState, BackendStatus, EngineOutput, ToolError};
use oss_core::{malformed_cursor, RepoFilter};
use oss_core::{CodeSearchMode, SearchCodeParams};
use oss_facade::{BackendClient, BackendResponse, Filters, Status};
use oss_query::{Backend as PlannedBackend, Query, QueryError};
use serde_json::{json, Value};

use crate::evidence::{self, Evidence, FileEvidence, Probe};
use crate::status;
use crate::Inner;

/// Matches asked for at once: the most GitHub and Sourcegraph give. Fixed, so
/// that a group is the same whatever `limit` the caller pages with.
const GROUP_SIZE: u64 = 100;
/// GitHub serves the first 1,000 matches of a search and no more.
const GITHUB_GROUPS: u64 = 10;

pub(crate) async fn run(inner: &Inner, params: &SearchCodeParams) -> Result<EngineOutput, ToolError> {
    let cursor = Cursor::parse(params)?;
    let mut out = group(inner, params, &cursor).await?.page(&cursor, params.limit);
    evidence::look_up(&inner.raw_files, &mut out.results, params.mode).await;
    Ok(out)
}

/// Groups this search has at most: all its GitHub pages fit in one minute.
fn groups(params: &SearchCodeParams) -> u64 {
    (GITHUB_GROUPS / (params.probes.len() as u64).max(1)).max(1)
}

/// Can a later group repeat a row of the GitHub pages before it?
fn pages_overlap(params: &SearchCodeParams) -> bool {
    params.mode == CodeSearchMode::Repos || params.probes.len() > 1
}

/// One question to a source: (source, probe, GitHub page). The other sources
/// have one page.
type Ask = (Source, usize, u64);

/// In the order in which equally good matches are listed.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Github,
    GrepApp,
    Sourcegraph,
}

impl Source {
    const ALL: [Source; 3] = [Source::Github, Source::GrepApp, Source::Sourcegraph];

    fn name(self) -> &'static str {
        match self {
            Source::Github => "github",
            Source::GrepApp => "grep.app",
            Source::Sourcegraph => "sourcegraph",
        }
    }

    fn letter(self) -> char {
        match self {
            Source::Github => 'g',
            Source::GrepApp => 'a',
            Source::Sourcegraph => 's',
        }
    }
}

/// What this walk goes on without: the first group whose answer failed.
type Missing = BTreeMap<(Source, usize), u64>;

/// A checksum of the rows of each answer that was cut off, by source and probe.
type Kept = BTreeMap<(Source, usize), u64>;

fn kept(answered: &Answered, missing: &Missing) -> Kept {
    answered
        .iter()
        .filter(|((source, probe, page), resp)| {
            *page == 1 && cut_off(resp) && missing.get(&(*source, *probe)) != Some(&1)
        })
        .map(|((source, probe, _), resp)| ((*source, *probe), checksum(resp)))
        .collect()
}

/// Of the files in their order, which is what the place of a row hangs on
/// (FNV-1a, short enough for a cursor).
fn checksum(resp: &BackendResponse) -> u64 {
    let names = resp.hits.iter().flat_map(|hit| [&hit.repo, &hit.path]);
    let bytes = names.flat_map(|name| name.as_deref().unwrap_or("").bytes().chain([0]));
    fnv(bytes)
}

/// Of several checksums, in their order.
fn sum_of(sums: impl Iterator<Item = u64>) -> u64 {
    fnv(sums.flat_map(u64::to_le_bytes))
}

fn fnv(bytes: impl Iterator<Item = u8>) -> u64 {
    let sum = bytes.fold(0x811c_9dc5_u32, |sum, byte| (sum ^ u32::from(byte)).wrapping_mul(0x0100_0193));
    u64::from(sum)
}

/// `off:N` in the first group, `off:N:group:G:after:R` in a later one, where R
/// is the number of rows in the groups before it. `:without:g2@1,a1@1` follows
/// when GitHub failed for probe 2, and grep.app for probe 1, in group 1;
/// `:cut:s1@N` when Sourcegraph was cut off after some rows for probe 1. The
/// end, `:seen:N`, finds the remembered answers.
pub(crate) struct Cursor {
    row: u64,
    pub group: u64,
    rows_before: u64,
    missing: Missing,
    kept: Kept,
    /// Which remembered answers it goes on with, see `Recent`.
    seen: Option<u64>,
}

impl Cursor {
    pub fn parse(params: &SearchCodeParams) -> Result<Self, ToolError> {
        let input = serde_json::to_value(params).unwrap_or(Value::Null);
        let Some(text) = params.cursor.as_deref() else {
            return Ok(Cursor { row: 0, group: 1, rows_before: 0, missing: Missing::new(), kept: Kept::new(), seen: None });
        };
        Self::read(text, params).ok_or_else(|| malformed_cursor(text, &input))
    }

    fn read(text: &str, params: &SearchCodeParams) -> Option<Self> {
        let split = |text: &'_ str, at: &str| match text.split_once(at) {
            Some((before, after)) => (before.to_string(), Some(after.to_string())),
            None => (text.to_string(), None),
        };
        let (text, seen) = split(text, ":seen:");
        let seen = match seen {
            Some(number) => Some(digits(&number)?),
            None => None,
        };
        let (text, cut_off) = split(&text, ":cut:");
        let (place, without) = split(&text, ":without:");
        let (row, group, rows_before) = match place.split_once(":group:") {
            None => (place.as_str(), 1, 0),
            Some((row, later)) => {
                let (group, before) = later.split_once(":after:")?;
                let group = digits(group).filter(|g| (2..=groups(params)).contains(g))?;
                (row, group, digits(before)?)
            }
        };
        let row = digits(row.strip_prefix("off:")?)?;
        let mut missing = Missing::new();
        let item = |item: &str| {
            let source = Source::ALL.into_iter().find(|s| item.starts_with(s.letter()))?;
            let (probe, number) = item[1..].split_once('@')?;
            let probe = digits(probe).filter(|p| (1..=params.probes.len() as u64).contains(p))?;
            Some(((source, probe as usize - 1), digits(number)?))
        };
        for text in without.iter().flat_map(|w| w.split(',')) {
            let (key, since) = item(text)?;
            let last = if key.0 == Source::Github { group } else { 1 };
            missing.insert(key, Some(since).filter(|g| (1..=last).contains(g))?);
        }
        let kept = cut_off.iter().flat_map(|k| k.split(',')).map(item).collect::<Option<Kept>>()?;
        Some(Cursor { row, group, rows_before, missing, kept, seen })
    }

    fn at(row: u64, group: u64, rows_before: u64, missing: &Missing, kept: &Kept, seen: u64) -> String {
        let mut text = format!("off:{row}");
        if group > 1 {
            text += &format!(":group:{group}:after:{rows_before}");
        }
        for (name, items) in [(":without:", missing), (":cut:", kept)] {
            for (i, ((source, probe), number)) in items.iter().enumerate() {
                text += if i == 0 { name } else { "," };
                text += &format!("{}{}@{number}", source.letter(), probe + 1);
            }
        }
        text += &format!(":seen:{seen}");
        text
    }
}

fn digits(text: &str) -> Option<u64> {
    text.bytes().all(|b| b.is_ascii_digit()).then(|| text.parse().ok())?
}

/// All rows of one group, in a fixed order.
pub(crate) struct Group {
    pub rows: Vec<Value>,
    /// There is another group after this one.
    more: bool,
    /// An answer this page is built on failed: it has no rows, and the same
    /// cursor asks again.
    refused: bool,
    missing: Missing,
    kept: Kept,
    seen: u64,
    /// GitHub had matches for this group, shown before or not.
    matched: bool,
    pub partial: bool,
    pub statuses: Vec<BackendStatus>,
}

impl Group {
    pub fn page(mut self, cursor: &Cursor, limit: u64) -> EngineOutput {
        if self.refused {
            self.rows.clear();
        }
        if self.matched && self.more && self.rows.is_empty() {
            let why = "every match of this page is in a row already shown; later pages can still bring new ones";
            for status in self.statuses.iter_mut().filter(|s| s.backend == Source::Github.name()) {
                let detail = status.detail.take().into_iter().chain([why.to_string()]);
                status.detail = Some(detail.collect::<Vec<_>>().join("; "));
            }
        }
        let page = EngineOutput::window(&self.rows, cursor.row, limit, Value::clone);
        let end = cursor.row.min(page.total) + page.results.len() as u64;
        let end_cursor = Cursor::at(end, cursor.group, cursor.rows_before, &self.missing, &self.kept, self.seen);
        let total = cursor.rows_before.saturating_add(page.total);
        let next_cursor = if page.has_more {
            Some(end_cursor.clone())
        } else {
            self.more.then(|| Cursor::at(0, cursor.group + 1, total, &self.missing, &self.kept, self.seen))
        };
        EngineOutput {
            total,
            total_grows: self.more,
            has_more: next_cursor.is_some(),
            partial: self.partial,
            next_cursor,
            end_cursor: Some(end_cursor),
            statuses: Some(self.statuses),
            ..page
        }
    }
}

/// What the sources said to one search, so its next page is cut from the same
/// rows without asking again. A failed answer is kept for its reason only.
type Answered = BTreeMap<Ask, Arc<BackendResponse>>;

fn failed(resp: &BackendResponse) -> bool {
    resp.status != Status::Ok && resp.hits.is_empty()
}

fn cut_off(resp: &BackendResponse) -> bool {
    resp.status != Status::Ok && !resp.hits.is_empty()
}

/// A search, and a checksum of what its first page was made of: the same search
/// made anew can have other rows, and an older cursor still goes on with its own.
type Walk = (String, u64);

/// The last few walks, newest at the back.
#[derive(Default)]
pub(crate) struct Recent(VecDeque<(Walk, Instant, Answered)>);

impl Recent {
    const SEARCHES: usize = 16;
    const KEEP: Duration = Duration::from_secs(600);

    fn take(&mut self, search: &Walk) -> Option<Answered> {
        self.0.retain(|(_, used, _)| used.elapsed() < Self::KEEP);
        let at = self.0.iter().position(|(key, _, _)| key == search)?;
        self.0.get(at).map(|(_, _, answered)| answered.clone())
    }

    /// An older cursor may still need answers that the same search made anew did
    /// not get. For a page that both have, the search goes on with its own.
    fn put(&mut self, search: Walk, mut answered: Answered) {
        if let Some(older) = self.take(&search) {
            for (key, resp) in older.into_iter().filter(|(_, resp)| !failed(resp)) {
                answered.entry(key).or_insert(resp);
            }
        }
        self.0.retain(|(key, _, _)| *key != search);
        if self.0.len() == Self::SEARCHES {
            self.0.pop_front();
        }
        self.0.push_back((search, Instant::now(), answered));
    }
}

pub(crate) async fn group(
    inner: &Inner,
    params: &SearchCodeParams,
    cursor: &Cursor,
) -> Result<Group, ToolError> {
    let input = serde_json::to_value(params).unwrap_or(Value::Null);

    // 1. One typed Query per probe: from_json + plan so typed errors
    //    (unknown fields, invalid regex, non-indexable regex) propagate.
    let mut probe_queries: Vec<(Probe, Query)> = Vec::new();
    for probe in &params.probes {
        let (pattern, is_regex) = oss_core::probe_pattern(probe);
        let mut obj = json!({ "pattern": pattern });
        if is_regex {
            obj["kind"] = json!("regex");
        }
        if let Some(lang) = &params.language {
            obj["langs"] = json!([lang]);
        }
        if let Some(path) = &params.path {
            obj["paths"] = json!([path]);
        }
        if let Some(filter) = &params.repo_filter
            && filter.contains('/') {
                obj["repos"] = json!([filter]);
            }
        let q = Query::from_json(&obj.to_string()).map_err(|e| query_error(e, &input))?;
        q.plan().map_err(|e| query_error(e, &input))?;
        let probe = Probe::new(probe).map_err(|e| ToolError::InvalidValue {
            field: "probes".to_string(),
            message: format!("invalid probe `{pattern}`: {e}"),
            input: input.clone(),
            correction: "use RE2-style /regex/ syntax, or plain text; see oss_guide".to_string(),
        })?;
        probe_queries.push((probe, q));
    }

    // 2. Shared filters; only GitHub has pages.
    let only = params.repo_filter.as_deref().and_then(RepoFilter::parse);
    let (owner, repo) = match &only {
        None => (None, None),
        Some(RepoFilter::Owner(owner)) => (Some(owner.clone()), None),
        Some(RepoFilter::Repo(name)) => (None, Some(name.clone())),
    };
    let filters = Filters {
        language: params.language.clone(),
        repo,
        user: owner,
        path: params.path.clone(),
        limit: Some(GROUP_SIZE as u32),
        offset: Some(0),
        ..Filters::default()
    };
    let wait = params.wait_seconds.map_or(inner.code_search_wait, Duration::from_secs);
    // 3. Fan out: GitHub and grep.app always; Sourcegraph when the plan
    //    selected it (Unavailable tolerated for every backend). A search
    //    without a cursor is a new one and asks everybody.
    let planned: HashSet<PlannedBackend> = probe_queries
        .iter()
        .filter_map(|(_, q)| q.plan().ok())
        .flat_map(|p| p.backends.into_iter().map(|b| b.backend).collect::<Vec<_>>())
        .collect();
    let sourcegraph_planned = planned.contains(&PlannedBackend::Sourcegraph);
    let search =
        format!("{:?}", (&params.probes, &params.language, &params.path, &params.repo_filter));
    let mut answered = params
        .cursor
        .as_ref()
        .and(cursor.seen)
        .and_then(|seen| inner.code_answers.lock().ok()?.take(&(search.clone(), seen)))
        .unwrap_or_default();
    let first = if pages_overlap(params) { 1 } else { cursor.group };
    let probes = 0..probe_queries.len();
    let mut missing = cursor.missing.clone();
    let is_missing = |missing: &Missing, (source, probe, page): Ask| {
        missing.get(&(source, probe)).is_some_and(|since| page >= *since)
    };
    let to_ask = |source: Source, pages: std::ops::RangeInclusive<u64>| -> Vec<Ask> {
        pages
            .flat_map(|page| probes.clone().map(move |probe| (source, probe, page)))
            .filter(|ask| !is_missing(&cursor.missing, *ask))
            .filter(|ask| answered.get(ask).is_none_or(|resp| failed(resp)))
            .collect()
    };
    let sourcegraph =
        if sourcegraph_planned { to_ask(Source::Sourcegraph, 1..=1) } else { Vec::new() };
    let (github, grep, sourcegraph) = tokio::join!(
        ask_all(&inner.github, to_ask(Source::Github, first..=cursor.group), &probe_queries, &filters, only.as_ref(), wait),
        ask_all(&inner.grep_app, to_ask(Source::GrepApp, 1..=1), &probe_queries, &filters, only.as_ref(), wait),
        ask_all(&inner.sourcegraph, sourcegraph, &probe_queries, &filters, only.as_ref(), wait),
    );

    // 4. A failed answer. On the first page of its group nothing was shown
    //    without it yet: go on without that probe. Anywhere else the rows
    //    would shift, so show none and let the same cursor ask again; the same
    //    when a later group has nothing else to show.
    let mut failures: BTreeMap<Ask, Arc<BackendResponse>> = BTreeMap::new();
    for (ask, resp) in github.into_iter().chain(grep).chain(sourcegraph) {
        let resp = Arc::new(resp);
        if failed(&resp) {
            failures.insert(ask, resp);
        } else {
            // Asked again for an answer that the pages before were cut from.
            let (source, probe, page) = ask;
            let same = match cursor.kept.get(&(source, probe)) {
                Some(sum) => *sum == checksum(&resp),
                None => !cut_off(&resp),
            };
            if page == 1 && (cursor.row > 0 || cursor.group > 1) && !same {
                return Err(ToolError::InvalidValue {
                    field: "cursor".to_string(),
                    message: format!(
                        "{} was cut off in this search and may have other rows now than the pages before were made of, so this page could repeat or skip some",
                        source.name()
                    ),
                    input,
                    correction: "start over without a cursor, with wait_seconds: 30 so that the source can finish; a higher limit (up to 40) needs fewer pages".to_string(),
                });
            }
            answered.insert(ask, resp);
        }
    }
    let has_rows = probes.clone().any(|probe| {
        answered.get(&(Source::Github, probe, cursor.group)).is_some_and(|r| !failed(r) && !r.hits.is_empty())
    });
    let refused = failures.keys().any(|(_, _, page)| cursor.row > 0 || *page < cursor.group)
        || (!failures.is_empty() && cursor.group > 1 && !has_rows);
    if !refused {
        for ((source, probe, page), resp) in &failures {
            missing.insert((*source, *probe), *page);
            answered.insert((*source, *probe, *page), resp.clone());
        }
    }

    // 5. Merge with per-backend attribution (dedup on repo+path). A later
    //    group is GitHub's page without the files of the groups before it.
    let mut merged = Merged::new();
    let mut before = Merged::new();
    for ((source, probe, page), resp) in &answered {
        if is_missing(&missing, (*source, *probe, *page)) || *page > cursor.group {
            continue;
        }
        let into = if *page == cursor.group { &mut merged } else { &mut before };
        absorb(into, *source, *probe, &probe_queries[*probe].0, resp);
    }
    let matched = !merged.is_empty();
    match params.mode {
        CodeSearchMode::Snippets => merged.retain(|key, _| !before.contains_key(key)),
        CodeSearchMode::Repos => {
            let shown: HashSet<&String> = before.keys().map(|(repo, _)| repo).collect();
            merged.retain(|(repo, _), _| !shown.contains(repo));
        }
    }

    // 6. Truthful statuses for the backends consulted. The plan may also name
    //    the local index: having none is normal for this engine, not a failure,
    //    so it is not listed (see `hotset::BrokenIndexEngine` for a broken one).
    let answers = |source: Source| -> Vec<Arc<BackendResponse>> {
        let page = if source == Source::Github { cursor.group } else { 1 };
        let one = |probe: usize| {
            if let Some((_, resp)) = failures.iter().find(|((s, p, _), _)| (*s, *p) == (source, probe)) {
                return resp.clone();
            }
            let page = missing.get(&(source, probe)).copied().unwrap_or(page);
            answered.get(&(source, probe, page)).cloned().unwrap_or_else(|| {
                let reason = "failed on an earlier page of this walk";
                Arc::new(BackendResponse::unavailable(reason, Duration::ZERO))
            })
        };
        probes.clone().map(one).collect()
    };
    // GitHub's own count for the probes still in the walk.
    let github_total = answers(Source::Github)
        .iter()
        .enumerate()
        .filter(|(probe, _)| !missing.contains_key(&(Source::Github, *probe)))
        .filter_map(|(_, resp)| resp.total)
        .max()
        .unwrap_or(0);
    let more = !refused
        && cursor.group < groups(params)
        && github_total > cursor.group * GROUP_SIZE;
    let mut statuses = Vec::new();
    for source in Source::ALL {
        if source == Source::Sourcegraph && !sourcegraph_planned {
            continue;
        }
        let resps = answers(source);
        let resps_of: Vec<&BackendResponse> = resps.iter().map(|r| &**r).collect();
        let ask_again = refused && failures.keys().any(|(s, _, _)| *s == source);
        let mut status = status::aggregate(source.name(), &resps_of, ask_again);
        let mut say = Vec::new();
        match source {
            Source::Github => {
                if status.status == BackendState::Ok && !inner.github_token.is_configured() {
                    say.push(
                        "GITHUB_TOKEN not set: GitHub code search requires auth and will answer 401".to_string(),
                    );
                }
                if resps.iter().any(|r| r.partial) {
                    if status.status == BackendState::Ok {
                        status.status = BackendState::Degraded;
                    }
                    say.push("GitHub ran out of time and gave only part of its matches".to_string());
                }
                say.extend(github_left_out(params, github_total));
                if probe_queries.iter().any(|(probe, _)| probe.is_regex) {
                    say.push("GitHub has no regex search: a /regex/ probe was searched as its plain words".to_string());
                }
                if probe_queries.iter().any(|(probe, _)| probe.is_phrase()) {
                    say.push("GitHub ignores punctuation inside a phrase; the other sources take it exactly".to_string());
                }
            }
            Source::Sourcegraph if resps.iter().any(|r| r.has_more) => say.push(format!(
                "stopped at its limit of {GROUP_SIZE} matches and has no pages; narrow with repo_filter, path or language to see others"
            )),
            _ => {}
        }
        let without: Vec<String> = missing
            .keys()
            .filter(|(s, _)| *s == source)
            .filter_map(|(_, probe)| Some(format!("probe {} ({})", probe + 1, short(params.probes.get(*probe)?))))
            .collect();
        if !without.is_empty() {
            // Even when this search has the answer by now: its rows stay out.
            if status.status == BackendState::Ok {
                status.status = BackendState::Degraded;
            }
            say.insert(0, format!(
                "left out of the rest of this walk: {}; search again without a cursor to ask again",
                without.join(", ")
            ));
        }
        let detail: Vec<String> = status.detail.take().into_iter().chain(say).collect();
        status.detail = (!detail.is_empty()).then(|| detail.join("; "));
        statuses.push(status);
    }
    let mut kept = kept(&answered, &missing);
    kept.extend(&cursor.kept);
    let partial = statuses
        .iter()
        .any(|s| s.status == BackendState::Error || s.status == BackendState::Degraded);
    let seen = cursor.seen.unwrap_or_else(|| {
        // A source that failed is not one that found nothing.
        let one = |resp: &Arc<BackendResponse>| [checksum(resp), failed(resp).into(), cut_off(resp).into()];
        sum_of(answered.values().flat_map(one))
    });
    if let Ok(mut recent) = inner.code_answers.lock() {
        recent.put((search, seen), answered);
    }

    // 7. Shape rows by mode, the best matches first.
    let mut hits: Vec<MergedHit> = merged.into_values().collect();
    hits.sort_by_key(|hit| hit.place);
    let rows: Vec<Value> = match params.mode {
        CodeSearchMode::Repos => repo_rows(&hits, params.probes.len()),
        CodeSearchMode::Snippets => snippet_rows(&hits),
    };
    inner.record("oss_search_code", statuses.clone());
    Ok(Group { rows, more, refused, missing, kept, seen, matched, partial, statuses })
}

/// A probe as named in a message: the size cap cannot shorten those.
fn short(probe: &str) -> String {
    match probe.char_indices().nth(60) {
        Some((end, _)) => format!("{}...", &probe[..end]),
        None => probe.to_string(),
    }
}

/// What paging will not reach of GitHub's matches, and how to get at it.
fn github_left_out(params: &SearchCodeParams, total: u64) -> Option<String> {
    let cap = GROUP_SIZE * groups(params);
    let others = match params.probes.len() {
        1 => "narrow with repo_filter, path or language",
        _ => "narrow with repo_filter, path or language, or search one probe at a time,",
    };
    (total > cap).then(|| {
        format!("paging reaches the first {cap} of up to {total} matches per probe; {others} to see others")
    })
}

/// By repository and path.
type Merged = BTreeMap<(String, String), MergedHit>;

struct MergedHit {
    /// Its best place in an answer, then source and probe: the row order.
    place: (usize, Source, usize),
    repo: String,
    path: String,
    url: Option<String>,
    evidence: Evidence,
    license: Option<String>,
    backends: BTreeSet<&'static str>,
    probes: BTreeSet<String>,
}

impl MergedHit {
    fn file(&self) -> FileEvidence<'_> {
        FileEvidence {
            path: &self.path,
            url: self.url.as_deref(),
            evidence: &self.evidence,
            probes: self.probes.iter().map(String::as_str).collect(),
        }
    }
}

/// What a source may take for all probes and pages of one call, beyond its time
/// for one.
const EXTRA_WAIT: Duration = Duration::from_secs(5);

/// Asks one after the other. After a failed page the pages behind it are of no
/// use, so they are not asked for. A source that was too slow for one probe is
/// not asked the others: each would cost the same wait.
async fn ask_all<C: BackendClient>(
    client: &C,
    asks: Vec<Ask>,
    probes: &[(Probe, Query)],
    filters: &Filters,
    only: Option<&RepoFilter>,
    wait: Duration,
) -> Vec<(Ask, BackendResponse)> {
    let extra = if asks.len() > 1 { EXTRA_WAIT } else { Duration::ZERO };
    let end = Instant::now() + wait + extra;
    let mut out: Vec<(Ask, BackendResponse)> = Vec::with_capacity(asks.len());
    for ask in asks {
        let (source, probe, page) = ask;
        if out.iter().any(|((_, _, before), resp)| *before < page && failed(resp)) {
            break;
        }
        let slow = out.iter().find_map(|(_, resp)| match resp.status {
            Status::TooSlow { own_pace, .. } => Some(own_pace),
            _ => None,
        });
        let left = end.saturating_duration_since(Instant::now());
        if slow.is_some() || left.is_zero() {
            out.push((ask, BackendResponse::too_slow(wait, slow.unwrap_or(false))));
            continue;
        }
        let probe = &probes[probe].0;
        let filters = Filters {
            offset: Some(((page - 1) * GROUP_SIZE) as u32),
            regexp: probe.is_regex,
            timeout: Some(wait.min(left)),
            ..filters.clone()
        };
        let mut resp = match client.search_code(&probe.pattern, &filters).await {
            Ok(resp) => resp,
            Err(e) => BackendResponse::unavailable(e.to_string(), Duration::ZERO),
        };
        // grep.app finds a name inside another: `ai/` is in `openai/` too.
        // GitHub takes one repository exactly, and answers with the new name
        // when it was renamed.
        if let Some(only) = only
            && !(source == Source::Github && filters.repo.is_some())
        {
            resp.hits.retain(|h| h.repo.as_deref().is_none_or(|repo| only.allows(repo)));
        }
        // Say how long the caller waits, not what was left of that.
        if let Status::TooSlow { waited, .. } = &mut resp.status {
            *waited = wait;
        }
        out.push((ask, resp));
    }
    out
}

fn absorb(
    merged: &mut Merged,
    source: Source,
    probe_idx: usize,
    probe: &Probe,
    resp: &BackendResponse,
) {
    let backend = source.name();
    for (rank, hit) in resp.hits.iter().enumerate() {
        let place = (rank, source, probe_idx);
        let repo = hit.repo.clone().unwrap_or_default();
        let path = hit.path.clone().unwrap_or_default();
        if repo.is_empty() && path.is_empty() {
            continue;
        }
        let key = (repo, path);
        if let Some(existing) = merged.get_mut(&key) {
            existing.place = existing.place.min(place);
            existing.backends.insert(backend);
            existing.probes.insert(probe.text.clone());
            if existing.license.is_none() {
                existing.license = hit.license.clone();
            }
            // A line and the link to its version of the file belong together.
            let evidence = Evidence::new(probe, hit);
            let better = evidence.rank() < existing.evidence.rank();
            if existing.url.is_none() || (better && hit.url.is_some()) {
                existing.url = hit.url.clone();
            }
            if better {
                existing.evidence = evidence;
            }
        } else {
            let mut backends = BTreeSet::new();
            backends.insert(backend);
            let mut probe_set = BTreeSet::new();
            probe_set.insert(probe.text.clone());
            let (repo, path) = key;
            merged.insert(
                (repo.clone(), path.clone()),
                MergedHit {
                    place,
                    repo,
                    path,
                    url: hit.url.clone(),
                    evidence: Evidence::new(probe, hit),
                    license: hit.license.clone(),
                    backends,
                    probes: probe_set,
                },
            );
        }
    }
}

fn repo_rows(merged: &[MergedHit], total_probes: usize) -> Vec<Value> {
    let mut per_repo: BTreeMap<String, Vec<&MergedHit>> = BTreeMap::new();
    for hit in merged {
        per_repo.entry(hit.repo.clone()).or_default().push(hit);
    }
    let mut rows: Vec<(usize, usize, String, Value)> = per_repo
        .into_iter()
        .map(|(repo, hits)| {
            let probes_hit: BTreeSet<&str> = hits
                .iter()
                .flat_map(|h| h.probes.iter().map(|s| s.as_str()))
                .collect();
            let breadth = probes_hit.len();
            let license = hits.iter().find_map(|h| h.license.clone());
            let backends: Vec<&str> = hits
                .iter()
                .flat_map(|h| h.backends.iter().copied())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let mut row = json!({
                "repo": repo,
                "probes_hit": probes_hit.into_iter().collect::<Vec<_>>(),
                "probe_breadth": breadth,
                "total_probes": total_probes,
                "hit_files": hits.len(),
                "license": license,
                "backends": backends,
                "sample_evidence": null,
            });
            let files = hits.iter().map(|hit| hit.file()).collect();
            evidence::write(&mut row, CodeSearchMode::Repos, files);
            (breadth, hits.len(), repo, row)
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
    rows.into_iter().map(|(_, _, _, row)| row).collect()
}

fn snippet_rows(merged: &[MergedHit]) -> Vec<Value> {
    merged
        .iter()
        .map(|hit| {
            let mut row = json!({
                "repo": hit.repo,
                "path": hit.path,
                "url": hit.url,
                "backends": hit.backends.iter().copied().collect::<Vec<_>>(),
            });
            evidence::write(&mut row, CodeSearchMode::Snippets, vec![hit.file()]);
            row
        })
        .collect()
}

pub(crate) fn query_error(e: QueryError, input: &Value) -> ToolError {
    probe_error(e.to_string(), input)
}

pub(crate) fn probe_error(message: String, input: &Value) -> ToolError {
    ToolError::InvalidValue {
        field: "probes".to_string(),
        message,
        input: input.clone(),
        correction: "see oss_guide for the query dialect; regex probes need a literal run of 3+ characters"
            .to_string(),
    }
}
