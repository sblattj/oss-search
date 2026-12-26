//! The line of a file that matches a probe, as a code search row shows it.
//!
//! The sources differ in what they send. Sourcegraph and grep.app send lines
//! with their numbers. GitHub sends parts of the file without numbers, and not
//! always the part that matches. grep.app counts the lines of its own copy,
//! often older than the file it links to. So the rows about to be shown that
//! lack a line or a sure number are looked up in the file itself, all at once
//! and within [`LOOKUP_TIME`]. What is still not sure then is said in the row.

use std::sync::Arc;
use std::time::Duration;

use oss_core::CodeSearchMode;
use oss_facade::{Hit, RawFileClient};
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Time all lookups of one page get together.
pub(crate) const LOOKUP_TIME: Duration = Duration::from_secs(2);
const LOOKUPS_AT_ONCE: usize = 16;
/// Files of one repository tried for its sample line.
const FILES_PER_REPO: usize = 3;
/// Longest line shown, in characters.
const SHOWN: usize = 200;
/// What of that may come before the match in a longer line.
const BEFORE_MATCH: usize = 60;
/// Holds what to look up until the page is cut. Never in an answer.
pub(crate) const LOOKUP_KEY: &str = "_lookup";

pub(crate) const MAY_HAVE_MOVED: &str = "line may have moved";

/// A probe and what it finds. Case does not count, as at the sources.
pub(crate) struct Probe {
    /// As the caller wrote it.
    pub text: String,
    /// Without the slashes or quotes around it.
    pub pattern: String,
    pub is_regex: bool,
    finds: Regex,
}

impl Probe {
    pub fn new(text: &str) -> Result<Self, regex::Error> {
        let (pattern, is_regex) = oss_core::probe_pattern(text);
        let finds = if is_regex { pattern.to_string() } else { regex::escape(pattern) };
        Ok(Self {
            text: text.to_string(),
            pattern: pattern.to_string(),
            is_regex,
            finds: RegexBuilder::new(&finds).case_insensitive(true).build()?,
        })
    }

    /// Several words, searched as one text.
    pub fn is_phrase(&self) -> bool {
        !self.is_regex && self.pattern.trim().contains(char::is_whitespace)
    }

    /// The line as a row shows it.
    pub fn show(&self, line: &str) -> String {
        around(line, self.finds.find(line).map_or(0, |found| found.start()))
    }

    fn first_match<'a>(
        &self,
        lines: impl Iterator<Item = (Option<u64>, &'a str)>,
    ) -> Option<Line> {
        self.matches(lines).next()
    }

    fn matches<'a>(
        &self,
        lines: impl Iterator<Item = (Option<u64>, &'a str)>,
    ) -> impl Iterator<Item = Line> {
        lines.filter_map(|(number, line)| {
            let at = self.finds.find(line)?.start();
            Some(Line { number, text: around(line, at) })
        })
    }
}

/// The line without its indent; of a long one the part around the match.
fn around(line: &str, at: usize) -> String {
    let indent = line.len() - line.trim_start().len();
    let line = line.trim();
    let length = line.chars().count();
    if length <= SHOWN {
        return line.to_string();
    }
    let at = at.saturating_sub(indent).min(line.len());
    let before = line[..at].chars().count();
    let from = before.saturating_sub(BEFORE_MATCH).min(length - SHOWN);
    let shown: String = line.chars().skip(from).take(SHOWN).collect();
    let cut = |is_cut: bool| if is_cut { "..." } else { "" };
    format!("{}{shown}{}", cut(from > 0), cut(from + SHOWN < length))
}

#[derive(Debug, Clone, PartialEq)]
struct Line {
    number: Option<u64>,
    text: String,
}

/// What there is to show for a probe in one file.
#[derive(Debug, Clone)]
pub(crate) struct Evidence {
    probe: String,
    line: Option<Line>,
    /// The number is that of the linked file, not of another version of it.
    sure: bool,
}

impl Evidence {
    pub fn new(probe: &Probe, hit: &Hit) -> Self {
        let numbered = hit.lines.iter().map(|l| (Some(l.number), l.text.as_str()));
        let line = probe
            .first_match(numbered)
            .or_else(|| probe.first_match(hit.snippet.lines().map(|l| (None, l))));
        Self { probe: probe.text.clone(), line, sure: hit.url.as_deref().is_some_and(names_a_commit) }
    }

    /// The best is the least: a line with a sure number, with a number, a line,
    /// nothing.
    pub fn rank(&self) -> u8 {
        match &self.line {
            Some(Line { number: Some(_), .. }) if self.sure => 0,
            Some(Line { number: Some(_), .. }) => 1,
            Some(_) => 2,
            None => 3,
        }
    }

    fn write(&self, row: &mut Value, mode: CodeSearchMode, path: &str, nothing: &str) {
        let note = match &self.line {
            Some(Line { number: Some(_), .. }) if self.sure => None,
            Some(Line { number: Some(_), .. }) => Some(MAY_HAVE_MOVED),
            Some(_) => Some("line number unknown"),
            None => Some(nothing),
        };
        let number = self.line.as_ref().and_then(|l| l.number);
        let text = self.line.as_ref().map(|l| l.text.as_str());
        match mode {
            CodeSearchMode::Repos => {
                let place = match (number, note) {
                    (Some(number), None) => format!("{path}:{number}"),
                    (Some(number), Some(note)) => format!("{path}:{number} ({note})"),
                    (None, Some(note)) => format!("{path} ({note})"),
                    (None, None) => path.to_string(),
                };
                let text = text.map(|t| format!(" {t}")).unwrap_or_default();
                row["sample_evidence"] = json!(format!("{place}{text} <- probe '{}'", self.probe));
            }
            CodeSearchMode::Snippets => {
                row["locator"] = match number {
                    Some(number) => json!(format!("{path}:{number}")),
                    None => json!(path),
                };
                row["probe"] = json!(self.probe);
                row["match_line"] = json!(number);
                row["snippet"] = json!(text);
                match note {
                    Some(note) => row["note"] = json!(note),
                    None => {
                        row.as_object_mut().map(|row| row.remove("note"));
                    }
                }
            }
        }
    }
}

/// A file a row is about.
pub(crate) struct FileEvidence<'a> {
    pub path: &'a str,
    pub url: Option<&'a str>,
    pub evidence: &'a Evidence,
    /// Every probe it was found for.
    pub probes: Vec<&'a str>,
}

const NOT_SENT: &str = "matching line not shown: the source sent another part of the file";
const NOT_IN_FILE: &str = "matching line not shown: no single line of the file has exactly this text";

/// Writes the evidence of the best file into a row, and remembers what to look
/// up if that lacks something. `files` comes in the order of the matches.
pub(crate) fn write(row: &mut Value, mode: CodeSearchMode, mut files: Vec<FileEvidence>) {
    files.sort_by_key(|file| file.evidence.rank());
    let Some(best) = files.first() else { return };
    best.evidence.write(row, mode, best.path, NOT_SENT);
    if best.evidence.rank() > 0 {
        let files: Vec<Value> = files
            .iter()
            .filter_map(|file| {
                // The probe already shown first, to give its line the number.
                let mut probes = vec![file.evidence.probe.as_str()];
                probes.extend(file.probes.iter().filter(|p| **p != file.evidence.probe));
                Some(json!({ "path": file.path, "url": file.url?, "probes": probes }))
            })
            .take(FILES_PER_REPO)
            .collect();
        let line = best.evidence.line.as_ref();
        row[LOOKUP_KEY] = json!({
            "files": files,
            "text": line.map(|line| &line.text),
            "number": line.and_then(|line| line.number),
        });
    }
}

/// Completes the rows of a page.
pub(crate) async fn look_up(raw: &RawFileClient, rows: &mut [Value], mode: CodeSearchMode) {
    let deadline = tokio::time::Instant::now() + LOOKUP_TIME;
    let turns = Arc::new(Semaphore::new(LOOKUPS_AT_ONCE));
    let mut lookups = JoinSet::new();
    for (i, row) in rows.iter_mut().enumerate() {
        let Some(wanted) = row.as_object_mut().and_then(|row| row.remove(LOOKUP_KEY)) else {
            continue;
        };
        let (raw, turns) = (raw.clone(), turns.clone());
        lookups.spawn(async move {
            let _turn = turns.acquire().await;
            (i, find_line(&raw, &wanted).await)
        });
    }
    while let Ok(Some(done)) = tokio::time::timeout_at(deadline, lookups.join_next()).await {
        if let Ok((i, Some((path, evidence)))) = done {
            evidence.write(&mut rows[i], mode, &path, NOT_IN_FILE);
        }
    }
}

/// The matching line, or, for a row without any text, that the files were read
/// and have no such line. `None` when there is nothing better to say.
async fn find_line(raw: &RawFileClient, wanted: &Value) -> Option<(String, Evidence)> {
    let mut read_without_match = None;
    // Of several matching lines the one shown so far, or the closest to it.
    let far = |line: &Line| {
        let moved = match (wanted["number"].as_u64(), line.number) {
            (Some(was), Some(is)) => was.abs_diff(is),
            _ => 0,
        };
        (wanted["text"] != json!(line.text), moved)
    };
    for file in wanted["files"].as_array()? {
        let (path, url) = (file["path"].as_str()?, file["url"].as_str()?);
        let Ok(text) = raw.text(url).await else { continue };
        for probe in file["probes"].as_array()?.iter().filter_map(Value::as_str) {
            let Ok(probe) = Probe::new(probe) else { continue };
            let lines = text.lines().zip(1..).map(|(line, number)| (Some(number), line));
            let line = probe.matches(lines).min_by_key(far);
            let found = line.is_some();
            let evidence = (path.to_string(), Evidence { probe: probe.text, line, sure: true });
            if found {
                return Some(evidence);
            }
            read_without_match.get_or_insert(evidence);
        }
    }
    read_without_match.filter(|_| wanted["text"].is_null())
}

/// Whether a file link names a commit, so that the file cannot change.
fn names_a_commit(url: &str) -> bool {
    let version = url.split("/blob/").nth(1).and_then(|rest| rest.split('/').next());
    version.is_some_and(|v| v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}
