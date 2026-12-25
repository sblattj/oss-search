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
//! Requests: the answers are remembered for the next page, so a call makes at
//! most one request per probe and source. Without that memory (a new process)
//! a later group needs the GitHub pages before it to know which rows were
//! shown: ten requests at most, GitHub's limit for a minute. A snippets search
//! with one probe does not need them, its pages have no file in common.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use oss_core::{BackendState, BackendStatus, EngineOutput, ToolError};
use oss_core::{cursor_offset, malformed_cursor};
use oss_core::{CodeSearchMode, SearchCodeParams};
use oss_facade::{BackendClient, BackendResponse, Filters, Status};
use oss_query::{Backend as PlannedBackend, Query, QueryError};
use serde_json::{json, Value};

use crate::status;
use crate::util::strip_probe_delimiters;
use crate::Inner;

/// Matches asked for at once: the most GitHub and Sourcegraph give. Fixed, so
/// that a group is the same whatever `limit` the caller pages with.
const GROUP_SIZE: u64 = 100;
/// GitHub serves the first 1,000 matches of a search and no more.
const GITHUB_GROUPS: u64 = 10;

pub(crate) async fn run(inner: &Inner, params: &SearchCodeParams) -> Result<EngineOutput, ToolError> {
    let cursor = Cursor::parse(params)?;
    Ok(group(inner, params, &cursor).await?.page(&cursor, params.limit))
}

/// Groups this search has at most: all its GitHub pages fit in one minute.
fn groups(params: &SearchCodeParams) -> u64 {
    (GITHUB_GROUPS / (params.probes.len() as u64).max(1)).max(1)
}

/// Can a later group repeat a row of the GitHub pages before it?
fn pages_overlap(params: &SearchCodeParams) -> bool {
    params.mode == CodeSearchMode::Repos || params.probes.len() > 1
}

/// `off:N` in the first group, `off:N:group:G:after:R` in a later one, where R
/// is the number of rows in the groups before it.
pub(crate) struct Cursor {
    row: u64,
    pub group: u64,
    rows_before: u64,
}

impl Cursor {
    pub fn parse(params: &SearchCodeParams) -> Result<Self, ToolError> {
        let input = serde_json::to_value(params).unwrap_or(Value::Null);
        let text = params.cursor.as_deref().unwrap_or_default();
        let Some((plain, later)) = text.split_once(":group:") else {
            return Ok(Cursor { row: cursor_offset(&params.cursor, &input)?, group: 1, rows_before: 0 });
        };
        later
            .split_once(":after:")
            .and_then(|(group, before)| Some((group.parse().ok()?, before.parse().ok()?)))
            .filter(|(group, _)| (2..=groups(params)).contains(group))
            .map(|(group, rows_before)| {
                let row = cursor_offset(&Some(plain.to_string()), &input)?;
                Ok(Cursor { row, group, rows_before })
            })
            .unwrap_or_else(|| Err(malformed_cursor(text, &input)))
    }

    fn at(row: u64, group: u64, rows_before: u64) -> String {
        if group == 1 {
            format!("off:{row}")
        } else {
            format!("off:{row}:group:{group}:after:{rows_before}")
        }
    }
}

/// All rows of one group, in a fixed order.
pub(crate) struct Group {
    pub rows: Vec<Value>,
    /// There is another group after this one.
    pub more: bool,
    pub partial: bool,
    pub statuses: Vec<BackendStatus>,
}

impl Group {
    pub fn page(self, cursor: &Cursor, limit: u64) -> EngineOutput {
        let page = EngineOutput::window(&self.rows, cursor.row, limit, Value::clone);
        let end = cursor.row.min(page.total) + page.results.len() as u64;
        let end_cursor = Cursor::at(end, cursor.group, cursor.rows_before);
        let total = cursor.rows_before.saturating_add(page.total);
        let next_cursor = if page.has_more {
            Some(end_cursor.clone())
        } else {
            self.more.then(|| Cursor::at(0, cursor.group + 1, total))
        };
        EngineOutput {
            total,
            has_more: next_cursor.is_some(),
            partial: self.partial,
            next_cursor,
            end_cursor: Some(end_cursor),
            statuses: Some(self.statuses),
            ..page
        }
    }
}

type Answers = Arc<Vec<BackendResponse>>;

/// What the sources said to one search, so its next page is cut from the same
/// rows without asking again.
#[derive(Default, Clone)]
struct Answered {
    github: BTreeMap<u64, Answers>,
    /// grep.app and, when planned, Sourcegraph.
    others: Option<(Answers, Option<Answers>)>,
}

/// The last few searches, newest at the back.
#[derive(Default)]
pub(crate) struct Recent(VecDeque<(String, Instant, Answered)>);

impl Recent {
    const SEARCHES: usize = 16;
    const KEEP: Duration = Duration::from_secs(600);

    fn take(&mut self, search: &str) -> Option<Answered> {
        self.0.retain(|(_, used, _)| used.elapsed() < Self::KEEP);
        let at = self.0.iter().position(|(key, _, _)| key == search)?;
        self.0.get(at).map(|(_, _, answered)| answered.clone())
    }

    fn put(&mut self, search: String, answered: Answered) {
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
    let mut probe_queries: Vec<(String, Query)> = Vec::new();
    let mut any_regex = false;
    for probe in &params.probes {
        let (pattern, is_regex) = strip_probe_delimiters(probe);
        any_regex |= is_regex;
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
        probe_queries.push((pattern.to_string(), q));
    }

    // 2. Shared filters; only GitHub has pages.
    let filters = Filters {
        language: params.language.clone(),
        repo: params
            .repo_filter
            .clone()
            .filter(|f| f.contains('/') && !f.ends_with('/')),
        path: params.path.clone(),
        regexp: any_regex,
        limit: Some(GROUP_SIZE as u32),
        offset: Some(0),
        ..Filters::default()
    };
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
        .and_then(|_| inner.code_answers.lock().ok()?.take(&search))
        .unwrap_or_default();
    let first = if pages_overlap(params) { 1 } else { cursor.group };
    let missing: Vec<u64> =
        (first..=cursor.group).filter(|page| !answered.github.contains_key(page)).collect();
    let known_others = answered.others.clone();
    let (fetched, (grep_resps, sg_resps)) = tokio::join!(
        async {
            let mut fetched = Vec::new();
            for page in missing {
                let filters =
                    Filters { offset: Some(((page - 1) * GROUP_SIZE) as u32), ..filters.clone() };
                let resps = run_all_probes(&inner.github, &probe_queries, &filters).await;
                let failed = !all_ok(&resps);
                fetched.push((page, Arc::new(resps)));
                if failed {
                    break;
                }
            }
            fetched
        },
        async {
            if let Some(known) = known_others {
                return known;
            }
            let (grep, sg) = tokio::join!(
                run_all_probes(&inner.grep_app, &probe_queries, &filters),
                async {
                    if sourcegraph_planned {
                        Some(run_all_probes(&inner.sourcegraph, &probe_queries, &filters).await)
                    } else {
                        None
                    }
                },
            );
            (Arc::new(grep), sg.map(Arc::new))
        },
    );
    // GitHub refused a page a later group needs: show nothing of it and do not
    // remember it, so the same cursor asks again and no row is passed over.
    let mut github_resps = answered.github.get(&cursor.group).cloned().unwrap_or_default();
    let mut refused = false;
    for (page, resps) in fetched {
        refused = cursor.group > 1 && !all_ok(&resps);
        if !refused {
            answered.github.insert(page, resps.clone());
        }
        github_resps = resps;
    }
    answered.others = Some((grep_resps.clone(), sg_resps.clone()));

    // 4. Merge with per-backend attribution (dedup on repo+path). A later
    //    group is GitHub's page without the files of the groups before it.
    let mut merged: BTreeMap<(String, String), MergedHit> = BTreeMap::new();
    let mut before: BTreeMap<(String, String), MergedHit> = BTreeMap::new();
    let others = if cursor.group == 1 { &mut merged } else { &mut before };
    for (backend, resps) in [("grep.app", Some(&grep_resps)), ("sourcegraph", sg_resps.as_ref())] {
        for (probe_idx, resp) in resps.into_iter().flat_map(|r| r.iter()).enumerate() {
            absorb(others, backend, probe_idx, &params.probes, resp);
        }
    }
    for resps in answered.github.range(..cursor.group).map(|(_, resps)| resps) {
        for (probe_idx, resp) in resps.iter().enumerate() {
            absorb(&mut before, "github", probe_idx, &params.probes, resp);
        }
    }
    for (probe_idx, resp) in github_resps.iter().enumerate() {
        absorb(&mut merged, "github", probe_idx, &params.probes, resp);
    }
    match params.mode {
        CodeSearchMode::Snippets => merged.retain(|key, _| !before.contains_key(key)),
        CodeSearchMode::Repos => {
            let shown: HashSet<&String> = before.keys().map(|(repo, _)| repo).collect();
            merged.retain(|(repo, _), _| !shown.contains(repo));
        }
    }
    if refused {
        merged.clear();
    }
    if let Ok(mut recent) = inner.code_answers.lock() {
        recent.put(search, answered);
    }

    // 5. Truthful statuses for the backends consulted. The plan may also name
    //    the local index: having none is normal for this engine, not a failure,
    //    so it is not listed (see `hotset::BrokenIndexEngine` for a broken one).
    let mut statuses = vec![
        status::aggregate("github", github_resps.iter().collect::<Vec<_>>().as_slice()),
        status::aggregate("grep.app", grep_resps.iter().collect::<Vec<_>>().as_slice()),
    ];
    if let Some(sg_resps) = &sg_resps {
        statuses.push(status::aggregate(
            "sourcegraph",
            sg_resps.iter().collect::<Vec<_>>().as_slice(),
        ));
    }
    // GitHub's own count, as far as it serves it.
    let github_total = github_resps.iter().filter_map(|r| r.total).max().unwrap_or(0);
    for status in statuses.iter_mut().filter(|s| s.status == BackendState::Ok) {
        status.detail = match status.backend.as_str() {
            "github" if !inner.github_token.is_configured() => Some(
                "GITHUB_TOKEN not set: GitHub code search requires auth and will answer 401".to_string(),
            ),
            "github" => github_left_out(params, github_total),
            "sourcegraph" if sg_resps.iter().any(|r| r.iter().any(|r| r.has_more)) => Some(format!(
                "stopped at its limit of {GROUP_SIZE} matches and has no pages; narrow with repo_filter, path or language to see others"
            )),
            _ => None,
        };
    }
    let partial = statuses
        .iter()
        .any(|s| s.status == BackendState::Error || s.status == BackendState::Degraded);

    // 6. Shape rows by mode.
    let rows: Vec<Value> = match params.mode {
        CodeSearchMode::Repos => repo_rows(&merged, params.probes.len()),
        CodeSearchMode::Snippets => snippet_rows(&merged),
    };
    inner.record("oss_search_code", statuses.clone());
    Ok(Group {
        rows,
        more: !refused
            && cursor.group < groups(params)
            && github_total > cursor.group * GROUP_SIZE,
        partial,
        statuses,
    })
}

fn all_ok(resps: &[BackendResponse]) -> bool {
    resps.iter().all(|r| r.status == Status::Ok)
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

struct MergedHit {
    repo: String,
    path: String,
    url: Option<String>,
    snippet: String,
    license: Option<String>,
    backends: BTreeSet<&'static str>,
    probes: BTreeSet<String>,
}

async fn run_all_probes<C: BackendClient>(
    client: &C,
    probes: &[(String, Query)],
    filters: &Filters,
) -> Vec<BackendResponse> {
    let mut out = Vec::with_capacity(probes.len());
    for (pattern, _) in probes {
        let resp = match client.search_code(pattern, filters).await {
            Ok(resp) => resp,
            Err(e) => BackendResponse::unavailable(e.to_string(), std::time::Duration::ZERO),
        };
        out.push(resp);
    }
    out
}

fn absorb(
    merged: &mut BTreeMap<(String, String), MergedHit>,
    backend: &'static str,
    probe_idx: usize,
    probes: &[String],
    resp: &BackendResponse,
) {
    let probe = probes
        .get(probe_idx)
        .cloned()
        .unwrap_or_else(|| probe_idx.to_string());
    for hit in &resp.hits {
        let repo = hit.repo.clone().unwrap_or_default();
        let path = hit.path.clone().unwrap_or_default();
        if repo.is_empty() && path.is_empty() {
            continue;
        }
        let key = (repo, path);
        if let Some(existing) = merged.get_mut(&key) {
            existing.backends.insert(backend);
            existing.probes.insert(probe.clone());
            if existing.url.is_none() {
                existing.url = hit.url.clone();
            }
            if existing.license.is_none() {
                existing.license = hit.license.clone();
            }
            if existing.snippet.is_empty() {
                existing.snippet = hit.snippet.clone();
            }
        } else {
            let mut backends = BTreeSet::new();
            backends.insert(backend);
            let mut probe_set = BTreeSet::new();
            probe_set.insert(probe.clone());
            let (repo, path) = key;
            merged.insert(
                (repo.clone(), path.clone()),
                MergedHit {
                    repo,
                    path,
                    url: hit.url.clone(),
                    snippet: hit.snippet.clone(),
                    license: hit.license.clone(),
                    backends,
                    probes: probe_set,
                },
            );
        }
    }
}

fn repo_rows(merged: &BTreeMap<(String, String), MergedHit>, total_probes: usize) -> Vec<Value> {
    let mut per_repo: BTreeMap<String, Vec<&MergedHit>> = BTreeMap::new();
    for hit in merged.values() {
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
            let sample = hits
                .iter()
                .find(|h| !h.snippet.is_empty())
                .map(|h| {
                    format!(
                        "{}: {} <- probe '{}'",
                        h.path,
                        first_line(&h.snippet),
                        h.probes.iter().next().cloned().unwrap_or_default()
                    )
                });
            let backends: Vec<&str> = hits
                .iter()
                .flat_map(|h| h.backends.iter().copied())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let row = json!({
                "repo": repo,
                "probes_hit": probes_hit.into_iter().collect::<Vec<_>>(),
                "probe_breadth": breadth,
                "total_probes": total_probes,
                "hit_files": hits.len(),
                "license": license,
                "backends": backends,
                "sample_evidence": sample,
            });
            (breadth, hits.len(), repo, row)
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
    rows.into_iter().map(|(_, _, _, row)| row).collect()
}

fn snippet_rows(merged: &BTreeMap<(String, String), MergedHit>) -> Vec<Value> {
    merged
        .values()
        .map(|hit| {
            json!({
                "repo": hit.repo,
                "path": hit.path,
                "locator": hit.path,
                "url": hit.url,
                "probe": hit.probes.iter().next().cloned().unwrap_or_default(),
                "snippet": first_line(&hit.snippet),
                "backends": hit.backends.iter().copied().collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn first_line(s: &str) -> String {
    let line = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    line.chars().take(200).collect()
}

pub(crate) fn query_error(e: QueryError, input: &Value) -> ToolError {
    ToolError::InvalidValue {
        field: "probes".to_string(),
        message: e.to_string(),
        input: input.clone(),
        correction: "see oss_guide for the query dialect; regex probes need a literal run of 3+ characters"
            .to_string(),
    }
}
