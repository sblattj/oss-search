# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
The newest heading's version must match the `[workspace.package]` version and
`oss-mcp`'s `VERSION` constant (enforced by `oss-mcp/tests/version.rs`).

## [0.9.0] - 2026-12-28

**The local index could give wrong file counts for some patterns.** If you use the local index with 0.8.0 or older, please update. Searches that go to the live sources only were not affected.

### Fixed

- The local index left out files that match, without a warning, for patterns with `|`, `(?i)`, optional parts (`colou?r`, `(foo)?bar`), counted repeats (`abc{2,3}`), `(?s)` and `(?x)`. It also did so for some letters in any-case searches, such as `ß`. It now works out from the parsed pattern what a file must contain, and reads every file that could match.
- The local index left out files that are not all UTF-8. They are now searched as they are shown, with `U+FFFD` for the bytes that cannot be read.
- `hotset build`: when a sync was stopped while it wrote the files of a repository, the next one could take the files that were there for all of them. They now come into place together. A full disk fails the sync, and the number of files left out is printed.
- `hotset build` leaves a checkout alone that it did not make (a home with your own `repos/<name>`), and refuses an address that ends in `.` or `..`.
- With `--live`, a probe that only the local index cannot look up (`/[a-f0-9]{128}/`) is still sent to the other sources, and `backend_status` says why the index did not answer.
- An invalid pattern gives the regex error. For some, the local index said "not indexable".

### Changed

- The local index needs about a twentieth of the memory. It keeps only file numbers for each group of three bytes, and reads a file when a search needs it. Before, every text and every position was held in memory.
- The saved index has a new format, about a third of the size. An index from 0.8.0 or older still works and gives the same answers. The next `hotset build` makes it anew, and says so in one line.
- A pattern without three bytes of literal text in a row (`ab`, `a.b`, `[a-z]+`) is still refused by the local index. The message now says why and what to add. The error code is `invalid_value`; for some it was `engine_error`, with the advice to try again.
- `hotset build` gets the files with the clone. It used to fetch them one by one afterwards. A clone made the old way is made anew when a sync finds that its project has changed, or has to read its files again.
- Starting is faster: web clients are made when first needed, and one is shared by the services. crates.io and the reader for web pages keep their own, with their own rules for redirects.
- The programs are smaller: oss-mcp is about half the size and oss-cli about a quarter smaller.
- An index in the new format with a missing or cut file does not load, and the next `hotset build` makes it again. It used to say the index was up to date.
- Library API: `oss_index` answers patterns such as `a{3}`, `sk?ip` and `\x41\x42\x43`, which it used to refuse. The tools still ask for three characters of literal text.
- Library API: `oss_index::TrigramIndex` has `text(id)`, `docs()` gives an iterator, and `saved_version`, `is_current` and `INDEX_VERSION` are new. `oss_facade` has `WebClient`, and most of its clients have `sharing`, to use one web client for several services.

### Removed

- `oss-index` no longer depends on `rusqlite`, which it did not use, so oss-mcp is built without SQLite. oss-cli still has it, for the file store and `--semantic`.

## [0.8.0] - 2026-12-28

Two kinds of oss_search_repos search missed a well-known project: its name with what it is ("Blood programming language"), and its owner with its name ("anomalyco blood").

### Added

- oss_search_repos: two words that could be an owner and a name are also looked up as `owner/name`, at ecosyste.ms. If that repository exists it comes first as `name_match: "exact"`, unless it is dead, has under ten stars, or a project named like both words together is better known. This costs one request to ecosyste.ms and none to GitHub.
- oss_search_repos: a search of three or more words is also sent once for READMEs. Of the first three results a project counts only when its name is a telling word of the search, its own description, topics or language have all the other words, it has 500 stars or more, and it is alive. Stars alone lift nothing.

### Changed

- oss_search_repos: a call makes at most five GitHub searches. It was four. The fifth is the README search. It is sent only while at least half of the minute's searches stay free for others, never waits and is never repeated.
- oss_search_repos: when the extra look-up fails, the other results stay, and `backend_status` and `incomplete` name it.
- Library API: `oss_facade::RepoSearchFilters` has a new field, `leave`, for a search that can be left out, and `EcosystemsClient` has `repository_lookup_once`, which never repeats a request.

## [0.7.0] - 2026-12-27

Three faults in oss_search_repos: long searches lost the words that mattered, "X to Y" searches led with tools for Y to X, and a well-known project named like the search's words stood too low.

### Changed

- oss_search_repos: when nothing matches every word, the shorter searches keep the words that say most and drop common ones first. "docx run properties rust" used to become "docx run".
- oss_search_repos: a programming language in such a search is sent as GitHub's `language:` instead of as a word. `fewer_words.used` says so: `docx properties language:Rust`.
- oss_search_repos: for "X to Y" ("markdown to docx converter"), a project whose own text tells of another way ("docx to markdown") and never of the asked one goes below. None is left out.

### Added

- oss_search_repos: `name_match: "words"`, for a project whose name is the words of the search written as one ("react diff viewer" and `react-diff-viewer`). It comes after exact and scoped names, and only when the project is used and alive.

## [0.6.0] - 2026-12-26

Real search is the default, project search covers Python, Rust and .NET, code search shows the line that matches, and docs lookup reads the docs and not only the README.

### Changed

- **Started without a setting, oss-mcp and oss-cli search for real:** the local index when there is one, and the live sources. The made-up samples come only with `--engine samples` (or `stub`), and every answer from them says so.
- oss_search_repos: the order follows GitHub's and npms.io's own order more. `contributions` has `github_order`, `npms_order` and, for packages from a registry, `package_order`; `centrality`, awesome lists and Hacker News are gone from it, since a live search never had them.
- oss_search_code: each source gets 5 seconds instead of 20. One that takes longer is left out and named in `backend_status` and `incomplete`. Sourcegraph usually takes longer; ask for it with `wait_seconds`.
- oss_search_code: several words in one probe are searched as one exact phrase on every source.
- oss_search_code: rows from the local index have the locator `path:N`. It was `path:Lx-Ly`.
- oss_search_code: a cursor is refused, with the reason, when a source that was cut off gives other rows the second time.
- oss_fetch_docs: a plain pattern is matched by its words and gives the best passages first, eight by default. It used to be one exact phrase. `"exact text"` and `/regex/` still match line by line.
- oss_fetch_docs: web pages are read over https only, never from private or local addresses, also after a redirect, with limits on size, time and number of requests.
- Library API: the choice of the engine moved from oss-mcp to `oss_live::select`.

### Added

- oss_search_repos: `wordings` (CLI: `--wording`), up to three other ways to say the same need, searched in one call. A project that several of them find ranks higher, and `wordings_matched` says how many did.
- oss_search_repos: packages from crates.io, NuGet and PyPI, next to npm. `registry` says where a package lives. With a `language`, or a language named in the query, only that registry is asked. Words for PyPI are searched through ecosyste.ms, since PyPI has no word search for programs. With several wordings, a package ranks by how well it fits all of them together. Without a `language`, a package that only its registry found counts for less when it has only some of the words.
- oss_search_code: `wait_seconds`, 1 to 50.
- oss_fetch_docs: reads the pages listed in the project's `llms.txt` and the files of its docs folder (markdown, rst, adoc, txt).
- oss_fetch_docs: `other_pages` lists pages to open next when an answer is weak or empty, and `not_read` names what was not read and why.
- Library API: `oss_core::OtherPage`, `oss_core::OtherPages`, `oss_core::wire_len`, `EngineOutput::other_pages`; `oss_facade::PageFetcher` and `RequestBudget`.

### Fixed

- oss_search_code: a row shows the line that matches, with its number, or says why it cannot.
- oss_search_code: "nothing found" says that it is not final while a source was left out.
- oss_search_code: `repo_filter` with only an owner (`vercel/`) now limits a live search. It was ignored.
- oss_search_code: anything else in `repo_filter` is refused with an error. An owner or repository is matched by its whole name on every source and the local index; `ai/` used to find `openai/` there too.
- `hotset build` puts `owner/name` in the local index. It was only `name`, so `repo_filter` with an owner found nothing in it and links to its files were wrong. Run the same `hotset build` again for an older index: it uses the clones that are there. Until then the answer says what was left out. A second repository with the same name is named in a warning; it used to be skipped without a word.
- oss_search_code: a cursor goes on with the answers it was made from, also when the same search was made again in between.
- oss_search_repos: GitHub is asked up to 30 times a minute with a token, 10 without, counted apart from code search. When those are used up, the answer comes without GitHub and says so. It used to wait for up to 30 seconds.
- oss_search_repos: a project past the lookup limit is no longer treated as abandoned.
- oss_fetch_file: a part of a file over the size limit is cut to the whole lines that fit, with a note on how to ask for the rest. It used to come back empty.
- Every tool: the 25,000 byte limit counts the message as it is sent, and also holds for errors: an unknown method or tool name, a long request id or protocol version, and wrong command line arguments.
- Every tool: characters that turn the reading direction around are taken out of error texts too, and a request nested too deep to read gets an error instead of no answer.
- File names with `#`, `?` or `%` are encoded when a file is read from GitHub's API.
- npm: the client example in the readme runs `npx -y oss-search`.

## [0.5.3] - 2026-12-24

A very long argument cannot push an answer over the size limit (#17).

### Fixed

- Every tool: a very long argument that is quoted back in a warning, a source's status or an error is shortened, so the answer stays under 25,000 bytes. A 30,000 character `language` in oss_search_repos used to give an answer of over 30,000 bytes.
- Every tool: when an error would still be too long, `input_echo` is left out. The message and the correction stay.

### Added

- Library API: `oss_core::shorten`.

## [0.5.2] - 2026-12-24

Every row left out of an answer for size can be reached with `next_cursor` (#12).

### Fixed

- oss_search_code: rows dropped by the 25,000 byte limit come on the next page. They used to be skipped, or `has_more` was true without a cursor.
- oss_search_code: following the cursors shows every row once and ends. Sources without pages used to repeat their rows on each page, and a search with more Sourcegraph matches than it gives never ended.
- oss_search_code: `mode=repos` lists a repository once over all pages. Its counts cover the matches read up to that page.
- oss_search_code: the answer says when there are more matches than paging can reach: GitHub gives 1,000 per search, which several probes now share, and Sourcegraph 100.
- oss_search_code: the best matches come first in `mode=snippets`, also from the local index, whose best repositories now come first too.
- oss_search_code: when one probe or source fails, the others still page to their end, and every page names what is missing. GitHub running out of time and giving part of its matches is told too.
- oss_fetch_file, oss_fetch_docs: an answer cut at the size limit no longer says `has_more` without a way to get more. It has `truncated` and a note on asking for less.
- oss_repo_tree: folders are labelled `tree` and submodules `commit`. Everything used to be `blob`, or had no type when it came from the local index.
- oss_repo_tree: when GitHub cuts the list of a very large repository, the answer says that the missing entries cannot be listed here, instead of suggesting `path_prefix`.
- Every tool: a single row over the size limit is named in `note` and passed.
- Every live tool: a long network error is shortened in `backend_status`, so it cannot push an answer over the size limit.

### Added

- oss_repo_tree: `cursor` (CLI: `repo-tree --cursor`). Pass `next_cursor` back to list every entry.

### Changed

- oss_search_code: the next page is cut from the answers already fetched, kept in memory for 10 minutes, so it no longer asks every source again. The note says "at least" while later pages can add to `total`.
- oss_search_repos, oss_search_code, oss_repo_tree: `limit` 0 is refused, since such a page never moves on.
- Library API: `EngineOutput::paged` is replaced by `EngineOutput::window`; `EngineOutput` and `Envelope` have `total_grows`; `RepoTreeParams` has a `cursor` field.

## [0.5.1] - 2026-12-24

An answer names a source as failed only when it failed, and names every one that did (#14).

### Fixed

- oss_search_code: grep.app finding nothing no longer counts as a failed source. Any other answer without results still does, now also an empty one.
- oss_search_code: having no local index is no longer listed as an error or named as a failed source.
- oss_search_code: an index that exists but cannot be read is now named in the answer, with the reason. It used to be only a line on stderr. `--engine stub` and `--engine live` do not use the index and do not mention it.
- oss_search_code: when Sourcegraph says part of it did not answer, the answer is marked incomplete.
- oss_fetch_docs: a repository without a README is a complete answer. When ecosyste.ms lists none, GitHub is asked for it first, so one it missed is found.
- oss_repo_profile: when deps.dev or the package lookup fails, the answer says so instead of claiming to be complete.

### Added

- Library API: `oss_live::hotset::BrokenIndexEngine`.

## [0.5.0] - 2026-12-24

### Added

- oss_search_repos: when nothing matches every word, up to three shorter searches run in a fixed order, and the new `fewer_words` field says which words the results match. Quoted searches, qualifiers and `NOT`/`OR` are never loosened, and a failed source never triggers a retry.
- oss_search_repos: a project or package named exactly like the search comes first, scoped npm names included, and is marked `name_match`. Dead namesakes do not count, and data missing because a source failed never makes a project dead. A full `@scope/name` that npms.io does not index is looked up directly.
- Every tool: `incomplete` names the sources that failed whenever `partial` is true. The CLI also prints it to stderr.
- oss_search_repos: one call takes at most 30 s, retries included (`LiveEngineConfig::repo_search_deadline`).

### Fixed

- oss_search_repos: several npm packages from one repository no longer take several rows; the others are listed in `other_packages`.
- oss_search_repos: when every ecosyste.ms lookup failed, or a repository lookup did, the answer still claimed to be complete.
- oss_search_repos: a search starting with `@`, or longer than GitHub accepts (about 170 to 250 characters of plain words), made GitHub reject the request (422).
- oss_search_repos: paging ends when the rows do (`has_more` used to stay true with empty pages). When a source had more matches than were ranked, its status says so.
- oss_search_repos: `min_stars`, `language` and the star and update sorts check every candidate; those past the 12th used to be dropped or sorted last as if they had no stars.
- oss_search_repos: rows dropped by the 25 KB cap are on the next page instead of being skipped.
- An error body with non-ASCII text no longer panics.

### Changed

- Library API: `EngineOutput` (`end_cursor`, `fewer_words`, `statuses`), `Envelope`, `Hit` and `LiveEngineConfig` have new public fields.

## [0.4.0] - 2026-11-30

### Added

- GITHUB_TOKEN_COMMAND: a shell command (e.g. `gh auth token`) that supplies the GitHub token when GITHUB_TOKEN is unset and is re-run after a GitHub 401, so a long-running `oss-mcp --live` heals after the token is rotated instead of failing every GitHub-backed tool until a restart. One retry per request; refreshes are shared across clients, time out after 15 s, and pause 30 s after a refresh that yields no new token. The token is never logged (#10).

## [0.3.3] - 2026-11-20

### Fixed

- tools/list now carries ttlMs (3600000) and cacheScope (public), required by MCP 2026-07-28; the official SDK client previously rejected the result and listed no tools (#8).
- oss_fetch_docs: /regex/ patterns are now compiled (case-insensitive, per line) instead of matched as literal text; an invalid regex returns a typed invalid-value error instead of silent 0 hits; the status detail prints the hit count (was a bool). Schema text now describes literal vs /regex/. The stub engine compiles /regex/ too, via the shared oss_core::LineMatcher (#9).

## [0.3.2] - 2026-10-21

### Fixed

- A rate-limited backend is no longer called again on every request until its
  window resets. Each backend keeps a cooldown per quota bucket (GitHub code
  search, repository search and contents are separate; so are ecosyste.ms
  repos and packages). While a bucket cools down, the call is skipped and the
  backend reports `unavailable` with "rate limited; resets in 12m 30s; not
  called", so the rest of the fan-out still answers (#6).
- When the server's requested wait is 2 s or less, the call waits and retries
  once instead of failing; Sourcegraph's retry stays inside its 20 s deadline
  (#6).
- Reset times are read from `Retry-After` as seconds or an HTTP-date, else
  from `x-ratelimit-reset` when `x-ratelimit-remaining` is 0, capped at 1 h.
  A GitHub 403 counts as a rate limit only with one of those signals, so a
  plain 403 (e.g. a file too large) does not cool anything down (#6).

### Changed

- The release workflow publishes `registry/server.json` to the MCP registry
  over GitHub OIDC after the npm shim is readable, skipping a version that is
  already listed.

## [0.3.1] - 2026-10-20

### Fixed

- Live backends (grep.app, Sourcegraph, npms.io, ecosyste.ms) work behind a
  TLS-intercepting proxy: reqwest now trusts the OS root store in addition to
  the bundled webpki roots, so a proxy CA installed in the system store is
  accepted (#4).
- Transport errors keep their full `source()` chain (e.g. the underlying
  connect or certificate error) instead of a bare
  `error sending request for url (...)` (#4).

### Changed

- The `oss-search` npm package is published by the release workflow over npm
  trusted publishing (GitHub OIDC), with a provenance attestation, after the
  release binaries are attached.
- The workspace crates are published to crates.io by the release workflow
  over crates.io trusted publishing, so `cargo install oss-cli` and
  `cargo install oss-mcp` track each release. Intra-workspace dependencies
  now carry a version requirement, checked against the workspace version by
  `oss-mcp/tests/version.rs`; CI runs `cargo publish --workspace --dry-run`.

## [0.3.0] - 2026-10-11

### Added

- `oss_search_repos` takes candidates from GitHub repository search as well as
  npms.io, so non-npm projects (e.g. `johnbalvin/pyairbnb`) are found. Results
  are deduped by owner/name, `github` is reported in `backend_status`, and rate
  limits surface as an error status instead of an empty list. `language`,
  `min_stars` and `topic` map to GitHub search qualifiers.
- Sourcegraph code search via the public streaming API (`/.api/search/stream`)
  in `oss_search_code`, with regex support, an optional `SOURCEGRAPH_TOKEN`, and
  a 20 s total deadline. `backend_status` no longer reports "no Sourcegraph
  client is wired into the live engine yet".

### Changed

- `oss_search_code` queries grep.app through its supported MCP endpoint
  (`mcp.grep.app`) instead of the bot-gated legacy API.

### Fixed

- The MCP grep.app client works against the real stateless server (optional
  session id, required `Accept: application/json, text/event-stream`, the
  current `Repository:`/`Path:`/`URL:` result format); a 429 maps to
  rate-limited and an error result to an unavailable backend.
- `oss_search_repos` scores each candidate individually before ordering (rows
  and scores could previously be paired out of order).

## [0.2.0] - 2026-09-10

### Added

- Version gate: `oss-mcp` now exposes a `VERSION` constant (`oss-mcp/src/version.rs`)
  reported in MCP `serverInfo`, asserted equal to the workspace version and the
  newest `CHANGELOG.md` heading by `oss-mcp/tests/version.rs`.
- `PACKAGING.md` documenting the distribution decision (GitHub Releases +
  `cargo install --git`, no crates.io publishing of the internal crates yet).
- `oss-mcp` library target so integration tests can reach the version constant.

### Changed

- Workspace-wide version moved to `[workspace.package]` (0.1.0 → 0.2.0); all 11
  crates now inherit `version` (plus `license` and `repository`) from the root
  manifest instead of declaring their own.
- `oss-mcp` `serverInfo` reports the `VERSION` constant instead of
  `env!("CARGO_PKG_VERSION")`.

## [0.1.0] - 2026-09-09

- Initial workspace: local trigram index, hybrid semantic layer, repo discovery
  ranking, corpus pipeline, federated live backends, 7 MCP tools over stdio and
  a byte-identical CLI (355 tests).
