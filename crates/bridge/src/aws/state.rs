//! `setup.json`: what the setup created, so that re-runs continue and teardown knows what to remove.
//!
//! The file holds no secrets. The updater user's secret key lives in the separate file
//! `<state stem>.updater.key` (mode 0600) next to it.

use crate::fsutil::write_with_mode;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;

/// Kinds of created resources, declared in creation order; teardown goes in reverse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    DynamoTable,
    LogGroup,
    IamRole,
    IotPolicy,
    IotThing,
    IotCertificate,
    LambdaFunction,
    SsmParameter,
    IotRule,
    IamUser,
}

/// How a resource got into the state. `destroy` removes only `Created` ones by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Our create call succeeded
    #[default]
    Created,
    /// Marked before the create call; a crash left it open whether we created it
    Pending,
    /// Existed already and was taken over with `--adopt`
    Adopted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub kind: Kind,
    /// Name (certificate: id) of the resource.
    pub id: String,
    #[serde(default)]
    pub origin: Origin,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub region: String,
    pub account_id: String,
    pub name: String,
    pub iot_endpoint: Option<String>,
    pub certificate_id: Option<String>,
    pub certificate_arn: Option<String>,
    pub lambda_arn: Option<String>,
    pub lambda_alias_arn: Option<String>,
    pub skill_id: Option<String>,
    pub updater_user: Option<String>,
    pub updater_access_key_id: Option<String>,
    /// CodeSha256 (base64) of the last deployed zip
    pub lambda_code_sha256: Option<String>,
    pub resources: Vec<Resource>,
}

impl State {
    pub fn new(region: &str, account_id: &str, name: &str) -> Self {
        State {
            version: VERSION,
            region: region.into(),
            account_id: account_id.into(),
            name: name.into(),
            ..State::default()
        }
    }

    pub fn load(path: &Path) -> Result<Option<State>> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let s: State = serde_json::from_str(&text)
            .with_context(|| format!("{} is not a valid setup state", path.display()))?;
        if s.version != VERSION {
            bail!(
                "{}: unsupported state version {}",
                path.display(),
                s.version
            );
        }
        Ok(Some(s))
    }

    /// Atomic write (temp file + rename), mode 0600.
    pub fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(self)?;
        write_with_mode(&tmp, &data, 0o600)?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    }

    pub fn origin(&self, kind: Kind, id: &str) -> Option<Origin> {
        self.resources
            .iter()
            .find(|r| r.kind == kind && r.id == id)
            .map(|r| r.origin)
    }

    /// Adds a resource or changes its origin.
    pub fn set(&mut self, kind: Kind, id: &str, origin: Origin) {
        match self
            .resources
            .iter_mut()
            .find(|r| r.kind == kind && r.id == id)
        {
            Some(r) => r.origin = origin,
            None => self.resources.push(Resource {
                kind,
                id: id.into(),
                origin,
            }),
        }
    }

    pub fn remove(&mut self, kind: Kind, id: &str) {
        self.resources.retain(|r| !(r.kind == kind && r.id == id));
    }

    /// Resources in teardown order (reverse creation order).
    pub fn teardown_order(&self) -> Vec<Resource> {
        let mut v = self.resources.clone();
        v.reverse();
        v.sort_by_key(|r| std::cmp::Reverse(r.kind)); // stable: later items of one kind first
        v
    }

    /// Where the updater user's secret key is kept: `<state stem>.updater.key`.
    pub fn updater_key_path(state_path: &Path) -> PathBuf {
        state_path.with_extension("updater.key")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir(name: &str) -> PathBuf {
        super::super::tests::test_dir(name)
    }

    #[test]
    fn round_trip_and_mode() {
        let p = dir("aws-state").join("setup.json");
        assert!(State::load(&p).unwrap().is_none());
        let mut s = State::new("eu-west-1", "123456789012", "test");
        s.set(Kind::IotThing, "test", Origin::Created);
        s.certificate_id = Some("abc".into());
        s.save(&p).unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!p.with_extension("json.tmp").exists());
        let l = State::load(&p).unwrap().unwrap();
        assert_eq!(l.certificate_id.as_deref(), Some("abc"));
        assert_eq!(l.origin(Kind::IotThing, "test"), Some(Origin::Created));
    }

    #[test]
    fn rejects_other_versions() {
        let p = dir("aws-state-ver").join("setup.json");
        std::fs::write(
            &p,
            r#"{"version":9,"region":"r","account_id":"a","name":"n","resources":[]}"#,
        )
        .unwrap();
        assert!(State::load(&p).is_err());
    }

    #[test]
    fn teardown_is_reverse_of_creation() {
        let mut s = State::new("r", "a", "n");
        s.set(Kind::DynamoTable, "t", Origin::Created);
        s.set(Kind::IotThing, "n", Origin::Created);
        s.set(Kind::IotRule, "r1", Origin::Created);
        s.set(Kind::IotRule, "r2", Origin::Created);
        s.set(Kind::IamUser, "u", Origin::Created);
        let order: Vec<_> = s.teardown_order().into_iter().map(|r| r.id).collect();
        assert_eq!(order, ["u", "r2", "r1", "n", "t"]);
    }
}
