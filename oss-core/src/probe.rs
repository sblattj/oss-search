/// What an `oss_search_code` probe searches for, and whether that is a regex.
/// `/slashes/` make a regex; "quotes" around the whole probe only mark a phrase,
/// which every probe without slashes is anyway.
pub fn probe_pattern(probe: &str) -> (&str, bool) {
    let inside = |mark: char| probe.strip_prefix(mark)?.strip_suffix(mark).filter(|i| !i.trim().is_empty());
    if let Some(regex) = inside('/') {
        return (regex, true);
    }
    match inside('"') {
        Some(phrase) if !phrase.contains('"') => (phrase, false),
        _ => (probe, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_around_the_whole_probe_are_not_searched() {
        for (probe, pattern) in [
            ("/foo[dD]/", ("foo[dD]", true)),
            ("\"let mut x\"", ("let mut x", false)),
            ("spawn_worker", ("spawn_worker", false)),
            ("say \"hi\"", ("say \"hi\"", false)),
            ("\"a\": \"b\"", ("\"a\": \"b\"", false)),
            ("/", ("/", false)),
            ("//", ("//", false)),
            ("\"\"", ("\"\"", false)),
            ("\"", ("\"", false)),
        ] {
            assert_eq!(probe_pattern(probe), pattern, "{probe}");
        }
    }
}
