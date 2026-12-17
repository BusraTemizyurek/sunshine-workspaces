use std::collections::{BTreeSet, HashMap};

use serde_json::{json, Value};
use ws_store::{Backend, Op};

use super::*;
use crate::jsutil::locale_cmp;
use crate::latency::empty_latency;
use crate::metrics::Metrics;
use crate::namespace_metrics::{distribution, namespace_metrics};
use crate::time::{iso, parse_f};
use crate::types::{
    LlmUsage, MessageStatus, MessageUsage, ModelUsage, StoredWorkspace, TokenCounts, ToolUsage,
    WorkspaceState,
};
use crate::usage::{merge_models, merge_tools, round4};

const NOW: &str = "2026-03-10T12:00:00Z";
const DAY_MS: i64 = 86_400_000;

/// Compares JSON the way `toEqual` does: key order and int/float don't matter.
fn norm(v: &Value) -> Value {
    serde_json::from_str(&ws_store::js::stringify(v)).unwrap()
}

fn workspace(key: &str, state: WorkspaceState) -> StoredWorkspace {
    StoredWorkspace {
        key: key.into(),
        state,
        image: "img".into(),
        ttl: "P14D".into(),
        labels: Default::default(),
        pending_messages: 0.0,
        created_at: "2026-01-01T00:00:00Z".into(),
        last_active_at: "2026-01-01T00:00:00Z".into(),
        expires_at: "2026-12-01T00:00:00Z".into(),
        box_ref: key.into(),
        box_settings: None,
        token_hash: None,
        rotate_hashes: vec![],
        hibernate_hold: None,
        state_since: None,
        error: None,
        init_command: None,
        init: None,
        instructions: None,
    }
}

fn tokens() -> TokenCounts {
    TokenCounts {
        input: 100.0,
        output: 10.0,
        cache_read: 50.0,
        cache_write: 0.0,
        reasoning: 0.0,
    }
}

fn usage(aic: f64, tool: &str) -> MessageUsage {
    MessageUsage {
        aic,
        nano_aiu: aic * 1e9,
        premium_requests: 1.0,
        tokens: tokens(),
        llm: LlmUsage {
            calls: 2.0,
            user_calls: 1.0,
            agent_calls: 1.0,
            latency: empty_latency(),
        },
        models: vec![ModelUsage {
            model: "m".into(),
            calls: 2.0,
            tokens: tokens(),
            nano_aiu: aic * 1e9,
            latency: empty_latency(),
        }],
        tools: vec![ToolUsage {
            tool: tool.into(),
            calls: 1.0,
            failures: 0.0,
            latency: empty_latency(),
        }],
        tool_calls: 1.0,
        tool_failures: 0.0,
        subagents: 0.0,
        errors: 0.0,
        aborted: false,
        copilot_version: None,
        cost_usd: None,
        session_cost_usd: None,
        claude_version: None,
    }
}

fn message(id: &str, created_at: &str, status: MessageStatus) -> Message {
    Message {
        id: id.into(),
        text: id.into(),
        status,
        created_at: created_at.into(),
        started_at: None,
        heartbeat_at: None,
        session_offset: None,
        answer: None,
        error: None,
        finished_at: None,
        timings: None,
        usage: None,
        instructions: None,
        ttl_seconds: None,
    }
}

type Data = Vec<(StoredWorkspace, Vec<Message>)>;

fn data() -> Data {
    let mut old = message("old", "2026-02-01T00:00:00Z", MessageStatus::Done);
    old.usage = Some(usage(100.0, "bash"));
    let mut a1 = message("a1", "2026-03-04T08:00:00Z", MessageStatus::Done);
    a1.started_at = Some("2026-03-04T08:00:00Z".into());
    a1.finished_at = Some("2026-03-04T08:00:05Z".into());
    a1.usage = Some(usage(2.0, "bash"));
    let mut a2 = message("a2", "2026-03-10T08:00:00Z", MessageStatus::Failed);
    a2.finished_at = Some("2026-03-10T08:01:00Z".into());
    a2.error = Some("boom".into());
    let mut b1 = message("b1", "2026-03-10T09:00:00Z", MessageStatus::Done);
    b1.usage = Some(usage(1.0, "view"));
    vec![
        (workspace("a", WorkspaceState::Ready), vec![old, a1, a2]),
        (workspace("b", WorkspaceState::Hibernated), vec![b1]),
        (workspace("c", WorkspaceState::Failed), vec![]),
    ]
}

/// The original full recomputation from every message, kept as the reference.
fn reference(data: &Data, days: i64, now: i64) -> Value {
    let today = now.div_euclid(DAY_MS) * DAY_MS;
    let from = today - (days - 1) * DAY_MS;
    struct Day {
        date: String,
        messages: f64,
        aic: f64,
        tokens: f64,
        failed: f64,
        keys: BTreeSet<String>,
    }
    let mut daily: Vec<Day> = (0..days)
        .map(|i| Day {
            date: iso(from + i * DAY_MS)[..10].into(),
            messages: 0.0,
            aic: 0.0,
            tokens: 0.0,
            failed: 0.0,
            keys: BTreeSet::new(),
        })
        .collect();
    let mut states: HashMap<&str, f64> = HashMap::new();
    for k in ["total", "running", "hibernated", "failed"] {
        states.insert(k, 0.0);
    }
    let (mut ws_count, mut messages, mut done, mut failed, mut metered) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let (mut premium, mut llm, mut tool_calls, mut tool_failures, mut errors_n, mut active_ms) =
        (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    let mut tok = TokenCounts::default();
    let mut nano = 0.0;
    let (mut models, mut tools) = (vec![], vec![]);
    let mut by_ws = vec![];
    let mut errors = vec![];
    let (mut p_aic, mut p_tok, mut p_msg) = (vec![], vec![], vec![]);
    for (w, msgs) in data {
        let group = match w.state {
            WorkspaceState::Hibernated | WorkspaceState::Hibernating | WorkspaceState::Resuming => {
                Some("hibernated")
            }
            WorkspaceState::Failed => Some("failed"),
            WorkspaceState::Terminating | WorkspaceState::Terminated => None,
            _ => Some("running"),
        };
        if let Some(g) = group {
            *states.get_mut("total").unwrap() += 1.0;
            *states.get_mut(g).unwrap() += 1.0;
        }
        let in_range: Vec<&Message> = msgs
            .iter()
            .filter(|m| {
                let t = parse_f(&m.created_at);
                t >= from as f64 && t < (today + DAY_MS) as f64
            })
            .collect();
        if in_range.is_empty() {
            continue;
        }
        let (mut row_failed, mut row_tokens, mut ws_nano, mut is_metered) = (0.0, 0.0, 0.0, false);
        for m in &in_range {
            let idx = ((parse_f(&m.created_at) - from as f64) / DAY_MS as f64).floor() as usize;
            let mut day = daily.get_mut(idx);
            if let Some(d) = day.as_mut() {
                d.keys.insert(w.key.clone());
                d.messages += 1.0;
            }
            match m.status {
                MessageStatus::Done => done += 1.0,
                MessageStatus::Failed => {
                    failed += 1.0;
                    row_failed += 1.0;
                    if let Some(d) = day.as_mut() {
                        d.failed += 1.0;
                    }
                    errors.push(json!({
                        "key": w.key,
                        "messageId": m.id,
                        "at": m.finished_at.clone().unwrap_or(m.created_at.clone()),
                        "error": ws_store::js::slice16(m.error.as_deref().unwrap_or("failed"), 300),
                    }));
                }
                _ => {}
            }
            if let (Some(s), Some(f)) = (&m.started_at, &m.finished_at) {
                active_ms += (parse_f(f) - parse_f(s)).max(0.0);
            }
            let Some(u) = &m.usage else { continue };
            is_metered = true;
            metered += 1.0;
            ws_nano += u.nano_aiu;
            premium += u.premium_requests;
            tok = tok.add(&u.tokens);
            llm += u.llm.calls;
            tool_calls += u.tool_calls;
            tool_failures += u.tool_failures;
            errors_n += u.errors;
            let t = u.tokens.input + u.tokens.output;
            row_tokens += t;
            if let Some(d) = day.as_mut() {
                d.aic += u.nano_aiu / 1e9;
                d.tokens += t;
            }
            models.extend(u.models.clone());
            tools.extend(u.tools.clone());
        }
        nano += ws_nano;
        let aic = round4(ws_nano / 1e9);
        messages += in_range.len() as f64;
        ws_count += 1.0;
        if is_metered {
            p_aic.push(aic);
            p_tok.push(row_tokens);
            p_msg.push(in_range.len() as f64);
        }
        by_ws.push((
            w.key.clone(),
            w.state,
            in_range.len() as f64,
            row_failed,
            aic,
            row_tokens,
            in_range.last().unwrap().created_at.clone(),
        ));
    }
    by_ws.sort_by(|a, b| {
        b.4.partial_cmp(&a.4)
            .unwrap()
            .then(b.2.partial_cmp(&a.2).unwrap())
            .then_with(|| locale_cmp(&a.0, &b.0))
    });
    by_ws.truncate(200);
    errors.sort_by(|a, b| locale_cmp(b["at"].as_str().unwrap(), a["at"].as_str().unwrap()));
    errors.truncate(20);
    let finished = done + failed;
    json!({
        "range": { "from": iso(from), "to": iso(now), "days": days },
        "workspaces": states,
        "totals": {
            "workspaces": ws_count, "messages": messages, "done": done, "failed": failed, "metered": metered,
            "aic": round4(nano / 1e9), "premiumRequests": round4(premium), "tokens": tok,
            "cacheHitRate": if tok.input != 0.0 { json!((tok.cache_read / tok.input).min(1.0)) } else { Value::Null },
            "llmCalls": llm, "toolCalls": tool_calls, "toolFailures": tool_failures, "errors": errors_n,
            "activeMs": active_ms,
            "successRate": if finished != 0.0 { json!(done / finished) } else { Value::Null },
        },
        "perWorkspace": { "aic": distribution(&p_aic), "tokens": distribution(&p_tok), "messages": distribution(&p_msg) },
        "daily": daily.iter().map(|d| json!({
            "date": d.date, "messages": d.messages, "workspaces": d.keys.len(), "aic": round4(d.aic), "tokens": d.tokens, "failed": d.failed,
        })).collect::<Vec<_>>(),
        "byModel": merge_models(models, 8),
        "byTool": merge_tools(tools, 32),
        "byWorkspace": by_ws.iter().map(|r| json!({
            "key": r.0, "state": r.1, "messages": r.2, "failed": r.3, "aic": r.4, "tokens": r.5, "lastMessageAt": r.6,
        })).collect::<Vec<_>>(),
        "errors": errors,
    })
}

/// Writes `data` the way the service does: queued, then finished.
async fn incremental(data: &Data) -> Store {
    let store = memory();
    for (w, msgs) in data {
        store.create_workspace("ns", w).await.unwrap();
        for m in msgs {
            store
                .create_message(
                    "ns",
                    &w.key,
                    &message(&m.id, &m.created_at, MessageStatus::Queued),
                )
                .await
                .unwrap();
            let cur = store
                .get_message("ns", &w.key, &m.id)
                .await
                .unwrap()
                .unwrap();
            store
                .update_message("ns", &w.key, m, &cur.etag)
                .await
                .unwrap();
        }
    }
    store
}

fn now() -> i64 {
    parse_f(NOW) as i64
}

#[test]
fn distribution_nearest_rank() {
    assert_eq!(
        norm(&distribution(&[4.0, 1.0, 3.0, 2.0])),
        json!({ "count": 4, "avg": 2.5, "p50": 2, "p95": 4, "max": 4 })
    );
    assert_eq!(distribution(&[])["count"], json!(0));
}

#[tokio::test]
async fn matches_full_recomputation() {
    let store = incremental(&data()).await;
    for days in [7, 30, 90] {
        let got = namespace_metrics(&store, "ns", days, now()).await.unwrap();
        assert_eq!(
            norm(&got),
            norm(&reference(&data(), days, now())),
            "days={days}"
        );
    }
}

#[tokio::test]
async fn rolls_up_by_day_workspace_model_tool() {
    let m = norm(
        &namespace_metrics(&incremental(&data()).await, "ns", 7, now())
            .await
            .unwrap(),
    );
    assert_eq!(
        m["range"],
        json!({ "from": "2026-03-04T00:00:00.000Z", "to": "2026-03-10T12:00:00.000Z", "days": 7 })
    );
    assert_eq!(
        m["workspaces"],
        json!({ "total": 3, "running": 1, "hibernated": 1, "failed": 1 })
    );
    let t = &m["totals"];
    for (k, v) in [
        ("workspaces", 2.0),
        ("messages", 3.0),
        ("done", 2.0),
        ("failed", 1.0),
        ("metered", 2.0),
        ("aic", 3.0),
        ("premiumRequests", 2.0),
        ("activeMs", 5000.0),
        ("cacheHitRate", 0.5),
    ] {
        assert_eq!(t[k].as_f64(), Some(v), "{k}");
    }
    assert!((t["successRate"].as_f64().unwrap() - 2.0 / 3.0).abs() < 1e-9);
    assert_eq!(
        (
            &m["perWorkspace"]["aic"]["count"],
            &m["perWorkspace"]["aic"]["avg"],
            &m["perWorkspace"]["aic"]["max"]
        ),
        (&json!(2), &json!(1.5), &json!(2))
    );
    assert_eq!(m["daily"].as_array().unwrap().len(), 7);
    assert_eq!(
        m["daily"][0],
        json!({ "date": "2026-03-04", "messages": 1, "workspaces": 1, "aic": 2, "tokens": 110, "failed": 0 })
    );
    assert_eq!(
        (
            &m["daily"][6]["messages"],
            &m["daily"][6]["workspaces"],
            &m["daily"][6]["failed"]
        ),
        (&json!(2), &json!(2), &json!(1))
    );
    assert_eq!(
        (&m["byModel"][0]["model"], &m["byModel"][0]["calls"]),
        (&json!("m"), &json!(4))
    );
    let mut tools: Vec<_> = m["byTool"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["tool"].as_str().unwrap())
        .collect();
    tools.sort();
    assert_eq!(tools, ["bash", "view"]);
    let rows: Vec<_> = m["byWorkspace"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| (w["key"].clone(), w["aic"].clone(), w["failed"].clone()))
        .collect();
    assert_eq!(
        rows,
        [
            (json!("a"), json!(2), json!(1)),
            (json!("b"), json!(1), json!(0))
        ]
    );
    assert_eq!(
        m["errors"],
        json!([{ "key": "a", "messageId": "a2", "at": "2026-03-10T08:01:00Z", "error": "boom" }])
    );
}

#[tokio::test]
async fn counts_message_once_when_finished() {
    let store = incremental(&data()).await;
    let a2 = store.get_message("ns", "a", "a2").await.unwrap().unwrap();
    let mut v = a2.value.clone();
    v.error = Some("again".into());
    store.update_message("ns", "a", &v, &a2.etag).await.unwrap();
    assert_eq!(
        namespace_metrics(&store, "ns", 7, now()).await.unwrap()["totals"]["messages"].as_f64(),
        Some(3.0)
    );
}

#[tokio::test]
async fn state_counts_follow_workspace_writes() {
    let store = incremental(&data()).await;
    let a = store.get_workspace("ns", "a").await.unwrap().unwrap();
    let mut h = a.value.clone();
    h.state = WorkspaceState::Hibernated;
    assert!(store.update_workspace("ns", &h, &a.etag).await.unwrap());
    let c = store.get_workspace("ns", "c").await.unwrap().unwrap();
    store.delete_workspace("ns", "c", &c.etag).await.unwrap();
    assert_eq!(
        norm(&serde_json::to_value(store.states("ns").await.unwrap()).unwrap()),
        json!({ "ready": 0, "hibernated": 2, "failed": 0 })
    );
    assert_eq!(store.count_workspaces("ns").await.unwrap(), 2.0);
    assert!(!store
        .update_workspace("ns", &a.value, "stale")
        .await
        .unwrap());
}

#[tokio::test]
async fn backfill_counts_old_messages_once() {
    let backend = std::sync::Arc::new(ws_store::memory_store());
    for (w, msgs) in data() {
        backend
            .batch(vec![Op::put(
                "workspaces/ns",
                &w.key,
                serde_json::to_value(&w).unwrap(),
                None,
            )])
            .await
            .unwrap();
        if !msgs.is_empty() {
            let ops = msgs
                .iter()
                .map(|m| {
                    Op::put(
                        &format!("messages/ns/{}", w.key),
                        &m.id,
                        serde_json::to_value(m).unwrap(),
                        None,
                    )
                })
                .collect();
            backend.batch(ops).await.unwrap();
        }
    }
    let store = Store::new(backend, std::sync::Arc::new(ws_store::memory_transcripts()));
    let clock = ManualClock::at(NOW);
    let defs: crate::Defs =
        std::sync::Arc::new([("ns".to_string(), ns("ns"))].into_iter().collect());
    let metrics = Metrics::new(store.clone(), clock.clock(), defs);
    metrics.backfill(&ctx()).await.unwrap();
    metrics.backfill(&ctx()).await.unwrap();
    store.backfill_workspace("ns", "a").await.unwrap();
    let got = namespace_metrics(&store, "ns", 30, now()).await.unwrap();
    assert_eq!(norm(&got), norm(&reference(&data(), 30, now())));
}

#[tokio::test]
async fn sums_claude_cost_when_messages_have_one() {
    let costed = |id: &str, at: &str, cost: f64| {
        let mut m = message(id, at, MessageStatus::Done);
        let mut u = usage(0.0, "Bash");
        u.cost_usd = Some(cost);
        m.usage = Some(u);
        m
    };
    let data = vec![
        (
            workspace("a", WorkspaceState::Ready),
            vec![
                costed("a1", "2026-03-09T08:00:00Z", 0.0291),
                costed("a2", "2026-03-10T08:00:00Z", 0.0064),
            ],
        ),
        (
            workspace("b", WorkspaceState::Ready),
            vec![costed("b1", "2026-03-10T09:00:00Z", 0.5)],
        ),
    ];
    let m = norm(
        &namespace_metrics(&incremental(&data).await, "ns", 7, now())
            .await
            .unwrap(),
    );
    assert_eq!(m["totals"]["costUsd"], json!(0.5355));
    assert_eq!(m["totals"]["aic"], json!(0));
    let daily: Vec<_> = m["daily"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["costUsd"].clone())
        .collect();
    assert_eq!(&daily[5..], [json!(0.0291), json!(0.5064)]);
    assert_eq!(
        m["byWorkspace"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| (w["key"].clone(), w["costUsd"].clone()))
            .collect::<Vec<_>>(),
        [(json!("b"), json!(0.5)), (json!("a"), json!(0.0355))]
    );
    assert_eq!(m["perWorkspace"]["costUsd"]["count"], json!(2));
    assert_eq!(m["perWorkspace"]["costUsd"]["max"], json!(0.5));
}

#[tokio::test]
async fn leaves_cost_out_without_claude_messages() {
    let m = namespace_metrics(&incremental(&data()).await, "ns", 7, now())
        .await
        .unwrap();
    assert!(m["totals"].get("costUsd").is_none());
    assert!(m["perWorkspace"].get("costUsd").is_none());
    assert!(m["daily"][0].get("costUsd").is_none());
    assert!(m["byWorkspace"][0].get("costUsd").is_none());
}
