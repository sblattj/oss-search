//! Fault 2 (and 3) on the command line: no output is over the size limit, and
//! none holds a raw direction-changing character.

use std::process::Command;

use serde_json::Value;

const CAP: usize = 25_000;

fn run(args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_oss-cli")).args(args).output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (out.status.code(), text(out.stdout), text(out.stderr))
}

#[test]
fn a_long_error_fits_and_is_still_json() {
    let bad = vec!["y"; 3_000].join(",");
    let (code, _, err) = run(&["search-repos", "--query", "x", "--fields", &bad]);
    assert_eq!(code, Some(1));
    assert!(err.len() <= CAP, "{} bytes on stderr", err.len());
    let err: Value = serde_json::from_str(&err).unwrap();
    assert_eq!(err["error"]["code"], "invalid_value");
}

#[test]
fn a_bad_argument_is_shortened_and_cleaned() {
    let long = "9".repeat(30_000);
    let (code, _, err) = run(&["search-repos", "--query", "x", "--limit", &long]);
    assert_eq!(code, Some(2));
    assert!(err.len() <= CAP, "{} bytes on stderr", err.len());
    assert!(err.contains("--limit"), "{err}");

    let (code, _, err) = run(&["search-repos", "--query", "x", "--limit", "9\u{202E}9"]);
    assert_eq!(code, Some(2));
    assert!(!err.contains('\u{202E}') && err.contains("<U+202E>"), "{err:?}");
}
