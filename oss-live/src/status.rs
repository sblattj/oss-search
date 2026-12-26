//! Status helpers shared by the tool modules.

use std::time::Duration;

use oss_core::{BackendState, BackendStatus};
use oss_facade::{BackendResponse, Status};

pub(crate) fn ok(backend: &str) -> BackendStatus {
    BackendStatus {
        backend: backend.to_string(),
        status: BackendState::Ok,
        detail: None,
    }
}

pub(crate) fn ok_with(backend: &str, detail: impl Into<String>) -> BackendStatus {
    BackendStatus {
        backend: backend.to_string(),
        status: BackendState::Ok,
        detail: Some(brief(detail.into())),
    }
}

pub(crate) fn degraded(backend: &str, detail: impl Into<String>) -> BackendStatus {
    BackendStatus {
        backend: backend.to_string(),
        status: BackendState::Degraded,
        detail: Some(brief(detail.into())),
    }
}

pub(crate) fn unavailable(backend: &str, detail: impl Into<String>) -> BackendStatus {
    BackendStatus {
        backend: backend.to_string(),
        status: BackendState::Error,
        detail: Some(brief(detail.into())),
    }
}

/// A network error quotes the whole URL, search text included.
fn brief(detail: String) -> String {
    oss_core::shorten(&detail, 380)
}

const ASK_AGAIN: &str = "no rows shown: pass the same cursor again";

/// What is missing because we did not wait, and how to get it. The start must
/// say it all: `incomplete` quotes 160 characters. `ask_again`: this page has no
/// rows and its cursor stays good.
fn too_slow(responses: &[&BackendResponse], ask_again: bool) -> Option<String> {
    let slow: Vec<(&Duration, &bool, usize)> = responses
        .iter()
        .filter_map(|r| match &r.status {
            Status::TooSlow { waited, own_pace } => Some((waited, own_pace, r.hits.len())),
            _ => None,
        })
        .collect();
    let (waited, own_pace, _) = slow.first()?;
    let rows: usize = slow.iter().map(|(_, _, rows)| rows).sum();
    let seconds = waited.as_secs_f64().ceil();
    let which = match (slow.len(), responses.len()) {
        (slow, all) if slow == all => String::new(),
        (slow, all) => format!(" for {slow} of {all} probes"),
    };
    let what = if **own_pace {
        format!("not asked{which}: its 10 searches a minute are used up, so its rows are missing")
    } else if rows > 0 {
        format!("too slow: cut off after {seconds} s with {rows} rows, others are missing")
    } else {
        format!("too slow: no answer within {seconds} s{which}, so its rows are missing")
    };
    if ask_again {
        let how = match seconds {
            s if s < 30.0 => " with wait_seconds: 30",
            s if s < 50.0 => " with wait_seconds: 50",
            _ => " later",
        };
        return Some(format!("{ASK_AGAIN}{how}; {what}"));
    }
    let how = match seconds {
        s if s < 30.0 => "start over (no cursor) with wait_seconds: 30 to get them",
        s if s < 50.0 => "start over (no cursor) with wait_seconds: 50, or narrow with repo_filter, path or language",
        _ => "narrow with repo_filter, path or language, or try later",
    };
    Some(format!("{what}; {how}"))
}

/// Aggregate one backend's per-probe responses into a single status:
/// all Ok -> Ok; all Unavailable -> Error; mixed -> Degraded.
/// `ask_again`: its failure leaves this page without rows, and says so first,
/// since `incomplete` quotes only the start.
pub(crate) fn aggregate(backend: &str, responses: &[&BackendResponse], ask_again: bool) -> BackendStatus {
    let mut status = sum_up(backend, responses, ask_again);
    if ask_again && !status.detail.as_ref().is_some_and(|d| d.starts_with(ASK_AGAIN)) {
        let detail: Vec<String> = [ASK_AGAIN.to_string()].into_iter().chain(status.detail.take()).collect();
        status.detail = Some(detail.join("; "));
    }
    status
}

fn sum_up(backend: &str, responses: &[&BackendResponse], ask_again: bool) -> BackendStatus {
    let mut ok_n = 0usize;
    let mut unavail_n = 0usize;
    let mut degraded_n = 0usize;
    let mut first_reason: Option<String> = None;
    for r in responses {
        match &r.status {
            Status::Ok => ok_n += 1,
            Status::Degraded { reason } => {
                degraded_n += 1;
                first_reason.get_or_insert_with(|| reason.clone());
            }
            Status::Unavailable { reason } => {
                unavail_n += 1;
                first_reason.get_or_insert_with(|| reason.clone());
            }
            Status::TooSlow { .. } => {}
        }
    }
    if let Some(reason) = too_slow(responses, ask_again) {
        let has_rows = responses.iter().any(|r| r.status == Status::Ok || !r.hits.is_empty());
        let other = first_reason.map(|other| format!("; {other}")).unwrap_or_default();
        let say = if has_rows { degraded } else { unavailable };
        return say(backend, format!("{reason}{other}"));
    }
    let total = ok_n + degraded_n + unavail_n;
    if total == 0 {
        return unavailable(backend, "no probes dispatched");
    }
    if unavail_n == total {
        return unavailable(
            backend,
            format!(
                "all {total} probe(s) unavailable: {}",
                first_reason.unwrap_or_default()
            ),
        );
    }
    if degraded_n == 0 && unavail_n == 0 {
        return ok(backend);
    }
    degraded(
        backend,
        format!(
            "{unavail_n} unavailable, {degraded_n} degraded of {total} probe(s): {}",
            first_reason.unwrap_or_default()
        ),
    )
}
