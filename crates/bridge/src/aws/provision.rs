//! Idempotent provisioning of everything infra/ (OpenTofu) creates, plus the updater user.
//!
//! Every step is get-or-create. The state file is saved after each recorded resource, so a failed
//! run continues where it stopped and `destroy` knows what to remove.
//!
//! Ownership: a resource is marked `Pending` before its create call and `Created` once the call
//! succeeded. If the create call says "already exists" and the state has no entry, the resource is
//! foreign (typically an OpenTofu setup with the same name): the step is refused unless `adopt` is
//! set, and adopted resources are skipped by `destroy` unless `include_adopted`. Resources that
//! support tags carry `ahb:managed-by=aws-setup`.

use super::client::{
    AwsError, Client, IOT, LAMBDA, QueryApi, Svc, Transport, or_exists, or_missing, xml_all,
    xml_text,
};
use super::names::{Names, RULE_KEYS};
use super::resources::{self as res};
use super::state::{Kind, Origin, Resource, State};
use super::{Credentials, Secret};
use crate::fsutil::{write_secret, write_with_mode};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use x509_parser::prelude::{FromDer, X509Certificate, X509CertificationRequest};

const LAMBDA_API: &str = "/2015-03-31/functions";
const POLL: Duration = Duration::from_secs(2);
const POLL_TRIES: usize = 60;
const BOOTSTRAP_SID: &str = "AlexaSmartHomeBootstrap";

pub struct ApplyParams {
    pub csr_path: PathBuf,
    /// The issued device certificate (public) is written here.
    pub cert_out: PathBuf,
    pub lambda_zip: PathBuf,
    /// Client id of the Login with Amazon security profile (not secret); written to SSM when given.
    pub lwa_client_id: Option<String>,
    /// Let unknown Amazon accounts link as `acct-*` callers (docs/linking.md). Off like in tofu.
    pub auto_approve_linking: bool,
    /// Default: derived from the region (eu-west-1 -> EU gateway).
    pub event_gateway_url: Option<String>,
    pub log_retention_days: u32,
    pub log_level: String,
    /// Take over existing resources with the derived names instead of refusing.
    pub adopt: bool,
}

impl ApplyParams {
    pub fn new(csr_path: PathBuf, cert_out: PathBuf, lambda_zip: PathBuf) -> Self {
        ApplyParams {
            csr_path,
            cert_out,
            lambda_zip,
            lwa_client_id: None,
            auto_approve_linking: false,
            event_gateway_url: None,
            log_retention_days: res::LOG_RETENTION_DAYS,
            log_level: "info".into(),
            adopt: false,
        }
    }
}

/// Secret SSM parameters that only the SMAPI part (skill creation) knows.
#[derive(Default)]
pub struct SecretParams {
    /// Skill messaging client (`event_client_id` / `event_client_secret`)
    pub event_client_id: Option<Secret>,
    pub event_client_secret: Option<Secret>,
    pub lwa_client_secret: Option<Secret>,
    pub smapi_refresh_token: Option<Secret>,
}

#[derive(Debug)]
pub struct ApplyOutcome {
    pub iot_endpoint: String,
    pub lambda_alias_arn: String,
    pub certificate_arn: String,
    /// A new updater key was written to `updater.key`
    pub updater_key_written: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    Unchanged,
    Updated { version: String },
}

/// One line of `status`.
#[derive(Debug)]
pub struct StatusLine {
    pub label: String,
    /// `None` = exists, `Some(text)` = missing or failed
    pub problem: Option<String>,
}

pub struct Setup<T> {
    c: Client<T>,
    st: State,
    state_path: PathBuf,
    names: Names,
    adopt: bool,
}

fn say(msg: &str) {
    println!("{msg}");
}

impl<T: Transport> Setup<T> {
    /// Start or resume a setup: checks the credentials (STS) and that an existing state belongs to
    /// this account, region and name.
    pub async fn open(c: Client<T>, name: &str, state_path: &Path) -> Result<Self> {
        let xml = c
            .query(QueryApi::Sts, "GetCallerIdentity", &[])
            .await
            .context("checking the AWS credentials (sts:GetCallerIdentity)")?;
        let account =
            xml_text(&xml, "Account").ok_or_else(|| anyhow!("no account id in the STS answer"))?;
        let st = match State::load(state_path)? {
            Some(s) => {
                if s.account_id != account || s.region != c.region || s.name != name {
                    bail!(
                        "{} belongs to name {} in {} / account {}, not to this call",
                        state_path.display(),
                        s.name,
                        s.region,
                        s.account_id
                    );
                }
                s
            }
            None => State::new(&c.region, &account, name),
        };
        let names = Names::new(name, &c.region, &account)?;
        Ok(Setup {
            c,
            st,
            state_path: state_path.into(),
            names,
            adopt: false,
        })
    }

    /// Resume from an existing state (grant-skill, update-lambda, destroy, status). Checks with STS
    /// that the credentials belong to the account of the state.
    pub async fn from_state(c: Client<T>, state_path: &Path) -> Result<Self> {
        let st = State::load(state_path)?
            .ok_or_else(|| anyhow!("{} does not exist; run apply first", state_path.display()))?;
        if st.region != c.region {
            bail!(
                "state is for region {}, client uses {}",
                st.region,
                c.region
            );
        }
        let xml = c
            .query(QueryApi::Sts, "GetCallerIdentity", &[])
            .await
            .context("checking the AWS credentials (sts:GetCallerIdentity)")?;
        let account = xml_text(&xml, "Account").unwrap_or_default();
        if account != st.account_id {
            bail!(
                "these credentials belong to account {account}, the state to {}",
                st.account_id
            );
        }
        let names = Names::new(&st.name, &st.region, &st.account_id)?;
        Ok(Setup {
            c,
            st,
            state_path: state_path.into(),
            names,
            adopt: false,
        })
    }

    fn save(&self) -> Result<()> {
        self.st.save(&self.state_path)
    }

    /// Marks a resource `Pending` before its create call. Returns the previous origin (`None` =
    /// the state knew nothing about it).
    fn begin(&mut self, kind: Kind, id: &str) -> Result<Option<Origin>> {
        let prior = self.st.origin(kind, id);
        if prior.is_none() {
            self.st.set(kind, id, Origin::Pending);
            self.save()?;
        }
        Ok(prior)
    }

    /// Evaluates a create call (see the module docs). `Some` = created now, `None` = existed.
    fn settle<V>(
        &mut self,
        kind: Kind,
        id: &str,
        prior: Option<Origin>,
        r: Result<V, AwsError>,
    ) -> Result<Option<V>> {
        match r {
            Ok(v) => {
                if !matches!(prior, Some(Origin::Created | Origin::Adopted)) {
                    self.st.set(kind, id, Origin::Created);
                    self.save()?;
                }
                Ok(Some(v))
            }
            Err(e) if e.is_exists() => {
                match prior {
                    Some(Origin::Created | Origin::Adopted) => {}
                    // our own earlier attempt that died before it was recorded
                    Some(Origin::Pending) => self.st.set(kind, id, Origin::Created),
                    None if self.adopt => {
                        say(&format!("adopting existing {kind:?} {id}"));
                        self.st.set(kind, id, Origin::Adopted);
                    }
                    None => {
                        self.st.remove(kind, id);
                        self.save()?;
                        let hint = if kind == Kind::LambdaFunction {
                            " (probably an OpenTofu setup)"
                        } else {
                            ""
                        };
                        bail!(
                            "{kind:?} {id} already exists but was not created by this setup{hint}; \
                             use another --name, or --adopt to take it over"
                        );
                    }
                }
                self.save()?;
                Ok(None)
            }
            Err(e) => {
                if prior.is_none() {
                    self.st.remove(kind, id);
                    self.save()?;
                }
                Err(e.into())
            }
        }
    }

    // ------------------------------------------------------------------ API shortcuts

    async fn ddb(&self, op: &str, body: Value) -> Result<Value, AwsError> {
        let target = format!("DynamoDB_20120810.{op}");
        self.c.json("dynamodb", "1.0", &target, &body).await
    }

    async fn logs(&self, op: &str, body: Value) -> Result<Value, AwsError> {
        let target = format!("Logs_20140328.{op}");
        self.c.json("logs", "1.1", &target, &body).await
    }

    async fn ssm(&self, op: &str, body: Value) -> Result<Value, AwsError> {
        let target = format!("AmazonSSM.{op}");
        self.c.json("ssm", "1.1", &target, &body).await
    }

    async fn iam(&self, action: &str, params: &[(&str, &str)]) -> Result<String, AwsError> {
        self.c.query(QueryApi::Iam, action, params).await
    }

    async fn iot(
        &self,
        method: &'static str,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, AwsError> {
        self.iot_svc(IOT, method, path, query, headers, body).await
    }

    async fn iot_svc(
        &self,
        svc: Svc,
        method: &'static str,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, AwsError> {
        self.c
            .rest(svc, method, path, query, headers, body.as_ref())
            .await
    }

    async fn lambda(
        &self,
        method: &'static str,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, AwsError> {
        self.c
            .rest(LAMBDA, method, path, query, &[], body.as_ref())
            .await
    }

    // ------------------------------------------------------------------ apply

    /// Creates or completes everything. Prints one line per step, never a secret.
    pub async fn apply(&mut self, p: &ApplyParams) -> Result<ApplyOutcome> {
        self.adopt = p.adopt;
        let gateway = match &p.event_gateway_url {
            Some(u) => u.clone(),
            None => res::event_gateway(&self.c.region)
                .ok_or_else(|| {
                    anyhow!(
                        "no Alexa event gateway known for region {}; pass --event-gateway-url",
                        self.c.region
                    )
                })?
                .to_string(),
        };
        say("IoT data endpoint");
        let ep = self
            .iot(
                "GET",
                "/endpoint",
                &[("endpointType", "iot:Data-ATS")],
                &[],
                None,
            )
            .await
            .context("DescribeEndpoint")?;
        let endpoint = ep["endpointAddress"]
            .as_str()
            .ok_or_else(|| anyhow!("DescribeEndpoint returned no address"))?
            .to_string();
        self.st.iot_endpoint = Some(endpoint.clone());
        self.save()?;

        self.table().await.context("DynamoDB table")?;
        self.log_groups(p.log_retention_days)
            .await
            .context("log groups")?;
        self.roles().await.context("IAM roles")?;
        self.iot_identity(p)
            .await
            .context("IoT policy, thing and certificate")?;
        self.function(p, &endpoint, &gateway)
            .await
            .context("Lambda function")?;
        self.parameters(p).await.context("SSM parameters")?;
        self.rules().await.context("IoT topic rules")?;
        let updater_key_written = self.updater().await.context("updater user")?;
        self.save()?;
        Ok(ApplyOutcome {
            iot_endpoint: endpoint,
            lambda_alias_arn: self.names.alias_arn(),
            certificate_arn: self.st.certificate_arn.clone().unwrap_or_default(),
            updater_key_written,
        })
    }

    async fn table(&mut self) -> Result<()> {
        let t = self.names.table();
        say(&format!("DynamoDB table {t}"));
        let prior = self.begin(Kind::DynamoTable, &t)?;
        let mut tries = 0;
        let r = loop {
            let r = self
                .ddb(
                    "CreateTable",
                    json!({
                        "TableName": t,
                        "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }],
                        "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }],
                        "BillingMode": "PROVISIONED",
                        "ProvisionedThroughput": {
                            "ReadCapacityUnits": res::TABLE_RCU,
                            "WriteCapacityUnits": res::TABLE_WCU,
                        },
                        "Tags": [{ "Key": res::TAG_KEY, "Value": res::TAG_VALUE }],
                    }),
                )
                .await;
            tries += 1;
            if !r.as_ref().is_err_and(AwsError::is_exists) || tries > POLL_TRIES {
                break r;
            }
            // a table that is still being deleted blocks the name: wait until it is gone
            match self.ddb("DescribeTable", json!({ "TableName": t })).await {
                Err(e) if e.is_not_found() => {}
                Ok(d) if d["Table"]["TableStatus"] == "DELETING" => self.c.sleep(POLL).await,
                _ => break r,
            }
        };
        self.settle(Kind::DynamoTable, &t, prior, r)?;
        let mut active = false;
        for _ in 0..POLL_TRIES {
            let d = self.ddb("DescribeTable", json!({ "TableName": t })).await?;
            if d["Table"]["TableStatus"] == "ACTIVE" {
                active = true;
                break;
            }
            self.c.sleep(POLL).await;
        }
        if !active {
            bail!("table {t} did not become ACTIVE");
        }
        let ttl = self
            .ddb("DescribeTimeToLive", json!({ "TableName": t }))
            .await?;
        let status = ttl["TimeToLiveDescription"]["TimeToLiveStatus"]
            .as_str()
            .unwrap_or("");
        if !matches!(status, "ENABLED" | "ENABLING") {
            self.ddb(
                "UpdateTimeToLive",
                json!({
                    "TableName": t,
                    "TimeToLiveSpecification": { "Enabled": true, "AttributeName": "ttl" },
                }),
            )
            .await?;
        }
        Ok(())
    }

    async fn log_groups(&mut self, retention_days: u32) -> Result<()> {
        for g in [self.names.lambda_log_group(), self.names.rule_log_group()] {
            say(&format!("log group {g}"));
            let prior = self.begin(Kind::LogGroup, &g)?;
            let r = self
                .logs(
                    "CreateLogGroup",
                    json!({ "logGroupName": g, "tags": { res::TAG_KEY: res::TAG_VALUE } }),
                )
                .await;
            self.settle(Kind::LogGroup, &g, prior, r)?;
            self.logs(
                "PutRetentionPolicy",
                json!({ "logGroupName": g, "retentionInDays": retention_days }),
            )
            .await?;
        }
        Ok(())
    }

    async fn roles(&mut self) -> Result<()> {
        let n = self.names.clone();
        let roles = [
            (
                n.rules_role(),
                res::rules_trust(&n),
                "rules",
                res::rules_policy(&n),
            ),
            (
                n.lambda_role(),
                res::trust("lambda.amazonaws.com", None),
                "ahb",
                res::lambda_policy(&n),
            ),
        ];
        for (role, trust, policy_name, policy) in roles {
            say(&format!("IAM role {role}"));
            let prior = self.begin(Kind::IamRole, &role)?;
            let r = self
                .iam(
                    "CreateRole",
                    &[
                        ("RoleName", &role),
                        ("AssumeRolePolicyDocument", &trust.to_string()),
                        ("Tags.member.1.Key", res::TAG_KEY),
                        ("Tags.member.1.Value", res::TAG_VALUE),
                    ],
                )
                .await;
            self.settle(Kind::IamRole, &role, prior, r)?;
            self.iam_put(
                "PutRolePolicy",
                &[
                    ("RoleName", &role),
                    ("PolicyName", policy_name),
                    ("PolicyDocument", &policy.to_string()),
                ],
            )
            .await?;
        }
        Ok(())
    }

    /// A just created role or user may not be visible to the policy call yet.
    async fn iam_put(&self, action: &str, params: &[(&str, &str)]) -> Result<String, AwsError> {
        let mut tries = 0;
        loop {
            match self.iam(action, params).await {
                Err(e) if e.code == "NoSuchEntity" && tries < 8 => {
                    tries += 1;
                    self.c.sleep(POLL).await;
                }
                r => return r,
            }
        }
    }

    async fn iot_identity(&mut self, p: &ApplyParams) -> Result<()> {
        let n = self.names.clone();
        let (thing, policy) = (n.thing().to_string(), n.iot_policy());
        say(&format!("IoT policy {policy}"));
        let prior = self.begin(Kind::IotPolicy, &policy)?;
        let doc = res::iot_policy(&n);
        let r = self
            .iot(
                "POST",
                &format!("/policies/{policy}"),
                &[],
                &[],
                Some(json!({
                    "policyDocument": doc.to_string(),
                    "tags": [{ "Key": res::TAG_KEY, "Value": res::TAG_VALUE }],
                })),
            )
            .await;
        if self.settle(Kind::IotPolicy, &policy, prior, r)?.is_none() {
            self.sync_policy(&policy, &doc).await?;
        }

        say(&format!("IoT thing {thing}"));
        let prior = self.begin(Kind::IotThing, &thing)?;
        // CreateThing succeeds for an existing thing, so look first
        let path = format!("/things/{thing}");
        let r = match or_missing(self.iot("GET", &path, &[], &[], None).await)? {
            Some(_) => Err(AwsError {
                status: 409,
                code: "ResourceAlreadyExistsException".into(),
                message: "thing exists".into(),
            }),
            None => self.iot("POST", &path, &[], &[], Some(json!({}))).await,
        };
        self.settle(Kind::IotThing, &thing, prior, r)?;

        let arn = self.certificate(p).await?;
        say("attaching policy and thing to the certificate");
        or_exists(
            self.iot(
                "PUT",
                &format!("/target-policies/{policy}"),
                &[],
                &[],
                Some(json!({ "target": arn })),
            )
            .await,
        )?;
        or_exists(
            self.iot(
                "PUT",
                &format!("/things/{thing}/principals"),
                &[],
                &[("x-amzn-principal", &arn)],
                None,
            )
            .await,
        )?;
        Ok(())
    }

    /// Makes an existing IoT policy match `doc` (new default version, old versions removed).
    async fn sync_policy(&self, policy: &str, doc: &Value) -> Result<()> {
        let cur = self
            .iot("GET", &format!("/policies/{policy}"), &[], &[], None)
            .await?;
        let same = cur["policyDocument"]
            .as_str()
            .and_then(|d| serde_json::from_str::<Value>(d).ok())
            .is_some_and(|d| d == *doc);
        if same {
            return Ok(());
        }
        say("updating the IoT policy document");
        let path = format!("/policies/{policy}/version");
        let versions = self.iot("GET", &path, &[], &[], None).await?;
        for v in versions["policyVersions"].as_array().into_iter().flatten() {
            if v["isDefaultVersion"] != json!(true)
                && let Some(id) = v["versionId"].as_str()
            {
                self.iot("DELETE", &format!("{path}/{id}"), &[], &[], None)
                    .await?;
            }
        }
        self.iot(
            "POST",
            &path,
            &[("setAsDefault", "true")],
            &[],
            Some(json!({ "policyDocument": doc.to_string() })),
        )
        .await?;
        Ok(())
    }

    async fn certificate(&mut self, p: &ApplyParams) -> Result<String> {
        let thing = self.names.thing().to_string();
        let csr = std::fs::read_to_string(&p.csr_path)
            .with_context(|| format!("reading {}", p.csr_path.display()))?;
        // candidates: the state's certificate and whatever the thing carries (crash after creation)
        let mut ids: Vec<String> = self.st.certificate_id.iter().cloned().collect();
        let principals = or_missing(
            self.iot(
                "GET",
                &format!("/things/{thing}/principals"),
                &[],
                &[],
                None,
            )
            .await,
        )?;
        for a in principals
            .iter()
            .flat_map(|v| v["principals"].as_array().into_iter().flatten())
        {
            if let Some((_, id)) = a.as_str().and_then(|a| a.split_once(":cert/"))
                && !ids.iter().any(|i| i == id)
            {
                ids.push(id.to_string());
            }
        }
        let mut found = None;
        for id in ids {
            let d = or_missing(
                self.iot("GET", &format!("/certificates/{id}"), &[], &[], None)
                    .await,
            )?;
            let Some(d) = d else { continue };
            let d = d["certificateDescription"].clone();
            if same_public_key(&csr, d["certificatePem"].as_str().unwrap_or("")) {
                found = Some(d);
                break;
            }
            say(&format!("certificate {id} has another key: retiring it"));
            self.retire_certificate(&id).await?;
        }
        let desc = match found {
            Some(d) => {
                say("IoT certificate (existing)");
                d
            }
            None => {
                say("IoT certificate from the CSR");
                // no retry on 5xx: the certificate may exist even if the answer was lost
                let r = self
                    .iot_svc(
                        IOT.once(),
                        "POST",
                        "/certificates",
                        &[("setAsActive", "true")],
                        &[],
                        Some(json!({ "certificateSigningRequest": csr })),
                    )
                    .await;
                match r {
                    Ok(v) => v,
                    Err(e) if e.is_exists() || e.status >= 500 || e.status == 0 => {
                        say(
                            "CreateCertificateFromCsr failed; looking for a certificate with our key",
                        );
                        self.find_certificate(&csr)
                            .await?
                            .ok_or_else(|| anyhow::Error::from(e))?
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        };
        let id = desc["certificateId"]
            .as_str()
            .ok_or_else(|| anyhow!("certificate id missing"))?
            .to_string();
        let arn = desc["certificateArn"]
            .as_str()
            .map_or_else(|| self.names.cert_arn(&id), str::to_string);
        self.st.certificate_id = Some(id.clone());
        self.st.certificate_arn = Some(arn.clone());
        // it carries the key of our CSR, so it is ours
        self.st.set(Kind::IotCertificate, &id, Origin::Created);
        self.save()?;
        let Some(pem) = desc["certificatePem"].as_str() else {
            bail!("certificate {id} has no PEM");
        };
        if std::fs::read_to_string(&p.cert_out).ok().as_deref() != Some(pem) {
            write_with_mode(&p.cert_out, pem.as_bytes(), 0o644)?;
            say(&format!("certificate written to {}", p.cert_out.display()));
        }
        Ok(arn)
    }

    /// Looks through the account's certificates for one with the public key of `csr`.
    async fn find_certificate(&self, csr: &str) -> Result<Option<Value>> {
        let mut marker: Option<String> = None;
        let mut seen = 0;
        loop {
            let mut q = vec![("pageSize", "100")];
            if let Some(m) = &marker {
                q.push(("marker", m));
            }
            let page = self.iot("GET", "/certificates", &q, &[], None).await?;
            for c in page["certificates"].as_array().into_iter().flatten() {
                let Some(id) = c["certificateId"].as_str() else {
                    continue;
                };
                seen += 1;
                if seen > 300 {
                    return Ok(None);
                }
                let d = self
                    .iot("GET", &format!("/certificates/{id}"), &[], &[], None)
                    .await?;
                let d = d["certificateDescription"].clone();
                if same_public_key(csr, d["certificatePem"].as_str().unwrap_or("")) {
                    return Ok(Some(d));
                }
            }
            match page["nextMarker"].as_str() {
                Some(m) => marker = Some(m.to_string()),
                None => return Ok(None),
            }
        }
    }

    /// Detaches a certificate from the thing and policy and deactivates it.
    async fn retire_certificate(&self, id: &str) -> Result<()> {
        let arn = self.names.cert_arn(id);
        or_missing(
            self.iot(
                "POST",
                &format!("/target-policies/{}", self.names.iot_policy()),
                &[],
                &[],
                Some(json!({ "target": arn })),
            )
            .await,
        )?;
        or_missing(
            self.iot(
                "DELETE",
                &format!("/things/{}/principals", self.names.thing()),
                &[],
                &[("x-amzn-principal", &arn)],
                None,
            )
            .await,
        )?;
        or_missing(
            self.iot(
                "PUT",
                &format!("/certificates/{id}"),
                &[("newStatus", "INACTIVE")],
                &[],
                None,
            )
            .await,
        )?;
        Ok(())
    }

    async fn lambda_config(&self) -> Result<Value, AwsError> {
        let v = self
            .lambda(
                "GET",
                &format!("{LAMBDA_API}/{}", self.names.function()),
                &[],
                None,
            )
            .await?;
        Ok(v["Configuration"].clone())
    }

    /// Waits until the function is active and no update is running; returns its configuration.
    async fn wait_function(&self) -> Result<Value> {
        for _ in 0..POLL_TRIES {
            let cfg = self.lambda_config().await?;
            let state = cfg["State"].as_str().unwrap_or("Active");
            let update = cfg["LastUpdateStatus"].as_str().unwrap_or("Successful");
            if state == "Failed" || update == "Failed" {
                bail!(
                    "Lambda update failed: {}",
                    cfg["LastUpdateStatusReason"]
                        .as_str()
                        .or(cfg["StateReason"].as_str())
                        .unwrap_or("unknown")
                );
            }
            if state != "Pending" && update != "InProgress" {
                return Ok(cfg);
            }
            self.c.sleep(POLL).await;
        }
        bail!("Lambda function did not settle in time")
    }

    async fn function(&mut self, p: &ApplyParams, endpoint: &str, gateway: &str) -> Result<()> {
        let n = self.names.clone();
        let f = n.function();
        let zip = std::fs::read(&p.lambda_zip)
            .with_context(|| format!("reading {}", p.lambda_zip.display()))?;
        let sha = B64.encode(Sha256::digest(&zip));
        let settings = json!({
            "Role": n.role_arn(&n.lambda_role()),
            "Runtime": "provided.al2023",
            "Handler": "bootstrap",
            "MemorySize": res::LAMBDA_MEMORY_MB,
            "Timeout": res::LAMBDA_TIMEOUT_S,
            "Environment": res::lambda_env(&n, endpoint, gateway, p.auto_approve_linking, &p.log_level),
            "LoggingConfig": res::lambda_logging(&n, &p.log_level),
        });
        say(&format!("Lambda function {f}"));
        let prior = self.begin(Kind::LambdaFunction, &f)?;
        let mut create = settings.clone();
        create["FunctionName"] = json!(f);
        create["Tags"] = json!({ res::TAG_KEY: res::TAG_VALUE });
        create["Architectures"] = json!(["arm64"]);
        create["Publish"] = json!(false);
        create["Code"] = json!({ "ZipFile": B64.encode(&zip) });
        let r = self.lambda("POST", LAMBDA_API, &[], Some(create)).await;
        let created = self.settle(Kind::LambdaFunction, &f, prior, r)?.is_some();
        let mut cfg = self.wait_function().await?;
        if !created {
            if cfg["Architectures"][0] != "arm64" {
                bail!("function {f} exists with another architecture; the Lambda zip is arm64");
            }
            // an unneeded configuration update would make PublishVersion create a new version
            if !json_subset(&settings, &cfg) {
                say("updating the function configuration");
                self.lambda(
                    "PUT",
                    &format!("{LAMBDA_API}/{f}/configuration"),
                    &[],
                    Some(settings),
                )
                .await?;
                cfg = self.wait_function().await?;
            }
            if cfg["CodeSha256"] != json!(sha) {
                say("updating the function code");
                self.update_code(&zip).await?;
                cfg = self.wait_function().await?;
            }
        }
        if cfg["CodeSha256"] != json!(sha) {
            bail!(
                "the deployed code does not match {}",
                p.lambda_zip.display()
            );
        }
        let version = self.publish_and_alias(&sha, true).await?;
        say(&format!("alias live -> version {version}"));
        self.st.lambda_arn = Some(n.function_arn());
        self.st.lambda_alias_arn = Some(n.alias_arn());
        self.st.lambda_code_sha256 = Some(sha);
        self.save()?;

        for key in ["state", "disc"] {
            self.add_permission(
                &format!("IotRule-{key}"),
                "iot.amazonaws.com",
                json!({ "SourceArn": n.iot_arn(&format!("rule/{}", n.rule(key))) }),
            )
            .await?;
        }
        Ok(())
    }

    async fn update_code(&self, zip: &[u8]) -> Result<(), AwsError> {
        self.lambda(
            "PUT",
            &format!("{LAMBDA_API}/{}/code", self.names.function()),
            &[],
            Some(json!({ "ZipFile": B64.encode(zip), "Publish": false })),
        )
        .await
        .map(|_| ())
    }

    /// Publishes `$LATEST` (a no-op if nothing changed) and points the alias `live` at it.
    /// `create_alias`: also create the alias if missing (needs `lambda:CreateAlias`, which the
    /// updater user does not have).
    async fn publish_and_alias(&self, sha: &str, create_alias: bool) -> Result<String> {
        let f = self.names.function();
        let v = self
            .lambda(
                "POST",
                &format!("{LAMBDA_API}/{f}/versions"),
                &[],
                Some(json!({ "CodeSha256": sha })),
            )
            .await?;
        let version = v["Version"]
            .as_str()
            .ok_or_else(|| anyhow!("PublishVersion returned no version"))?
            .to_string();
        let created = if create_alias {
            or_exists(
                self.lambda(
                    "POST",
                    &format!("{LAMBDA_API}/{f}/aliases"),
                    &[],
                    Some(json!({ "Name": "live", "FunctionVersion": version })),
                )
                .await,
            )?
        } else {
            None
        };
        if created.is_none() {
            self.lambda(
                "PUT",
                &format!("{LAMBDA_API}/{f}/aliases/live"),
                &[],
                Some(json!({ "FunctionVersion": version })),
            )
            .await?;
        }
        Ok(version)
    }

    async fn add_permission(&self, sid: &str, principal: &str, extra: Value) -> Result<()> {
        let mut body = json!({
            "StatementId": sid,
            "Action": "lambda:InvokeFunction",
            "Principal": principal,
        });
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        or_exists(
            self.lambda(
                "POST",
                &format!("{LAMBDA_API}/{}/policy", self.names.function()),
                &[("Qualifier", "live")],
                Some(body),
            )
            .await,
        )?;
        Ok(())
    }

    async fn put_param(
        &mut self,
        name: &str,
        value: &str,
        secure: bool,
        overwrite: bool,
    ) -> Result<()> {
        let prior = self.begin(Kind::SsmParameter, name)?;
        let r = self
            .ssm(
                "PutParameter",
                json!({
                    "Name": name,
                    "Value": value,
                    "Type": if secure { "SecureString" } else { "String" },
                    "Tier": "Standard",
                    "Overwrite": overwrite,
                }),
            )
            .await;
        // an error message could quote request data: for secrets keep the code only
        let r = r.map_err(|e| {
            if secure {
                AwsError {
                    message: "(message withheld)".into(),
                    ..e
                }
            } else {
                e
            }
        });
        // never overwritten (`callers`): "exists" is fine, the function step already refused
        // foreign setups
        let r = if overwrite {
            r.map(|_| ())
        } else {
            or_exists(r).map(|_| ())
        };
        match r {
            Ok(()) => {
                self.st.set(Kind::SsmParameter, name, Origin::Created);
                self.save()?;
            }
            Err(e) => {
                if prior.is_none() {
                    self.st.remove(Kind::SsmParameter, name);
                    self.save()?;
                }
                return Err(e.into());
            }
        }
        Ok(())
    }

    async fn parameters(&mut self, p: &ApplyParams) -> Result<()> {
        let prefix = self.names.ssm_prefix();
        say("SSM parameters");
        // never overwrite: the callers map may have been edited since
        self.put_param(&format!("{prefix}callers"), res::CALLERS_JSON, false, false)
            .await?;
        if let Some(id) = &p.lwa_client_id {
            self.put_param(&format!("{prefix}lwa_client_id"), id, false, true)
                .await?;
        }
        Ok(())
    }

    async fn rules(&mut self) -> Result<()> {
        let n = self.names.clone();
        // IoT takes the tag header raw; a percent-encoded ':' (%3A) is rejected with HTTP 400
        let tag = format!("{}={}", res::TAG_KEY, res::TAG_VALUE);
        for key in RULE_KEYS {
            let rule = n.rule(key);
            say(&format!("IoT topic rule {rule}"));
            let prior = self.begin(Kind::IotRule, &rule)?;
            // the REST payload of CreateTopicRule/ReplaceTopicRule is the rule itself, not wrapped
            let body = res::rule_payload(&n, key);
            let path = format!("/rules/{rule}");
            let r = self
                .iot(
                    "POST",
                    &path,
                    &[],
                    &[("x-amz-tagging", &tag)],
                    Some(body.clone()),
                )
                .await;
            if self.settle(Kind::IotRule, &rule, prior, r)?.is_none() {
                self.iot("PATCH", &path, &[], &[], Some(body)).await?;
            }
        }
        Ok(())
    }

    async fn updater(&mut self) -> Result<bool> {
        let n = self.names.clone();
        let user = n.updater_user();
        say(&format!("updater user {user}"));
        let prior = self.begin(Kind::IamUser, &user)?;
        let r = self
            .iam(
                "CreateUser",
                &[
                    ("UserName", &user),
                    ("Tags.member.1.Key", res::TAG_KEY),
                    ("Tags.member.1.Value", res::TAG_VALUE),
                ],
            )
            .await;
        self.settle(Kind::IamUser, &user, prior, r)?;
        self.iam_put(
            "PutUserPolicy",
            &[
                ("UserName", &user),
                ("PolicyName", "update-lambda"),
                ("PolicyDocument", &res::updater_policy(&n).to_string()),
            ],
        )
        .await?;
        self.st.updater_user = Some(user.clone());
        let key_path = State::updater_key_path(&self.state_path);
        if self.st.updater_access_key_id.is_some()
            && read_updater_key(&self.state_path)
                .is_ok_and(|k| Some(&k.access_key_id) == self.st.updater_access_key_id.as_ref())
        {
            return Ok(false);
        }
        // a key whose secret was lost: on our own user drop all keys, then issue a new one
        if self.st.origin(Kind::IamUser, &user) == Some(Origin::Created) {
            let keys = self.iam("ListAccessKeys", &[("UserName", &user)]).await?;
            for id in xml_all(&keys, "AccessKeyId") {
                self.iam(
                    "DeleteAccessKey",
                    &[("UserName", &user), ("AccessKeyId", &id)],
                )
                .await?;
            }
        }
        let xml = self.iam("CreateAccessKey", &[("UserName", &user)]).await?;
        let (Some(id), Some(secret)) = (
            xml_text(&xml, "AccessKeyId"),
            xml_text(&xml, "SecretAccessKey"),
        ) else {
            bail!("CreateAccessKey returned no key");
        };
        let doc = json!({ "access_key_id": id, "secret_access_key": secret });
        write_secret(&key_path, doc.to_string().as_bytes())?;
        say(&format!("updater key written to {}", key_path.display()));
        self.st.updater_access_key_id = Some(id);
        self.save()?;
        Ok(true)
    }

    // ------------------------------------------------------------------ later steps

    /// Skill id recorded in the state (set by `grant_skill` or `set_skill_id`).
    pub fn skill_id(&self) -> Option<String> {
        self.st.skill_id.clone()
    }

    /// Records (or clears) the skill id right away, e.g. directly after SMAPI created the skill.
    pub fn set_skill_id(&mut self, id: Option<&str>) -> Result<()> {
        self.st.skill_id = id.map(Into::into);
        self.save()
    }

    /// ARN of the Lambda alias `live` (the skill endpoint); known after `apply`.
    pub fn lambda_alias_arn(&self) -> Option<String> {
        self.st.lambda_alias_arn.clone()
    }

    /// Reads (and decrypts) SSM parameter `/ahb/<name>/<key>`; `None` if it does not exist.
    /// Error text is reduced to the code because a message could quote data.
    pub async fn get_param(&self, key: &str) -> Result<Option<Secret>> {
        let name = format!("{}{key}", self.names.ssm_prefix());
        match self
            .ssm(
                "GetParameter",
                json!({ "Name": name, "WithDecryption": true }),
            )
            .await
        {
            Ok(v) => Ok(v["Parameter"]["Value"].as_str().map(Secret::new)),
            Err(e) if e.is_not_found() || e.code == "ParameterNotFound" => Ok(None),
            Err(e) => bail!(
                "reading SSM parameter {name}: {} (HTTP {})",
                e.code,
                e.status
            ),
        }
    }

    /// Temporary invoke permission without a skill id, only while a new skill is created.
    pub async fn grant_bootstrap(&mut self) -> Result<()> {
        say("temporary Alexa invoke permission (for the skill creation)");
        self.revoke_bootstrap_quiet().await?;
        self.add_permission(BOOTSTRAP_SID, "alexa-connectedhome.amazon.com", json!({}))
            .await
    }

    /// Removes the permission of `grant_bootstrap` (no-op when it is not there).
    pub async fn revoke_bootstrap(&mut self) -> Result<()> {
        if self.revoke_bootstrap_quiet().await? {
            say("temporary Alexa invoke permission removed");
        }
        Ok(())
    }

    /// Whether the temporary permission of `grant_bootstrap` is still in the policy of the
    /// `live` alias (an interrupted `skill apply` leaves it). No policy at all means no.
    pub async fn bootstrap_present(&self) -> Result<bool> {
        let f = self.names.function();
        let policy = or_missing(
            self.lambda(
                "GET",
                &format!("{LAMBDA_API}/{f}/policy"),
                &[("Qualifier", "live")],
                None,
            )
            .await,
        )?;
        let doc = policy
            .as_ref()
            .and_then(|v| v["Policy"].as_str())
            .unwrap_or("");
        Ok(doc.contains(&format!("\"{BOOTSTRAP_SID}\"")))
    }

    async fn revoke_bootstrap_quiet(&self) -> Result<bool> {
        let f = self.names.function();
        Ok(or_missing(
            self.lambda(
                "DELETE",
                &format!("{LAMBDA_API}/{f}/policy/{BOOTSTRAP_SID}"),
                &[("Qualifier", "live")],
                None,
            )
            .await,
        )?
        .is_some())
    }

    pub async fn grant_skill(&mut self, skill_id: &str) -> Result<()> {
        if !skill_id.starts_with("amzn1.ask.skill.") {
            bail!("skill id must look like amzn1.ask.skill.<uuid>");
        }
        say("Alexa invoke permission");
        let f = self.names.function();
        let policy = or_missing(
            self.lambda(
                "GET",
                &format!("{LAMBDA_API}/{f}/policy"),
                &[("Qualifier", "live")],
                None,
            )
            .await,
        )?;
        let doc = policy
            .as_ref()
            .and_then(|v| v["Policy"].as_str())
            .unwrap_or("");
        if doc.contains("\"AlexaSmartHome\"") && doc.contains(skill_id) {
            say("permission already in place");
        } else {
            or_missing(
                self.lambda(
                    "DELETE",
                    &format!("{LAMBDA_API}/{f}/policy/AlexaSmartHome"),
                    &[("Qualifier", "live")],
                    None,
                )
                .await,
            )?;
            self.add_permission(
                "AlexaSmartHome",
                "alexa-connectedhome.amazon.com",
                json!({ "EventSourceToken": skill_id }),
            )
            .await?;
        }
        self.st.skill_id = Some(skill_id.into());
        self.save()
    }

    /// The skill step (`skill apply`, `skill login`) calls this once it knows the skill messaging client and the LWA secrets.
    /// Values go to SSM as SecureString (default key); they are never logged.
    pub async fn put_secret_params(&mut self, s: &SecretParams) -> Result<()> {
        let prefix = self.names.ssm_prefix();
        let all = [
            ("event_client_id", &s.event_client_id),
            ("event_client_secret", &s.event_client_secret),
            ("lwa_client_secret", &s.lwa_client_secret),
            ("smapi_refresh_token", &s.smapi_refresh_token),
        ];
        for (name, value) in all {
            if let Some(v) = value {
                say(&format!("SSM parameter {prefix}{name}"));
                self.put_param(&format!("{prefix}{name}"), v.expose(), true, true)
                    .await?;
            }
        }
        Ok(())
    }

    /// Deploys a new Lambda zip (needs only the updater key's permissions): update code, wait,
    /// publish, move `live`. Skips if the code is already deployed.
    pub async fn update_lambda(&mut self, zip_path: &Path) -> Result<UpdateOutcome> {
        let zip =
            std::fs::read(zip_path).with_context(|| format!("reading {}", zip_path.display()))?;
        let sha = B64.encode(Sha256::digest(&zip));
        let cfg = self.lambda_config().await.context("GetFunction")?;
        if cfg["CodeSha256"] == json!(sha)
            && self.st.lambda_code_sha256.as_deref() == Some(sha.as_str())
        {
            return Ok(UpdateOutcome::Unchanged);
        }
        if cfg["CodeSha256"] != json!(sha) {
            // a running configuration update would make UpdateFunctionCode fail with a conflict
            self.wait_function().await?;
            say("updating the function code");
            self.update_code(&zip).await.context("UpdateFunctionCode")?;
        }
        self.wait_function().await?;
        let version = self
            .publish_and_alias(&sha, false)
            .await
            .context("publishing the new version")?;
        self.st.lambda_code_sha256 = Some(sha);
        self.save()?;
        Ok(UpdateOutcome::Updated { version })
    }

    // ------------------------------------------------------------------ status

    /// Read-only: does every expected resource exist?
    pub async fn status(&self) -> Vec<StatusLine> {
        let n = &self.names;
        let (f, thing, policy) = (n.function(), n.thing().to_string(), n.iot_policy());
        let mut out = Vec::new();
        let mut line = |label: String, r: Result<(), AwsError>| {
            out.push(StatusLine {
                label,
                problem: r.err().map(|e| {
                    if e.is_not_found() {
                        "missing".into()
                    } else {
                        e.to_string()
                    }
                }),
            });
        };
        let t = n.table();
        line(
            format!("DynamoDB table {t}"),
            self.ddb("DescribeTable", json!({ "TableName": t }))
                .await
                .map(|_| ()),
        );
        for g in [n.lambda_log_group(), n.rule_log_group()] {
            let r = self
                .logs("DescribeLogGroups", json!({ "logGroupNamePrefix": g }))
                .await
                .and_then(|v| {
                    if v["logGroups"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|x| x["logGroupName"] == json!(g)))
                    {
                        Ok(())
                    } else {
                        Err(not_found())
                    }
                });
            line(format!("log group {g}"), r);
        }
        for role in [n.rules_role(), n.lambda_role()] {
            line(
                format!("IAM role {role}"),
                self.iam("GetRole", &[("RoleName", &role)])
                    .await
                    .map(|_| ()),
            );
        }
        line(
            format!("IoT policy {policy}"),
            self.iot("GET", &format!("/policies/{policy}"), &[], &[], None)
                .await
                .map(|_| ()),
        );
        line(
            format!("IoT thing {thing}"),
            self.iot("GET", &format!("/things/{thing}"), &[], &[], None)
                .await
                .map(|_| ()),
        );
        let cert = match &self.st.certificate_id {
            Some(id) => self
                .iot("GET", &format!("/certificates/{id}"), &[], &[], None)
                .await
                .and_then(|d| {
                    if d["certificateDescription"]["status"] == "ACTIVE" {
                        Ok(())
                    } else {
                        Err(AwsError {
                            status: 200,
                            code: "Inactive".into(),
                            message: "certificate is not ACTIVE".into(),
                        })
                    }
                }),
            None => Err(not_found()),
        };
        line("IoT certificate (ACTIVE)".into(), cert);
        line(
            format!("Lambda function {f}"),
            self.lambda_config().await.map(|_| ()),
        );
        line(
            format!("Lambda alias {f}:live"),
            self.lambda("GET", &format!("{LAMBDA_API}/{f}/aliases/live"), &[], None)
                .await
                .map(|_| ()),
        );
        let policy_doc = self
            .lambda(
                "GET",
                &format!("{LAMBDA_API}/{f}/policy"),
                &[("Qualifier", "live")],
                None,
            )
            .await
            .map(|v| v["Policy"].as_str().unwrap_or("").to_string());
        let mut sids = vec!["IotRule-state", "IotRule-disc"];
        if self.st.skill_id.is_some() {
            sids.push("AlexaSmartHome");
        }
        for sid in sids {
            let r = match &policy_doc {
                Ok(d) if d.contains(&format!("\"{sid}\"")) => Ok(()),
                Ok(_) => Err(not_found()),
                Err(e) => Err(e.clone()),
            };
            line(format!("Lambda permission {sid}"), r);
        }
        let p = n.ssm_prefix();
        // the Lambda cannot work before the skill step wrote the messaging client
        let mut params = vec![
            format!("{p}callers"),
            format!("{p}event_client_id"),
            format!("{p}event_client_secret"),
        ];
        params.extend(
            self.st
                .resources
                .iter()
                .filter(|r| r.kind == Kind::SsmParameter)
                .map(|r| r.id.clone()),
        );
        params.sort();
        params.dedup();
        for name in params {
            let r = self
                .ssm("GetParameter", json!({ "Name": name }))
                .await
                .map(|_| ());
            let r = r.map_err(|mut e| {
                if e.is_not_found() && name.contains("event_client_") {
                    e.message = "missing: written by the skill step".into();
                    e.code = "Incomplete".into();
                    e.status = 200;
                }
                e
            });
            line(format!("SSM parameter {name}"), r);
        }
        for key in RULE_KEYS {
            let r = n.rule(key);
            line(
                format!("IoT topic rule {r}"),
                self.iot("GET", &format!("/rules/{r}"), &[], &[], None)
                    .await
                    .map(|_| ()),
            );
        }
        let u = n.updater_user();
        line(
            format!("updater user {u}"),
            self.iam("GetUser", &[("UserName", &u)]).await.map(|_| ()),
        );
        out
    }

    // ------------------------------------------------------------------ teardown

    pub async fn destroy(&mut self, include_adopted: bool) -> Result<()> {
        let mut skipped = Vec::new();
        for r in self.st.teardown_order() {
            let ours = match r.origin {
                Origin::Created => true,
                Origin::Adopted => include_adopted,
                // unclear: only if the tag proves it (checked where the API returns tags)
                Origin::Pending => self.has_tag(&r).await?,
            };
            if !ours {
                say(&format!(
                    "keeping {:?} {} (not created by this setup)",
                    r.kind, r.id
                ));
                skipped.push(format!("{:?} {}", r.kind, r.id));
                continue;
            }
            say(&format!("removing {:?} {}", r.kind, r.id));
            self.destroy_one(&r)
                .await
                .with_context(|| format!("removing {:?} {}", r.kind, r.id))?;
            self.st.remove(r.kind, &r.id);
            self.save()?;
        }
        std::fs::remove_file(State::updater_key_path(&self.state_path)).ok();
        std::fs::remove_file(&self.state_path).ok();
        if !skipped.is_empty() {
            say(&format!("left in place: {}", skipped.join(", ")));
        }
        Ok(())
    }

    /// Does the resource carry our tag? Only Lambda functions, roles and users can tell.
    async fn has_tag(&self, r: &Resource) -> Result<bool> {
        let id = r.id.as_str();
        Ok(match r.kind {
            Kind::LambdaFunction => {
                let v = or_missing(
                    self.lambda("GET", &format!("{LAMBDA_API}/{id}"), &[], None)
                        .await,
                )?;
                v.is_none_or(|v| v["Tags"][res::TAG_KEY] == json!(res::TAG_VALUE))
            }
            Kind::IamRole | Kind::IamUser => {
                let (action, key) = if r.kind == Kind::IamRole {
                    ("GetRole", "RoleName")
                } else {
                    ("GetUser", "UserName")
                };
                let x = or_missing(self.iam(action, &[(key, id)]).await)?;
                x.is_none_or(|x| xml_all(&x, "Key").iter().any(|k| k == res::TAG_KEY))
            }
            _ => false,
        })
    }

    async fn destroy_one(&mut self, r: &Resource) -> Result<()> {
        let n = self.names.clone();
        let id = r.id.as_str();
        match r.kind {
            Kind::IamUser => {
                if let Some(keys) =
                    or_missing(self.iam("ListAccessKeys", &[("UserName", id)]).await)?
                {
                    for k in xml_all(&keys, "AccessKeyId") {
                        self.iam("DeleteAccessKey", &[("UserName", id), ("AccessKeyId", &k)])
                            .await?;
                    }
                }
                or_missing(
                    self.iam(
                        "DeleteUserPolicy",
                        &[("UserName", id), ("PolicyName", "update-lambda")],
                    )
                    .await,
                )?;
                or_missing(self.iam("DeleteUser", &[("UserName", id)]).await)?;
            }
            Kind::IotRule => {
                or_missing(
                    self.iot("DELETE", &format!("/rules/{id}"), &[], &[], None)
                        .await,
                )?;
            }
            Kind::SsmParameter => {
                or_missing(self.ssm("DeleteParameter", json!({ "Name": id })).await)?;
            }
            Kind::LambdaFunction => {
                or_missing(
                    self.lambda("DELETE", &format!("{LAMBDA_API}/{id}"), &[], None)
                        .await,
                )?;
            }
            Kind::IotCertificate => {
                self.retire_certificate(id).await?;
                self.iot_delete(&format!("/certificates/{id}")).await?;
                if self.st.certificate_id.as_deref() == Some(id) {
                    self.st.certificate_id = None;
                    self.st.certificate_arn = None;
                }
            }
            Kind::IotThing => {
                // detach the certificates this setup created, then delete (retrying while IoT
                // still sees the principals); foreign principals make the delete fail visibly
                let list = or_missing(
                    self.iot("GET", &format!("/things/{id}/principals"), &[], &[], None)
                        .await,
                )?;
                let ours: Vec<String> = self
                    .st
                    .resources
                    .iter()
                    .filter(|r| r.kind == Kind::IotCertificate)
                    .map(|r| n.cert_arn(&r.id))
                    .collect();
                for a in list
                    .iter()
                    .flat_map(|v| v["principals"].as_array().into_iter().flatten())
                    .filter_map(Value::as_str)
                    .filter(|a| ours.iter().any(|o| o == a))
                {
                    or_missing(
                        self.iot(
                            "DELETE",
                            &format!("/things/{id}/principals"),
                            &[],
                            &[("x-amzn-principal", a)],
                            None,
                        )
                        .await,
                    )?;
                }
                self.iot_delete(&format!("/things/{id}")).await?;
            }
            Kind::IotPolicy => {
                self.iot_delete(&format!("/policies/{id}")).await?;
            }
            Kind::IamRole => {
                let policy_name = if id == n.rules_role() { "rules" } else { "ahb" };
                or_missing(
                    self.iam(
                        "DeleteRolePolicy",
                        &[("RoleName", id), ("PolicyName", policy_name)],
                    )
                    .await,
                )?;
                or_missing(self.iam("DeleteRole", &[("RoleName", id)]).await)?;
            }
            Kind::LogGroup => {
                or_missing(
                    self.logs("DeleteLogGroup", json!({ "logGroupName": id }))
                        .await,
                )?;
            }
            Kind::DynamoTable => {
                or_missing(self.ddb("DeleteTable", json!({ "TableName": id })).await)?;
            }
        }
        Ok(())
    }

    /// DELETE on IoT; detaching is eventually consistent, so conflicts are retried for ~60 s.
    async fn iot_delete(&self, path: &str) -> Result<()> {
        let mut tries = 0;
        loop {
            match or_missing(self.iot("DELETE", path, &[], &[], None).await) {
                Err(e)
                    if matches!(
                        e.code.as_str(),
                        "DeleteConflictException" | "InvalidRequestException"
                    ) && tries < 15 =>
                {
                    tries += 1;
                    self.c.sleep(Duration::from_secs(4)).await;
                }
                r => return r.map(|_| ()).map_err(Into::into),
            }
        }
    }
}

fn not_found() -> AwsError {
    AwsError {
        status: 404,
        code: "ResourceNotFoundException".into(),
        message: String::new(),
    }
}

/// Reads the updater key written by `apply` (`<state stem>.updater.key` next to the state file)
/// and checks that it is the key the state knows.
pub fn read_updater_key(state_path: &Path) -> Result<Credentials> {
    let path = State::updater_key_path(state_path);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let v: Value =
        serde_json::from_str(&text).with_context(|| format!("{} is not valid", path.display()))?;
    let (Some(id), Some(secret)) = (v["access_key_id"].as_str(), v["secret_access_key"].as_str())
    else {
        bail!("{} lacks the key fields", path.display());
    };
    let st = State::load(state_path)?.ok_or_else(|| anyhow!("no state file"))?;
    if st.updater_access_key_id.as_deref() != Some(id) {
        bail!(
            "{} does not match the state (run apply to issue a new key)",
            path.display()
        );
    }
    Ok(Credentials::new(id, secret, None))
}

/// Does the PEM certificate carry the public key of the PEM certificate request?
fn same_public_key(csr_pem: &str, cert_pem: &str) -> bool {
    fn der(pem: &str) -> Option<Vec<u8>> {
        Some(
            x509_parser::pem::parse_x509_pem(pem.as_bytes())
                .ok()?
                .1
                .contents,
        )
    }
    let (Some(c), Some(k)) = (der(csr_pem), der(cert_pem)) else {
        return false;
    };
    let (Ok((_, csr)), Ok((_, cert))) = (
        X509CertificationRequest::from_der(&c),
        X509Certificate::from_der(&k),
    ) else {
        return false;
    };
    csr.certification_request_info.subject_pki.raw == cert.public_key().raw
}

/// True if every field of `want` is present in `have` with the same value (objects compared
/// recursively, other values exactly). Used to skip no-op Lambda configuration updates.
fn json_subset(want: &Value, have: &Value) -> bool {
    match (want, have) {
        (Value::Object(w), Value::Object(h)) => w
            .iter()
            // environment variables must match exactly, so a removed variable is noticed
            .all(|(k, v)| {
                h.get(k).is_some_and(|hv| {
                    if k == "Variables" {
                        v == hv
                    } else {
                        json_subset(v, hv)
                    }
                })
            }),
        _ => want == have,
    }
}

#[cfg(test)]
mod subset_tests {
    use super::json_subset;
    use serde_json::json;

    #[test]
    fn subset_ignores_extra_fields_and_detects_changes() {
        let have =
            json!({"Timeout": 5, "Environment": {"Variables": {"A": "1"}}, "Version": "$LATEST"});
        assert!(json_subset(
            &json!({"Timeout": 5, "Environment": {"Variables": {"A": "1"}}}),
            &have
        ));
        assert!(!json_subset(&json!({"Timeout": 6}), &have));
        assert!(!json_subset(
            &json!({"Environment": {"Variables": {"A": "2"}}}),
            &have
        ));
        assert!(!json_subset(&json!({"Missing": 1}), &have));
        let more = json!({"Environment": {"Variables": {"A": "1", "B": "2"}}});
        assert!(!json_subset(
            &json!({"Environment": {"Variables": {"A": "1"}}}),
            &more
        ));
    }
}
