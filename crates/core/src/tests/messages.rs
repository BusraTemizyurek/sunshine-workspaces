use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::*;
use crate::redact::redact_line;
use crate::types::{MessageResult, MessageStatus};
use crate::ErrorKind;

async fn setup() -> (Core, ManualClock) {
    let clock = ManualClock::at("2026-01-01T00:00:00Z");
    let core = core_with(&clock, vec![ns("n")], None);
    core.workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    (core, clock)
}

fn answer(a: &str) -> MessageResult {
    MessageResult::Answer {
        answer: a.into(),
        done: false,
    }
}

#[tokio::test]
async fn deduplicates_concurrent_deliveries_and_keeps_keys_scoped_to_workspace() {
    let (core, _) = setup().await;
    let c = ctx();
    let (a, b) = tokio::join!(
        core.messages
            .send_idempotent(&c, "n", "w", "first", Some("delivery")),
        core.messages
            .send_idempotent(&c, "n", "w", "retry", Some("delivery")),
    );
    let first = a.unwrap();
    assert_eq!(first, b.unwrap());
    let claimed = core.messages.next(&c, "n", "w", 0).await.unwrap().unwrap();
    core.messages
        .complete(&c, "n", "w", &claimed.id, &answer("done"))
        .await
        .unwrap();
    let restarted = create_core(CoreDeps {
        namespaces: vec![ns("n")],
        store: core.store.clone(),
        ..Default::default()
    });
    let replayed = restarted
        .messages
        .send_idempotent(&c, "n", "w", "changed", Some("delivery"))
        .await
        .unwrap();
    assert_eq!(replayed.id, first.id);
    assert_eq!(replayed.status, MessageStatus::Done);
    assert_eq!(
        core.messages.list(&c, "n", "w").await.unwrap().items.len(),
        1
    );
    core.workspaces
        .create(&c, "n", "other", Default::default())
        .await
        .unwrap();
    let other = core
        .messages
        .send_idempotent(&c, "n", "other", "new", Some("delivery"))
        .await
        .unwrap();
    assert_ne!(other.id, first.id);
    core.messages
        .send(&c, "n", "w", "without key")
        .await
        .unwrap();
    core.messages
        .send(&c, "n", "w", "without key")
        .await
        .unwrap();
    assert_eq!(
        core.messages.list(&c, "n", "w").await.unwrap().items.len(),
        3
    );
    core.workspaces.terminate(&c, "n", "w").await.unwrap();
    assert_eq!(
        core.messages
            .send_idempotent(&c, "n", "w", "retry", Some("delivery"))
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict,
    );
}

#[tokio::test]
async fn one_turn_marker_per_claim_before_events() {
    let (core, _) = setup().await;
    let id = core.messages.send(&ctx(), "n", "w", "hi").await.unwrap().id;
    core.messages.next(&ctx(), "n", "w", 0).await.unwrap();
    core.messages.next(&ctx(), "n", "w", 0).await.unwrap();
    core.messages
        .append_events(
            &ctx(),
            "n",
            "w",
            &[
                r#"{"type":"workspaces.turn","messageId":"forged"}"#.into(),
                r#"{"type":"user.message","data":{"content":"hi"}}"#.into(),
            ],
        )
        .await
        .unwrap();
    let page = core.messages.session(&ctx(), "n", "w", 0.0).await.unwrap();
    let got: Vec<Value> = page
        .lines
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        got,
        vec![
            json!({ "type": "workspaces.turn", "messageId": id, "ts": "2026-01-01T00:00:00.000Z" }),
            json!({ "type": "user.message", "data": { "content": "hi" } }),
        ]
    );
    assert_eq!((page.next_offset, page.more), (2.0, false));
    assert_eq!(
        core.messages
            .session(&ctx(), "n", "w", 1.0)
            .await
            .unwrap()
            .lines
            .len(),
        1
    );
}

#[tokio::test]
async fn terminate_cancels_messages_and_keeps_history() {
    let (core, _) = setup().await;
    core.messages.send(&ctx(), "n", "w", "one").await.unwrap();
    core.messages.send(&ctx(), "n", "w", "two").await.unwrap();
    let running = core
        .messages
        .next(&ctx(), "n", "w", 0)
        .await
        .unwrap()
        .unwrap();
    core.messages
        .append_events(&ctx(), "n", "w", &[r#"{"type":"abort"}"#.into()])
        .await
        .unwrap();
    core.workspaces.terminate(&ctx(), "n", "w").await.unwrap();
    let list = core.messages.list(&ctx(), "n", "w").await.unwrap();
    assert_eq!(
        list.items.iter().map(|m| m.status).collect::<Vec<_>>(),
        [MessageStatus::Cancelled, MessageStatus::Cancelled]
    );
    let hb = core
        .messages
        .heartbeat(&ctx(), "n", "w", &running.id)
        .await
        .unwrap_err();
    assert_eq!(hb.kind, ErrorKind::Conflict);
    let sent = core
        .messages
        .send(&ctx(), "n", "w", "three")
        .await
        .unwrap_err();
    assert_eq!(sent.kind, ErrorKind::Conflict);
    assert_eq!(
        core.messages
            .list(&ctx(), "n", "w")
            .await
            .unwrap()
            .items
            .len(),
        2
    );
    assert!(!core
        .messages
        .session(&ctx(), "n", "w", 0.0)
        .await
        .unwrap()
        .lines
        .is_empty());
}

#[tokio::test]
async fn migrates_backend_session_logs_once() {
    let (core, _) = setup().await;
    let backend = core.store.backend().clone();
    let chunk = |start: u64, lines: &[&str]| {
        ws_store::Op::put(
            "session/n/w",
            &format!("c{start:012}"),
            json!({ "start": start, "lines": lines }),
            None,
        )
    };
    backend
        .batch(vec![
            ws_store::Op::put("session/n/w", "meta", json!({ "count": 3 }), None),
            chunk(0, &["a", "b"]),
            chunk(2, &["c"]),
        ])
        .await
        .unwrap();
    core.workspaces.migrate_sessions(&ctx()).await.unwrap();
    assert!(backend.list("session/n/w", "").await.unwrap().is_empty());
    let page = core.messages.session(&ctx(), "n", "w", 0.0).await.unwrap();
    assert_eq!(page.lines, ["a", "b", "c"]);
    // A crash between append and cleanup: the log is not appended twice.
    backend.batch(vec![chunk(0, &["a"])]).await.unwrap();
    core.store.migrate_session("n", "w").await.unwrap();
    assert!(backend.list("session/n/w", "").await.unwrap().is_empty());
    assert_eq!(core.store.count_session("n", "w").await.unwrap(), 3.0);
}

#[test]
fn redact_drops_blocked_and_opaque_and_secrets() {
    assert_eq!(redact_line(r#"{"type":"hook.start"}"#, "x"), None);
    assert_eq!(redact_line(r#"{"type":"x"}"#, "x"), None);
    assert_eq!(redact_line("not json", "x"), None);
    let out = redact_line(
        &json!({
            "type": "assistant.message",
            "data": {
                "content": "token ghp_abcdefghijklmnopqrstuvwxyz0123456789 and Bearer abc.def.ghi",
                "encryptedContent": "secret",
                "reasoningOpaque": "secret",
            }
        })
        .to_string(),
        "workspaces.turn",
    )
    .unwrap();
    assert!(
        !out.contains("ghp_abc") && !out.contains("secret") && !out.contains("abc.def.ghi"),
        "{out}"
    );
}

#[test]
fn redact_truncates_huge_lines() {
    let b: Vec<String> = (0..40).map(|_| "y".repeat(30_000)).collect();
    let out = redact_line(
        &json!({ "type": "tool.execution_complete", "id": "e1", "data": { "a": "x".repeat(40_000), "b": b } }).to_string(),
        "workspaces.turn",
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({ "type": "tool.execution_complete", "id": "e1", "data": { "truncated": true } })
    );
}

async fn clocked() -> (Core, ManualClock, String) {
    let (core, clock) = setup().await;
    let id = core.messages.send(&ctx(), "n", "w", "hi").await.unwrap().id;
    core.messages.next(&ctx(), "n", "w", 0).await.unwrap();
    (core, clock, id)
}

#[tokio::test]
async fn fails_messages_with_stale_heartbeat() {
    let (core, clock, id) = clocked().await;
    clock.advance(90_000);
    core.messages
        .heartbeat(&ctx(), "n", "w", &id)
        .await
        .unwrap();
    clock.advance(90_000);
    assert_eq!(core.reaper.sweep_lost_messages(&ctx()).await.unwrap(), 0);
    clock.advance(60_000);
    assert_eq!(core.reaper.sweep_lost_messages(&ctx()).await.unwrap(), 1);
    let m = core
        .messages
        .list(&ctx(), "n", "w")
        .await
        .unwrap()
        .items
        .remove(0);
    assert_eq!(m.status, MessageStatus::Failed);
    assert_eq!(
        m.error.as_deref(),
        Some("lost: the agent stopped responding")
    );
    assert!(core
        .messages
        .heartbeat(&ctx(), "n", "w", &id)
        .await
        .is_err());
}

#[tokio::test]
async fn same_result_twice_ok_but_not_for_lost() {
    let (core, _, id) = clocked().await;
    let done = core
        .messages
        .complete(&ctx(), "n", "w", &id, &answer("a"))
        .await
        .unwrap();
    assert_eq!(
        core.messages
            .complete(&ctx(), "n", "w", &id, &answer("a"))
            .await
            .unwrap(),
        done
    );
    assert_eq!(
        core.messages
            .complete(&ctx(), "n", "w", &id, &answer("b"))
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );

    let (lost, clock, id) = clocked().await;
    clock.advance(121_000);
    lost.reaper.sweep_lost_messages(&ctx()).await.unwrap();
    assert_eq!(
        lost.messages
            .complete(&ctx(), "n", "w", &id, &answer("late"))
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
}

#[tokio::test]
async fn stores_usage_and_timings() {
    let (core, clock, id) = clocked().await;
    let rec = json!({
        "type": "session.usage_record",
        "timestamp": "2026-01-01T00:00:01Z",
        "data": { "usage": {
            "model": "m", "initiator": "user", "cost": 1, "duration": 800,
            "inputTokens": 10, "outputTokens": 2, "copilotUsage": { "totalNanoAiu": 1e9 },
        } },
    });
    core.messages
        .append_events(&ctx(), "n", "w", &[rec.to_string()])
        .await
        .unwrap();
    clock.advance(5000);
    core.messages
        .complete(&ctx(), "n", "w", &id, &answer("a"))
        .await
        .unwrap();
    let m = serde_json::to_value(&core.messages.list(&ctx(), "n", "w").await.unwrap().items[0])
        .unwrap();
    assert_eq!(m["usage"]["aic"], json!(1.0));
    assert_eq!(m["usage"]["premiumRequests"], json!(1.0));
    assert_eq!(m["usage"]["llm"]["calls"], json!(1.0));
    assert_eq!(
        m["timings"],
        json!({ "queueMs": 0.0, "runMs": 5000.0, "wallMs": 5000.0 })
    );
    assert!(m.get("sessionOffset").is_none());

    let next = core
        .messages
        .send(&ctx(), "n", "w", "again")
        .await
        .unwrap()
        .id;
    core.messages.next(&ctx(), "n", "w", 0).await.unwrap();
    core.messages
        .complete(&ctx(), "n", "w", &next, &answer("b"))
        .await
        .unwrap();
    assert!(core.messages.list(&ctx(), "n", "w").await.unwrap().items[1]
        .usage
        .is_none());
    let t = core.metrics.get(&ctx(), "n", "w").await.unwrap()["totals"].clone();
    assert_eq!(
        [
            &t["messages"],
            &t["done"],
            &t["metered"],
            &t["aic"],
            &t["activeMs"]
        ]
        .map(|v| v.as_f64().unwrap()),
        [2.0, 2.0, 1.0, 1.0, 5000.0]
    );
    assert!(t.get("costUsd").is_none());
}

#[tokio::test]
async fn stores_each_claude_turn_cost_from_the_session_total() {
    let (core, _, first) = clocked().await;
    let turn = |id: &str, total: f64| {
        vec![
            json!({ "type": "assistant", "uuid": format!("a-{id}"), "message": {
                "id": format!("msg-{id}"), "model": "claude-sonnet-5-5", "content": [],
                "usage": { "input_tokens": 1, "output_tokens": 2 } } })
            .to_string(),
            json!({ "type": "cost-state", "totalCostUSD": total }).to_string(),
        ]
    };
    core.messages
        .append_events(&ctx(), "n", "w", &turn("1", 0.0277425))
        .await
        .unwrap();
    core.messages
        .complete(&ctx(), "n", "w", &first, &answer("a"))
        .await
        .unwrap();
    let second = core
        .messages
        .send(&ctx(), "n", "w", "again")
        .await
        .unwrap()
        .id;
    core.messages.next(&ctx(), "n", "w", 0).await.unwrap();
    core.messages
        .append_events(&ctx(), "n", "w", &turn("2", 0.0307128))
        .await
        .unwrap();
    core.messages
        .complete(&ctx(), "n", "w", &second, &answer("b"))
        .await
        .unwrap();
    let items = core.messages.list(&ctx(), "n", "w").await.unwrap().items;
    let costs: Vec<_> = items
        .iter()
        .map(|m| m.usage.as_ref().unwrap().cost_usd)
        .collect();
    assert_eq!(costs, vec![Some(0.027743), Some(0.00297)]);
    let t = core.metrics.get(&ctx(), "n", "w").await.unwrap()["totals"].clone();
    assert_eq!(t["costUsd"], json!(0.030713));
    assert_eq!(t["aic"], json!(0.0));
}

struct Throwing(Mutex<Vec<String>>);

impl Observer for Throwing {
    fn message_finished(&self, info: &MessageFinished<'_>) {
        self.0.lock().unwrap().push(format!(
            "message {} {}",
            info.message.status.as_str(),
            info.events.len()
        ));
        panic!("observer bug");
    }
    fn lifecycle_recorded(&self, _: &str, _: &str, e: &crate::types::LifecycleEvent) {
        self.0
            .lock()
            .unwrap()
            .push(format!("lifecycle {}", e.kind.as_str()));
    }
}

#[tokio::test]
async fn observer_told_and_cannot_break() {
    let obs = Arc::new(Throwing(Mutex::new(vec![])));
    let core = create_core(CoreDeps {
        namespaces: vec![ns("n")],
        observer: Some(obs.clone()),
        ..Default::default()
    });
    core.workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    let id = core.messages.send(&ctx(), "n", "w", "hi").await.unwrap().id;
    core.messages.next(&ctx(), "n", "w", 0).await.unwrap();
    core.messages
        .append_events(
            &ctx(),
            "n",
            "w",
            &[json!({ "type": "assistant.turn_start" }).to_string()],
        )
        .await
        .unwrap();
    core.messages
        .complete(&ctx(), "n", "w", &id, &answer("a"))
        .await
        .unwrap();
    assert_eq!(
        *obs.0.lock().unwrap(),
        ["lifecycle create", "message done 1"]
    );
}

#[tokio::test]
async fn keeps_instructions_from_creation_and_hands_them_to_the_agent_host() {
    let (core, _) = setup().await;
    let c = ctx();
    core.workspaces
        .create(
            &c,
            "n",
            "i",
            crate::types::CreateWorkspace {
                instructions: Some("Use the playbook skill.".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    core.workspaces
        .update(&c, "n", "i", Default::default())
        .await
        .unwrap();
    let w = core.workspaces.get(&c, "n", "i").await.unwrap();
    assert_eq!(w.instructions.as_deref(), Some("Use the playbook skill."));
    let sent = core.messages.send(&c, "n", "i", "go").await.unwrap();
    assert_eq!(sent.instructions, None);
    let claimed = core.messages.next(&c, "n", "i", 0).await.unwrap().unwrap();
    assert_eq!(
        claimed.instructions.as_deref(),
        Some("Use the playbook skill.")
    );
    assert_eq!(claimed.ttl_seconds, Some(14 * 24 * 3600));
    core.messages.send(&c, "n", "w", "go").await.unwrap();
    let plain = core.messages.next(&c, "n", "w", 0).await.unwrap().unwrap();
    assert_eq!(plain.instructions, None);
}
