//! One message's usage, computed from its session events: Copilot CLI events
//! or Claude Code session records.

use std::cmp::Ordering;
use std::collections::HashMap;

use serde_json::{Map, Value};
use ws_store::js::{round as js_round, slice16};

use crate::jsutil::{locale_cmp, num, obj, str};
use crate::latency::{empty_latency, merge_latency, observe};
use crate::time::parse_f;
use crate::types::{LlmUsage, MessageUsage, ModelUsage, TokenCounts, ToolUsage};

const MAX_MODELS: usize = 8;
const MAX_TOOLS: usize = 32;
const OTHER: &str = "other";

/// A parsed session-log event: a JSON object with a string `type`.
pub type SessionEvent = Value;

pub fn event_type(e: &SessionEvent) -> &str {
    e.get("type").and_then(Value::as_str).unwrap_or("")
}

pub fn event_data(e: &SessionEvent) -> Map<String, Value> {
    obj(e.get("data")).cloned().unwrap_or_default()
}

pub fn event_at(e: &SessionEvent) -> f64 {
    parse_f(e.get("timestamp").and_then(Value::as_str).unwrap_or(""))
}

pub fn parse_event(line: &str) -> Option<SessionEvent> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v.as_object()?.get("type")?.is_string() {
        Some(v)
    } else {
        None
    }
}

/// A tool call failed: `success: false`, or a shell command exited non-zero.
pub fn tool_failed(data: &Map<String, Value>) -> bool {
    data.get("success") == Some(&Value::Bool(false))
        || num(obj(data.get("shellExecution")).and_then(|s| s.get("exitCode"))).unwrap_or(0.0)
            != 0.0
}

trait Named: Clone {
    fn name(&self) -> &str;
    fn merge(&self, b: &Self) -> Self;
    fn other(&self) -> Self;
}

impl Named for ModelUsage {
    fn name(&self) -> &str {
        &self.model
    }
    fn merge(&self, b: &Self) -> Self {
        ModelUsage {
            model: self.model.clone(),
            calls: self.calls + b.calls,
            tokens: self.tokens.add(&b.tokens),
            nano_aiu: self.nano_aiu + b.nano_aiu,
            latency: merge_latency(&self.latency, &b.latency),
        }
    }
    fn other(&self) -> Self {
        ModelUsage {
            model: OTHER.into(),
            ..self.clone()
        }
    }
}

impl Named for ToolUsage {
    fn name(&self) -> &str {
        &self.tool
    }
    fn merge(&self, b: &Self) -> Self {
        ToolUsage {
            tool: self.tool.clone(),
            calls: self.calls + b.calls,
            failures: self.failures + b.failures,
            latency: merge_latency(&self.latency, &b.latency),
        }
    }
    fn other(&self) -> Self {
        ToolUsage {
            tool: OTHER.into(),
            ..self.clone()
        }
    }
}

fn capped<T: Named>(items: Vec<T>, max: usize, order: impl Fn(&T, &T) -> Ordering) -> Vec<T> {
    let mut names: Vec<String> = vec![];
    let mut by_name: HashMap<String, T> = HashMap::new();
    for item in items {
        let n = item.name().to_string();
        match by_name.get(&n) {
            Some(e) => {
                let m = e.merge(&item);
                by_name.insert(n, m);
            }
            None => {
                names.push(n.clone());
                by_name.insert(n, item);
            }
        }
    }
    let mut sorted: Vec<T> = names
        .into_iter()
        .map(|n| by_name.remove(&n).unwrap())
        .collect();
    sorted.sort_by(&order);
    if sorted.len() <= max {
        return sorted;
    }
    let mut kept = vec![];
    let mut rest = vec![];
    for t in sorted {
        if t.name() != OTHER && kept.len() < max - 1 {
            kept.push(t);
        } else {
            rest.push(t);
        }
    }
    let mut merged = rest[0].other();
    for t in &rest[1..] {
        merged = merged.merge(t);
    }
    kept.push(merged);
    kept
}

fn by_desc(a: f64, b: f64) -> Ordering {
    b.partial_cmp(&a).unwrap_or(Ordering::Equal)
}

/// Merges models by name: at most `max`, by nanoAiu then calls, the rest as `other`.
pub fn merge_models(models: Vec<ModelUsage>, max: usize) -> Vec<ModelUsage> {
    capped(models, max, |a, b| {
        by_desc(a.nano_aiu, b.nano_aiu).then_with(|| by_desc(a.calls, b.calls))
    })
}

/// Merges tools by name: at most `max`, by calls, the rest as `other`.
pub fn merge_tools(tools: Vec<ToolUsage>, max: usize) -> Vec<ToolUsage> {
    capped(tools, max, |a, b| {
        by_desc(a.calls, b.calls).then_with(|| locale_cmp(&a.tool, &b.tool))
    })
}

pub fn round4(n: f64) -> f64 {
    js_round(n * 1e4) / 1e4
}

/// Tools that start a Claude Code sub-agent.
const CLAUDE_SUBAGENT_TOOLS: [&str; 2] = ["Task", "Agent"];

/// Whether `e` is a Claude Code session record (`user`/`assistant` with a
/// `message`, or `cost-state`) rather than a Copilot event.
pub(crate) fn is_claude(e: &SessionEvent) -> bool {
    match event_type(e) {
        "user" | "assistant" => e.get("message").is_some_and(Value::is_object),
        "cost-state" => true,
        _ => false,
    }
}

/// One message's usage from Claude Code session records. Each API response is
/// written as one record per content block, all with the response's `usage`, so
/// tokens and calls count each `message.id` once (its last record wins). Claude's
/// `input_tokens` leaves out cached input, which is added back so `input` means
/// all input, as for Copilot. The first call of the turn answers the user, the
/// rest are the agent's. `cost-state` holds the session's running total;
/// `cost_usd` is filled in by the caller, which knows the previous total.
fn build_claude_usage(events: &[SessionEvent]) -> MessageUsage {
    let mut order: Vec<String> = vec![];
    let mut calls_by_id: HashMap<String, (String, TokenCounts)> = HashMap::new();
    let mut tools = vec![];
    let mut started: HashMap<String, (String, f64)> = HashMap::new();
    let (mut tool_calls, mut tool_failures, mut subagents, mut errors) = (0.0, 0.0, 0.0, 0.0);
    let mut session_cost: Option<f64> = None;
    let mut version: Option<String> = None;

    for event in events {
        let at = event_at(event);
        if let Some(v) = str(event.get("version")) {
            version = Some(slice16(v, 32).to_string());
        }
        let message = obj(event.get("message"));
        let blocks: Vec<&Map<String, Value>> = message
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).collect())
            .unwrap_or_default();
        match event_type(event) {
            "cost-state" => {
                if let Some(c) = num(event.get("totalCostUSD")) {
                    session_cost = Some(c);
                }
            }
            "assistant" => {
                if event.get("isApiErrorMessage") == Some(&Value::Bool(true)) {
                    errors += 1.0;
                    continue;
                }
                let m = message.expect("is_claude checked the message");
                if let (Some(id), Some(u)) = (str(m.get("id")), obj(m.get("usage"))) {
                    let n = |k: &str| num(u.get(k)).unwrap_or(0.0);
                    let t = TokenCounts {
                        input: n("input_tokens")
                            + n("cache_read_input_tokens")
                            + n("cache_creation_input_tokens"),
                        output: n("output_tokens"),
                        cache_read: n("cache_read_input_tokens"),
                        cache_write: n("cache_creation_input_tokens"),
                        reasoning: 0.0,
                    };
                    let model = str(m.get("model")).unwrap_or("unknown").to_string();
                    if !calls_by_id.contains_key(id) {
                        order.push(id.into());
                    }
                    calls_by_id.insert(id.into(), (model, t));
                }
                for b in blocks
                    .iter()
                    .filter(|b| b.get("type") == Some(&json_str("tool_use")))
                {
                    let name = str(b.get("name")).unwrap_or("unknown");
                    if CLAUDE_SUBAGENT_TOOLS.contains(&name) {
                        subagents += 1.0;
                    }
                    if let Some(id) = str(b.get("id")) {
                        started.insert(id.into(), (name.into(), at));
                    }
                }
            }
            "user" => {
                for b in blocks
                    .iter()
                    .filter(|b| b.get("type") == Some(&json_str("tool_result")))
                {
                    let start = started.remove(str(b.get("tool_use_id")).unwrap_or(""));
                    let failed = b.get("is_error") == Some(&Value::Bool(true));
                    tool_calls += 1.0;
                    if failed {
                        tool_failures += 1.0;
                    }
                    let ms = match &start {
                        Some((_, s)) if at.is_finite() && s.is_finite() => (at - s).max(0.0),
                        _ => 0.0,
                    };
                    tools.push(ToolUsage {
                        tool: start.map(|(n, _)| n).unwrap_or_else(|| "unknown".into()),
                        calls: 1.0,
                        failures: if failed { 1.0 } else { 0.0 },
                        latency: observe(&empty_latency(), ms),
                    });
                }
            }
            _ => {}
        }
    }

    let mut tokens = TokenCounts::default();
    let mut models = vec![];
    for id in &order {
        let (model, t) = &calls_by_id[id];
        tokens = tokens.add(t);
        models.push(ModelUsage {
            model: model.clone(),
            calls: 1.0,
            tokens: t.clone(),
            nano_aiu: 0.0,
            latency: empty_latency(),
        });
    }
    let calls = order.len() as f64;
    MessageUsage {
        aic: 0.0,
        nano_aiu: 0.0,
        premium_requests: 0.0,
        tokens,
        llm: LlmUsage {
            calls,
            user_calls: calls.min(1.0),
            agent_calls: (calls - 1.0).max(0.0),
            latency: empty_latency(),
        },
        models: merge_models(models, MAX_MODELS),
        tools: merge_tools(tools, MAX_TOOLS),
        tool_calls,
        tool_failures,
        subagents,
        errors,
        aborted: false,
        copilot_version: None,
        cost_usd: None,
        session_cost_usd: session_cost,
        claude_version: version,
    }
}

fn json_str(s: &str) -> Value {
    Value::String(s.into())
}

/// A Claude message's own cost: its session total less the largest total of the
/// workspace's earlier messages. A total below that means the session started
/// over, so it is the message's own.
pub fn claude_cost(session_total: f64, earlier: impl Iterator<Item = f64>) -> f64 {
    let prev = earlier.fold(0.0, f64::max);
    round_usd(if session_total >= prev {
        session_total - prev
    } else {
        session_total
    })
}

pub fn round_usd(n: f64) -> f64 {
    js_round(n * 1e6) / 1e6
}

/// Computes one message's usage from its session events (the lines after its
/// turn marker). Returns `None` when there are no events.
pub fn build_usage(events: &[SessionEvent]) -> Option<MessageUsage> {
    if events.is_empty() {
        return None;
    }
    if events.iter().any(is_claude) {
        return Some(build_claude_usage(events));
    }
    let mut tokens = TokenCounts::default();
    let (mut nano_aiu, mut premium, mut calls, mut user_calls, mut agent_calls) =
        (0.0, 0.0, 0.0, 0.0, 0.0);
    let mut latency = empty_latency();
    let mut models = vec![];
    let mut tools = vec![];
    let mut started: HashMap<String, (String, f64)> = HashMap::new();
    let (mut tool_calls, mut tool_failures, mut subagents, mut errors) = (0.0, 0.0, 0.0, 0.0);
    let mut aborted = false;
    let mut copilot_version: Option<String> = None;

    for event in events {
        let data = event_data(event);
        let at = event_at(event);
        match event_type(event) {
            "session.start" | "session.resume" => {
                if let Some(v) = str(data.get("copilotVersion")) {
                    copilot_version = Some(slice16(v, 32).to_string());
                }
            }
            "session.usage_record" => {
                let Some(u) = obj(data.get("usage")) else {
                    continue;
                };
                let n = |k: &str| num(u.get(k)).unwrap_or(0.0);
                let t = TokenCounts {
                    input: n("inputTokens"),
                    output: n("outputTokens"),
                    cache_read: n("cacheReadTokens"),
                    cache_write: n("cacheWriteTokens"),
                    reasoning: n("reasoningTokens"),
                };
                let nano = num(obj(u.get("copilotUsage")).and_then(|c| c.get("totalNanoAiu")))
                    .unwrap_or(0.0);
                let ms = n("duration");
                tokens = tokens.add(&t);
                nano_aiu += nano;
                calls += 1.0;
                if u.get("initiator").and_then(Value::as_str) == Some("user") {
                    user_calls += 1.0;
                    premium += n("cost");
                } else {
                    agent_calls += 1.0;
                }
                latency = observe(&latency, ms);
                models.push(ModelUsage {
                    model: str(u.get("model")).unwrap_or("unknown").into(),
                    calls: 1.0,
                    tokens: t,
                    nano_aiu: nano,
                    latency: observe(&empty_latency(), ms),
                });
            }
            "tool.execution_start" => {
                if let Some(id) = str(data.get("toolCallId")) {
                    let name = str(data.get("toolName")).unwrap_or("unknown");
                    started.insert(id.into(), (name.into(), at));
                }
            }
            "tool.execution_complete" => {
                let id = str(data.get("toolCallId")).unwrap_or("");
                let start = started.remove(id);
                let failed = tool_failed(&data);
                tool_calls += 1.0;
                if failed {
                    tool_failures += 1.0;
                }
                let ms = match &start {
                    Some((_, s)) if at.is_finite() && s.is_finite() => at - s,
                    _ => 0.0,
                };
                tools.push(ToolUsage {
                    tool: start
                        .map(|(n, _)| n)
                        .or_else(|| str(data.get("toolName")).map(String::from))
                        .unwrap_or_else(|| "unknown".into()),
                    calls: 1.0,
                    failures: if failed { 1.0 } else { 0.0 },
                    latency: observe(&empty_latency(), ms),
                });
            }
            "subagent.started" => subagents += 1.0,
            "session.error" => errors += 1.0,
            "abort" => {
                aborted = true;
                errors += 1.0;
            }
            _ => {}
        }
    }

    Some(MessageUsage {
        aic: round4(nano_aiu / 1e9),
        nano_aiu,
        premium_requests: round4(premium),
        tokens,
        llm: LlmUsage {
            calls,
            user_calls,
            agent_calls,
            latency,
        },
        models: merge_models(models, MAX_MODELS),
        tools: merge_tools(tools, MAX_TOOLS),
        tool_calls,
        tool_failures,
        subagents,
        errors,
        aborted,
        copilot_version,
        cost_usd: None,
        session_cost_usd: None,
        claude_version: None,
    })
}
