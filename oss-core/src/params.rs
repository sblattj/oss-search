use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ToolError;
use crate::repo_filter::RepoFilter;
pub use crate::shaping::ResponseFormat;

pub const REPO_FIELDS: &[&str] = &["what", "catch", "license", "recency", "stars", "urls"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortMode {
    #[default]
    Fitness,
    Stars,
    Updated,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeSearchMode {
    #[default]
    Repos,
    Snippets,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineRange {
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchReposParams {
    pub query: String,
    /// Other short wordings of the same need, searched in the same call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wordings: Vec<String>,
    pub topic: Option<String>,
    pub language: Option<String>,
    pub min_stars: Option<u64>,
    #[serde(default)]
    pub sort: SortMode,
    #[serde(default = "search_repos_default_limit")]
    pub limit: u64,
    pub cursor: Option<String>,
    pub fields: Option<Vec<String>>,
    pub response_format: Option<ResponseFormat>,
}

/// Most `wordings` one `oss_search_repos` call takes besides its `query`: each
/// one is a GitHub search, out of 10 a minute without a login.
pub const MAX_WORDINGS: usize = 3;

fn search_repos_default_limit() -> u64 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchCodeParams {
    pub probes: Vec<String>,
    pub language: Option<String>,
    pub path: Option<String>,
    pub repo_filter: Option<String>,
    #[serde(default)]
    pub mode: CodeSearchMode,
    #[serde(default = "snippets_default")]
    pub snippets_per_repo: u64,
    #[serde(default = "search_code_default_limit")]
    pub limit: u64,
    pub exclude_known: Option<String>,
    /// How long to wait for one source; the engine's own limit when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_seconds: Option<u64>,
    pub cursor: Option<String>,
    pub response_format: Option<ResponseFormat>,
}

fn snippets_default() -> u64 {
    2
}

fn search_code_default_limit() -> u64 {
    15
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoProfileParams {
    pub repo: String,
    #[serde(default)]
    pub deep_docs: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoTreeParams {
    pub repo: String,
    #[serde(rename = "ref")]
    pub ref_: Option<String>,
    pub path_prefix: Option<String>,
    pub glob: Option<String>,
    #[serde(default = "tree_default_limit")]
    pub limit: u64,
    pub cursor: Option<String>,
}

fn tree_default_limit() -> u64 {
    200
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchFileParams {
    pub repo: String,
    pub path: String,
    #[serde(rename = "ref")]
    pub ref_: Option<String>,
    pub line_range: Option<LineRange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchDocsParams {
    pub repo: String,
    pub pattern: String,
    pub docs_host: Option<String>,
    #[serde(default = "docs_default_limit")]
    pub limit: u64,
    pub cursor: Option<String>,
}

fn docs_default_limit() -> u64 {
    5
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuideParams {}

pub trait ToolParams: Sized + serde::de::DeserializeOwned {
    const TOOL: &'static str;
    fn known_fields() -> &'static [&'static str];
    fn validate(self, input: Value) -> Result<Self, ToolError> {
        let _ = input;
        Ok(self)
    }

    fn parse(input: Value) -> Result<Self, ToolError> {
        let echo = input.clone();
        match serde_json::from_value::<Self>(input) {
            Ok(params) => params.validate(echo),
            Err(e) => Err(map_de_error(e, Self::known_fields(), echo)),
        }
    }
}

fn map_de_error(e: serde_json::Error, known: &[&str], echo: Value) -> ToolError {
    let msg = e.to_string();
    let known: Vec<String> = known.iter().map(|s| s.to_string()).collect();
    if let Some(rest) = msg.strip_prefix("unknown field `") {
        let field = rest.split('`').next().unwrap_or_default().to_string();
        return ToolError::UnknownField {
            field,
            known,
            input: echo,
        };
    }
    if let Some(rest) = msg.strip_prefix("missing field `") {
        let field = rest.split('`').next().unwrap_or_default().to_string();
        return ToolError::MissingField {
            field,
            known,
            input: echo,
        };
    }
    ToolError::InvalidValue {
        field: String::new(),
        message: msg,
        input: echo,
        correction: "fix the field type to match the inputSchema; see oss_guide".to_string(),
    }
}

fn invalid(field: &str, message: String, correction: &str, input: Value) -> ToolError {
    ToolError::InvalidValue {
        field: field.to_string(),
        message,
        input,
        correction: correction.to_string(),
    }
}

/// A page of no rows would never get anywhere.
fn at_least_one(limit: u64, input: &Value) -> Result<(), ToolError> {
    if limit == 0 {
        return Err(invalid("limit", "limit 0 is below 1".to_string(), "use limit >= 1", input.clone()));
    }
    Ok(())
}

impl ToolParams for SearchReposParams {
    const TOOL: &'static str = "oss_search_repos";
    fn known_fields() -> &'static [&'static str] {
        &[
            "query",
            "wordings",
            "topic",
            "language",
            "min_stars",
            "sort",
            "limit",
            "cursor",
            "fields",
            "response_format",
        ]
    }

    fn validate(self, input: Value) -> Result<Self, ToolError> {
        at_least_one(self.limit, &input)?;
        if self.limit > 30 {
            return Err(invalid(
                "limit",
                format!("limit {} exceeds maximum 30", self.limit),
                "use limit <= 30, or page with cursor",
                input,
            ));
        }
        if self.wordings.len() > MAX_WORDINGS {
            return Err(invalid(
                "wordings",
                format!("{} wordings exceed the maximum of {MAX_WORDINGS}", self.wordings.len()),
                "pass the query and up to 3 other short wordings",
                input,
            ));
        }
        if self.wordings.iter().any(|w| w.trim().is_empty()) {
            return Err(invalid(
                "wordings",
                "an empty wording finds nothing".to_string(),
                "leave empty wordings out",
                input,
            ));
        }
        if let Some(fields) = &self.fields {
            for f in fields {
                if !REPO_FIELDS.contains(&f.as_str()) {
                    let correction = format!("use only: {}", REPO_FIELDS.join(", "));
                    return Err(invalid(
                        "fields",
                        format!(
                            "unknown field selector `{f}`; allowed: {}",
                            REPO_FIELDS.join(", ")
                        ),
                        &correction,
                        input,
                    ));
                }
            }
        }
        Ok(self)
    }
}

impl ToolParams for SearchCodeParams {
    const TOOL: &'static str = "oss_search_code";
    fn known_fields() -> &'static [&'static str] {
        &[
            "probes",
            "language",
            "path",
            "repo_filter",
            "mode",
            "snippets_per_repo",
            "limit",
            "exclude_known",
            "wait_seconds",
            "cursor",
            "response_format",
        ]
    }

    fn validate(mut self, input: Value) -> Result<Self, ToolError> {
        self.repo_filter = self.repo_filter.filter(|text| !text.trim().is_empty());
        if let Some(text) = &self.repo_filter {
            let Some(filter) = RepoFilter::parse(text) else {
                return Err(invalid(
                    "repo_filter",
                    "repo_filter is neither an owner nor one repository".to_string(),
                    "pass an owner ('vercel/') or one repository ('owner/name'), without a web address or wildcards",
                    input,
                ));
            };
            self.repo_filter = Some(filter.to_string());
        }
        if self.probes.is_empty() || self.probes.len() > 5 {
            return Err(invalid(
                "probes",
                format!(
                    "probes must contain 1 to 5 items, got {}",
                    self.probes.len()
                ),
                "pass 1-5 distinctive code fingerprints, e.g. [\"spawn_worker\", \"/early[Cc]loses/\"]",
                input,
            ));
        }
        if self.snippets_per_repo > 5 {
            return Err(invalid(
                "snippets_per_repo",
                format!("snippets_per_repo {} exceeds maximum 5", self.snippets_per_repo),
                "use snippets_per_repo <= 5",
                input,
            ));
        }
        at_least_one(self.limit, &input)?;
        if self.limit > 40 {
            return Err(invalid(
                "limit",
                format!("limit {} exceeds maximum 40", self.limit),
                "use limit <= 40, or page with cursor",
                input,
            ));
        }
        if let Some(wait) = self.wait_seconds.filter(|wait| !(1..=50).contains(wait)) {
            return Err(invalid(
                "wait_seconds",
                format!("wait_seconds {wait} is not in 1 to 50"),
                "use 1 to 50, e.g. 30 for a source that was too slow",
                input,
            ));
        }
        Ok(self)
    }
}

impl ToolParams for RepoProfileParams {
    const TOOL: &'static str = "oss_repo_profile";
    fn known_fields() -> &'static [&'static str] {
        &["repo", "deep_docs"]
    }

    fn validate(self, input: Value) -> Result<Self, ToolError> {
        if !self.repo.contains('/') {
            return Err(invalid(
                "repo",
                format!("repo `{}` is not in owner/name form", self.repo),
                "use owner/name form, e.g. \"ferrum/poolite\"; call oss_search_repos if unsure",
                input,
            ));
        }
        Ok(self)
    }
}

impl ToolParams for RepoTreeParams {
    const TOOL: &'static str = "oss_repo_tree";
    fn known_fields() -> &'static [&'static str] {
        &["repo", "ref", "path_prefix", "glob", "limit", "cursor"]
    }

    fn validate(self, input: Value) -> Result<Self, ToolError> {
        at_least_one(self.limit, &input)?;
        if self.limit > 500 {
            return Err(invalid(
                "limit",
                format!("limit {} exceeds maximum 500", self.limit),
                "use limit <= 500, or page with cursor",
                input,
            ));
        }
        Ok(self)
    }
}

impl ToolParams for FetchFileParams {
    const TOOL: &'static str = "oss_fetch_file";
    fn known_fields() -> &'static [&'static str] {
        &["repo", "path", "ref", "line_range"]
    }

    fn validate(self, input: Value) -> Result<Self, ToolError> {
        if let Some(range) = &self.line_range {
            if range.start < 1 {
                return Err(invalid(
                    "line_range",
                    format!("line_range.start {} is below 1", range.start),
                    "line_range is 1-based inclusive, e.g. {\"start\": 1, \"end\": 100}",
                    input,
                ));
            }
            if range.end < range.start {
                return Err(invalid(
                    "line_range",
                    format!(
                        "line_range.end {} is before line_range.start {}",
                        range.end, range.start
                    ),
                    "use end >= start, e.g. {\"start\": 10, \"end\": 40}",
                    input,
                ));
            }
        }
        Ok(self)
    }
}

impl ToolParams for FetchDocsParams {
    const TOOL: &'static str = "oss_fetch_docs";
    fn known_fields() -> &'static [&'static str] {
        &["repo", "pattern", "docs_host", "limit", "cursor"]
    }

    fn validate(self, input: Value) -> Result<Self, ToolError> {
        if self.pattern.trim().is_empty() {
            return Err(invalid(
                "pattern",
                "pattern must not be empty".to_string(),
                "pass words, a \"quoted phrase\" or /regex/, e.g. early close",
                input,
            ));
        }
        if !(1..=20).contains(&self.limit) {
            return Err(invalid(
                "limit",
                format!("limit must be 1..=20, got {}", self.limit),
                "use limit <= 20, or page with cursor",
                input,
            ));
        }
        Ok(self)
    }
}

impl ToolParams for GuideParams {
    const TOOL: &'static str = "oss_guide";
    fn known_fields() -> &'static [&'static str] {
        &[]
    }
}
