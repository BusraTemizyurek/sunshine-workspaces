//! Namespace metrics from the running totals; never reads messages.

use std::collections::HashMap;

use indexmap::IndexMap;
use serde_json::{json, Value};

use crate::aggregates::DayBucket;
use crate::jsutil::locale_cmp;
use crate::store::Store;
use crate::time::iso;
use crate::types::WorkspaceState;
use crate::usage::{merge_models, merge_tools, round4, round_usd};
use crate::CoreResult;

const DAY_MS: i64 = 86_400_000;
const MAX_WORKSPACES: usize = 200;

/// Mean, nearest-rank p50/p95 and max; all zero when empty.
pub fn distribution(values: &[f64]) -> Value {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = sorted.len();
    if n == 0 {
        return json!({ "count": 0, "avg": 0, "p50": 0, "p95": 0, "max": 0 });
    }
    let rank = |q: f64| sorted[((q * n as f64).ceil() as usize).max(1) - 1];
    json!({
        "count": n,
        "avg": round4(sorted.iter().sum::<f64>() / n as f64),
        "p50": rank(0.5),
        "p95": rank(0.95),
        "max": sorted[n - 1],
    })
}

fn state_group(s: WorkspaceState) -> Option<&'static str> {
    match s {
        WorkspaceState::Hibernated | WorkspaceState::Hibernating | WorkspaceState::Resuming => {
            Some("hibernated")
        }
        WorkspaceState::Failed => Some("failed"),
        WorkspaceState::Terminating | WorkspaceState::Terminated => None,
        _ => Some("running"),
    }
}

struct PerKey {
    messages: f64,
    failed: f64,
    metered: f64,
    nano_aiu: f64,
    tokens: f64,
    cost_usd: f64,
    costed: f64,
    last_message_at: String,
}

/// Rolls up a namespace's finished messages created in the last `days` UTC
/// days (today included), from the running totals the store keeps.
pub async fn namespace_metrics(store: &Store, ns: &str, days: i64, now: i64) -> CoreResult<Value> {
    let today = now.div_euclid(DAY_MS) * DAY_MS;
    let from = today - (days - 1) * DAY_MS;
    let dates: Vec<String> = (0..days)
        .map(|i| iso(from + i * DAY_MS)[..10].to_string())
        .collect();
    let agg = store.aggregates.read(ns, &dates).await?;
    let counts = store.states(ns).await?;

    let mut states: IndexMap<&str, f64> = [
        ("total", 0.0),
        ("running", 0.0),
        ("hibernated", 0.0),
        ("failed", 0.0),
    ]
    .into_iter()
    .collect();
    for (state, n) in &counts {
        if let Some(g) = state_group(*state) {
            if *n != 0.0 {
                states["total"] += n;
                states[g] += n;
            }
        }
    }

    let mut sum = DayBucket::default();
    for d in agg.days.iter().flatten() {
        sum.messages += d.messages;
        sum.done += d.done;
        sum.failed += d.failed;
        sum.metered += d.metered;
        sum.nano_aiu += d.nano_aiu;
        sum.premium_requests += d.premium_requests;
        sum.tokens = sum.tokens.add(&d.tokens);
        sum.llm_calls += d.llm_calls;
        sum.tool_calls += d.tool_calls;
        sum.tool_failures += d.tool_failures;
        sum.errors += d.errors;
        sum.active_ms += d.active_ms;
        sum.cost_usd += d.cost_usd;
        sum.costed += d.costed;
        sum.models.extend(d.models.iter().cloned());
        sum.tools.extend(d.tools.iter().cloned());
    }

    let mut per_key: IndexMap<String, PerKey> = IndexMap::new();
    let mut day_keys: HashMap<String, f64> = HashMap::new();
    for wd in &agg.workspace_days {
        *day_keys.entry(wd.date.clone()).or_insert(0.0) += 1.0;
        let d = &wd.day;
        match per_key.get_mut(&wd.key) {
            Some(w) => {
                w.messages += d.messages;
                w.failed += d.failed;
                w.metered += d.metered;
                w.nano_aiu += d.nano_aiu;
                w.tokens += d.tokens;
                w.cost_usd += d.cost_usd;
                w.costed += d.costed;
                if locale_cmp(&d.last_message_at, &w.last_message_at).is_gt() {
                    w.last_message_at = d.last_message_at.clone();
                }
            }
            None => {
                per_key.insert(
                    wd.key.clone(),
                    PerKey {
                        messages: d.messages,
                        failed: d.failed,
                        metered: d.metered,
                        nano_aiu: d.nano_aiu,
                        tokens: d.tokens,
                        cost_usd: d.cost_usd,
                        costed: d.costed,
                        last_message_at: d.last_message_at.clone(),
                    },
                );
            }
        }
    }
    // Workspaces that no longer exist still count in totals, not per workspace.
    let mut live = vec![];
    for key in per_key.keys() {
        if let Some(w) = store.get_workspace(ns, key).await? {
            live.push((key.clone(), w.value));
        }
    }

    struct Row {
        key: String,
        state: WorkspaceState,
        messages: f64,
        failed: f64,
        aic: f64,
        tokens: f64,
        cost_usd: Option<f64>,
        last_message_at: String,
    }
    let mut by_workspace = vec![];
    let (mut p_aic, mut p_tokens, mut p_messages, mut p_cost) = (vec![], vec![], vec![], vec![]);
    for (key, workspace) in &live {
        let w = &per_key[key];
        let row = Row {
            key: key.clone(),
            state: workspace.state,
            messages: w.messages,
            failed: w.failed,
            aic: round4(w.nano_aiu / 1e9),
            tokens: w.tokens,
            cost_usd: (w.costed != 0.0).then(|| round_usd(w.cost_usd)),
            last_message_at: w.last_message_at.clone(),
        };
        if let Some(c) = row.cost_usd {
            p_cost.push(c);
        }
        if w.metered != 0.0 {
            p_aic.push(row.aic);
            p_tokens.push(row.tokens);
            p_messages.push(row.messages);
        }
        by_workspace.push(row);
    }
    by_workspace.sort_by(|a, b| {
        b.aic
            .partial_cmp(&a.aic)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                b.cost_usd
                    .unwrap_or(0.0)
                    .partial_cmp(&a.cost_usd.unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(
                b.messages
                    .partial_cmp(&a.messages)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then_with(|| locale_cmp(&a.key, &b.key))
    });
    by_workspace.truncate(MAX_WORKSPACES);

    // Claude Code namespaces report USD cost; the fields are absent otherwise.
    let usd = sum.costed != 0.0;
    let finished = sum.done + sum.failed;
    let from_iso = iso(from);
    let daily: Vec<Value> = dates
        .iter()
        .enumerate()
        .map(|(i, date)| {
            let d = agg.days[i].as_ref();
            let mut day = json!({
                "date": date,
                "messages": d.map_or(0.0, |d| d.messages),
                "workspaces": day_keys.get(date).copied().unwrap_or(0.0),
                "aic": round4(d.map_or(0.0, |d| d.nano_aiu) / 1e9),
                "tokens": d.map_or(0.0, |d| d.tokens.input + d.tokens.output),
                "failed": d.map_or(0.0, |d| d.failed),
            });
            if usd {
                day["costUsd"] = json!(round_usd(d.map_or(0.0, |d| d.cost_usd)));
            }
            day
        })
        .collect();
    let mut out = json!({
        "range": { "from": from_iso, "to": iso(now), "days": days },
        "workspaces": states,
        "totals": {
            "workspaces": live.len(),
            "messages": sum.messages,
            "done": sum.done,
            "failed": sum.failed,
            "metered": sum.metered,
            "aic": round4(sum.nano_aiu / 1e9),
            "premiumRequests": round4(sum.premium_requests),
            "tokens": sum.tokens,
            "cacheHitRate": if sum.tokens.input != 0.0 { json!((sum.tokens.cache_read / sum.tokens.input).min(1.0)) } else { Value::Null },
            "llmCalls": sum.llm_calls,
            "toolCalls": sum.tool_calls,
            "toolFailures": sum.tool_failures,
            "errors": sum.errors,
            "activeMs": sum.active_ms,
            "successRate": if finished != 0.0 { json!(sum.done / finished) } else { Value::Null },
        },
        "perWorkspace": {
            "aic": distribution(&p_aic),
            "tokens": distribution(&p_tokens),
            "messages": distribution(&p_messages),
        },
        "daily": daily,
        "byModel": merge_models(sum.models, 8),
        "byTool": merge_tools(sum.tools, 32),
        "byWorkspace": by_workspace.iter().map(|r| {
            let mut w = json!({
                "key": r.key,
                "state": r.state,
                "messages": r.messages,
                "failed": r.failed,
                "aic": r.aic,
                "tokens": r.tokens,
                "lastMessageAt": r.last_message_at,
            });
            if let Some(c) = r.cost_usd {
                w["costUsd"] = json!(c);
            }
            w
        }).collect::<Vec<_>>(),
        "errors": agg.errors.iter().filter(|e| e.created_at >= from_iso).map(|e| json!({
            "key": e.key,
            "messageId": e.message_id,
            "at": e.at,
            "error": e.error,
        })).collect::<Vec<_>>(),
    });
    if usd {
        out["totals"]["costUsd"] = json!(round_usd(sum.cost_usd));
        out["perWorkspace"]["costUsd"] = distribution(&p_cost);
    }
    Ok(out)
}
