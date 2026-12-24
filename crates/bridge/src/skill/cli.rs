//! `aws-hass-bridge skill ...`. AWS credentials come from `AWS_ACCESS_KEY_ID`,
//! `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`; the LWA client secret of `login` from
//! `AHB_LWA_CLIENT_SECRET` (never an argument); `import-token` also reads `AHB_SMAPI_REFRESH_TOKEN`.

use super::smapi::ReqwestHttp;
use super::{
    ApplyParams, apply, delete, import_token, login, login_url, resolve_client_id, status,
};
use crate::aws::client::{Client, HttpTransport};
use crate::aws::provision::Setup;
use crate::aws::{Credentials, Secret, cli::state_region};
use anyhow::{Context, Result, anyhow};
use clap::{Args as ClapArgs, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the Login with Amazon URL to open in a browser (needs no credentials)
    LoginUrl {
        /// Path of the state file; the login state is kept next to it
        #[arg(long)]
        state: PathBuf,
        /// Default: lwa_client_id from SSM (needs AWS credentials)
        #[arg(long)]
        client_id: Option<String>,
        /// Must be an "Allowed Return URL" of the security profile, e.g. https://localhost/ahb-setup
        #[arg(long)]
        redirect_uri: String,
    },
    /// Exchange the address the browser ended on for a refresh token and store it in SSM
    Login {
        #[arg(long)]
        state: PathBuf,
        /// Default: lwa_client_id from SSM; must match it if both exist
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        redirect_uri: String,
        /// The full address from the browser's address bar after the login
        /// (default: environment variable AHB_LWA_REDIRECT_URL)
        #[arg(long)]
        redirect_url: Option<String>,
    },
    /// Store an existing SMAPI refresh token instead of a browser login. Reads
    /// AHB_SMAPI_REFRESH_TOKEN and AHB_LWA_CLIENT_SECRET (never arguments)
    ImportToken {
        #[arg(long)]
        state: PathBuf,
    },
    /// Create or update the skill (manifest, icons, Lambda permission, linking, beta test)
    Apply(ApplyArgs),
    /// Read-only: manifest, account linking, beta test
    Status {
        #[arg(long)]
        state: PathBuf,
    },
    /// Delete the skill in the developer console
    Delete {
        #[arg(long)]
        state: PathBuf,
        /// Really delete (without it only the consequences are printed)
        #[arg(long)]
        yes: bool,
    },
}

#[derive(ClapArgs)]
struct ApplyArgs {
    #[arg(long)]
    state: PathBuf,
    /// Skill name shown in the Alexa app
    #[arg(long)]
    skill_name: String,
    #[arg(long, default_value = "de-DE")]
    locale: String,
    /// Distribution countries (repeat the flag)
    #[arg(long = "country", default_values_t = ["DE".to_string()])]
    countries: Vec<String>,
    /// Privacy policy URL (Amazon requires one before a beta test can start)
    #[arg(long)]
    privacy_url: Option<String>,
    /// Developer vendor id (default: the only one of the account)
    #[arg(long)]
    vendor_id: Option<String>,
    /// Adopt this existing skill (amzn1.ask.skill...) instead of creating one
    #[arg(long)]
    skill_id: Option<String>,
    /// E-mail of a beta tester (repeat the flag); invited only if not yet invited.
    /// Without the flag: environment variable AHB_BETA_TESTERS (comma separated)
    #[arg(long = "beta-tester")]
    beta_testers: Vec<String>,
    /// Example phrase (repeat the flag)
    #[arg(long = "example-phrase")]
    example_phrases: Vec<String>,
    #[arg(long)]
    summary: Option<String>,
    #[arg(long)]
    description: Option<String>,
    #[arg(long)]
    testing_instructions: Option<String>,
}

/// The flag wins; otherwise the environment (keeps the one-time code out of argv).
pub fn resolve_redirect_url(flag: Option<String>, env: Option<String>) -> Result<String> {
    flag.filter(|s| !s.is_empty())
        .or(env.filter(|s| !s.is_empty()))
        .ok_or_else(|| anyhow!("--redirect-url or AHB_LWA_REDIRECT_URL is required"))
}

/// Flags win; without them a comma separated environment value.
pub fn resolve_testers(flags: Vec<String>, env: Option<String>) -> Vec<String> {
    if !flags.is_empty() {
        return flags;
    }
    env.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

async fn setup(state: &std::path::Path) -> Result<Setup<HttpTransport>> {
    let region = state_region(state)?;
    let c = Client::new(HttpTransport::new()?, Credentials::from_env()?, &region);
    Setup::from_state(c, state).await
}

pub async fn run(args: Args) -> Result<ExitCode> {
    match args.cmd {
        Cmd::LoginUrl {
            state,
            client_id,
            redirect_uri,
        } => {
            let client_id = match client_id {
                Some(c) => c,
                None => {
                    let s = setup(&state).await.context(
                        "--client-id is required unless AWS credentials can read lwa_client_id from SSM",
                    )?;
                    resolve_client_id(&s, None).await?
                }
            };
            println!("{}", login_url(&state, &client_id, &redirect_uri)?);
            eprintln!(
                "Open the URL, log in, allow access. The browser then shows an error page for \
                 {redirect_uri}: copy the full address from the address bar and pass it as \
                 --redirect-url to `skill login`."
            );
        }
        Cmd::Login {
            state,
            client_id,
            redirect_uri,
            redirect_url,
        } => {
            let redirect_url =
                resolve_redirect_url(redirect_url, std::env::var("AHB_LWA_REDIRECT_URL").ok())?;
            let secret = std::env::var("AHB_LWA_CLIENT_SECRET")
                .map_err(|_| anyhow!("environment variable AHB_LWA_CLIENT_SECRET is not set"))?;
            let mut s = setup(&state).await?;
            let http = ReqwestHttp::new()?;
            login(
                &mut s,
                &http,
                &state,
                client_id.as_deref(),
                Secret::new(secret),
                &redirect_uri,
                &redirect_url,
            )
            .await?;
            println!("done");
        }
        Cmd::ImportToken { state } => {
            let env = |k: &str| {
                let v = std::env::var(k).unwrap_or_default();
                let v = v.trim();
                if v.is_empty() {
                    return Err(anyhow!("environment variable {k} is not set or empty"));
                }
                Ok(v.to_string())
            };
            let refresh = Secret::new(env("AHB_SMAPI_REFRESH_TOKEN")?);
            let secret = Secret::new(env("AHB_LWA_CLIENT_SECRET")?);
            let mut s = setup(&state).await?;
            import_token(&mut s, &ReqwestHttp::new()?, secret, refresh).await?;
            println!("done");
        }
        Cmd::Apply(a) => {
            let mut p = ApplyParams::new(&a.skill_name);
            p.locale = a.locale;
            p.countries = a.countries;
            p.privacy_url = a.privacy_url;
            p.vendor_id = a.vendor_id;
            p.skill_id = a.skill_id;
            p.beta_testers =
                resolve_testers(a.beta_testers, std::env::var("AHB_BETA_TESTERS").ok());
            if !a.example_phrases.is_empty() {
                p.example_phrases = a.example_phrases;
            }
            p.summary = a.summary.unwrap_or(p.summary);
            p.description = a.description.unwrap_or(p.description);
            p.testing = a.testing_instructions.unwrap_or(p.testing);
            let mut s = setup(&a.state).await?;
            apply(&mut s, &ReqwestHttp::new()?, &p)
                .await
                .context("skill apply")?;
        }
        Cmd::Status { state } => {
            let s = setup(&state).await?;
            if status(&s, &ReqwestHttp::new()?).await? > 0 {
                return Ok(ExitCode::FAILURE);
            }
        }
        Cmd::Delete { state, yes } => {
            let mut s = setup(&state).await?;
            delete(&mut s, &ReqwestHttp::new()?, yes).await?;
        }
    }
    Ok(ExitCode::SUCCESS)
}
