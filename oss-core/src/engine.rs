use serde_json::Value;

use crate::envelope::{BackendStatus, FewerWords, OtherPages};
use crate::error::ToolError;
use crate::params::{
    FetchDocsParams, FetchFileParams, GuideParams, RepoProfileParams, RepoTreeParams,
    SearchCodeParams, SearchReposParams,
};

#[derive(Debug, Clone, Default)]
pub struct EngineOutput {
    pub results: Vec<Value>,
    pub total: u64,
    /// `total` counts what was read so far; later pages can add to it.
    pub total_grows: bool,
    pub has_more: bool,
    pub partial: bool,
    pub next_cursor: Option<String>,
    /// Cursor just past the last row of this page, also when it is the last
    /// one: rows dropped by the size cap are then still reachable. Set it
    /// whenever there is a cursor: its `off:N` counts rows, and the cap moves
    /// it back to the first row it dropped.
    pub end_cursor: Option<String>,
    /// Set when nothing matched every word and shorter searches were tried.
    pub fewer_words: Option<FewerWords>,
    /// Backend statuses of this very call. `None` falls back to
    /// [`SearchEngine::backend_status`], the last recorded ones for the tool.
    pub statuses: Option<Vec<BackendStatus>>,
    pub warnings: Vec<String>,
    /// What was left unread, and why.
    pub not_read: Vec<String>,
    /// More pages to look at when the answer is weak or empty.
    pub other_pages: Option<OtherPages>,
}

impl EngineOutput {
    pub fn complete(results: Vec<Value>) -> Self {
        let total = results.len() as u64;
        EngineOutput {
            results,
            total,
            has_more: false,
            partial: false,
            next_cursor: None,
            ..EngineOutput::default()
        }
    }

    /// One page of `items`, a list that is the same on every call: `limit`
    /// rows from `offset` on, with an `off:N` cursor.
    pub fn window<T>(items: &[T], offset: u64, limit: u64, row: impl Fn(&T) -> Value) -> Self {
        let clamp = |n: u64| usize::try_from(n).unwrap_or(usize::MAX).min(items.len());
        let start = clamp(offset);
        let end = clamp(offset.saturating_add(limit));
        let end_cursor = format!("off:{end}");
        let has_more = end < items.len();
        EngineOutput {
            results: items[start..end].iter().map(row).collect(),
            total: items.len() as u64,
            has_more,
            next_cursor: has_more.then(|| end_cursor.clone()),
            end_cursor: Some(end_cursor),
            ..EngineOutput::default()
        }
    }
}

/// The row a plain `off:N` cursor points at; 0 without a cursor.
pub fn cursor_offset(cursor: &Option<String>, input: &Value) -> Result<u64, ToolError> {
    match cursor {
        None => Ok(0),
        Some(c) => c
            .strip_prefix("off:")
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| malformed_cursor(c, input)),
    }
}

pub fn malformed_cursor(cursor: &str, input: &Value) -> ToolError {
    ToolError::InvalidValue {
        field: "cursor".into(),
        message: format!("malformed cursor `{cursor}`"),
        input: input.clone(),
        correction: "pass the next_cursor value from a previous response unmodified".into(),
    }
}

pub trait SearchEngine: Send + Sync {
    /// Set when the data is made up. Every answer and error then says so, in
    /// these words.
    fn samples_note(&self) -> Option<&'static str> {
        None
    }
    fn backend_status(&self, tool: &str) -> Vec<BackendStatus>;
    fn search_repos(&self, params: &SearchReposParams) -> Result<EngineOutput, ToolError>;
    fn search_code(&self, params: &SearchCodeParams) -> Result<EngineOutput, ToolError>;
    fn repo_profile(&self, params: &RepoProfileParams) -> Result<EngineOutput, ToolError>;
    fn repo_tree(&self, params: &RepoTreeParams) -> Result<EngineOutput, ToolError>;
    fn fetch_file(&self, params: &FetchFileParams) -> Result<EngineOutput, ToolError>;
    fn fetch_docs(&self, params: &FetchDocsParams) -> Result<EngineOutput, ToolError>;
    fn guide(&self, params: &GuideParams) -> Result<EngineOutput, ToolError>;
}
