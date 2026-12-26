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
        let letter = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
        // GitHub has no owner with a dot, so a web address is none.
        let owner_name = |part: &str| !part.is_empty() && !part.starts_with('-') && part.chars().all(letter);
        let repo_name = |part: &str| {
            !matches!(part, "" | "." | "..") && part.chars().all(|c| letter(c) || c == '.')
        };
        let text = text.trim().trim_end_matches('/');
        match text.split_once('/') {
            None if owner_name(text) => Some(Self::Owner(text.to_string())),
            Some((owner, repo)) if owner_name(owner) && repo_name(repo) => Some(Self::Repo(text.to_string())),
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

#[cfg(test)]
mod tests {
    use super::RepoFilter;

    #[test]
    fn takes_names_that_github_can_have() {
        for text in ["vercel", "vercel/", " vercel/next.js ", "some_corp/a", "a/_", "a/.github", "A-b/c-", "a/b/"] {
            assert!(RepoFilter::parse(text).is_some(), "{text}");
        }
        for text in ["", "/", "a//b", "a/b/c", "github.com/vercel", "github.com", ".", "-x", "-x/y", "a/.", "a/..", "*/x", "a b"] {
            assert!(RepoFilter::parse(text).is_none(), "{text}");
        }
    }
}
