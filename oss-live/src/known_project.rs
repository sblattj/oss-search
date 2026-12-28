//! The one extra look-up of a project search. GitHub's search wants the words
//! in a project's name, description or topics, and gives the best 25 at most.
//! Two kinds of search miss a project everybody means that way:
//!
//! - its owner and name ("acme quux" for `acme/quux`): an owner is not searched
//!   at all. Two words that could be both are looked up as one address.
//! - its name and what it is ("quux programming language"): many projects about
//!   it say so in their description, it does not. It does in its README, so the
//!   search is sent once more for READMEs, and of that answer only projects
//!   count that are named by a word of the search (see [`is_meant`]).
//!
//! A search gets one of the two or none, never both.

use oss_facade::{EcosystemsRepoMeta, GitHubRepoHit};

use crate::shorter_search::{is_deliberate, language_word, says_little, FILLER, WEB_LANGUAGES};
use crate::util::days_since;

/// The extra look-up a search gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LookUp {
    /// The repository at `owner/name`.
    Address(String),
    /// Projects whose README has the words.
    Readme(String),
}

/// The look-up for `query`, if it is one that needs it.
pub(crate) fn look_up_for(query: &str) -> Option<LookUp> {
    if is_deliberate(query) || query.contains(';') {
        return None;
    }
    let words: Vec<&str> = query.split_whitespace().collect();
    match words[..] {
        [owner, name] if is_owner(owner) && is_repo_name(name) => Some(LookUp::Address(format!("{owner}/{name}"))),
        [_, _, _, ..] if words.iter().any(|w| can_be_the_name(w)) => {
            Some(LookUp::Readme(format!("{} in:readme", words.join(" "))))
        }
        _ => None,
    }
}

/// What GitHub allows as the name of an account.
fn is_owner(word: &str) -> bool {
    word.len() <= 39
        && !word.starts_with('-')
        && !word.ends_with('-')
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// What GitHub allows as the name of a repository.
fn is_repo_name(word: &str) -> bool {
    word.len() <= 100
        && word.chars().any(|c| c.is_ascii_alphanumeric())
        && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// A word that says which project is meant. A language says what it is
/// written in: "rust game engine" does not ask for `rust`.
fn can_be_the_name(word: &str) -> bool {
    !says_little(word) && language_word(word).is_none() && !WEB_LANGUAGES.contains(&word.to_lowercase().as_str())
}

/// Stars from which on a project counts as well known.
const WELL_KNOWN: u64 = 500;

/// Is this the project the search calls by its name? It is named by a telling
/// word of the search, its own name, description, topics or language have all
/// the other words, and it is well known and alive. Stars alone are not enough:
/// "quux chart library" does not mean a `quux` that never speaks of charts.
pub(crate) fn is_meant(hit: &GitHubRepoHit, query: &str) -> bool {
    let name = hit.full_name.rsplit('/').next().unwrap_or("").to_lowercase();
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if !words.iter().any(|w| *w == name && can_be_the_name(w)) {
        return false;
    }
    let mut own = vec![name.as_str()];
    own.extend(hit.description.as_deref());
    own.extend(hit.language.as_deref());
    own.extend(hit.topics.iter().map(String::as_str));
    let own = own.join(" ").to_lowercase();
    let own: Vec<&str> = own.split(|c: char| !c.is_alphanumeric()).collect();
    let mut rest = words.iter().filter(|w| **w != name && !FILLER.contains(&w.as_str())).peekable();
    let days = hit.pushed_at.as_deref().and_then(days_since);
    rest.peek().is_some()
        && rest.all(|w| own.iter().any(|o| says(o, w)))
        && hit.stars >= WELL_KNOWN
        && !hit.archived
        && (hit.stars >= 1000 || days.is_none_or(|d| d <= 730))
}

/// Is this word of a text the word that was searched, maybe with an ending?
/// Short words only take an `s`: "go" is not in "good".
fn says(own: &str, word: &str) -> bool {
    match own.strip_prefix(word) {
        Some(ending) => word.len() > 3 || ending.is_empty() || ending == "s",
        None => false,
    }
}

/// Does the project at `owner/name` lead? Two words may as well be the name of
/// one project ("zorb server"). Then the one with more stars is meant. The
/// stars of a package may be unknown: one that many others use leads before a
/// project hardly anybody knows.
pub(crate) fn address_leads(
    found: &EcosystemsRepoMeta,
    mut namesakes: impl Iterator<Item = (Option<u64>, u64)>,
) -> bool {
    let stars = found.stargazers_count.unwrap_or(0);
    !namesakes.any(|(its_stars, dependents)| match its_stars {
        Some(its_stars) => its_stars >= stars,
        None => dependents >= 100 && stars < WELL_KNOWN,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(text: &str) -> Option<LookUp> {
        Some(LookUp::Address(text.to_string()))
    }

    #[test]
    fn two_words_are_an_address_and_more_a_readme_search() {
        assert_eq!(look_up_for(" Acme  quux.js "), address("Acme/quux.js"));
        assert_eq!(look_up_for("acme-co quux_2"), address("acme-co/quux_2"));
        assert_eq!(look_up_for("quux parsing kit"), Some(LookUp::Readme("quux parsing kit in:readme".into())));
        for none in [
            "quux", "acme/quux", "acme_co quux", "acme c++ quux/x \"a\"", "@acme quux", "-acme quux",
            "acme quüx", "acme ...", "fast rust library", "fast typescript tools", "a b;c d", "quux OR kit x",
        ] {
            assert_eq!(look_up_for(none), None, "{none}");
        }
    }

    fn hit(name: &str, stars: u64, description: &str) -> GitHubRepoHit {
        GitHubRepoHit {
            full_name: format!("acme/{name}"),
            description: Some(description.into()),
            stars,
            ..GitHubRepoHit::default()
        }
    }

    #[test]
    fn the_name_must_be_a_telling_word_and_the_text_have_the_others() {
        let good = hit("quux", 900, "Draws charts, a library");
        assert!(is_meant(&good, "Quux chart library"));
        assert!(!is_meant(&good, "quux map library"), "says nothing of maps");
        assert!(!is_meant(&good, "zorb chart library"), "is not named in the search");
        assert!(!is_meant(&good, "quux library tool"), "nothing but its name and filler");
        assert!(!is_meant(&hit("quux", 499, "charts"), "quux chart library"), "hardly known");
        assert!(!is_meant(&GitHubRepoHit { archived: true, ..good.clone() }, "quux chart library"));
        let old = GitHubRepoHit { pushed_at: Some("2001-01-01T00:00:00Z".into()), ..good };
        assert!(!is_meant(&old, "quux chart library"));
        assert!(is_meant(&GitHubRepoHit { stars: 1000, ..old }, "quux chart library"));
        assert!(!is_meant(&hit("fast", 9000, "charts"), "fast chart library"), "`fast` says little");
        assert!(!is_meant(&hit("rust", 9000, "chart"), "rust chart library"), "a language");
        assert!(!is_meant(&hit("quux", 900, "a good client"), "quux go client"), "`go` is not in `good`");
        assert!(is_meant(&hit("quux", 900, "client of many apps"), "quux app client"));
    }

    #[test]
    fn a_better_known_namesake_goes_before_the_address() {
        let found = EcosystemsRepoMeta { stargazers_count: Some(40), ..EcosystemsRepoMeta::default() };
        for (namesakes, leads) in [
            (vec![], true),
            (vec![(Some(39), 0)], true),
            (vec![(Some(3), 0), (Some(40), 0)], false),
            (vec![(None, 99)], true),
            (vec![(None, 100)], false),
        ] {
            assert_eq!(address_leads(&found, namesakes.clone().into_iter()), leads, "{namesakes:?}");
        }
        let known = EcosystemsRepoMeta { stargazers_count: Some(500), ..found };
        assert!(address_leads(&known, [(None, 100)].into_iter()));
    }
}
