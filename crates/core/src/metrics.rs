//! Per-workspace metrics from messages and lifecycle events, plus namespace roll-ups.

use serde_json::{json, Map, Value};

use crate::latency::{empty_latency, merge_latency};
use crate::messages::timings_of;
use crate::namespace_metrics::namespace_metrics;
use crate::store::{Store, WorkspaceListOptions};
use crate::time::{iso, parse_f, Clock};
use crate::types::{LifecycleEvent, LifecycleKind, Message, MessageStatus, TokenCounts};
use crate::usage::{merge_models, merge_tools, round4, round_usd};
use crate::{err, CoreResult, Ctx, Defs, ErrorKind};

/// Count, true median and max of the durations of successful `kind` events.
pub fn stat_pair(events: &[LifecycleEvent], kind: LifecycleKind) -> Value {
    let mut v: Vec<f64> = events
        .iter()
        .filter(|e| e.kind == kind && e.ok)
        .map(|e| e.duration_ms)
        .collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    if v.is_empty() {
        return json!({ "count": 0 });
    }
    let mid = v.len() / 2;
    let p50 = if v.len() % 2 == 1 {
        v[mid]
    } else {
        (v[mid - 1] + v[mid]) / 2.0
    };
    json!({ "count": v.len(), "p50Ms": p50, "maxMs": v[v.len() - 1] })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub state: &'static str,
    pub from: String,
    pub to: Option<String>,
    pub duration_ms: f64,
    pub messages: f64,
}

impl Segment {
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("state".into(), json!(self.state));
        o.insert("from".into(), json!(self.from));
        if let Some(to) = &self.to {
            o.insert("to".into(), json!(to));
        }
        o.insert("durationMs".into(), json!(self.duration_ms));
        o.insert("messages".into(), json!(self.messages));
        Value::Object(o)
    }
}

/// Running vs hibernated segments of a box from its successful lifecycle
/// events (oldest first). The last segment is open.
pub fn box_timeline(
    created_at: &str,
    events: &[LifecycleEvent],
    started: &[Option<String>],
    now: i64,
) -> Vec<Segment> {
    let mut segments: Vec<Segment> = vec![];
    let mut open: Option<(&'static str, String)> = None;
    let close =
        |open: &mut Option<(&'static str, String)>, segments: &mut Vec<Segment>, to: &str| {
            if let Some((state, from)) = open.take() {
                let f = parse_f(&from);
                let end = parse_f(to).max(f);
                segments.push(Segment {
                    state,
                    from,
                    to: Some(iso(end as i64)),
                    duration_ms: end - f,
                    messages: 0.0,
                });
            }
        };
    for e in events.iter().filter(|e| e.ok) {
        match e.kind {
            LifecycleKind::Create => {
                close(&mut open, &mut segments, &e.started_at);
                open = Some(("running", e.started_at.clone()));
            }
            LifecycleKind::Hibernate => {
                if open.is_none() {
                    open = Some(("running", created_at.to_string()));
                }
                close(&mut open, &mut segments, &e.finished_at);
                open = Some(("hibernated", e.finished_at.clone()));
            }
            _ => {
                if open.is_none() {
                    open = Some(("hibernated", created_at.to_string()));
                }
                close(&mut open, &mut segments, &e.started_at);
                open = Some(("running", e.started_at.clone()));
            }
        }
    }
    if open.is_none() && segments.is_empty() {
        open = Some(("running", created_at.to_string()));
    }
    if let Some((state, from)) = open {
        let d = (now as f64 - parse_f(&from)).max(0.0);
        segments.push(Segment {
            state,
            from,
            to: None,
            duration_ms: d,
            messages: 0.0,
        });
    }
    for at in started.iter().flatten() {
        let at = parse_f(at);
        if let Some(s) = segments.iter_mut().find(|s| {
            s.state == "running"
                && parse_f(&s.from) <= at
                && s.to.as_ref().is_none_or(|t| at <= parse_f(t))
        }) {
            s.messages += 1.0;
        }
    }
    segments
}

fn build_workspace_metrics(
    created_at: &str,
    state: &str,
    messages: &[Message],
    events: Vec<LifecycleEvent>,
    now: i64,
) -> Value {
    let (mut done, mut failed, mut active, mut metered, mut aborted) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let (mut nano, mut premium) = (0.0, 0.0);
    let mut tokens = TokenCounts::default();
    let (
        mut llm,
        mut user,
        mut agent,
        mut tool_calls,
        mut tool_failures,
        mut subagents,
        mut errors,
    ) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    let (mut active_ms, mut wall_ms, mut queue_ms) = (0.0, 0.0, 0.0);
    let mut latency = empty_latency();
    let (mut models, mut tools) = (vec![], vec![]);
    let mut by_message = vec![];
    // Claude Code only: the sum of the messages' API-equivalent cost.
    let mut cost_usd: Option<f64> = None;
    for m in messages {
        let timings = m.timings.clone().unwrap_or_else(|| timings_of(m));
        match m.status {
            MessageStatus::Done => done += 1.0,
            MessageStatus::Failed | MessageStatus::Cancelled => failed += 1.0,
            _ => active += 1.0,
        }
        active_ms += timings.run_ms.unwrap_or(0.0);
        wall_ms += timings.wall_ms.unwrap_or(0.0);
        queue_ms += timings.queue_ms.unwrap_or(0.0);
        if let Some(u) = &m.usage {
            metered += 1.0;
            aborted += if u.aborted { 1.0 } else { 0.0 };
            nano += u.nano_aiu;
            premium += u.premium_requests;
            if let Some(c) = u.cost_usd {
                cost_usd = Some(cost_usd.unwrap_or(0.0) + c);
            }
            tokens = tokens.add(&u.tokens);
            llm += u.llm.calls;
            user += u.llm.user_calls;
            agent += u.llm.agent_calls;
            tool_calls += u.tool_calls;
            tool_failures += u.tool_failures;
            subagents += u.subagents;
            errors += u.errors;
            latency = merge_latency(&latency, &u.llm.latency);
            models.extend(u.models.iter().cloned());
            tools.extend(u.tools.iter().cloned());
        }
        let mut o = Map::new();
        o.insert("id".into(), json!(m.id));
        o.insert("text".into(), json!(ws_store::js::slice16(&m.text, 120)));
        o.insert("status".into(), json!(m.status));
        o.insert("createdAt".into(), json!(m.created_at));
        if let Some(s) = m.started_at.as_ref().filter(|s| !s.is_empty()) {
            o.insert("startedAt".into(), json!(s));
        }
        if let Some(s) = m.finished_at.as_ref().filter(|s| !s.is_empty()) {
            o.insert("finishedAt".into(), json!(s));
        }
        if let Some(s) = m.error.as_ref().filter(|s| !s.is_empty()) {
            o.insert("error".into(), json!(s));
        }
        if let Some(u) = &m.usage {
            o.insert(
                "usage".into(),
                serde_json::to_value(u).unwrap_or(Value::Null),
            );
        }
        o.insert(
            "timings".into(),
            serde_json::to_value(&timings).unwrap_or(Value::Null),
        );
        by_message.push(Value::Object(o));
    }
    let started: Vec<Option<String>> = messages
        .iter()
        .map(|m| m.started_at.clone().filter(|s| !s.is_empty()))
        .collect();
    let segments = box_timeline(created_at, &events, &started, now);
    let sum = |st: &str| {
        segments
            .iter()
            .filter(|s| s.state == st)
            .map(|s| s.duration_ms)
            .sum::<f64>()
    };
    let cache = if tokens.input != 0.0 {
        json!((tokens.cache_read / tokens.input).min(1.0))
    } else {
        Value::Null
    };
    let mut out = json!({
        "totals": {
            "messages": messages.len(),
            "done": done, "failed": failed, "active": active, "metered": metered, "aborted": aborted,
            "aic": round4(nano / 1e9),
            "nanoAiu": nano,
            "premiumRequests": round4(premium),
            "tokens": tokens,
            "cacheHitRate": cache,
            "llmCalls": llm, "userCalls": user, "agentCalls": agent,
            "toolCalls": tool_calls, "toolFailures": tool_failures,
            "subagents": subagents, "errors": errors,
            "activeMs": active_ms, "wallMs": wall_ms, "queueMs": queue_ms,
        },
        "byMessage": by_message,
        "byModel": merge_models(models, 8),
        "byTool": merge_tools(tools, 32),
        "llmLatency": latency,
        "lifecycle": {
            "state": if state == "hibernated" || state == "resuming" { "hibernated" } else { "running" },
            "events": events,
            "segments": segments.iter().map(Segment::to_json).collect::<Vec<_>>(),
            "create": stat_pair(&events, LifecycleKind::Create),
            "resume": stat_pair(&events, LifecycleKind::Resume),
            "hibernate": stat_pair(&events, LifecycleKind::Hibernate),
            "runningMs": sum("running"),
            "hibernatedMs": sum("hibernated"),
        },
    });
    if let Some(c) = cost_usd {
        out["totals"]["costUsd"] = json!(round_usd(c));
    }
    out
}

const PAGE: usize = 500;

#[derive(Clone)]
pub struct Metrics {
    store: Store,
    now: Clock,
    defs: Defs,
}

impl Metrics {
    pub fn new(store: Store, now: Clock, defs: Defs) -> Self {
        Self { store, now, defs }
    }

    /// Rolls up every workspace of a declared namespace over the last `days` days.
    pub async fn namespace(&self, _ctx: &Ctx, ns: &str, days: i64) -> CoreResult<Value> {
        if !self.defs.contains_key(ns) {
            return err(ErrorKind::NotFound, format!("Namespace '{ns}' not found"));
        }
        namespace_metrics(&self.store, ns, days, (self.now)()).await
    }

    /// Counts the existing finished messages of every declared namespace whose
    /// totals were never backfilled. Idempotent: each message counts once.
    pub async fn backfill(&self, _ctx: &Ctx) -> CoreResult<()> {
        for ns in self.defs.keys() {
            if self.store.aggregates.backfilled(ns).await? {
                continue;
            }
            self.store.states(ns).await?;
            let mut after: Option<String> = None;
            loop {
                let page = self
                    .store
                    .list_workspaces(
                        ns,
                        &WorkspaceListOptions {
                            after: after.clone(),
                            limit: PAGE,
                            ..Default::default()
                        },
                    )
                    .await?;
                for w in &page {
                    self.store.backfill_workspace(ns, &w.key).await?;
                }
                after = page.last().map(|w| w.key.clone());
                if page.len() < PAGE {
                    break;
                }
            }
            self.store
                .aggregates
                .mark_backfilled(ns, &iso((self.now)()))
                .await?;
        }
        Ok(())
    }

    pub async fn get(&self, _ctx: &Ctx, ns: &str, key: &str) -> CoreResult<Value> {
        let Some(w) = self.store.get_workspace(ns, key).await? else {
            return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
        };
        let messages: Vec<Message> = self
            .store
            .list_messages(ns, key)
            .await?
            .into_iter()
            .map(|m| m.value.wire())
            .collect();
        let events = self.store.list_lifecycle(ns, key).await?;
        Ok(build_workspace_metrics(
            &w.value.created_at,
            w.value.state.as_str(),
            &messages,
            events,
            (self.now)(),
        ))
    }
}
