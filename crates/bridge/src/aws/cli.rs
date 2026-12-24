//! `aws-hass-bridge aws-setup ...`: command line for the AWS provisioning (testing, later the setup UI).
//! Credentials come from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`.

use super::client::{Client, HttpTransport, Transport};
use super::provision::{ApplyParams, Setup, UpdateOutcome, read_updater_key};
use super::state::State;
use super::{Credentials, policy};
use anyhow::{Result, anyhow};
use clap::{Args as ClapArgs, Subcommand};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the least-privilege IAM policy for the access key that runs the setup
    Policy {
        /// Scope the policy to this setup name (default: every ahb-* name)
        #[arg(long)]
        name: Option<String>,
    },
    /// Create or complete all AWS resources (idempotent)
    Apply(ApplyArgs),
    /// Allow the Alexa skill to invoke the Lambda alias
    GrantSkill {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        skill_id: String,
    },
    /// Deploy a new Lambda zip with the stored updater key (no admin credentials needed)
    UpdateLambda {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        lambda_zip: PathBuf,
    },
    /// Remove everything recorded in the state file
    Destroy {
        #[arg(long)]
        state: PathBuf,
        /// Also remove resources that were adopted (default: leave them)
        #[arg(long)]
        include_adopted: bool,
    },
    /// Read-only: check which resources exist
    Status {
        #[arg(long)]
        state: PathBuf,
    },
}

#[derive(ClapArgs)]
struct ApplyArgs {
    /// State file (setup.json), created if missing
    #[arg(long)]
    state: PathBuf,
    /// Name prefix of all resources (= IoT thing name), [a-z0-9-]
    #[arg(long)]
    name: String,
    #[arg(long, default_value = "eu-west-1")]
    region: String,
    /// csr.pem from `aws-hass-bridge keygen`
    #[arg(long)]
    csr: PathBuf,
    /// Where to write the issued device certificate
    #[arg(long)]
    cert_out: PathBuf,
    #[arg(long)]
    lambda_zip: PathBuf,
    /// Login with Amazon client id (not secret)
    #[arg(long)]
    lwa_client_id: Option<String>,
    /// Let unknown Amazon accounts link as acct-* callers (see docs/linking.md)
    #[arg(long)]
    auto_approve_linking: bool,
    /// Override the Alexa event gateway derived from the region
    #[arg(long)]
    event_gateway_url: Option<String>,
    /// Take over existing resources with the derived names (default: refuse)
    #[arg(long)]
    adopt: bool,
}

fn client<T: Transport>(t: T, creds: Credentials, region: &str) -> Client<T> {
    Client::new(t, creds, region)
}

pub(crate) fn state_region(path: &Path) -> Result<String> {
    Ok(State::load(path)?
        .ok_or_else(|| anyhow!("{} does not exist", path.display()))?
        .region)
}

pub async fn run(args: Args) -> Result<ExitCode> {
    match args.cmd {
        Cmd::Policy { name } => {
            eprintln!(
                "note: this policy is longer than 2048 characters, so it must be a customer-managed \
                 policy (inline user policies are limited to 2048)"
            );
            println!(
                "{}",
                serde_json::to_string_pretty(&policy::bootstrap_policy(name.as_deref()))?
            );
        }
        Cmd::Apply(a) => {
            let c = client(HttpTransport::new()?, Credentials::from_env()?, &a.region);
            let mut s = Setup::open(c, &a.name, &a.state).await?;
            let mut p = ApplyParams::new(a.csr, a.cert_out, a.lambda_zip);
            p.lwa_client_id = a.lwa_client_id;
            p.auto_approve_linking = a.auto_approve_linking;
            p.event_gateway_url = a.event_gateway_url;
            p.adopt = a.adopt;
            let o = s.apply(&p).await?;
            println!("done");
            println!("iot_endpoint = {}", o.iot_endpoint);
            println!("lambda alias = {}", o.lambda_alias_arn);
            println!("certificate  = {}", o.certificate_arn);
            if o.updater_key_written {
                println!("a new updater key was stored next to the state file");
            }
        }
        Cmd::GrantSkill { state, skill_id } => {
            let region = state_region(&state)?;
            let c = client(HttpTransport::new()?, Credentials::from_env()?, &region);
            Setup::from_state(c, &state)
                .await?
                .grant_skill(&skill_id)
                .await?;
            println!("done");
        }
        Cmd::UpdateLambda { state, lambda_zip } => {
            let region = state_region(&state)?;
            let mut c = client(HttpTransport::new()?, read_updater_key(&state)?, &region);
            c.retry_auth = true; // the key may be only seconds old
            match Setup::from_state(c, &state)
                .await?
                .update_lambda(&lambda_zip)
                .await?
            {
                UpdateOutcome::Unchanged => println!("Lambda code is already up to date"),
                UpdateOutcome::Updated { version } => {
                    println!("Lambda updated, alias live -> version {version}")
                }
            }
        }
        Cmd::Destroy {
            state,
            include_adopted,
        } => {
            let region = state_region(&state)?;
            let c = client(HttpTransport::new()?, Credentials::from_env()?, &region);
            Setup::from_state(c, &state)
                .await?
                .destroy(include_adopted)
                .await?;
            println!("everything recorded in the state was removed");
        }
        Cmd::Status { state } => {
            let region = state_region(&state)?;
            let c = client(HttpTransport::new()?, Credentials::from_env()?, &region);
            let lines = Setup::from_state(c, &state).await?.status().await;
            let mut bad = 0;
            for l in &lines {
                match &l.problem {
                    None => println!("ok       {}", l.label),
                    Some(p) => {
                        bad += 1;
                        println!("PROBLEM  {}: {p}", l.label);
                    }
                }
            }
            if bad > 0 {
                return Ok(ExitCode::FAILURE);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
