//! OpenTelemetry for the service: per-message and box lifecycle spans and
//! metrics (via core's `Observer`), HTTP server spans, core spans and JSON logs.
//! Every hook is a no-op without an OTLP endpoint.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opentelemetry::metrics::{Counter, Histogram, MeterProvider as _};
use opentelemetry::trace::{SpanKind, Status, TraceContextExt, Tracer as _, TracerProvider as _};
use opentelemetry::{Context, InstrumentationScope, KeyValue, Value as OtelValue};
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::trace::{Tracer, TracerProvider};
use opentelemetry_sdk::{runtime, Resource};
use serde_json::{Map, Value};
use ws_core::spans::SpanKind as EventKind;
use ws_core::types::{LifecycleEvent, Message, MessageStatus};
use ws_core::{build_spans, CoreError, EventSpan, MessageFinished, Observer};

pub use opentelemetry::trace::FutureExt;
use opentelemetry_otlp::WithExportConfig;

const SCOPE: &str = "@workspaces/telemetry";

#[derive(Debug, Clone, Default)]
pub struct TelemetryOptions {
    /// OTLP/HTTP endpoint, e.g. `http://localhost:4318`. Telemetry is off without one.
    pub endpoint: Option<String>,
    pub service_name: Option<String>,
    pub service_version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

/// The JSON log line, with the active `trace_id` and `span_id` when there is one.
pub fn log_line(level: Level, msg: &str, attrs: Map<String, Value>) -> String {
    let mut line = Map::new();
    line.insert("time".into(), ws_core::time::iso(now_ms()).into());
    line.insert("level".into(), level.as_str().into());
    line.insert("msg".into(), msg.into());
    let cx = Context::current();
    let sc = cx.span().span_context().clone();
    if sc.is_valid() {
        line.insert("trace_id".into(), sc.trace_id().to_string().into());
        line.insert("span_id".into(), sc.span_id().to_string().into());
    }
    for (k, v) in attrs {
        line.insert(k, v);
    }
    ws_store::js::stringify(&Value::Object(line))
}

/// One JSON line: `info` on stdout, others on stderr.
pub fn log(level: Level, msg: &str, attrs: Map<String, Value>) {
    let line = log_line(level, msg, attrs);
    if level == Level::Info {
        println!("{line}");
    } else {
        eprintln!("{line}");
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[derive(Clone)]
pub struct Telemetry {
    pub enabled: bool,
    inner: Option<Arc<Inner>>,
}

struct Inner {
    tracer: Tracer,
    traces: TracerProvider,
    meters: SdkMeterProvider,
    instruments: Instruments,
}

struct Instruments {
    message_count: Counter<u64>,
    message_duration: Histogram<f64>,
    queue_duration: Histogram<f64>,
    token_usage: Counter<f64>,
    credits: Counter<f64>,
    cost: Counter<f64>,
    tool_calls: Counter<u64>,
    box_duration: Histogram<f64>,
}

/// Starts the OpenTelemetry SDK when an endpoint is given (needs a tokio runtime).
pub fn start_telemetry(o: TelemetryOptions) -> Result<Telemetry, String> {
    let Some(endpoint) = o.endpoint.filter(|e| !e.is_empty()) else {
        return Ok(Telemetry {
            enabled: false,
            inner: None,
        });
    };
    let base = endpoint.trim_end_matches('/').to_string();
    let resource = Resource::new([KeyValue::new(
        "service.name",
        o.service_name.unwrap_or_else(|| "workspaces".into()),
    )]);
    let spans = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(format!("{base}/v1/traces"))
        .build()
        .map_err(|e| e.to_string())?;
    let traces = TracerProvider::builder()
        .with_batch_exporter(spans, runtime::Tokio)
        .with_resource(resource.clone())
        .build();
    let metrics = opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .with_endpoint(format!("{base}/v1/metrics"))
        .build()
        .map_err(|e| e.to_string())?;
    let reader = PeriodicReader::builder(metrics, runtime::Tokio)
        .with_interval(Duration::from_secs(15))
        .build();
    let meters = SdkMeterProvider::builder()
        .with_reader(reader)
        .with_resource(resource)
        .build();

    let mut scope = InstrumentationScope::builder(SCOPE);
    if let Some(v) = o.service_version.clone() {
        scope = scope.with_version(v);
    }
    let scope = scope.build();
    let tracer = traces.tracer_with_scope(scope.clone());
    let meter = meters.meter_with_scope(scope);
    let instruments = Instruments {
        message_count: meter
            .u64_counter("workspaces.messages")
            .with_description("Finished messages, by outcome.")
            .build(),
        message_duration: meter
            .f64_histogram("workspaces.message.duration")
            .with_description("Message time from queued to finished, by outcome.")
            .with_unit("s")
            .build(),
        queue_duration: meter
            .f64_histogram("workspaces.message.queue.duration")
            .with_description("Message time from queued to claimed by the agent host.")
            .with_unit("s")
            .build(),
        token_usage: meter
            .f64_counter("gen_ai.client.token.usage")
            .with_description("Tokens by model and type (input, output, cache_read).")
            .with_unit("{token}")
            .build(),
        credits: meter
            .f64_counter("workspaces.ai_credits")
            .with_description("AI credits (AIC) reported by Copilot, by model.")
            .build(),
        cost: meter
            .f64_counter("workspaces.cost")
            .with_description(
                "API-list-price cost reported by Claude Code (not what a subscription bills).",
            )
            .with_unit("USD")
            .build(),
        tool_calls: meter
            .u64_counter("workspaces.tool.calls")
            .with_description("Tool calls, by tool and outcome.")
            .build(),
        box_duration: meter
            .f64_histogram("workspaces.box.operation.duration")
            .with_description(
                "Box create (cold start), hibernate and resume, by outcome and trigger.",
            )
            .with_unit("s")
            .build(),
    };
    Ok(Telemetry {
        enabled: true,
        inner: Some(Arc::new(Inner {
            tracer,
            traces,
            meters,
            instruments,
        })),
    })
}

fn at(ms: f64) -> SystemTime {
    UNIX_EPOCH + Duration::from_micros((ms.max(0.0) * 1000.0) as u64)
}

fn ms(iso: Option<&str>) -> Option<f64> {
    iso.and_then(ws_core::time::parse).map(|v| v as f64)
}

fn kv(k: &str, v: &Value) -> Option<KeyValue> {
    let v: OtelValue = match v {
        Value::String(s) => s.clone().into(),
        Value::Bool(b) => (*b).into(),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.into(),
            None => n.as_f64()?.into(),
        },
        _ => return None,
    };
    Some(KeyValue::new(k.to_string(), v))
}

fn num(n: f64) -> OtelValue {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        (n as i64).into()
    } else {
        n.into()
    }
}

fn outcome_of(m: &Message) -> &'static str {
    if m.usage.as_ref().is_some_and(|u| u.aborted) {
        return "aborted";
    }
    if m.status == MessageStatus::Failed
        && m.error.as_deref().is_some_and(|e| e.starts_with("lost"))
    {
        return "lost";
    }
    m.status.as_str()
}

impl Inner {
    fn start(
        &self,
        name: String,
        start: Option<f64>,
        kind: SpanKind,
        attrs: Vec<KeyValue>,
        parent: &Context,
    ) -> Context {
        let mut b = self
            .tracer
            .span_builder(name)
            .with_kind(kind)
            .with_attributes(attrs);
        if let Some(s) = start {
            b = b.with_start_time(at(s));
        }
        parent.with_span(b.start_with_context(&self.tracer, parent))
    }

    fn end(cx: &Context, ok: bool, end: Option<f64>, message: Option<&str>) {
        let span = cx.span();
        if !ok {
            span.set_status(match message {
                Some(m) => Status::error(m.to_string()),
                None => Status::error(""),
            });
        }
        match end {
            Some(e) => span.end_with_timestamp(at(e)),
            None => span.end(),
        }
    }

    /// Model, tool and sub-agent spans under `run`, nested by sub-agent `toolCallId`.
    fn event_spans(&self, run: &Context, spans: &[EventSpan]) {
        let mut parents: std::collections::HashMap<String, Context> = Default::default();
        for s in spans {
            let parent = s
                .parent_id
                .as_ref()
                .and_then(|p| parents.get(p))
                .unwrap_or(run)
                .clone();
            let attrs = s.attributes.iter().filter_map(|(k, v)| kv(k, v)).collect();
            let cx = self.start(
                s.name.clone(),
                Some(s.start_ms),
                SpanKind::Internal,
                attrs,
                &parent,
            );
            if s.kind == EventKind::Subagent {
                parents.insert(s.id.clone(), cx.clone());
            }
            Self::end(&cx, s.ok, Some(s.end_ms), None);
        }
    }

    fn message_finished(&self, info: &MessageFinished<'_>) {
        let m = info.message;
        let outcome = outcome_of(m);
        let created = ms(Some(&m.created_at));
        let started = ms(m.started_at.as_deref());
        let finished = ms(m.finished_at.as_deref());
        let ws = || {
            vec![KeyValue::new(
                "workspaces.namespace",
                info.namespace.to_string(),
            )]
        };
        let mut attrs = ws();
        attrs.push(KeyValue::new("workspaces.workspace", info.key.to_string()));
        attrs.push(KeyValue::new("workspaces.message.id", m.id.clone()));
        attrs.push(KeyValue::new("workspaces.message.outcome", outcome));
        if let Some(u) = &m.usage {
            for (k, v) in [
                ("workspaces.message.aic", u.aic),
                ("workspaces.message.premium_requests", u.premium_requests),
                ("gen_ai.usage.input_tokens", u.tokens.input),
                ("gen_ai.usage.output_tokens", u.tokens.output),
                ("workspaces.message.llm_calls", u.llm.calls),
                ("workspaces.message.tool_calls", u.tool_calls),
                ("workspaces.message.tool_failures", u.tool_failures),
            ] {
                attrs.push(KeyValue::new(k, num(v)));
            }
            if let Some(c) = u.cost_usd {
                attrs.push(KeyValue::new("workspaces.message.cost_usd", num(c)));
            }
        }
        let ok = m.status == MessageStatus::Done;
        let root = self.start(
            "message".into(),
            created,
            SpanKind::Internal,
            attrs,
            &Context::new(),
        );
        let ins = &self.instruments;
        if let Some(started) = started {
            let q = self.start("queue".into(), created, SpanKind::Internal, vec![], &root);
            Self::end(&q, true, Some(started), None);
            let run = self.start(
                "run".into(),
                Some(started),
                SpanKind::Internal,
                vec![],
                &root,
            );
            let spans = build_spans(info.events);
            self.event_spans(&run, &spans);
            for s in spans.iter().filter(|s| s.kind == EventKind::Tool) {
                let mut a = ws();
                let tool = match s.attributes.get("gen_ai.tool.name") {
                    Some(Value::String(t)) => t.clone(),
                    Some(v) => v.to_string(),
                    None => "undefined".into(),
                };
                a.push(KeyValue::new("gen_ai.tool.name", tool));
                a.push(KeyValue::new("outcome", if s.ok { "ok" } else { "failed" }));
                ins.tool_calls.add(1, &a);
            }
            Self::end(&run, ok, finished, m.error.as_deref());
            if let Some(c) = created {
                ins.queue_duration.record((started - c) / 1000.0, &ws());
            }
        }
        Self::end(&root, ok, finished, m.error.as_deref());
        let mut a = ws();
        a.push(KeyValue::new("outcome", outcome));
        ins.message_count.add(1, &a);
        if let (Some(f), Some(c)) = (finished, created) {
            ins.message_duration.record((f - c) / 1000.0, &a);
        }
        if let Some(c) = m.usage.as_ref().and_then(|u| u.cost_usd) {
            ins.cost.add(c, &ws());
        }
        for mu in m.usage.iter().flat_map(|u| &u.models) {
            let base = || {
                let mut a = ws();
                a.push(KeyValue::new("gen_ai.request.model", mu.model.clone()));
                a
            };
            for (t, v) in [
                ("input", mu.tokens.input),
                ("output", mu.tokens.output),
                ("cache_read", mu.tokens.cache_read),
            ] {
                let mut a = base();
                a.push(KeyValue::new("gen_ai.token.type", t));
                ins.token_usage.add(v, &a);
            }
            ins.credits.add(mu.nano_aiu / 1e9, &base());
        }
        let sc = root.span().span_context().clone();
        let mut attrs = Map::new();
        attrs.insert("trace_id".into(), sc.trace_id().to_string().into());
        attrs.insert("span_id".into(), sc.span_id().to_string().into());
        attrs.insert("namespace".into(), info.namespace.into());
        attrs.insert("workspace".into(), info.key.into());
        attrs.insert("message".into(), m.id.clone().into());
        attrs.insert("outcome".into(), outcome.into());
        log(Level::Info, "message finished", attrs);
    }

    fn lifecycle_recorded(&self, namespace: &str, key: &str, e: &LifecycleEvent) {
        let base = vec![
            KeyValue::new("workspaces.namespace", namespace.to_string()),
            KeyValue::new("workspaces.box.operation", e.kind.as_str()),
            KeyValue::new("workspaces.box.trigger", e.trigger.as_str()),
            KeyValue::new("outcome", if e.ok { "ok" } else { "failed" }),
        ];
        let mut attrs = base.clone();
        attrs.push(KeyValue::new("workspaces.workspace", key.to_string()));
        let cx = self.start(
            format!("box.{}", e.kind.as_str()),
            ms(Some(&e.started_at)),
            SpanKind::Internal,
            attrs,
            &Context::new(),
        );
        Self::end(&cx, e.ok, ms(Some(&e.finished_at)), e.error.as_deref());
        self.instruments
            .box_duration
            .record(e.duration_ms / 1000.0, &base);
        let sc = cx.span().span_context().clone();
        let mut a = Map::new();
        a.insert("trace_id".into(), sc.trace_id().to_string().into());
        a.insert("span_id".into(), sc.span_id().to_string().into());
        a.insert("namespace".into(), namespace.into());
        a.insert("workspace".into(), key.into());
        a.insert("trigger".into(), e.trigger.as_str().into());
        a.insert("duration_ms".into(), e.duration_ms.into());
        if let Some(err) = &e.error {
            a.insert("error".into(), err.clone().into());
        }
        log(
            if e.ok { Level::Info } else { Level::Warn },
            &format!("box {}", e.kind.as_str()),
            a,
        );
    }
}

struct TelemetryObserver(Arc<Inner>);

impl Observer for TelemetryObserver {
    fn message_finished(&self, info: &MessageFinished<'_>) {
        self.0.message_finished(info);
    }
    fn lifecycle_recorded(&self, namespace: &str, key: &str, event: &LifecycleEvent) {
        self.0.lifecycle_recorded(namespace, key, event);
    }
}

impl Telemetry {
    /// Telemetry that is off: no spans, no metrics.
    pub fn disabled() -> Self {
        Telemetry {
            enabled: false,
            inner: None,
        }
    }

    /// Hooks for `create_core`; `None` when telemetry is off.
    pub fn observer(&self) -> Option<Arc<dyn Observer>> {
        self.inner
            .clone()
            .map(|i| Arc::new(TelemetryObserver(i)) as Arc<dyn Observer>)
    }

    /// Runs one HTTP request in a server span named `<method> <route>`; `run` returns the status.
    pub async fn trace_request<F: Future<Output = u16>>(
        &self,
        method: &str,
        path: &str,
        route: &str,
        run: F,
    ) -> u16 {
        let Some(inner) = &self.inner else {
            return run.await;
        };
        let attrs = vec![
            KeyValue::new("http.request.method", method.to_string()),
            KeyValue::new("url.path", path.to_string()),
        ];
        let cx = inner.start(
            format!("{method} {path}"),
            None,
            SpanKind::Server,
            attrs,
            &Context::current(),
        );
        let status = run.with_context(cx.clone()).await;
        let span = cx.span();
        span.update_name(format!("{method} {route}"));
        span.set_attribute(KeyValue::new("http.route", route.to_string()));
        span.set_attribute(KeyValue::new("http.response.status_code", status as i64));
        if status >= 500 {
            span.set_status(Status::error(""));
        }
        span.end();
        status
    }

    /// Runs one core call in a span named `core.<group>.<fn>`; an `Err` marks it failed with the error code.
    pub async fn trace_core<T, F: Future<Output = Result<T, CoreError>>>(
        &self,
        name: &str,
        run: F,
    ) -> Result<T, CoreError> {
        let Some(inner) = &self.inner else {
            return run.await;
        };
        let cx = inner.start(
            name.to_string(),
            None,
            SpanKind::Internal,
            vec![],
            &Context::current(),
        );
        let out = run.with_context(cx.clone()).await;
        if let Err(e) = &out {
            cx.span()
                .set_status(Status::error(e.kind.as_str().to_string()));
        }
        cx.span().end();
        out
    }

    /// Flushes and stops the exporters. Blocks: call it off the async runtime (e.g. `spawn_blocking`).
    pub fn shutdown(&self) {
        if let Some(i) = &self.inner {
            let _ = i.traces.shutdown();
            let _ = i.meters.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_without_endpoint() {
        let t = start_telemetry(TelemetryOptions::default()).unwrap();
        assert!(!t.enabled);
        assert!(t.observer().is_none());
    }

    #[test]
    fn log_lines_are_json_without_trace_outside_spans() {
        let mut a = Map::new();
        a.insert("n".into(), 1.0.into());
        let line: Value = serde_json::from_str(&log_line(Level::Warn, "hi", a)).unwrap();
        assert_eq!(line["level"], "warn");
        assert_eq!(line["msg"], "hi");
        assert_eq!(line["n"], 1);
        assert!(line.get("trace_id").is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn spans_carry_trace_ids_into_logs() {
        let t = start_telemetry(TelemetryOptions {
            endpoint: Some("http://127.0.0.1:9".into()),
            ..Default::default()
        })
        .unwrap();
        let line = t
            .trace_core("core.test.run", async {
                Ok::<_, CoreError>(log_line(Level::Info, "x", Map::new()))
            })
            .await
            .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["trace_id"].as_str().unwrap().len(), 32);
        tokio::task::spawn_blocking(move || t.shutdown())
            .await
            .unwrap();
    }
}
