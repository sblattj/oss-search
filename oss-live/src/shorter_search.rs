//! The shorter searches `oss_search_repos` tries when nothing matches every
//! word. GitHub and npms.io both need (nearly) all words of a search to match,
//! so a long description of a project finds nothing although four of its words
//! would find it.
//!
//! The order is fixed and short, longest search first, because each step costs
//! one GitHub search out of 10 a minute without a login:
//!
//! 1. the search without filler words ("for", "library", "file format", ...);
//! 2. the half (rounded up) of what is left that says most;
//! 3. the two words that say most.
//!
//! Which words say most is looked up in [`COMMON`]: words that stand in the
//! texts of very many projects go first, and among equals the earlier word
//! stays, since people name the thing first and qualify it later.
//!
//! A programming language in the search is sent as GitHub's `language:`
//! instead of as a word: few Rust projects say "rust" in their description, but
//! GitHub knows what they are written in. With it even one word is a search.

use std::fmt;

/// Upper bound on extra searches per call.
pub(crate) const MAX_SHORTER: usize = 3;

/// Words that rarely appear in a project's name or description but make every
/// search that contains them stricter.
pub(crate) const FILLER: &[&str] = &[
    "a", "an", "and", "the", "for", "with", "of", "in", "on", "to", "using", "via", "by", "from",
    "that", "is", "are", "library", "libraries", "framework", "frameworks", "tool", "tools",
    "toolkit", "package", "packages", "module", "engine", "software", "system", "app",
    "application", "file", "files", "format", "formats",
];

/// Words that say little about which project is meant. Counted in the names and
/// descriptions of 33,000 projects from GitHub, npm, crates.io and NuGet: each
/// stands in at least one of a hundred. Words from that count that name a
/// subject (a format like JSON, a protocol, a database, a language) or the kind
/// of thing ("manager", "server", "parser": "password manager" is one thing)
/// are left out, as are those in [`FILLER`]. The words of a question ("how do
/// i") are added.
const COMMON: &[&str] = &[
    "add", "agent", "agents", "ai", "all", "any", "api", "applications", "async", "based", "best",
    "build", "building", "built", "can", "cli", "code", "command", "compatible", "configuration",
    "content", "control", "convert", "core", "create", "cross", "custom", "data", "dependency",
    "do", "does", "easy", "extension", "extensions", "fast", "features", "first", "free", "full",
    "generate", "good", "guide", "high", "how", "i", "implementation", "integration", "interface",
    "into", "introduction", "language", "lightweight", "line", "local", "model", "models", "modern",
    "multi", "my", "native", "object", "objects", "one", "only", "open", "output", "performance",
    "platform", "plugin", "project", "projects", "protocol", "provides", "pure", "real", "run",
    "runtime", "safe", "service", "set", "shared", "simple", "single", "source", "standard",
    "string", "style", "support", "supports", "type", "typed", "types", "use", "used", "user",
    "utility", "version", "way", "web", "what", "which", "without", "written", "zero",
];

/// Language names that mean the language when they stand in a search, with
/// GitHub's name for it. Left out are names that are everyday words too ("c",
/// "r", "dart", "crystal") and those in [`WEB_LANGUAGES`].
const LANGUAGES: &[(&str, &str)] = &[
    ("python", "Python"),
    ("python3", "Python"),
    ("rust", "Rust"),
    ("golang", "Go"),
    ("go", "Go"),
    ("java", "Java"),
    ("kotlin", "Kotlin"),
    ("ruby", "Ruby"),
    ("php", "PHP"),
    ("c#", "C#"),
    ("csharp", "C#"),
    ("dotnet", "C#"),
    (".net", "C#"),
    ("f#", "F#"),
    ("c++", "C++"),
    ("cpp", "C++"),
    ("swift", "Swift"),
    ("scala", "Scala"),
    ("elixir", "Elixir"),
    ("haskell", "Haskell"),
];

/// Languages that are not made a limit: a search for one is mostly served by a
/// project in the other as well.
pub(crate) const WEB_LANGUAGES: &[&str] = &["javascript", "js", "node", "nodejs", "typescript", "ts"];

/// GitHub's name for a language word.
pub(crate) fn language_word(word: &str) -> Option<&'static str> {
    let word = word.trim_matches([',', '(', ')']).to_lowercase();
    LANGUAGES.iter().find(|(name, _)| *name == word).map(|(_, language)| *language)
}

/// Does the word say little about which project is meant?
pub(crate) fn says_little(word: &str) -> bool {
    let word = word.to_lowercase();
    FILLER.contains(&word.as_str()) || COMMON.contains(&word.as_str())
}

/// One shorter search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Step {
    pub words: String,
    /// GitHub's name of the language the search is limited to.
    pub language: Option<&'static str>,
}

/// As GitHub would take it.
impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.words)?;
        self.language.map_or(Ok(()), |language| write!(f, " language:{language}"))
    }
}

/// Quotes, qualifiers and boolean operators mean the caller chose the match
/// rules; loosening them would answer a different question.
pub(crate) fn is_deliberate(query: &str) -> bool {
    query.contains('"')
        || query.split_whitespace().any(|w| {
            matches!(w, "NOT" | "AND" | "OR")
                || (w.len() > 1 && w.starts_with('-'))
                || w.split_once(':').is_some_and(|(k, v)| !k.is_empty() && !v.is_empty())
        })
}

/// Where the search names the language of the project: after "in",
/// else the only language in it. With several, or next to "to" or "into" ("rust
/// to wasm"), languages are what the search is about.
fn language_at(words: &[&str]) -> Option<(usize, &'static str)> {
    let is = |at: usize, word: &str| words.get(at).is_some_and(|w| w.eq_ignore_ascii_case(word));
    let mut found = words.iter().enumerate().filter_map(|(at, w)| Some((at, language_word(w)?)));
    let pointed = found.clone().rfind(|(at, _)| *at > 0 && is(at - 1, "in"));
    let only = |place: &(usize, &str)| {
        words.iter().enumerate().all(|(at, w)| at == place.0 || !WEB_LANGUAGES.contains(&w.to_lowercase().as_str()))
    };
    let (at, language) = pointed.or_else(|| found.next().filter(|_| found.next().is_none()).filter(only))?;
    let is_turn = |at: usize| is(at, "to") || is(at, "into");
    let end_of_a_way = is_turn(at + 1) || (at > 0 && is_turn(at - 1));
    // "go" is mostly a language when it closes the search.
    let only_go = is(at, "go") && at + 1 < words.len();
    (words.len() > 1 && !end_of_a_way && !only_go).then_some((at, language))
}

/// The shorter searches for `query`, in the order to try them. Empty when the
/// search cannot or must not be loosened. `with_language`: may a language in
/// the search become a limit?
pub(crate) fn shorter_searches(query: &str, with_language: bool) -> Vec<Step> {
    if is_deliberate(query) {
        return Vec::new();
    }
    // `;` separates phrasings of the same question: each one is a shorter
    // search the caller already wrote.
    if query.contains(';') {
        let mut phrasings: Vec<Step> = Vec::new();
        for phrasing in query.split(';').map(str::trim) {
            if !phrasing.is_empty() && !phrasings.iter().any(|p| p.words == phrasing) {
                phrasings.push(Step { words: phrasing.to_string(), language: None });
            }
        }
        phrasings.truncate(MAX_SHORTER);
        return phrasings;
    }
    let all: Vec<&str> = query.split_whitespace().collect();
    let place = language_at(&all).filter(|_| with_language);
    let language = place.map(|(_, language)| language);
    let rest: Vec<&str> =
        all.iter().enumerate().filter(|(at, _)| place.is_none_or(|(p, _)| p != *at)).map(|(_, w)| *w).collect();
    let mut core: Vec<&str> =
        rest.iter().copied().filter(|w| !FILLER.contains(&w.to_lowercase().as_str())).collect();
    if core.is_empty() {
        core = rest;
    }
    // Places of the words, those that say most first. Stable: earlier words win.
    let mut telling: Vec<usize> = (0..core.len()).collect();
    telling.sort_by_key(|&at| says_little(core[at]));
    let few = if language.is_some() { 1 } else { 2.min(core.len() - usize::from(!core.is_empty())) };
    let mut steps = Vec::new();
    let mut previous = all.len();
    for keep in [core.len(), core.len().div_ceil(2), few] {
        if keep > 0 && keep < previous {
            let mut kept = telling[..keep].to_vec();
            kept.sort_unstable();
            let words = kept.iter().map(|&at| core[at]).collect::<Vec<_>>().join(" ");
            steps.push(Step { words, language });
            previous = keep;
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(query: &str) -> Vec<String> {
        shorter_searches(query, true).iter().map(Step::to_string).collect()
    }

    #[test]
    fn drops_filler_then_keeps_the_words_that_say_most() {
        assert_eq!(
            steps("zorblat agent for quux web testing with natural blorp"),
            [
                "zorblat agent quux web testing natural blorp",
                "zorblat quux testing natural",
                "zorblat quux"
            ]
        );
        assert_eq!(steps("zorblat file format parser"), ["zorblat parser", "zorblat"]);
        assert_eq!(steps("fast simple zorblat"), ["fast zorblat"]);
        assert_eq!(steps("zorblat parser"), ["zorblat"]);
        assert_eq!(steps("password manager teams shared vault").last().unwrap(), "password manager");
        assert_eq!(steps("how do i parse zorblat tables").last().unwrap(), "parse zorblat");
    }

    #[test]
    fn a_language_is_searched_as_a_language() {
        assert_eq!(
            steps("docx run properties rust"),
            [
                "docx run properties language:Rust",
                "docx properties language:Rust",
                "docx language:Rust"
            ]
        );
        assert_eq!(steps("zorblat in python"), ["zorblat language:Python"]);
        assert_eq!(steps("zorblat quux c#")[0], "zorblat quux language:C#");
        // The one after "in" says where to look, the other what for.
        assert_eq!(steps("python zorblat in rust")[0], "python zorblat language:Rust");
    }

    #[test]
    fn a_language_the_search_is_about_stays_a_word() {
        for q in ["zorblat rust python bridge", "rust to zorblat quux", "zorblat quux to python", "rust", "go to zorblat quux"] {
            assert!(!steps(q).iter().any(|s| s.contains("language:")), "{q:?}: {:?}", steps(q));
        }
        // The caller asks without languages when it cannot use one.
        assert!(shorter_searches("zorblat quux rust", false).iter().all(|s| s.language.is_none()));
    }

    #[test]
    fn nothing_to_drop_means_no_steps() {
        for q in ["", "   ", "zorblat", "library", "@acme/zorblat"] {
            assert!(steps(q).is_empty(), "{q:?}");
        }
    }

    #[test]
    fn a_search_of_only_common_words_keeps_the_first() {
        assert_eq!(steps("fast simple api"), ["fast simple"]);
    }

    #[test]
    fn repeated_phrasings_are_tried_once() {
        assert_eq!(steps("zorb a; zorb a;; quux b"), ["zorb a", "quux b"]);
    }

    #[test]
    fn deliberate_searches_are_left_alone() {
        for q in ["\"a b c\" d", "zorb user:acme parser", "zorb NOT parser x", "zorb parser -demo"] {
            assert!(steps(q).is_empty(), "{q:?}");
        }
    }

    #[test]
    fn phrasings_are_tried_one_by_one_and_bounded() {
        assert_eq!(steps("zorb a; zorb b"), ["zorb a", "zorb b"]);
        assert_eq!(steps("a b;c d;e f;g h").len(), MAX_SHORTER);
        assert!(steps("zorb;").len() <= 1);
    }

    #[test]
    fn never_more_than_the_bound() {
        let long = vec!["zorb"; 60].join(" ");
        assert!(steps(&long).len() <= MAX_SHORTER);
        assert!(steps(&format!("{long} rust")).len() <= MAX_SHORTER);
    }
}
