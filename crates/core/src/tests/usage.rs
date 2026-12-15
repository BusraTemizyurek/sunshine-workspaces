use serde_json::{json, Value};

use crate::latency::{empty_latency, observe};
use crate::metrics::{box_timeline, stat_pair};
use crate::spans::build_spans;
use crate::time::{iso, parse_f};
use crate::types::{LifecycleEvent, LifecycleKind, LifecycleTrigger, ToolUsage};
use crate::usage::{build_usage, claude_cost, merge_tools};

fn usage_record(ts: &str, usage: Value) -> Value {
    json!({ "type": "session.usage_record", "timestamp": ts, "data": { "usage": usage } })
}

#[test]
fn build_usage_sums_models_and_premium_from_user_calls() {
    let u = build_usage(&[
        json!({ "type": "session.resume", "data": { "copilotVersion": "1.0.122" } }),
        usage_record(
            "2026-01-01T00:00:01Z",
            json!({ "model": "m1", "initiator": "user", "cost": 1, "duration": 900, "inputTokens": 1000,
                "outputTokens": 100, "cacheReadTokens": 800, "cacheWriteTokens": 10, "reasoningTokens": 5,
                "copilotUsage": { "totalNanoAiu": 2_500_000_000u64 } }),
        ),
        usage_record(
            "2026-01-01T00:00:05Z",
            json!({ "model": "m1", "initiator": "agent", "cost": 1, "duration": 4000, "inputTokens": 2000,
                "outputTokens": 50, "cacheReadTokens": 1500, "copilotUsage": { "totalNanoAiu": 123_456_789 } }),
        ),
    ])
    .unwrap();
    assert_eq!(
        (u.aic, u.nano_aiu, u.premium_requests),
        (2.6235, 2_623_456_789.0, 1.0)
    );
    let t = &u.tokens;
    assert_eq!(
        [t.input, t.output, t.cache_read, t.cache_write, t.reasoning],
        [3000.0, 150.0, 2300.0, 10.0, 5.0]
    );
    assert_eq!(
        (u.llm.calls, u.llm.user_calls, u.llm.agent_calls),
        (2.0, 1.0, 1.0)
    );
    assert_eq!(u.copilot_version.as_deref(), Some("1.0.122"));
    let l = &u.llm.latency;
    assert_eq!(
        [l.count, l.min_ms, l.max_ms, l.p50_ms, l.p95_ms],
        [2.0, 900.0, 4000.0, 1000.0, 4000.0]
    );
    assert_eq!(u.models.len(), 1);
    assert_eq!(u.models[0].calls, 2.0);
}

#[test]
fn build_usage_pairs_tools_and_exit_codes() {
    let u = build_usage(&[
        json!({ "type": "tool.execution_start", "timestamp": "2026-01-01T00:00:00.000Z", "data": { "toolCallId": "a", "toolName": "bash" } }),
        json!({ "type": "tool.execution_start", "timestamp": "2026-01-01T00:00:00.000Z", "data": { "toolCallId": "b", "toolName": "view" } }),
        json!({ "type": "tool.execution_complete", "timestamp": "2026-01-01T00:00:01.500Z", "data": { "toolCallId": "a", "success": true, "shellExecution": { "exitCode": 127 } } }),
        json!({ "type": "tool.execution_complete", "timestamp": "2026-01-01T00:00:00.200Z", "data": { "toolCallId": "b", "success": true } }),
        json!({ "type": "subagent.started", "data": { "toolCallId": "c" } }),
        json!({ "type": "abort", "data": {} }),
    ])
    .unwrap();
    assert_eq!(
        (
            u.tool_calls,
            u.tool_failures,
            u.subagents,
            u.errors,
            u.aborted,
            u.llm.calls
        ),
        (2.0, 1.0, 1.0, 1.0, true, 0.0)
    );
    let tools: Vec<_> = u
        .tools
        .iter()
        .map(|t| (t.tool.as_str(), t.calls, t.failures, t.latency.sum_ms))
        .collect();
    assert_eq!(
        tools,
        [("bash", 1.0, 1.0, 1500.0), ("view", 1.0, 0.0, 200.0)]
    );
}

#[test]
fn build_usage_none_without_events() {
    assert!(build_usage(&[]).is_none());
}

#[test]
fn merge_tools_caps_at_32() {
    let tools: Vec<ToolUsage> = (0..40)
        .map(|i| ToolUsage {
            tool: format!("t{i}"),
            calls: (40 - i) as f64,
            failures: 0.0,
            latency: empty_latency(),
        })
        .collect();
    let merged = merge_tools(tools, 32);
    assert_eq!(merged.len(), 32);
    let last = merged.last().unwrap();
    assert_eq!((last.tool.as_str(), last.calls), ("other", 45.0));
}

#[test]
fn latency_bucket_bounds_clamped() {
    let mut l = empty_latency();
    for ms in [100.0, 300.0, 400.0, 70_000.0] {
        l = observe(&l, ms);
    }
    assert_eq!(l.buckets[..2], [1.0, 2.0]);
    assert_eq!(*l.buckets.last().unwrap(), 1.0);
    assert_eq!((l.p50_ms, l.p95_ms), (500.0, 70_000.0));
    assert_eq!(observe(&empty_latency(), 120.0).p50_ms, 120.0);
}

fn event(kind: LifecycleKind, s: &str, f: &str, ok: bool) -> LifecycleEvent {
    LifecycleEvent {
        id: s.into(),
        kind,
        trigger: LifecycleTrigger::Api,
        started_at: s.into(),
        finished_at: f.into(),
        duration_ms: parse_f(f) - parse_f(s),
        ok,
        error: None,
    }
}

#[test]
fn timeline_splits_running_and_hibernated() {
    use LifecycleKind::*;
    let events = [
        event(Create, "2026-01-01T00:00:00Z", "2026-01-01T00:00:02Z", true),
        event(
            Hibernate,
            "2026-01-01T01:00:00Z",
            "2026-01-01T01:00:10Z",
            true,
        ),
        event(
            Resume,
            "2026-01-01T03:00:00Z",
            "2026-01-01T03:00:01Z",
            false,
        ),
        event(Resume, "2026-01-02T01:00:10Z", "2026-01-02T01:00:13Z", true),
    ];
    let segs = box_timeline(
        "2026-01-01T00:00:00Z",
        &events,
        &[
            Some("2026-01-01T00:30:00Z".into()),
            Some("2026-01-02T01:00:20Z".into()),
        ],
        parse_f("2026-01-02T02:00:10Z") as i64,
    );
    assert_eq!(
        segs.iter().map(|s| s.to_json()).collect::<Vec<_>>(),
        vec![
            json!({ "state": "running", "from": "2026-01-01T00:00:00Z", "to": "2026-01-01T01:00:10.000Z", "durationMs": 3_610_000.0, "messages": 1.0 }),
            json!({ "state": "hibernated", "from": "2026-01-01T01:00:10Z", "to": "2026-01-02T01:00:10.000Z", "durationMs": 86_400_000.0, "messages": 0.0 }),
            json!({ "state": "running", "from": "2026-01-02T01:00:10Z", "durationMs": 3_600_000.0, "messages": 1.0 }),
        ]
    );
}

#[test]
fn timeline_starts_at_creation_without_create_event() {
    let segs = box_timeline(
        "2026-01-01T00:00:00Z",
        &[event(
            LifecycleKind::Hibernate,
            "2026-01-01T00:10:00Z",
            "2026-01-01T00:10:00Z",
            true,
        )],
        &[],
        parse_f("2026-01-01T00:20:00Z") as i64,
    );
    assert_eq!(
        segs.iter()
            .map(|s| (s.state, s.duration_ms))
            .collect::<Vec<_>>(),
        [("running", 600_000.0), ("hibernated", 600_000.0)]
    );
}

#[test]
fn stat_pair_median_and_max() {
    use LifecycleKind::*;
    let events = [
        event(Resume, "2026-01-01T00:00:00Z", "2026-01-01T00:00:01Z", true),
        event(Resume, "2026-01-01T00:00:00Z", "2026-01-01T00:00:03Z", true),
        event(
            Resume,
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:09Z",
            false,
        ),
    ];
    assert_eq!(
        ws_store::js::stringify(&stat_pair(&events, Resume)),
        r#"{"count":2,"p50Ms":2000,"maxMs":3000}"#
    );
    assert_eq!(
        ws_store::js::stringify(&stat_pair(&events, Create)),
        r#"{"count":0}"#
    );
}

#[test]
fn spans_nested_and_timed() {
    let t0 = parse_f("2026-01-01T00:00:00Z");
    let at = |ms: i64| iso(t0 as i64 + ms);
    let spans = build_spans(&[
        json!({ "type": "session.usage_record", "timestamp": at(1000), "data": { "usage": { "model": "m", "duration": 800, "inputTokens": 10, "outputTokens": 2, "initiator": "user" } } }),
        json!({ "type": "subagent.started", "timestamp": at(1100), "data": { "toolCallId": "task-1", "agentName": "explore" } }),
        json!({ "type": "tool.execution_start", "timestamp": at(1200), "agentId": "task-1", "data": { "toolCallId": "t1", "toolName": "bash" } }),
        json!({ "type": "tool.execution_complete", "timestamp": at(1500), "data": { "toolCallId": "t1", "success": true, "shellExecution": { "exitCode": 2 } } }),
        json!({ "type": "subagent.completed", "timestamp": at(2000), "data": { "toolCallId": "task-1" } }),
        json!({ "type": "tool.execution_start", "timestamp": at(2100), "data": { "toolCallId": "t2", "toolName": "view" } }),
    ]);
    let got: Vec<_> = spans
        .iter()
        .map(|s| {
            (
                s.name.as_str(),
                s.parent_id.as_deref(),
                s.start_ms - t0,
                s.end_ms - t0,
                s.ok,
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("chat m", None, 200.0, 1000.0, true),
            ("invoke_agent explore", None, 1100.0, 2000.0, true),
            ("execute_tool bash", Some("task-1"), 1200.0, 1500.0, false),
            ("execute_tool view", None, 2100.0, 2100.0, false),
        ]
    );
    let a = &spans[0].attributes;
    assert_eq!(a["gen_ai.request.model"], json!("m"));
    assert_eq!(a["gen_ai.usage.input_tokens"].as_f64(), Some(10.0));
    assert_eq!(a["copilot.initiator"], json!("user"));
    assert_eq!(spans[2].attributes["process.exit.code"].as_f64(), Some(2.0));
}

/// A Claude Code assistant record: one content block of API response `id`.
fn claude_assistant(id: &str, ts: &str, block: Value, usage: Value) -> Value {
    json!({ "type": "assistant", "timestamp": ts, "version": "2.1.347",
        "message": { "id": id, "model": "claude-sonnet-5-5", "role": "assistant",
            "content": [block], "usage": usage } })
}

fn claude_result(id: &str, ts: &str, is_error: bool) -> Value {
    json!({ "type": "user", "timestamp": ts,
        "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": id, "content": "ok", "is_error": is_error }
        ] } })
}

#[test]
fn build_usage_reads_claude_records() {
    let usage = |output: u32| {
        json!({ "input_tokens": 4, "output_tokens": output, "cache_read_input_tokens": 300,
            "cache_creation_input_tokens": 100 })
    };
    let u = build_usage(&[
        json!({ "type": "user", "timestamp": "2026-01-01T00:00:00Z",
            "message": { "role": "user", "content": "hi" } }),
        // One API response written as two records (thinking, then a tool call):
        // counted once, with its last usage.
        claude_assistant(
            "msg_1",
            "2026-01-01T00:00:01Z",
            json!({ "type": "thinking", "thinking": "…" }),
            usage(1),
        ),
        claude_assistant(
            "msg_1",
            "2026-01-01T00:00:01Z",
            json!({ "type": "tool_use", "id": "t1", "name": "Bash", "input": {} }),
            usage(20),
        ),
        claude_result("t1", "2026-01-01T00:00:03.500Z", true),
        claude_assistant(
            "msg_2",
            "2026-01-01T00:00:04Z",
            json!({ "type": "tool_use", "id": "t2", "name": "Task", "input": {} }),
            usage(10),
        ),
        claude_result("t2", "2026-01-01T00:00:09Z", false),
        json!({ "type": "assistant", "isApiErrorMessage": true,
            "message": { "id": "x", "model": "<synthetic>", "content": [] } }),
        json!({ "type": "cost-state", "totalCostUSD": 0.0307 }),
    ])
    .unwrap();
    let t = &u.tokens;
    assert_eq!(
        [t.input, t.output, t.cache_read, t.cache_write, t.reasoning],
        [808.0, 30.0, 600.0, 200.0, 0.0]
    );
    assert_eq!(
        (u.llm.calls, u.llm.user_calls, u.llm.agent_calls),
        (2.0, 1.0, 1.0)
    );
    assert_eq!(u.models.len(), 1);
    assert_eq!(
        (u.models[0].model.as_str(), u.models[0].calls),
        ("claude-sonnet-5-5", 2.0)
    );
    assert_eq!(
        (u.tool_calls, u.tool_failures, u.subagents, u.errors),
        (2.0, 1.0, 1.0, 1.0)
    );
    let bash = u.tools.iter().find(|t| t.tool == "Bash").unwrap();
    assert_eq!((bash.failures, bash.latency.max_ms), (1.0, 2500.0));
    assert_eq!((u.aic, u.premium_requests), (0.0, 0.0));
    assert_eq!(u.session_cost_usd, Some(0.0307));
    assert_eq!(u.cost_usd, None);
    assert_eq!(u.claude_version.as_deref(), Some("2.1.347"));
    assert_eq!(u.copilot_version, None);
}

#[test]
fn claude_cost_is_the_increase_of_the_session_total() {
    assert_eq!(claude_cost(0.0277425, std::iter::empty()), 0.027743);
    assert_eq!(claude_cost(0.0307128, [0.0277425].into_iter()), 0.002970);
    // A failed turn without a cost record leaves no gap: the largest earlier total counts.
    assert_eq!(claude_cost(0.04, [0.03, 0.01].into_iter()), 0.01);
    // A lower total means the session started over.
    assert_eq!(claude_cost(0.005, [0.03].into_iter()), 0.005);
}

#[test]
fn build_spans_reads_claude_records() {
    use crate::spans::SpanKind;
    let usage = json!({ "input_tokens": 4, "output_tokens": 20, "cache_read_input_tokens": 300 });
    let spans = build_spans(&[
        json!({ "type": "user", "timestamp": "2026-01-01T00:00:00Z",
            "message": { "role": "user", "content": "hi" } }),
        claude_assistant(
            "msg_1",
            "2026-01-01T00:00:02Z",
            json!({ "type": "tool_use", "id": "t1", "name": "Bash", "input": {} }),
            usage.clone(),
        ),
        claude_result("t1", "2026-01-01T00:00:05Z", true),
        claude_assistant(
            "msg_2",
            "2026-01-01T00:00:06Z",
            json!({ "type": "tool_use", "id": "t2", "name": "Task",
                "input": { "subagent_type": "explorer" } }),
            usage.clone(),
        ),
    ]);
    let got: Vec<_> = spans
        .iter()
        .map(|s| (s.kind, s.name.as_str(), s.start_ms, s.end_ms, s.ok))
        .collect();
    let t = |s: &str| parse_f(s);
    assert_eq!(
        got,
        [
            // The first call starts when the prompt was written.
            (
                SpanKind::Chat,
                "chat claude-sonnet-5-5",
                t("2026-01-01T00:00:00Z"),
                t("2026-01-01T00:00:02Z"),
                true
            ),
            (
                SpanKind::Tool,
                "execute_tool Bash",
                t("2026-01-01T00:00:02Z"),
                t("2026-01-01T00:00:05Z"),
                false
            ),
            (
                SpanKind::Chat,
                "chat claude-sonnet-5-5",
                t("2026-01-01T00:00:05Z"),
                t("2026-01-01T00:00:06Z"),
                true
            ),
            // Never answered: ends at the last record, not ok.
            (
                SpanKind::Subagent,
                "invoke_agent Task",
                t("2026-01-01T00:00:06Z"),
                t("2026-01-01T00:00:06Z"),
                false
            ),
        ]
    );
    assert_eq!(
        spans[0].attributes["gen_ai.usage.input_tokens"],
        json!(304.0)
    );
    assert_eq!(spans[3].attributes["gen_ai.agent.name"], json!("explorer"));
}
