# ws-telemetry

`start_telemetry(TelemetryOptions { endpoint, service_name })`: OpenTelemetry export for the service, on the `opentelemetry` crates with OTLP/HTTP exporters. Without an `endpoint` it starts nothing and every hook is a no-op.

It returns:

- `observer`: a core `Observer` that turns finished messages into a `message` trace (`queue`, `run`, and model, tool and sub-agent spans from `build_spans`, for Copilot events or Claude Code records) and box operations into `box.<kind>` spans, and records the metrics.
- `trace_request`: runs one HTTP request in a server span.
- `trace_core`: runs one core call in a `core.<group>.<fn>` span (the server applies it per handler).
- `log(level, msg, attrs)`: JSON lines with the active `trace_id`.
- `shutdown()`: flushes the exporters.

Span, metric and log shapes: `docs/design/telemetry.md`.

## Boundaries

Export only. No business logic and no reading back: usage and lifecycle data come from the store via core, never from a telemetry backend. Does not read config; `crates/server/src/main.rs` passes the endpoint in. The OpenTelemetry crates are used here and used nowhere else.
