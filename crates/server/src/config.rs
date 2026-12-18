//! The config file: namespaces with their box settings, TTLs, GitHub Apps and agents.

use indexmap::IndexMap;
use serde_json::{Map, Value};
use ws_box::BoxSettings;
use ws_box_aca::AcaBoxSettings;
use ws_box_docker::DockerBoxSettings;
use ws_core::{AgentKind, GithubAppDef, Installation, NamespaceDef, Secret};

/// Where a secret lives; config never holds the secret itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretRef {
    Env(String),
    File(String),
}

pub type ReadSecret<'a> = &'a dyn Fn(&SecretRef) -> Result<String, String>;

pub fn no_secrets(_: &SecretRef) -> Result<String, String> {
    Err("Secrets are not available".into())
}

#[derive(Debug, Clone)]
pub enum StorageSettings {
    Sqlite(ws_store_sqlite::SqliteSettings),
    Memory(ws_store::MemorySettings),
    AzureTable(ws_store_azure::AzureTableSettings),
}

pub fn parse_storage(raw: &Value) -> Result<StorageSettings, String> {
    let value = raw
        .get("storage")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({"type": "sqlite"}));
    let mut fields = value
        .as_object()
        .cloned()
        .ok_or("storage must be an object")?;
    let kind = fields.shift_remove("type");
    let settings = Value::Object(fields);
    let parsed = match kind.as_ref().and_then(Value::as_str) {
        Some("sqlite") => {
            ws_store_sqlite::SqliteSettings::parse(&settings).map(StorageSettings::Sqlite)
        }
        Some("memory") => ws_store::MemorySettings::parse(&settings).map(StorageSettings::Memory),
        Some("azure-table") => {
            ws_store_azure::AzureTableSettings::parse(&settings).map(StorageSettings::AzureTable)
        }
        _ => Err("type must be sqlite, memory or azure-table".into()),
    };
    parsed.map_err(|e| format!("storage: {e}"))
}

#[derive(Default)]
struct Issues(Vec<(Vec<String>, String)>);

impl Issues {
    fn add(&mut self, path: &[String], message: impl Into<String>) {
        self.0.push((path.to_vec(), message.into()));
    }

    /// zod's `prettifyError`.
    fn pretty(mut self) -> String {
        self.0.sort_by_key(|(p, _)| p.len());
        let ident = regex::Regex::new(r"^[A-Za-z_$][\w$]*$").unwrap();
        let mut lines = Vec::new();
        for (path, message) in self.0 {
            lines.push(format!("✖ {message}"));
            if !path.is_empty() {
                let mut dot = String::new();
                for (i, seg) in path.iter().enumerate() {
                    if ident.is_match(seg) {
                        if i > 0 {
                            dot.push('.');
                        }
                        dot.push_str(seg);
                    } else {
                        dot.push_str(&format!(
                            "[{}]",
                            ws_store::js::stringify(&Value::String(seg.clone()))
                        ));
                    }
                }
                lines.push(format!("  → at {dot}"));
            }
        }
        lines.join("\n")
    }
}

fn kind(v: Option<&Value>) -> &'static str {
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

fn expected(issues: &mut Issues, path: &[String], what: &str, got: Option<&Value>) {
    issues.add(
        path,
        format!("Invalid input: expected {what}, received {}", kind(got)),
    );
}

fn at(path: &[String], seg: &str) -> Vec<String> {
    let mut p = path.to_vec();
    p.push(seg.into());
    p
}

fn strict<'a>(
    issues: &mut Issues,
    v: Option<&'a Value>,
    path: &[String],
    known: &[&str],
) -> Option<&'a Map<String, Value>> {
    let Some(Value::Object(map)) = v else {
        expected(issues, path, "object", v);
        return None;
    };
    let extra: Vec<String> = map
        .keys()
        .filter(|k| !known.contains(&k.as_str()))
        .map(|k| format!("\"{k}\""))
        .collect();
    if !extra.is_empty() {
        let s = if extra.len() > 1 { "s" } else { "" };
        issues.add(path, format!("Unrecognized key{s}: {}", extra.join(", ")));
    }
    Some(map)
}

/// An ISO 8601 duration ("P7D") or shorthand ("7d", "12h", "30m", "45s"), normalized to ISO.
fn ttl(issues: &mut Issues, v: &Value, path: &[String]) -> Option<String> {
    let Value::String(s) = v else {
        expected(issues, path, "string", Some(v));
        return None;
    };
    let short = regex::Regex::new(r"^(\d+)([dhms])$").unwrap();
    if let Some(c) = short.captures(s) {
        let (n, unit) = (&c[1], &c[2]);
        return Some(if unit == "d" {
            format!("P{n}D")
        } else {
            format!("PT{n}{}", unit.to_uppercase())
        });
    }
    if crate::zod::is_duration(s) {
        return Some(s.clone());
    }
    issues.add(
        path,
        format!(
            "Expected an ISO 8601 duration (\"P7D\") or shorthand (\"7d\", \"12h\"), got '{s}'"
        ),
    );
    None
}

fn string_map(issues: &mut Issues, v: &Value, path: &[String]) -> Option<IndexMap<String, String>> {
    let Value::Object(map) = v else {
        expected(issues, path, "record", Some(v));
        return None;
    };
    let mut out = IndexMap::new();
    for (k, val) in map {
        match val {
            Value::String(s) => {
                out.insert(k.clone(), s.clone());
            }
            other => expected(issues, &at(path, k), "string", Some(other)),
        }
    }
    Some(out)
}

fn positive_int(issues: &mut Issues, v: Option<&Value>, path: &[String]) -> Option<f64> {
    let Some(n) = v.and_then(Value::as_f64) else {
        expected(issues, path, "number", v);
        return None;
    };
    if n.fract() != 0.0 {
        issues.add(path, "Invalid input: expected int, received number");
        return None;
    }
    if n <= 0.0 {
        issues.add(path, "Too small: expected number to be >0");
        return None;
    }
    Some(n)
}

fn non_empty(issues: &mut Issues, v: Option<&Value>, path: &[String]) -> Option<String> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::String(_)) => {
            issues.add(path, "Too small: expected string to have >=1 characters");
            None
        }
        other => {
            expected(issues, path, "string", other);
            None
        }
    }
}

fn box_settings(issues: &mut Issues, v: Option<&Value>, path: &[String]) -> Option<BoxSettings> {
    let Some(Value::Object(map)) = v else {
        expected(issues, path, "object", v);
        return None;
    };
    let value = v.unwrap();
    let parsed: Result<Value, String> = match map.get("type").and_then(Value::as_str) {
        Some("aca-sandbox") => {
            AcaBoxSettings::parse(value).map(|s| serde_json::to_value(s).unwrap())
        }
        Some("docker") => DockerBoxSettings::parse(value).map(|s| serde_json::to_value(s).unwrap()),
        Some("fake") => {
            let before = issues.0.len();
            let m = strict(issues, v, path, &["type", "image"])?;
            let image = match m.get("image") {
                None => Some("fake".to_string()),
                img => non_empty(issues, img, &at(path, "image")),
            };
            if issues.0.len() != before {
                return None;
            }
            Ok(serde_json::json!({ "type": "fake", "image": image? }))
        }
        _ => {
            issues.add(&at(path, "type"), "Invalid input");
            return None;
        }
    };
    match parsed {
        Ok(Value::Object(mut m)) => {
            let kind = m
                .shift_remove("type")
                .and_then(|t| t.as_str().map(String::from))
                .unwrap_or_default();
            let image = m
                .shift_remove("image")
                .and_then(|t| t.as_str().map(String::from))
                .unwrap_or_default();
            Some(BoxSettings {
                kind,
                image,
                extra: m,
            })
        }
        Ok(_) => None,
        Err(e) => {
            issues.add(path, e);
            None
        }
    }
}

/// A union of single-key strict objects, e.g. `{env}` | `{file}`; returns the key and its value.
fn one_of<'a>(
    issues: &mut Issues,
    v: Option<&'a Value>,
    path: &[String],
    keys: &[&'a str],
) -> Option<(&'a str, &'a Value)> {
    if let Some(Value::Object(map)) = v {
        if map.len() == 1 {
            for k in keys {
                if let Some(val) = map.get(*k) {
                    return Some((k, val));
                }
            }
        }
    }
    issues.add(path, "Invalid input");
    None
}

struct AppConfig {
    app_id: f64,
    private_key: SecretRef,
    installation: Installation,
    permissions: Option<IndexMap<String, String>>,
    copilot: bool,
}

fn github_app(issues: &mut Issues, v: Option<&Value>, path: &[String]) -> Option<AppConfig> {
    let before = issues.0.len();
    let map = strict(
        issues,
        v,
        path,
        &[
            "appId",
            "privateKey",
            "installation",
            "permissions",
            "copilot",
        ],
    )?;
    let app_id = positive_int(issues, map.get("appId"), &at(path, "appId"));
    let private_key = secret_ref(issues, map.get("privateKey"), &at(path, "privateKey"));
    let inst_path = at(path, "installation");
    let installation = one_of(
        issues,
        map.get("installation"),
        &inst_path,
        &["owner", "id"],
    )
    .and_then(|(k, val)| {
        if k == "owner" {
            non_empty(issues, Some(val), &at(&inst_path, k)).map(Installation::Owner)
        } else {
            positive_int(issues, Some(val), &at(&inst_path, k)).map(Installation::Id)
        }
    });
    let permissions = map
        .get("permissions")
        .map(|p| string_map(issues, p, &at(path, "permissions")));
    let copilot = match map.get("copilot") {
        None => true,
        Some(Value::Bool(b)) => *b,
        got => {
            expected(issues, &at(path, "copilot"), "boolean", got);
            true
        }
    };
    if issues.0.len() != before {
        return None;
    }
    Some(AppConfig {
        app_id: app_id?,
        private_key: private_key?,
        installation: installation?,
        permissions: permissions.flatten(),
        copilot,
    })
}

/// `{"type": "copilot" | "claude"}`.
/// `{"env": NAME}` or `{"file": PATH}`.
fn secret_ref(issues: &mut Issues, v: Option<&Value>, path: &[String]) -> Option<SecretRef> {
    one_of(issues, v, path, &["env", "file"]).and_then(|(k, val)| {
        let s = non_empty(issues, Some(val), &at(path, k))?;
        Some(if k == "env" {
            SecretRef::Env(s)
        } else {
            SecretRef::File(s)
        })
    })
}

struct AgentConfig {
    kind: AgentKind,
    /// Claude only: where its token lives.
    token: Option<SecretRef>,
}

fn agent(issues: &mut Issues, v: &Value, path: &[String]) -> Option<AgentConfig> {
    let map = strict(issues, Some(v), path, &["type", "token"])?;
    let kind = match map.get("type") {
        None => AgentKind::default(),
        Some(Value::String(s)) if s == "copilot" => AgentKind::Copilot,
        Some(Value::String(s)) if s == "claude" => AgentKind::Claude,
        Some(_) => {
            issues.add(
                &at(path, "type"),
                r#"Invalid option: expected one of "copilot"|"claude""#,
            );
            return None;
        }
    };
    let token = match map.get("token") {
        None => None,
        // Copilot authenticates through `github.app` or COPILOT_GITHUB_TOKEN.
        Some(_) if kind != AgentKind::Claude => {
            issues.add(&at(path, "token"), "Only a claude agent takes a token");
            return None;
        }
        Some(t) => Some(secret_ref(issues, Some(t), &at(path, "token"))?),
    };
    Some(AgentConfig { kind, token })
}

struct Parsed {
    def: NamespaceDef,
    app: Option<AppConfig>,
    agent_token: Option<SecretRef>,
}

fn namespace(issues: &mut Issues, name: &str, v: &Value, path: &[String]) -> Option<Parsed> {
    let before = issues.0.len();
    let map = strict(
        issues,
        Some(v),
        path,
        &[
            "box",
            "defaultTtl",
            "idleTimeout",
            "labels",
            "github",
            "init",
            "agent",
        ],
    )?;
    let box_settings = box_settings(issues, map.get("box"), &at(path, "box"));
    let default_ttl = match map.get("defaultTtl") {
        None => Some("P14D".to_string()),
        Some(t) => ttl(issues, t, &at(path, "defaultTtl")),
    };
    let idle_timeout = match map.get("idleTimeout") {
        None => Some(Some("PT15M".to_string())),
        Some(Value::String(s)) if s == "0" || s == "never" => Some(None),
        Some(t) => ttl(issues, t, &at(path, "idleTimeout"))
            .map(|s| s.contains(|c: char| ('1'..='9').contains(&c)).then_some(s)),
    };
    let labels = match map.get("labels") {
        None => Some(IndexMap::new()),
        Some(l) => string_map(issues, l, &at(path, "labels")),
    };
    let init = match map.get("init") {
        None => Some(None),
        Some(v) => non_empty(issues, Some(v), &at(path, "init")).map(Some),
    };
    let app = match map.get("github") {
        None => None,
        Some(g) => {
            let gpath = at(path, "github");
            strict(issues, Some(g), &gpath, &["app"])
                .and_then(|m| m.get("app"))
                .and_then(|a| github_app(issues, Some(a), &at(&gpath, "app")))
        }
    };
    let agent = match map.get("agent") {
        None => Some(AgentConfig {
            kind: AgentKind::default(),
            token: None,
        }),
        Some(a) => agent(issues, a, &at(path, "agent")),
    };
    if issues.0.len() != before {
        return None;
    }
    let agent = agent?;
    let mut def = NamespaceDef::new(name, box_settings?);
    def.agent = agent.kind;
    def.labels = labels?;
    def.default_ttl = default_ttl?;
    def.idle_timeout = idle_timeout?;
    def.init = init?;
    Some(Parsed {
        def,
        app,
        agent_token: agent.token,
    })
}

/// Gives Claude namespaces without their own `agent.token` the server's token
/// (`CLAUDE_CODE_OAUTH_TOKEN`). Boxes fetch it per running message from
/// `…/agent-token`, so it is never in a box's env or settings.
pub fn default_agent_token(defs: &mut [NamespaceDef], token: Option<String>) {
    let Some(token) = token else {
        return;
    };
    for def in defs
        .iter_mut()
        .filter(|d| d.agent == AgentKind::Claude && d.agent_token.is_none())
    {
        def.agent_token = Some(Secret(token.trim().into()));
    }
}

/// Validates a parsed config file. `read_secret` resolves secret references
/// (a GitHub App private key, an agent token).
pub fn parse_config(raw: &Value, read_secret: ReadSecret<'_>) -> Result<Vec<NamespaceDef>, String> {
    let mut issues = Issues::default();
    let mut parsed = Vec::new();
    if let Some(root) = strict(&mut issues, Some(raw), &[], &["namespaces", "storage"]) {
        if let Err(e) = parse_storage(raw) {
            issues.add(&["storage".into()], e);
        }
        let path = vec!["namespaces".to_string()];
        match root.get("namespaces") {
            Some(Value::Object(namespaces)) => {
                let name_re = regex::Regex::new(r"^[a-z0-9][a-z0-9-]{0,62}$").unwrap();
                for (name, ns) in namespaces {
                    let p = at(&path, name);
                    if !name_re.is_match(name) {
                        issues.add(&p, "Invalid key in record");
                        continue;
                    }
                    if let Some(n) = namespace(&mut issues, name, ns, &p) {
                        parsed.push(n);
                    }
                }
                if namespaces.is_empty() {
                    issues.add(&path, "Declare at least one namespace");
                }
            }
            other => expected(&mut issues, &path, "record", other),
        }
    }
    if !issues.0.is_empty() {
        return Err(format!("Invalid workspaces config:\n{}", issues.pretty()));
    }
    parsed
        .into_iter()
        .map(
            |Parsed {
                 mut def,
                 app,
                 agent_token,
             }| {
                if let Some(r) = agent_token {
                    let token = read_secret(&r).map_err(|e| {
                        format!("Namespace '{}': could not read agent.token: {e}", def.name)
                    })?;
                    // Files usually end with a newline; a token never has whitespace.
                    let token = token.trim();
                    if token.is_empty() {
                        return Err(format!("Namespace '{}': agent.token is empty", def.name));
                    }
                    def.agent_token = Some(Secret(token.into()));
                }
                if let Some(app) = app {
                    let private_key = read_secret(&app.private_key).map_err(|e| {
                        format!(
                            "Namespace '{}': could not read github.app.privateKey: {e}",
                            def.name
                        )
                    })?;
                    def.github_app = Some(GithubAppDef {
                        app_id: app.app_id,
                        private_key,
                        installation: app.installation,
                        permissions: app.permissions,
                        copilot: app.copilot,
                    });
                }
                Ok(def)
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(raw: Value) -> Result<Vec<NamespaceDef>, String> {
        parse_config(&raw, &no_secrets)
    }

    #[test]
    fn selects_storage_and_defaults_to_sqlite() {
        let mut raw = json!({"namespaces": {"dev": {"box": {"type": "fake"}}}});
        let StorageSettings::Sqlite(settings) = parse_storage(&raw).unwrap() else {
            panic!("expected default SQLite");
        };
        assert_eq!(settings.path, "./data/workspaces.db");
        for storage in [
            json!({"type": "sqlite", "path": ":memory:"}),
            json!({"type": "memory"}),
            json!({"type": "azure-table", "account": "myaccount", "table": "workspaces"}),
        ] {
            raw["storage"] = storage;
            parse(raw.clone()).unwrap();
            match parse_storage(&raw).unwrap() {
                StorageSettings::Sqlite(s) => assert_eq!(s.path, ":memory:"),
                StorageSettings::Memory(_) | StorageSettings::AzureTable(_) => {}
            }
        }
    }

    #[test]
    fn rejects_invalid_backend_settings_at_startup() {
        for storage in [
            json!(null),
            json!({}),
            json!({"type": "azure"}),
            json!({"type": "sqlite", "path": ""}),
            json!({"type": "sqlite", "path": 123}),
            json!({"type": "memory", "path": "unused"}),
            json!({"type": "azure-table", "account": "myaccount", "connectionString": "secret"}),
        ] {
            let raw = json!({"storage": storage, "namespaces": {"dev": {"box": {"type": "fake"}}}});
            assert!(parse(raw).unwrap_err().contains("storage"));
        }
    }

    #[test]
    fn parses_the_agent() {
        let defs = parse(json!({"namespaces": {
            "a": {"box": {"type": "fake"}, "agent": {"type": "claude"}},
            "b": {"box": {"type": "fake"}},
        }}))
        .unwrap();
        assert_eq!(defs[0].agent, AgentKind::Claude);
        assert_eq!(defs[1].agent, AgentKind::Copilot);
    }

    #[test]
    fn resolves_a_claude_token_and_trims_it() {
        let defs = parse_config(
            &json!({"namespaces": {
                "a": {"box": {"type": "fake"}, "agent": {"type": "claude", "token": {"file": "/t"}}},
                "b": {"box": {"type": "fake"}, "agent": {"type": "claude"}},
            }}),
            &|r| {
                assert_eq!(r, &SecretRef::File("/t".into()));
                Ok("sk-ant-x\n".into())
            },
        )
        .unwrap();
        assert_eq!(defs[0].agent_token, Some(Secret("sk-ant-x".into())));
        assert_eq!(defs[1].agent_token, None);
        assert_eq!(
            format!("{:?}", defs[0].agent_token),
            "Some(Secret(<redacted>))"
        );
    }

    #[test]
    fn rejects_a_token_for_copilot_or_a_bad_reference() {
        let e = parse(json!({"namespaces": {
            "a": {"box": {"type": "fake"}, "agent": {"type": "copilot", "token": {"env": "X"}}},
            "b": {"box": {"type": "fake"}, "agent": {"type": "claude", "token": {"vault": "X"}}},
        }}))
        .unwrap_err();
        assert!(e.contains("Only a claude agent takes a token"), "{e}");
        assert!(e.contains("namespaces.b.agent.token"), "{e}");
    }

    #[test]
    fn reports_an_agent_token_that_cannot_be_read() {
        let e = parse(json!({"namespaces": {"a": {"box": {"type": "fake"}, "agent": {"type": "claude", "token": {"env": "X"}}}}})).unwrap_err();
        assert!(e.contains("could not read agent.token"), "{e}");
    }

    #[test]
    fn gives_claude_namespaces_without_a_token_the_server_one() {
        let mut defs = parse_config(
            &json!({"namespaces": {
                "own": {"box": {"type": "fake"}, "agent": {"type": "claude", "token": {"env": "X"}}},
                "plain": {"box": {"type": "fake"}, "agent": {"type": "claude"}},
                "copilot": {"box": {"type": "fake"}},
            }}),
            &|_| Ok("ns-token".into()),
        )
        .unwrap();
        default_agent_token(&mut defs, None);
        assert_eq!(defs[1].agent_token, None);
        default_agent_token(&mut defs, Some("server-token\n".into()));
        let tokens: Vec<_> = defs
            .iter()
            .map(|d| d.agent_token.as_ref().map(|s| s.0.as_str()))
            .collect();
        assert_eq!(tokens, [Some("ns-token"), Some("server-token"), None]);
    }

    #[test]
    fn rejects_an_unknown_agent_or_key() {
        let e = parse(json!({"namespaces": {"a": {"box": {"type": "fake"}, "agent": {"type": "codex", "user": "node"}}}})).unwrap_err();
        assert!(e.contains("expected one of \"copilot\"|\"claude\""), "{e}");
        assert!(e.contains("Unrecognized key: \"user\""), "{e}");
        let e = parse(
            json!({"namespaces": {"a": {"box": {"type": "fake"}, "copilot": {"githubApp": {}}}}}),
        )
        .unwrap_err();
        assert!(e.contains("Unrecognized key: \"copilot\""), "{e}");
    }

    #[test]
    fn parses_namespaces_with_inline_box_settings_and_defaults() {
        let defs = parse(json!({"namespaces": {
            "github": {"box": {"type": "docker", "image": "alpine:3"}, "defaultTtl": "7d", "idleTimeout": "10m", "labels": {"team": "x"}},
            "dev": {"box": {"type": "fake"}},
        }}))
        .unwrap();
        assert_eq!(defs.len(), 2);
        let (g, d) = (&defs[0], &defs[1]);
        assert_eq!(g.name, "github");
        assert_eq!(
            (g.box_settings.kind.as_str(), g.box_settings.image.as_str()),
            ("docker", "alpine:3")
        );
        assert!(g.box_settings.extra.is_empty());
        assert_eq!(g.default_ttl, "P7D");
        assert_eq!(g.idle_timeout.as_deref(), Some("PT10M"));
        assert_eq!(g.labels.get("team").map(String::as_str), Some("x"));
        assert!(g.github_app.is_none());
        assert_eq!(d.name, "dev");
        assert_eq!(
            (d.box_settings.kind.as_str(), d.box_settings.image.as_str()),
            ("fake", "fake")
        );
        assert_eq!(d.default_ttl, "P14D");
        assert_eq!(d.idle_timeout.as_deref(), Some("PT15M"));
        assert!(d.labels.is_empty());
    }

    fn idle(v: &str) -> Result<Option<String>, String> {
        parse(json!({"namespaces": {"a": {"box": {"type": "fake"}, "idleTimeout": v}}}))
            .map(|d| d[0].idle_timeout.clone())
    }

    #[test]
    fn parses_an_optional_init_command() {
        let init = |v: Value| {
            parse(json!({"namespaces": {"a": {"box": {"type": "fake"}, "init": v}}}))
                .map(|d| d[0].init.clone())
        };
        assert_eq!(
            init(json!("git clone https://x/r.git . && pnpm i")).unwrap(),
            Some("git clone https://x/r.git . && pnpm i".into())
        );
        assert!(init(json!("")).unwrap_err().contains("init"));
        assert!(init(json!(["git"])).is_err());
        let none = parse(json!({"namespaces": {"a": {"box": {"type": "fake"}}}})).unwrap();
        assert_eq!(none[0].init, None);
    }

    #[test]
    fn disables_idle_hibernation_with_0_never_or_a_zero_duration() {
        assert_eq!(idle("0").unwrap(), None);
        assert_eq!(idle("never").unwrap(), None);
        assert_eq!(idle("PT0S").unwrap(), None);
        assert_eq!(idle("PT1H").unwrap().as_deref(), Some("PT1H"));
        assert!(idle("soon").is_err());
    }

    #[test]
    fn accepts_iso_and_shorthand_time_ttls() {
        let ttl = |v: &str| {
            parse(json!({"namespaces": {"a": {"box": {"type": "fake"}, "defaultTtl": v}}})).unwrap()
                [0]
            .default_ttl
            .clone()
        };
        assert_eq!(ttl("12h"), "PT12H");
        assert_eq!(ttl("P1DT2H"), "P1DT2H");
    }

    #[test]
    fn rejects_invalid_configs() {
        let cases = [
            json!({"namespaces": {"a": {"box": {"type": "vm", "image": "x"}}}}),
            json!({"namespaces": {"a": {"box": {"type": "docker"}}}}),
            json!({"namespaces": {"a": {"box": {"type": "docker", "image": "x", "cpus": 2}}}}),
            json!({"namespaces": {"a": {"box": {"type": "aca-sandbox", "image": "img", "subscription": "s", "resourceGroup": "rg", "region": "westus2", "sandboxGroup": "g", "cpu": "2", "memory": "8Gi"}}}}),
            json!({"namespaces": {"a": {"box": {"type": "fake"}, "defaultTtl": "a week"}}}),
            json!({"namespaces": {"Bad_Name": {"box": {"type": "fake"}}}}),
            json!({"namespaces": {}}),
        ];
        for raw in cases {
            let e = parse(raw.clone()).unwrap_err();
            assert!(e.starts_with("Invalid workspaces config"), "{raw}: {e}");
        }
    }

    #[test]
    fn resolves_a_github_app_private_key_through_read_secret() {
        let read = |r: &SecretRef| match r {
            SecretRef::Env(e) => Ok(format!("pem:{e}")),
            SecretRef::File(_) => Ok(String::new()),
        };
        let defs = parse_config(
            &json!({"namespaces": {"a": {"box": {"type": "fake"}, "github": {"app": {"appId": 1, "privateKey": {"env": "KEY"}, "installation": {"owner": "acme"}}}}}}),
            &read,
        )
        .unwrap();
        assert_eq!(
            defs[0].github_app,
            Some(GithubAppDef {
                app_id: 1.0,
                private_key: "pem:KEY".into(),
                installation: Installation::Owner("acme".into()),
                permissions: None,
                copilot: true,
            })
        );
        let defs = parse_config(
            &json!({"namespaces": {"a": {"box": {"type": "fake"}, "github": {"app": {"appId": 1, "privateKey": {"env": "KEY"}, "installation": {"id": 2}, "copilot": false}}}}}),
            &read,
        )
        .unwrap();
        assert!(!defs[0].github_app.as_ref().unwrap().copilot);
        let e = parse(json!({"namespaces": {"a": {"box": {"type": "fake"}, "github": {"app": {"appId": 1, "privateKey": {"env": "KEY"}, "installation": {"id": 2}, "copilot": "no"}}}}})).unwrap_err();
        assert!(e.contains("github.app.copilot"), "{e}");
    }

    #[test]
    fn reports_a_secret_that_cannot_be_read() {
        let e = parse(json!({"namespaces": {"a": {"box": {"type": "fake"}, "github": {"app": {"appId": 1, "privateKey": {"file": "/x"}, "installation": {"id": 2}}}}}})).unwrap_err();
        assert_eq!(
            e,
            "Namespace 'a': could not read github.app.privateKey: Secrets are not available"
        );
    }
}
