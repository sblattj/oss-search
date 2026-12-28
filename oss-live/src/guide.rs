//! `oss_guide`: static, engine-independent description of the query grammar
//! and tool surface. The grammar facts are imported from oss-query constants
//! so this cannot drift from the parser.

use oss_query::KNOWN_JSON_FIELDS;
use serde_json::{json, Value};

pub fn guide_document() -> Value {
    json!({
        "engine": "live",
        "which_tool_when": [
            "oss_search_repos: discovery: 'does a tool for X exist?' (npm, PyPI, crates.io and NuGet packages + GitHub repo search in any language, enriched via ecosyste.ms; `language` picks the registry, `registry` on a row names it; ranked with per-signal contributions that include the sources' own order; exact names first). For a need, pass a few short wordings in one call: query plus up to 3 `wordings`; projects that several find rank higher (wordings_matched). fewer_words in the answer = GitHub and npm had nothing for every word or the query was too long, their rows are looser matches (its note says for what); incomplete = a source failed, so an empty answer proves nothing",
            "oss_search_code: vetting — 'who actually implements idiom X?' (github + grep.app + sourcegraph code search, merged with per-backend attribution)",
            "oss_repo_profile: one-repo brief (ecosyste.ms + deps.dev merged)",
            "oss_repo_tree: file map via the GitHub trees API before guessing any path",
            "oss_fetch_file: byte-exact file read via the GitHub contents API, prefer line_range",
            "oss_fetch_docs: how do I do X with this project? Passages from its README, docs files and llms.txt site pages, ranked by the words of the question; \"quoted phrase\" or /regex/ for matching lines; not_read = what was left out, other_pages = what to open when the answer is weak",
        ],
        "query_grammar": {
            "text_dialect": {
                "pattern": "bare words form the pattern; multiple words are one pattern",
                "filters": {
                    "repo:owner/name": "restrict to one repo (repeatable, comma-separated values allowed)",
                    "-repo:owner/name": "exclude a repo",
                    "lang:rust": "language filter (repeatable, negatable with -lang:)",
                    "path:src/": "path substring filter (repeatable, negatable with -path:)",
                    "symbol:main": "symbol filter (grep.app cannot honor it; results come back unfiltered with a warning)",
                    "case:yes|case:no": "case sensitivity (default no)",
                    "scope:def|test|comment|string|any": "content scope (grep.app cannot honor it)",
                    "in:hotset|remote|both": "repo scope: local index, remote backends, or both (default both)",
                    "type:literal|type:regex": "pattern kind (default literal)",
                },
                "example": "retry repo:tokio-rs/tokio lang:rust",
            },
            "json_fields": KNOWN_JSON_FIELDS,
            "json_example": {
                "pattern": "retry.*backoff",
                "kind": "regex",
                "case": "sensitive",
                "repos": ["tokio-rs/tokio"],
                "langs": ["rust"],
                "paths": ["src/"],
                "exclude_paths": ["tests/"],
                "repo_scope": "remote"
            },
            "regex_rules": [
                "RE2-style syntax only: no backreferences, no look-around",
                "a regex must contain a literal run of >= 3 characters to be plannable (trigram index requirement) — 'retry.*backoff' is fine, '[a-z]+' is rejected",
                "in oss_search_code probes, wrap regexes in slashes: '/early[Cc]loses/'; for quotes that belong to the code use a regex too: '/\"text\"/'",
            ],
        },
        "probe_writing": {
            "good": ["spawn_worker", "special_closes", "x-ratelimit-remaining", "/early[Cc]loses/"],
            "bad": ["market calendars", "rust http library", "error handling"],
            "rule": "search for code, not concepts; uniqueness beats correctness; 2-5 orthogonal probes per call",
            "phrases": "several words are searched as one exact phrase, quotes around them are optional; GitHub ignores the punctuation in it",
            "slow_source": "a source without an answer after 5 s is left out and named in backend_status and incomplete; that is not 'nothing found'. The public Sourcegraph usually is that slow, so by default expect no rows of it; wait_seconds: 30 gives it the time",
        },
        "live_backend_matrix": {
            "github": "code search: legacy syntax only (no regex/symbol:/boolean), needs GITHUB_TOKEN, 10 req/min client-side, 1000 results/query cap",
            "grep.app": "regex-capable corpus of ~1M popular repos, asked through its public MCP address; a refusal shows as backend_status grep.app error, never as an empty result; one answer per search, no pages",
            "github-repos": "repository search (GET /search/repositories) feeds oss_search_repos with projects of any language, packaged or not: language/min_stars/topic map to qualifiers; a query of three or more words is also searched in READMEs, one more search, when enough are left; at most 10 searches a minute, 30 with GITHUB_TOKEN, counted apart from code search; a rate limit shows as backend_status github error, never an empty result",
            "sourcegraph": "regex-capable code search over the public streaming API (/.api/search/stream); anonymous by default (rate limited, 429 -> Unavailable), set SOURCEGRAPH_TOKEN for higher limits; at most 100 matches per search and no pages; usually too slow for the default 5 s, ask for its rows with wait_seconds: 30",
            "npms.io": "npm package search + quality/popularity/maintenance scores; scores can be months stale",
            "pypi": "Python packages by word, through ecosyste.ms because PyPI has no search for programs; matches only words in names, descriptions and keywords, and new packages appear after a delay",
            "crates.io": "Rust crate search; at most 1 request per second, so several wordings take some seconds",
            "nuget": ".NET package search, at the address NuGet's service list gives",
            "ecosyste.ms": "repo/package metadata incl. dependents, stars, last push; 5000 req/hour per IP per service; a two-word query that could be 'owner name' is looked up there as owner/name",
            "deps.dev": "exact package/version/advisory lookup across 7 systems",
            "docs-site": "the llms.txt of the homepage a project names (or docs_host) and the text pages it lists; public https only, no login, no web pages (HTML)",
            "github-contents": "trees + contents APIs; 5000 req/hour authenticated, 60/hour anonymous; files <= 1 MB",
        },
        "rate_limit_traps": "an empty result set with an error backend_status is a fetch failure, not a negative finding; partial=true means at least one backend failed while others answered",
        "hotset": {
            "status": "not_served",
            "build_command": "oss-cli hotset build",
            "index_dir": "<OSS_SEARCH_HOME ?? ~/.cache/oss-search>/index",
            "note": "a built hot-set is found at startup and answers alone (backend local_index); start with --live to ask the remote sources too"
        },
        "license_classes": {
            "permissive": "MIT/Apache-2.0/BSD — safe to vendor",
            "copyleft": "GPL family — pattern-only study, linking has obligations",
            "AGPL": "network copyleft — treat as toxic for SaaS embedding",
        },
        "response_budget": "default calls stay under ~25KB; truncated=true means results were dropped to fit; next_cursor, passed back as cursor, starts at the first dropped row. Without a next_cursor, ask for less at a time",
    })
}
