/// What an `oss_search_code` probe searches for, and whether that is a regex.
/// `/slashes/` make a regex; "quotes" around the whole probe only mark a phrase,
/// which every probe without slashes is anyway. Spaces around it do not count.
pub fn probe_pattern(probe: &str) -> (&str, bool) {
    let probe = probe.trim();
    let inside = |mark: char| probe.strip_prefix(mark)?.strip_suffix(mark).filter(|i| !i.trim().is_empty());
    if let Some(regex) = inside('/') {
        return (regex, true);
    }
    match inside('"') {
        Some(phrase) if !phrase.contains('"') => (phrase.trim(), false),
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
            // GitHub and Sourcegraph drop the spaces around it, so all do.
            (" spawn_worker ", ("spawn_worker", false)),
            ("\" let x \"", ("let x", false)),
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
