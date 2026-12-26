//! Which engine a program serves. `oss-mcp` and `oss-cli` both ask
//! [`open_engine`], so the same flags mean the same thing in both.

use std::sync::Arc;

use oss_core::{SearchEngine, StubEngine};

use crate::hotset::{default_index_dir, BrokenIndexEngine, HotsetEngine, MergedEngine};
use crate::LiveEngine;

/// What an `--engine` value asks for by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineFlag {
    /// Made-up data for trying out the tools; no network.
    Samples,
    /// Remote sources only.
    Live,
    /// The local index only.
    Hotset,
}

/// Read an `--engine` value. `stub` is the name samples had before 0.6.0.
pub fn parse_engine_flag(value: &str) -> Result<EngineFlag, String> {
    match value {
        "samples" | "stub" => Ok(EngineFlag::Samples),
        "live" => Ok(EngineFlag::Live),
        "hotset" => Ok(EngineFlag::Hotset),
        other => Err(format!("unknown engine '{other}' (known: live, hotset, samples)")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineChoice {
    Samples,
    Live,
    Hotset,
    /// Local index first, with the remote sources added.
    Merged,
}

/// A named engine wins. Otherwise a local index is used when there is one,
/// together with the remote sources under `--live`, and without an index the
/// remote sources answer. Samples are never a fallback.
pub fn choose_engine(
    live: bool,
    flag: Option<EngineFlag>,
    index_loaded: bool,
) -> Result<EngineChoice, String> {
    Ok(match (flag, live, index_loaded) {
        (Some(EngineFlag::Samples), ..) => EngineChoice::Samples,
        (Some(EngineFlag::Live), ..) => EngineChoice::Live,
        (Some(EngineFlag::Hotset), _, true) => EngineChoice::Hotset,
        (Some(EngineFlag::Hotset), _, false) => {
            return Err(
                "--engine hotset: no loadable hot-set index at <OSS_SEARCH_HOME ?? ~/.cache/oss-search>/index \
                 (run `oss-cli hotset build` first)"
                    .to_string(),
            );
        }
        (None, false, true) => EngineChoice::Hotset,
        (None, true, true) => EngineChoice::Merged,
        (None, _, false) => EngineChoice::Live,
    })
}

pub struct Opened {
    pub engine: Arc<dyn SearchEngine>,
    /// One line on what answers.
    pub serving: String,
    /// Things that make the answers worse than they could be.
    pub warnings: Vec<String>,
}

/// Build the engine [`choose_engine`] picks. The index is only opened when the
/// flags leave it a part to play.
pub fn open_engine(live: bool, flag: Option<EngineFlag>) -> Result<Opened, String> {
    let mut warnings = Vec::new();
    let mut broken_index = None;
    let mut index = None;
    let dir = default_index_dir();
    // An error from `try_exists` (no permission, say) means the index cannot be
    // read, not that it is absent.
    if matches!(flag, None | Some(EngineFlag::Hotset)) && dir.try_exists().unwrap_or(true) {
        match HotsetEngine::open(&dir) {
            Ok(opened) => index = Some(opened),
            Err(e) => {
                warnings.push(format!(
                    "hot-set at {} failed to load ({e}); serving without it",
                    dir.display()
                ));
                broken_index = Some(e);
            }
        }
    }
    let choice = choose_engine(live, flag, index.is_some()).map_err(|problem| match &broken_index {
        Some(reason) => format!("{problem}. The index at {} failed to load: {reason}", dir.display()),
        None => problem,
    })?;
    if matches!(choice, EngineChoice::Live | EngineChoice::Merged) && no_github_token() {
        warnings.push(
            "GITHUB_TOKEN is not set: GitHub code search needs a token and will answer 401, and GitHub \
             allows 60 file and tree reads an hour"
                .to_string(),
        );
    }
    let indexed = index
        .as_ref()
        .map(|i| format!("{} docs from {}", i.doc_count(), i.index_dir().display()))
        .unwrap_or_default();
    let (mut engine, serving): (Arc<dyn SearchEngine>, String) = match (choice, index) {
        (EngineChoice::Hotset, Some(index)) => (Arc::new(index), format!("hotset ({indexed})")),
        (EngineChoice::Merged, Some(index)) => (
            Arc::new(MergedEngine::new(index, LiveEngine::new())),
            format!("hotset+live ({indexed})"),
        ),
        (EngineChoice::Samples, _) => {
            (Arc::new(StubEngine::new()), "samples (made-up data, nothing is searched)".to_string())
        }
        _ => (Arc::new(LiveEngine::new()), "live".to_string()),
    };
    if let Some(reason) = broken_index {
        engine = Arc::new(BrokenIndexEngine::new(engine, reason));
    }
    Ok(Opened { engine, serving, warnings })
}

fn no_github_token() -> bool {
    ["GITHUB_TOKEN", oss_facade::GITHUB_TOKEN_COMMAND_ENV]
        .iter()
        .all(|name| std::env::var(name).map_or(true, |value| value.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_combination() {
        use EngineChoice as C;
        use EngineFlag as F;
        for (live, flag, index, expected) in [
            (false, None, false, Some(C::Live)),
            (true, None, false, Some(C::Live)),
            (false, None, true, Some(C::Hotset)),
            (true, None, true, Some(C::Merged)),
            (true, Some(F::Samples), true, Some(C::Samples)),
            (false, Some(F::Samples), false, Some(C::Samples)),
            (false, Some(F::Live), true, Some(C::Live)),
            (true, Some(F::Hotset), true, Some(C::Hotset)),
            (true, Some(F::Hotset), false, None),
        ] {
            assert_eq!(choose_engine(live, flag, index).ok(), expected, "{live} {flag:?} {index}");
        }
    }

    #[test]
    fn a_missing_index_names_the_build_command() {
        let err = choose_engine(false, Some(EngineFlag::Hotset), false).unwrap_err();
        assert!(err.contains("oss-cli hotset build"), "{err}");
    }

    #[test]
    fn engine_names() {
        assert_eq!(parse_engine_flag("samples"), Ok(EngineFlag::Samples));
        assert_eq!(parse_engine_flag("stub"), Ok(EngineFlag::Samples));
        assert_eq!(parse_engine_flag("live"), Ok(EngineFlag::Live));
        assert_eq!(parse_engine_flag("hotset"), Ok(EngineFlag::Hotset));
        assert!(parse_engine_flag("hot").is_err());
    }
}
