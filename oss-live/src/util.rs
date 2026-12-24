//! Shared helpers for the live engine: date math, repo-URL parsing, and the
//! tier/activity vocabulary mirrored from the stub so envelope rows keep a
//! consistent shape across engines.

/// Days between today and an RFC3339-ish timestamp (`YYYY-MM-DD...` prefix is
/// all we need). `None` when the date cannot be parsed.
pub fn days_since(date: &str) -> Option<u32> {
    let date = date.split_once('T').map(|(d, _)| d).unwrap_or(date);
    let mut parts = date.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let then = days_from_civil(y, m, d);
    let today = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64
        / 86_400;
    (today - then).max(0).try_into().ok()
}

/// Howard Hinnant's days_from_civil algorithm (same as oss-facade npms.rs).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn star_tier(stars: u64) -> &'static str {
    match stars {
        s if s >= 10_000 => "high",
        s if s >= 500 => "medium",
        _ => "low",
    }
}

pub fn activity(days: u64) -> &'static str {
    match days {
        d if d <= 30 => "active",
        d if d <= 180 => "steady",
        _ => "stale",
    }
}

pub fn license_class(license: &str) -> &'static str {
    let l = license.to_ascii_uppercase();
    if l.starts_with("AGPL") {
        "AGPL"
    } else if l.contains("GPL") {
        "copyleft"
    } else if l.contains("MIT")
        || l.contains("APACHE")
        || l.contains("BSD")
        || l.contains("ISC")
        || l.contains("ZPL")
        || l.contains("0BSD")
    {
        "permissive"
    } else {
        "unknown"
    }
}

/// Split `owner/name` into its parts (`None` when not in that form).
pub fn split_repo(repo: &str) -> Option<(&str, &str)> {
    let (owner, name) = repo.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    Some((owner, name))
}

/// The repository a link points to, as a canonical `(host, owner/name)`.
/// Accepts the forms package manifests use: `git+https://...`, `git@host:a/b`,
/// `github:a/b`, a trailing `.git`, `/tree/<branch>/...`, `#readme`. `None` for
/// links that are not a repository on a known forge.
pub fn repo_from_link(link: &str) -> Option<(String, String)> {
    let link = link.trim();
    let link = link.strip_prefix("git+").unwrap_or(link);
    let rest = match link.split_once("://") {
        Some((_, rest)) => rest.to_string(),
        None => match link.split_once(':') {
            Some(("github", path)) => format!("github.com/{path}"),
            Some((host, path)) => format!("{host}/{path}"),
            None => link.to_string(),
        },
    };
    let rest = rest.split(['#', '?']).next()?;
    let (host, path) = rest.split_once('/')?;
    let host = host.rsplit('@').next()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    if !matches!(host, "github.com" | "gitlab.com" | "bitbucket.org" | "codeberg.org") {
        return None;
    }
    let path = path.trim_matches('/');
    // GitLab groups nest, so its project path ends at `/-/`; the others are
    // always exactly owner/name.
    let path = if host == "gitlab.com" {
        path.split("/-/").next()?.to_string()
    } else {
        path.split('/').take(2).collect::<Vec<_>>().join("/")
    };
    let path = path.strip_suffix(".git").unwrap_or(&path);
    let (owner, name) = path.split_once('/')?;
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    Some((host.to_string(), path.to_string()))
}

/// A probe like `/foo[Cc]lose/` is a regex probe; the slashes delimit.
pub fn strip_probe_delimiters(probe: &str) -> (&str, bool) {
    match probe.strip_prefix('/').and_then(|i| i.strip_suffix('/')) {
        Some(inner) if !inner.is_empty() => (inner, true),
        _ => (probe, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_since_today_is_zero() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let today = now / 86_400;
        let (y, m, d) = civil_from_days(today as i64);
        let date = format!("{y:04}-{m:02}-{d:02}T00:00:00Z");
        assert_eq!(days_since(&date), Some(0));
    }

    fn civil_from_days(z: i64) -> (i64, i64, i64) {
        let z = z + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        (y, m, d)
    }

    #[test]
    fn days_since_known_offset() {
        let epoch_days = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            / 86_400;
        assert_eq!(days_since("1970-01-01"), u32::try_from(epoch_days).ok());
        assert!(days_since("2020-01-01").unwrap() > 2000);
        assert_eq!(days_since("not-a-date"), None);
        // future dates clamp to zero rather than going negative
        assert_eq!(days_since("2999-01-01"), Some(0));
    }

    #[test]
    fn repo_from_link_variants() {
        for link in [
            "https://github.com/acme/zorb",
            "https://github.com/acme/zorb/",
            "https://www.github.com/acme/zorb.git",
            "git+https://github.com/acme/zorb.git",
            "git+ssh://git@github.com/acme/zorb.git",
            "git@github.com:acme/zorb.git",
            "git://github.com/acme/zorb",
            "github:acme/zorb",
            "https://github.com/acme/zorb/tree/main/packages/b",
            "https://github.com/acme/zorb#readme",
        ] {
            assert_eq!(
                repo_from_link(link),
                Some(("github.com".to_string(), "acme/zorb".to_string())),
                "{link}"
            );
        }
        assert_eq!(
            repo_from_link("https://gitlab.com/group/sub/zorb/-/tree/main"),
            Some(("gitlab.com".to_string(), "group/sub/zorb".to_string()))
        );
        for link in [
            "https://www.npmjs.com/package/zorb",
            "https://github.com/acme",
            "https://example.com/a/b",
            "",
        ] {
            assert_eq!(repo_from_link(link), None, "{link}");
        }
    }

    #[test]
    fn split_repo_and_probes() {
        assert_eq!(split_repo("a/b"), Some(("a", "b")));
        assert_eq!(split_repo("a/b/c"), None);
        assert_eq!(split_repo("nobody"), None);
        assert_eq!(strip_probe_delimiters("/foo[dD]/"), ("foo[dD]", true));
        assert_eq!(strip_probe_delimiters("spawn_worker"), ("spawn_worker", false));
        assert_eq!(strip_probe_delimiters("/"), ("/", false));
    }

    #[test]
    fn license_classes() {
        assert_eq!(license_class("MIT"), "permissive");
        assert_eq!(license_class("Apache-2.0"), "permissive");
        assert_eq!(license_class("GPL-3.0"), "copyleft");
        assert_eq!(license_class("AGPL-3.0"), "AGPL");
        assert_eq!(license_class(""), "unknown");
    }
}
