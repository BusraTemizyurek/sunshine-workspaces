use std::collections::HashSet;

use serde::Deserialize;

use crate::{Error, Result};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub app: App,
    #[serde(default)]
    pub start: Start,
    pub repos: Vec<Repo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct App {
    pub id: u64,
    pub slug: String,
    pub private_key: Secret,
    pub webhook_secret: Secret,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Secret {
    pub env: String,
}

impl Secret {
    pub fn resolve(&self, lookup: &impl Fn(&str) -> Option<String>) -> Result<String> {
        lookup(&self.env)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| Error::Config(format!("secret env {} is missing or empty", self.env)))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Start {
    pub label: String,
    pub mention: bool,
}

impl Default for Start {
    fn default() -> Self {
        Self {
            label: "agent".into(),
            mention: true,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartOverride {
    label: Option<String>,
    mention: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    pub repo: String,
    pub namespace: String,
    #[serde(default)]
    start: StartOverride,
}

impl Repo {
    pub fn start(&self, global: &Start) -> Start {
        Start {
            label: self.start.label.clone().unwrap_or(global.label.clone()),
            mention: self.start.mention.unwrap_or(global.mention),
        }
    }
}

impl Config {
    pub fn parse(json: &str) -> Result<Self> {
        let config: Self = serde_json::from_str(json).map_err(|e| Error::Config(e.to_string()))?;
        let valid_name = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                && s != "."
                && s != ".."
        };
        if config.app.id == 0
            || config.app.slug.is_empty()
            || !config
                .app
                .slug
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(Error::Config(
                "app requires a positive id and valid slug".into(),
            ));
        }
        if config.start.label.trim().is_empty() || config.repos.is_empty() {
            return Err(Error::Config(
                "start label and repos must not be empty".into(),
            ));
        }
        let mut repos = HashSet::new();
        for repo in &config.repos {
            let parts: Vec<_> = repo.repo.split('/').collect();
            if parts.len() != 2 || !parts.iter().all(|s| valid_name(s)) {
                return Err(Error::Config(format!("invalid repo: {}", repo.repo)));
            }
            if !repos.insert(repo.repo.to_ascii_lowercase()) {
                return Err(Error::Config(format!("duplicate repo: {}", repo.repo)));
            }
            let ns = repo.namespace.as_bytes();
            if ns.is_empty()
                || ns.len() > 63
                || !(ns[0].is_ascii_lowercase() || ns[0].is_ascii_digit())
                || !ns
                    .iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
                || repo.start(&config.start).label.trim().is_empty()
            {
                return Err(Error::Config(format!(
                    "invalid namespace or start label for {}",
                    repo.repo
                )));
            }
        }
        Ok(config)
    }

    pub fn repo(&self, name: &str) -> Option<&Repo> {
        self.repos
            .iter()
            .find(|r| r.repo.eq_ignore_ascii_case(name))
    }
}
