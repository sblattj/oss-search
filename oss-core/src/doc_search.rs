//! Search inside documentation pages, shared by every `oss_fetch_docs` engine.
//!
//! Plain words are matched one by one and rank whole sections, so a question
//! finds the passage that answers it. `"a quoted phrase"` and `/regex/` list
//! the matching lines instead.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{json, Value};

use crate::{shorten, EngineOutput, LineMatcher, ToolError, MAX_LINE_LEN};

/// One page that was read.
#[derive(Debug, Clone)]
pub struct DocPage {
    /// Path in the repository, or the address for a page of a docs site.
    pub page: String,
    pub url: String,
    /// `readme`, `docs folder`, `docs site` or `llms.txt`.
    pub source: &'static str,
    pub text: String,
    /// Release notes, blog posts and the like: they mention everything and
    /// explain little, so they rank lower.
    pub aside: bool,
}

/// What a search found.
#[derive(Debug, Clone, Default)]
pub struct DocMatches {
    /// Best first.
    pub rows: Vec<Value>,
    pub lines_matched: usize,
    /// Searched words that are on none of the pages.
    pub words_nowhere: Vec<String>,
    /// How much of the search the best covered passage has, 0 to 1. Rare words
    /// count more.
    pub coverage: f64,
    /// The best passage has at least half of the searched words in its headings
    /// or its page name, so it is likely about them and not a mere mention.
    pub on_topic: bool,
    pub pages_read: usize,
}

/// Below this much coverage the best passage may well not be the answer.
pub const COVERED: f64 = 0.75;
/// Matching lines kept for one phrase or regex.
const MAX_HITS: usize = 2_000;

impl DocMatches {
    /// Nothing found, or nothing that has most of what was searched for.
    pub fn is_weak(&self) -> bool {
        self.rows.is_empty() || self.coverage < COVERED
    }

    /// One page of the rows, saying which words were found nowhere.
    pub fn page(&self, offset: u64, limit: u64) -> EngineOutput {
        let mut warnings = Vec::new();
        if !self.words_nowhere.is_empty() {
            warnings.push(format!("none of the pages read has: {}", self.words_nowhere.join(", ")));
        }
        if self.lines_matched > MAX_HITS {
            warnings.push(format!("only the first {MAX_HITS} of {} matching lines are listed", self.lines_matched));
        }
        if self.is_weak() {
            let what = if self.rows.is_empty() { "no match" } else { "weak match: the best passage lacks some of the main words" };
            warnings.push(format!(
                "{what} in the {} pages read. This does not show that the docs lack it: they may use other words, or be on a page or site that was not read (not_read, when there, names those known)",
                self.pages_read
            ));
        }
        EngineOutput { warnings, ..EngineOutput::window(&self.rows, offset, limit, Value::clone) }
    }
}

pub enum DocQuery {
    /// Lines that match, with a word list used only to pick pages.
    Lines(LineMatcher, Vec<Term>),
    Words(Vec<Term>),
}

/// One searched word and, for a compound such as `with_state`, its parts.
#[derive(Debug, Clone, PartialEq)]
pub struct Term {
    word: String,
    stem: String,
    parts: Vec<String>,
}

impl DocQuery {
    /// `input` is the echoed request, used only for the typed error.
    pub fn new(pattern: &str, input: &Value) -> Result<Self, ToolError> {
        let pattern = pattern.trim();
        if pattern.len() > 2 && pattern.starts_with('/') && pattern.ends_with('/') {
            return Ok(Self::Lines(LineMatcher::new(pattern, input)?, terms(pattern)));
        }
        let phrase = pattern.strip_prefix('"').and_then(|p| p.strip_suffix('"')).filter(|p| !p.trim().is_empty());
        let words = terms(pattern);
        // Nothing but punctuation: there are no words to rank by.
        if phrase.is_some() || words.is_empty() {
            let literal = phrase.unwrap_or(pattern);
            return Ok(Self::Lines(LineMatcher::Literal(literal.to_lowercase()), words));
        }
        Ok(Self::Words(words))
    }

    pub fn terms(&self) -> &[Term] {
        match self {
            Self::Lines(_, terms) | Self::Words(terms) => terms,
        }
    }

    /// How well each `(name, description)` fits the searched words; 0 = not at
    /// all. Used to choose which pages to read.
    pub fn score_names(&self, names: &[(String, String)]) -> Vec<f64> {
        let docs: Vec<Indexed> = names.iter().map(|(name, about)| Indexed::new(name, "", about)).collect();
        score(self.terms(), &docs).0
    }

    pub fn search(&self, repo: &str, pages: &[DocPage]) -> DocMatches {
        let found = match self {
            Self::Lines(matcher, _) => matching_lines(matcher, repo, pages),
            Self::Words(terms) => best_sections(terms, repo, pages),
        };
        DocMatches { pages_read: pages.len(), ..found }
    }
}

// ------------------------------------------------------------------- words

const STOPWORDS: &[&str] = &[
    "a", "about", "am", "an", "and", "any", "are", "as", "at", "be", "been", "being", "but", "by", "can",
    "could", "did", "do", "does", "doing", "each", "every", "for", "from", "get", "give", "has", "have",
    "how", "i", "if", "in", "instead", "into", "is", "it", "its", "just", "let", "like", "make", "me",
    "my", "need", "no", "not", "of", "on", "one", "only", "or", "our", "out", "please", "should", "show",
    "so", "some", "such", "tell", "than", "that", "the", "their", "them", "then", "there", "these",
    "they", "this", "those", "to", "up", "use", "used", "using", "want", "was", "way", "we", "were",
    "what", "when", "where", "which", "while", "who", "why", "will", "with", "without", "would", "you",
    "your",
];

fn terms(pattern: &str) -> Vec<Term> {
    let all: Vec<Term> = split_words(pattern)
        .into_iter()
        .map(|(word, parts)| Term {
            stem: stem(&word),
            parts: parts.iter().map(|p| stem(p)).collect(),
            word,
        })
        .collect();
    let mut seen = HashSet::new();
    let telling: Vec<Term> = all
        .iter()
        .filter(|t| !STOPWORDS.contains(&t.word.as_str()) && seen.insert(t.stem.clone()))
        .cloned()
        .collect();
    if telling.is_empty() { all } else { telling }
}

/// Lowercase words, each with its parts when it is a compound: `useEffect`,
/// `with_state` and `clean-up` count whole and in pieces.
fn split_words(text: &str) -> Vec<(String, Vec<String>)> {
    let mut found = Vec::new();
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    for raw in text.split(|c| !is_word(c)) {
        let raw = raw.trim_matches(|c| c == '_' || c == '-');
        if raw.is_empty() {
            continue;
        }
        let mut parts: Vec<String> = Vec::new();
        for piece in raw.split(['_', '-']).filter(|p| !p.is_empty()) {
            let (mut part, mut after_lower) = (String::new(), false);
            for c in piece.chars() {
                if c.is_uppercase() && after_lower {
                    parts.push(std::mem::take(&mut part));
                }
                after_lower = c.is_lowercase() || c.is_numeric();
                part.extend(c.to_lowercase());
            }
            parts.push(part);
        }
        let whole = raw.replace('-', "").to_lowercase();
        // A dashed chain such as a table rule or a slug is only its pieces.
        if raw.contains('-') && parts.len() > 3 {
            found.extend(parts.into_iter().map(|p| (p, Vec::new())));
        } else {
            found.push((whole, if parts.len() > 1 { parts } else { Vec::new() }));
        }
    }
    found
}

/// Cut common English endings, so `validators` finds `validation`.
fn stem(word: &str) -> String {
    if !word.is_ascii() || word.contains('_') || word.bytes().any(|b| b.is_ascii_digit()) {
        return word.to_string();
    }
    let mut w = word.to_string();
    if w.len() > 4 && w.ends_with("ies") {
        w.truncate(w.len() - 3);
        w.push('y');
    } else if w.len() > 3 && w.ends_with('s') && !["ss", "us", "is"].iter().any(|e| w.ends_with(e)) {
        w.pop();
    }
    for ending in ["ing", "ed", "er", "or", "ion"] {
        let Some(root) = w.strip_suffix(ending) else { continue };
        let long_enough = root.len() >= if ending == "ing" || ending == "ed" { 3 } else { 4 };
        let fits = match ending {
            "or" | "ion" => root.ends_with('t') || root.ends_with('s'),
            _ => root.contains(['a', 'e', 'i', 'o', 'u', 'y']),
        };
        if long_enough && fits {
            w = root.to_string();
            let last = w.as_bytes()[w.len() - 1];
            if w.len() > 3 && last == w.as_bytes()[w.len() - 2] && !b"lsz".contains(&last) {
                w.pop();
            }
            break;
        }
    }
    if w.len() > 3 && w.ends_with('e') {
        w.pop();
    }
    w
}

// ------------------------------------------------------------------ ranking

const HEADING_WEIGHT: f64 = 3.0;
const NAME_WEIGHT: f64 = 1.5;

/// Where each stem occurs in one piece of text.
struct Indexed {
    at: HashMap<String, Vec<u32>>,
    /// Occurrences weighted by where they are.
    weight: HashMap<String, f64>,
    len: f64,
}

impl Indexed {
    fn new(heading: &str, name: &str, body: &str) -> Self {
        let mut me = Self { at: HashMap::new(), weight: HashMap::new(), len: 0.0 };
        let mut place = 0u32;
        for (text, weight) in [(heading, HEADING_WEIGHT), (name, NAME_WEIGHT), (body, 1.0)] {
            for (word, parts) in split_words(text) {
                place += 1;
                for token in std::iter::once(&word).chain(&parts) {
                    let token = stem(token);
                    me.at.entry(token.clone()).or_default().push(place);
                    *me.weight.entry(token).or_default() += weight;
                }
                if weight == 1.0 {
                    me.len += 1.0;
                }
            }
            place += 10;
        }
        me
    }
}

/// A searched stem also finds longer words that start with it, and the other
/// way round: `config` and `configuration`.
fn related(vocabulary: &HashSet<&str>, stem: &str) -> Vec<(String, f64)> {
    let mut found: Vec<(String, f64)> = Vec::new();
    for word in vocabulary {
        if *word == stem {
            found.push((stem.to_string(), 1.0));
        } else if stem.len() >= 5 && word.starts_with(stem) || word.len() >= 5 && stem.starts_with(word) {
            found.push((word.to_string(), 0.6));
        }
    }
    found
}

/// How much a searched word tells, its weight in each text, and its forms.
type Column = (f64, Vec<f64>, Vec<(String, f64)>);

/// A score per text, and the searched words that are in none of them.
/// The last number is how much of the search the best covered text has, 0 to 1.
fn score(terms: &[Term], docs: &[Indexed]) -> (Vec<f64>, Vec<String>, f64) {
    let vocabulary: HashSet<&str> = docs.iter().flat_map(|d| d.weight.keys().map(String::as_str)).collect();
    let average = docs.iter().map(|d| d.len).sum::<f64>().max(1.0) / docs.len().max(1) as f64;
    let mut nowhere = Vec::new();
    // Per term: how much it tells, and its weight in each text.
    let mut columns: Vec<Column> = Vec::new();
    for term in terms {
        let whole = related(&vocabulary, &term.stem);
        let parts: Vec<_> = term.parts.iter().map(|p| related(&vocabulary, p)).collect();
        let weight_of = |doc: &Indexed, forms: &[(String, f64)]| -> f64 {
            forms.iter().filter_map(|(w, f)| Some(doc.weight.get(w)? * f)).sum()
        };
        let weights: Vec<f64> = docs
            .iter()
            .map(|doc| {
                let found = weight_of(doc, &whole);
                // All the parts of a compound together stand in for it.
                let pieces = parts.iter().map(|p| weight_of(doc, p)).fold(f64::INFINITY, f64::min);
                if pieces.is_finite() { found.max(0.6 * pieces) } else { found }
            })
            .collect();
        let with = weights.iter().filter(|w| **w > 0.0).count() as f64;
        if with == 0.0 {
            nowhere.push(term.word.clone());
        }
        let n = docs.len() as f64;
        let telling = (1.0 + (n - with + 0.5) / (with + 0.5)).ln();
        columns.push((telling, weights, whole));
    }
    let all_telling: f64 = columns.iter().map(|(t, ..)| t).sum::<f64>().max(f64::MIN_POSITIVE);
    let mut best_covered = 0.0f64;
    let scores = docs
        .iter()
        .enumerate()
        .map(|(i, doc)| {
            let room = 1.2 * (0.4 + 0.6 * doc.len / average.max(1.0));
            let (mut sum, mut covered) = (0.0, 0.0);
            for (telling, weights, _) in &columns {
                sum += telling * weights[i] / (weights[i] + room);
                if weights[i] > 0.0 {
                    covered += telling;
                }
            }
            // Neighbouring words of the search that stand together here too.
            for pair in columns.windows(2) {
                let places = |forms: &[(String, f64)]| -> BTreeSet<u32> {
                    forms.iter().filter_map(|(w, _)| doc.at.get(w)).flatten().copied().collect()
                };
                let (a, b) = (places(&pair[0].2), places(&pair[1].2));
                if a.iter().any(|x| b.range(x.saturating_sub(3)..=x + 3).any(|y| x != y)) {
                    sum += 0.25 * (pair[0].0 + pair[1].0);
                }
            }
            best_covered = best_covered.max(covered / all_telling);
            sum * (0.3 + 0.7 * covered / all_telling)
        })
        .collect();
    (scores, nowhere, best_covered)
}

fn best_sections(terms: &[Term], repo: &str, pages: &[DocPage]) -> DocMatches {
    let mut pieces: Vec<(usize, Section, f64)> = Vec::new();
    let mut seen = HashSet::new();
    let mut opened: HashMap<String, (usize, Option<Vec<String>>)> = HashMap::new();
    let mut dropped: Vec<(usize, Section)> = Vec::new();
    for (p, page) in pages.iter().enumerate() {
        for section in sections(page) {
            let plain: String = section.text.split_whitespace().collect::<Vec<_>>().join(" ");
            // The site and the repository often hold the same page, with small
            // differences in links and code marks. A page of another version
            // begins alike too, but one word less can turn its meaning round.
            let twin = match opened.entry(opening(&section)) {
                Entry::Occupied(mut first) => {
                    let (at, words) = first.get_mut();
                    let (on, other, _) = &pieces[*at];
                    *on != p && *words.get_or_insert_with(|| words_of(other)) == words_of(&section)
                }
                Entry::Vacant(free) => {
                    if !seen.contains(&plain) {
                        free.insert((pieces.len(), None));
                    }
                    false
                }
            };
            if twin || !seen.insert(plain) {
                dropped.push((p, section));
            } else {
                let prior = match page.source {
                    "llms.txt" if section.mostly_links() => 0.5,
                    _ if section.mostly_links() => 0.7,
                    _ => 1.0,
                };
                let prior = if page.aside { prior * 0.5 } else { prior };
                pieces.push((p, section, prior));
            }
        }
    }
    let index = |p: usize, s: &Section| Indexed::new(&s.heading, &page_name(&pages[p].page), &s.text);
    let docs: Vec<Indexed> = pieces.iter().map(|(p, s, _)| index(*p, s)).collect();
    let (scores, mut words_nowhere, coverage) = score(terms, &docs);
    if !words_nowhere.is_empty() {
        // A copy that is not shown can have the word in its page name.
        let docs: Vec<Indexed> = dropped.iter().map(|(p, s)| index(*p, s)).collect();
        let nowhere = score(terms, &docs).1;
        words_nowhere.retain(|w| nowhere.contains(w));
    }
    let mut order: Vec<(f64, usize)> = scores
        .iter()
        .zip(&pieces)
        .enumerate()
        .map(|(i, (s, (_, _, prior)))| (s * prior, i))
        .filter(|(s, _)| *s > 0.0)
        .collect();
    let best_first = |a: &(f64, usize), b: &(f64, usize)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
    order.sort_by(best_first);
    // Far weaker than the best is noise.
    let floor = order.first().map_or(0.0, |(s, _)| s * 0.2);
    order.retain(|(s, _)| *s >= floor);
    // One long page should not fill the whole answer: its later sections move
    // back, but stay.
    let mut from_page: HashMap<usize, i32> = HashMap::new();
    for (s, i) in &mut order {
        let earlier = from_page.entry(pieces[*i].0).or_default();
        *s *= 0.9f64.powi(*earlier);
        *earlier += 1;
    }
    order.sort_by(best_first);
    let on_topic = order.first().is_some_and(|(_, i)| {
        let (p, section, _) = &pieces[*i];
        let title = Indexed::new(&section.heading, &page_name(&pages[*p].page), "");
        score(terms, &[title]).1.len() * 2 <= terms.len()
    });
    let rows = order
        .iter()
        .map(|(_, i)| {
            let (p, section, _) = &pieces[*i];
            let page = &pages[*p];
            json!({
                "repo": repo,
                "page": page.page,
                "source": page.source,
                "heading": section.heading,
                "source_url": section.url(page),
                "line": section.line,
                "end_line": section.line + section.text.lines().count().saturating_sub(1),
                "quote": section.text,
            })
        })
        .collect();
    DocMatches { rows, words_nowhere, coverage, on_topic, ..DocMatches::default() }
}

/// The last heading of a section and how its text begins, without marks.
fn opening(section: &Section) -> String {
    let title = section.heading.rsplit(" > ").next().unwrap_or("");
    let plain = |t: &str| t.chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    let text = section.text.lines().filter(|l| fence_mark(l).is_none()).map(without_links);
    let text: String = text.flat_map(|line| plain(&line).chars().collect::<Vec<_>>()).take(160).collect();
    format!("{} {text}", plain(title))
}

/// The words of a section's text, without marks and link addresses.
fn words_of(section: &Section) -> Vec<String> {
    let text = section.text.lines().map(without_links).collect::<Vec<_>>().join("\n").to_lowercase();
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect()
}

/// The telling part of a path or address.
fn page_name(page: &str) -> String {
    let path = page.split_once("://").and_then(|(_, rest)| rest.split_once('/')).map_or(page, |(_, p)| p);
    path.rsplit_once('.').map_or(path, |(stem, _)| stem).to_string()
}

fn matching_lines(matcher: &LineMatcher, repo: &str, pages: &[DocPage]) -> DocMatches {
    let mut found = DocMatches::default();
    for page in pages {
        // Many hits come in pieces, so that no row is too long to show.
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let mut size = ROW_GOAL;
        for (i, line) in page.text.lines().enumerate().filter(|(_, line)| matcher.is_match(line)) {
            found.lines_matched += 1;
            if found.lines_matched > MAX_HITS {
                continue;
            }
            let hit = json!({ "line": i + 1, "text": line, "breadcrumb": format!("Source: {}", page.url) });
            // Longer lines are cut before they are shown.
            let shown: String = line.chars().take(MAX_LINE_LEN).collect();
            let bytes = json!(shown).to_string().len() + page.url.len() + 60;
            if size + bytes > ROW_GOAL || rows.last().is_none_or(|r| r.len() >= 40) {
                rows.push(Vec::new());
                size = 0;
            }
            size += bytes;
            if let Some(row) = rows.last_mut() {
                row.push(hit);
            }
        }
        for some in rows {
            found.rows.push(json!({
                "repo": repo,
                "page": page.page,
                "source": page.source,
                "source_url": page.url,
                "hits": some,
            }));
        }
    }
    found.on_topic = !found.rows.is_empty();
    found.coverage = if found.rows.is_empty() { 0.0 } else { 1.0 };
    found
}

// ----------------------------------------------------------------- sections

/// Bytes of matching lines in one row, far below the size of an answer.
const ROW_GOAL: usize = 10_000;
const SECTION_GOAL: usize = 1_200;
const SECTION_MAX: usize = 2_400;
/// Each section repeats the headings above it, so a page must not be able to
/// make them long or its sections countless.
const MAX_HEADING: usize = 200;
const MAX_HEADINGS: usize = 400;
const MAX_SECTIONS: usize = 5_000;

#[derive(Debug, PartialEq)]
struct Section {
    /// The headings above the text, outermost first: `Hooks > useEffect`.
    heading: String,
    anchor: String,
    /// 1-based line of the first line of `text`.
    line: usize,
    text: String,
}

impl Section {
    fn url(&self, page: &DocPage) -> String {
        // GitHub makes these anchors; another site may name them differently.
        if self.anchor.is_empty() || !page.url.starts_with("https://github.com/") {
            page.url.clone()
        } else {
            format!("{}#{}", page.url, self.anchor)
        }
    }

    fn mostly_links(&self) -> bool {
        let lines = || self.text.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#'));
        let links = lines().filter(|l| l.trim_start().starts_with(['-', '*', '+']) && l.contains("](")).count();
        links >= 3 && links * 2 > lines().count()
    }
}

/// The heading a line starts, as (level, title, lines taken).
fn heading_at(lines: &[&str], i: usize, rst: bool, adoc: bool) -> Option<(usize, String, usize)> {
    let line = lines[i].trim_end();
    let marker = if adoc { '=' } else { '#' };
    let level = line.chars().take_while(|c| *c == marker).count();
    if !rst && (1..=6).contains(&level) && line[level..].starts_with([' ', '\t']) {
        return Some((level, line[level..].trim().trim_end_matches(marker).trim().to_string(), 1));
    }
    // A title with a line of marks under it.
    let marks = lines.get(i + 1)?.trim_end();
    let mark = marks.chars().next()?;
    let known = if rst { "=-~^\"'`#*+." } else { "=-" };
    let title = line.trim();
    let title_like = !title.is_empty()
        && title.chars().any(char::is_alphanumeric)
        && !line.starts_with([' ', '\t', '|', '-', '*', '>', '<'])
        && (i == 0 || lines[i - 1].trim().is_empty() || (rst && lines[i - 1].starts_with(mark)));
    let long_enough = if rst { title.chars().count() } else { 3 };
    (title_like && !adoc && known.contains(mark) && marks.chars().all(|c| c == mark) && marks.len() >= long_enough)
        .then(|| (known.find(mark).unwrap_or(0) + 1, title.to_string(), 2))
}

/// `[text](address)` as `text`.
fn without_links(text: &str) -> String {
    let mut plain = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("](") {
        plain.push_str(&before.replacen('[', "", 1));
        rest = after.split_once(')').map_or("", |(_, r)| r);
    }
    plain + rest
}

/// `Title {/*its-id*/}` and `Title {#its-id}` name their own anchor.
fn title_and_anchor(raw: &str) -> (String, String) {
    let (title, own) = match raw.rsplit_once('{') {
        Some((title, id)) if id.ends_with('}') && (id.starts_with("/*") || id.trim_start().starts_with('#')) => {
            (title.trim(), Some(id.trim_matches(|c| "}/*# ".contains(c)).to_string()))
        }
        _ => (raw, None),
    };
    let plain = without_links(title).replace(['`', '*'], "");
    let slug = || {
        plain
            .to_lowercase()
            .chars()
            .filter_map(|c| match c {
                ' ' => Some('-'),
                c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c),
                _ => None,
            })
            .collect()
    };
    let anchor = own.unwrap_or_else(slug);
    (plain, anchor)
}

fn sections(page: &DocPage) -> Vec<Section> {
    let lines: Vec<&str> = page.text.lines().collect();
    let ext = page.page.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let (rst, adoc) = (ext == "rst", ext == "adoc" || ext == "asciidoc");
    let mut found = Vec::new();
    let mut above: Vec<(usize, String)> = Vec::new();
    let mut anchor = String::new();
    let mut anchors: HashMap<String, usize> = HashMap::new();
    let mut headings = 0;
    let mut i = 0;
    let mut start = 0;
    if lines.first().is_some_and(|l| l.trim_end() == "---")
        && let Some(end) = lines.iter().skip(1).position(|l| l.trim_end() == "---")
    {
        let mut long_title = false;
        for line in &lines[1..=end] {
            if above.is_empty() && let Some(title) = line.strip_prefix("title:") {
                if title.chars().count() > MAX_HEADING {
                    long_title = true;
                }
                above.push((0, shorten(title.trim().trim_matches(['"', '\'']), MAX_HEADING)));
            }
        }
        i = end + 2;
        // What a shortened title leaves out stays in the text.
        start = if long_title { 0 } else { i };
    }
    let mut fence: Option<&str> = None;
    let mut flush = |from: usize, to: usize, above: &[(usize, String)], anchor: &str| {
        let mut names: Vec<&str> = above.iter().map(|(_, t)| t.as_str()).collect();
        names.dedup();
        let heading = shorten(&names.join(" > "), MAX_HEADINGS);
        for (line, text) in cut(&lines[..to], from) {
            found.push(Section {
                heading: heading.clone(),
                anchor: anchor.to_string(),
                line: line + 1,
                text,
            });
        }
    };
    while i < lines.len() {
        if let Some(mark) = fence_mark(lines[i]) {
            match fence {
                None => fence = Some(mark),
                Some(open) if mark.starts_with(open) => fence = None,
                Some(_) => {}
            }
        }
        // Past the limit the text is only cut by size, none of it is lost.
        if fence.is_none() && headings < MAX_SECTIONS && let Some((level, title, taken)) = heading_at(&lines, i, rst, adoc) {
            flush(start, i, &above, &anchor);
            headings += 1;
            // Such a line is text that happens to look like a heading, so it
            // stays in the text too.
            let long = title.chars().count() > MAX_HEADING;
            let (title, slug) = if long {
                (shorten(&title, MAX_HEADING), String::new())
            } else {
                title_and_anchor(&title)
            };
            let nth = anchors.entry(slug.clone()).or_default();
            anchor = if *nth == 0 || slug.is_empty() { slug } else { format!("{slug}-{nth}") };
            *nth += 1;
            above.retain(|(l, _)| *l < level);
            above.push((level, title));
            // The names above it can also leave too little room for it.
            let long = long || above.iter().map(|(_, t)| t.chars().count() + 3).sum::<usize>() > MAX_HEADINGS;
            start = if long { i } else { i + taken };
            i += taken;
            continue;
        }
        i += 1;
    }
    flush(start, lines.len(), &above, &anchor);
    found
}

fn fence_mark(line: &str) -> Option<&str> {
    let line = line.trim_start();
    ["`", "~"].iter().find_map(|mark| {
        let n = line.len() - line.trim_start_matches(mark).len();
        (n >= 3).then(|| &line[..n])
    })
}

/// The text from `from` to the end of `lines`, in pieces of a readable size,
/// cut at empty lines outside code where possible. (0-based line, text).
fn cut(lines: &[&str], from: usize) -> Vec<(usize, String)> {
    let mut pieces = Vec::new();
    let (mut start, mut size, mut in_code) = (from, 0, false);
    let mut push = |a: usize, b: usize| {
        let Some(first) = (a..b).find(|n| !lines[*n].trim().is_empty()) else { return };
        let last = (first..b).rev().find(|n| !lines[*n].trim().is_empty()).unwrap_or(first);
        pieces.push((first, lines[first..=last].join("\n")));
    };
    for (i, line) in lines.iter().enumerate().skip(from) {
        if fence_mark(line).is_some() {
            in_code = !in_code;
        }
        size += line.len().min(500) + 1;
        let good_place = size >= SECTION_GOAL && !in_code && line.trim().is_empty();
        if good_place || size >= SECTION_MAX {
            push(start, i + 1);
            (start, size) = (i + 1, 0);
        }
    }
    push(start, lines.len());
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(name: &str, text: &str) -> DocPage {
        DocPage {
            page: name.into(),
            url: format!("https://github.com/acme/zorb/blob/HEAD/{name}"),
            source: "docs folder",
            text: text.into(),
            aside: false,
        }
    }

    fn find(pattern: &str, pages: &[DocPage]) -> Vec<Value> {
        DocQuery::new(pattern, &Value::Null).unwrap().search("acme/zorb", pages).rows
    }

    const TIMERS: &str = "---\ntitle: Timers\n---\n\nTimers run a job later.\n\n## Stopping a timer {/*stop*/}\n\nReturn a cleanup function from the job:\n\n```js\n# not a heading\nreturn () => clearTimer(id);\n```\n\n## Settings\n\nThe `maxDelay` setting is in seconds.\n";
    const SERVER: &str = "# Server\n\nStart the server with one call.\n\n## Sharing state\n\nCall `with_state(state)` on the router; handlers read it with the `State` extractor.\n\n## Configuration\n\nThe matcher picks the paths.\n";

    #[test]
    fn a_question_finds_the_section_that_answers_it() {
        let pages = [page("docs/server.md", SERVER), page("docs/timers.md", TIMERS)];
        for (question, heading) in [
            ("timer cleanup function", "Timers > Stopping a timer"),
            ("How do I clean-up when a timer stops?", "Timers > Stopping a timer"),
            ("How can my handlers share some state?", "Server > Sharing state"),
            ("max delay", "Timers > Settings"),
            ("how to configure the matcher", "Server > Configuration"),
        ] {
            assert_eq!(find(question, &pages)[0]["heading"], heading, "{question}");
        }
    }

    #[test]
    fn a_row_says_where_its_quote_is_from() {
        let rows = find("cleanup function", &[page("docs/timers.md", TIMERS)]);
        let row = &rows[0];
        assert_eq!(row["source_url"], "https://github.com/acme/zorb/blob/HEAD/docs/timers.md#stop");
        let (line, end) = (row["line"].as_u64().unwrap() as usize, row["end_line"].as_u64().unwrap() as usize);
        let lines: Vec<&str> = TIMERS.lines().collect();
        assert_eq!(row["quote"], lines[line - 1..end].join("\n"));
        assert!(row["quote"].as_str().unwrap().contains("clearTimer(id)"));
    }

    #[test]
    fn quotes_and_slashes_list_lines() {
        let pages = [page("docs/server.md", SERVER)];
        for (pattern, line) in [("\"on the router\"", 7), ("/with_\\w+\\(/", 7), ("/^the MATCHER/", 11)] {
            let rows = find(pattern, &pages);
            assert_eq!(rows[0]["hits"][0]["line"], line, "{pattern}");
            assert_eq!(rows[0]["hits"].as_array().unwrap().len(), 1, "{pattern}");
        }
        assert!(find("\"router the on\"", &pages).is_empty());
        assert!(DocQuery::new("/cho(se/", &Value::Null).is_err());
    }

    #[test]
    fn a_page_held_twice_is_shown_once() {
        let site = SERVER.replace("`with_state(state)`", "[`with_state(state)`](/api)");
        let site = site.replace("## Sharing state", "## Sharing state \u{200b}");
        let mut twin = page("https://zorb.example/server.md", &site);
        twin.source = "docs site";
        let rows = find("sharing state", &[page("docs/server.md", SERVER), twin]);
        assert_eq!(rows.iter().filter(|r| r["heading"].as_str().unwrap().contains("Sharing state")).count(), 1);
        // The same heading over other text stays.
        let other = page("docs/other.md", "# Server\n\n## Sharing state\n\nState is shared by a channel.\n");
        assert_eq!(find("sharing state", &[page("docs/server.md", SERVER), other]).len(), 2);
    }

    #[test]
    fn a_weak_answer_says_so() {
        let ask = |pattern: &str| {
            let query = DocQuery::new(pattern, &Value::Null).unwrap();
            query.search("acme/zorb", &[page("docs/server.md", SERVER)]).page(0, 5).warnings
        };
        assert_eq!(ask("server zeppelin airship hangar").len(), 2);
        assert!(ask("sharing state").is_empty());
    }

    #[test]
    fn words_that_are_nowhere_are_named() {
        let found = DocQuery::new("sharing zeppelin state", &Value::Null)
            .unwrap()
            .search("acme/zorb", &[page("docs/server.md", SERVER)]);
        assert_eq!(found.words_nowhere, ["zeppelin"]);
        assert!(!found.rows.is_empty());
        assert!(find("zeppelin", &[page("docs/server.md", SERVER)]).is_empty());
    }

    #[test]
    fn stems_join_the_forms_of_a_word() {
        for (a, b) in [
            ("validators", "validation"), ("routing", "routes"), ("handlers", "handle"),
            ("stopped", "stops"), ("queries", "query"), ("caching", "cache"),
        ] {
            assert_eq!(stem(a), stem(b), "{a} {b}");
        }
        assert_ne!(stem("status"), stem("state"));
        assert_eq!(stem("class"), "class");
    }

    #[test]
    fn headings_of_every_format_are_found() {
        let headings = |name: &str, text: &str| -> Vec<String> {
            sections(&page(name, text)).into_iter().map(|s| s.heading).collect()
        };
        assert_eq!(headings("a.rst", "Top\n===\n\nIn\n\nLow\n---\n\ntext\n"), ["Top", "Top > Low"]);
        assert_eq!(headings("a.adoc", "= Top\n\nIn\n\n== Low\n\ntext\n"), ["Top", "Top > Low"]);
        assert_eq!(headings("a.md", "Top\n===\n\nIn\n\n## [Low](x) `b`\n\ntext\n\n---\n\nmore\n"), ["Top", "Top > Low b"]);
        assert_eq!(headings("a.md", "|a|b|\n|---|---|\n|1|2|\n"), [""]);
    }

    #[test]
    fn long_sections_come_in_pieces_and_nothing_is_lost() {
        let body: Vec<String> = (0..400).map(|i| if i % 9 == 0 { String::new() } else { format!("line {i} of text") }).collect();
        let text = format!("# Long\n{}", body.join("\n"));
        let pieces = sections(&page("a.md", &text));
        assert!(pieces.len() > 2);
        assert!(pieces.iter().all(|p| p.text.len() <= SECTION_MAX + 500));
        let back: Vec<&str> = pieces.iter().flat_map(|p| p.text.lines()).filter(|l| !l.is_empty()).collect();
        let all: Vec<&str> = body.iter().map(String::as_str).filter(|l| !l.is_empty()).collect();
        assert_eq!(back, all);
        let one_line = sections(&page("a.md", &"word ".repeat(100_000)));
        assert_eq!(one_line.len(), 1);
    }

    #[test]
    fn names_are_scored_for_choosing_pages() {
        let names = ["docs/routing/middleware.md", "docs/routing/pages.md", "docs/install.md"];
        let names: Vec<_> = names.iter().map(|n| (n.to_string(), String::new())).collect();
        let scores = DocQuery::new("middleware routing", &Value::Null).unwrap().score_names(&names);
        assert!(scores[0] > scores[1] && scores[1] > scores[2] && scores[2] == 0.0, "{scores:?}");
    }

    /// One hostile page must not fill the memory or stop the clock: these took
    /// gigabytes and seconds.
    #[test]
    fn a_page_made_to_blow_up_stays_small() {
        let long_title = format!("# {}\n{}", "t".repeat(60_000), "## a\nword\n".repeat(20_000));
        let many_titles = format!("---\n{}---\n{}", "title: tttttttt\n".repeat(5_000), "## a\nword\n".repeat(5_000));
        for text in [long_title, many_titles] {
            let pieces = sections(&page("a.md", &text));
            let size: usize = pieces.iter().map(|s| s.heading.len() + s.anchor.len() + s.text.len()).sum();
            assert!(size < 4_000_000, "{size}");
            let kept = pieces.iter().map(|s| s.text.matches("word").count()).sum::<usize>();
            assert_eq!(kept, text.matches("word").count(), "no text may be lost");
        }
        let started = std::time::Instant::now();
        let line = format!("{}{}{}", "alpha ".repeat(80_000), "filler ".repeat(20), "bravo ".repeat(80_000));
        assert!(!find("alpha bravo", &[page("a.md", &line)]).is_empty());
        assert!(started.elapsed().as_secs() < 30, "{:?}", started.elapsed());
    }

    #[test]
    fn a_long_heading_stays_findable() {
        let long = format!("{}zeppelin {}", "word ".repeat(80), "word ".repeat(80));
        for text in [format!("# {long}\n\nBody."), format!("{long}\n---\n\nBody."), format!("---\ntitle: {long}\n---\n\nBody.")] {
            let found = DocQuery::new("zeppelin", &Value::Null).unwrap().search("a/b", &[page("a.md", &text)]);
            assert!(found.rows[0]["quote"].as_str().unwrap().contains("zeppelin"), "{:?}", found.rows);
        }
        // Three that fit alone, but not together.
        let [a, b, c] = ["alpha ", "beta ", "gamma "].map(|w| w.repeat(190 / w.len()));
        let nested = format!("# {a}\n\n## {b}\n\n### zeppelin {c}\n\nBody.");
        let found = DocQuery::new("zeppelin", &Value::Null).unwrap().search("a/b", &[page("a.md", &nested)]);
        assert!(found.words_nowhere.is_empty() && found.rows.len() == 1, "{:?}", found.rows);
    }

    #[test]
    fn pages_that_only_begin_alike_are_both_kept() {
        let same = "# Limits\n\nThe limits below hold for every request that a client sends to the server, whatever its kind, its size and its origin, and they are checked before any other work is done on it, always.";
        let pages = [page("docs/v1/limits.md", &format!("{same} Ten in a row.")), page("docs/v2/limits.md", &format!("{same} The zeppelin limit is nine."))];
        let query = DocQuery::new("zeppelin limit", &Value::Null).unwrap();
        let found = query.search("acme/zorb", &pages);
        assert_eq!(found.rows[0]["page"], "docs/v2/limits.md");
        assert!(found.words_nowhere.is_empty(), "{:?}", found.words_nowhere);
        // One word less, or the same words in another order, say something else.
        let pages = [page("docs/v1/limits.md", &format!("{same} It must not be shared.")), page("docs/v2/limits.md", &format!("{same} It must be shared."))];
        assert_eq!(query.search("acme/zorb", &pages).rows.len(), 2);
        let pages = [page("docs/v1/limits.md", &format!("{same} From ten to twenty.")), page("docs/v2/limits.md", &format!("{same} From twenty to ten."))];
        assert_eq!(query.search("acme/zorb", &pages).rows.len(), 2);
        // A real copy is shown once, and what only its name has still counts.
        let copies = [page("docs/one.md", same), page("docs/zeppelin.md", same)];
        let found = query.search("acme/zorb", &copies);
        assert_eq!(found.rows.len(), 1);
        assert!(found.words_nowhere.is_empty(), "{:?}", found.words_nowhere);
    }

    #[test]
    fn long_matching_lines_come_in_rows_that_fit() {
        for line in ["needle ".repeat(90), format!("needle {}", "\u{6f22}".repeat(400))] {
            let found = DocQuery::new("\"needle\"", &Value::Null).unwrap().search("a/b", &[page("a.md", &format!("{line}\n").repeat(45))]);
            let hits: usize = found.rows.iter().map(|r| r["hits"].as_array().unwrap().len()).sum();
            assert_eq!(hits, 45);
            assert!(found.rows.len() > 1);
            for row in &found.rows {
                assert!(row.to_string().len() < 20_000, "{}", row.to_string().len());
            }
        }
        let many = DocQuery::new("\"needle\"", &Value::Null).unwrap().search("a/b", &[page("a.md", &"needle\n".repeat(5_000))]);
        assert_eq!(many.lines_matched, 5_000);
        assert!(many.page(0, 5).warnings.iter().any(|w| w.contains("first 2000 of 5000")));
    }
}
