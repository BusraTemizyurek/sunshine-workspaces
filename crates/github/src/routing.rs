use std::collections::BTreeSet;

use serde_json::Value;

use crate::{config::Repo, Error, Integration, Result};

pub fn branch_key(branch: &str) -> Option<String> {
    let parts: Vec<_> = branch.strip_prefix("ws/")?.split('/').collect();
    let length = match *parts.first()? {
        "gh" => 5,
        "jira" | "mcp" => 2,
        _ => return None,
    };
    if parts.len() < length
        || parts[..length].iter().any(|s| {
            s.is_empty()
                || *s == "."
                || *s == ".."
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
        || (parts[0] == "gh"
            && (parts[3] != "issue" || parts[4].parse::<u64>().ok().filter(|n| *n > 0).is_none()))
    {
        return None;
    }
    let key = if parts[0] == "gh" {
        format!("gh:{}/{}:issue:{}", parts[1], parts[2], parts[4])
    } else {
        format!("{}:{}", parts[0], parts[1])
    };
    (key.len() <= 256).then_some(key)
}

fn mention(body: &str, slug: &str) -> bool {
    let body = body.to_ascii_lowercase();
    let target = format!("@{}", slug.to_ascii_lowercase());
    body.match_indices(&target).any(|(start, _)| {
        let username = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
        (start == 0 || !username(body.as_bytes()[start - 1]) && body.as_bytes()[start - 1] != b'@')
            && body
                .as_bytes()
                .get(start + target.len())
                .is_none_or(|b| !username(*b))
    })
}

pub(crate) struct Route {
    pub key: String,
    pub start: bool,
    pub terminate: bool,
}

fn pr_route(head: &str, terminate: bool) -> Option<Route> {
    branch_key(head).map(|key| Route {
        key,
        start: true,
        terminate,
    })
}

fn number(payload: &Value, pointer: &str) -> Result<u64> {
    payload
        .pointer(pointer)
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or(Error::Invalid("missing positive issue or PR number"))
}

pub(crate) async fn routes(
    integration: &Integration,
    repo: &Repo,
    event: &str,
    payload: &Value,
) -> Result<Vec<Route>> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let start = repo.start(&integration.config.start);
    let is_mention = |pointer: &str| {
        start.mention
            && payload
                .pointer(pointer)
                .and_then(Value::as_str)
                .is_some_and(|body| mention(body, &integration.config.app.slug))
    };
    match (event, action) {
        ("issues", "labeled" | "opened" | "closed") | ("issue_comment", "created") => {
            if event == "issue_comment" && payload.pointer("/issue/pull_request").is_some() {
                let n = number(payload, "/issue/number")?;
                let token = integration.github.token(&repo.repo).await?;
                let head = integration.github.head_ref(&repo.repo, n, &token).await?;
                return Ok(pr_route(&head, false).into_iter().collect());
            }
            let start = (event == "issues"
                && action == "labeled"
                && payload.pointer("/label/name").and_then(Value::as_str)
                    == Some(start.label.as_str()))
                || (event == "issues" && action == "opened" && is_mention("/issue/body"))
                || (event == "issue_comment" && is_mention("/comment/body"));
            if event == "issues" && action != "closed" && !start {
                return Ok(Vec::new());
            }
            let n = number(payload, "/issue/number")?;
            Ok(vec![Route {
                key: format!("gh:{}:issue:{n}", repo.repo),
                start,
                terminate: event == "issues" && action == "closed",
            }])
        }
        ("pull_request", "opened" | "synchronize" | "closed")
        | ("pull_request_review", "submitted")
        | ("pull_request_review_comment", "created") => {
            let head = payload
                .pointer("/pull_request/head/ref")
                .and_then(Value::as_str)
                .ok_or(Error::Invalid("missing PR head ref"))?;
            let terminate = event == "pull_request"
                && action == "closed"
                && payload
                    .pointer("/pull_request/merged")
                    .and_then(Value::as_bool)
                    == Some(true);
            Ok(pr_route(head, terminate).into_iter().collect())
        }
        ("workflow_run", "completed")
            if payload
                .pointer("/workflow_run/conclusion")
                .and_then(Value::as_str)
                == Some("failure") =>
        {
            let token = integration.github.token(&repo.repo).await?;
            let prs = payload
                .pointer("/workflow_run/pull_requests")
                .and_then(Value::as_array);
            let numbers = if let Some(prs) = prs.filter(|prs| !prs.is_empty()) {
                prs.iter()
                    .map(|pr| number(pr, "/number"))
                    .collect::<Result<Vec<_>>>()?
            } else {
                let sha = payload
                    .pointer("/workflow_run/head_sha")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or(Error::Invalid("missing workflow head SHA"))?;
                integration
                    .github
                    .associated_prs(&repo.repo, sha, &token)
                    .await?
            };
            let mut keys = BTreeSet::new();
            for n in numbers.into_iter().collect::<BTreeSet<_>>() {
                let head = integration.github.head_ref(&repo.repo, n, &token).await?;
                if let Some(key) = branch_key(&head) {
                    keys.insert(key);
                }
            }
            Ok(keys
                .into_iter()
                .map(|key| Route {
                    key,
                    start: true,
                    terminate: false,
                })
                .collect())
        }
        _ => Ok(Vec::new()),
    }
}
