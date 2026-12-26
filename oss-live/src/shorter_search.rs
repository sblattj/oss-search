//! The shorter searches `oss_search_repos` tries when nothing matches every
//! word. GitHub and npms.io both need (nearly) all words of a search to match,
//! so a long description of a project finds nothing although four of its words
//! would find it.
//!
//! The order is fixed and short, longest search first, because each step costs
//! one GitHub search out of 10 a minute without a login:
//!
//! 1. the search without filler words ("for", "library", "file format", ...);
//! 2. the first half (rounded up) of what is left: people name the thing
//!    first and qualify it later;
//! 3. the first two words of it.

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

/// The shorter searches for `query`, in the order to try them. Empty when the
/// search cannot or must not be loosened.
pub(crate) fn shorter_searches(query: &str) -> Vec<String> {
    if is_deliberate(query) {
        return Vec::new();
    }
    // `;` separates phrasings of the same question: each one is a shorter
    // search the caller already wrote.
    if query.contains(';') {
        let mut phrasings: Vec<String> = Vec::new();
        for phrasing in query.split(';').map(str::trim) {
            if !phrasing.is_empty() && !phrasings.iter().any(|p| p == phrasing) {
                phrasings.push(phrasing.to_string());
            }
        }
        phrasings.truncate(MAX_SHORTER);
        return phrasings;
    }
    let all: Vec<&str> = query.split_whitespace().collect();
    let mut core: Vec<&str> = all
        .iter()
        .copied()
        .filter(|w| !FILLER.contains(&w.to_lowercase().as_str()))
        .collect();
    if core.is_empty() {
        core = all.clone();
    }
    let mut steps = Vec::new();
    let mut previous = all.len();
    for keep in [core.len(), core.len().div_ceil(2), 2.min(core.len() - usize::from(!core.is_empty()))] {
        if keep > 0 && keep < previous {
            steps.push(core[..keep].join(" "));
            previous = keep;
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_filler_then_halves_then_two_words() {
        assert_eq!(
            shorter_searches("zorblat agent for quux web testing with natural language"),
            [
                "zorblat agent quux web testing natural language",
                "zorblat agent quux web",
                "zorblat agent"
            ]
        );
        assert_eq!(shorter_searches("zorblat file format parser"), ["zorblat parser", "zorblat"]);
        assert_eq!(shorter_searches("zorblat parser"), ["zorblat"]);
    }

    #[test]
    fn nothing_to_drop_means_no_steps() {
        for q in ["", "   ", "zorblat", "library", "@acme/zorblat"] {
            assert!(shorter_searches(q).is_empty(), "{q:?}");
        }
    }

    #[test]
    fn a_search_of_only_filler_keeps_its_words() {
        assert_eq!(shorter_searches("file format tools"), ["file format"]);
    }

    #[test]
    fn repeated_phrasings_are_tried_once() {
        assert_eq!(shorter_searches("zorb a; zorb a;; quux b"), ["zorb a", "quux b"]);
    }

    #[test]
    fn deliberate_searches_are_left_alone() {
        for q in ["\"a b c\" d", "zorb user:acme parser", "zorb NOT parser x", "zorb parser -demo"] {
            assert!(shorter_searches(q).is_empty(), "{q:?}");
        }
    }

    #[test]
    fn phrasings_are_tried_one_by_one_and_bounded() {
        assert_eq!(shorter_searches("zorb a; zorb b"), ["zorb a", "zorb b"]);
        assert_eq!(shorter_searches("a b;c d;e f;g h").len(), MAX_SHORTER);
        assert!(shorter_searches("zorb;").len() <= 1);
    }

    #[test]
    fn never_more_than_the_bound() {
        let long = vec!["zorb"; 60].join(" ");
        assert!(shorter_searches(&long).len() <= MAX_SHORTER);
    }
}
