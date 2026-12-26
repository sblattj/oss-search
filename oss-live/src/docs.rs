//! `oss_fetch_docs` over live backends. Three places are read: the README,
//! the docs files of the repository, and the `llms.txt` index of the docs site
//! the project names, with the pages it lists. File names, titles and
//! descriptions choose which pages are fetched; oss-core then ranks what is
//! in them.
//!
//! The site address comes from the project, so it is untrusted: it goes
//! through [`oss_facade::PageFetcher`], which refuses anything not public.
//! Whatever was left unread is said in `not_read`.

use std::collections::{HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use oss_core::{
    cursor_offset, malformed_cursor, BackendState, BackendStatus, DocMatches, DocPage, DocQuery,
    shorten, EngineOutput, FetchDocsParams, OtherPage, OtherPages, ToolError, COVERED,
};
use oss_facade::{
    encode_path, follow_link, is_public_page, same_site, web_address, FacadeError, PageError, RequestBudget, TEXTS_PER_REQUEST,
};
use serde_json::Value;
use tokio::time::{timeout_at, Instant};

use crate::status;
use crate::util::{is_known_forge, split_repo};
use crate::Inner;

/// Longest one lookup may take; what is unread by then is said so.
const LOOKUP_TIME: Duration = Duration::from_secs(25);
/// Pages read per lookup, as (docs files, site pages). The second round is only
/// for a search that the first pages do not clearly answer.
const ROUNDS: [(usize, usize); 2] = [(12, 6), (16, 6)];
/// Docs files per round when GitHub gives many in one request, which it does
/// only with a token.
const BULK_ROUNDS: [usize; 2] = [TEXTS_PER_REQUEST, 2 * TEXTS_PER_REQUEST];
/// Requests for them, repeats to a busy server included.
const MAX_FILE_REQUESTS: usize = 70;
/// Files asked from the API, which allows few requests, after the file server
/// failed.
const MAX_API_FILES: usize = 6;
/// Requests to the docs site per lookup, redirects included.
const MAX_SITE_REQUESTS: usize = 30;
const MAX_PAGE_BYTES: usize = 1024 * 1024;
const MAX_NOT_READ: usize = 8;
/// Links taken from one `llms.txt`.
const MAX_LINKS: usize = 5_000;
/// Pages named for a reader to open when the answer is weak.
const MAX_OTHER_PAGES: usize = 15;

type NotRead = Vec<String>;

/// What stays the same for every search in one project.
#[derive(Clone, Default)]
struct Project {
    repo: String,
    html_url: String,
    readme: Option<DocPage>,
    /// Paths of the docs files in the repository, README left out.
    files: Vec<String>,
    indexes: Vec<DocPage>,
    links: Vec<Link>,
    statuses: Vec<BackendStatus>,
    not_read: NotRead,
}

#[derive(Clone, Debug, PartialEq)]
struct Link {
    title: String,
    url: String,
    about: String,
}

/// What was read lately, so a second search in a project, or the next page of
/// an answer, does not fetch it again. Newest at the back.
#[derive(Default)]
pub(crate) struct Recent {
    projects: VecDeque<(String, Instant, Arc<Project>)>,
    pages: VecDeque<(String, Instant, DocPage)>,
    answers: VecDeque<(String, Instant, Arc<Answer>)>,
}

struct Answer {
    found: DocMatches,
    /// Known pages without a passage in `found`: unread ones first, by name.
    rest: Vec<OtherPage>,
    statuses: Vec<BackendStatus>,
    not_read: NotRead,
    partial: bool,
}

const KEEP_FOR: Duration = Duration::from_secs(600);
const KEEP_PROJECTS: usize = 16;
/// They hold their own copy of the text, and a forgotten one is made again.
const KEEP_ANSWERS: usize = 6;
const KEEP_PAGES: usize = 1000;
const KEEP_PAGE_BYTES: usize = 32 * 1024 * 1024;

fn recall<T: Clone>(kept: &VecDeque<(String, Instant, T)>, key: &str) -> Option<T> {
    kept.iter().find(|(k, at, _)| k == key && at.elapsed() < KEEP_FOR).map(|(_, _, t)| t.clone())
}

fn keep<T>(kept: &mut VecDeque<(String, Instant, T)>, most: usize, key: String, value: T) {
    kept.retain(|(k, at, _)| *k != key && at.elapsed() < KEEP_FOR);
    if kept.len() >= most {
        kept.pop_front();
    }
    kept.push_back((key, Instant::now(), value));
}

pub(crate) async fn run(inner: &Inner, params: &FetchDocsParams) -> Result<EngineOutput, ToolError> {
    let input = serde_json::to_value(params).unwrap_or(Value::Null);
    let (owner, name) = split_repo(&params.repo).ok_or_else(|| ToolError::InvalidValue {
        field: "repo".into(),
        message: format!("repo `{}` is not in owner/name form", params.repo),
        input: input.clone(),
        correction: "use owner/name form, e.g. \"tokio-rs/tokio\"; call oss_search_repos if unsure".into(),
    })?;
    let query = DocQuery::new(&params.pattern, &input)?;
    let site = match params.docs_host.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
        Some(host) => Some(web_address(host).ok_or_else(|| ToolError::InvalidValue {
            field: "docs_host".into(),
            message: format!("`{host}` is not a web address"),
            input: input.clone(),
            correction: "pass a host or https address, e.g. docs.example.com".into(),
        })?),
        None => None,
    };
    if site.as_deref().is_some_and(on_forge) {
        return Err(ToolError::InvalidValue {
            field: "docs_host".into(),
            message: "a code host is not a docs site".into(),
            input,
            correction: "leave docs_host out: the docs in the repository are read anyway".into(),
        });
    }
    // `off:N~id`: the id names the list the cursor counts in.
    let cursor = match &params.cursor {
        None => None,
        Some(text) => {
            let (offset, id) = text.split_once('~').ok_or_else(|| malformed_cursor(text, &input))?;
            Some((cursor_offset(&Some(offset.to_string()), &input)?, id))
        }
    };

    let project_key = format!("{} {}", params.repo.to_ascii_lowercase(), site.as_deref().unwrap_or(""));
    let answer_key = format!("{project_key} {}", params.pattern);
    let kept = cursor.and_then(|_| recall(&inner.docs_read.lock().ok()?.answers, &answer_key));
    let answer = match kept {
        Some(answer) => answer,
        None => {
            let answer = Arc::new(look_up(inner, owner, name, site, &project_key, &query, &input).await?);
            if let Ok(mut recent) = inner.docs_read.lock() {
                keep(&mut recent.answers, KEEP_ANSWERS, answer_key, answer.clone());
            }
            answer
        }
    };
    inner.record("oss_fetch_docs", answer.statuses.clone());

    let id = list_id(&answer.found.rows);
    if cursor.is_some_and(|(_, of)| of != id) {
        return Err(ToolError::InvalidValue {
            field: "cursor".into(),
            message: "the docs were read again and gave another list, so this cursor no longer fits".into(),
            input,
            correction: "start again without cursor".into(),
        });
    }
    let page = answer.found.page(cursor.map_or(0, |(offset, _)| offset), params.limit);
    let with_id = |cursor: Option<String>| cursor.map(|c| format!("{c}~{id}"));
    let other_pages = (cursor.is_none() && answer.found.is_weak()).then(|| other_pages(&answer, page.results.len()));
    Ok(EngineOutput {
        other_pages: other_pages.flatten(),
        partial: answer.partial,
        next_cursor: with_id(page.next_cursor),
        end_cursor: with_id(page.end_cursor),
        statuses: Some(answer.statuses.clone()),
        not_read: answer.not_read.clone(),
        ..page
    })
}

/// Pages to open when the first `shown` passages do not answer: those with a
/// weaker passage, then `rest`.
fn other_pages(answer: &Answer, shown: usize) -> Option<OtherPages> {
    let page_of = |row: &Value| row["page"].as_str().unwrap_or_default().to_string();
    let (first, later) = answer.found.rows.split_at(shown);
    let mut seen: HashSet<String> = first.iter().map(page_of).collect();
    let with_passage = later.iter().filter(|row| row["source"] != "llms.txt").map(|row| OtherPage {
        title: row["heading"].as_str().and_then(|h| h.split(" > ").next()).map(str::to_string),
        page: page_of(row),
    });
    let mut pages: Vec<OtherPage> =
        with_passage.chain(answer.rest.iter().cloned()).filter(|p| seen.insert(p.page.clone())).collect();
    let known = pages.len();
    pages.retain(|p| p.page.len() <= 300);
    pages.truncate(MAX_OTHER_PAGES);
    for page in &mut pages {
        page.title = page.title.take().filter(|t| !t.is_empty()).map(|t| shorten(&t, 80));
    }
    (!pages.is_empty()).then(|| OtherPages {
        note: format!(
            "{} of {known} other known pages, best guess first. Open a path with oss_fetch_file; a web address needs a web fetch tool of your own",
            pages.len()
        ),
        pages,
    })
}

fn on_forge(url: &str) -> bool {
    let host = url.split('/').nth(2).unwrap_or("");
    is_known_forge(host.strip_prefix("www.").unwrap_or(host))
}

fn list_id(rows: &[Value]) -> String {
    let mut hasher = DefaultHasher::new();
    for row in rows {
        row.to_string().hash(&mut hasher);
    }
    format!("{:08x}", hasher.finish() as u32)
}

async fn look_up(
    inner: &Inner,
    owner: &str,
    name: &str,
    site: Option<String>,
    project_key: &str,
    query: &DocQuery,
    input: &Value,
) -> Result<Answer, ToolError> {
    let by = Instant::now() + LOOKUP_TIME;
    let site_budget = RequestBudget::new(MAX_SITE_REQUESTS);
    let kept = inner.docs_read.lock().ok().and_then(|recent| recall(&recent.projects, project_key));
    let project = match kept {
        Some(project) => project,
        None => {
            let project = Arc::new(open_project(inner, owner, name, site, &site_budget, by, input).await?);
            let complete = project.statuses.iter().all(|s| s.status == BackendState::Ok);
            if complete && let Ok(mut recent) = inner.docs_read.lock() {
                keep(&mut recent.projects, KEEP_PROJECTS, project_key.to_string(), project.clone());
            }
            project
        }
    };

    let files = rank_files(&project.files, query);
    let mut bulk = inner.github_content.has_token().await;
    let first = if bulk { BULK_ROUNDS[0] } else { ROUNDS[0].0 };
    let links = rank_links(&project.links, &files[..files.len().min(first)], query);
    let mut unread_files = files.clone();
    let budgets = Budgets {
        files: RequestBudget::new(MAX_FILE_REQUESTS),
        api: AtomicUsize::new(MAX_API_FILES),
        site: site_budget,
    };
    let mut not_read = Vec::new();
    let mut unopened = HashSet::new();
    let mut statuses = project.statuses.clone();
    let mut pages: Vec<DocPage> = project.readme.iter().chain(&project.indexes).cloned().collect();
    let mut links_asked = 0;
    let mut failed: [Vec<String>; 2] = Default::default();
    let mut found = DocMatches::default();
    for (round, (more_files, more_links)) in ROUNDS.into_iter().enumerate() {
        let more_files = if bulk { BULK_ROUNDS[round] } else { more_files };
        let mut some_files: Vec<&String> = unread_files.drain(..unread_files.len().min(more_files)).collect();
        // First only pages that are named like the search.
        let some_links: Vec<&Link> = links[links_asked..]
            .iter()
            .take(more_links)
            .take_while(|(score, _)| round > 0 || *score > 0.0)
            .map(|(_, link)| *link)
            .collect();
        if round > 0 && some_files.is_empty() && some_links.is_empty() {
            break;
        }
        links_asked += some_links.len();
        let from_repo = async {
            let mut read = Vec::new();
            if bulk {
                let (pages, left, all_answered) = read_many(inner, &project, some_files, by).await;
                let few = if all_answered { ROUNDS[round].0 } else { ROUNDS[round].0.saturating_sub(pages.len()) };
                read.extend(pages.into_iter().map(Ok));
                bulk = all_answered;
                some_files = left;
                // Without the big requests only the best few are read.
                unread_files.splice(..0, some_files.drain(some_files.len().min(few)..));
            }
            let one_by_one = some_files.iter().map(|path| read_file(inner, &project, path, &budgets, by));
            read.extend(in_parallel(one_by_one).await);
            read
        };
        let from_site = in_parallel(some_links.iter().map(|link| read_link(inner, link, &budgets.site, by)));
        let (from_repo, from_site) = tokio::join!(from_repo, from_site);
        for (read, failed) in [from_repo, from_site].into_iter().zip(&mut failed) {
            for page in read {
                match page {
                    Ok(page) => pages.push(page),
                    Err((url, why)) => {
                        if matches!(why, PageError::Failed(_)) {
                            failed.push(why.to_string());
                        }
                        // Another tool may still open these.
                        if matches!(why, PageError::Failed(_) | PageError::Html) {
                            unopened.insert(url.clone());
                        }
                        not_read.push(format!("{url}: {why}"));
                    }
                }
            }
        }
        found = query.search(&project.repo, &pages);
        if found.on_topic && found.coverage >= COVERED || Instant::now() >= by {
            break;
        }
    }
    let files_asked = files.len() - unread_files.len();
    for (backend, asked, failed) in
        [("github-contents", files_asked, &failed[0]), ("docs-site", links_asked, &failed[1])]
    {
        if let (Some(why), Some(entry)) = (failed.first(), statuses.iter_mut().find(|s| s.backend == backend)) {
            let before = entry.detail.take().map(|d| format!("; {d}")).unwrap_or_default();
            let detail = format!("{} of {asked} pages failed, first: {why}{before}", failed.len());
            *entry = status::degraded(backend, detail);
        }
    }
    let tried = links[..links_asked].iter().filter(|(_, l)| unopened.contains(&l.url));
    let other_links: Vec<&Link> = tried.chain(&links[links_asked..]).map(|(_, l)| *l).collect();
    let read_pages = pages.iter().filter(|p| p.source != "llms.txt").map(|p| p.page.clone());
    let rest = by_name(&other_links, &unread_files, query)
        .into_iter()
        .chain(read_pages.map(|page| OtherPage { title: None, page }))
        .collect();
    let mut left_out = project.not_read.clone();
    let left = unread_files.len();
    if left > 0 {
        left_out.push(format!(
            "{left} of {} docs files in the repository: only the {files_asked} whose names fit the search best were read",
            files.len()
        ));
    }
    let left = links.len() - links_asked;
    if left > 0 {
        left_out.push(format!(
            "{left} of {} pages listed in llms.txt: only the {links_asked} whose names fit the search best were read",
            project.links.len()
        ));
    }
    let left = project.links.len() - links.len();
    if left > 0 {
        left_out.push(format!("{left} pages listed in llms.txt that are named like a docs file of the repository, or hold the whole docs at once"));
    }
    left_out.append(&mut not_read);
    let mut not_read = left_out;
    if not_read.len() > MAX_NOT_READ {
        let more = not_read.len() - (MAX_NOT_READ - 1);
        not_read.truncate(MAX_NOT_READ - 1);
        not_read.push(format!("{more} more pages"));
    }
    Ok(Answer {
        found,
        rest,
        partial: statuses.iter().any(|s| s.status != BackendState::Ok),
        statuses,
        not_read,
    })
}

/// What one lookup may still ask for.
struct Budgets {
    files: RequestBudget,
    api: AtomicUsize,
    site: RequestBudget,
}

async fn in_parallel<T>(work: impl Iterator<Item = impl Future<Output = T>>) -> Vec<T> {
    // Each future borrows the caller, so poll them all here instead of
    // spawning them.
    let mut work: Vec<_> = work.map(|f| (Box::pin(f), None)).collect();
    std::future::poll_fn(|cx| {
        let mut waiting = false;
        for (future, done) in &mut work {
            if done.is_none() {
                match future.as_mut().poll(cx) {
                    std::task::Poll::Ready(value) => *done = Some(value),
                    std::task::Poll::Pending => waiting = true,
                }
            }
        }
        if waiting { std::task::Poll::Pending } else { std::task::Poll::Ready(()) }
    })
    .await;
    work.into_iter().filter_map(|(_, done)| done).collect()
}

async fn asked_by<T>(by: Instant, work: impl Future<Output = oss_facade::Result<T>>) -> oss_facade::Result<T> {
    timeout_at(by, work).await.unwrap_or(Err(FacadeError::Timeout(LOOKUP_TIME)))
}

async fn page_by<T>(by: Instant, work: impl Future<Output = Result<T, PageError>>) -> Result<T, PageError> {
    let late = || PageError::Failed(format!("the lookup's {} seconds were over", LOOKUP_TIME.as_secs()));
    timeout_at(by, work).await.unwrap_or_else(|_| Err(late()))
}

// ------------------------------------------------------- opening a project

async fn open_project(
    inner: &Inner,
    owner: &str,
    name: &str,
    site: Option<String>,
    budget: &RequestBudget,
    by: Instant,
    input: &Value,
) -> Result<Project, ToolError> {
    let asked_repo = format!("{owner}/{name}");
    let lookup_url = format!("https://github.com/{asked_repo}");
    let (meta, meta_status) = match asked_by(by, inner.ecosystems.repository_lookup(&lookup_url)).await {
        Ok(Some(meta)) => (Some(meta), status::ok("ecosyste.ms")),
        Ok(None) => {
            let detail = "does not know this repository, so the project's site is unknown";
            (None, BackendStatus { detail: Some(detail.into()), ..status::ok("ecosyste.ms") })
        }
        Err(e) => (None, status::unavailable("ecosyste.ms", format!("{e}; the project's site is unknown"))),
    };
    // A renamed repository answers under its new name.
    let repo = meta.as_ref().and_then(|m| m.full_name.clone()).unwrap_or_else(|| asked_repo.clone());
    let html_url = meta.as_ref().and_then(|m| m.html_url.clone()).unwrap_or(lookup_url);
    let listed = meta.as_ref().and_then(|m| m.metadata.files.readme.clone());
    let site = site.or_else(|| meta.as_ref().and_then(|m| web_address(m.homepage.as_deref()?)));
    let site = site.filter(|url| !on_forge(url));

    let readme = async {
        match &listed {
            Some(path) => {
                // The file server costs no API request; the API also knows
                // private repositories.
                let budget = RequestBudget::new(5);
                let read = inner.pages.github_file(&inner.github_raw_base, &asked_repo, path, MAX_PAGE_BYTES, &budget);
                match page_by(by, read).await {
                    Ok(page) => return Ok(Some((path.clone(), Ok(page.text)))),
                    Err(why @ PageError::Refused(_)) => return Ok(Some((path.clone(), Err(why)))),
                    Err(_) => asked_by(by, inner.github_content.file_contents(owner, name, path, None)).await,
                }
            }
            // The listing may lag, so ask GitHub itself.
            None => asked_by(by, inner.github_content.readme(owner, name)).await,
        }
        .map(|file| file.map(|file| (file.path, Ok(file.text))))
    };
    let tree = asked_by(by, inner.github_content.tree(owner, name, "HEAD", true));
    let (readme, tree, (mut indexes, site_status, mut not_read)) =
        tokio::join!(readme, tree, read_indexes(inner, name, site.as_deref(), budget, by));

    // ecosyste.ms misses new and moved repositories; only GitHub can say that
    // there is none.
    let unknown = meta.is_none() && meta_status.status == BackendState::Ok;
    if unknown && matches!((&readme, &tree), (Ok(None), Ok(None))) {
        return Err(ToolError::NotFound {
            kind: "repo",
            name: asked_repo,
            input: input.clone(),
            correction: "call oss_search_repos to find the exact owner/name first".into(),
        });
    }

    let mut problems: Vec<String> = Vec::new();
    let mut done: Vec<String> = Vec::new();
    let mut failures = 0;
    let mut no_readme = false;
    let readme = match readme {
        Ok(Some((path, Err(why)))) => {
            not_read.push(format!("{html_url}/blob/HEAD/{}: {why}", encode_path(&path)));
            None
        }
        Ok(Some((path, Ok(text)))) => {
            done.push("read the README".into());
            Some(DocPage {
                url: format!("{html_url}/blob/HEAD/{}", encode_path(&path)),
                page: path,
                source: "readme",
                text,
                aside: false,
            })
        }
        Ok(None) => {
            match &listed {
                Some(path) => problems.push(format!("README `{path}` is listed by ecosyste.ms but not there")),
                None => no_readme = true,
            }
            None
        }
        Err(e) => {
            failures += 1;
            problems.push(format!("README: {e}"));
            None
        }
    };
    let mut paths: Vec<String> = Vec::new();
    match tree {
        Ok(Some(tree)) => {
            paths.extend(tree.entries.into_iter().filter(|e| e.kind == "blob").map(|e| e.path));
            if tree.truncated {
                // Ask for the usual docs folder by itself.
                let docs = asked_by(by, inner.github_content.tree(owner, name, "HEAD:docs", true)).await;
                if let Ok(Some(docs)) = docs {
                    let blobs = docs.entries.into_iter().filter(|e| e.kind == "blob");
                    paths.extend(blobs.map(|e| format!("docs/{}", e.path)));
                }
                not_read.push("docs files outside docs/ may be missing: GitHub cut the very long file list".into());
            }
        }
        Ok(None) => {}
        Err(e) => {
            failures += 1;
            problems.push(format!("list of docs files: {e}"));
        }
    }
    let readme_path = readme.as_ref().map(|r| r.page.clone());
    let mut seen = HashSet::new();
    let files: Vec<String> = paths
        .iter()
        .filter(|p| Some(*p) != readme_path.as_ref() && docs_weight(p) > 0.0 && seen.insert(p.as_str()))
        .cloned()
        .collect();
    // GitHub's own answer is the other source; the file list knows better.
    if no_readme && !paths.iter().any(|p| p.to_ascii_lowercase().starts_with("readme")) {
        done.push(format!("{repo} has no README"));
    }
    done.push(format!("{} docs files in the repository", files.len()));
    let left = paths.iter().filter(|p| Some(*p) != readme_path.as_ref() && is_prose(p) && docs_weight(p) == 0.0).count();
    if left > 0 {
        not_read.push(format!("text files that look like translations, change logs, legal texts, tests or copies: {left}"));
    }

    let mut project = Project { repo, html_url, readme, files, ..Project::default() };
    // An index kept in the repository serves when the site has none.
    if indexes.is_empty()
        && let Some(path) = paths
            .iter()
            .filter(|p| p.rsplit('/').next() == Some("llms.txt") && !skipped_folder(p))
            .min_by_key(|p| p.matches('/').count())
    {
        let budgets =
            Budgets { files: RequestBudget::new(5), api: AtomicUsize::new(1), site: RequestBudget::new(0) };
        match read_file(inner, &project, path, &budgets, by).await {
            Ok(page) => indexes.push(DocPage { source: "llms.txt", ..page }),
            Err((url, why)) => not_read.push(format!("{url}: {why}")),
        }
    }
    let mut seen = HashSet::new();
    let (mut links, mut elsewhere) = (Vec::new(), 0);
    for index in &indexes {
        // Links of an index in the repository belong to the project's site.
        let from_site = !index.url.starts_with("https://github.com/");
        let Some(base) = (if from_site { Some(index.url.as_str()) } else { site.as_deref() }) else { continue };
        let mut listed = index_links(base, &index.text);
        if listed.len() > MAX_LINKS {
            listed.truncate(MAX_LINKS);
            not_read.push(format!("links of {} after the first {MAX_LINKS}", index.url));
        }
        for link in listed {
            if !seen.insert(link.url.clone()) || indexes.iter().any(|i| i.url == link.url) {
                continue;
            }
            if same_site(base, &link.url) && is_public_page(&link.url) {
                links.push(link);
            } else {
                elsewhere += 1;
            }
        }
    }
    if elsewhere > 0 {
        not_read.push(format!("{elsewhere} links in llms.txt that leave the project's site or have an unsafe address"));
    }
    let detail = problems.iter().chain(&done).cloned().collect::<Vec<_>>().join("; ");
    let github = match (problems.is_empty(), failures) {
        (true, _) => status::ok_with("github-contents", detail),
        (false, 2) => status::unavailable("github-contents", detail),
        (false, _) => status::degraded("github-contents", detail),
    };
    project.statuses = [Some(meta_status), Some(github), site_status].into_iter().flatten().collect();
    project.indexes = indexes;
    project.links = links;
    project.not_read = not_read;
    Ok(project)
}

/// The `llms.txt` files of a site: beside its address, under `/docs`, or else
/// at the root of its host. Many projects may share a host, so an index at the
/// root counts only when it names this one.
async fn read_indexes(
    inner: &Inner,
    project: &str,
    site: Option<&str>,
    budget: &RequestBudget,
    by: Instant,
) -> (Vec<DocPage>, Option<BackendStatus>, NotRead) {
    let Some(site) = site else { return (Vec::new(), None, Vec::new()) };
    let base = site.trim_end_matches('/');
    let base = base.strip_suffix("/index.html").unwrap_or(base);
    let root = base.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
    let read = |url: String| async move {
        page_by(by, inner.pages.get(&url, MAX_PAGE_BYTES, budget)).await.map_err(|why| (url, why))
    };
    let mut read_so_far =
        in_parallel([format!("{base}/llms.txt"), format!("{base}/docs/llms.txt")].map(read).into_iter()).await;
    if root != base && read_so_far.iter().all(Result::is_err) {
        let at_root = read(format!("{root}/llms.txt")).await;
        let names_it = |text: &str| {
            let words = |t: &str| format!(" {} ", t.to_lowercase().replace(|c: char| !c.is_alphanumeric(), " "));
            words(text).contains(&words(project))
        };
        read_so_far.push(at_root.and_then(|page| {
            if names_it(&page.text) { Ok(page) } else { Err((format!("{root}/llms.txt"), PageError::NotFound)) }
        }));
    }
    let mut found: Vec<DocPage> = Vec::new();
    let (mut failed, mut not_read) = (None, Vec::new());
    for one in read_so_far {
        match one {
            Ok(page) if found.iter().any(|f| f.url == page.url) => {}
            Ok(page) => found.push(DocPage {
                page: page.url.clone(),
                url: page.url,
                source: "llms.txt",
                text: page.text,
                aside: false,
            }),
            // A site without the file often answers with a web page instead.
            Err((_, PageError::NotFound | PageError::Html)) => {}
            Err((url, why)) => {
                if matches!(why, PageError::Failed(_)) {
                    failed = Some(format!("{url}: {why}"));
                }
                not_read.push(format!("{url}: {why}"));
            }
        }
    }
    let status = if let Some(page) = found.first() {
        status::ok_with("docs-site", format!("read {}", page.url))
    } else if let Some(why) = failed {
        status::unavailable("docs-site", why)
    } else if not_read.is_empty() {
        not_read.push(format!("the site {site}: no llms.txt about this project was found there, and web pages are not read"));
        status::ok_with("docs-site", format!("no llms.txt about this project at {site}"))
    } else {
        status::ok_with("docs-site", "its llms.txt was not read, see not_read")
    };
    (found, Some(status), not_read)
}

/// The links of an `llms.txt`: `- [title](address): description`.
fn index_links(base: &str, text: &str) -> Vec<Link> {
    let mut found = Vec::new();
    for line in text.lines() {
        let mut rest = line;
        while found.len() <= MAX_LINKS && let Some((before, after)) = rest.split_once("](") {
            let Some((address, tail)) = after.split_once(')') else { break };
            let title = before.rsplit_once('[').map_or(before, |(_, t)| t);
            // Data files and site searches are no pages to read.
            let path = address.split(['?', '#']).next().unwrap_or("");
            let is_page = !address.starts_with('#')
                && address.len() <= 1_000
                && !address.contains(char::is_whitespace)
                && ![".json", ".xml", ".yaml", ".yml", ".zip", ".pdf", ".png", ".svg"].iter().any(|e| path.ends_with(e))
                && !address.contains("?q=");
            if is_page && let Some(url) = follow_link(base, address).filter(|u| u.starts_with("https://")) {
                // No more than a sentence or two: every link of a line looks at
                // the text after it.
                let about: String = tail.chars().take(400).take_while(|c| *c != '[').collect();
                let about = about.trim_start_matches([':', ' ', '-']).trim_end().to_string();
                found.push(Link { title: title.chars().take(200).collect(), url, about });
            }
            rest = tail;
        }
    }
    found
}

// --------------------------------------------------------- choosing pages

const DOCS_FOLDERS: &[&str] = &[
    "docs", "doc", "documentation", "content", "guide", "guides", "website", "site", "book", "manual",
    "reference", "learn", "tutorial", "tutorials", "handbook", "wiki",
];
const SKIPPED_FOLDERS: &[&str] = &[
    "node_modules", "vendor", "third_party", "third-party", "__tests__", "testdata", "__fixtures__",
    "snapshots", "versioned_docs", "changelogs", "_includes",
];
/// Skipped too, except below a docs folder: `docs/test/` is about testing, and
/// `doc/build/` can hold the pages themselves.
const SKIPPED_OUTSIDE_DOCS: &[&str] =
    &["test", "tests", "fixtures", "dist", "build", "target", "templates", "deps", "extern", "external"];
const SKIPPED_NAMES: &[&str] = &[
    "changelog", "changes", "license", "licence", "code_of_conduct", "code-of-conduct", "contributors",
    "authors", "claude", "pull_request_template", "issue_template",
];
/// Below a docs folder these are topics.
const SKIPPED_NAMES_OUTSIDE_DOCS: &[&str] =
    &["history", "releases", "contributing", "security", "governance", "agents"];
/// Folders and name endings of translations, by the codes projects use.
const LANGUAGES: &[&str] = &[
    "ar", "az", "bn", "cn", "cs", "de", "es", "fa", "fr", "he", "hi", "hu", "id", "it", "ja", "jp", "ko",
    "kr", "nl", "pl", "pt", "pt-br", "ro", "ru", "sv", "th", "tr", "tw", "uk", "ur", "uz", "vi", "yo",
    "zh", "zh-cn", "zh-hans", "zh-hant", "zh-tw", "zh_cn", "zh_tw", "pt_br",
];
/// Those that hardly end a file name for another reason.
const CLEAR_LANGUAGES: &[&str] = &["cn", "ja", "jp", "ko", "kr", "ru", "zh"];
/// Folders of translations, or pages about translating when nothing is below.
const TRANSLATIONS: &[&str] = &["i18n", "locales", "locale", "translations"];

/// Folders and file names of pages that mention much and explain little.
const ASIDES: &[&str] = &[
    "blog", "posts", "news", "newsfragments", "rfcs", "rfc", "proposals", "releases", "release-notes",
    "releasenotes", "whatsnew", "whats-new", "historical-notes", "customers", "customer-stories",
    "contributing", "contribute", "governance", "case-studies", "pricing", "events", "webinars", "legal", "careers", "press",
];

fn is_aside(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.split('/').any(|part| ASIDES.contains(&part.split('.').next().unwrap_or(part)))
}

fn skipped_folder(path: &str) -> bool {
    let folders = path.rsplit_once('/').map_or("", |(folders, _)| folders).to_ascii_lowercase();
    let mut in_docs = false;
    let last = folders.split('/').count() - 1;
    folders.split('/').enumerate().any(|(i, f)| {
        in_docs |= DOCS_FOLDERS.contains(&f);
        if TRANSLATIONS.contains(&f) && (!in_docs || i < last) {
            return true;
        }
        (!in_docs && SKIPPED_OUTSIDE_DOCS.contains(&f))
            || SKIPPED_FOLDERS.contains(&f) || LANGUAGES.contains(&f) || f.starts_with("changelog") || (f.starts_with('.') && f.len() > 1)
    })
}

fn is_prose(path: &str) -> bool {
    let ext = path.rsplit_once('.').map_or("", |(_, ext)| ext).to_ascii_lowercase();
    ["md", "mdx", "markdown", "rst", "adoc", "asciidoc"].contains(&ext.as_str())
}

/// How likely a repository file is documentation; 0 = it is not.
fn docs_weight(path: &str) -> f64 {
    let lower = path.to_ascii_lowercase();
    let (folders, file) = lower.rsplit_once('/').unwrap_or(("", &lower));
    let Some((stem, ext)) = file.rsplit_once('.') else { return 0.0 };
    let in_docs = folders.split('/').any(|f| DOCS_FOLDERS.contains(&f));
    let text = is_prose(path)
        || (ext == "txt" && in_docs && !stem.starts_with("llms") && !stem.contains("requirements"));
    // `request-id` and `two-fa` are no translations, `guide.id` and
    // `readme-id` are.
    let translated = LANGUAGES.iter().any(|l| {
        let before = stem.strip_suffix(l).unwrap_or("");
        before.ends_with('.')
            || before.ends_with(['-', '_']) && (l.len() > 2 || CLEAR_LANGUAGES.contains(l) || before.starts_with("readme"))
    });
    let skipped = SKIPPED_NAMES.contains(&stem) || (!in_docs && SKIPPED_NAMES_OUTSIDE_DOCS.contains(&stem));
    if !text || skipped_folder(path) || skipped || translated {
        return 0.0;
    }
    let aside = is_aside(path) || folders.split('/').any(|f| ["errors", "examples"].contains(&f));
    match (in_docs, aside) {
        (_, true) => 0.4,
        (true, false) => 1.0,
        (false, false) => 0.6,
    }
}

/// Name and folder of a page say most; its whole path says a little.
fn name_parts(path: &str) -> String {
    let path = path.rsplit_once('.').filter(|(_, ext)| ext.len() <= 8).map_or(path, |(stem, _)| stem);
    let mut last: Vec<&str> = path.trim_end_matches('/').rsplit('/').collect();
    if ["index", "readme", "_index", "page"].contains(&last[0].to_ascii_lowercase().as_str()) {
        last.remove(0);
    }
    last.into_iter().take(2).collect::<Vec<_>>().join(" ")
}

/// The docs files, the one named most like the search first.
fn rank_files<'a>(files: &'a [String], query: &DocQuery) -> Vec<&'a String> {
    let names: Vec<(String, String)> = files.iter().map(|p| (name_parts(p), p.clone())).collect();
    let mut order: Vec<(f64, &String)> =
        query.score_names(&names).iter().zip(files).map(|(s, p)| (s * docs_weight(p), p)).collect();
    // Without a match in the name, the general pages come first.
    let depth = |p: &String| (docs_weight(p) < 1.0, p.matches('/').count(), p.len());
    order.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| depth(a.1).cmp(&depth(b.1))));
    order.into_iter().map(|(_, p)| p).collect()
}

fn link_path(link: &Link) -> &str {
    link.url.splitn(4, '/').nth(3).unwrap_or("")
}

/// Links and files together, the one named most like the search first.
fn by_name(links: &[&Link], files: &[&String], query: &DocQuery) -> Vec<OtherPage> {
    let of_links = links.iter().map(|l| link_names(l));
    let names: Vec<(String, String)> =
        of_links.chain(files.iter().map(|p| (name_parts(p), p.to_string()))).collect();
    let weights = links
        .iter()
        .map(|l| if is_aside(link_path(l)) { 0.4 } else { 1.0 })
        .chain(files.iter().map(|p| docs_weight(p)));
    let pages = links
        .iter()
        .map(|l| OtherPage { title: Some(l.title.clone()), page: l.url.clone() })
        .chain(files.iter().map(|p| OtherPage { title: None, page: p.to_string() }));
    let mut order: Vec<(f64, OtherPage)> =
        query.score_names(&names).into_iter().zip(weights).map(|(s, w)| s * w).zip(pages).collect();
    order.sort_by(|a, b| b.0.total_cmp(&a.0));
    order.into_iter().map(|(_, page)| page).collect()
}

fn link_names(link: &Link) -> (String, String) {
    (format!("{} {}", link.title, name_parts(link_path(link))), link.about.clone())
}

/// The pages of an index, best name first, without those that are read from
/// the repository already.
fn rank_links<'a>(links: &'a [Link], files: &[&String], query: &DocQuery) -> Vec<(f64, &'a Link)> {
    // `1.setup/2.pool` in the repository is `setup/pool` on the site, but `v1`
    // and `v2` differ.
    let plain = |path: &str| -> String {
        let name = name_parts(path).to_lowercase();
        let parts = name.split(' ').map(|part| part.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.'));
        parts.flat_map(str::chars).filter(|c| c.is_alphanumeric()).collect()
    };
    let from_repo: HashSet<String> = files.iter().map(|p| plain(p)).collect();
    let names: Vec<(String, String)> = links.iter().map(link_names).collect();
    let mut order: Vec<(f64, &Link)> = query
        .score_names(&names)
        .into_iter()
        .zip(links)
        .map(|(s, l)| (if is_aside(link_path(l)) { s * 0.4 } else { s }, l))
        .filter(|(_, l)| !from_repo.contains(&plain(link_path(l))))
        // Everything in one file: megabytes, and the pages are listed anyway.
        .filter(|(_, l)| !l.url.contains("llms-full"))
        .collect();
    order.sort_by(|a, b| b.0.total_cmp(&a.0));
    order
}

// ----------------------------------------------------------- reading pages

type ReadPage = Result<DocPage, (String, PageError)>;

async fn remembered(
    inner: &Inner,
    url: &str,
    read: impl Future<Output = Result<DocPage, PageError>>,
) -> ReadPage {
    let kept = inner.docs_read.lock().ok().and_then(|recent| recall(&recent.pages, url));
    if let Some(page) = kept {
        return Ok(page);
    }
    let page = read.await.map_err(|why| (url.to_string(), why))?;
    if let Ok(mut recent) = inner.docs_read.lock() {
        remember(&mut recent.pages, url, page.clone());
    }
    Ok(page)
}

fn remember(pages: &mut VecDeque<(String, Instant, DocPage)>, url: &str, page: DocPage) {
    keep(pages, KEEP_PAGES, url.to_string(), page);
    let mut bytes: usize = pages.iter().map(|(_, _, p)| p.text.len()).sum();
    while bytes > KEEP_PAGE_BYTES && let Some((_, _, oldest)) = pages.pop_front() {
        bytes -= oldest.text.len();
    }
}

fn file_url(project: &Project, path: &str) -> String {
    format!("{}/blob/HEAD/{}", project.html_url, encode_path(path))
}

fn docs_file(project: &Project, path: &str, text: String) -> DocPage {
    DocPage { page: path.to_string(), url: file_url(project, path), source: "docs folder", text, aside: is_aside(path) }
}

/// Reads files a hundred per request. Also gives the files it did not get and
/// whether every request was answered.
async fn read_many<'a>(
    inner: &Inner,
    project: &Project,
    paths: Vec<&'a String>,
    by: Instant,
) -> (Vec<DocPage>, Vec<&'a String>, bool) {
    let Some((owner, name)) = split_repo(&project.repo) else { return (Vec::new(), paths, false) };
    let (mut pages, mut wanted) = (Vec::new(), Vec::new());
    if let Ok(recent) = inner.docs_read.lock() {
        for path in paths {
            match recall(&recent.pages, &file_url(project, path)) {
                Some(page) => pages.push(page),
                None => wanted.push(path),
            }
        }
    } else {
        wanted = paths;
    }
    let requests = wanted.chunks(TEXTS_PER_REQUEST).map(|some| async move {
        let paths: Vec<&str> = some.iter().map(|p| p.as_str()).collect();
        (some, asked_by(by, inner.github_content.texts(owner, name, &paths)).await)
    });
    let answers = in_parallel(requests).await;
    let (mut left, mut all_answered) = (Vec::new(), true);
    for (some, answer) in answers {
        let texts = answer.unwrap_or_else(|_| {
            all_answered = false;
            Vec::new()
        });
        let mut texts = texts.into_iter();
        for path in some {
            match texts.next().flatten() {
                Some(text) => {
                    let page = docs_file(project, path, text);
                    if let Ok(mut recent) = inner.docs_read.lock() {
                        remember(&mut recent.pages, &page.url, page.clone());
                    }
                    pages.push(page);
                }
                None => left.push(*path),
            }
        }
    }
    (pages, left, all_answered)
}

async fn read_file(
    inner: &Inner,
    project: &Project,
    path: &str,
    budgets: &Budgets,
    by: Instant,
) -> ReadPage {
    let url = file_url(project, path);
    remembered(inner, &url, async {
        let read = inner.pages.github_file(&inner.github_raw_base, &project.repo, path, MAX_PAGE_BYTES, &budgets.files);
        let read = page_by(by, read).await.map(|page| page.text);
        let text = match (read, split_repo(&project.repo)) {
            // Busy, or a private repository: the API may still have it.
            (Err(why @ (PageError::Failed(_) | PageError::NotFound)), Some((owner, name)))
                if budgets.api.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() =>
            {
                match asked_by(by, inner.github_content.file_contents(owner, name, path, None)).await {
                    Ok(Some(file)) => file.text,
                    _ => return Err(why),
                }
            }
            (read, _) => read?,
        };
        Ok(docs_file(project, path, text))
    })
    .await
}

async fn read_link(inner: &Inner, link: &Link, budget: &RequestBudget, by: Instant) -> ReadPage {
    remembered(inner, &link.url, async {
        let last = link.url.rsplit('/').next().unwrap_or("");
        let is_text = [".md", ".mdx", ".txt", ".markdown", ".rst"].iter().any(|e| last.ends_with(e));
        // Many sites give the text of a page under its address plus `.md`.
        let mut read = Err(PageError::NotFound);
        // `docs.zorb.example/x` may have moved to `zorb.example/docs/x`.
        let on_its_site = |url: &str| same_site(&link.url, url) || same_site(url, &link.url);
        // The site's front page has no name to add it to: `zorb.example.md`
        // would be somebody else's host.
        if !is_text && !link_path(link).trim_matches('/').is_empty() {
            let text_form = format!("{}.md", link.url.trim_end_matches('/').trim_end_matches(".html"));
            read = page_by(by, inner.pages.get(&text_form, MAX_PAGE_BYTES, budget)).await;
            if read.as_ref().is_ok_and(|page| !on_its_site(&page.url)) {
                read = Err(PageError::NotFound);
            }
        }
        if matches!(read, Err(PageError::NotFound | PageError::Html)) {
            read = page_by(by, inner.pages.get(&link.url, MAX_PAGE_BYTES, budget)).await;
        }
        let page = read?;
        if !on_its_site(&page.url) {
            return Err(PageError::Refused(format!("it leads to another site, {}", page.url)));
        }
        let aside = is_aside(link_path(link));
        Ok(DocPage { page: page.url.clone(), url: page.url, source: "docs site", text: page.text, aside })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docs_files_are_told_from_the_rest() {
        for path in ["docs/a.md", "axum/src/docs/routing/with_state.md", "src/content/learn/x.md", "doc/usage.rst", "docs/faq.txt", "doc/build/orm/x.rst", "docs/test/mocks.md", "docs/security.md", "docs/agents.md", "docs/request-id.md", "docs/user_id.md", "docs/topics/i18n/index.txt", "docs/i18n/index.md"] {
            assert_eq!(docs_weight(path), 1.0, "{path}");
        }
        assert_eq!(docs_weight("packages/zorb/README.md"), 0.6);
        for path in ["docs/blog/one.md", "docs/releases/5.0.txt", "NEWS.md"] {
            assert_eq!(docs_weight(path), 0.4, "{path}");
        }
        for path in [
            "src/main.rs", "CHANGELOG.md", "docs/changelog.md", "docs/zh/a.md", "docs/a.zh-cn.md", "README_ja.md", "README-id.md", "docs/a.it.md", "SECURITY.md", "website/i18n/xx/a.md", "i18n/a.md",
            "node_modules/x/README.md", "tests/docs/a.md", "deps/x/README.md", ".github/x.md", "requirements.txt",
            "docs/requirements.txt", "changelog/12.bugfix.rst", "docs/llms.txt", "docs/versioned_docs/a.md",
        ] {
            assert_eq!(docs_weight(path), 0.0, "{path}");
        }
    }

    #[test]
    fn links_of_an_index_are_read() {
        let text = "# Zorb\n> [Home](https://zorb.example/)\n- [Setup](/setup.md): how to start\n- [Pool](pool) and [Top](#top)\n- [Mail](mailto:a@zorb.example)\n- [Bad](x y)\n";
        let links = index_links("https://zorb.example/docs/llms.txt", text);
        let found: Vec<_> = links.iter().map(|l| (l.title.as_str(), l.url.as_str(), l.about.as_str())).collect();
        assert_eq!(found, [
            ("Home", "https://zorb.example/", ""),
            ("Setup", "https://zorb.example/setup.md", "how to start"),
            ("Pool", "https://zorb.example/docs/pool", "and"),
        ]);
    }

    /// This took over two gigabytes for 128 KB.
    #[test]
    fn an_index_made_to_blow_up_stays_small() {
        let text = "](a)".repeat(250_000);
        let links = index_links("https://zorb.example/llms.txt", &text);
        assert_eq!(links.len(), MAX_LINKS + 1);
        assert!(links.iter().map(|l| l.title.len() + l.url.len() + l.about.len()).sum::<usize>() < 4_000_000);
    }

    #[test]
    fn names_choose_the_files() {
        let mut files: Vec<String> = (0..50).map(|i| format!("docs/topic{i}.md")).collect();
        files.push("docs/concepts/validators/index.md".into());
        files.push("docs/blog/validators.md".into());
        let query = DocQuery::new("field validation", &Value::Null).unwrap();
        let ranked = rank_files(&files, &query);
        assert_eq!(ranked.len(), 52);
        assert_eq!(ranked[..2], ["docs/concepts/validators/index.md", "docs/blog/validators.md"]);
        let link = |url: &str| Link { title: "Validators".into(), url: url.into(), about: String::new() };
        let links = [
            link("https://zorb.example/concepts/validators/"),
            link("https://zorb.example/llms-full.txt"),
            link("https://zorb.example/api/validators.md"),
        ];
        let ranked = rank_links(&links, &ranked[..2], &query);
        assert_eq!(ranked.iter().map(|(_, l)| l.url.as_str()).collect::<Vec<_>>(), ["https://zorb.example/api/validators.md"]);
    }
}
