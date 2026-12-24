//! What the UI remembers: secrets in memory only (30 min idle), non-secret progress in
//! `setup.ui.json`, and a read-only view of `setup.json` (part A's state file).

use crate::fsutil::write_atomic;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const IDLE: Duration = Duration::from_secs(30 * 60);

/// AWS access key of the person running the wizard.
#[derive(Clone)]
pub struct AwsKey {
    pub id: String,
    pub secret: String,
    pub token: Option<String>,
}

/// Secrets held in memory: no `Debug`, no `Serialize`, never rendered.
pub struct Secrets {
    pub aws: Option<AwsKey>,
    pub lwa_secret: Option<String>,
    /// The authorization URL of the running login (contains only the random state)
    pub login_url: Option<String>,
    last: Instant,
}

impl Secrets {
    pub fn new(now: Instant) -> Self {
        Secrets {
            aws: None,
            lwa_secret: None,
            login_url: None,
            last: now,
        }
    }

    pub fn touch(&mut self, now: Instant) {
        self.last = now;
    }

    pub fn clear(&mut self) {
        self.aws = None;
        self.lwa_secret = None;
        self.login_url = None;
    }

    /// Forgets everything after `IDLE` without activity. Returns whether something was cleared.
    pub fn expire(&mut self, now: Instant) -> bool {
        let held = self.aws.is_some() || self.lwa_secret.is_some();
        if held && now.saturating_duration_since(self.last) >= IDLE {
            self.clear();
            return true;
        }
        false
    }

    pub fn holds_any(&self) -> bool {
        self.aws.is_some() || self.lwa_secret.is_some()
    }
}

/// Non-secret progress of the wizard.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    pub lwa_client_id: Option<String>,
    pub region: Option<String>,
    pub name: Option<String>,
    pub auto_approve: Option<bool>,
    pub login_done: bool,
    pub skill_name: Option<String>,
    pub locale: Option<String>,
    pub countries: Option<String>,
    pub privacy_url: Option<String>,
}

pub fn progress_path(conf: &Path) -> PathBuf {
    conf.join("setup.ui.json")
}

pub fn state_path(conf: &Path) -> PathBuf {
    conf.join("setup.json")
}

pub fn config_path(conf: &Path) -> PathBuf {
    conf.join("config.toml")
}

impl Progress {
    pub fn load(conf: &Path) -> Progress {
        std::fs::read_to_string(progress_path(conf))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save(&self, conf: &Path) -> Result<()> {
        let p = progress_path(conf);
        write_atomic(&p, &serde_json::to_vec_pretty(self)?, 0o600)
            .with_context(|| format!("writing {}", p.display()))
    }

    /// Load, modify, save under a process-wide lock (the handlers and the job runner both write).
    pub fn update(conf: &Path, f: impl FnOnce(&mut Progress)) -> Result<()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut p = Progress::load(conf);
        f(&mut p);
        p.save(conf)
    }
}

/// The fields of `setup.json` the UI shows or needs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StateInfo {
    pub name: String,
    pub region: String,
    pub iot_endpoint: Option<String>,
    pub lambda_alias_arn: Option<String>,
    pub skill_id: Option<String>,
}

impl StateInfo {
    pub fn load(conf: &Path) -> Option<StateInfo> {
        let text = std::fs::read_to_string(state_path(conf)).ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        let s = |k: &str| v[k].as_str().map(String::from);
        Some(StateInfo {
            name: s("name")?,
            region: s("region").unwrap_or_default(),
            iot_endpoint: s("iot_endpoint"),
            lambda_alias_arn: s("lambda_alias_arn"),
            skill_id: s("skill_id"),
        })
    }
}

/// How the add-on was set up.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Mode {
    /// The wizard owns setup and removal
    Wizard,
    /// Set up elsewhere (`config.toml` or the add-on options `thing` and `iot_endpoint`, but no
    /// `setup.json`): only the check is offered
    External,
}

fn options_configured(options: &Path) -> bool {
    let Some(v) = std::fs::read_to_string(options)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return false;
    };
    let set = |k: &str| v[k].as_str().is_some_and(|s| !s.trim().is_empty());
    set("thing") && set("iot_endpoint")
}

pub fn mode(conf: &Path, options: &Path) -> Mode {
    if !state_path(conf).exists() && (config_path(conf).exists() || options_configured(options)) {
        Mode::External
    } else {
        Mode::Wizard
    }
}
