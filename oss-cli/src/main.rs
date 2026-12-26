use clap::{Parser, Subcommand};
use oss_core::{answer, sanitize_str, shorten, SanitizeReport, BYTE_CAP};
use oss_live::select::{open_engine, parse_engine_flag, EngineFlag};
use serde_json::{json, Value};

mod hotset;

use hotset::HotsetAction;

#[derive(Parser)]
#[command(name = "oss-cli", version, about = "Agent-facing OSS search over the 7-tool surface")]
struct Cli {
    /// With a local index: also ask the remote sources (GitHub, grep.app,
    /// Sourcegraph, npms.io, crates.io, NuGet, ecosyste.ms, which also covers
    /// PyPI, and deps.dev). Without one this is already the default.
    #[arg(long, global = true, overrides_with = "live")]
    live: bool,
    /// Force an engine: live (remote sources only), hotset (local index only)
    /// or samples (made-up data for trying out the tools; every answer says so).
    #[arg(long, value_name = "ENGINE", value_parser = parse_engine_flag, global = true, overrides_with = "engine")]
    engine: Option<EngineFlag>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Build the local hot-set corpus (staged, resumable)")]
    Hotset {
        #[command(subcommand)]
        action: HotsetAction,
    },
    #[command(about = "Find repositories by topic, name, or description")]
    SearchRepos {
        #[arg(long)]
        query: String,
        /// Another short wording of the same need; up to 3
        #[arg(long = "wording", value_name = "WORDING")]
        wordings: Vec<String>,
        #[arg(long)]
        topic: Option<String>,
        #[arg(long, alias = "lang")]
        language: Option<String>,
        #[arg(long)]
        min_stars: Option<u64>,
        #[arg(long)]
        sort: Option<String>,
        #[arg(long)]
        limit: Option<u64>,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, value_delimiter = ',')]
        fields: Option<Vec<String>>,
        #[arg(long)]
        response_format: Option<String>,
    },
    #[command(about = "Find repos by distinctive code idioms (probes)")]
    SearchCode {
        #[arg(long = "probe", value_name = "PROBE", alias = "pattern")]
        probes: Vec<String>,
        #[arg(long, alias = "lang")]
        language: Option<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        repo_filter: Option<String>,
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        snippets_per_repo: Option<u64>,
        #[arg(long)]
        limit: Option<u64>,
        #[arg(long)]
        exclude_known: Option<String>,
        #[arg(long, help = "How long to wait for a slow source, 1 to 50 (default 5)")]
        wait_seconds: Option<u64>,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        response_format: Option<String>,
    },
    #[command(about = "Pre-digested brief for one known repo")]
    RepoProfile {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        deep_docs: bool,
    },
    #[command(about = "Whole-repo file list, path-filtered")]
    RepoTree {
        #[arg(long)]
        repo: String,
        #[arg(long = "ref", value_name = "REF")]
        ref_: Option<String>,
        #[arg(long)]
        path_prefix: Option<String>,
        #[arg(long)]
        glob: Option<String>,
        #[arg(long)]
        limit: Option<u64>,
        #[arg(long)]
        cursor: Option<String>,
    },
    #[command(about = "Read one file's exact contents, optionally line-ranged")]
    FetchFile {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        path: String,
        #[arg(long = "ref", value_name = "REF")]
        ref_: Option<String>,
        #[arg(long)]
        line_start: Option<u64>,
        #[arg(long)]
        line_end: Option<u64>,
    },
    #[command(about = "Search a project's README, docs files and llms.txt site")]
    FetchDocs {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        pattern: String,
        #[arg(long)]
        docs_host: Option<String>,
        #[arg(long)]
        limit: Option<u64>,
        #[arg(long)]
        cursor: Option<String>,
    },
    #[command(about = "Probe-writing and query-syntax playbook")]
    Guide {},
}

fn put(map: &mut serde_json::Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(v) = value {
        map.insert(key.to_string(), v);
    }
}

fn opt_str(s: &Option<String>) -> Option<Value> {
    s.clone().map(Value::String)
}

fn args_for(command: &Command) -> (String, Value) {
    match command {
        Command::SearchRepos {
            query,
            wordings,
            topic,
            language,
            min_stars,
            sort,
            limit,
            cursor,
            fields,
            response_format,
        } => {
            let mut m = serde_json::Map::new();
            m.insert("query".into(), json!(query));
            put(&mut m, "wordings", (!wordings.is_empty()).then(|| json!(wordings)));
            put(&mut m, "topic", opt_str(topic));
            put(&mut m, "language", opt_str(language));
            put(&mut m, "min_stars", min_stars.map(|v| json!(v)));
            put(&mut m, "sort", opt_str(sort));
            put(&mut m, "limit", limit.map(|v| json!(v)));
            put(&mut m, "cursor", opt_str(cursor));
            put(
                &mut m,
                "fields",
                fields
                    .as_ref()
                    .map(|f| json!(f)),
            );
            put(&mut m, "response_format", opt_str(response_format));
            ("oss_search_repos".into(), Value::Object(m))
        }
        Command::SearchCode {
            probes,
            language,
            path,
            repo_filter,
            mode,
            snippets_per_repo,
            limit,
            exclude_known,
            wait_seconds,
            cursor,
            response_format,
        } => {
            let mut m = serde_json::Map::new();
            m.insert("probes".into(), json!(probes));
            put(&mut m, "language", opt_str(language));
            put(&mut m, "path", opt_str(path));
            put(&mut m, "repo_filter", opt_str(repo_filter));
            put(&mut m, "mode", opt_str(mode));
            put(&mut m, "snippets_per_repo", snippets_per_repo.map(|v| json!(v)));
            put(&mut m, "limit", limit.map(|v| json!(v)));
            put(&mut m, "exclude_known", opt_str(exclude_known));
            put(&mut m, "wait_seconds", wait_seconds.map(|v| json!(v)));
            put(&mut m, "cursor", opt_str(cursor));
            put(&mut m, "response_format", opt_str(response_format));
            ("oss_search_code".into(), Value::Object(m))
        }
        Command::RepoProfile { repo, deep_docs } => {
            let mut m = serde_json::Map::new();
            m.insert("repo".into(), json!(repo));
            put(&mut m, "deep_docs", Some(json!(deep_docs)));
            ("oss_repo_profile".into(), Value::Object(m))
        }
        Command::RepoTree {
            repo,
            ref_,
            path_prefix,
            glob,
            limit,
            cursor,
        } => {
            let mut m = serde_json::Map::new();
            m.insert("repo".into(), json!(repo));
            put(&mut m, "ref", opt_str(ref_));
            put(&mut m, "path_prefix", opt_str(path_prefix));
            put(&mut m, "glob", opt_str(glob));
            put(&mut m, "limit", limit.map(|v| json!(v)));
            put(&mut m, "cursor", opt_str(cursor));
            ("oss_repo_tree".into(), Value::Object(m))
        }
        Command::FetchFile {
            repo,
            path,
            ref_,
            line_start,
            line_end,
        } => {
            let mut m = serde_json::Map::new();
            m.insert("repo".into(), json!(repo));
            m.insert("path".into(), json!(path));
            put(&mut m, "ref", opt_str(ref_));
            if line_start.is_some() || line_end.is_some() {
                let start = line_start.unwrap_or(1);
                let end = line_end.unwrap_or(start);
                put(&mut m, "line_range", Some(json!({"start": start, "end": end})));
            }
            ("oss_fetch_file".into(), Value::Object(m))
        }
        Command::FetchDocs {
            repo,
            pattern,
            docs_host,
            limit,
            cursor,
        } => {
            let mut m = serde_json::Map::new();
            m.insert("repo".into(), json!(repo));
            m.insert("pattern".into(), json!(pattern));
            put(&mut m, "docs_host", opt_str(docs_host));
            put(&mut m, "limit", limit.map(|n| json!(n)));
            put(&mut m, "cursor", opt_str(cursor));
            ("oss_fetch_docs".into(), Value::Object(m))
        }
        Command::Guide {} => ("oss_guide".into(), json!({})),
        Command::Hotset { .. } => unreachable!("hotset is handled directly in main"),
    }
}

/// Indented for a person, unless that takes it over the size limit an agent
/// was promised: then on one line, with the same content.
fn render(payload: &Value) -> String {
    let pretty = serde_json::to_string_pretty(payload).expect("serialize answer");
    if pretty.len() < BYTE_CAP { pretty } else { payload.to_string() }
}

/// clap quotes a bad argument as it came, at any length.
fn parse_cli() -> Cli {
    Cli::try_parse().unwrap_or_else(|error| {
        let text = error.render().to_string();
        let clean = shorten(&sanitize_str(&text, &mut SanitizeReport::default()), 4_000);
        if !error.use_stderr() || clean == text {
            error.exit();
        }
        eprintln!("{clean}");
        std::process::exit(error.exit_code());
    })
}

fn main() {
    let cli = parse_cli();
    if let Command::Hotset { action } = &cli.command {
        let code = match action {
            HotsetAction::Build(args) => hotset::run(args),
        };
        std::process::exit(code);
    }
    let (tool, args) = args_for(&cli.command);
    let opened = open_engine(cli.live, cli.engine).unwrap_or_else(|problem| {
        eprintln!("error: {problem}");
        std::process::exit(2);
    });
    match answer(opened.engine.as_ref(), &tool, Some(args)) {
        Ok(payload) => {
            // stdout stays pure JSON; a person at a terminal gets the things
            // that change how far to trust the answer on stderr too. An error
            // is alone on stderr, so it can be parsed.
            for warning in &opened.warnings {
                eprintln!("warning: {warning}");
            }
            for text in [&payload["samples"], &payload["incomplete"], &payload["fewer_words"]["note"]] {
                if let Some(text) = text.as_str() {
                    eprintln!("note: {text}");
                }
            }
            println!("{}", render(&payload));
        }
        Err(e) => {
            eprintln!("{}", render(&e));
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Indenting turns an answer that just fits into one that does not.
    #[test]
    fn an_answer_is_indented_only_while_it_fits() {
        let answer = |rows: usize| json!({"results": vec![json!({"path": "a/b.rs", "type": "blob"}); rows]});
        assert!(render(&answer(10)).contains("\n  "));
        let large = answer(600);
        assert!(serde_json::to_string_pretty(&large).unwrap().len() > BYTE_CAP);
        let text = render(&large);
        assert!(text.len() < BYTE_CAP, "{} bytes", text.len());
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), large);
    }
}
