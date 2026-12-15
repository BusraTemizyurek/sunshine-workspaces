//! Model calls, tool calls and sub-agents of one message, as spans.

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use crate::jsutil::{num, obj, str};
use crate::usage::{event_at, event_data, event_type, is_claude, tool_failed, SessionEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanKind {
    Chat,
    Tool,
    Subagent,
}

/// A finished operation reconstructed from session events, timed by event timestamps.
#[derive(Debug, Clone, PartialEq)]
pub struct EventSpan {
    /// `toolCallId` for tools and sub-agents, `chat-N` for model calls.
    pub id: String,
    /// The sub-agent's `toolCallId` when the operation ran inside one.
    pub parent_id: Option<String>,
    pub kind: SpanKind,
    pub name: String,
    pub start_ms: f64,
    pub end_ms: f64,
    pub ok: bool,
    /// Values are strings, numbers or booleans.
    pub attributes: IndexMap<String, Value>,
}

fn parent_of(event: &SessionEvent, data: &Map<String, Value>) -> Option<String> {
    str(data.get("parentToolCallId"))
        .or_else(|| str(event.get("agentId")))
        .map(String::from)
}

/// A model call ends at its `session.usage_record` and starts `duration`
/// earlier; tools and sub-agents pair start and complete events by
/// `toolCallId`. Unpaired starts end at the last event, marked not ok.
pub fn build_spans(events: &[SessionEvent]) -> Vec<EventSpan> {
    if events.iter().any(is_claude) {
        return build_claude_spans(events);
    }
    let mut spans = vec![];
    let mut open: IndexMap<String, EventSpan> = IndexMap::new();
    let mut last = f64::NAN;
    let mut chats = 0;

    for event in events {
        let at = event_at(event);
        if !at.is_finite() {
            continue;
        }
        last = if last.is_finite() { last.max(at) } else { at };
        let data = event_data(event);
        let parent_id = parent_of(event, &data);
        let ty = event_type(event);
        match ty {
            "session.usage_record" => {
                let empty = Map::new();
                let u = obj(data.get("usage")).unwrap_or(&empty);
                let model = str(u.get("model")).unwrap_or("unknown").to_string();
                let ms = num(u.get("duration")).unwrap_or(0.0);
                let n = |k: &str| json!(num(u.get(k)).unwrap_or(0.0));
                let mut attributes = IndexMap::new();
                attributes.insert("gen_ai.operation.name".into(), json!("chat"));
                attributes.insert("gen_ai.request.model".into(), json!(model));
                attributes.insert("gen_ai.usage.input_tokens".into(), n("inputTokens"));
                attributes.insert("gen_ai.usage.output_tokens".into(), n("outputTokens"));
                attributes.insert(
                    "gen_ai.usage.cache_read_tokens".into(),
                    n("cacheReadTokens"),
                );
                if let Some(i) = str(u.get("initiator")) {
                    attributes.insert("copilot.initiator".into(), json!(i));
                }
                if let Some(t) = num(u.get("timeToFirstTokenMs")) {
                    attributes.insert("gen_ai.server.time_to_first_token_ms".into(), json!(t));
                }
                spans.push(EventSpan {
                    id: format!("chat-{chats}"),
                    parent_id,
                    kind: SpanKind::Chat,
                    name: format!("chat {model}"),
                    start_ms: at - ms,
                    end_ms: at,
                    ok: true,
                    attributes,
                });
                chats += 1;
            }
            "tool.execution_start" | "subagent.started" => {
                let Some(id) = str(data.get("toolCallId")) else {
                    continue;
                };
                let tool = ty == "tool.execution_start";
                let name = if tool {
                    str(data.get("toolName"))
                } else {
                    str(data.get("agentName"))
                }
                .unwrap_or("unknown");
                let mut attributes = IndexMap::new();
                if tool {
                    attributes.insert("gen_ai.tool.name".into(), json!(name));
                    attributes.insert("gen_ai.tool.call.id".into(), json!(id));
                } else {
                    attributes.insert("gen_ai.agent.name".into(), json!(name));
                }
                open.insert(
                    format!("{ty}:{id}"),
                    EventSpan {
                        id: id.into(),
                        parent_id,
                        kind: if tool {
                            SpanKind::Tool
                        } else {
                            SpanKind::Subagent
                        },
                        name: if tool {
                            format!("execute_tool {name}")
                        } else {
                            format!("invoke_agent {name}")
                        },
                        start_ms: at,
                        end_ms: at,
                        ok: false,
                        attributes,
                    },
                );
            }
            "tool.execution_complete" | "subagent.completed" | "subagent.failed" => {
                let Some(id) = str(data.get("toolCallId")) else {
                    continue;
                };
                let start_type = if ty == "tool.execution_complete" {
                    "tool.execution_start"
                } else {
                    "subagent.started"
                };
                let Some(mut span) = open.shift_remove(&format!("{start_type}:{id}")) else {
                    continue;
                };
                span.end_ms = at;
                span.ok = if ty == "tool.execution_complete" {
                    !tool_failed(&data)
                } else {
                    ty == "subagent.completed"
                };
                if let Some(code) =
                    num(obj(data.get("shellExecution")).and_then(|s| s.get("exitCode")))
                {
                    span.attributes
                        .insert("process.exit.code".into(), json!(code));
                }
                spans.push(span);
            }
            _ => {}
        }
    }
    for (_, mut span) in open {
        span.end_ms = span.start_ms.max(last);
        spans.push(span);
    }
    spans.sort_by(|a, b| {
        a.start_ms
            .partial_cmp(&b.start_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    spans
}

/// Spans from Claude Code session records. A model call is one API response
/// (`message.id`, written as one record per content block); the records carry
/// no duration, so it starts at the previous record (the request went out after
/// it) and ends at its last record. Tools pair `tool_use` and `tool_result` by
/// `tool_use_id`; `Task`/`Agent` tools are sub-agents. Unpaired calls end at
/// the last record, marked not ok.
fn build_claude_spans(events: &[SessionEvent]) -> Vec<EventSpan> {
    let mut spans = vec![];
    let mut chats: IndexMap<String, EventSpan> = IndexMap::new();
    let mut open: IndexMap<String, EventSpan> = IndexMap::new();
    let (mut prev, mut last) = (f64::NAN, f64::NAN);

    for event in events {
        let at = event_at(event);
        if !at.is_finite() {
            continue;
        }
        last = if last.is_finite() { last.max(at) } else { at };
        let message = obj(event.get("message"));
        let blocks: Vec<&Map<String, Value>> = message
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).collect())
            .unwrap_or_default();
        match event_type(event) {
            "assistant" if event.get("isApiErrorMessage") != Some(&Value::Bool(true)) => {
                let Some(m) = message else { continue };
                let id = str(m.get("id")).unwrap_or("").to_string();
                let model = str(m.get("model")).unwrap_or("unknown");
                let n = chats.len();
                let chat = chats.entry(id).or_insert_with(|| {
                    let mut attributes = IndexMap::new();
                    attributes.insert("gen_ai.operation.name".into(), json!("chat"));
                    attributes.insert("gen_ai.request.model".into(), json!(model));
                    EventSpan {
                        id: format!("chat-{n}"),
                        parent_id: None,
                        kind: SpanKind::Chat,
                        name: format!("chat {model}"),
                        start_ms: if prev.is_finite() { prev } else { at },
                        end_ms: at,
                        ok: true,
                        attributes,
                    }
                });
                chat.end_ms = at;
                if let Some(u) = obj(m.get("usage")) {
                    let n = |k: &str| num(u.get(k)).unwrap_or(0.0);
                    let cache_read = n("cache_read_input_tokens");
                    let input = n("input_tokens") + cache_read + n("cache_creation_input_tokens");
                    for (k, v) in [
                        ("gen_ai.usage.input_tokens", input),
                        ("gen_ai.usage.output_tokens", n("output_tokens")),
                        ("gen_ai.usage.cache_read_tokens", cache_read),
                    ] {
                        chat.attributes.insert(k.into(), json!(v));
                    }
                }
                for b in blocks
                    .iter()
                    .filter(|b| b.get("type") == Some(&json!("tool_use")))
                {
                    let Some(id) = str(b.get("id")) else { continue };
                    let name = str(b.get("name")).unwrap_or("unknown");
                    let subagent = ["Task", "Agent"].contains(&name);
                    let mut attributes = IndexMap::new();
                    if subagent {
                        let agent = obj(b.get("input"))
                            .and_then(|i| str(i.get("subagent_type")))
                            .unwrap_or(name);
                        attributes.insert("gen_ai.agent.name".into(), json!(agent));
                    } else {
                        attributes.insert("gen_ai.tool.name".into(), json!(name));
                        attributes.insert("gen_ai.tool.call.id".into(), json!(id));
                    }
                    open.insert(
                        id.into(),
                        EventSpan {
                            id: id.into(),
                            parent_id: None,
                            kind: if subagent {
                                SpanKind::Subagent
                            } else {
                                SpanKind::Tool
                            },
                            name: if subagent {
                                format!("invoke_agent {name}")
                            } else {
                                format!("execute_tool {name}")
                            },
                            start_ms: at,
                            end_ms: at,
                            ok: false,
                            attributes,
                        },
                    );
                }
            }
            "user" => {
                for b in blocks
                    .iter()
                    .filter(|b| b.get("type") == Some(&json!("tool_result")))
                {
                    let Some(mut span) =
                        str(b.get("tool_use_id")).and_then(|id| open.shift_remove(id))
                    else {
                        continue;
                    };
                    span.end_ms = at;
                    span.ok = b.get("is_error") != Some(&Value::Bool(true));
                    spans.push(span);
                }
            }
            _ => {}
        }
        prev = at;
    }
    spans.extend(chats.into_values());
    for (_, mut span) in open {
        span.end_ms = span.start_ms.max(last);
        spans.push(span);
    }
    spans.sort_by(|a, b| {
        a.start_ms
            .partial_cmp(&b.start_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    spans
}
