//! AWS provisioning without the AWS SDK: the same resources as the OpenTofu modules in `infra/`,
//! created through hand-signed API calls (see docs/aws-setup.md).
//!
//! * `client`: SigV4-signed JSON / REST-JSON / query calls over a [`client::Transport`]
//! * `resources`: policy documents, rules, Lambda settings (the port of the tofu modules)
//! * `provision`: [`provision::Setup`] with `apply`, `grant_skill`, `put_secret_params`,
//!   `update_lambda`, `status` and `destroy`
//! * `state`: `setup.json`; `policy`: the bootstrap IAM policy; `cli`: the `aws-setup` subcommands

pub mod cli;
pub mod client;
mod names;
pub mod policy;
pub mod provision;
mod resources;
// The Lambda crate's signer (tested against AWS vectors) is shared instead of pulling in aws-sigv4.
#[path = "../../../lambda/src/sigv4.rs"]
#[allow(dead_code)]
mod sigv4;
mod state;
#[cfg(test)]
pub(crate) mod tests;

use std::fmt;

/// A secret string whose `Debug` is redacted.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Secret(s.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// AWS access key (id, secret, optional session token); held in memory only.
#[derive(Clone)]
pub struct Credentials {
    pub access_key_id: String,
    pub secret_access_key: Secret,
    pub session_token: Option<Secret>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Credentials({}, ***)", self.access_key_id)
    }
}
