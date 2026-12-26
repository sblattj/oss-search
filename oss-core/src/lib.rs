mod dispatch;
mod doc_search;
mod engine;
mod envelope;
mod error;
mod line_matcher;
mod params;
mod probe;
mod repo_filter;
mod schema;
mod shaping;
mod stub;

pub use dispatch::{answer, call_tool, BYTE_CAP};
pub use doc_search::{COVERED, DocMatches, DocPage, DocQuery};
pub use engine::{cursor_offset, malformed_cursor, EngineOutput, SearchEngine};
pub use envelope::{
    wire_len, BackendState, BackendStatus, Envelope, FewerWords, OtherPage, OtherPages, MAX_REQUEST_ID,
};
pub use error::ToolError;
pub use params::{
    CodeSearchMode, FetchDocsParams, FetchFileParams, GuideParams, LineRange, RepoProfileParams,
    RepoTreeParams, ResponseFormat, SearchCodeParams, SearchReposParams, SortMode, ToolParams,
    REPO_FIELDS,
};
pub use repo_filter::RepoFilter;
pub use schema::{schema_for, tool_specs, ToolSpec, TOOL_NAMES};
pub use shaping::{
    apply_response_format, cap_line, clamp_context_lines, format_snippet, sanitize_multiline,
    sanitize_rows, sanitize_str, sanitize_value, shorten, SanitizeReport, Snippet, DEFAULT_CONTEXT_LINES,
    MAX_CONTEXT_LINES, MAX_LINE_LEN, MIN_CONTEXT_LINES,
};
pub use line_matcher::LineMatcher;
pub use probe::probe_pattern;
pub use stub::{StubEngine, SAMPLES_NOTE};
