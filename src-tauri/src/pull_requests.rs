use crate::issues::{IssueLabel, IssueUser};
use serde::{Deserialize, Serialize};

fn default_page() -> u32 {
    1
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestQuery {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub search: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub reviewer: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default = "default_page")]
    pub page: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestSummary {
    pub number: u64,
    pub title: String,
    /// Normalized to `"open"`, `"merged"`, or `"closed"`.
    pub state: String,
    pub draft: bool,
    pub source_branch: String,
    pub target_branch: String,
    pub source_project_id: Option<u64>,
    pub target_project_id: Option<u64>,
    pub sha: Option<String>,
    pub author: Option<IssueUser>,
    pub reviewers: Vec<IssueUser>,
    pub labels: Vec<IssueLabel>,
    pub comments_count: u64,
    pub created_at: String,
    pub updated_at: Option<String>,
    pub web_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestComment {
    pub id: u64,
    pub discussion_id: Option<String>,
    pub author: Option<IssueUser>,
    pub author_association: Option<String>,
    pub body: String,
    pub created_at: String,
    pub updated_at: Option<String>,
    pub web_url: Option<String>,
    pub system: bool,
    pub resolvable: bool,
    pub resolved: bool,
    pub file_path: Option<String>,
    pub line: Option<u64>,
    pub old_line: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestDiscussion {
    pub id: String,
    pub individual_note: bool,
    pub can_reply: bool,
    pub notes: Vec<PullRequestComment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestDetail {
    pub pull_request: PullRequestSummary,
    pub body: String,
    pub discussions: Vec<PullRequestDiscussion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestPage {
    pub items: Vec<PullRequestSummary>,
    pub next_page: Option<u32>,
}

/// Normalizes a PR/MR state filter into `"open"`, `"merged"`, `"closed"`, or `"all"`.
pub fn normalize_pr_query_state(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "merged" => "merged",
        "closed" => "closed",
        "all" => "all",
        _ => "open",
    }
}

/// Normalizes a provider's PR/MR state (taking `merged` / `merged_at` into account).
pub fn normalize_pr_state(raw: &str, merged: bool) -> String {
    if merged {
        return "merged".into();
    }
    match raw.trim().to_ascii_lowercase().as_str() {
        "open" | "opened" => "open".into(),
        "merged" => "merged".into(),
        "closed" => "closed".into(),
        other => other.into(),
    }
}

/// Parses an optional branch filter with `"source:"` or `"target:"` prefix.
pub fn parse_branch_filter(raw: &str) -> (Option<&str>, Option<&str>, Option<&str>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None, None);
    }
    if let Some(rest) = trimmed.strip_prefix("source:") {
        let name = rest.trim();
        return ((!name.is_empty()).then_some(name), None, None);
    }
    if let Some(rest) = trimmed.strip_prefix("target:") {
        let name = rest.trim();
        return (None, (!name.is_empty()).then_some(name), None);
    }
    (None, None, Some(trimmed))
}

/// Checks whether a summary matches a branch filter (supports `source:`, `target:`, or either).
pub fn matches_branch_filter(summary: &PullRequestSummary, raw_filter: &str) -> bool {
    let (src, dst, any) = parse_branch_filter(raw_filter);
    if let Some(name) = src {
        return summary.source_branch.eq_ignore_ascii_case(name);
    }
    if let Some(name) = dst {
        return summary.target_branch.eq_ignore_ascii_case(name);
    }
    if let Some(name) = any {
        return summary.source_branch.eq_ignore_ascii_case(name)
            || summary.target_branch.eq_ignore_ascii_case(name);
    }
    true
}

/// Whether the query narrows the list by anything besides its state.
pub fn has_local_filter(query: &PullRequestQuery) -> bool {
    [&query.search, &query.author, &query.reviewer, &query.branch]
        .iter()
        .any(|value| !value.trim().is_empty())
}

/// Applies the search, author, reviewer, and branch filters, for providers whose API cannot.
pub fn matches_query(item: &PullRequestSummary, query: &PullRequestQuery) -> bool {
    let search_lc = query.search.trim().to_ascii_lowercase();
    let author_lc = query.author.trim().to_ascii_lowercase();
    let reviewer_lc = query.reviewer.trim().to_ascii_lowercase();
    if !author_lc.is_empty()
        && !item
            .author
            .as_ref()
            .is_some_and(|u| u.username.to_ascii_lowercase() == author_lc)
    {
        return false;
    }
    if reviewer_lc == "__none__" && !item.reviewers.is_empty() {
        return false;
    }
    if !reviewer_lc.is_empty()
        && reviewer_lc != "__none__"
        && !item
            .reviewers
            .iter()
            .any(|u| u.username.to_ascii_lowercase() == reviewer_lc)
    {
        return false;
    }
    if !matches_branch_filter(item, &query.branch) {
        return false;
    }
    if !search_lc.is_empty() {
        let reviewers = item
            .reviewers
            .iter()
            .map(|r| r.username.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let labels = item
            .labels
            .iter()
            .map(|l| l.name.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let hay = format!(
            "#{} !{} {} {} {} {} {} {} {}",
            item.number,
            item.number,
            item.title,
            item.source_branch,
            item.target_branch,
            item.author
                .as_ref()
                .map(|u| u.username.as_str())
                .unwrap_or(""),
            item.author
                .as_ref()
                .and_then(|u| u.name.as_deref())
                .unwrap_or(""),
            reviewers,
            labels,
        )
        .to_ascii_lowercase();
        if !hay.contains(&search_lc) {
            return false;
        }
    }
    true
}

/// Validates and returns a trimmed non-empty comment body, preserving internal formatting/newlines.
pub fn validate_comment_body(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    Some(raw.to_owned())
}

/// Wraps a flat list of comments (GitHub / Forgejo) into single-note discussions.
pub fn flat_comments_to_discussions(comments: Vec<PullRequestComment>) -> Vec<PullRequestDiscussion> {
    comments
        .into_iter()
        .filter(|c| !c.system)
        .map(|comment| PullRequestDiscussion {
            id: comment.id.to_string(),
            individual_note: true,
            can_reply: false,
            notes: vec![comment],
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_summary(src: &str, dst: &str) -> PullRequestSummary {
        PullRequestSummary {
            number: 1,
            title: "Sample".into(),
            state: "open".into(),
            draft: false,
            source_branch: src.into(),
            target_branch: dst.into(),
            source_project_id: None,
            target_project_id: None,
            sha: None,
            author: None,
            reviewers: vec![],
            labels: vec![],
            comments_count: 0,
            created_at: "2026-12-20T00:00:00Z".into(),
            updated_at: None,
            web_url: "https://gitlab.com/org/repo/-/merge_requests/1".into(),
        }
    }

    #[test]
    fn normalizes_pr_states_and_queries() {
        assert_eq!(normalize_pr_query_state("open"), "open");
        assert_eq!(normalize_pr_query_state("MERGED"), "merged");
        assert_eq!(normalize_pr_query_state("closed"), "closed");
        assert_eq!(normalize_pr_query_state("all"), "all");
        assert_eq!(normalize_pr_query_state("other"), "open");

        assert_eq!(normalize_pr_state("opened", false), "open");
        assert_eq!(normalize_pr_state("closed", true), "merged");
        assert_eq!(normalize_pr_state("closed", false), "closed");
        assert_eq!(normalize_pr_state("merged", false), "merged");
    }

    #[test]
    fn matches_branch_filters() {
        let summary = sample_summary("feat/mr-comments", "main");
        assert!(matches_branch_filter(&summary, ""));
        assert!(matches_branch_filter(&summary, "source:feat/mr-comments"));
        assert!(!matches_branch_filter(&summary, "source:main"));
        assert!(matches_branch_filter(&summary, "target:main"));
        assert!(!matches_branch_filter(&summary, "target:feat/mr-comments"));
        assert!(matches_branch_filter(&summary, "feat/mr-comments"));
        assert!(matches_branch_filter(&summary, "main"));
        assert!(!matches_branch_filter(&summary, "develop"));
    }

    #[test]
    fn validates_comment_body_and_wraps_flat_comments() {
        assert!(validate_comment_body("   \n\t  ").is_none());
        assert_eq!(
            validate_comment_body("  line 1\n  line 2  ").as_deref(),
            Some("  line 1\n  line 2  ")
        );

        let discussions = flat_comments_to_discussions(vec![
            PullRequestComment {
                id: 10,
                discussion_id: None,
                author: None,
                author_association: None,
                body: "Hello".into(),
                created_at: "2026-12-20T00:00:00Z".into(),
                updated_at: None,
                web_url: None,
                system: false,
                resolvable: false,
                resolved: false,
                file_path: None,
                line: None,
                old_line: None,
            },
            PullRequestComment {
                id: 11,
                discussion_id: None,
                author: None,
                author_association: None,
                body: "assigned".into(),
                created_at: "2026-12-20T00:01:00Z".into(),
                updated_at: None,
                web_url: None,
                system: true,
                resolvable: false,
                resolved: false,
                file_path: None,
                line: None,
                old_line: None,
            },
        ]);
        assert_eq!(discussions.len(), 1);
        assert_eq!(discussions[0].id, "10");
        assert!(!discussions[0].can_reply);
    }
}
