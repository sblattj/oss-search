//! Python, Rust and .NET packages for `oss_search_repos`: crates.io and NuGet
//! through their own search, PyPI through ecosyste.ms (PyPI has no word search
//! for programs, see `oss_facade::PypiClient`).
//!
//! The registries match differently from a person's sentence: PyPI's index
//! wants every word, crates.io also counts words in the readme, and none of
//! them knows that "library" or "in rust" is not part of what is looked for.
//! So filler words go first, neighbouring word pairs are asked as well where
//! the whole search gives little, and the rows are ordered here: by how many of
//! the words a package has, then by how much it is used.
//!
//! The best rows of each registry are looked up on ecosyste.ms for their
//! repository, dependents and stars. A registry that is down, slow or answers
//! something odd is named in the statuses and costs the others nothing: each
//! runs on its own, under its own time limit.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use std::ops::Range;
use std::collections::{BTreeMap, BTreeSet};

use oss_core::{shorten, BackendStatus};
use oss_facade::{is_gone, CratesIoClient, EcosystemsClient, EcosystemsPackageMeta, NugetClient, PackageHit, PackageOrder,
    PackagePage, PypiClient, Registry, CRATES_IO_SPACING,};
use tokio::task::JoinSet;
use tokio::time::{timeout_at, Instant};

use crate::repo_search::quoted;
use crate::shorter_search::{is_deliberate, FILLER};
use crate::status;
use crate::LiveEngineConfig;

/// Best rows kept from one registry. Each costs one lookup at ecosyste.ms.
const KEEP: usize = 8;
/// The same when only one registry is asked.
const KEEP_ALONE: usize = 15;
/// With fewer rows than this, pairs of words are asked as well.
const FEW: usize = 5;
/// Pairs asked per wording.
const MAX_PAIRS: usize = 3;

/// Wordings asked per call; crates.io's one request a second allows no more.
const MAX_WORDINGS: usize = 4;

/// Time a question needs at least for its answer.
const ANSWER_TIME: Duration = Duration::from_millis(500);

/// Words that say where to look, not what for.
const PLACE_WORDS: &[(&str, Registry)] = &[
    ("python", Registry::Pypi),
    ("python3", Registry::Pypi),
    ("py", Registry::Pypi),
    ("pypi", Registry::Pypi),
    ("pip", Registry::Pypi),
    ("rust", Registry::CratesIo),
    ("rs", Registry::CratesIo),
    ("crate", Registry::CratesIo),
    ("crates", Registry::CratesIo),
    ("crates.io", Registry::CratesIo),
    ("cargo", Registry::CratesIo),
    ("c#", Registry::Nuget),
    ("csharp", Registry::Nuget),
    ("cs", Registry::Nuget),
    ("f#", Registry::Nuget),
    ("fsharp", Registry::Nuget),
    ("vb", Registry::Nuget),
    ("vb.net", Registry::Nuget),
    ("visual basic", Registry::Nuget),
    ("visual basic .net", Registry::Nuget),
    (".net", Registry::Nuget),
    ("dotnet", Registry::Nuget),
    ("nuget", Registry::Nuget),
];

/// The registry that holds the packages of a language, if it is one of ours.
pub(crate) fn registry_of_language(language: &str) -> Option<Registry> {
    let language = language.trim().to_lowercase();
    PLACE_WORDS
        .iter()
        .find(|(word, _)| *word == language)
        .map(|(_, registry)| *registry)
}

/// A place word inside a search. Two letters are too often something else, and
/// cargo and pip are also things that are shipped or seen.
fn place_word(word: &str) -> Option<Registry> {
    registry_of_language(word)
        .filter(|_| word.len() > 2 || word.ends_with('#'))
        .filter(|_| !["cargo", "pip"].contains(&word))
}

pub(crate) struct Registries {
    crates_io: CratesIoClient,
    nuget: NugetClient,
    pypi: PypiClient,
    limit: Duration,
}

impl Registries {
    pub fn make_ready(&self) {
        self.crates_io.make_ready();
    }

    pub fn new(config: &LiveEngineConfig, ecosystems: &EcosystemsClient, web: &oss_facade::WebClient) -> Self {
        let spacing = if config.uncapped_limiters { Duration::ZERO } else { CRATES_IO_SPACING };
        Self {
            crates_io: CratesIoClient::with_base(&config.crates_io_base, spacing),
            nuget: NugetClient::with_base(&config.nuget_base).sharing(web),
            pypi: ecosystems.pypi_search(),
            limit: config.package_search_limit,
        }
    }

    /// How many questions can still be sent in time for an answer.
    fn room(&self, registry: Registry, until: Instant) -> usize {
        match registry {
            Registry::CratesIo => self.crates_io.turns_before(until - ANSWER_TIME),
            _ => usize::MAX,
        }
    }

    fn ask(&self, registry: Registry, question: &Question) -> Answer {
        let (words, order) = (question.words.join(" "), question.order);
        match registry {
            Registry::CratesIo => {
                let client = self.crates_io.clone();
                Box::pin(async move { client.search(&words, 100, order).await })
            }
            Registry::Nuget => {
                let client = self.nuget.clone();
                Box::pin(async move { client.search(&words, 30).await })
            }
            Registry::Pypi => {
                let client = self.pypi.clone();
                Box::pin(async move { client.search(&words, 50, order).await })
            }
        }
    }
}

type Answer = Pin<Box<dyn Future<Output = oss_facade::Result<PackagePage>> + Send>>;

/// The words of one search, filler left out.
#[derive(Clone, Debug, PartialEq)]
struct Wording {
    words: Vec<String>,
    /// How many of them, from the start, name the thing itself. In "retry
    /// with exponential backoff" it is the first; the others describe it, and
    /// many a good package never mentions them.
    core: usize,
    /// Quoted: every word has to be there.
    /// The words in quotes: a package without one of them is no match.
    quoted: Vec<String>,
}

/// What follows these words describes the thing before them.
const DESCRIBING: &[&str] = &["with", "using", "that", "which", "supporting"];

/// One request to one registry.
#[derive(Clone, Debug, PartialEq)]
struct Question {
    /// The wording it belongs to, and its place among them.
    wording: Wording,
    nth: usize,
    /// The words asked for: all of them or a pair.
    words: Vec<String>,
    order: PackageOrder,
}

/// A package one of the registries found.
pub(crate) struct Package {
    pub hit: PackageHit,
    pub meta: Option<EcosystemsPackageMeta>,
    /// The lookup failed: dependents and stars are unknown, not zero.
    pub unknown: bool,
    /// Share of the searched words the package has, 0 to 1.
    pub words: f64,
    /// Those words and how much it is used, 0 to 1.
    pub fit: f64,
    /// Share of the words in each wording it was found by, by the wording's
    /// place in the plan.
    shares: Vec<(usize, f64)>,
    /// Like `fit`, but over all wordings: one that did not find it counts zero.
    pub fit_to_all: f64,
    /// The searches that found it, by their place in the call.
    pub wordings: Vec<usize>,
}

#[derive(Default)]
pub(crate) struct Found {
    pub packages: Vec<Package>,
    pub statuses: Vec<BackendStatus>,
    /// A registry or a lookup failed: the answer may miss something.
    pub partial: bool,
    /// Whether a package is named like the query stayed open somewhere.
    pub name_unknown: bool,
}

/// What to ask and where. No registries: the search names another language or
/// uses GitHub's search syntax, which they do not know.
#[derive(Debug, PartialEq)]
struct Plan {
    registries: Vec<Registry>,
    wordings: Vec<Wording>,
    /// The wordings as typed.
    phrases: Vec<String>,
    /// Which searches of the call each wording comes from.
    texts: Vec<Vec<usize>>,
    /// The searches as typed that can be a package name.
    names: Vec<String>,
    /// Phrases past what one call may ask.
    left_out: Vec<String>,
    /// Phrases in GitHub's search syntax.
    not_for_us: Vec<String>,
}

fn registries_for(language: Option<&str>) -> Vec<Registry> {
    match language {
        Some(language) => registry_of_language(language).into_iter().collect(),
        None => Registry::ALL.to_vec(),
    }
}

/// Quoted words and paths like "tokio::sync" are still words; every other sign
/// of intent only GitHub knows.
fn is_for_github(phrase: &str) -> bool {
    is_deliberate(phrase.replace('"', " ").replace("::", " ").trim())
}

fn plan(asked: &[String], language: Option<&str>) -> Plan {
    let mut registries = registries_for(language);
    let mut wordings: Vec<Wording> = Vec::new();
    let mut texts: Vec<Vec<usize>> = Vec::new();
    let (mut left_out, mut not_for_us, mut typed) = (Vec::new(), Vec::new(), Vec::new());
    let mut names = Vec::new();
    // "http client for rust" without a language given asks crates.io alone.
    let mut places = if language.is_some() { registries.clone() } else { Vec::new() };
    if language.is_none() {
        let query = asked.first().map_or("", String::as_str);
        let named: Vec<Registry> =
            query.split(';').filter(|p| !is_for_github(p)).flat_map(|p| Said::new(p).places()).collect();
        if !named.is_empty() {
            registries.retain(|r| named.contains(r));
            places = registries.clone();
        }
    }
    // `;` separates phrasings inside one search text.
    let phrases = asked.iter().enumerate().flat_map(|(nth, text)| text.split(';').map(move |p| (nth, p)));
    for (text, phrase) in phrases {
        let github_only = is_for_github(phrase);
        let said = Said::new(phrase);
        let phrase = phrase.replace('"', " ");
        let phrase = phrase.trim();
        if github_only {
            not_for_us.push(phrase.to_string());
            continue;
        }
        // Only the search itself can be a name; further wordings describe a need.
        let whole = asked.first().is_some_and(|query| query.replace('"', " ").trim() == phrase);
        if whole && phrase.contains(|c: char| c.is_ascii_alphanumeric()) && phrase.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
            names.push(phrase.to_string());
        }
        let (mut words, mut quoted): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
        let mut core = None;
        for (at, word) in said.words.iter().enumerate() {
            if said.quoted[at] {
                quoted.push(word.clone());
            } else {
                if DESCRIBING.contains(&word.as_str()) && !words.is_empty() {
                    core.get_or_insert(words.len());
                }
                let written_in = word == "written" && said.is(at + 1, "in");
                let joins = said.pointed.contains(&at) && said.place(at).is_none();
                if written_in || joins || said.is_place(at, &places) || FILLER.contains(&word.as_str()) {
                    continue;
                }
            }
            if !words.contains(word) {
                words.push(word.clone());
            }
        }
        if words.is_empty() {
            words = said.words;
        }
        let core = core.unwrap_or(words.len()).max(1);
        let wording = Wording { words, core, quoted };
        if let Some(same) = wordings.iter().position(|w| *w == wording) {
            texts[same].push(text);
        } else if wording.words.is_empty() {
        } else if wordings.len() == MAX_WORDINGS {
            left_out.push(phrase.to_string());
        } else {
            wordings.push(wording);
            typed.push(phrase.to_string());
            texts.push(vec![text]);
        }
    }
    if wordings.is_empty() {
        registries.clear();
    }
    Plan { registries, wordings, phrases: typed, texts, names, left_out, not_for_us }
}

/// A phrase taken apart.
struct Said {
    words: Vec<String>,
    /// Which of the words stood in quotes: they all count, as they are.
    quoted: Vec<bool>,
    /// The words after "in" that say where to look: "in python and rust".
    pointed: Range<usize>,
}

impl Said {
    fn new(phrase: &str) -> Self {
        let pieces: Vec<&str> = phrase.split('"').collect();
        let mut all: Vec<(String, bool)> = Vec::new();
        for (nth, piece) in pieces.iter().enumerate() {
            // A quote that is never closed quotes nothing.
            let quoted = nth % 2 == 1 && nth + 1 < pieces.len();
            // "tokio::sync" stands in texts as two words.
            for word in piece.replace("::", " ").split_whitespace() {
                let word = word.trim_matches(|c: char| ",:!?()[]".contains(c)).to_lowercase();
                let word = word.strip_suffix('.').unwrap_or(&word);
                if !quoted && word.contains('/') && word.split('/').all(|w| place_word(w).is_some()) {
                    all.extend(word.split('/').map(|w| (w.to_string(), false)));
                } else if !word.is_empty() {
                    all.push((word.to_string(), quoted));
                }
            }
        }
        // A sign alone, like "&", is in no text.
        if all.iter().any(|(w, _)| w.contains(char::is_alphanumeric)) {
            all.retain(|(w, _)| w.contains(char::is_alphanumeric));
        }
        let (words, quoted): (Vec<String>, Vec<bool>) = all.into_iter().unzip();
        let mut said = Self { words, quoted, pointed: 0..0 };
        for at in 1..said.words.len() {
            if !said.is(at - 1, "in") || said.place(at).is_none() {
                continue;
            }
            let mut end = at + 1;
            loop {
                let joined = usize::from(said.is(end, "and") || said.is(end, "or"));
                if said.place(end + joined).is_none() {
                    break;
                }
                end += joined + 1;
            }
            said.pointed = at..end;
        }
        said
    }

    fn is(&self, at: usize, word: &str) -> bool {
        self.words.get(at).is_some_and(|w| w == word) && !self.quoted[at]
    }

    /// The registry a word outside quotes names. Alone it is the search itself.
    fn place(&self, at: usize) -> Option<Registry> {
        let word = self.words.get(at).filter(|_| self.words.len() > 1 && !self.quoted[at])?;
        place_word(word)
    }

    /// Where the phrase says to look. "python interpreter in rust" is about
    /// Python and says Rust; without an "in" every language in it counts.
    fn places(&self) -> Vec<Registry> {
        let all = if self.pointed.is_empty() { 0..self.words.len() } else { self.pointed.clone() };
        all.filter_map(|at| self.place(at)).collect()
    }

    /// Is the word only there to say where to look? `asked` are the registries
    /// the call is for; any other language is what the search is about.
    fn is_place(&self, at: usize, asked: &[Registry]) -> bool {
        if self.pointed.contains(&at) {
            let places = self.places();
            return !asked.is_empty() && asked.iter().all(|r| places.contains(r));
        }
        if asked.len() != 1 || self.place(at) != Some(asked[0]) {
            return false;
        }
        // "private nuget server" wants a server for NuGet, not any server.
        let registry_name = ["pypi", "nuget", "crates.io"].iter().any(|name| self.is(at, name));
        let on_it = at > 0 && ["on", "from"].iter().any(|word| self.is(at - 1, word));
        let its_package =
            ["package", "packages", "library", "libraries"].iter().any(|word| self.is(at + 1, word));
        !registry_name || on_it || its_package
    }
}

/// One spelling for names a registry treats as the same package.
fn normal_name(registry: Registry, name: &str) -> String {
    let name = name.trim().to_lowercase();
    match registry {
        Registry::Nuget => name,
        Registry::CratesIo => name.replace('_', "-"),
        Registry::Pypi => {
            let mut out = String::with_capacity(name.len());
            for c in name.chars() {
                let c = if matches!(c, '_' | '.') { '-' } else { c };
                if c != '-' || !out.ends_with('-') {
                    out.push(c);
                }
            }
            out
        }
    }
}

pub(crate) fn same_name(registry: Registry, a: &str, b: &str) -> bool {
    normal_name(registry, a) == normal_name(registry, b)
}

/// A word without its ending, so "parsing", "parser" and "parse" are one.
fn stem(word: &str) -> String {
    let mut w = word.to_lowercase();
    if let Some(base) = w.strip_suffix("ies").filter(|b| b.len() > 1) {
        return format!("{base}y");
    }
    for ending in ["ings", "ing", "ers", "ed", "er", "es", "s", "e"] {
        if let Some(base) = w.strip_suffix(ending).filter(|b| b.len() >= 3) {
            w = base.to_string();
            break;
        }
    }
    // "mapping" is "map" with a doubled letter.
    let mut end = w.chars().rev();
    if w.len() > 3
        && let (Some(a), Some(b)) = (end.next(), end.next())
        && a == b
        && !"aeiouls".contains(a)
    {
        w.pop();
    }
    w
}

/// Which of the words does the package itself have, in its name, description
/// or keywords?
fn words_in(hit: &PackageHit, words: &[String]) -> Vec<bool> {
    let name = hit.name.to_lowercase();
    let text = format!(
        "{name} {} {}",
        hit.description.as_deref().unwrap_or(""),
        hit.keywords.join(" ")
    )
    .to_lowercase();
    let stems: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric() && c != '#' && c != '+')
        .filter(|w| !w.is_empty())
        .map(stem)
        .collect();
    words
        .iter()
        .map(|word| {
            // "real-time" stands in a text as two words, side by side.
            let parts: Vec<String> = word
                .split(|c: char| !c.is_alphanumeric() && c != '#' && c != '+')
                .filter(|part| !part.is_empty())
                .map(stem)
                .collect();
            if !parts.is_empty() && stems.windows(parts.len()).any(|some| some == parts) {
                return true;
            }
            let wanted = stem(word);
            // "progressbar2" has "progress"; "asynchronous" has "async".
            (wanted.len() >= 3 && name.contains(&wanted))
                || stems.iter().any(|s| {
                    *s == wanted
                        || (wanted.len() >= 5 && s.starts_with(&wanted))
                        || (s.len() >= 5 && wanted.starts_with(s.as_str()))
                })
        })
        .collect()
}

/// How much a package is used, 0 to 1. Counts grow by factors, so each step of
/// ten counts the same.
fn usage(hit: &PackageHit) -> f64 {
    let by_ten = |count: u64, from: f64, to: f64| {
        (((count as f64 + 1.0).log10() - from) / (to - from)).clamp(0.0, 1.0)
    };
    match hit.downloads {
        // A thousand to a billion.
        Some(downloads) => by_ten(downloads, 3.0, 9.0),
        // PyPI, and names only the lookup knows: 0 to 10 000.
        None => by_ten(hit.dependents.unwrap_or(0), 0.0, 4.0),
    }
}

fn fit(words: f64, hit: &PackageHit) -> f64 {
    words * (0.3 + 0.7 * usage(hit))
}

/// The share of words over all searches of the call, `texts` says which search
/// each wording is from. A search without an answer is left out, one that did
/// not find the package counts zero.
fn share_of_all(shares: &[(usize, f64)], texts: &[Vec<usize>], answered: &BTreeSet<usize>) -> f64 {
    let mut best: BTreeMap<usize, f64> = BTreeMap::new();
    for (nth, texts) in texts.iter().enumerate() {
        let share = shares.iter().find(|(of, _)| *of == nth).map_or(0.0, |(_, share)| *share);
        if share > 0.0 || answered.contains(&nth) {
            for &text in texts {
                let known = best.entry(text).or_insert(0.0);
                *known = known.max(share);
            }
        }
    }
    best.values().sum::<f64>() / best.len().max(1) as f64
}

/// The share of the wording's words the package has. A registry that says it
/// matched a word we cannot see may have it from the keywords (PyPI's rows
/// come without them), which counts in full, or from a readme that only
/// mentions it (crates.io, NuGet), which counts half.
fn share_of_words(hit: &PackageHit, question: &Question) -> f64 {
    let Wording { words, core, quoted } = &question.wording;
    let seen = words_in(hit, words);
    // NuGet also gives packages with only some of the words.
    let told = |word: &String| hit.registry != Registry::Nuget && question.words.contains(word);
    if words.iter().zip(&seen).any(|(word, seen)| !seen && quoted.contains(word) && !told(word)) {
        return 0.0;
    }
    let weight = |at: usize| if at < *core { 1.0 } else { 0.5 };
    let unseen_value = if hit.registry == Registry::Pypi { 1.0 } else { 0.5 };
    if hit.registry != Registry::Pypi && !seen.contains(&true) {
        return 0.0;
    }
    let sum: f64 = words
        .iter()
        .zip(seen)
        .enumerate()
        .map(|(at, (word, seen))| match seen {
            true => weight(at),
            false if question.words.contains(word) => weight(at) * unseen_value,
            false => 0.0,
        })
        .sum();
    sum / (0..words.len()).map(weight).sum::<f64>().max(0.5)
}

/// First the whole wording; `parts` are the thing without its description and
/// the neighbouring words two by two.
fn questions(registry: Registry, wordings: &[Wording], parts: bool) -> Vec<Question> {
    let mut out = Vec::new();
    for (nth, wording) in wordings.iter().enumerate() {
        if parts && !wording.quoted.is_empty() {
            continue;
        }
        // PyPI's index takes no longer search.
        let fitting = match registry {
            Registry::Pypi => PypiClient::fitting(&wording.words),
            _ => wording.words.clone(),
        };
        let words = if parts { &wording.words } else { &fitting };
        let mut add = |words: &[String], order| {
            // A part that is too long for PyPI is only an extra.
            if parts && registry == Registry::Pypi && PypiClient::fitting(words).len() < words.len() {
                return;
            }
            out.push(Question { wording: wording.clone(), nth, words: words.to_vec(), order });
        };
        if !parts {
            // By relevance alone the best known crates come after hundreds of
            // small ones that repeat the words. One request a second leaves
            // time for both orders of the first wording only.
            if registry == Registry::CratesIo {
                add(words, PackageOrder::Downloads);
            }
            if registry != Registry::CratesIo || nth == 0 {
                add(words, PackageOrder::Relevance);
            }
        } else if nth == 0 {
            if wording.core < words.len() {
                let order = match registry {
                    Registry::CratesIo => PackageOrder::Downloads,
                    _ => PackageOrder::Dependents,
                };
                add(&words[..wording.core], order);
            }
            if words.len() > 2 {
                // crates.io allows one request a second: only first and last.
                let all: Vec<&[String]> = words.windows(2).collect();
                let some = if registry == Registry::CratesIo { 2 } else { MAX_PAIRS };
                let first = all.len().min(some - 1);
                for pair in all[..first].iter().chain(all[first..].last()) {
                    add(pair, PackageOrder::Relevance);
                }
            }
        }
    }
    out
}

struct Searched {
    /// The wordings with at least one answer.
    answered: BTreeSet<usize>,
    packages: Vec<Package>,
    asked: usize,
    /// What went wrong, by the place of the wording.
    failures: Vec<(usize, String)>,
    more: bool,
}

async fn search_one(registries: &Registries, registry: Registry, wordings: &[Wording], until: Instant) -> Searched {
    let mut out = Searched { answered: BTreeSet::new(), packages: Vec::new(), asked: 0, failures: Vec::new(), more: false };
    // PyPI's index wants every word, so the parts go along at once.
    let mut rounds = vec![questions(registry, wordings, false)];
    let parts = questions(registry, wordings, true);
    if registry == Registry::Pypi {
        rounds[0].extend(parts);
    } else {
        rounds.push(parts);
    }
    for (round, mut questions) in rounds.into_iter().enumerate() {
        let enough = out.packages.iter().filter(|p| p.words >= 0.5).count() >= FEW;
        if questions.is_empty() || (round > 0 && (enough || !out.failures.is_empty())) {
            break;
        }
        out.asked += questions.len();
        questions.retain(|question| {
            // Nothing is left when the first word alone is too long.
            let sendable = !question.words.is_empty();
            if !sendable {
                out.failures.push((question.nth, "a word is longer than it accepts".to_string()));
            }
            sendable
        });
        let room = registries.room(registry, until);
        if room < questions.len() {
            // The second round is an extra, so leaving some of it out is no failure.
            let waiting = questions.split_off(room);
            if round > 0 {
                out.asked -= waiting.len();
            } else {
                let why = format!("no turn in time, {} takes one request a second", registry.label());
                out.failures.extend(waiting.into_iter().map(|q| (q.nth, why.clone())));
            }
        }
        let mut open: Vec<usize> = questions.iter().map(|q| q.nth).collect();
        let mut running = JoinSet::new();
        for question in questions {
            let answer = registries.ask(registry, &question);
            running.spawn(async move { (question, answer.await) });
        }
        loop {
            match timeout_at(until, running.join_next()).await {
                Ok(None) => break,
                Ok(Some(Ok((question, Ok(page))))) => {
                    close(&mut open, question.nth);
                    out.answered.insert(question.nth);
                    out.more |= page.total.is_some_and(|t| t > page.hits.len() as u64);
                    for hit in page.hits {
                        add_match(&mut out.packages, hit, &question);
                    }
                }
                Ok(Some(Ok((question, Err(e))))) => {
                    close(&mut open, question.nth);
                    out.failures.push((question.nth, e.to_string()));
                }
                Ok(Some(Err(_))) => {}
                Err(_) => {
                    break;
                }
            }
        }
        // Still open: too slow, or its task broke.
        let why = format!("no answer within the {} s package registries get", registries.limit.as_secs_f32());
        out.failures.extend(open.into_iter().map(|nth| (nth, why.clone())));
    }
    out
}

fn close(open: &mut Vec<usize>, nth: usize) {
    if let Some(at) = open.iter().position(|o| *o == nth) {
        open.swap_remove(at);
    }
}

/// Keep one entry per package, with the best share of words any question gave.
fn add_match(packages: &mut Vec<Package>, hit: PackageHit, question: &Question) {
    let words = share_of_words(&hit, question);
    let fit = fit(words, &hit);
    let found_by = (words >= 0.5).then_some(question.nth);
    match packages.iter_mut().find(|p| same_name(hit.registry, &p.hit.name, &hit.name)) {
        Some(known) => {
            match known.shares.iter_mut().find(|(nth, _)| *nth == question.nth) {
                Some((_, share)) => *share = share.max(words),
                None => known.shares.push((question.nth, words)),
            }
            known.wordings.extend(found_by);
            if fit > known.fit {
                (known.words, known.fit) = (words, fit);
            }
        }
        None => {
            let wordings = found_by.into_iter().collect();
            let shares = vec![(question.nth, words)];
            packages.push(Package { hit, meta: None, unknown: false, words, fit, shares, fit_to_all: 0.0, wordings });
        }
    }
}

/// Best first, a package named like the search before all. Rows with less than
/// half the words are left out. Adds the name itself when the registry's
/// search did not give it: the lookup tells whether it exists. Also says
/// whether good rows were left out for want of room.
fn best(registry: Registry, mut packages: Vec<Package>, names: &[String], keep: usize) -> (Vec<Package>, bool) {
    let is_named = |p: &Package| names.iter().any(|n| same_name(registry, &p.hit.name, n));
    packages.retain(|p| p.words >= 0.5 || is_named(p));
    packages.sort_by(|a, b| {
        is_named(b)
            .cmp(&is_named(a))
            .then(b.fit.total_cmp(&a.fit))
            .then_with(|| a.hit.name.cmp(&b.hit.name))
    });
    let cut = packages.len() > keep;
    packages.truncate(keep);
    for named in packages.iter_mut().filter(|p| is_named(p)) {
        named.words = 1.0;
        // The name is the search itself, the first wording.
        named.shares.retain(|(nth, _)| *nth != 0);
        named.shares.push((0, 1.0));
    }
    (packages, cut)
}

fn only_a_name(registry: Registry, name: &str) -> Package {
    Package {
        hit: PackageHit {
            registry,
            name: name.to_string(),
            description: None,
            keywords: Vec::new(),
            url: registry.package_url(name),
            repository: None,
            downloads: None,
            dependents: None,
            latest_version: None,
        },
        meta: None,
        unknown: false,
        words: 1.0,
        fit: 0.0,
        shares: vec![(0, 1.0)],
        fit_to_all: 0.0,
        // Only the search itself can be a name, and it is the first.
        wordings: vec![0],
    }
}

async fn one_registry(
    registries: &Registries,
    ecosystems: &EcosystemsClient,
    registry: Registry,
    plan: &Plan,
    deadline: Instant,
) -> Found {
    let started = Instant::now();
    let until = deadline.min(started + registries.limit);
    let searched = search_one(registries, registry, &plan.wordings, until).await;
    let label = registry.label();
    let keep = if plan.registries.len() == 1 { KEEP_ALONE } else { KEEP };
    let (mut packages, cut) = best(registry, searched.packages, &plan.names, keep);
    let mut guessed = 0;
    for name in &plan.names {
        if !packages.iter().any(|p| same_name(registry, &p.hit.name, name)) {
            packages.insert(0, only_a_name(registry, name));
            guessed += 1;
        }
    }

    // The lookups run together, each on its own clock.
    let until = deadline.min(started + registries.limit * 3 / 2);
    let mut lookups = JoinSet::new();
    for (i, package) in packages.iter().enumerate() {
        let (client, name) = (ecosystems.clone(), normal_lookup(registry, &package.hit.name));
        lookups.spawn(async move {
            (i, timeout_at(until, client.package_metadata(registry.ecosystems_name(), &name)).await)
        });
    }
    let asked = packages.len();
    for package in &mut packages {
        package.unknown = true;
    }
    let mut first_error = None;
    while let Some(done) = lookups.join_next().await {
        match done {
            Ok((i, Ok(Ok(meta)))) => {
                packages[i].unknown = false;
                packages[i].meta = meta;
            }
            Ok((_, Ok(Err(e)))) => {
                first_error.get_or_insert(e.to_string());
            }
            _ => {
                first_error.get_or_insert("no answer in time".to_string());
            }
        }
    }
    let failed = packages.iter().filter(|p| p.unknown).count();
    let named = |p: &Package| plan.names.iter().any(|n| same_name(registry, &p.hit.name, n));
    let name_unknown = packages.iter().any(|p| p.unknown && named(p));
    // A guessed name nobody knows is no package, nor is one taken back.
    let known = |p: &Package| p.meta.as_ref().is_some_and(|m| !is_gone(m.status.as_deref()));
    let guesses: Vec<Package> = packages.drain(..guessed).filter(known).collect();
    packages.splice(0..0, guesses);
    for package in &mut packages {
        let mut texts: Vec<usize> =
            package.wordings.iter().flat_map(|&w| plan.texts[w].iter().copied()).collect();
        texts.sort_unstable();
        texts.dedup();
        package.wordings = texts;
        if let Some(meta) = &package.meta {
            let hit = &mut package.hit;
            hit.description = hit.description.take().or_else(|| meta.description.clone());
            hit.dependents = meta.dependent_packages_count.or(hit.dependents);
            package.fit = package.fit.max(fit(package.words, hit));
        }
        package.fit_to_all = fit(share_of_all(&package.shares, &plan.texts, &searched.answered), &package.hit);
    }

    let mut notes = Vec::new();
    if registry == Registry::Pypi {
        notes.push("searched through ecosyste.ms: finds words in names, descriptions and keywords only, and new packages after a delay".to_string());
    }
    if searched.more || cut {
        notes.push("has more matches than were ranked; narrow the search to see others".to_string());
    }
    // What is missing, and why.
    let mut troubles: Vec<(String, String)> = Vec::new();
    let broken = searched.failures.len();
    if broken > 0 {
        // One part per reason, each with its wordings.
        let mut parts: Vec<(&str, usize, BTreeSet<usize>)> = Vec::new();
        for (nth, why) in &searched.failures {
            let at = parts.iter().position(|p| p.0 == why).unwrap_or_else(|| {
                parts.push((why, 0, BTreeSet::new()));
                parts.len() - 1
            });
            parts[at].1 += 1;
            parts[at].2.insert(*nth);
        }
        for (why, count, which) in parts {
            let whose = if plan.wordings.len() > 1 {
                format!(", for {}", names_of(which.iter().map(|&nth| &plan.phrases[nth])))
            } else {
                String::new()
            };
            troubles.push((format!("{count} of {} searches failed{whose}", searched.asked), why.to_string()));
        }
    }
    if !plan.left_out.is_empty() {
        let which = names_of(&plan.left_out);
        troubles.push((format!("not searched: {which}"), format!("only {MAX_WORDINGS} phrasings are searched here")));
    }
    if !plan.not_for_us.is_empty() {
        let which = names_of(&plan.not_for_us);
        troubles.push((format!("not searched: {which}"), "GitHub's search syntax".to_string()));
    }
    if registry == Registry::Pypi {
        for (wording, phrase) in plan.wordings.iter().zip(&plan.phrases) {
            let sent = PypiClient::fitting(&wording.words).len();
            if (1..wording.words.len()).contains(&sent) {
                troubles.push((
                    format!("{} was cut", names_of([phrase])),
                    format!("too long, only its first {sent} words are searched together"),
                ));
            }
        }
    }
    if failed > 0 {
        troubles.push((
            format!("{failed} of {asked} package lookups at ecosyste.ms failed, their dependents and stars are unknown"),
            first_error.unwrap_or_default(),
        ));
    }
    let incomplete = !troubles.is_empty();
    if incomplete {
        // What is missing goes first and whole, the rest while there is room.
        let mut told = told_whole(&troubles);
        for note in std::mem::take(&mut notes) {
            if told.chars().count() + note.chars().count() < 370 {
                told = format!("{told}; {note}");
            }
        }
        notes.push(told);
    }
    let detail = notes.join("; ");
    let state = if broken > 0 && broken == searched.asked {
        BackendStatus { detail: Some(detail), ..status::unavailable(label, "") }
    } else if incomplete {
        BackendStatus { detail: Some(detail), ..status::degraded(label, "") }
    } else if detail.is_empty() {
        status::ok(label)
    } else {
        status::ok_with(label, detail)
    };
    Found { packages, statuses: vec![state], partial: incomplete, name_unknown }
}

/// A status cut in the middle would lose names, so the reasons are shortened
/// here one by one: what is missing is always named.
fn told_whole(troubles: &[(String, String)]) -> String {
    const ROOM: usize = 330;
    let named: usize = troubles.iter().map(|(what, _)| what.chars().count() + 5).sum();
    let each = (ROOM.saturating_sub(named) / troubles.len().max(1)).saturating_sub(5).max(20);
    let parts = troubles.iter().map(|(what, why)| {
        // The status names the service already: "answered 503" is enough.
        let why = why.find("answered ").map_or(why.as_str(), |at| &why[at..]);
        format!("{what} ({})", shorten(why.trim_end_matches([' ', ':']), each))
    });
    parts.collect::<Vec<_>>().join("; ")
}

/// Each phrase, shortened; past a handful only how many more there are.
fn names_of<'a>(phrases: impl IntoIterator<Item = &'a String>) -> String {
    const MOST: usize = 5;
    let mut names: Vec<String> = phrases.into_iter().map(|phrase| shorten(phrase, 16)).collect();
    let more = names.len().saturating_sub(MOST);
    names.truncate(MOST);
    let named = quoted(&names);
    if more > 0 { format!("{named} and {more} more") } else { named }
}

/// ecosyste.ms keeps NuGet names in lower case.
fn normal_lookup(registry: Registry, name: &str) -> String {
    match registry {
        Registry::Nuget => name.to_lowercase(),
        Registry::Pypi => normal_name(registry, name),
        Registry::CratesIo => name.to_string(),
    }
}

/// Ask the registries that fit the search. Never fails: what went wrong is in
/// the statuses.
pub(crate) async fn search(
    registries: Option<&Registries>,
    ecosystems: &EcosystemsClient,
    asked: &[String],
    language: Option<&str>,
    deadline: Instant,
) -> Found {
    let Some(registries) = registries else { return Found::default() };
    let plan = plan(asked, language);
    if plan.wordings.is_empty() {
        let registries = registries_for(language);
        // One search in that syntax was meant for GitHub alone; of several
        // wordings each one that was not searched is named.
        let partial = plan.not_for_us.len() > 1 && !registries.is_empty();
        let why = "package registries do not know GitHub's search syntax";
        let tell = |r: &Registry| match partial {
            true => status::degraded(r.label(), format!("not searched: {} ({why})", names_of(&plan.not_for_us))),
            false => status::ok_with(r.label(), format!("not asked: {why}")),
        };
        return Found { statuses: registries.iter().map(tell).collect(), partial, ..Found::default() };
    }
    let one = |registry: Registry| {
        let plan = &plan;
        async move {
            if !plan.registries.contains(&registry) {
                return None;
            }
            Some(one_registry(registries, ecosystems, registry, plan, deadline).await)
        }
    };
    let (pypi, crates_io, nuget) =
        tokio::join!(one(Registry::Pypi), one(Registry::CratesIo), one(Registry::Nuget));
    let mut found = Found::default();
    for one in [pypi, crates_io, nuget].into_iter().flatten() {
        found.packages.extend(one.packages);
        found.statuses.extend(one.statuses);
        found.partial |= one.partial;
        found.name_unknown |= one.name_unknown;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    fn wording(text: &str) -> Wording {
        let words = words(text);
        Wording { core: words.len(), words, quoted: Vec::new() }
    }

    fn plan(query: &str, language: Option<&str>) -> Plan {
        super::plan(&[query.to_string()], language)
    }

    fn hit(registry: Registry, name: &str, description: &str, used: u64) -> PackageHit {
        PackageHit {
            description: Some(description.to_string()),
            downloads: (registry != Registry::Pypi).then_some(used),
            dependents: (registry == Registry::Pypi).then_some(used),
            ..only_a_name(registry, name).hit
        }
    }

    #[test]
    fn a_language_asks_only_its_own_registry() {
        for (language, registry) in [
            ("Python", Registry::Pypi),
            ("rust", Registry::CratesIo),
            ("C#", Registry::Nuget),
            ("dotnet", Registry::Nuget),
            ("F#", Registry::Nuget),
        ] {
            assert_eq!(plan("zorb parser", Some(language)).registries, [registry], "{language}");
        }
        for other in ["typescript", "go", "npm", "c", "java"] {
            assert!(plan("zorb parser", Some(other)).registries.is_empty(), "{other}");
        }
        assert_eq!(plan("zorb parser", None).registries, Registry::ALL);
    }

    #[test]
    fn a_language_named_in_the_search_is_a_place_not_a_word() {
        let p = plan("Zorb parser library for Rust", None);
        assert_eq!(p.registries, [Registry::CratesIo]);
        assert_eq!(p.wordings, [wording("zorb parser")]);
        // Alone it is what is looked for.
        assert_eq!(plan("rust", None).registries, Registry::ALL);
        // The language given wins over one in the text.
        assert_eq!(plan("rust bindings", Some("python")).registries, [Registry::Pypi]);
        assert_eq!(plan("rust bindings", Some("python")).wordings, [wording("rust bindings")]);
        let both = plan("python interpreter in rust", None);
        assert_eq!(both.registries, [Registry::CratesIo]);
        assert_eq!(both.wordings, [wording("python interpreter")]);
        let either = plan("rust python bridge", None);
        assert_eq!(either.registries.len(), 2);
        assert_eq!(either.wordings, [wording("rust python bridge")]);
        for (text, words) in [
            ("linter for python written in rust", "linter python"),
            ("parser for python in rust", "parser python"),
            ("crates.io client in rust", "crates.io client"),
        ] {
            let p = plan(text, None);
            assert_eq!((p.registries, p.wordings), (vec![Registry::CratesIo], vec![wording(words)]), "{text}");
        }
        let bindings = plan("rust library for python bindings", None);
        assert_eq!(bindings.registries, [Registry::Pypi, Registry::CratesIo]);
        assert_eq!(bindings.wordings, [wording("rust python bindings")]);
        let vm = super::plan(&["python interpreter in rust".into(), "python vm".into()], None);
        assert_eq!(vm.wordings, [wording("python interpreter"), wording("python vm")]);
        let any = super::plan(&["source parser".into(), "python parser".into()], None);
        assert_eq!(any.wordings[1], wording("python parser"), "it goes to all three");
        for text in ["zorb parser in python and rust", "zorb parser in Python, Rust", "zorb parser in rust/python"] {
            let p = plan(text, None);
            assert_eq!(p.registries, [Registry::Pypi, Registry::CratesIo], "{text}");
            assert_eq!(p.wordings, [wording("zorb parser")], "{text}");
        }
        let given = plan("zorb parser in rust or python", Some("python"));
        assert_eq!((given.registries, given.wordings), (vec![Registry::Pypi], vec![wording("zorb parser")]));
        // The registry can be the subject.
        for text in ["private nuget server", "pypi download statistics", "crates.io api client"] {
            assert_eq!(plan(text, None).wordings, [wording(text)]);
        }
        assert_eq!(plan("mirror for pypi", None).wordings, [wording("mirror pypi")]);
        assert_eq!(plan("nuget package for zorbs", None).wordings, [wording("zorbs")]);
        assert_eq!(plan("tokio::sync alternative", None).wordings, [wording("tokio sync alternative")]);
        assert_eq!(plan("pypi client", Some("python")).wordings, [wording("pypi client")]);
        assert_eq!(plan("zorb client on pypi", None).wordings, [wording("zorb client")]);
        let further = super::plan(&["zorb parser".into(), "rust zorb".into()], None);
        assert_eq!(further.registries, Registry::ALL, "only the query picks the place");
        assert_eq!(plan("cs homework", None).registries, Registry::ALL);
        assert_eq!(plan("cargo tracking", None).registries, Registry::ALL);
        assert_eq!(plan("cargo tracking", None).wordings, [wording("cargo tracking")]);
    }

    #[test]
    fn wordings_and_github_syntax() {
        let two = super::plan(&["zorb parser".into(), "quux".into()], None);
        assert_eq!(two.wordings, [wording("zorb parser"), wording("quux")]);
        assert!(two.names.is_empty(), "a further wording is not a name");
        let one = plan("zorb parser; quux", None);
        assert_eq!((one.wordings, one.registries), (two.wordings, two.registries));
        assert!(plan("zorb user:acme", None).registries.is_empty());
        assert!(plan("zorb NOT parser", None).registries.is_empty());
        let quoted = plan("\"zorb parser kit\"", None).wordings;
        assert_eq!(quoted, [Wording { quoted: wording("zorb parser kit").words, ..wording("zorb parser kit") }]);
        assert!(questions(Registry::Pypi, &quoted, true).is_empty(), "never loosened");
        let filler = plan("\"job system for games\"", None).wordings;
        assert_eq!(filler, [Wording { quoted: wording("job system for games").words, ..wording("job system for games") }]);
        let sign = plan("\"drag & drop\"", None).wordings;
        assert_eq!(sign, [Wording { quoted: wording("drag drop").words, ..wording("drag drop") }]);
        let around = plan("\"rate limiter\" library for rust", None);
        assert_eq!(around.registries, [Registry::CratesIo]);
        assert_eq!(around.wordings, [Wording { quoted: wording("rate limiter").words, ..wording("rate limiter") }]);
        assert_eq!(plan("5\" zorb library", None).wordings, [wording("5 zorb")], "a lone quote is none");
        let mixed = super::plan(&["zorb parser".into(), "quux user:acme".into()], None);
        assert_eq!(mixed.not_for_us, ["quux user:acme"]);
        assert_eq!(plan("library", None).wordings, [wording("library")]);
        assert!(plan("  ", None).registries.is_empty());
        assert_eq!(plan("Zorb.Json", None).names, ["Zorb.Json"]);
        assert!(plan("@acme/zorb", None).names.is_empty());
        assert!(plan("zorb parser", None).names.is_empty());
        assert!(plan("..", None).names.is_empty(), "that would be a path, not a package");
        let five = super::plan(&["a1; b1; c1".into(), "d1".into(), "E1 x".into(), "b1".into()], None);
        assert_eq!(five.wordings.len(), MAX_WORDINGS);
        assert_eq!(five.left_out, ["E1 x"]);
        assert_eq!(five.texts, [vec![0], vec![0, 3], vec![0], vec![1]]);
    }

    #[test]
    fn what_follows_with_only_describes_the_thing() {
        let p = plan("zorb library with exponential backoff", Some("python"));
        assert_eq!(p.wordings, [Wording { core: 1, ..wording("zorb exponential backoff") }]);
        let asked = questions(Registry::Pypi, &p.wordings, true);
        assert_eq!(asked[0].words, ["zorb"]);
        let share = |text, question: &Question| {
            share_of_words(&hit(Registry::CratesIo, "x", text, 0), question)
        };
        assert_eq!(share("zorb code until it works", &asked[0]), 0.5);
        assert_eq!(share("zorb with exponential backoff", &asked[0]), 1.0);
        assert_eq!(share("exponential growth", &asked[0]), 0.25 + 0.25);
    }

    #[test]
    fn endings_do_not_matter() {
        for (a, b) in [
            ("parsing", "parser"),
            ("parse", "parsing"),
            ("mapper", "mapping"),
            ("retries", "retry"),
            ("mocks", "mocking"),
            ("dates", "date"),
            ("cache", "caching"),
        ] {
            assert_eq!(stem(a), stem(b), "{a} {b}");
        }
        for (a, b) in [("dates", "data"), ("test", "text"), ("http", "html")] {
            assert_ne!(stem(a), stem(b), "{a} {b}");
        }
    }

    #[test]
    fn a_joined_word_matches_its_parts_side_by_side() {
        let has = |word: &str, text: &str| words_in(&hit(Registry::Nuget, "x", text, 0), &words(word))[0];
        assert!(has("real-time", "A real-time engine"));
        assert!(has("asp.net", "Helpers for ASP.NET"));
        assert!(has("c++", "Bindings for C++ code"));
        assert!(!has("real-time", "Time for real food"));
    }

    #[test]
    fn a_long_search_is_judged_by_what_was_sent() {
        let long: Vec<String> = (0..45).map(|i| format!("word{i:02}x")).collect();
        let asked = questions(Registry::Pypi, &[wording(&long.join(" "))], false);
        assert_eq!(asked[0].words.len(), 32);
        let share = share_of_words(&hit(Registry::Pypi, "x", "", 0), &asked[0]);
        assert!((share - 32.0 / 45.0).abs() < 1e-9, "{share}");
    }

    #[test]
    fn names_a_registry_treats_as_one() {
        assert!(same_name(Registry::Pypi, "Zorb.Tools", "zorb__tools"));
        assert!(same_name(Registry::CratesIo, "zorb_core", "zorb-core"));
        assert!(same_name(Registry::Nuget, "Zorb.Json", "zorb.json"));
        assert!(!same_name(Registry::Nuget, "Zorb.Json", "zorb-json"));
        assert!(!same_name(Registry::CratesIo, "zorb.core", "zorb-core"));
    }

    #[test]
    fn pairs_cover_both_ends() {
        let long = [wording("a1 b2 c3 d4 e5 f6")];
        let pairs = |registry| {
            questions(registry, &long, true).iter().map(|q| q.words.join(" ")).collect::<Vec<_>>()
        };
        assert_eq!(pairs(Registry::Pypi), ["a1 b2", "b2 c3", "e5 f6"]);
        assert_eq!(pairs(Registry::CratesIo), ["a1 b2", "e5 f6"]);
        assert!(questions(Registry::Pypi, &[wording("a1 b2")], true).is_empty());
        let three = questions(Registry::Nuget, &[wording("a1 b2 c3")], true);
        assert_eq!(three.len(), 2);
    }

    #[test]
    fn a_used_package_with_the_words_beats_small_ones_and_lookalikes() {
        let question = Question {
            nth: 0,
            wording: wording("command line argument parser"),
            words: words("command line argument parser"),
            order: PackageOrder::Relevance,
        };
        let text = "Command Line Argument Parser";
        let mut found = Vec::new();
        for h in [
            hit(Registry::CratesIo, "zorb-small", text, 900),
            hit(Registry::CratesIo, "random-numbers", "Gives numbers", 2_000_000_000),
            hit(Registry::CratesIo, "clapper", text, 1_500_000_000),
        ] {
            add_match(&mut found, h, &question);
        }
        let names: Vec<_> = best(Registry::CratesIo, found, &[], 8)
            .0
            .into_iter()
            .map(|p| p.hit.name)
            .collect();
        assert_eq!(names, ["clapper", "zorb-small"], "no word of the search, no row");
    }

    #[test]
    fn the_name_searched_for_is_first_and_never_dropped() {
        let question = Question {
            nth: 0,
            wording: wording("zorb_kit"),
            words: words("zorb_kit"),
            order: PackageOrder::Relevance,
        };
        let mut found = Vec::new();
        for i in 0..20 {
            let h = hit(Registry::Pypi, &format!("other-{i}"), "zorb_kit things", 9_000);
            add_match(&mut found, h, &question);
        }
        add_match(&mut found, hit(Registry::Pypi, "Zorb-Kit", "", 0), &question);
        let (rows, cut) = best(Registry::Pypi, found, &["zorb_kit".to_string()], 8);
        assert!(cut, "the caller is told that there was more");
        assert_eq!(rows[0].hit.name, "Zorb-Kit");
        assert_eq!(rows.len(), 8);
    }
}
