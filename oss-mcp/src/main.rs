mod transport;

use std::sync::Arc;

use oss_core::{sanitize_str, shorten, SanitizeReport, SearchEngine};
use oss_live::select::{open_engine, parse_engine_flag, EngineFlag};
use oss_mcp::version::VERSION;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, ContentBlock, ListToolsResult, PaginatedRequestParams,
    ServerCapabilities, ServerInfo, TextContent, Tool,
};
use rmcp::service::{QuitReason, RequestContext, RoleServer};
use rmcp::ServiceExt;
use serde_json::Value;

/// Freshness window advertised on `tools/list` (one hour).
const TOOLS_LIST_TTL_MS: u64 = 3_600_000;

#[derive(Clone)]
struct OssServer {
    engine: Arc<dyn SearchEngine>,
}

impl ServerHandler for OssServer {
    fn get_info(&self) -> ServerInfo {
        let mut instructions = "OSS search for agents: discover repos, vet by code idioms, drill into files and docs. Call oss_guide once when unsure which tool to use.".to_string();
        if let Some(samples) = self.engine.samples_note() {
            instructions = format!("{samples} {instructions}");
        }
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(rmcp::model::Implementation::new("oss-mcp", VERSION))
            .with_instructions(instructions)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        let tools = oss_core::tool_specs()
            .into_iter()
            .map(|spec| {
                Tool::new(
                    spec.name,
                    spec.description,
                    Arc::new(schema_to_map(spec.input_schema)),
                )
            })
            .collect();
        // MCP 2026-07-28 requires ttlMs and cacheScope on list results. The
        // tool list is static and identical for every caller, so it can be
        // cached for an hour and shared.
        Ok(ListToolsResult::with_all_items(tools)
            .with_ttl_ms(TOOLS_LIST_TTL_MS)
            .with_cache_scope(CacheScope::Public))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let name = request.name.to_string();
        let arguments = request
            .arguments
            .map(|obj| Value::Object(obj.into_iter().collect()));
        // The live engine blocks on its own private tokio runtime, so the
        // synchronous dispatch must run on a blocking thread, not this one.
        let engine = self.engine.clone();
        let result =
            tokio::task::spawn_blocking(move || oss_core::answer(engine.as_ref(), &name, arguments))
                .await
                .map_err(|e| rmcp::ErrorData::internal_error(format!("engine join error: {e}"), None))?
                ;
        let (payload, is_ok) = match result {
            Ok(v) => (v, true),
            Err(e) => (e, false),
        };
        let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
        let block = ContentBlock::Text(TextContent::new(text));
        let call_result = if is_ok {
            rmcp::model::CallToolResult::success(vec![block])
        } else {
            rmcp::model::CallToolResult::error(vec![block])
        };
        Ok(call_result.into())
    }
}

fn schema_to_map(v: Value) -> serde_json::Map<String, Value> {
    match v {
        Value::Object(map) => map,
        _ => Default::default(),
    }
}

const USAGE: &str = "\
oss-mcp — OSS search MCP server for agents

USAGE:
    oss-mcp [--live] [--engine live|hotset|samples]

OPTIONS:
        --live      With a local index: also ask the remote sources. Without
                    one this is already the default.
        --engine E  Force an engine: live (remote sources only), hotset (local
                    index only; exits if no index is built), or samples (made-up
                    data for trying out the tools, no network; every answer says
                    it is made up; was called stub before 0.6.0).
    -h, --help      Print this help and exit (never starts the stdio server)
    -V, --version   Print version and exit

ENGINE SELECTION
    By default oss-mcp searches for real: it asks GitHub, grep.app, Sourcegraph,
    npms.io, ecosyste.ms and deps.dev. When a hot-set is built at
    <OSS_SEARCH_HOME ?? ~/.cache/oss-search>/index, that local index answers
    instead, and --live adds the remote sources to it. Build one with
    `oss-cli hotset build`. An explicit --engine value wins over all of this.
    oss-cli takes the same options and follows the same rules.

With no arguments, oss-mcp serves MCP over stdio; run it from your agent host
and it exits when stdin closes. Set GITHUB_TOKEN in the environment to add
GitHub code search, or GITHUB_TOKEN_COMMAND (e.g. `gh auth token`) to read the
token from a command that is re-run after a 401, so a rotated token needs no
restart.";

/// Parse the argument vector (argv[1..]) into (live, engine).
fn parse_args(args: &[String]) -> Result<(bool, Option<EngineFlag>), String> {
    let mut live = false;
    let mut engine: Option<EngineFlag> = None;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--live" => live = true,
            "--engine" => {
                let value = args.get(i + 1).ok_or_else(|| {
                    "--engine requires a value (live, hotset, or samples)".to_string()
                })?;
                engine = Some(parse_engine_flag(value)?);
                i += 1;
            }
            _ if arg.starts_with("--engine=") => {
                engine = Some(parse_engine_flag(&arg["--engine=".len()..])?);
            }
            other => {
                return Err(format!("unrecognized argument '{other}'"));
            }
        }
        i += 1;
    }
    Ok((live, engine))
}

/// An error that can quote an argument or a message from the client, made safe
/// and short enough to print.
fn brief(problem: &str) -> String {
    shorten(&sanitize_str(problem, &mut SanitizeReport::default()), 300)
}

fn main() {
    // Invocation guard: resolve --help/--version and reject unknown arguments
    // BEFORE any environment read or engine construction, so inspection and
    // typo'd invocations can never start (or block on) the stdio server.
    let args: Vec<String> =
        std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return;
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("oss-mcp {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let (live, engine_flag) = match parse_args(&args) {
        Ok(parsed) => parsed,
        Err(problem) => {
            eprintln!("oss-mcp: {}\n\n{USAGE}", brief(&problem));
            std::process::exit(2);
        }
    };

    let opened = match open_engine(live, engine_flag) {
        Ok(opened) => opened,
        Err(problem) => {
            eprintln!("oss-mcp: {problem}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    for warning in &opened.warnings {
        eprintln!("oss-mcp: warning: {warning}");
    }
    eprintln!("oss-mcp: engine: {}", opened.serving);
    let handler = OssServer { engine: opened.engine };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async move {
        let transport = transport::GuardedStdio::new(tokio::io::stdin(), tokio::io::stdout());
        let server = match handler.serve(transport).await {
            Ok(server) => server,
            Err(e) => {
                eprintln!("oss-mcp: stdio server failed to start: {}", brief(&e.to_string()));
                std::process::exit(1);
            }
        };
        let code = match server.waiting().await {
            Ok(QuitReason::Closed) | Ok(QuitReason::Cancelled) => 0,
            Ok(QuitReason::JoinError(e)) | Err(e) => {
                eprintln!("oss-mcp: server stopped abnormally: {}", brief(&e.to_string()));
                1
            }
            _ => 0,
        };
        std::process::exit(code);
    });
}
