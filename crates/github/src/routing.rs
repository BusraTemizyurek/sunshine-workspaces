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

pub(crate) struct Route {
    pub key: String,
    pub start: bool,
    pub terminate: bool,
}

/// A `ws/` head routes to its branch's workspace; any other PR gets its own.
fn pr_key(repo: &Repo, n: u64, head: &str) -> String {
    branch_key(head).unwrap_or_else(|| format!("gh:{}:pr:{n}", repo.repo))
}

fn pr_route(repo: &Repo, n: u64, head: &str, closed: bool, merged: bool) -> Route {
    let own = branch_key(head).is_none();
    Route {
        key: pr_key(repo, n, head),
        start: true,
        // A ws/ branch belongs to an issue workspace that may open another PR.
        terminate: merged || (closed && own),
    }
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
    match (event, action) {
        ("issues", "labeled" | "opened" | "closed") | ("issue_comment", "created") => {
            let n = number(payload, "/issue/number")?;
            if event == "issue_comment" && payload.pointer("/issue/pull_request").is_some() {
                let token = integration.github.token(&repo.repo).await?;
                let head = integration.github.head_ref(&repo.repo, n, &token).await?;
                return Ok(vec![pr_route(repo, n, &head, false, false)]);
            }
            Ok(vec![Route {
                key: format!("gh:{}:issue:{n}", repo.repo),
                start: true,
                terminate: event == "issues" && action == "closed",
            }])
        }
        ("pull_request", "opened" | "synchronize" | "closed")
        | ("pull_request_review", "submitted")
        | ("pull_request_review_comment", "created") => {
            let n = number(payload, "/pull_request/number")?;
            let head = payload
                .pointer("/pull_request/head/ref")
                .and_then(Value::as_str)
                .ok_or(Error::Invalid("missing PR head ref"))?;
            let closed = event == "pull_request" && action == "closed";
            let merged = closed
                && payload
                    .pointer("/pull_request/merged")
                    .and_then(Value::as_bool)
                    == Some(true);
            Ok(vec![pr_route(repo, n, head, closed, merged)])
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
                keys.insert(pr_key(repo, n, &head));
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
