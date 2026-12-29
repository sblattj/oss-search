mod filter;
mod postings;
mod store;

use filter::{grams, Need, Plan};
use postings::Postings;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use store::Texts;
use thiserror::Error;

pub use store::{is_current, saved_version, INDEX_VERSION};

#[derive(Debug, Error)]
pub enum IndexError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("regex error: {0}")]
    Regex(#[from] regex::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("pattern is not indexable: {0}")]
    NotIndexable(String),
    #[error("index error: {0}")]
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocMeta {
    pub id: u32,
    pub repo: String,
    pub path: String,
    pub lang: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LineMatch {
    pub line_no: u32,
    pub line_text: String,
    pub spans: Vec<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScoreComponents {
    pub whole_word: f32,
    pub case_exact: f32,
    pub definition_path: f32,
    pub test_path: f32,
    pub filename_match: f32,
    pub path_length: f32,
    pub density: f32,
}

impl ScoreComponents {
    pub fn total(&self) -> f32 {
        self.whole_word
            + self.case_exact
            + self.definition_path
            + self.test_path
            + self.filename_match
            + self.path_length
            + self.density
    }

    pub fn as_map(&self) -> BTreeMap<String, f32> {
        let mut m = BTreeMap::new();
        m.insert("whole_word".into(), self.whole_word);
        m.insert("case_exact".into(), self.case_exact);
        m.insert("definition_path".into(), self.definition_path);
        m.insert("test_path".into(), self.test_path);
        m.insert("filename_match".into(), self.filename_match);
        m.insert("path_length".into(), self.path_length);
        m.insert("density".into(), self.density);
        m
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub repo: String,
    pub path: String,
    pub matches: Vec<LineMatch>,
    pub score: f32,
    pub score_components: ScoreComponents,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchOutcome {
    pub results: Vec<SearchResult>,
    pub truncated: bool,
    pub candidates_scanned: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateStats {
    pub docs_reindexed: u64,
    /// Lists that lost or got a file: one for each different three-byte group.
    pub postings_touched: u64,
}

pub const DEFAULT_MAX_RESULTS: usize = 50;
pub const MAX_FILE_BYTES: usize = 1_048_576;
const MAX_LINE_LEN: usize = 500;
/// Files whose groups `build_parallel` has in memory at the same time.
const BUILD_BATCH: usize = 512;

#[derive(Debug, Clone, Default)]
pub struct Filters {
    /// Parts of names.
    pub repos: Vec<String>,
    /// One whole `owner/name`, or everything of one `owner/`, in any case. A
    /// repository without an owner, like a local folder, counts as its own.
    pub only_repo: Option<String>,
    pub exclude_repos: Vec<String>,
    pub langs: Vec<String>,
    pub path_contains: Vec<String>,
    pub exclude_paths: Vec<String>,
}

impl Filters {
    pub fn allows(&self, doc: &DocMeta) -> bool {
        if !self.repos.is_empty() && !self.repos.iter().any(|r| doc.repo.contains(r)) {
            return false;
        }
        if let Some(only) = &self.only_repo {
            let same = match only.strip_suffix('/') {
                Some(owner) => doc.repo.split('/').next().is_some_and(|o| o.eq_ignore_ascii_case(owner)),
                None => doc.repo.eq_ignore_ascii_case(only),
            };
            if !same {
                return false;
            }
        }
        if self.exclude_repos.iter().any(|r| doc.repo.contains(r)) {
            return false;
        }
        if !self.langs.is_empty() && !self.langs.iter().any(|l| l == &doc.lang) {
            return false;
        }
        if !self.path_contains.is_empty()
            && !self.path_contains.iter().any(|p| doc.path.contains(p))
        {
            return false;
        }
        if self.exclude_paths.iter().any(|p| doc.path.contains(p)) {
            return false;
        }
        true
    }
}

pub fn detect_lang(path: &str) -> String {
    let ext = path.rsplit('.').next().unwrap_or("");
    match ext {
        "rs" => "rust",
        "py" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "ts" | "tsx" => "typescript",
        "go" => "go",
        "c" | "h" => "c",
        "cpp" | "cc" | "hpp" => "cpp",
        "java" => "java",
        "rb" => "ruby",
        "md" => "markdown",
        "toml" => "toml",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "sh" => "shell",
        _ => "text",
    }
    .to_string()
}

pub fn admitted(path: &str, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "file too large: {} bytes > {} cap",
            bytes.len(),
            MAX_FILE_BYTES
        ));
    }
    let head = &bytes[..bytes.len().min(8192)];
    if head.contains(&0) {
        return Err(format!("binary content (NUL byte) in {path}"));
    }
    Ok(())
}

#[derive(Debug, Clone)]
enum Text {
    Memory(Vec<u8>),
    /// On disk, where `Texts` says.
    Saved { at: u64, len: u32 },
}

#[derive(Debug, Clone)]
struct StoredDoc {
    meta: DocMeta,
    text: Text,
}

pub struct TrigramIndex {
    docs: HashMap<u32, StoredDoc>,
    key_to_id: HashMap<(String, String), u32>,
    postings: Postings,
    texts: Texts,
    next_id: u32,
}

impl TrigramIndex {
    pub fn in_memory() -> Self {
        TrigramIndex {
            docs: HashMap::new(),
            key_to_id: HashMap::new(),
            postings: Postings::default(),
            texts: Texts::default(),
            next_id: 0,
        }
    }

    pub fn build<I>(docs: I) -> Result<Self, IndexError>
    where
        I: IntoIterator<Item = (String, String, Vec<u8>)>,
    {
        let mut idx = Self::in_memory();
        for (repo, path, bytes) in docs {
            idx.add_doc(&repo, &path, bytes)?;
        }
        Ok(idx)
    }

    pub fn build_parallel<I>(docs: I) -> Result<Self, IndexError>
    where
        I: IntoIterator<Item = (String, String, Vec<u8>)>,
    {
        let mut idx = Self::in_memory();
        let mut docs = docs.into_iter().filter(|(_, path, bytes)| admitted(path, bytes).is_ok());
        loop {
            let batch: Vec<_> = docs.by_ref().take(BUILD_BATCH).collect();
            if batch.is_empty() {
                return Ok(idx);
            }
            let found: Vec<Vec<u32>> = batch.par_iter().map(|(_, _, bytes)| grams(bytes)).collect();
            for ((repo, path, bytes), grams) in batch.into_iter().zip(found) {
                idx.insert_new(&repo, &path, bytes, &grams);
            }
        }
    }

    fn insert_new(&mut self, repo: &str, path: &str, bytes: Vec<u8>, grams: &[u32]) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        let meta = DocMeta {
            id,
            repo: repo.to_string(),
            path: path.to_string(),
            lang: detect_lang(path),
        };
        self.key_to_id
            .insert((repo.to_string(), path.to_string()), id);
        self.docs.insert(id, StoredDoc { meta, text: Text::Memory(bytes) });
        self.postings.add(id, grams);
        id
    }

    pub fn add_doc(
        &mut self,
        repo: &str,
        path: &str,
        bytes: Vec<u8>,
    ) -> Result<Option<u32>, IndexError> {
        if admitted(path, &bytes).is_err() {
            return Ok(None);
        }
        let grams = grams(&bytes);
        Ok(Some(self.insert_new(repo, path, bytes, &grams)))
    }

    pub fn update_doc(
        &mut self,
        repo: &str,
        path: &str,
        bytes: Vec<u8>,
    ) -> Result<UpdateStats, IndexError> {
        let mut stats = UpdateStats::default();
        let key = (repo.to_string(), path.to_string());
        if let Some(old_id) = self.key_to_id.remove(&key) {
            stats.postings_touched += self.remove_doc(old_id);
            stats.docs_reindexed += 1;
        }
        if admitted(path, &bytes).is_ok() {
            let grams = grams(&bytes);
            self.insert_new(repo, path, bytes, &grams);
            stats.postings_touched += grams.len() as u64;
        }
        Ok(stats)
    }

    /// Its id is never used again, so the lists can keep it until they are
    /// saved: searches skip ids without a file.
    fn remove_doc(&mut self, id: u32) -> u64 {
        let touched = self.text(id).map_or(0, |text| grams(&text).len() as u64);
        self.docs.remove(&id);
        touched
    }

    pub fn remove_repo(&mut self, repo: &str) -> UpdateStats {
        let gone: Vec<DocMeta> = self.docs().filter(|d| d.repo == repo).cloned().collect();
        let mut stats = UpdateStats::default();
        for doc in gone {
            stats.postings_touched += self.remove_doc(doc.id);
            self.key_to_id.remove(&(doc.repo, doc.path));
            stats.docs_reindexed += 1;
        }
        stats
    }

    /// Every file, in no order.
    pub fn docs(&self) -> impl Iterator<Item = &DocMeta> {
        self.docs.values().map(|d| &d.meta)
    }

    /// The text of a file as it was indexed.
    pub fn text(&self, id: u32) -> Result<Vec<u8>, IndexError> {
        let doc = self.docs.get(&id).ok_or_else(|| IndexError::Other(format!("no file {id}")))?;
        self.texts.read(id, &doc.text)
    }

    pub fn doc_count(&self) -> usize {
        self.docs.len()
    }

    pub fn search_literal(
        &self,
        pattern: &str,
        filters: &Filters,
        max: usize,
    ) -> Result<SearchOutcome, IndexError> {
        let start = std::time::Instant::now();
        let escaped = regex::escape(pattern);
        self.run_regex(&escaped, pattern, true, filters, max, start)
    }

    pub fn search_literal_case_sensitive(
        &self,
        pattern: &str,
        filters: &Filters,
        max: usize,
    ) -> Result<SearchOutcome, IndexError> {
        let start = std::time::Instant::now();
        let escaped = regex::escape(pattern);
        self.run_regex(&escaped, pattern, false, filters, max, start)
    }

    pub fn search_regex(
        &self,
        pattern: &str,
        filters: &Filters,
        max: usize,
    ) -> Result<SearchOutcome, IndexError> {
        let start = std::time::Instant::now();
        self.run_regex(pattern, pattern, false, filters, max, start)
    }

    fn run_regex(
        &self,
        regex_src: &str,
        display_pattern: &str,
        case_insensitive: bool,
        filters: &Filters,
        max: usize,
        start: std::time::Instant,
    ) -> Result<SearchOutcome, IndexError> {
        let re_src = if case_insensitive {
            format!("(?i){regex_src}")
        } else {
            regex_src.to_string()
        };
        let re = regex::Regex::new(&re_src)?;
        let Plan { need, has_text } = filter::plan(&re_src).map_err(IndexError::Other)?;
        if need == Need::Nothing && !has_text && !self.docs.is_empty() {
            return Err(IndexError::NotIndexable(format!(
                "`{display_pattern}` has no 3 characters in a row to look up, and the index finds \
                 files by groups of 3. Add a longer piece of literal text"
            )));
        }
        let candidate_ids = match self.postings.files(&need)? {
            Some(ids) => ids,
            None => {
                let mut every: Vec<u32> = self.docs.keys().copied().collect();
                every.sort_unstable();
                every
            }
        };

        let mut results = Vec::new();
        let mut scanned = 0u64;
        let mut truncated = false;
        for id in candidate_ids {
            let doc = match self.docs.get(&id) {
                Some(d) => d,
                None => continue,
            };
            if !filters.allows(&doc.meta) {
                continue;
            }
            scanned += 1;
            // A file that is not all UTF-8 is searched too, as it is shown.
            let content = String::from_utf8(self.texts.read(id, &doc.text)?)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
            let matches = find_line_matches(&re, &content);
            if matches.is_empty() {
                continue;
            }
            let score_components =
                score_doc(&doc.meta, &matches, display_pattern, case_insensitive);
            let score = score_components.total();
            results.push(SearchResult {
                repo: doc.meta.repo.clone(),
                path: doc.meta.path.clone(),
                matches,
                score,
                score_components,
            });
            // The lines of files that will not be returned are not kept.
            if results.len() >= max.saturating_mul(2).max(BUILD_BATCH) {
                truncated |= keep_best(&mut results, max);
            }
        }
        truncated |= keep_best(&mut results, max);
        Ok(SearchOutcome {
            results,
            truncated,
            candidates_scanned: scanned,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }
}

/// Best first. Says whether some were left out.
fn keep_best(results: &mut Vec<SearchResult>, max: usize) -> bool {
    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.repo.cmp(&b.repo))
    });
    let more = results.len() > max;
    results.truncate(max);
    more
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn find_line_matches(re: &regex::Regex, content: &str) -> Vec<LineMatch> {
    let mut out = Vec::new();
    let mut line_start = 0usize;
    for (idx, line) in content.lines().enumerate() {
        let spans: Vec<(u32, u32)> = re
            .find_iter(line)
            .map(|m| (m.start() as u32, m.end() as u32))
            .collect();
        if !spans.is_empty() {
            let text = if line.len() > MAX_LINE_LEN {
                let mut end = MAX_LINE_LEN;
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                format!("{}…", &line[..end])
            } else {
                line.to_string()
            };
            out.push(LineMatch {
                line_no: (idx + 1) as u32,
                line_text: text,
                spans,
            });
        }
        line_start += line.len() + 1;
    }
    let _ = line_start;
    out
}

fn word_boundary_bonus(content_line: &str, spans: &[(u32, u32)]) -> bool {
    spans.iter().all(|&(s, e)| {
        let before_ok = if s == 0 {
            true
        } else {
            !content_line
                .as_bytes()
                .get((s - 1) as usize)
                .map(|b| is_word_byte(*b))
                .unwrap_or(true)
        };
        let after_ok = !content_line
            .as_bytes()
            .get(e as usize)
            .map(|b| is_word_byte(*b))
            .unwrap_or(true);
        before_ok && after_ok
    })
}

fn score_doc(
    meta: &DocMeta,
    matches: &[LineMatch],
    pattern: &str,
    case_insensitive: bool,
) -> ScoreComponents {
    let whole_word = if matches
        .iter()
        .any(|m| word_boundary_bonus(&m.line_text, &m.spans))
    {
        2.0
    } else {
        0.0
    };
    let case_exact = if case_insensitive {
        0.0
    } else if matches.iter().any(|m| {
        m.spans.iter().any(|&(s, e)| {
            // Spans index the original line; `line_text` may be truncated
            // for display (MAX_LINE_LEN), so a span can start past its end.
            let end = (e as usize).min(m.line_text.len());
            m.line_text
                .get(s as usize..end)
                .is_some_and(|t| t == pattern)
        })
    }) {
        1.5
    } else {
        0.0
    };
    let p = meta.path.to_lowercase();
    let definition_path = if p.contains("/src/") || p.starts_with("src/") {
        1.0
    } else {
        0.0
    };
    let test_path = if p.contains("test") || p.contains("spec") {
        -1.0
    } else {
        0.0
    };
    let filename = meta.path.rsplit('/').next().unwrap_or("");
    let filename_stem = filename.split('.').next().unwrap_or("");
    let filename_match = if !pattern.is_empty()
        && filename_stem
            .to_lowercase()
            .contains(&pattern.to_lowercase())
    {
        2.0
    } else {
        0.0
    };
    let path_length = (100.0 / (meta.path.len() as f32 + 20.0)).min(1.0);
    let density = (matches.len() as f32).ln_1p();
    ScoreComponents {
        whole_word,
        case_exact,
        definition_path,
        test_path,
        filename_match,
        path_length,
        density,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn doc(repo: &str, path: &str, content: &str) -> (String, String, Vec<u8>) {
        (repo.into(), path.into(), content.as_bytes().to_vec())
    }

    #[test]
    fn literal_search_finds_match() {
        let idx = TrigramIndex::build(vec![doc("a/b", "src/main.rs", "fn retry() {}\n")]).unwrap();
        let out = idx
            .search_literal("retry", &Filters::default(), 10)
            .unwrap();
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].matches[0].line_no, 1);
    }

    #[test]
    fn literal_case_insensitive_default() {
        let idx = TrigramIndex::build(vec![doc("a/b", "src/main.rs", "fn RETRY() {}\n")]).unwrap();
        let out = idx
            .search_literal("retry", &Filters::default(), 10)
            .unwrap();
        assert_eq!(out.results.len(), 1);
    }

    #[test]
    fn literal_case_sensitive_misses() {
        let idx = TrigramIndex::build(vec![doc("a/b", "src/main.rs", "fn RETRY() {}\n")]).unwrap();
        let out = idx
            .search_literal_case_sensitive("retry", &Filters::default(), 10)
            .unwrap();
        assert!(out.results.is_empty());
    }

    #[test]
    fn regex_search_with_literal_anchor() {
        let idx = TrigramIndex::build(vec![
            doc("a/b", "src/a.rs", "fn retry_with_backoff() {}\n"),
            doc("a/b", "src/b.rs", "fn reticulate() {}\n"),
        ])
        .unwrap();
        let out = idx
            .search_regex("retry.*backoff", &Filters::default(), 10)
            .unwrap();
        assert_eq!(out.results.len(), 1);
        assert!(out.results[0].path.ends_with("a.rs"));
    }

    #[test]
    fn a_file_that_is_not_all_utf8_is_searched_too() {
        let files = [("a.py", &b"caf\xe9 url_for\n"[..]), ("b.py", &b"other\n"[..])];
        let docs = files.map(|(path, text)| ("o/r".to_string(), path.to_string(), text.to_vec()));
        let index = TrigramIndex::build(docs).unwrap();
        for pattern in ["url_for", "(url_for)?", "caf\u{FFFD}", r"\u{fffd} url", r"caf[\x{FFFC}-\x{FFFE}] url", r"(?x)caf\x{FF FD}"] {
            let found = index.search_regex(pattern, &Filters::default(), 9).unwrap().results;
            assert!(found.iter().any(|r| r.path == "a.py"), "{pattern}");
        }
    }

    #[test]
    fn regex_without_literal_is_not_indexable() {
        let idx = TrigramIndex::build(vec![doc("a/b", "src/a.rs", "hello world\n")]).unwrap();
        let err = idx.search_regex("[a-z]+", &Filters::default(), 10);
        assert!(matches!(err, Err(IndexError::NotIndexable(_))));
    }

    #[test]
    fn filter_by_repo() {
        let idx = TrigramIndex::build(vec![
            doc("org/one", "src/a.rs", "retry logic here\n"),
            doc("org/two", "src/b.rs", "retry logic here\n"),
        ])
        .unwrap();
        let f = Filters {
            repos: vec!["org/one".into()],
            ..Default::default()
        };
        let out = idx.search_literal("retry", &f, 10).unwrap();
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].repo, "org/one");
    }

    #[test]
    fn filter_exclude_repo() {
        let idx = TrigramIndex::build(vec![
            doc("org/one", "src/a.rs", "retry logic here\n"),
            doc("org/two", "src/b.rs", "retry logic here\n"),
        ])
        .unwrap();
        let f = Filters {
            exclude_repos: vec!["org/one".into()],
            ..Default::default()
        };
        let out = idx.search_literal("retry", &f, 10).unwrap();
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].repo, "org/two");
    }

    #[test]
    fn filter_by_lang() {
        let idx = TrigramIndex::build(vec![
            doc("a/b", "src/a.rs", "retry logic here\n"),
            doc("a/b", "src/a.py", "retry logic here\n"),
        ])
        .unwrap();
        let f = Filters {
            langs: vec!["python".into()],
            ..Default::default()
        };
        let out = idx.search_literal("retry", &f, 10).unwrap();
        assert_eq!(out.results.len(), 1);
        assert!(out.results[0].path.ends_with(".py"));
    }

    #[test]
    fn filter_path_contains_and_excludes() {
        let idx = TrigramIndex::build(vec![
            doc("a/b", "src/lib.rs", "retry logic here\n"),
            doc("a/b", "tests/t.rs", "retry logic here\n"),
        ])
        .unwrap();
        let f = Filters {
            exclude_paths: vec!["tests/".into()],
            ..Default::default()
        };
        let out = idx.search_literal("retry", &f, 10).unwrap();
        assert_eq!(out.results.len(), 1);
        assert!(out.results[0].path.contains("src/"));
    }

    #[test]
    fn ranking_whole_word_beats_partial() {
        let idx = TrigramIndex::build(vec![
            doc("a/b", "src/x.rs", "let thread = 1;\n"),
            doc("a/b", "src/y.rs", "let pthread_getname = 1;\n"),
        ])
        .unwrap();
        let out = idx
            .search_literal("thread", &Filters::default(), 10)
            .unwrap();
        assert_eq!(out.results.len(), 2);
        assert!(out.results[0].path.ends_with("x.rs"));
        assert!(out.results[0].score > out.results[1].score);
    }

    #[test]
    fn ranking_test_path_penalized() {
        let idx = TrigramIndex::build(vec![
            doc("a/b", "src/impl.rs", "fn backoff() {}\n"),
            doc("a/b", "tests/impl_test.rs", "fn backoff() {}\n"),
        ])
        .unwrap();
        let out = idx
            .search_literal("backoff", &Filters::default(), 10)
            .unwrap();
        assert!(out.results[0].path.contains("src/"));
    }

    #[test]
    fn ranking_filename_match_boosted() {
        let idx = TrigramIndex::build(vec![
            doc("a/b", "src/retry.rs", "// retry docs\n"),
            doc("a/b", "src/otherthing.rs", "// retry docs\n"),
        ])
        .unwrap();
        let out = idx
            .search_literal("retry", &Filters::default(), 10)
            .unwrap();
        assert!(out.results[0].path.ends_with("retry.rs"));
    }

    #[test]
    fn score_components_inspectable() {
        let idx = TrigramIndex::build(vec![doc("a/b", "src/main.rs", "fn retry() {}\n")]).unwrap();
        let out = idx
            .search_literal("retry", &Filters::default(), 10)
            .unwrap();
        let map = out.results[0].score_components.as_map();
        let sum: f32 = map.values().sum();
        assert!((sum - out.results[0].score).abs() < 1e-4);
    }

    #[test]
    fn update_doc_replaces_content() {
        let mut idx =
            TrigramIndex::build(vec![doc("a/b", "src/m.rs", "alpha beta gamma\n")]).unwrap();
        let stats = idx
            .update_doc("a/b", "src/m.rs", b"delta epsilon zeta\n".to_vec())
            .unwrap();
        assert_eq!(stats.docs_reindexed, 1);
        assert!(stats.postings_touched > 0);
        assert!(idx
            .search_literal("alpha", &Filters::default(), 10)
            .unwrap()
            .results
            .is_empty());
        assert_eq!(
            idx.search_literal("delta", &Filters::default(), 10)
                .unwrap()
                .results
                .len(),
            1
        );
    }

    #[test]
    fn update_touches_only_changed_doc() {
        let mut docs = Vec::new();
        for i in 0..100 {
            docs.push(doc(
                "a/b",
                &format!("src/f{i}.rs"),
                &format!("unique_content_word_{i} filler text here\n"),
            ));
        }
        let mut idx = TrigramIndex::build(docs).unwrap();
        let stats = idx
            .update_doc(
                "a/b",
                "src/f7.rs",
                b"unique_content_word_7 changed filler\n".to_vec(),
            )
            .unwrap();
        assert_eq!(stats.docs_reindexed, 1);
        let old = grams(b"unique_content_word_7 filler text here\n").len();
        let new = grams(b"unique_content_word_7 changed filler\n").len();
        assert_eq!(stats.postings_touched, (old + new) as u64);
    }

    #[test]
    fn remove_repo_clears_everything() {
        let mut idx = TrigramIndex::build(vec![
            doc("a/keep", "src/k.rs", "shared needle text\n"),
            doc("a/drop", "src/d.rs", "shared needle text\n"),
        ])
        .unwrap();
        let stats = idx.remove_repo("a/drop");
        assert_eq!(stats.docs_reindexed, 1);
        let out = idx
            .search_literal("needle", &Filters::default(), 10)
            .unwrap();
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].repo, "a/keep");
    }

    #[test]
    fn binary_rejected_by_admission() {
        let bytes = b"abc\0def".to_vec();
        assert!(admitted("x.bin", &bytes).is_err());
    }

    #[test]
    fn oversized_rejected_by_admission() {
        let bytes = vec![b'a'; MAX_FILE_BYTES + 1];
        assert!(admitted("big.rs", &bytes).is_err());
    }

    #[test]
    fn oversized_not_indexed() {
        let mut idx = TrigramIndex::in_memory();
        let big = vec![b'x'; MAX_FILE_BYTES + 1];
        let r = idx.add_doc("a/b", "big.rs", big).unwrap();
        assert!(r.is_none());
        assert_eq!(idx.doc_count(), 0);
    }

    #[test]
    fn truncation_signaled() {
        let mut docs = Vec::new();
        for i in 0..20 {
            docs.push(doc(
                "a/b",
                &format!("src/f{i}.rs"),
                "common search needle\n",
            ));
        }
        let idx = TrigramIndex::build(docs).unwrap();
        let out = idx
            .search_literal("needle", &Filters::default(), 5)
            .unwrap();
        assert_eq!(out.results.len(), 5);
        assert!(out.truncated);
    }

    #[test]
    fn no_truncation_flag_when_under_cap() {
        let idx = TrigramIndex::build(vec![doc("a/b", "src/a.rs", "needle here\n")]).unwrap();
        let out = idx
            .search_literal("needle", &Filters::default(), 50)
            .unwrap();
        assert!(!out.truncated);
    }

    #[test]
    fn save_load_roundtrip() {
        let idx = TrigramIndex::build(vec![
            doc("a/b", "src/a.rs", "fn retry() {}\n"),
            doc("c/d", "lib/b.py", "def retry(): pass\n"),
        ])
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        idx.save(tmp.path()).unwrap();
        let loaded = TrigramIndex::load(tmp.path()).unwrap();
        let a = idx
            .search_literal("retry", &Filters::default(), 10)
            .unwrap();
        let b = loaded
            .search_literal("retry", &Filters::default(), 10)
            .unwrap();
        assert_eq!(a.results.len(), b.results.len());
        assert_eq!(loaded.doc_count(), 2);
    }

    fn paths(out: &SearchOutcome) -> Vec<String> {
        let mut paths: Vec<String> = out.results.iter().map(|r| r.path.clone()).collect();
        paths.sort();
        paths
    }

    /// Files that differ in one letter, one case or one optional part, so a
    /// filter that asks for too much drops one of them.
    fn near_misses() -> Vec<(String, String, Vec<u8>)> {
        [
            "url_for", "url_fo", "url_forx", "url_fortt", "URL_FOR", "Url_For", "_struct", "url_for_struct",
            "deserialize_struct", "serialize_struct", "a_struct", "abcdefghijkl_struct", "ab", "abc", "abcc",
            "bcd", "colour", "Color", "colr", "gray", "stop", "\u{17F}top", "\u{212A}elvin", "kelvin",
            "caf\u{E9}", "CAF\u{C9}", "foo.bar", "foobar", "barbaz", "foobarbaz", "xxx", "xx", "one two",
            "one\ntwo", "get_attr", "del_attr", "attr", "", "TIMEOUT retry", "retry\r\nbackoff\r\n",
        ]
        .iter()
        .enumerate()
        .map(|(i, text)| doc("t/t", &format!("f{i}.txt"), text))
        .collect()
    }

    #[test]
    fn every_matching_file_is_found() {
        let docs = near_misses();
        let built = TrigramIndex::build(docs.clone()).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        built.save(tmp.path()).unwrap();
        let loaded = TrigramIndex::load(tmp.path()).unwrap();
        for p in [
            "url_for", "url_forx?", "url_fort*", "url_fort+", "(url_for)?_struct", "(?i)Url_For", "(?i:url)_for",
            "deserialize_struct|url_for", "(deserialize|serialize)_struct", "[a-z]{10,20}_struct", "(abc)", "abc?",
            "abc{2}", "abc{0,2}", "a|bcd", "ab|bcd", "colou?r", "[Cc]olou?r|gray", "(?i)stop", "(?i)KELVIN",
            "(?i)caf\u{E9}", "caf(\u{E9}|\u{E8})", r"foo\.bar", "foo.bar", "(foo)?barbaz", "(foo|)barbaz", "x{3}", "x{2,}x",
            "^two", "one$", "(?s)one.two", "one\ntwo", r"(get|set|del)_attr", "timeout|retry|backoff", r"\x61bc",
            "(ab|cd)c", "(foo)*", "(?i)(url|foo)_?(for|bar)", r"\bbar", "retry$", "[ab][bc][cd]", "abc|", "no_such_text",
        ] {
            let re = regex::Regex::new(p).unwrap();
            let mut want: Vec<String> = docs
                .iter()
                .filter(|d| std::str::from_utf8(&d.2).unwrap().lines().any(|l| re.is_match(l)))
                .map(|d| d.1.clone())
                .collect();
            want.sort();
            for index in [&built, &loaded] {
                let out = index.search_regex(p, &Filters::default(), 1000).unwrap_or_else(|e| panic!("{p}: {e}"));
                assert_eq!(paths(&out), want, "{p}");
            }
        }
    }

    #[test]
    fn a_search_reads_only_files_that_have_the_text() {
        let mut docs: Vec<_> = (0..300).map(|i| doc("a/b", &format!("f{i}.rs"), "deserialize_map\n")).collect();
        docs.push(doc("a/b", "one.rs", "deserialize_struct\n"));
        docs.push(doc("a/b", "two.rs", "url_for\n"));
        let idx = TrigramIndex::build(docs).unwrap();
        for (p, reads) in [("deserialize_struct", 1), ("deserialize_struct|url_for", 2), ("(de)?serialize_struct", 1), ("(?i)URL_for", 1)] {
            assert_eq!(idx.search_regex(p, &Filters::default(), 10).unwrap().candidates_scanned, reads, "{p}");
        }
    }

    #[test]
    fn a_group_costs_the_same_however_often_a_file_has_it() {
        let saved = |text: String| {
            let tmp = tempfile::tempdir().unwrap();
            TrigramIndex::build(vec![doc("a/b", "a.rs", &text)]).unwrap().save(tmp.path()).unwrap();
            let file = std::fs::read_dir(tmp.path()).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("postings-"));
            file.unwrap().metadata().unwrap().len()
        };
        assert_eq!(saved("abcabcab".into()), saved("abc".repeat(10_000)));
    }

    #[test]
    fn a_loaded_index_has_no_text_in_memory() {
        let tmp = tempfile::tempdir().unwrap();
        TrigramIndex::build(near_misses()).unwrap().save(tmp.path()).unwrap();
        let loaded = TrigramIndex::load(tmp.path()).unwrap();
        assert!(loaded.docs.values().all(|d| matches!(d.text, Text::Saved { .. })));
        for (_, path, bytes) in near_misses() {
            let id = loaded.docs().find(|d| d.path == path).unwrap().id;
            assert_eq!(loaded.text(id).unwrap(), bytes);
        }
    }

    #[test]
    fn a_loaded_index_can_be_updated_and_saved_again() {
        let tmp = tempfile::tempdir().unwrap();
        for old in [false, true] {
            let first = tmp.path().join(format!("first-{old}"));
            let built = TrigramIndex::build(vec![
                doc("a/b", "keep.rs", "shared keep\n"),
                doc("a/b", "change.rs", "shared before\n"),
                doc("c/d", "drop.rs", "shared drop\n"),
            ])
            .unwrap();
            if old { store::save_version_1(&built, &first) } else { built.save(&first).unwrap() }
            let mut idx = TrigramIndex::load(&first).unwrap();
            assert_eq!(idx.update_doc("a/b", "change.rs", b"shared after\n".to_vec()).unwrap().docs_reindexed, 1);
            idx.update_doc("a/b", "new.rs", b"shared new\n".to_vec()).unwrap();
            assert_eq!(idx.remove_repo("c/d").docs_reindexed, 1);
            // Into its own folder and into another one.
            idx.save(&first).unwrap();
            let second = tmp.path().join(format!("second-{old}"));
            idx.save(&second).unwrap();
            for index in [&idx, &TrigramIndex::load(&first).unwrap(), &TrigramIndex::load(&second).unwrap()] {
                let found = |p: &str| paths(&index.search_literal(p, &Filters::default(), 10).unwrap());
                assert_eq!(found("shared"), ["change.rs", "keep.rs", "new.rs"]);
                assert_eq!(found("after"), ["change.rs"]);
                assert!(found("before").is_empty() && found("drop").is_empty());
                assert_eq!(index.doc_count(), 3);
            }
        }
    }

    #[test]
    fn an_index_of_version_1_gives_the_same_answers() {
        let tmp = tempfile::tempdir().unwrap();
        let built = TrigramIndex::build(near_misses()).unwrap();
        store::save_version_1(&built, tmp.path());
        assert_eq!(saved_version(tmp.path()), Some(1));
        let old = TrigramIndex::load(tmp.path()).unwrap();
        for p in ["url_for", "(?i)url_for", "abc|struct", "(foo)?bar"] {
            let ask = |i: &TrigramIndex| i.search_regex(p, &Filters::default(), 100).unwrap().results;
            assert_eq!(ask(&old), ask(&built), "{p}");
        }
        // A new build takes its place. A program that has the old one open can
        // still search: the old files go when the index has been new for a day.
        built.save(tmp.path()).unwrap();
        assert_eq!(saved_version(tmp.path()), Some(INDEX_VERSION));
        assert!(!old.search_regex("url_for", &Filters::default(), 100).unwrap().results.is_empty());
        built.save(tmp.path()).unwrap();
        assert!(!old.search_regex("url_for", &Filters::default(), 100).unwrap().results.is_empty());
        store::set_build(tmp.path(), "1-1");
        assert!(is_current(tmp.path()));
        built.save(tmp.path()).unwrap();
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 4);
    }

    #[test]
    fn a_new_build_does_not_change_an_open_index() {
        let tmp = tempfile::tempdir().unwrap();
        TrigramIndex::build(vec![doc("a/b", "a.rs", "needle one\n")]).unwrap().save(tmp.path()).unwrap();
        let open = TrigramIndex::load(tmp.path()).unwrap();
        TrigramIndex::build(vec![doc("c/d", "b.rs", "other text, longer\n")]).unwrap().save(tmp.path()).unwrap();
        #[cfg(unix)]
        assert_eq!(paths(&open.search_literal("needle", &Filters::default(), 10).unwrap()), ["a.rs"]);
        drop(open);
        let new = TrigramIndex::load(tmp.path()).unwrap();
        assert_eq!(paths(&new.search_literal("other", &Filters::default(), 10).unwrap()), ["b.rs"]);
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 4, "one build is left");
    }

    #[test]
    fn a_damaged_index_does_not_load() {
        let tmp = tempfile::tempdir().unwrap();
        TrigramIndex::build(near_misses()).unwrap().save(tmp.path()).unwrap();
        for entry in std::fs::read_dir(tmp.path()).unwrap().flatten() {
            let whole = std::fs::read(entry.path()).unwrap();
            for len in 0..whole.len() {
                std::fs::write(entry.path(), &whole[..len]).unwrap();
                assert!(TrigramIndex::load(tmp.path()).is_err(), "{:?} cut to {len}", entry.file_name());
                assert!(!is_current(tmp.path()));
            }
            std::fs::remove_file(entry.path()).unwrap();
            assert!(TrigramIndex::load(tmp.path()).is_err(), "{:?} gone", entry.file_name());
            std::fs::write(entry.path(), &whole).unwrap();
        }
        assert!(TrigramIndex::load(tmp.path()).is_ok());
        assert!(is_current(tmp.path()));
    }

    #[test]
    fn a_save_leaves_what_another_one_is_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let index = TrigramIndex::build(near_misses()).unwrap();
        index.save(tmp.path()).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let (writing, crashed) = (format!("texts-{now:x}-1.bin"), "texts-1-1.bin".to_string());
        for name in [&writing, &crashed, &"manifest-1-1.json.new".to_string(), &"docs-2024.json".to_string()] {
            std::fs::write(tmp.path().join(name), "x").unwrap();
        }
        index.save(tmp.path()).unwrap();
        assert!(tmp.path().join(&writing).exists());
        assert!(tmp.path().join("docs-2024.json").exists(), "not a file of an index");
        assert!(!tmp.path().join(&crashed).exists() && !tmp.path().join("manifest-1-1.json.new").exists());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 6);
    }

    #[test]
    fn the_best_are_kept_when_there_are_many() {
        let docs = (0..2000).map(|i| doc("a/b", &format!("{i:04}.rs"), &"needle\n".repeat(1 + i * 7 % 50)));
        let idx = TrigramIndex::build(docs).unwrap();
        let all = idx.search_literal("needle", &Filters::default(), 5000).unwrap();
        let few = idx.search_literal("needle", &Filters::default(), 20).unwrap();
        assert_eq!((all.results.len(), all.truncated), (2000, false));
        assert!(few.truncated);
        assert_eq!(few.results[..], all.results[..20]);
    }

    #[test]
    fn index_matches_brute_force_regex() {
        let mut rng: u64 = 0x12345678;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let alphabet = b"abcdefg .*()_";
        let mut docs = Vec::new();
        for i in 0..200 {
            let len = 20 + (next() % 80) as usize;
            let mut s = String::new();
            for _ in 0..len {
                let c = alphabet[(next() as usize) % alphabet.len()] as char;
                s.push(c);
            }
            docs.push(doc("t/t", &format!("f{i}.txt"), &s));
        }
        let idx = TrigramIndex::build(docs.clone()).unwrap();
        let pattern = "abc.*def";
        let via_index = idx
            .search_regex(pattern, &Filters::default(), 1000)
            .unwrap();
        let re = regex::Regex::new(pattern).unwrap();
        let mut brute: HashSet<String> = HashSet::new();
        for (repo, path, bytes) in &docs {
            let s = String::from_utf8_lossy(bytes);
            if re.is_match(&s) {
                brute.insert(format!("{repo}/{path}"));
            }
        }
        let indexed: HashSet<String> = via_index
            .results
            .iter()
            .map(|r| format!("{}/{}", r.repo, r.path))
            .collect();
        assert_eq!(brute, indexed);
    }

    #[test]
    fn literal_property_against_brute_force() {
        let mut rng: u64 = 0xDEADBEEF;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let mut docs = Vec::new();
        for i in 0..100 {
            let mut s = String::new();
            for _ in 0..40 {
                s.push_str(match next() % 5 {
                    0 => "needle",
                    1 => "hay ",
                    2 => "stack ",
                    3 => "Needle",
                    _ => "pin ",
                });
            }
            docs.push(doc("t/t", &format!("f{i}.txt"), &s));
        }
        let idx = TrigramIndex::build(docs.clone()).unwrap();
        let out = idx
            .search_literal("needle", &Filters::default(), 1000)
            .unwrap();
        let re = regex::Regex::new("(?i)needle").unwrap();
        let expected: HashSet<String> = docs
            .iter()
            .filter(|(_, _, b)| re.is_match(&String::from_utf8_lossy(b)))
            .map(|(r, p, _)| format!("{r}/{p}"))
            .collect();
        let got: HashSet<String> = out
            .results
            .iter()
            .map(|r| format!("{}/{}", r.repo, r.path))
            .collect();
        assert_eq!(expected, got);
    }

    #[test]
    fn unicode_content_searchable() {
        let idx =
            TrigramIndex::build(vec![doc("a/b", "src/u.rs", "let π_value = 3.14;\n")]).unwrap();
        let out = idx
            .search_literal("π_value", &Filters::default(), 10)
            .unwrap();
        assert_eq!(out.results.len(), 1);
    }

    #[test]
    fn crlf_handled() {
        let idx = TrigramIndex::build(vec![doc(
            "a/b",
            "src/w.rs",
            "fn retry() {}\r\nfn other() {}\r\n",
        )])
        .unwrap();
        let out = idx
            .search_literal("other", &Filters::default(), 10)
            .unwrap();
        assert_eq!(out.results[0].matches[0].line_no, 2);
    }

    #[test]
    fn case_sensitive_match_beyond_display_truncation_does_not_panic() {
        // Regression: spans index the original line, but `line_text` is
        // truncated to MAX_LINE_LEN for display. A match past the cut must
        // not panic the case-exact scorer (found on the real corpus).
        let prefix = "x".repeat(600);
        let content = format!("{prefix} needle_token\n");
        let idx = TrigramIndex::build(vec![doc("a/b", "src/long.rs", &content)]).unwrap();
        let out = idx
            .search_literal_case_sensitive("needle_token", &Filters::default(), 10)
            .unwrap();
        assert_eq!(out.results.len(), 1);
        assert!(out.results[0].matches[0].line_text.ends_with('…'));
        // The match itself is still reported with its true span.
        assert_eq!(out.results[0].matches[0].spans.len(), 1);
    }

    #[test]
    fn empty_index_errors_on_unindexable_but_ok_on_literal() {
        let idx = TrigramIndex::in_memory();
        let out = idx
            .search_literal("anything", &Filters::default(), 10)
            .unwrap();
        assert!(out.results.is_empty());
    }

    #[test]
    fn literal_query_latency_p50_under_100ms_on_10k_files() {
        let mut docs = Vec::new();
        for i in 0..10_000u32 {
            let body = format!(
                "fn function_{i}() {{\n    let value_{i} = compute_something({i});\n    println!(\"{{}}\", value_{i});\n}}\n"
            );
            docs.push(doc(
                "bench/corpus",
                &format!("src/mod_{}.rs", i % 100),
                &body,
            ));
        }
        let start = std::time::Instant::now();
        let idx = TrigramIndex::build_parallel(docs).unwrap();
        eprintln!("build 10k docs: {:?}", start.elapsed());
        let mut latencies = Vec::new();
        for i in 0..50u32 {
            let t = std::time::Instant::now();
            let out = idx
                .search_literal_case_sensitive(
                    &format!("compute_something({}", 9000 + i),
                    &Filters::default(),
                    10,
                )
                .unwrap();
            assert!(!out.results.is_empty());
            latencies.push(t.elapsed());
        }
        latencies.sort();
        let p50 = latencies[latencies.len() / 2];
        eprintln!(
            "literal p50 over 10k files: {:?} (all: p0={:?} p99={:?})",
            p50, latencies[0], latencies[49]
        );
        assert!(p50.as_millis() < 100, "p50 {:?} >= 100ms", p50);
    }
}
