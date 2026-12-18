use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use rand::RngCore;
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use ws_store::js::stringify;

use crate::lifecycle::{expire_now, touch};
use crate::redact::redact_line;
use crate::store::{Store, Versioned, WorkspaceListOptions};
use crate::time::{iso, parse_f, Clock};
use crate::types::{
    InitClaim, InitStatus, Message, MessageList, MessageResult, MessageStatus, MessageTimings,
    SessionPage, StoredWorkspace,
};
use crate::usage::{build_usage, claude_cost, parse_event, SessionEvent};
use crate::{err, new_id, notify, CoreResult, Ctx, ErrorKind, MessageFinished, Observer};

pub const TURN_EVENT: &str = "workspaces.turn";
pub const LOST_PREFIX: &str = "lost:";
const LOST_ERROR: &str = "lost: the agent stopped responding";
/// Session-log marker the service writes when the init command starts.
pub const INIT_EVENT: &str = "workspaces.init";
/// A chunk of the init command's output, written by the service.
pub const INIT_OUTPUT_EVENT: &str = "workspaces.init.output";
/// Messages of a workspace whose init failed fail with this prefix.
pub const INIT_FAILED_PREFIX: &str = "init failed:";
/// How long the agent host lets the init command run.
pub const INIT_TIMEOUT_MS: i64 = 15 * 60_000;
const INIT_LOST_ERROR: &str = "lost: the init command did not finish";
const LOG_TAIL_MAX: usize = 8000;
const READ_BUDGET: f64 = 2.0 * 1024.0 * 1024.0;

/// A new random box token and the hash stored on the workspace record.
pub fn new_box_token() -> (String, String) {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    let hash = hash_token(&token);
    (token, hash)
}

fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn span(from: Option<&str>, to: Option<&str>) -> Option<f64> {
    match (from, to) {
        (Some(f), Some(t)) if !f.is_empty() && !t.is_empty() => {
            Some((parse_f(t) - parse_f(f)).max(0.0))
        }
        _ => None,
    }
}

pub fn timings_of(m: &Message) -> MessageTimings {
    MessageTimings {
        queue_ms: span(Some(&m.created_at), m.started_at.as_deref()),
        run_ms: span(m.started_at.as_deref(), m.finished_at.as_deref()),
        wall_ms: span(Some(&m.created_at), m.finished_at.as_deref()),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Accepted {
    pub accepted: usize,
}

pub type OnQueued = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub struct MessagesDeps {
    pub store: Store,
    pub now: Clock,
    pub poll_interval_ms: u64,
    pub lost_after_ms: i64,
    pub on_queued: Option<OnQueued>,
    /// Called once a workspace's init command has finished (e.g. to revoke its GitHub tokens).
    pub on_init_finished: Option<OnQueued>,
    pub observer: Arc<dyn Observer>,
}

#[derive(Clone)]
pub struct Messages(Arc<MessagesDeps>);

impl Messages {
    pub fn new(d: MessagesDeps) -> Self {
        Messages(Arc::new(d))
    }

    fn store(&self) -> &Store {
        &self.0.store
    }

    fn now_iso(&self) -> String {
        iso((self.0.now)())
    }

    async fn exists(&self, ns: &str, key: &str) -> CoreResult<bool> {
        Ok(self.store().get_workspace(ns, key).await?.is_some())
    }

    /// Returns the running message, or claims the oldest queued one.
    async fn claim(&self, ns: &str, key: &str) -> CoreResult<Option<Message>> {
        if let Some(w) = self.store().get_workspace(ns, key).await? {
            match w.value.init.as_ref().map(|i| i.status) {
                // Messages wait for the init command.
                Some(InitStatus::Pending | InitStatus::Running) => return Ok(None),
                Some(InitStatus::Failed) => {
                    self.fail_queued(ns, key, &init_failed_error(&w.value))
                        .await?;
                    return Ok(None);
                }
                _ => {}
            }
        }
        loop {
            let all = self.store().list_messages(ns, key).await?;
            if let Some(r) = all
                .iter()
                .find(|m| m.value.status == MessageStatus::Running)
            {
                return Ok(Some(r.value.clone()));
            }
            let Some(queued) = all
                .into_iter()
                .find(|m| m.value.status == MessageStatus::Queued)
            else {
                return Ok(None);
            };
            let at = self.now_iso();
            let mut m = queued.value;
            m.status = MessageStatus::Running;
            m.started_at = Some(at.clone());
            m.heartbeat_at = Some(at.clone());
            m.session_offset = Some(self.store().count_session(ns, key).await?);
            if self
                .store()
                .update_message(ns, key, &m, &queued.etag)
                .await?
            {
                // Starts the turn in the session log, before any of the agent's events for it.
                let marker = json!({ "type": TURN_EVENT, "messageId": m.id, "ts": at });
                self.store()
                    .append_session(ns, key, &[stringify(&marker)])
                    .await?;
                return Ok(Some(m));
            }
        }
    }

    /// The session events of a message: the lines after its turn marker, up to the next one.
    async fn events_of(&self, ns: &str, key: &str, m: &Message) -> CoreResult<Vec<SessionEvent>> {
        let Some(mut offset) = m.session_offset else {
            return Ok(vec![]);
        };
        let mut events = vec![];
        let mut in_turn = false;
        loop {
            let page = self
                .store()
                .read_session(ns, key, offset, READ_BUDGET)
                .await?;
            for line in &page.lines {
                let Some(event) = parse_event(line) else {
                    continue;
                };
                if event["type"] == TURN_EVENT {
                    if in_turn {
                        return Ok(events);
                    }
                    in_turn = event.get("messageId").and_then(|v| v.as_str()) == Some(&m.id);
                } else if in_turn {
                    events.push(event);
                }
            }
            if !page.more {
                return Ok(events);
            }
            offset = page.next_offset;
        }
    }

    /// `m` finished: adds its timings and usage.
    async fn finish(
        &self,
        ns: &str,
        key: &str,
        mut m: Message,
    ) -> CoreResult<(Message, Vec<SessionEvent>)> {
        let events = self.events_of(ns, key, &m).await?;
        m.timings = Some(timings_of(&m));
        if let Some(mut u) = build_usage(&events) {
            if let Some(total) = u.session_cost_usd {
                // Claude's cost record is a running total for the session.
                let earlier = self.store().list_messages(ns, key).await?;
                u.cost_usd = Some(claude_cost(
                    total,
                    earlier
                        .iter()
                        .filter(|e| e.value.id < m.id)
                        .filter_map(|e| e.value.usage.as_ref()?.session_cost_usd),
                ));
            }
            m.usage = Some(u);
        }
        Ok((m, events))
    }

    fn finished(&self, ns: &str, key: &str, m: &Message, events: &[SessionEvent]) {
        let wire = m.wire();
        notify(|| {
            self.0.observer.message_finished(&MessageFinished {
                namespace: ns,
                key,
                message: &wire,
                events,
            })
        });
    }

    pub async fn send(&self, ctx: &Ctx, ns: &str, key: &str, text: &str) -> CoreResult<Message> {
        self.send_idempotent(ctx, ns, key, text, None).await
    }

    pub async fn send_idempotent(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        text: &str,
        idempotency_key: Option<&str>,
    ) -> CoreResult<Message> {
        let Some(w) = self.store().get_workspace(ns, key).await? else {
            return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
        };
        if w.value.state.is_ended() {
            return err(ErrorKind::Conflict, terminated_conflict(key));
        }
        if let Some(idempotency_key) = idempotency_key {
            if let Some(m) = self
                .store()
                .get_idempotent_message(ns, key, idempotency_key)
                .await?
            {
                return Ok(m.wire());
            }
        }
        let at = (self.0.now)();
        let mut m = Message {
            id: new_id(at),
            text: text.into(),
            status: MessageStatus::Queued,
            created_at: iso(at),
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
        };
        let init_failed = w.value.init.as_ref().map(|i| i.status) == Some(InitStatus::Failed);
        if init_failed {
            m.status = MessageStatus::Failed;
            m.error = Some(init_failed_error(&w.value));
            m.finished_at = Some(m.created_at.clone());
            m.timings = Some(timings_of(&m));
        }
        if !self
            .store()
            .create_idempotent_message(ns, key, &m, idempotency_key)
            .await?
        {
            if let Some(idempotency_key) = idempotency_key {
                if let Some(existing) = self
                    .store()
                    .get_idempotent_message(ns, key, idempotency_key)
                    .await?
                {
                    return Ok(existing.wire());
                }
            }
            return err(ErrorKind::Conflict, "Message id collision; retry");
        }
        // Changes the workspace etag, so a concurrent idle-hibernate check or
        // terminate can't miss this message.
        let touched = touch(self.store(), &self.0.now, ns, key).await?;
        if touched.is_none_or(|t| t.state.is_ended()) {
            // Terminated meanwhile: the terminate may not have seen this message.
            self.cancel(ns, key, &m.id).await?;
            return err(ErrorKind::Conflict, terminated_conflict(key));
        }
        if init_failed {
            self.finished(ns, key, &m, &[]);
        } else if let Some(f) = &self.0.on_queued {
            f(ns, key);
        }
        Ok(m.wire())
    }

    async fn cancel(&self, ns: &str, key: &str, id: &str) -> CoreResult<()> {
        if let Some(m) = cancel_message(self.store(), &self.0.now, ns, key, id).await? {
            self.finished(ns, key, &m, &[]);
        }
        Ok(())
    }

    pub async fn list(&self, _ctx: &Ctx, ns: &str, key: &str) -> CoreResult<MessageList> {
        if !self.exists(ns, key).await? {
            return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
        }
        let items = self.store().list_messages(ns, key).await?;
        Ok(MessageList {
            items: items.into_iter().map(|m| m.value.wire()).collect(),
        })
    }

    /// Checks a box token against the hash on the workspace record.
    pub async fn authorize(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        token: Option<&str>,
    ) -> CoreResult<()> {
        let w = self.store().get_workspace(ns, key).await?;
        let token = token.filter(|t| !t.is_empty());
        let (Some(token), Some(w)) = (token, w) else {
            return err(ErrorKind::Unauthorized, "Invalid box token");
        };
        if !w
            .value
            .token_hash
            .as_deref()
            .is_some_and(|h| token_matches(token, h))
        {
            return err(ErrorKind::Unauthorized, "Invalid box token");
        }
        if !w.value.rotate_hashes.is_empty() {
            // The host has the new token, so the old ones can't be exchanged any more.
            let mut next = w.value.clone();
            next.rotate_hashes.clear();
            self.store().update_workspace(ns, &next, &w.etag).await?;
        }
        Ok(())
    }

    /// Exchanges a box token captured before a memory-snapshot resume for a new
    /// one. Only tokens listed in `rotate_hashes` qualify.
    pub async fn rotate_token(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        token: Option<&str>,
    ) -> CoreResult<String> {
        let token = token.filter(|t| !t.is_empty());
        loop {
            let w = self.store().get_workspace(ns, key).await?;
            let (Some(token), Some(w)) = (token, w) else {
                return err(ErrorKind::Unauthorized, "Invalid box token");
            };
            if !w
                .value
                .rotate_hashes
                .iter()
                .any(|h| token_matches(token, h))
            {
                return err(ErrorKind::Unauthorized, "Invalid box token");
            }
            let (fresh, hash) = new_box_token();
            let mut next = w.value.clone();
            next.token_hash = Some(hash);
            if self.store().update_workspace(ns, &next, &w.etag).await? {
                return Ok(fresh);
            }
        }
    }

    /// Sets (or with `None`, clears) the agent host's hold on hibernate.
    pub async fn hold_hibernate(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        reason: Option<String>,
    ) -> CoreResult<()> {
        loop {
            let Some(w) = self.store().get_workspace(ns, key).await? else {
                return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
            };
            if w.value.hibernate_hold == reason {
                return Ok(());
            }
            let mut next = w.value.clone();
            next.hibernate_hold = reason.clone();
            if self.store().update_workspace(ns, &next, &w.etag).await? {
                return Ok(());
            }
        }
    }

    /// Long-poll for the agent host: the running message if there is one (so a
    /// restarted host resumes it), else the oldest queued message claimed as
    /// running. `None` once `wait_ms` passes. Cancelled by dropping the future.
    pub async fn next(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        wait_ms: u64,
    ) -> CoreResult<Option<Message>> {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            if let Some(m) = self.claim(ns, key).await? {
                let (instructions, ttl_seconds) = match self.store().get_workspace(ns, key).await? {
                    Some(w) => (
                        w.value.instructions,
                        crate::duration_ms(&w.value.ttl).map(|ms| ms / 1000),
                    ),
                    None => (None, None),
                };
                return Ok(Some(Message {
                    instructions,
                    ttl_seconds,
                    ..m.wire()
                }));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            tokio::time::sleep(left.min(Duration::from_millis(self.0.poll_interval_ms))).await;
        }
    }

    /// Appends the box's session-log lines, redacted. Turn markers from the box are dropped.
    pub async fn append_events(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        lines: &[String],
    ) -> CoreResult<Accepted> {
        if !self.exists(ns, key).await? {
            return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
        }
        let kept: Vec<String> = lines
            .iter()
            .filter(|l| !is_init_event(l))
            .filter_map(|l| redact_line(l, TURN_EVENT))
            .collect();
        self.store().append_session(ns, key, &kept).await?;
        Ok(Accepted {
            accepted: kept.len(),
        })
    }

    /// Up to 2 MiB of the session log from line `offset`.
    pub async fn session(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        offset: f64,
    ) -> CoreResult<SessionPage> {
        if !self.exists(ns, key).await? {
            return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
        }
        let r = self
            .store()
            .read_session(ns, key, offset, READ_BUDGET)
            .await?;
        Ok(SessionPage {
            lines: r.lines,
            next_offset: r.next_offset,
            more: r.more,
        })
    }

    /// The agent host is still working on a running message.
    pub async fn heartbeat(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        id: &str,
    ) -> CoreResult<Message> {
        loop {
            let Some(existing) = self.store().get_message(ns, key, id).await? else {
                return err(ErrorKind::NotFound, format!("Message '{id}' not found"));
            };
            if existing.value.status != MessageStatus::Running {
                return err(
                    ErrorKind::Conflict,
                    format!(
                        "Message '{id}' is {}, not running",
                        existing.value.status.as_str()
                    ),
                );
            }
            let mut m = existing.value;
            m.heartbeat_at = Some(self.now_iso());
            if self
                .store()
                .update_message(ns, key, &m, &existing.etag)
                .await?
            {
                return Ok(m.wire());
            }
        }
    }

    /// Fails running messages with no heartbeat for `lost_after_ms`: the agent
    /// host died (and its agent with it). Returns how many were failed.
    pub async fn sweep_lost(&self, _ctx: &Ctx, namespaces: &[String]) -> CoreResult<u64> {
        let cutoff = ((self.0.now)() - self.0.lost_after_ms) as f64;
        let mut failed = 0;
        for ns in namespaces {
            let mut after: Option<String> = None;
            loop {
                let page = self
                    .store()
                    .list_workspaces(
                        ns,
                        &WorkspaceListOptions {
                            after: after.clone(),
                            limit: 100,
                            ..Default::default()
                        },
                    )
                    .await?;
                for w in &page {
                    if self.init_lost(w) {
                        let lost = self
                            .finish_init(ns, &w.key, Some(INIT_LOST_ERROR.into()), None)
                            .await;
                        if lost.is_ok() {
                            failed += 1;
                        }
                    }
                    for Versioned { value, etag } in self.store().list_messages(ns, &w.key).await? {
                        let seen = parse_f(
                            value
                                .heartbeat_at
                                .as_deref()
                                .or(value.started_at.as_deref())
                                .unwrap_or(&value.created_at),
                        );
                        if value.status != MessageStatus::Running || seen > cutoff {
                            continue;
                        }
                        let mut m = value;
                        m.status = MessageStatus::Failed;
                        m.error = Some(LOST_ERROR.into());
                        m.finished_at = Some(self.now_iso());
                        let (m, events) = self.finish(ns, &w.key, m).await?;
                        if self.store().update_message(ns, &w.key, &m, &etag).await? {
                            failed += 1;
                            self.finished(ns, &w.key, &m, &events);
                        }
                    }
                }
                after = page.last().map(|w| w.key.clone());
                if page.len() < 100 {
                    break;
                }
            }
        }
        Ok(failed)
    }

    fn init_lost(&self, w: &StoredWorkspace) -> bool {
        let Some(init) = w.init.as_ref() else {
            return false;
        };
        let started = init.started_at.as_deref().map_or(f64::MAX, parse_f);
        let cutoff = ((self.0.now)() - INIT_TIMEOUT_MS - self.0.lost_after_ms) as f64;
        init.status == InitStatus::Running && started <= cutoff
    }

    /// Fails every queued message of a workspace with `error`.
    async fn fail_queued(&self, ns: &str, key: &str, error: &str) -> CoreResult<()> {
        for Versioned { value, etag } in self.store().list_messages(ns, key).await? {
            if value.status != MessageStatus::Queued {
                continue;
            }
            let mut m = value;
            m.status = MessageStatus::Failed;
            m.error = Some(error.into());
            m.finished_at = Some(self.now_iso());
            m.timings = Some(timings_of(&m));
            // A concurrent change wins; the next claim tries again.
            if self.store().update_message(ns, key, &m, &etag).await? {
                self.finished(ns, key, &m, &[]);
            }
        }
        Ok(())
    }

    /// For the agent host: the workspace's init command, claimed as running if it
    /// was pending. `None` when the namespace had no `init` when it was created.
    pub async fn init_claim(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
    ) -> CoreResult<Option<InitClaim>> {
        loop {
            let Some(w) = self.store().get_workspace(ns, key).await? else {
                return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
            };
            let (Some(init), Some(command)) = (&w.value.init, &w.value.init_command) else {
                return Ok(None);
            };
            if init.status != InitStatus::Pending {
                return Ok(Some(InitClaim {
                    status: init.status,
                    command: None,
                }));
            }
            let at = self.now_iso();
            let mut next = w.value.clone();
            if let Some(i) = next.init.as_mut() {
                i.status = InitStatus::Running;
                i.started_at = Some(at.clone());
            }
            if self.store().update_workspace(ns, &next, &w.etag).await? {
                let marker =
                    json!({ "type": INIT_EVENT, "ts": at, "data": { "command": command } });
                self.store()
                    .append_session(ns, key, &[stringify(&marker)])
                    .await?;
                return Ok(Some(InitClaim {
                    status: InitStatus::Running,
                    command: Some(command.clone()),
                }));
            }
        }
    }

    /// Appends a chunk of the running init command's output to the session log, redacted.
    pub async fn init_output(&self, _ctx: &Ctx, ns: &str, key: &str, text: &str) -> CoreResult<()> {
        let Some(w) = self.store().get_workspace(ns, key).await? else {
            return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
        };
        if w.value.init.as_ref().map(|i| i.status) != Some(InitStatus::Running) {
            return err(ErrorKind::Conflict, "Init is not running");
        }
        let line =
            json!({ "type": INIT_OUTPUT_EVENT, "ts": self.now_iso(), "data": { "text": text } });
        if let Some(l) = redact_line(&stringify(&line), TURN_EVENT) {
            self.store().append_session(ns, key, &[l]).await?;
        }
        Ok(())
    }

    /// The agent host's init outcome: `error` `None` is success. Reposting the
    /// same outcome succeeds again; anything else for a finished init is a `Conflict`.
    pub async fn init_result(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        error: Option<String>,
        log_tail: Option<String>,
    ) -> CoreResult<crate::types::Workspace> {
        self.finish_init(ns, key, error, log_tail).await
    }

    async fn finish_init(
        &self,
        ns: &str,
        key: &str,
        error: Option<String>,
        log_tail: Option<String>,
    ) -> CoreResult<crate::types::Workspace> {
        let status = if error.is_some() {
            InitStatus::Failed
        } else {
            InitStatus::Done
        };
        loop {
            let Some(w) = self.store().get_workspace(ns, key).await? else {
                return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
            };
            let Some(init) = w.value.init.clone() else {
                return err(
                    ErrorKind::NotFound,
                    format!("Workspace '{key}' has no init"),
                );
            };
            if init.status == status && init.error == error {
                return Ok(w.value.wire());
            }
            if init.status != InitStatus::Running {
                return err(
                    ErrorKind::Conflict,
                    format!(
                        "Init of '{key}' is {}, not running",
                        init_status_str(init.status)
                    ),
                );
            }
            let mut next = w.value.clone();
            next.init = Some(crate::types::WorkspaceInit {
                status,
                finished_at: Some(self.now_iso()),
                log_tail: log_tail
                    .as_deref()
                    .filter(|_| status == InitStatus::Failed)
                    .map(|t| redact_text(tail_chars(t, LOG_TAIL_MAX))),
                error: error.clone(),
                ..init
            });
            // Finishing init is activity: it pushes out idle hibernate and expiry.
            if !next.state.is_ended() {
                next.last_active_at = self.now_iso();
                next.expires_at = crate::lifecycle::expires_at(&next.last_active_at, &next.ttl);
            }
            if !self.store().update_workspace(ns, &next, &w.etag).await? {
                continue;
            }
            if let Some(f) = &self.0.on_init_finished {
                f(ns, key);
            }
            if status == InitStatus::Failed {
                self.fail_queued(ns, key, &init_failed_error(&next)).await?;
            } else if let Some(f) = &self.0.on_queued {
                // Queued messages can run now.
                f(ns, key);
            }
            return Ok(next.wire());
        }
    }

    pub async fn complete(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        id: &str,
        result: &MessageResult,
    ) -> CoreResult<Message> {
        let Some(existing) = self.store().get_message(ns, key, id).await? else {
            return err(ErrorKind::NotFound, format!("Message '{id}' not found"));
        };
        let e = &existing.value;
        // A retried post of the same result (e.g. the first reply was lost) succeeds again.
        let same = match result {
            MessageResult::Answer { answer, .. } => {
                e.status == MessageStatus::Done && e.answer.as_ref() == Some(answer)
            }
            MessageResult::Error { error } => {
                e.status == MessageStatus::Failed && e.error.as_ref() == Some(error)
            }
        };
        if same {
            return Ok(e.wire());
        }
        if e.status != MessageStatus::Running {
            return err(
                ErrorKind::Conflict,
                format!("Message '{id}' is {}, not running", e.status.as_str()),
            );
        }
        let mut m = existing.value.clone();
        match result {
            MessageResult::Answer { answer, .. } => {
                m.status = MessageStatus::Done;
                m.answer = Some(answer.clone());
            }
            MessageResult::Error { error } => {
                m.status = MessageStatus::Failed;
                m.error = Some(error.clone());
            }
        }
        m.finished_at = Some(self.now_iso());
        let (m, events) = self.finish(ns, key, m).await?;
        if !self
            .store()
            .update_message(ns, key, &m, &existing.etag)
            .await?
        {
            return err(
                ErrorKind::Conflict,
                format!("Message '{id}' was modified concurrently"),
            );
        }
        if matches!(result, MessageResult::Answer { done: true, .. }) {
            expire_now(self.store(), &self.0.now, ns, key).await?;
        } else {
            touch(self.store(), &self.0.now, ns, key).await?;
        }
        self.finished(ns, key, &m, &events);
        Ok(m.wire())
    }
}

fn init_status_str(s: InitStatus) -> &'static str {
    match s {
        InitStatus::Pending => "pending",
        InitStatus::Running => "running",
        InitStatus::Done => "done",
        InitStatus::Failed => "failed",
    }
}

fn terminated_conflict(key: &str) -> String {
    format!("Workspace '{key}' is terminated")
}

/// Ends a queued or running message as `cancelled`; a no-op once it has finished.
pub(crate) async fn cancel_message(
    store: &crate::store::Store,
    now: &crate::time::Clock,
    ns: &str,
    key: &str,
    id: &str,
) -> CoreResult<Option<Message>> {
    loop {
        let Some(existing) = store.get_message(ns, key, id).await? else {
            return Ok(None);
        };
        if existing.value.status.is_finished() {
            return Ok(None);
        }
        let mut m = existing.value;
        m.status = MessageStatus::Cancelled;
        m.error = Some("Workspace terminated".into());
        m.finished_at = Some(iso(now()));
        m.timings = Some(timings_of(&m));
        if store.update_message(ns, key, &m, &existing.etag).await? {
            return Ok(Some(m));
        }
    }
}

fn init_failed_error(w: &StoredWorkspace) -> String {
    let why = w
        .init
        .as_ref()
        .and_then(|i| i.error.as_deref())
        .unwrap_or("unknown error");
    format!("{INIT_FAILED_PREFIX} {why}")
}

/// Service-written init lines, which boxes may not send as events. Parsed, not
/// matched as text: an escaped type would decode to one after redaction.
fn is_init_event(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|v| v.get("type")?.as_str().map(|t| t.starts_with(INIT_EVENT)))
        .unwrap_or(false)
}

/// The last `n` characters of `s`.
fn tail_chars(s: &str, n: usize) -> &str {
    match s.char_indices().rev().nth(n.saturating_sub(1)) {
        Some((i, _)) if n > 0 => &s[i..],
        _ => s,
    }
}

/// Masks secrets in free text the way session lines are masked.
fn redact_text(s: &str) -> String {
    let line = stringify(&json!({ "type": "x", "text": s }));
    redact_line(&line, "")
        .and_then(|l| serde_json::from_str::<serde_json::Value>(&l).ok())
        .and_then(|v| v.get("text")?.as_str().map(String::from))
        .unwrap_or_default()
}

/// `Buffer.from(hex, "hex")`: decodes leading hex pairs, stopping at the first invalid one.
fn token_matches(token: &str, expected: &str) -> bool {
    let a = hex::decode(hash_token(token)).unwrap_or_default();
    let b = hex_prefix_decode(expected);
    a.len() == b.len() && bool::from(a.ct_eq(&b))
}

fn hex_prefix_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = vec![];
    for pair in b.chunks(2) {
        if pair.len() < 2 {
            break;
        }
        match u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("zz"), 16) {
            Ok(v) => out.push(v),
            Err(_) => break,
        }
    }
    out
}
