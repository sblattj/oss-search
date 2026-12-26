use serde_json::Value;

use crate::engine::{EngineOutput, SearchEngine};
use crate::envelope::{total_text, BackendState, BackendStatus, Envelope};
use crate::error::ToolError;
use crate::params::{
    CodeSearchMode, FetchDocsParams, FetchFileParams, GuideParams, RepoProfileParams,
    RepoTreeParams, ResponseFormat, SearchCodeParams, SearchReposParams, ToolParams,
};
use crate::shaping::{apply_response_format, sanitize_rows, sanitize_str, SanitizeReport};
use crate::wire_len;
use crate::TOOL_NAMES;

/// The most one answer may take, in the line the MCP server sends (see
/// [`crate::wire_len`]).
pub const BYTE_CAP: usize = 25_000;
/// The part of that which text around the rows may take.
const NOTICE_CAP: usize = 8_000;

/// [`call_tool`] with an error already in the form callers read.
pub fn answer(engine: &dyn SearchEngine, name: &str, arguments: Option<Value>) -> Result<Value, Value> {
    call_tool(engine, name, arguments).map_err(|e| e.to_json_from(engine))
}

pub fn call_tool(
    engine: &dyn SearchEngine,
    name: &str,
    arguments: Option<Value>,
) -> Result<Value, ToolError> {
    let args = arguments.unwrap_or_else(|| serde_json::json!({}));
    if !args.is_object() && !args.is_null() {
        return Err(ToolError::InvalidValue {
            field: String::new(),
            message: "arguments must be a JSON object".to_string(),
            input: args,
            correction: "pass an object matching the tool's inputSchema".to_string(),
        });
    }
    let args = if args.is_null() { serde_json::json!({}) } else { args };
    match name {
        "oss_search_repos" => {
            let params = SearchReposParams::parse(args)?;
            let fmt = params.response_format;
            finish(engine, name, engine.search_repos(&params)?, CodeSearchMode::Repos, fmt)
        }
        "oss_search_code" => {
            let params = SearchCodeParams::parse(args)?;
            let fmt = params.response_format;
            let mode = params.mode;
            finish(engine, name, engine.search_code(&params)?, mode, fmt)
        }
        "oss_repo_profile" => {
            let params = RepoProfileParams::parse(args)?;
            finish(engine, name, engine.repo_profile(&params)?, CodeSearchMode::Repos, None)
        }
        "oss_repo_tree" => {
            let params = RepoTreeParams::parse(args)?;
            finish(engine, name, engine.repo_tree(&params)?, CodeSearchMode::Repos, None)
        }
        "oss_fetch_file" => {
            let params = FetchFileParams::parse(args)?;
            finish_file(engine, engine.fetch_file(&params)?)
        }
        "oss_fetch_docs" => {
            let params = FetchDocsParams::parse(args)?;
            finish(engine, name, engine.fetch_docs(&params)?, CodeSearchMode::Repos, None)
        }
        "oss_guide" => {
            let params = GuideParams::parse(args)?;
            finish(engine, name, engine.guide(&params)?, CodeSearchMode::Repos, None)
        }
        _ => Err(ToolError::UnknownTool {
            tool: name.to_string(),
            known: TOOL_NAMES.iter().map(|s| s.to_string()).collect(),
        }),
    }
}

/// Longest failure detail quoted per source; `backend_status` has more of it.
/// Room for every wording of a project search by name, each with its reason.
const DETAIL_CAP: usize = 340;

/// Say which sources failed, so an empty or short answer is never read as
/// "there is nothing".
fn incomplete_text(statuses: &[BackendStatus]) -> String {
    let failed: Vec<String> = statuses
        .iter()
        .filter(|s| s.status != BackendState::Ok)
        .map(|s| match &s.detail {
            Some(d) if d.chars().count() > DETAIL_CAP => {
                format!("{} ({}...)", s.backend, d.chars().take(DETAIL_CAP).collect::<String>())
            }
            Some(d) => format!("{} ({d})", s.backend),
            None => s.backend.clone(),
        })
        .collect();
    let who = if failed.is_empty() {
        "a source".to_string()
    } else {
        failed.join("; ")
    };
    format!(
        "This answer is incomplete, matches may be missing. Failed or cut short: {who}. Try again, or look another way, before concluding something does not exist."
    )
}

/// Cap the answer; when that drops rows, point the cursor at the first dropped
/// one instead of past the page. A single row too big to show is skipped and
/// named, or paging would never get past it.
fn cap_and_move_cursor(mut envelope: Envelope<Value>, end_cursor: Option<String>) -> Envelope<Value> {
    let Some(end_cursor) = end_cursor.filter(|_| envelope.serialized_len() > BYTE_CAP) else {
        return envelope.enforce_byte_budget(BYTE_CAP);
    };
    let before = envelope.results.len();
    let first = envelope.results.first().map(row_name);
    let after_page = envelope.next_cursor.take();
    // Either cursor can end up in the answer: measure with the longer one.
    envelope.next_cursor = after_page
        .clone()
        .filter(|after| after.len() > end_cursor.len())
        .or_else(|| Some(end_cursor.clone()));
    let mut envelope = envelope.enforce_byte_budget(BYTE_CAP);
    let shown = envelope.results.len();
    let passed = shown.max(1).min(before);
    envelope.next_cursor = if passed == before {
        after_page
    } else {
        Some(move_back(&end_cursor, before - passed))
    };
    envelope.has_more = envelope.next_cursor.is_some();
    if shown == 0 && let Some(name) = first {
        let more = if envelope.has_more { "; next_cursor goes on after it" } else { "" };
        envelope.note =
            Some(format!("left out {name}: that row alone is over the {BYTE_CAP} byte limit{more}"));
    }
    envelope
}

/// `off:N` and whatever follows it, `rows` rows earlier.
fn move_back(cursor: &str, rows: usize) -> String {
    let Some(rest) = cursor.strip_prefix("off:") else { return cursor.to_string() };
    let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    match rest[..digits].parse::<usize>() {
        Ok(end) => format!("off:{}{}", end.saturating_sub(rows), &rest[digits..]),
        Err(_) => cursor.to_string(),
    }
}

/// Enough of a row to look it up another way.
fn row_name(row: &Value) -> String {
    let parts: Vec<String> = ["repo", "path", "page"]
        .iter()
        .filter_map(|key| row[*key].as_str())
        .map(|text| text.chars().take(300).collect())
        .collect();
    if parts.is_empty() { "one row".to_string() } else { parts.join(" ") }
}

/// [`finish`] for a file, which is one row. When its text does not fit, answer
/// with as many of its first lines as do, and say where it was cut.
fn finish_file(engine: &dyn SearchEngine, out: EngineOutput) -> Result<Value, ToolError> {
    let answer = |out| finish(engine, "oss_fetch_file", out, CodeSearchMode::Repos, None);
    let whole = answer(out.clone())?;
    if whole["truncated"] != true {
        return Ok(whole);
    }
    let Some(row) = out.results.first() else { return Ok(whole) };
    let (Some(text), Some(start), Some(end)) =
        (row["content"].as_str(), row["start_line"].as_u64(), row["end_line"].as_u64())
    else {
        return Ok(whole);
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let cut_to = |count: usize| -> Result<Option<Value>, ToolError> {
        let last = start + count as u64 - 1;
        let mut out = out.clone();
        out.results[0]["content"] = lines[..count].join("\n").into();
        out.results[0]["end_line"] = last.into();
        let mut cut = answer(out)?;
        if cut["truncated"] == true {
            return Ok(None);
        }
        cut["truncated"] = true.into();
        cut["note"] = format!(
            "the text was cut after line {last} to stay under {BYTE_CAP} bytes. For the rest, ask for \
             line_range start {}, end {end}",
            last + 1
        )
        .into();
        Ok((wire_len(&cut) <= BYTE_CAP).then_some(cut))
    };
    // Every line takes a byte or more, so no more than this many can fit.
    let (mut fits, mut over) = (0, lines.len().min(BYTE_CAP));
    let mut best = None;
    while fits + 1 < over {
        let count = fits + (over - fits) / 2;
        match cut_to(count)? {
            Some(cut) => (fits, best) = (count, Some(cut)),
            None => over = count,
        }
    }
    Ok(best.unwrap_or(whole))
}

fn finish(
    engine: &dyn SearchEngine,
    tool: &str,
    out: EngineOutput,
    mode: CodeSearchMode,
    fmt: Option<ResponseFormat>,
) -> Result<Value, ToolError> {
    let EngineOutput {
        mut results,
        total,
        total_grows,
        has_more,
        partial,
        next_cursor,
        end_cursor,
        fewer_words,
        statuses,
        mut warnings,
        mut not_read,
        mut other_pages,
    } = out;
    if let Some(fmt) = fmt {
        apply_response_format(&mut results, tool, mode, fmt);
    }
    let mut report = sanitize_rows(&mut results);
    // Titles and file names are other people's text too.
    let pages = other_pages.iter_mut().flat_map(|o| &mut o.pages);
    let names = pages.flat_map(|p| p.title.iter_mut().chain([&mut p.page]));
    for text in names.chain(&mut not_read).chain(&mut warnings) {
        *text = sanitize_str(text, &mut report);
    }
    if report.bidi_escaped > 0 {
        warnings.push(format!(
            "output sanitized: {} bidi override character(s) replaced with visible <U+XXXX> markers",
            report.bidi_escaped
        ));
    }
    if report.lines_truncated > 0 {
        warnings.push(format!(
            "output sanitized: {} line(s) capped at the per-line length limit",
            report.lines_truncated
        ));
    }
    let shown = results.len() as u64;
    let note = if has_more {
        Some(format!(
            "showing {shown} of {}; pass the next_cursor value back as cursor to page",
            total_text(total, total_grows)
        ))
    } else {
        None
    };
    let mut backend_status = statuses.unwrap_or_else(|| engine.backend_status(tool));
    for detail in backend_status.iter_mut().filter_map(|s| s.detail.as_mut()) {
        *detail = sanitize_str(detail, &mut SanitizeReport::default());
    }
    let incomplete = partial.then(|| incomplete_text(&backend_status));
    let envelope = Envelope {
        samples: engine.samples_note(),
        results,
        total: Some(total),
        total_grows,
        has_more,
        partial,
        incomplete,
        fewer_words,
        not_read,
        other_pages,
        backend_status,
        warnings,
        truncated: false,
        note,
        next_cursor,
    };
    let envelope = cap_and_move_cursor(envelope.sanitize_notices().shorten_notices(NOTICE_CAP), end_cursor);
    Ok(serde_json::to_value(&envelope).unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stub::StubEngine;

    /// Walk rows of these sizes the way a caller does, `limit` at a time.
    fn walk(sizes: &[usize], limit: u64) -> (Vec<u64>, Vec<String>) {
        let rows: Vec<Value> = sizes
            .iter()
            .enumerate()
            .map(|(i, n)| serde_json::json!({"n": i, "path": format!("f{i}"), "text": "x".repeat(*n)}))
            .collect();
        let (mut seen, mut notes, mut offset) = (Vec::new(), Vec::new(), 0);
        for _ in 0..=sizes.len() {
            let out = EngineOutput::window(&rows, offset, limit, Value::clone);
            let envelope = Envelope {
                samples: None,
                results: out.results,
                total: Some(out.total),
                total_grows: false,
                has_more: out.has_more,
                partial: false,
                incomplete: None,
                fewer_words: None,
                not_read: vec![],
                other_pages: None,
                backend_status: vec![BackendStatus::ok("stub")],
                warnings: vec![],
                truncated: false,
                note: None,
                next_cursor: out.next_cursor,
            };
            let page = cap_and_move_cursor(envelope, out.end_cursor);
            assert!(page.serialized_len() <= BYTE_CAP);
            assert_eq!(page.has_more, page.next_cursor.is_some());
            seen.extend(page.results.iter().map(|r| r["n"].as_u64().unwrap()));
            notes.extend(page.note);
            let Some(next) = page.next_cursor else { return (seen, notes) };
            let next = crate::cursor_offset(&Some(next), &Value::Null).unwrap();
            assert!(next > offset, "the cursor must move");
            offset = next;
        }
        panic!("the walk does not end");
    }

    #[test]
    fn walking_the_cursors_shows_every_row_once() {
        let many_short = vec![20; 500];
        let few_long = vec![24_000; 6];
        let mixed: Vec<usize> = (0..300).map(|i| (i * 7919) % 9000).collect();
        for sizes in [vec![], vec![5], many_short, few_long, mixed] {
            for limit in [1, 7, 30, 500] {
                let (seen, _) = walk(&sizes, limit);
                assert_eq!(seen, (0..sizes.len() as u64).collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn a_row_over_the_cap_is_named_and_passed() {
        for big in 0..5 {
            let mut sizes = vec![9_000; 5];
            sizes[big] = 80_000;
            for limit in [1, 2, 5, 30] {
                let (seen, notes) = walk(&sizes, limit);
                assert_eq!(seen, (0..5).filter(|n| *n != big as u64).collect::<Vec<_>>());
                let left_out = notes.iter().filter(|n| n.contains(&format!("left out f{big}:"))).count();
                assert_eq!(left_out, 1, "{notes:?}");
            }
        }
        assert!(walk(&[80_000, 80_000], 30).0.is_empty());
    }

    /// A file answer for these lines, numbered from 11 on.
    fn file_answer(lines: &[String]) -> Value {
        let row = serde_json::json!({
            "repo": "a/b", "path": "f.txt", "ref": "main", "start_line": 11,
            "end_line": 10 + lines.len(), "total_lines": 5_000, "content": lines.join("\n"),
        });
        let answer = finish_file(&StubEngine::new(), EngineOutput::complete(vec![row])).unwrap();
        assert!(wire_len(&answer) <= BYTE_CAP, "{} bytes", wire_len(&answer));
        answer
    }

    /// Lines whose uncut answer takes exactly `size` bytes.
    fn lines_for(size: usize) -> Vec<String> {
        let mut lines: Vec<String> = (0..700).map(|n| format!("{n:030}")).collect();
        let short = file_answer(&lines);
        assert_eq!(short["truncated"], false);
        let mut missing = size - wire_len(&short);
        for line in &mut lines {
            let more = missing.min(400);
            line.push_str(&"x".repeat(more));
            missing -= more;
        }
        assert_eq!(missing, 0);
        lines
    }

    /// The lines an answer holds must be the first ones asked for, unchanged,
    /// and the note must name the line to go on from.
    fn assert_cut(answer: &Value, lines: &[String]) -> usize {
        let row = &answer["results"][0];
        let got: Vec<&str> = row["content"].as_str().expect("the text is there").split('\n').collect();
        assert!(got.len() < lines.len());
        assert_eq!(got, lines[..got.len()]);
        assert_eq!(row["start_line"], 11);
        assert_eq!(row["end_line"], 10 + got.len());
        assert_eq!(answer["truncated"], true);
        let next = format!("line_range start {}, end {}", 11 + got.len(), 10 + lines.len());
        assert!(answer["note"].as_str().unwrap().contains(&next), "{}", answer["note"]);
        got.len()
    }

    #[test]
    fn a_file_up_to_the_limit_is_whole_and_past_it_is_cut() {
        for size in [BYTE_CAP - 1, BYTE_CAP] {
            let lines = lines_for(size);
            let answer = file_answer(&lines);
            assert_eq!(wire_len(&answer), size);
            assert_eq!(answer["truncated"], false);
            assert_eq!(answer["results"][0]["content"], lines.join("\n"));
        }
        for size in [BYTE_CAP + 1, BYTE_CAP + 250, BYTE_CAP + 20_000] {
            let lines = lines_for(size);
            let answer = file_answer(&lines);
            assert_cut(&answer, &lines);
            assert!(wire_len(&answer) > BYTE_CAP - 500, "{} bytes", wire_len(&answer));
        }
    }

    #[test]
    fn a_cut_file_can_be_read_to_the_end() {
        let nasty = "\"\\\u{202E}\u{1F600}".repeat(200);
        for line in [nasty, String::new(), "z".repeat(5_000)] {
            let lines = vec![line; 30_000];
            let answer = file_answer(&lines);
            let row = &answer["results"][0];
            let shown = row["end_line"].as_u64().unwrap() - 10;
            assert!(shown > 0 && shown < 30_000);
            assert_eq!(row["content"].as_str().unwrap().split('\n').count() as u64, shown);
        }
    }

    fn env_of(v: &Value) -> &Value {
        v
    }

    #[test]
    fn guide_returns_playbook_envelope() {
        let engine = StubEngine::new();
        let out = call_tool(&engine, "oss_guide", Some(serde_json::json!({}))).unwrap();
        assert_eq!(out["results"][0]["probe_writing"]["good"][0], "spawn_worker");
        assert_eq!(out["total"], 1);
        assert_eq!(out["has_more"], false);
        assert!(out["backend_status"].is_array());
    }

    #[test]
    fn unknown_tool_lists_known_tools() {
        let engine = StubEngine::new();
        let err = call_tool(&engine, "oss_nope", None).unwrap_err();
        assert_eq!(err.code(), "unknown_tool");
        let j = err.to_json();
        assert!(j["error"]["message"].as_str().unwrap().contains("oss_guide"));
    }

    #[test]
    fn unknown_param_echoes_input_and_known_fields() {
        let engine = StubEngine::new();
        let err = call_tool(
            &engine,
            "oss_search_repos",
            Some(serde_json::json!({"query": "pool", "bogus": 1})),
        )
        .unwrap_err();
        assert_eq!(err.code(), "unknown_field");
        let j = err.to_json();
        assert_eq!(j["error"]["input_echo"]["bogus"], 1);
        assert_eq!(j["error"]["input_echo"]["query"], "pool");
        let known: Vec<&str> = j["error"]["known_fields"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(known.contains(&"query"));
        assert!(!known.contains(&"bogus"));
    }

    #[test]
    fn missing_required_field_names_correction() {
        let engine = StubEngine::new();
        let err = call_tool(&engine, "oss_search_repos", Some(serde_json::json!({}))).unwrap_err();
        assert_eq!(err.code(), "missing_field");
        let j = err.to_json();
        assert!(j["error"]["message"].as_str().unwrap().contains("query"));
        assert!(j["error"]["correction"]
            .as_str()
            .unwrap()
            .contains("\"query\""));
    }

    #[test]
    fn guide_rejects_any_arguments() {
        let engine = StubEngine::new();
        let err = call_tool(&engine, "oss_guide", Some(serde_json::json!({"x": 1}))).unwrap_err();
        assert_eq!(err.code(), "unknown_field");
    }

    #[test]
    fn search_repos_default_call_under_budget() {
        let engine = StubEngine::new();
        let out = call_tool(&engine, "oss_search_repos", Some(serde_json::json!({"query": "pool"})))
            .unwrap();
        let bytes = serde_json::to_vec(&out).unwrap().len();
        assert!(bytes <= BYTE_CAP, "{bytes} > {BYTE_CAP}");
        assert!(!out["results"].as_array().unwrap().is_empty());
    }

    #[test]
    fn sanitized_fixture_flows_through_with_warning() {
        let engine = StubEngine::new();
        let out = call_tool(
            &engine,
            "oss_fetch_file",
            Some(serde_json::json!({
                "repo": "helix/edge-sdk",
                "path": "packages/core/src/vendor/note.md"
            })),
        )
        .unwrap();
        let content = out["results"][0]["content"].as_str().unwrap();
        assert!(!content.contains('\u{1b}'));
        assert!(content.contains("<U+202E>"));
        let warnings = out["warnings"].as_array().unwrap();
        assert!(warnings
            .iter()
            .any(|w| w.as_str().unwrap().contains("bidi")));
    }

    #[test]
    fn not_found_gives_actionable_correction() {
        let engine = StubEngine::new();
        let err = call_tool(
            &engine,
            "oss_fetch_file",
            Some(serde_json::json!({"repo": "ferrum/poolite", "path": "src/guessed.rs"})),
        )
        .unwrap_err();
        assert_eq!(err.code(), "not_found");
        let j = err.to_json();
        assert!(j["error"]["correction"]
            .as_str()
            .unwrap()
            .contains("oss_repo_tree"));
    }

    #[test]
    fn envelope_shape_on_every_tool() {
        let engine = StubEngine::new();
        let calls: Vec<(&str, Value)> = vec![
            ("oss_search_repos", serde_json::json!({"query": "calendar"})),
            ("oss_search_code", serde_json::json!({"probes": ["special_closes"]})),
            ("oss_repo_profile", serde_json::json!({"repo": "gabe/hashopen"})),
            ("oss_repo_tree", serde_json::json!({"repo": "gabe/hashopen"})),
            ("oss_fetch_file", serde_json::json!({"repo": "gabe/hashopen", "path": "src/market.py"})),
            ("oss_fetch_docs", serde_json::json!({"repo": "gabe/hashopen", "pattern": "early"})),
            ("oss_guide", serde_json::json!({})),
        ];
        for (tool, args) in calls {
            let out = call_tool(&engine, tool, Some(args)).unwrap();
            assert!(out["results"].is_array(), "{tool} results");
            assert!(out["total"].is_u64(), "{tool} total");
            assert!(out["has_more"].is_boolean(), "{tool} has_more");
            assert!(out["partial"].is_boolean(), "{tool} partial");
            assert!(out["backend_status"].is_array(), "{tool} backend_status");
            assert!(out["warnings"].is_array(), "{tool} warnings");
            assert!(out["truncated"].is_boolean(), "{tool} truncated");
            let _ = env_of(&out);
        }
    }
}
