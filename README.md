# oss-search

Fast local + federated OSS code search and repo discovery, built for AI agents (MCP) with a CLI twin.

Not recreating the wheel is a superpower. `oss-search` answers two questions for an agent:

1. **Which library already solves this?** — multi-signal repo ranking (dependents, centrality, maintenance, security posture), not just star count.
2. **Show me real code that does this** — sub-50ms regex search over a local hot-set corpus, federated with live backends (GitHub code search, grep.app, Sourcegraph) for the long tail.

## Highlights

- **7 MCP tools** (`oss_search_repos`, `oss_search_code`, `oss_repo_profile`, `oss_repo_tree`, `oss_fetch_file`, `oss_fetch_docs`, `oss_guide`) over stdio, plus a byte-identical CLI.
- **Project docs by question**: `oss_fetch_docs` reads a project's README, its docs files and the pages its site lists in `llms.txt`, and returns the passages that fit the words of a question, each with its heading, link and original text. It says what it did not read, and a weak or empty answer names up to 15 more pages to open. In three tests with questions it had not been built on, the right passage was among the first five for 12, 11 and 16 of 32 searches (the old exact-phrase search: none in all three); in the first two, most misses were docs that exist only as web pages or in another repository, or a right passage ranked too low. Site addresses come from strangers' projects, so only public https servers are contacted, with limits on size, time and number of requests.
- **Local trigram index**: pure-Rust trigram engine. Measured p50 ≈ 34ms over a 13,408-file / 100-repo hot-set; incremental reindex touches only changed blobs. Files stay on disk and are read when a search needs them.
- **Hybrid semantic layer**: tree-sitter function-level chunking (Rust/Python/JS/TS/Go/C), local embeddings (fastembed, BGE-small), RRF fusion with lexical-first routing — identifier queries never pay model latency.
- **Repo discovery ranking**: dependents count, dependency-graph PageRank (CSR power iteration), OpenSSF-style maintenance/security signals, awesome-list membership, archived/stale gates — with per-signal contributions inspectable in every result.
- **Corpus pipeline**: depth-1 clones → BLAKE3 content-addressed zstd store → 3-tier dedup (content / token / MinHash-LSH with exact Jaccard verification) → SPDX license detection.
- **Strict agent-facing contract**: structured filters, typed pre-execution errors (`unknown_field` / `regex_error` / `not_indexable`) that echo the input and name the correction, declared `total`/`hasMore`/`partial`, ~25KB response cap, never silent degradation.
- **Security posture**: RE2-class regex only (linear time, ReDoS-immune), file admission gates, output escaping (ANSI/control chars, bidi overrides) — all verified by test.

## Install

Two front doors: `oss-mcp` (MCP server) and `oss-cli` (CLI twin). Three ways to get them:

**1. npm** — an `oss-search` shim that downloads the platform-matched prebuilt
binary on first run and caches it under `~/.cache/oss-search/bin/` (override
with `OSS_SEARCH_CACHE_DIR`):

```sh
npx -y oss-search --version
```

**2. cargo install** (requires a Rust toolchain):

```sh
cargo install oss-mcp oss-cli
# or the unreleased tip of main:
cargo install --git https://github.com/sblattj/oss-search oss-mcp
cargo install --git https://github.com/sblattj/oss-search oss-cli
```

Binaries land in `~/.cargo/bin/`.

**3. Prebuilt binaries** — every release publishes
`oss-search-<version>-<target>.tar.gz` plus `checksums.txt` (sha256) at
<https://github.com/sblattj/oss-search/releases/latest>, for targets
`aarch64-apple-darwin`, `x86_64-apple-darwin`, `aarch64-unknown-linux-gnu`,
`x86_64-unknown-linux-gnu`:

```sh
curl -fsSL https://github.com/sblattj/oss-search/releases/latest/download/oss-search-0.9.0-aarch64-apple-darwin.tar.gz | tar xz
```

From a checkout instead:

```sh
cargo build --release
# binaries: target/release/oss-mcp  target/release/oss-cli
```

## Quickstart (CLI)

`oss-cli` mirrors the 7-tool surface one-to-one and searches the real sources
without any setting (see [What answers](#what-answers)):

```sh
# Probe-writing and query-syntax playbook — offline, zero setup
oss-cli guide

# Repo discovery — which wheel exists?
oss-cli search-repos --query "express" --limit 5

# How do I do that with this project? Short words or a whole question
oss-cli fetch-docs --repo tokio-rs/axum --pattern "share application state with handlers"

# Code search by distinctive idioms (federated; GITHUB_TOKEN unlocks the github backend)
GITHUB_TOKEN=... oss-cli search-code --probe "retry_with_backoff" --limit 3
```

All commands emit the same structured JSON envelope (`results`, `total`,
`has_more`, `partial`, `backend_status`) that the MCP tools return.

## Quickstart (MCP)

`oss-mcp` speaks MCP over stdio. Invocation safety: `--help` / `--version`
print and exit 0 without ever starting the server; unknown arguments exit 2
with usage; with no arguments it searches the real sources and serves until
stdin closes. `GITHUB_TOKEN` is optional: it adds GitHub code search and raises
GitHub's limits.

Claude Code — `.mcp.json` at the project root (use the absolute path your
install produced, or the `npx` form):

```json
{
  "mcpServers": {
    "oss-search": {
      "command": "/Users/YOU/.cargo/bin/oss-mcp",
      "env": { "GITHUB_TOKEN": "ghp_..." }
    }
  }
}
```

npx form (no absolute path needed):

```json
{
  "mcpServers": {
    "oss-search": {
      "command": "npx",
      "args": ["-y", "oss-search"],
      "env": { "GITHUB_TOKEN": "ghp_..." }
    }
  }
}
```

Claude Desktop — `claude_desktop_config.json` (macOS:
`~/Library/Application Support/Claude/claude_desktop_config.json`; `~` is not
expanded inside the JSON — use the absolute path):

```json
{
  "mcpServers": {
    "oss-search": {
      "command": "/Users/YOU/.cargo/bin/oss-mcp",
      "env": { "GITHUB_TOKEN": "ghp_..." }
    }
  }
}
```

opencode — `opencode.json` at the project root:

```json
{
  "mcp": {
    "oss-search": {
      "type": "local",
      "command": ["oss-mcp"],
      "environment": { "GITHUB_TOKEN": "ghp_..." },
      "enabled": true
    }
  }
}
```

### What answers

`oss-mcp`, `oss-cli` and the npm shim follow the same rules:

| Start | Without a local index | With one (`oss-cli hotset build`) |
|---|---|---|
| no setting | remote sources | the local index |
| `--live` | remote sources | the local index and the remote sources |
| `--engine live` | remote sources | remote sources |
| `--engine hotset` | exits with an error | the local index |
| `--engine samples` | made-up samples | made-up samples |

The remote sources are GitHub REST code and repository search, grep.app via its
MCP endpoint, Sourcegraph, deps.dev, ecosyste.ms, npms.io, crates.io and NuGet
(PyPI packages come through ecosyste.ms). The samples are
for trying out the tools without a network: the repositories in them do not
exist, and every answer and error says so in its `samples` field. They were the
default before 0.6.0, and `--engine stub` still names them. With `--live` and a
local index, `oss_search_repos` asks the remote sources only.

`oss_search_repos` draws
candidates from npms.io (npm packages), PyPI, crates.io, NuGet and GitHub
repository search (any language) and scores all the same way: 40% is the order
the sources answered in (mostly GitHub's) and how well a package fits the
search, the rest is dependents, stars, recency, and license. A GitHub-only repo
has no dependents signal.
GitHub is asked for repositories at most 10 times a minute, 30 with a
`GITHUB_TOKEN`. When those are used up, the answer comes without GitHub and says so.

How to read an `oss_search_repos` answer:

- **Exact names first.** A project or package named exactly like the search
  leads and carries `name_match: "exact"` (repo name, `owner/name`, or full
  package name such as `@scope/name`); a scoped package whose name without the
  scope matches comes next, as `"scoped"`. A dead namesake does not lead:
  under 100 packages depend on it, and it is archived, or had no push for two
  years and has under 1000 stars, or has under ten stars and no dependents.
  Several words that a project carries as one name ("react diff viewer" and
  `react-diff-viewer`) come after those, as `"words"`, but only for a project
  people use: at least 100 packages depend on it, or the repo itself has the
  name and 500 stars; and it is not archived and had a push within two years or
  has 1000 stars, as far as known. Scoped packages do not count for this. Spell out the owner or
  scope and an exact name leads anyway. A project without a package counts as
  having no dependents, but data missing because a source failed never makes a
  project dead.
- **Projects the search itself does not bring up.** One extra look-up per call
  finds a project by its owner and name, or by its name and what it is:
  - Two words that could be an owner and a name ("sharkdp bat") are also looked
    up as `sharkdp/bat`, at [ecosyste.ms](https://repos.ecosyste.ms). If it exists it
    comes first as `"exact"`, unless a project named like both words together is
    better known, or it is dead or has under ten stars. Not with `topic`.
  - Three or more words ("ghostty terminal emulator") are also searched in READMEs,
    one more GitHub search. Of its first three results a project counts only when
    its name is a telling word of the query, its own description, topics or
    language have all the other words, and it is alive with 500 stars or more.
    Stars alone lift nothing. Only in the default order, not with `sort`.

  If the look-up fails, the other results stay and `incomplete` names it. It is
  left out for quoted searches and qualifiers. The README search leaves half of
  each minute's GitHub searches to the others.
- **Several wordings in one call.** Pass `wordings` (up to 3, next to `query`;
  `--wording` in the CLI) with other short ways to say the same need. All are
  searched, a project that several of them find ranks higher, and
  `wordings_matched` says how many did. Only `query` counts for exact names.
  Each wording costs one GitHub search, a call never makes more than four (five
  with the README search above), and
  a wording that a source did not search is named in `incomplete`. GitHub takes
  10 searches a minute, 30 with a GitHub token.
- **One row per repository.** Further packages from the same repo are
  listed in `other_packages` (`response_format: "detailed"`).
- **`registry`** says where a row's `package` lives: `npm`, `pypi`,
  `crates.io` or `nuget`. A `language` searches only its own registry (Python,
  Rust, C#/F#/VB or .NET, JavaScript/TypeScript) and GitHub. Without one, a
  language named in the query ("http client for rust") picks between PyPI,
  crates.io and NuGet; with several, those after "in" do ("python linter in
  rust"). A single query in GitHub's search syntax goes to GitHub and npm only.
  A registry that is down or slow is named in `incomplete` and does not hold up
  the others. PyPI has no search for programs, so its packages are found through
  [ecosyste.ms](https://packages.ecosyste.ms): only words in a package's name,
  description or keywords count, and a new package shows up after a delay.
- **"X to Y" searches** ("markdown to docx") have a direction, which the sources
  do not look at. Next to projects with an equal name match, one whose own name,
  description or topics tell of another way ("docx to markdown") and never of
  the asked one goes below; it is not left out. Only `query` is looked at, and
  only with `sort: "fitness"`.
- **`fewer_words`** appears when nothing matched every word. Up to three
  shorter searches run in a fixed order: without filler words, then the half of
  the words that says most, then the best two. Words that very many projects use
  ("run", "fast", "simple") go first. A programming language among the words is
  sent as GitHub's `language:` instead (`docx properties language:Rust`); then
  one word is enough, and npm is not asked again. JavaScript and TypeScript stay
  words. `used` says what the results match. Those
  results are looser matches; rows from PyPI, crates.io and NuGet are searched
  their own way and match some or all of the words. Quoted searches, qualifiers,
  and `NOT`/`OR` are never loosened. With `wordings` fewer of them run, to stay
  within four GitHub searches. A search longer than GitHub accepts (256, counting two extra
  for every word) starts with the first shorter one that fits; with `wordings`
  that one takes the place of the query and is searched next to them.
- **`incomplete`** appears, with `partial: true`, when a source failed, hit a
  limit, or ran out of time, and names it. An empty answer with `incomplete`
  does not mean there is nothing. One `oss_search_repos` call takes at most 30 s.
  Having no local index is not a failure; one that cannot be read is.

`oss_search_code` answers with these on top:

- **The line that matches**, with its number: in `sample_evidence`
  (`src/a.rs:5 pub fn spawn_zorb() {} <- probe 'spawn_zorb'`), or with
  `mode: "snippets"` in `snippet`, `match_line` and `locator`. GitHub sends no
  line numbers and grep.app counts those of an older copy, so the files of the
  rows shown are read once, for 2 s at most. A row says so when its line or
  number is still not known, or when the line may have moved, as it can in
  every row that only the local index found.
- **Several words are one exact phrase**, with or without quotes around them.
  GitHub ignores the punctuation in a phrase and has no regex search; the
  answer says so. Quotes that belong to the code go into a regex: `/"text"/`.
- **A slow source is left out after 5 s** and named in `backend_status` and
  `incomplete`; the others answer as usual. Search again with
  `wait_seconds: 30` (1 to 50, `--wait-seconds` in the CLI) to get its rows
  too. All probes of a call together get 5 s more than one, and the line
  numbers up to 2 s.
- **By default there are usually no Sourcegraph rows.** The public Sourcegraph
  mostly took 12 to over 50 s in December 2026, or did not answer at all.
  `wait_seconds: 30` asks for its rows. Whether it is faster with a token was
  not tested.

The CLI prints `incomplete` and `fewer_words` as `note:` lines on stderr too.
Sourcegraph answers anonymously; set `SOURCEGRAPH_TOKEN` for higher rate limits.

A long-running server whose GitHub token gets rotated (a refreshed `gh` login,
for example) can read it from a command instead: set
`GITHUB_TOKEN_COMMAND="gh auth token"`. The command supplies the token when
`GITHUB_TOKEN` is unset and is re-run after a GitHub 401 (one retry, a 15 s
timeout, and a 30 s pause before re-running after a failed refresh), so a
rotated token heals without a restart. Its output is never logged.
`oss-mcp --help` prints the full invocation contract.

## Query language

```
retry repo:tokio-rs/tokio lang:rust path:src/ case:yes scope:def in:hotset type:regex
```

Structured JSON fields are canonical (arrays = OR, across fields = AND, `-` prefixes = excludes). Unknown fields are rejected loudly with the known-field list — never silently dropped.

## Verification

The repo ships its own evidence: `data/e2e/E2E-REPORT.md` (9/9 gate through the release binaries), golden-set eval (`data/e2e/eval/EVAL.md`), and the hot-set latency table (`data/e2e/hotset/LATENCY.md`).

```sh
cargo test --workspace   # the whole suite
```

## Workspace layout

| Crate | Role |
|---|---|
| `oss-query` | query schema, strict text⇄structured grammar, typed errors, backend planning |
| `oss-facade` | remote clients: GitHub, grep.app, Sourcegraph, deps.dev, ecosyste.ms, npms.io, crates.io, NuGet, PyPI (rate-limited) |
| `oss-corpus` | cloning, CAS blob store, dedup, license detection |
| `oss-index` | trigram index, regex planning, ranking, incremental updates |
| `oss-semantic` | tree-sitter chunking, embeddings, vector store, RRF fusion, query routing |
| `oss-rank` | repo signals, PageRank over dependency graph, multi-signal ranker |
| `oss-eval` | golden-set evaluation (nDCG/MRR/Recall), latency harness |
| `oss-core` | envelope, shaping, escaping, engine trait |
| `oss-live` | production engine wiring facade + ranker |
| `oss-mcp` / `oss-cli` | the two front doors |

## License

MIT
