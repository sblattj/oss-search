use crate::shaping::{sanitize_str, shorten, SanitizeReport};
use serde::Serialize;

/// Room for everything around the payload in the MCP line: the JSON-RPC frame
/// and the caller's request id.
const FRAME: usize = 400;
/// The longest request id, as JSON, that fits [`FRAME`].
pub const MAX_REQUEST_ID: usize = 256;

/// Bytes `payload` takes in the line that is sent. The payload travels as a
/// JSON string inside JSON, so each of its quotes and backslashes costs one
/// more byte there.
pub fn wire_len(payload: &impl Serialize) -> usize {
    let Ok(text) = serde_json::to_string(payload) else { return usize::MAX };
    let escaped = text.bytes().filter(|b| matches!(b, b'"' | b'\\')).count();
    text.len() + escaped + FRAME
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendState {
    Ok,
    Degraded,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackendStatus {
    pub backend: String,
    pub status: BackendState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl BackendStatus {
    pub fn ok(backend: &str) -> Self {
        BackendStatus {
            backend: backend.to_string(),
            status: BackendState::Ok,
            detail: None,
        }
    }
}

/// The shorter searches tried when the full one matched nothing or was too long.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FewerWords {
    /// The shorter search that found results; absent when none did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<String>,
    /// Every shorter search sent, in order.
    pub tried: Vec<String>,
    /// The same in one sentence, for a reader who only sees text.
    pub note: String,
}

/// Pages that are known but not in the answer, for a reader to choose from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OtherPages {
    /// How many there are, and how to open one.
    pub note: String,
    /// Best guess first.
    pub pages: Vec<OtherPage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OtherPage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Path in the repository, or a web address.
    pub page: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Envelope<T> {
    /// Present when the rows are made up; says so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub samples: Option<&'static str>,
    pub results: Vec<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Later pages can add to `total`; said in `note`.
    #[serde(skip)]
    pub total_grows: bool,
    pub has_more: bool,
    pub partial: bool,
    /// Which sources failed, in words. Present exactly when `partial` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
    /// Present only when the results do not match every word searched for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fewer_words: Option<FewerWords>,
    /// What was left unread, and why. Absent when there is nothing to say.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_read: Vec<String>,
    /// Present only when the answer is weak or empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_pages: Option<OtherPages>,
    pub backend_status: Vec<BackendStatus>,
    pub warnings: Vec<String>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl<T: Serialize + Clone> Envelope<T> {
    pub fn serialized_len(&self) -> usize {
        wire_len(self)
    }

    /// Everything next to the rows can repeat text from outside: a source's
    /// error, the caller's own words.
    pub(crate) fn sanitize_notices(mut self) -> Self {
        let clean = |text: &mut String| *text = sanitize_str(text, &mut SanitizeReport::default());
        self.incomplete.iter_mut().for_each(clean);
        self.warnings.iter_mut().for_each(clean);
        self.note.iter_mut().for_each(clean);
        for status in &mut self.backend_status {
            clean(&mut status.backend);
            status.detail.iter_mut().for_each(clean);
        }
        if let Some(words) = &mut self.fewer_words {
            words.used.iter_mut().for_each(clean);
            words.tried.iter_mut().for_each(clean);
            clean(&mut words.note);
        }
        self
    }

    /// Everything but the rows can quote the caller's own text. Dropping rows
    /// does not make that shorter, so shorten it before any row is dropped.
    pub(crate) fn shorten_notices(mut self, cap: usize) -> Self {
        let rows = std::mem::take(&mut self.results);
        for max in [380, 190, 90, 40] {
            if self.serialized_len() <= cap {
                break;
            }
            let short = |text: &mut String| *text = shorten(text, max);
            self.incomplete.iter_mut().for_each(short);
            self.warnings.iter_mut().for_each(short);
            self.not_read.iter_mut().for_each(short);
            // A shortened address opens nothing, so only the titles give way.
            self.other_pages.iter_mut().flat_map(|o| &mut o.pages).filter_map(|p| p.title.as_mut()).for_each(short);
            self.backend_status.iter_mut().filter_map(|s| s.detail.as_mut()).for_each(short);
            if let Some(words) = &mut self.fewer_words {
                words.used.iter_mut().for_each(short);
                words.tried.iter_mut().for_each(short);
                short(&mut words.note);
            }
        }
        self.results = rows;
        self
    }

    pub fn enforce_byte_budget(mut self, cap: usize) -> Self {
        if self.serialized_len() <= cap {
            return self;
        }
        let total = self.total.unwrap_or(self.results.len() as u64);
        let fits = |k: usize, note: &str| -> bool {
            let probe = Envelope {
                samples: self.samples,
                results: self.results[..k].to_vec(),
                total: Some(total),
                total_grows: self.total_grows,
                has_more: self.next_cursor.is_some(),
                partial: self.partial,
                incomplete: self.incomplete.clone(),
                fewer_words: self.fewer_words.clone(),
                not_read: self.not_read.clone(),
                other_pages: self.other_pages.clone(),
                backend_status: self.backend_status.clone(),
                warnings: self.warnings.clone(),
                truncated: true,
                note: Some(note.to_string()),
                next_cursor: self.next_cursor.clone(),
            };
            probe.serialized_len() <= cap
        };
        let of = total_text(total, self.total_grows);
        let rest = if self.next_cursor.is_some() {
            "pass next_cursor back as cursor for the rest, or narrow the query"
        } else {
            "ask for less at a time (a narrower pattern or line_range) to see the rest"
        };
        let note_for = |k: usize| -> String {
            format!("payload capped at {cap} bytes; showing {k} of {of} results. To go on, {rest}")
        };
        let mut lo = 0usize;
        let mut hi = self.results.len();
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if fits(mid, &note_for(mid)) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        self.results.truncate(lo);
        self.truncated = true;
        // Without a cursor there is no next page to promise: `truncated` and the
        // note say that rows are missing.
        self.has_more = self.next_cursor.is_some();
        self.note = Some(note_for(lo));
        if self.serialized_len() > cap {
            self.warnings.clear();
        }
        if self.serialized_len() > cap {
            self.note = None;
        }
        self
    }
}

pub(crate) fn total_text(total: u64, grows: bool) -> String {
    if grows { format!("at least {total}") } else { total.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with_sizes(sizes: &[usize]) -> Envelope<serde_json::Value> {
        let results = sizes
            .iter()
            .map(|n| serde_json::json!({ "blob": "x".repeat(*n), "n": n }))
            .collect();
        Envelope {
            samples: None,
            results,
            total: Some(sizes.len() as u64),
            total_grows: false,
            has_more: false,
            partial: false,
            incomplete: None,
            fewer_words: None,
            not_read: vec![],
            other_pages: None,
            backend_status: vec![BackendStatus::ok("stub")],
            warnings: vec![],
            truncated: false,
            note: None,
            next_cursor: None,
        }
    }

    struct XorShift(u64);
    impl XorShift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    #[test]
    fn never_exceeds_cap_random_payloads() {
        let cap = 25_000;
        let mut rng = XorShift(0x9E3779B97F4A7C15);
        for trial in 0..200 {
            let n = (rng.next() % 120) as usize;
            let sizes: Vec<usize> = (0..n).map(|_| (rng.next() % 1200) as usize).collect();
            let original_len = env_with_sizes(&sizes).serialized_len();
            let env = env_with_sizes(&sizes).enforce_byte_budget(cap);
            let final_len = env.serialized_len();
            assert!(final_len <= cap, "trial {trial}: {final_len} > {cap}");
            if original_len <= cap {
                assert!(!env.truncated);
                assert_eq!(env.results.len(), sizes.len());
            } else {
                assert!(env.truncated, "trial {trial}: truncated flag not set");
                assert!(!env.has_more, "trial {trial}: has_more without a cursor");
                assert!(env.note.is_some(), "trial {trial}: note not set");
                assert!(env.results.len() < sizes.len());
            }
        }
    }

    #[test]
    fn rows_full_of_quotes_fit_inside_the_line() {
        let mut env = env_with_sizes(&[]);
        env.results = (0..400).map(|n| serde_json::json!({"n": n, "text": r#""a\"b" "#.repeat(20)})).collect();
        let env = env.enforce_byte_budget(25_000);
        let payload = serde_json::to_string(&env).unwrap();
        let line = serde_json::to_string(&payload).unwrap();
        assert!(line.len() + MAX_REQUEST_ID < 25_000, "{} bytes", line.len());
        assert!(line.len() > 23_000 && env.truncated, "{} bytes", line.len());
    }

    #[test]
    fn single_oversized_result_fits_with_zero_results() {
        let env = env_with_sizes(&[80_000]).enforce_byte_budget(25_000);
        assert!(env.results.is_empty());
        assert!(env.truncated && !env.has_more);
        assert!(env.serialized_len() <= 25_000);
    }

    #[test]
    fn keeps_max_results_that_fit() {
        let sizes: Vec<usize> = (0..40).map(|i| 1500 + i * 10).collect();
        let env = env_with_sizes(&sizes).enforce_byte_budget(25_000);
        let bigger = {
            let mut e2 = env.clone();
            e2.results.push(serde_json::json!({"blob": "x".repeat(1500)}));
            e2
        };
        assert!(bigger.serialized_len() > 25_000);
        assert!(env.serialized_len() <= 25_000);
    }

    #[test]
    fn capping_keeps_the_incomplete_and_fewer_words_notices() {
        let mut env = env_with_sizes(&[9_000; 5]);
        env.partial = true;
        env.incomplete = Some("github failed".into());
        env.fewer_words = Some(FewerWords {
            used: Some("zorb".into()),
            tried: vec!["zorb".into()],
            note: "looser".into(),
        });
        let out = env.enforce_byte_budget(25_000);
        assert!(out.truncated && !out.results.is_empty());
        assert_eq!(out.incomplete.as_deref(), Some("github failed"));
        assert_eq!(out.fewer_words.unwrap().used.as_deref(), Some("zorb"));
    }

    #[test]
    fn small_envelope_untouched() {
        let env = env_with_sizes(&[10, 20]);
        let before = env.clone();
        let after = env.enforce_byte_budget(25_000);
        assert_eq!(before, after);
    }
}
