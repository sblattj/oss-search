//! What a caller can send that once came back too long, unreadable or not at
//! all. Everything is checked on the raw lines the server writes.

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const CAP: usize = 25_000;
const NO_HOTSET_HOME: &str = concat!(env!("CARGO_TARGET_TMPDIR"), "/oss-mcp-small-faults");

fn is_direction_char(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// The raw lines that answer `requests`, after the handshake.
fn answers(requests: &[String]) -> Vec<String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_oss-mcp"))
        .args(["--engine", "samples"])
        .env("OSS_SEARCH_HOME", NO_HOTSET_HOME)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn oss-mcp");
    let hello = json!({"jsonrpc": "2.0", "id": "hello", "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "small-faults", "version": "0"}}});
    let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let mut stdin = child.stdin.take().unwrap();
    let input = format!("{hello}\n{ready}\n{}\n", requests.join("\n"));
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    assert!(out.status.success(), "oss-mcp exited with {}", out.status);
    let text = String::from_utf8(out.stdout).unwrap();
    text.lines().filter(|l| !l.contains("\"id\":\"hello\"")).map(str::to_string).collect()
}

fn call(id: Value, tool: &str, arguments: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
           "params": {"name": tool, "arguments": arguments}})
    .to_string()
}

fn one_answer(request: String) -> String {
    let lines = answers(&[request]);
    assert_eq!(lines.len(), 1, "expected one answer, got {}", lines.len());
    lines[0].clone()
}

fn assert_fits(line: &str) {
    let bytes = line.len() + 1;
    assert!(bytes <= CAP, "{bytes} bytes on the wire, the limit is {CAP}");
}

/// Fault 1: quotes are escaped a second time inside the MCP line.
#[test]
fn an_answer_full_of_quotes_fits_as_sent() {
    let line = one_answer(call(json!(1), "oss_guide", json!({"nope": vec!["y"; 6_000]})));
    assert_fits(&line);
    assert!(line.contains("unknown_field") && line.contains("nope"), "{line}");
}

/// Fault 3: errors the MCP library writes repeat the caller's text.
#[test]
fn errors_from_before_our_own_code_fit() {
    let long = "m".repeat(30_000);
    let method = one_answer(json!({"jsonrpc": "2.0", "id": 1, "method": long}).to_string());
    assert_fits(&method);
    assert!(method.contains("\"id\":1") && method.contains("error"), "{method}");

    let id = one_answer(call(json!(long), "oss_guide", json!({})));
    assert_fits(&id);
    assert!(id.contains("error") && id.contains("id is too long"), "{id}");

    let version = one_answer(call_for_version(&long));
    assert_fits(&version);
    assert!(version.contains("error") && version.len() < 3_000, "{version}");
}

/// The library's error for this quotes the version in its `data`.
fn call_for_version(version: &str) -> String {
    json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
        "name": "oss_guide", "arguments": {},
        "_meta": {"io.modelcontextprotocol/protocolVersion": version}}})
    .to_string()
}

/// Refused calls must not stop the reading: this client writes everything
/// before it reads anything.
#[test]
fn many_refused_calls_do_not_block_a_client_that_reads_last() {
    let deep = |id: usize| {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"x","params":{}{}}}"#, "[".repeat(500), "]".repeat(500))
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_oss-mcp"))
        .args(["--engine", "samples"])
        .env("OSS_SEARCH_HOME", NO_HOTSET_HOME)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let hello = json!({"jsonrpc": "2.0", "id": "hello", "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "small-faults", "version": "0"}}});
    let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let calls: Vec<String> = (0..3_000).map(deep).collect();
    let input = format!("{hello}\n{ready}\n{}\n", calls.join("\n"));
    let (written, wait) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        stdin.write_all(input.as_bytes()).unwrap();
        written.send(()).ok();
    });
    let in_time = wait.recv_timeout(std::time::Duration::from_secs(60)).is_ok();
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(in_time, "the client could not finish writing");
    assert_eq!(String::from_utf8(out.stdout).unwrap().lines().count(), 3_001);
}

/// `--engine hotset` with a damaged index says what is wrong with it.
#[test]
fn a_damaged_index_is_named_when_it_was_asked_for() {
    let home = std::path::Path::new(NO_HOTSET_HOME).join("damaged");
    std::fs::create_dir_all(home.join("index")).unwrap();
    std::fs::write(home.join("index/manifest.json"), "{").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_oss-mcp"))
        .args(["--engine", "hotset"])
        .env("OSS_SEARCH_HOME", &home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("failed to load") && stderr.contains("hotset build"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn an_argument_that_is_not_text_is_refused_without_a_crash() {
    use std::os::unix::ffi::OsStrExt;
    let out = Command::new(env!("CARGO_BIN_EXE_oss-mcp"))
        .arg(std::ffi::OsStr::from_bytes(b"\xffodd"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("unrecognized argument"), "{stderr}");
}

/// A session that never starts quotes the first message in its error.
#[test]
fn a_failed_start_is_reported_briefly() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_oss-mcp"))
        .args(["--engine", "samples"])
        .env("OSS_SEARCH_HOME", NO_HOTSET_HOME)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let first = call(json!(1), &"t".repeat(30_000), json!({}));
    writeln!(child.stdin.take().unwrap(), "{first}").unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("failed to start") && stderr.len() < 1_000, "{} bytes", stderr.len());
}

/// Fault 4, the echoed keys and the library's own errors.
#[test]
fn direction_characters_never_come_back_raw() {
    for c in ('\u{202A}'..='\u{202E}').chain('\u{2066}'..='\u{2069}') {
        let name = format!("a{c}b");
        let requests = [
            call(json!(1), "oss_guide", json!({name.clone(): {name.clone(): 1}})),
            call(json!(2), &name, json!({})),
            json!({"jsonrpc": "2.0", "id": 3, "method": name}).to_string(),
            call_for_version(&name),
        ];
        let lines = answers(&requests);
        assert_eq!(lines.len(), 4);
        for line in lines {
            assert!(!line.contains(is_direction_char), "raw U+{:04X}: {line}", c as u32);
            assert!(line.contains(&format!("<U+{:04X}>", c as u32)), "{line}");
        }
    }
}

/// Fault 5: past 127 levels the JSON reader gives up and the call was dropped.
#[test]
fn deeply_nested_calls_get_an_answer() {
    let depths: Vec<usize> = (120..=130).chain([500, 100_000]).collect();
    for depth in depths {
        let request = format!(
            r#"{{"jsonrpc":"2.0","id":"deep","method":"tools/call","params":{{"name":"oss_guide","arguments":{{"x":{}{}}}}}}}"#,
            "[".repeat(depth),
            "]".repeat(depth)
        );
        let lines = answers(&[request, call(json!("next"), "oss_guide", json!({}))]);
        let find = |id: &str| -> Vec<Value> {
            let all = lines.iter().map(|l| serde_json::from_str::<Value>(l).unwrap());
            all.filter(|v| v["id"] == id).collect()
        };
        let deep = find("deep");
        assert_eq!(deep.len(), 1, "{depth} lists: {} answers", deep.len());
        assert_eq!(find("next").len(), 1, "{depth} lists: the next call still works");
        lines.iter().for_each(|l| assert_fits(l));
        if depth >= 500 {
            let message = deep[0]["error"]["message"].as_str().unwrap();
            assert!(message.contains("nested too deep"), "{message}");
        }
    }
}

/// An argument the server does not know is repeated on stderr.
#[test]
fn an_unknown_argument_is_shortened_and_cleaned() {
    let out = Command::new(env!("CARGO_BIN_EXE_oss-mcp"))
        .arg(format!("--\u{202E}{}", "x".repeat(30_000)))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let text = String::from_utf8(out.stderr).unwrap();
    assert!(text.len() <= CAP, "{} bytes on stderr", text.len());
    assert!(!text.contains(is_direction_char));
}
