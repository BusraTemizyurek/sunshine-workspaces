//! Request validation matching the contract's zod schemas, including the
//! issue list zod puts in a 400's `detail` (`JSON.stringify(issues, null, 2)`).

use serde_json::{Map, Value};
use ws_store::js;

const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

type Path = Vec<Value>;

#[derive(Debug, Default)]
pub struct Issues {
    list: Vec<(Value, bool)>,
}

impl Issues {
    fn push(&mut self, fields: Vec<(&str, Value)>, abort: bool) {
        let map: Map<String, Value> = fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        self.list.push((Value::Object(map), abort));
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    fn aborted(&self) -> bool {
        self.list.iter().any(|(_, abort)| *abort)
    }

    fn values(&self) -> Vec<Value> {
        self.list.iter().map(|(v, _)| v.clone()).collect()
    }

    /// zod's `error.message`.
    pub fn message(&self) -> String {
        js::stringify_pretty(&Value::Array(self.values()))
    }
}

fn path_value(path: &Path) -> Value {
    Value::Array(path.clone())
}

fn with(path: &Path, seg: impl Into<Value>) -> Path {
    let mut p = path.clone();
    p.push(seg.into());
    p
}

fn type_name(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn invalid_type(issues: &mut Issues, expected: &str, path: &Path, got: Option<&Value>) {
    issues.push(
        vec![
            ("expected", expected.into()),
            ("code", "invalid_type".into()),
            ("path", path_value(path)),
            (
                "message",
                format!(
                    "Invalid input: expected {expected}, received {}",
                    type_name(got)
                )
                .into(),
            ),
        ],
        true,
    );
}

fn bound(issues: &mut Issues, big: bool, origin: &str, limit: f64, path: &Path, what: &str) {
    let (code, key, op, word) = if big {
        ("too_big", "maximum", "<=", "Too big")
    } else {
        ("too_small", "minimum", ">=", "Too small")
    };
    let n = js::number(limit);
    let message = match origin {
        "string" => format!("{word}: expected string to have {op}{n} characters"),
        "array" => format!("{word}: expected array to have {op}{n} items"),
        _ => format!("{word}: expected {what} to be {op}{n}"),
    };
    issues.push(
        vec![
            ("origin", origin.into()),
            ("code", code.into()),
            (key, js::num(limit)),
            ("inclusive", true.into()),
            ("path", path_value(path)),
            ("message", message.into()),
        ],
        false,
    );
}

/// `z.number()` with optional `.int()`, `.min()` and `.max()`.
#[derive(Clone, Copy, Default)]
pub struct Num {
    pub int: bool,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

impl Num {
    fn check(self, issues: &mut Issues, n: f64, path: &Path) -> bool {
        if !n.is_finite() {
            let received = if n.is_nan() {
                "NaN"
            } else if n > 0.0 {
                "Infinity"
            } else {
                "-Infinity"
            };
            issues.push(
                vec![
                    ("expected", "number".into()),
                    ("code", "invalid_type".into()),
                    ("received", received.into()),
                    ("path", path_value(path)),
                    (
                        "message",
                        format!("Invalid input: expected number, received {received}").into(),
                    ),
                ],
                true,
            );
            return false;
        }
        if self.int {
            if n.fract() != 0.0 {
                issues.push(
                    vec![
                        ("expected", "int".into()),
                        ("format", "safeint".into()),
                        ("code", "invalid_type".into()),
                        ("path", path_value(path)),
                        (
                            "message",
                            "Invalid input: expected int, received number".into(),
                        ),
                    ],
                    true,
                );
                return false;
            }
            if n.abs() > MAX_SAFE {
                let big = n > 0.0;
                let (code, key, op, word) = if big {
                    ("too_big", "maximum", "<=", "Too big")
                } else {
                    ("too_small", "minimum", ">=", "Too small")
                };
                let limit = if big { MAX_SAFE } else { -MAX_SAFE };
                issues.push(
                    vec![
                        ("code", code.into()),
                        (key, js::num(limit)),
                        (
                            "note",
                            "Integers must be within the safe integer range.".into(),
                        ),
                        ("origin", "int".into()),
                        ("inclusive", true.into()),
                        ("path", path_value(path)),
                        (
                            "message",
                            format!("{word}: expected int to be {op}{}", js::number(limit)).into(),
                        ),
                    ],
                    false,
                );
            }
        }
        let before = issues.list.len();
        if let Some(min) = self.min.filter(|m| n < *m) {
            bound(issues, false, "number", min, path, "number");
        }
        if let Some(max) = self.max.filter(|m| n > *m) {
            bound(issues, true, "number", max, path, "number");
        }
        issues.list.len() == before
    }

    /// A JSON value as `z.number()…`.
    pub fn value(self, issues: &mut Issues, v: Option<&Value>, path: &Path) -> Option<f64> {
        match v {
            Some(Value::Number(n)) => {
                let n = n.as_f64().unwrap_or(f64::NAN);
                self.check(issues, n, path).then_some(n)
            }
            other => {
                invalid_type(issues, "number", path, other);
                None
            }
        }
    }

    /// A query string as `z.coerce.number()…`, with `default` when absent.
    pub fn coerce(
        self,
        issues: &mut Issues,
        v: Option<&str>,
        default: f64,
        path: &Path,
    ) -> Option<f64> {
        let Some(s) = v else {
            return Some(default);
        };
        let n = js_number(s);
        self.check(issues, n, path).then_some(n)
    }
}

/// JavaScript's `Number(string)`.
pub fn js_number(s: &str) -> f64 {
    let t = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if t.is_empty() {
        return 0.0;
    }
    let lower = t.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0.0, |acc, c| {
                acc * radix as f64 + c.to_digit(radix).unwrap() as f64
            });
        }
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re =
        RE.get_or_init(|| regex::Regex::new(r"^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$").unwrap());
    if !re.is_match(t) {
        return f64::NAN;
    }
    t.parse().unwrap_or(f64::NAN)
}

/// `z.string()` with optional length bounds and a regex.
#[derive(Clone, Copy, Default)]
pub struct Str<'a> {
    pub min: Option<usize>,
    pub max: Option<usize>,
    /// `(regex, pattern as zod prints it, message)`.
    pub regex: Option<(&'a regex::Regex, &'a str, &'a str)>,
}

impl Str<'_> {
    pub fn value(self, issues: &mut Issues, v: Option<&Value>, path: &Path) -> Option<String> {
        let Some(Value::String(s)) = v else {
            invalid_type(issues, "string", path, v);
            return None;
        };
        let before = issues.list.len();
        let len = js::len16(s);
        if let Some(min) = self.min.filter(|m| len < *m) {
            bound(issues, false, "string", min as f64, path, "string");
        }
        if let Some(max) = self.max.filter(|m| len > *m) {
            bound(issues, true, "string", max as f64, path, "string");
        }
        if let Some((re, pattern, message)) = self.regex {
            if !re.is_match(s) {
                issues.push(
                    vec![
                        ("origin", "string".into()),
                        ("code", "invalid_format".into()),
                        ("format", "regex".into()),
                        ("pattern", pattern.into()),
                        ("path", path_value(path)),
                        ("message", message.into()),
                    ],
                    false,
                );
            }
        }
        (issues.list.len() == before).then(|| s.clone())
    }
}

/// `z.record(z.string(), z.string())`.
pub fn labels(issues: &mut Issues, v: Option<&Value>, path: &Path) -> Option<Map<String, Value>> {
    let Some(Value::Object(map)) = v else {
        invalid_type(issues, "record", path, v);
        return None;
    };
    let before = issues.list.len();
    for (k, val) in map {
        Str::default().value(issues, Some(val), &with(path, k.as_str()));
    }
    (issues.list.len() == before).then(|| map.clone())
}

/// The object itself; `None` (with an issue) when `v` is not an object.
pub fn object<'a>(
    issues: &mut Issues,
    v: &'a Value,
    path: &Path,
) -> Option<&'a Map<String, Value>> {
    match v {
        Value::Object(m) => Some(m),
        other => {
            invalid_type(issues, "object", path, Some(other));
            None
        }
    }
}

fn unrecognized(issues: &mut Issues, map: &Map<String, Value>, known: &[&str], path: &Path) {
    let keys: Vec<&String> = map
        .keys()
        .filter(|k| !known.contains(&k.as_str()))
        .collect();
    if keys.is_empty() {
        return;
    }
    let quoted: Vec<String> = keys
        .iter()
        .map(|k| js::stringify(&Value::String((*k).clone())))
        .collect();
    let s = if keys.len() > 1 { "s" } else { "" };
    issues.push(
        vec![
            ("code", "unrecognized_keys".into()),
            (
                "keys",
                Value::Array(keys.iter().map(|k| Value::String((*k).clone())).collect()),
            ),
            ("path", path_value(path)),
            (
                "message",
                format!("Unrecognized key{s}: {}", quoted.join(", ")).into(),
            ),
        ],
        false,
    );
}

pub fn root() -> Path {
    Vec::new()
}

pub fn field(name: &str) -> Path {
    vec![name.into()]
}

// ---- contract schemas -------------------------------------------------------

fn re(cell: &'static std::sync::OnceLock<regex::Regex>, pattern: &str) -> &'static regex::Regex {
    cell.get_or_init(|| regex::Regex::new(pattern).unwrap())
}

/// `WorkspaceKey`.
pub fn is_workspace_key(key: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    re(&RE, r"^[A-Za-z0-9._:/-]{1,256}$").is_match(key)
}

/// `Duration`: an ISO 8601 duration with days and/or time parts.
pub fn is_duration(s: &str) -> bool {
    // The JS regex is /^P(?!$)(\d+D)?(T(?=\d)(\d+H)?(\d+M)?(\d+S)?)?$/ (no lookarounds in Rust).
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let r = re(&RE, r"^P(\d+D)?(T(\d+H)?(\d+M)?(\d+S)?)?$");
    let Some(c) = r.captures(s) else {
        return false;
    };
    if s == "P" {
        return false;
    }
    match c.get(2) {
        Some(t) => t.as_str().len() > 1 && t.as_str().as_bytes()[1].is_ascii_digit(),
        None => true,
    }
}

const DURATION_PATTERN: &str = r"/^P(?!$)(\d+D)?(T(?=\d)(\d+H)?(\d+M)?(\d+S)?)?$/";

fn duration(issues: &mut Issues, v: Option<&Value>, path: &Path) -> Option<String> {
    let Some(Value::String(s)) = v else {
        invalid_type(issues, "string", path, v);
        return None;
    };
    if is_duration(s) {
        return Some(s.clone());
    }
    issues.push(
        vec![
            ("origin", "string".into()),
            ("code", "invalid_format".into()),
            ("format", "regex".into()),
            ("pattern", DURATION_PATTERN.into()),
            ("path", path_value(path)),
            ("message", "Expected an ISO 8601 duration".into()),
        ],
        false,
    );
    None
}

/// `CreateWorkspace` / `UpdateWorkspace` bodies.
pub fn workspace_body(body: &Value) -> Result<ws_core::types::CreateWorkspace, Issues> {
    let mut issues = Issues::default();
    let Some(map) = object(&mut issues, body, &root()) else {
        return Err(issues);
    };
    let ttl = map
        .get("ttl")
        .and_then(|v| duration(&mut issues, Some(v), &field("ttl")));
    let labels = map
        .get("labels")
        .and_then(|v| labels(&mut issues, Some(v), &field("labels")));
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok(ws_core::types::CreateWorkspace {
        ttl,
        labels: labels.map(|m| {
            m.into_iter()
                .map(|(k, v)| (k, v.as_str().unwrap_or_default().to_string()))
                .collect()
        }),
        instructions: None,
    })
}

/// `CreateWorkspace`: the update fields plus `instructions`.
pub fn create_workspace_body(body: &Value) -> Result<ws_core::types::CreateWorkspace, Issues> {
    let base = workspace_body(body);
    let mut issues = match &base {
        Err(e) => Issues {
            list: e.list.clone(),
        },
        Ok(_) => Issues::default(),
    };
    let instructions = body.get("instructions").and_then(|v| {
        Str {
            min: None,
            max: Some(100_000),
            regex: None,
        }
        .value(&mut issues, Some(v), &field("instructions"))
    });
    match base {
        Ok(mut input) if issues.is_empty() => {
            input.instructions = instructions;
            Ok(input)
        }
        _ => Err(issues),
    }
}

/// `SendMessage`: returns the text and optional idempotency key.
pub fn send_message(body: &Value) -> Result<(String, Option<String>), Issues> {
    let mut issues = Issues::default();
    let Some(map) = object(&mut issues, body, &root()) else {
        return Err(issues);
    };
    let text = Str {
        min: Some(1),
        max: Some(100_000),
        regex: None,
    }
    .value(&mut issues, map.get("text"), &field("text"));
    let idempotency_key = map.get("idempotencyKey").and_then(|v| {
        Str {
            min: Some(1),
            max: Some(256),
            regex: None,
        }
        .value(&mut issues, Some(v), &field("idempotencyKey"))
    });
    match text {
        Some(text) if issues.is_empty() => Ok((text, idempotency_key)),
        _ => Err(issues),
    }
}

/// `HibernateHold`: returns the reason.
pub fn hibernate_hold(body: &Value) -> Result<String, Issues> {
    let mut issues = Issues::default();
    let Some(map) = object(&mut issues, body, &root()) else {
        return Err(issues);
    };
    let reason = Str {
        min: Some(1),
        max: Some(1000),
        regex: None,
    }
    .value(&mut issues, map.get("reason"), &field("reason"));
    reason.ok_or(issues)
}

/// `InitOutput`: returns the text.
pub fn init_output(body: &Value) -> Result<String, Issues> {
    let mut issues = Issues::default();
    let Some(map) = object(&mut issues, body, &root()) else {
        return Err(issues);
    };
    let text = Str {
        max: Some(1_000_000),
        ..Default::default()
    }
    .value(&mut issues, map.get("text"), &field("text"));
    text.ok_or(issues)
}

/// `InitResult`: returns `(error, logTail)`; no error means the command succeeded.
pub fn init_result(body: &Value) -> Result<(Option<String>, Option<String>), Issues> {
    let mut issues = Issues::default();
    let Some(map) = object(&mut issues, body, &root()) else {
        return Err(issues);
    };
    let optional = |issues: &mut Issues, name: &str, min: usize, max: usize| {
        map.get(name).and_then(|v| {
            Str {
                min: Some(min),
                max: Some(max),
                regex: None,
            }
            .value(issues, Some(v), &field(name))
        })
    };
    let error = optional(&mut issues, "error", 1, 10_000);
    let log_tail = optional(&mut issues, "logTail", 0, 100_000);
    unrecognized(&mut issues, map, &["error", "logTail"], &root());
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok((error, log_tail))
}

/// `SessionEvents`: returns the lines.
pub fn session_events(body: &Value) -> Result<Vec<String>, Issues> {
    let mut issues = Issues::default();
    let Some(map) = object(&mut issues, body, &root()) else {
        return Err(issues);
    };
    Num {
        int: true,
        min: Some(0.0),
        max: None,
    }
    .value(&mut issues, map.get("offset"), &field("offset"));
    let path = field("lines");
    let mut lines = Vec::new();
    match map.get("lines") {
        Some(Value::Array(items)) => {
            let before = issues.list.len();
            for (i, item) in items.iter().enumerate() {
                if let Some(s) = Str::default().value(&mut issues, Some(item), &with(&path, i)) {
                    lines.push(s);
                }
            }
            if issues.list.len() == before && items.len() > 100_000 {
                bound(&mut issues, true, "array", 100_000.0, &path, "array");
            }
        }
        other => invalid_type(&mut issues, "array", &path, other),
    }
    if issues.is_empty() {
        Ok(lines)
    } else {
        Err(issues)
    }
}

/// `MessageResult`: `{answer, done?}` or `{error}`, strictly.
pub fn message_result(body: &Value) -> Result<ws_core::types::MessageResult, Issues> {
    let done = body.get("done");
    let branch = |name: &str, known: &[&str]| {
        let mut issues = Issues::default();
        let mut out = None;
        if let Some(map) = object(&mut issues, body, &root()) {
            out = Str::default().value(&mut issues, map.get(name), &field(name));
            if known.contains(&"done") && done.is_some_and(|d| !d.is_boolean()) {
                invalid_type(&mut issues, "boolean", &field("done"), done);
            }
            unrecognized(&mut issues, map, known, &root());
        }
        (out, issues)
    };
    let (answer, a) = branch("answer", &["answer", "done"]);
    if a.is_empty() {
        return Ok(ws_core::types::MessageResult::Answer {
            answer: answer.unwrap_or_default(),
            done: done.and_then(Value::as_bool).unwrap_or(false),
        });
    }
    let (error, e) = branch("error", &["error"]);
    if e.is_empty() {
        return Ok(ws_core::types::MessageResult::Error {
            error: error.unwrap_or_default(),
        });
    }
    // zod returns the one branch that did not abort, if exactly one; else a union issue.
    match (a.aborted(), e.aborted()) {
        (false, true) => return Err(a),
        (true, false) => return Err(e),
        _ => {}
    }
    let mut issues = Issues::default();
    issues.push(
        vec![
            ("code", "invalid_union".into()),
            (
                "errors",
                Value::Array(vec![Value::Array(a.values()), Value::Array(e.values())]),
            ),
            ("path", Value::Array(vec![])),
            ("message", "Invalid input".into()),
        ],
        true,
    );
    Err(issues)
}

/// A query string, as Hono's `c.req.query()` / `c.req.queries()` parse it.
#[derive(Debug, Default)]
pub struct Query(Vec<(String, String)>);

impl Query {
    pub fn parse(raw: Option<&str>) -> Self {
        let mut out = Vec::new();
        for part in raw.unwrap_or("").split('&') {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            let k = decode(k);
            if k.is_empty() {
                continue;
            }
            out.push((k, decode(v)));
        }
        Query(out)
    }

    /// The first value.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn all(&self, key: &str) -> Vec<&str> {
        self.0
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

/// `+` as space, then percent-decoding that leaves malformed sequences as they are.
fn decode(s: &str) -> String {
    let s = s.replace('+', " ");
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let hex = |b: u8| (b as char).to_digit(16).unwrap() as u8;
            out.push(hex(bytes[i + 1]) * 16 + hex(bytes[i + 2]));
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn coerce_limit(issues: &mut Issues, q: &Query, max: f64, default: f64) -> usize {
    Num {
        int: true,
        min: Some(1.0),
        max: Some(max),
    }
    .coerce(issues, q.get("limit"), default, &field("limit"))
    .unwrap_or(default) as usize
}

/// `ListQuery`.
pub fn list_query(q: &Query) -> Result<ws_core::namespaces::ListQuery, Issues> {
    let mut issues = Issues::default();
    let cursor = q.get("cursor").map(str::to_string);
    let limit = coerce_limit(&mut issues, q, 1000.0, 100.0);
    if issues.is_empty() {
        Ok(ws_core::namespaces::ListQuery { cursor, limit })
    } else {
        Err(issues)
    }
}

const STATES: [&str; 9] = [
    "creating",
    "ready",
    "running",
    "hibernating",
    "hibernated",
    "resuming",
    "terminating",
    "failed",
    "terminated",
];

/// `WorkspaceListQuery`, with `label` from every `label=` parameter.
pub fn workspace_list_query(q: &Query) -> Result<ws_core::types::WorkspaceListQuery, Issues> {
    let mut issues = Issues::default();
    let state = q.get("state").and_then(|s| {
        if STATES.contains(&s) {
            ws_core::types::WorkspaceState::parse(s)
        } else {
            let quoted: Vec<String> = STATES.iter().map(|s| format!("\"{s}\"")).collect();
            issues.push(
                vec![
                    ("code", "invalid_value".into()),
                    (
                        "values",
                        Value::Array(STATES.iter().map(|s| Value::from(*s)).collect()),
                    ),
                    ("path", path_value(&field("state"))),
                    (
                        "message",
                        format!("Invalid option: expected one of {}", quoted.join("|")).into(),
                    ),
                ],
                true,
            );
            None
        }
    });
    let prefix = q.get("prefix").map(str::to_string);
    static LABEL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let label_re = re(&LABEL, "^[^=]+=");
    let label: Vec<String> = q
        .all("label")
        .into_iter()
        .enumerate()
        .filter_map(|(i, l)| {
            Str {
                regex: Some((label_re, "/^[^=]+=/", "Expected name=value")),
                ..Default::default()
            }
            .value(
                &mut issues,
                Some(&Value::String(l.into())),
                &with(&field("label"), i),
            )
        })
        .collect();
    let cursor = q.get("cursor").map(str::to_string);
    let limit = coerce_limit(&mut issues, q, 200.0, 50.0);
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok(ws_core::types::WorkspaceListQuery {
        state,
        prefix,
        label,
        cursor,
        limit,
    })
}

/// `NextMessageQuery`: the wait in seconds.
pub fn next_message_query(q: &Query) -> Result<f64, Issues> {
    let mut issues = Issues::default();
    let wait = Num {
        int: true,
        min: Some(0.0),
        max: Some(30.0),
    }
    .coerce(&mut issues, q.get("wait"), 0.0, &field("wait"));
    wait.ok_or(issues)
}

/// `SessionQuery`: the line offset.
pub fn session_query(q: &Query) -> Result<f64, Issues> {
    let mut issues = Issues::default();
    let offset = Num {
        int: true,
        min: Some(0.0),
        max: None,
    }
    .coerce(&mut issues, q.get("offset"), 0.0, &field("offset"));
    offset.ok_or(issues)
}

/// `MetricsDays`: 7, 30 or 90 (default 30).
pub fn metrics_days(q: &Query) -> Option<i64> {
    match q.get("days") {
        None => Some(30),
        Some(s) => {
            let n = js_number(s);
            [7.0, 30.0, 90.0].contains(&n).then_some(n as i64)
        }
    }
}

#[cfg(test)]
mod tests;
