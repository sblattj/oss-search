/// `repo_filter` of oss_search_code: everything of one owner (`vercel/`, or
/// just `vercel`) or one repository (`owner/name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoFilter {
    Owner(String),
    Repo(String),
}

impl RepoFilter {
    /// `None` when the text is neither. Nothing else gets through: a source
    /// would read it as its own search syntax, or ignore it.
    pub fn parse(text: &str) -> Option<Self> {
        let name = |part: &str| {
            !part.is_empty()
                && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        let text = text.trim().trim_end_matches('/');
        match text.split_once('/') {
            None if name(text) => Some(Self::Owner(text.to_string())),
            Some((owner, repo)) if name(owner) && name(repo) => Some(Self::Repo(text.to_string())),
            _ => None,
        }
    }

    /// Whole names, in any case: `ai` is not in `openai/x`.
    pub fn allows(&self, repo: &str) -> bool {
        match self {
            Self::Owner(owner) => repo.split('/').next().is_some_and(|o| o.eq_ignore_ascii_case(owner)),
            Self::Repo(name) => repo.eq_ignore_ascii_case(name),
        }
    }
}

/// As the tool's description writes it: `owner/` or `owner/name`.
impl std::fmt::Display for RepoFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Owner(owner) => write!(f, "{owner}/"),
            Self::Repo(name) => write!(f, "{name}"),
        }
    }
}
