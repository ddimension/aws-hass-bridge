//! Tests with a fake AWS behind the transport trait: no network.

use super::client::{Client, HttpRequest, HttpResponse, Transport, xml_text};
use super::provision::{ApplyParams, SecretParams, Setup, UpdateOutcome, read_updater_key};
use super::state::{Kind, Origin, State};
use super::{Credentials, Secret};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const FIXED_TIME: u64 = 1_440_938_160; // 20150830T123600Z

#[derive(Clone, Debug)]
struct Entry {
    url: String,
    op: String,
    auth: String,
    body: String,
}

#[derive(Default)]
struct Inner {
    set: HashSet<String>,
    vals: HashMap<String, String>,
    log: Vec<Entry>,
    versions: u32,
    /// first N Lambda creations fail like a not yet propagated role
    fail_assume: u32,
    /// first N certificate deletions fail with a conflict
    fail_delete: u32,
    /// first N function creations answer with a transient conflict
    conflict_once: u32,
    /// reading the function policy fails with an access error
    fail_policy_get: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Fake(Arc<Mutex<Inner>>);

impl Fake {
    pub(crate) fn fail_policy_read(&self) {
        self.0.lock().unwrap().fail_policy_get = true;
    }
}

impl Transport for Fake {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, String> {
        Ok(self.handle(req))
    }
    fn now_secs(&self) -> u64 {
        FIXED_TIME
    }
    async fn sleep(&self, _d: Duration) {}
}

fn ok(v: Value) -> HttpResponse {
    HttpResponse {
        status: 200,
        headers: vec![],
        body: v.to_string().into_bytes(),
    }
}
fn err(status: u16, code: &str, msg: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![("x-amzn-errortype".into(), code.into())],
        body: json!({ "message": msg }).to_string().into_bytes(),
    }
}
fn xml_ok(inner: &str) -> HttpResponse {
    HttpResponse {
        status: 200,
        headers: vec![],
        body: format!("<R>{inner}</R>").into_bytes(),
    }
}
fn xml_err(status: u16, code: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![],
        body: format!(
            "<ErrorResponse><Error><Code>{code}</Code><Message>m</Message></Error></ErrorResponse>"
        )
        .into_bytes(),
    }
}

fn form_get(body: &str, key: &str) -> String {
    body.split('&')
        .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
        .unwrap_or("")
        .to_string()
}

impl Fake {
    pub(crate) fn for_env(e: &Env) -> Fake {
        let f = Fake::default();
        f.0.lock().unwrap().vals.insert("pem".into(), e.pem.clone());
        f
    }

    /// Seeds a SecureString parameter (tests of the skill step).
    pub(crate) fn put_param(&self, name: &str, value: &str) {
        let mut i = self.0.lock().unwrap();
        i.set.insert(format!("ssm:{name}"));
        i.vals.insert(format!("ssm:{name}"), "SecureString".into());
        i.vals.insert(format!("ssmval:{name}"), value.into());
    }
    pub(crate) fn param(&self, name: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .vals
            .get(&format!("ssmval:{name}"))
            .cloned()
    }
    pub(crate) fn lambda_permissions(&self) -> usize {
        self.log()
            .iter()
            .filter(|x| x.op == "POST-function-policy" && x.body.contains("\"AlexaSmartHome\""))
            .count()
    }

    /// Whether a Lambda permission with this statement id currently exists.
    pub(crate) fn has_permission(&self, sid: &str) -> bool {
        self.0.lock().unwrap().set.contains(&format!("perm:{sid}"))
    }

    /// How often a permission with this statement id was added.
    pub(crate) fn permission_adds(&self, sid: &str) -> usize {
        let needle = format!("\"{sid}\"");
        self.log()
            .iter()
            .filter(|x| x.op == "POST-function-policy" && x.body.contains(&needle))
            .count()
    }

    fn log(&self) -> Vec<Entry> {
        self.0.lock().unwrap().log.clone()
    }
    fn ops(&self) -> Vec<String> {
        self.log().into_iter().map(|e| e.op).collect()
    }
    fn count(&self, op: &str) -> usize {
        self.ops().iter().filter(|o| o.as_str() == op).count()
    }
    fn forget(&self, key: &str) {
        self.0.lock().unwrap().set.remove(key);
    }

    /// Create-like call: error `code` if the key exists.
    fn create(
        i: &mut Inner,
        key: String,
        exists: HttpResponse,
        ok_resp: HttpResponse,
    ) -> HttpResponse {
        if i.set.insert(key) { ok_resp } else { exists }
    }

    fn delete(i: &mut Inner, key: &str, missing: HttpResponse) -> HttpResponse {
        if i.set.remove(key) {
            ok(json!({}))
        } else {
            missing
        }
    }

    fn get(i: &Inner, key: &str, body: Value, missing: HttpResponse) -> HttpResponse {
        if i.set.contains(key) {
            ok(body)
        } else {
            missing
        }
    }

    fn handle(&self, req: HttpRequest) -> HttpResponse {
        let header = |k: &str| {
            req.headers
                .iter()
                .find(|(h, _)| h == k)
                .map(|(_, v)| v.clone())
        };
        let body = String::from_utf8_lossy(&req.body).into_owned();
        let url = req
            .url
            .strip_prefix("https://")
            .unwrap_or(&req.url)
            .to_string();
        let (host, rest) = url.split_once('/').unwrap_or((&url, ""));
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        let path = format!("/{path}");
        let j: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let nf = || err(404, "ResourceNotFoundException", "nf");
        let rnf = || err(400, "ResourceNotFoundException", "nf");
        let exists = |c: &str| err(409, c, "already exists");
        let mut i = self.0.lock().unwrap();
        let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
        let op;
        let resp = if let Some(t) = header("x-amz-target") {
            op = t.split('.').next_back().unwrap().to_string();
            let name = j["TableName"]
                .as_str()
                .or(j["logGroupName"].as_str())
                .or(j["Name"].as_str())
                .unwrap_or("")
                .to_string();
            match op.as_str() {
                "CreateTable" => Self::create(
                    &mut i,
                    format!("table:{name}"),
                    err(400, "ResourceInUseException", "x"),
                    ok(json!({})),
                ),
                "DescribeTable" => Self::get(
                    &i,
                    &format!("table:{name}"),
                    json!({"Table": {"TableStatus": "ACTIVE"}}),
                    rnf(),
                ),
                "DescribeTimeToLive" => {
                    let s = if i.set.contains("ttl") {
                        "ENABLED"
                    } else {
                        "DISABLED"
                    };
                    ok(json!({"TimeToLiveDescription": {"TimeToLiveStatus": s}}))
                }
                "UpdateTimeToLive" => {
                    i.set.insert("ttl".into());
                    ok(json!({}))
                }
                "DeleteTable" => Self::delete(&mut i, &format!("table:{name}"), rnf()),
                "CreateLogGroup" => Self::create(
                    &mut i,
                    format!("log:{name}"),
                    err(400, "ResourceAlreadyExistsException", "x"),
                    ok(json!({})),
                ),
                "PutRetentionPolicy" => ok(json!({})),
                "DescribeLogGroups" => {
                    let g: Vec<Value> = i
                        .set
                        .iter()
                        .filter_map(|k| k.strip_prefix("log:"))
                        .map(|n| json!({"logGroupName": n}))
                        .collect();
                    ok(json!({ "logGroups": g }))
                }
                "DeleteLogGroup" => Self::delete(&mut i, &format!("log:{name}"), rnf()),
                "PutParameter" => {
                    let key = format!("ssm:{name}");
                    if j["Overwrite"] == json!(false) && i.set.contains(&key) {
                        err(400, "ParameterAlreadyExists", "x")
                    } else {
                        i.set.insert(key.clone());
                        i.vals
                            .insert(key, j["Type"].as_str().unwrap_or("").to_string());
                        i.vals.insert(
                            format!("ssmval:{name}"),
                            j["Value"].as_str().unwrap_or("").to_string(),
                        );
                        ok(json!({"Version": 1}))
                    }
                }
                "GetParameter" => {
                    let v = i.vals.get(&format!("ssmval:{name}")).cloned();
                    Self::get(
                        &i,
                        &format!("ssm:{name}"),
                        json!({"Parameter": {"Value": v.unwrap_or_default()}}),
                        err(400, "ParameterNotFound", "x"),
                    )
                }
                "DeleteParameter" => Self::delete(
                    &mut i,
                    &format!("ssm:{name}"),
                    err(400, "ParameterNotFound", "x"),
                ),
                other => panic!("unexpected target {other}"),
            }
        } else if host.starts_with("iam.") || host.starts_with("sts.") {
            op = form_get(&body, "Action");
            let role = form_get(&body, "RoleName");
            let user = form_get(&body, "UserName");
            let nse = || xml_err(404, "NoSuchEntity");
            match op.as_str() {
                "GetCallerIdentity" => {
                    let a = i
                        .vals
                        .get("account")
                        .cloned()
                        .unwrap_or("123456789012".into());
                    xml_ok(&format!("<Account>{a}</Account>"))
                }
                "CreateRole" => {
                    if !form_get(&body, "Tags.member.1.Key").is_empty() {
                        i.set.insert(format!("tagged:role:{role}"));
                    }
                    Self::create(
                        &mut i,
                        format!("role:{role}"),
                        xml_err(409, "EntityAlreadyExists"),
                        xml_ok(""),
                    )
                }
                "GetRole" => {
                    if i.set.contains(&format!("role:{role}")) {
                        xml_ok(if i.set.contains(&format!("tagged:role:{role}")) {
                            "<Key>ahb%3Amanaged-by</Key>"
                        } else {
                            ""
                        })
                    } else {
                        nse()
                    }
                }
                "PutRolePolicy" | "PutUserPolicy" => xml_ok(""),
                "DeleteRolePolicy" | "DeleteUserPolicy" => xml_ok(""),
                "DeleteRole" => {
                    if i.set.remove(&format!("role:{role}")) {
                        xml_ok("")
                    } else {
                        nse()
                    }
                }
                "CreateUser" => Self::create(
                    &mut i,
                    format!("user:{user}"),
                    xml_err(409, "EntityAlreadyExists"),
                    xml_ok(""),
                ),
                "GetUser" => {
                    if i.set.contains(&format!("user:{user}")) {
                        xml_ok("")
                    } else {
                        nse()
                    }
                }
                "DeleteUser" => {
                    if i.set.remove(&format!("user:{user}")) {
                        xml_ok("")
                    } else {
                        nse()
                    }
                }
                "ListAccessKeys" => {
                    let k = i
                        .vals
                        .get(&format!("key:{user}"))
                        .cloned()
                        .unwrap_or_default();
                    xml_ok(&if k.is_empty() {
                        String::new()
                    } else {
                        format!("<AccessKeyId>{k}</AccessKeyId>")
                    })
                }
                "CreateAccessKey" => {
                    i.vals.insert(format!("key:{user}"), "AKIAFAKEKEY".into());
                    xml_ok(
                        "<AccessKeyId>AKIAFAKEKEY</AccessKeyId><SecretAccessKey>fake/secret+key</SecretAccessKey>",
                    )
                }
                "DeleteAccessKey" => {
                    i.vals.remove(&format!("key:{user}"));
                    xml_ok("")
                }
                other => panic!("unexpected IAM action {other}"),
            }
        } else {
            let method = req.method;
            let last = segs.last().copied().unwrap_or("");
            op = match (method, segs.as_slice()) {
                ("GET", ["endpoint"]) => "DescribeEndpoint".into(),
                (m, ["policies", _, "version", ..]) => format!("{m}-policy-version"),
                (m, ["policies", _]) => format!("{m}-iot-policy"),
                (m, ["things", _, "principals"]) => format!("{m}-thing-principals"),
                (m, ["things", _]) => format!("{m}-iot-thing"),
                ("GET", ["certificates"]) => "GET-certificate-list".into(),
                (m, ["certificates", ..]) => format!("{m}-certificate"),
                (m, ["target-policies", _]) => format!("{m}-target-policy"),
                (m, ["rules", _]) => format!("{m}-rule"),
                (m, ["2015-03-31", "functions"]) => format!("{m}-function-create"),
                (m, ["2015-03-31", "functions", _, tail @ ..]) => {
                    format!("{m}-function-{}", tail.first().copied().unwrap_or("self"))
                }
                _ => panic!("unexpected request {method} {path}"),
            };
            let fname = segs.get(2).copied().unwrap_or("");
            match op.as_str() {
                "DescribeEndpoint" => {
                    ok(json!({"endpointAddress": "fake-ats.iot.eu-west-1.amazonaws.com"}))
                }
                "POST-iot-policy" => {
                    let doc = j["policyDocument"].as_str().unwrap_or("").to_string();
                    let r = Self::create(
                        &mut i,
                        format!("ipol:{last}"),
                        exists("ResourceAlreadyExistsException"),
                        ok(json!({})),
                    );
                    if r.status == 200 {
                        i.vals.insert(format!("pdoc:{last}"), doc);
                    }
                    r
                }
                "GET-iot-policy" => {
                    let doc = i
                        .vals
                        .get(&format!("pdoc:{last}"))
                        .cloned()
                        .unwrap_or_default();
                    Self::get(
                        &i,
                        &format!("ipol:{last}"),
                        json!({"policyDocument": doc}),
                        nf(),
                    )
                }
                "GET-policy-version" => ok(json!({"policyVersions": [
                    {"versionId": "1", "isDefaultVersion": true},
                    {"versionId": "2", "isDefaultVersion": false}]})),
                "DELETE-policy-version" => ok(json!({})),
                "POST-policy-version" => {
                    i.vals.insert(
                        format!("pdoc:{}", segs[1]),
                        j["policyDocument"].as_str().unwrap().into(),
                    );
                    ok(json!({}))
                }
                "DELETE-iot-policy" => Self::delete(&mut i, &format!("ipol:{last}"), nf()),
                "POST-iot-thing" => {
                    i.set.insert(format!("thing:{last}"));
                    ok(json!({}))
                }
                "GET-iot-thing" => Self::get(&i, &format!("thing:{last}"), json!({}), nf()),
                "DELETE-iot-thing" => Self::delete(&mut i, &format!("thing:{last}"), nf()),
                "GET-thing-principals" => {
                    let p: Vec<String> = i
                        .set
                        .iter()
                        .filter(|k| k.starts_with("principal:"))
                        .map(|k| k[10..].to_string())
                        .collect();
                    ok(json!({ "principals": p }))
                }
                "PUT-thing-principals" => {
                    i.set
                        .insert(format!("principal:{}", header("x-amzn-principal").unwrap()));
                    ok(json!({}))
                }
                "DELETE-thing-principals" => {
                    i.set.remove(&format!(
                        "principal:{}",
                        header("x-amzn-principal").unwrap()
                    ));
                    ok(json!({}))
                }
                "POST-certificate" => {
                    i.versions += 100; // certificate counter shares the field space only in tests
                    let id = format!("cert{}", i.versions);
                    i.set.insert(format!("cert:{id}"));
                    let pem = i.vals["pem"].clone();
                    i.vals.insert(format!("pem:{id}"), pem.clone());
                    ok(
                        json!({"certificateId": id, "certificateArn": format!("arn:aws:iot:eu-west-1:123456789012:cert/{id}"), "certificatePem": pem}),
                    )
                }
                "GET-certificate-list" => {
                    let c: Vec<Value> = i
                        .set
                        .iter()
                        .filter_map(|k| k.strip_prefix("cert:"))
                        .map(|id| json!({ "certificateId": id }))
                        .collect();
                    ok(json!({ "certificates": c }))
                }
                "GET-certificate" => Self::get(
                    &i,
                    &format!("cert:{last}"),
                    json!({"certificateDescription": {"certificateId": last, "certificateArn": format!("arn:aws:iot:eu-west-1:123456789012:cert/{last}"), "certificatePem": i.vals[&format!("pem:{last}")], "status": "ACTIVE"}}),
                    nf(),
                ),
                "PUT-certificate" => ok(json!({})),
                "DELETE-certificate" => {
                    if i.fail_delete > 0 {
                        i.fail_delete -= 1;
                        err(409, "DeleteConflictException", "still attached")
                    } else {
                        Self::delete(&mut i, &format!("cert:{last}"), nf())
                    }
                }
                "PUT-target-policy" => {
                    let k = format!("attach:{last}");
                    Self::create(
                        &mut i,
                        k,
                        exists("ResourceAlreadyExistsException"),
                        ok(json!({})),
                    )
                }
                "POST-target-policy" => Self::delete(&mut i, &format!("attach:{last}"), nf()),
                "POST-rule" => Self::create(
                    &mut i,
                    format!("rule:{last}"),
                    exists("ResourceAlreadyExistsException"),
                    ok(json!({})),
                ),
                "PATCH-rule" => ok(json!({})),
                "GET-rule" => Self::get(&i, &format!("rule:{last}"), json!({}), nf()),
                "DELETE-rule" => Self::delete(&mut i, &format!("rule:{last}"), nf()),
                "POST-function-create" => {
                    if i.conflict_once > 0 {
                        i.conflict_once -= 1;
                        err(
                            409,
                            "ResourceConflictException",
                            "The operation cannot be performed at this time. An update is in progress",
                        )
                    } else if i.fail_assume > 0 {
                        i.fail_assume -= 1;
                        err(
                            400,
                            "InvalidParameterValueException",
                            "The role defined for the function cannot be assumed by Lambda.",
                        )
                    } else {
                        let name = j["FunctionName"].as_str().unwrap().to_string();
                        let zip = B64.decode(j["Code"]["ZipFile"].as_str().unwrap()).unwrap();
                        if !i.set.contains(&format!("fn:{name}")) {
                            i.vals
                                .insert(format!("sha:{name}"), B64.encode(Sha256::digest(zip)));
                            i.vals
                                .insert(format!("ftags:{name}"), j["Tags"].to_string());
                        }
                        Self::create(
                            &mut i,
                            format!("fn:{name}"),
                            exists("ResourceConflictException"),
                            ok(json!({})),
                        )
                    }
                }
                _ if op.contains("function-") => {
                    let key = format!("fn:{fname}");
                    if !i.set.contains(&key) {
                        nf()
                    } else {
                        match op.as_str() {
                            "GET-function-self" => {
                                let sha = i.vals.get(&format!("sha:{fname}")).cloned().unwrap();
                                ok(
                                    json!({"Configuration": {"State": "Active", "LastUpdateStatus": "Successful", "CodeSha256": sha, "Architectures": ["arm64"]},
                                         "Tags": serde_json::from_str::<Value>(&i.vals[&format!("ftags:{fname}")]).unwrap()}),
                                )
                            }
                            "DELETE-function-self" => {
                                i.set.remove(&key);
                                ok(json!({}))
                            }
                            "PUT-function-code" => {
                                let zip = B64.decode(j["ZipFile"].as_str().unwrap()).unwrap();
                                i.vals.insert(
                                    format!("sha:{fname}"),
                                    B64.encode(Sha256::digest(zip)),
                                );
                                ok(json!({}))
                            }
                            "PUT-function-configuration" => ok(json!({})),
                            "POST-function-versions" => {
                                let sha = i.vals.get(&format!("sha:{fname}")).cloned().unwrap();
                                assert_eq!(j["CodeSha256"], json!(sha));
                                if i.vals.get("published") != Some(&sha) {
                                    i.vals.insert("published".into(), sha);
                                    let next: u32 =
                                        i.vals.get("ver").map_or(0, |v| v.parse().unwrap()) + 1;
                                    i.vals.insert("ver".into(), next.to_string());
                                }
                                ok(json!({"Version": i.vals["ver"]}))
                            }
                            "POST-function-aliases" => Self::create(
                                &mut i,
                                "alias".into(),
                                exists("ResourceConflictException"),
                                ok(json!({})),
                            ),
                            "PUT-function-aliases" => ok(json!({})),
                            "GET-function-aliases" => Self::get(&i, "alias", json!({}), nf()),
                            "POST-function-policy" => {
                                let sid = j["StatementId"].as_str().unwrap();
                                i.vals.insert(
                                    format!("tok:{sid}"),
                                    j["EventSourceToken"].as_str().unwrap_or("").into(),
                                );
                                Self::create(
                                    &mut i,
                                    format!("perm:{sid}"),
                                    exists("ResourceConflictException"),
                                    ok(json!({})),
                                )
                            }
                            "DELETE-function-policy" => {
                                Self::delete(&mut i, &format!("perm:{}", segs[4]), nf())
                            }
                            "GET-function-policy" if i.fail_policy_get => {
                                err(403, "AccessDeniedException", "no lambda:GetPolicy")
                            }
                            "GET-function-policy"
                                if !i.set.iter().any(|k| k.starts_with("perm:")) =>
                            {
                                nf()
                            }
                            "GET-function-policy" => {
                                let sids: Vec<String> = i
                                    .set
                                    .iter()
                                    .filter_map(|k| k.strip_prefix("perm:"))
                                    .map(|s| {
                                        let tok = i
                                            .vals
                                            .get(&format!("tok:{s}"))
                                            .cloned()
                                            .unwrap_or_default();
                                        format!("{{\"Sid\":\"{s}\",\"Token\":\"{tok}\"}}")
                                    })
                                    .collect();
                                ok(json!({"Policy": format!("[{}]", sids.join(","))}))
                            }
                            other => panic!("unexpected lambda op {other}"),
                        }
                    }
                }
                other => panic!("unexpected op {other}"),
            }
        };
        let _ = query;
        i.log.push(Entry {
            url: req.url.clone(),
            op,
            auth: header("authorization").unwrap_or_default(),
            body,
        });
        resp
    }
}

/// Fresh scratch directory under the cargo target dir.
pub(crate) fn test_dir(name: &str) -> PathBuf {
    let root = std::env::var_os("CARGO_TARGET_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"),
        PathBuf::from,
    );
    let dir = root.join("test-tmp").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub(crate) struct Env {
    pem: String,
    pub(crate) dir: PathBuf,
    pub(crate) state: PathBuf,
    cert: PathBuf,
    csr: PathBuf,
    zip: PathBuf,
}

/// A CSR and a certificate for one fresh key, as AWS IoT would issue.
fn key_material() -> (String, String) {
    use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
    let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let params = CertificateParams::new(Vec::<String>::new()).unwrap();
    let csr = params.serialize_request(&kp).unwrap().pem().unwrap();
    let cert = params.self_signed(&kp).unwrap().pem();
    (csr, cert)
}

pub(crate) fn env(name: &str) -> Env {
    let dir = test_dir(name);
    let (csr, pem) = key_material();
    std::fs::write(dir.join("csr.pem"), csr).unwrap();
    std::fs::write(dir.join("a.zip"), "zip-one").unwrap();
    Env {
        pem,
        state: dir.join("setup.json"),
        cert: dir.join("cert.pem"),
        csr: dir.join("csr.pem"),
        zip: dir.join("a.zip"),
        dir,
    }
}

pub(crate) fn client(f: &Fake) -> Client<Fake> {
    Client::new(
        f.clone(),
        Credentials::new(
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            None,
        ),
        "eu-west-1",
    )
}

fn params(e: &Env) -> ApplyParams {
    let mut p = ApplyParams::new(e.csr.clone(), e.cert.clone(), e.zip.clone());
    p.lwa_client_id = Some("amzn1.application-oa2-client.x".into());
    p
}

pub(crate) async fn applied(f: &Fake, e: &Env) -> Setup<Fake> {
    let mut s = Setup::open(client(f), "test-home", &e.state).await.unwrap();
    s.apply(&params(e)).await.unwrap();
    s
}

#[tokio::test]
async fn signed_request_snapshot() {
    let f = Fake::default();
    let c = client(&f);
    c.json(
        "ssm",
        "1.1",
        "AmazonSSM.GetParameter",
        &json!({"Name": "/x"}),
    )
    .await
    .ok();
    let e = &f.log()[0];
    assert_eq!(e.url, "https://ssm.eu-west-1.amazonaws.com/");
    assert_eq!(
        e.auth,
        "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/eu-west-1/ssm/aws4_request, \
         SignedHeaders=content-type;host;x-amz-date;x-amz-target, \
         Signature=cac0e833fd081b1f0f9083d0120221dc36a34f44916cf159dc8ba8d703a114dd"
    );
}

#[tokio::test]
async fn apply_is_idempotent_and_writes_files() {
    let e = env("aws-apply");
    let f = Fake::for_env(&e);
    applied(&f, &e).await;
    assert_eq!(std::fs::read_to_string(&e.cert).unwrap(), e.pem);
    let key = Fake::updater_key(&e);
    assert_eq!(
        std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&e.state).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // no secret in the state file
    assert!(
        !std::fs::read_to_string(&e.state)
            .unwrap()
            .contains("fake/secret")
    );
    let before = State::load(&e.state).unwrap().unwrap().resources;
    // 1 table, 2 log groups, 2 roles, policy, thing, cert, function, 2 ssm parameters, 4 rules, user
    assert_eq!(before.len(), 16);
    assert_eq!(
        read_updater_key(&e.state).unwrap().access_key_id,
        "AKIAFAKEKEY"
    );

    let n = f.count("CreateAccessKey");
    applied(&f, &e).await;
    assert_eq!(
        f.count("CreateAccessKey"),
        n,
        "second run keeps the updater key"
    );
    assert_eq!(f.count("POST-certificate"), 1);
    assert_eq!(State::load(&e.state).unwrap().unwrap().resources, before);
    // existing rules are replaced, not duplicated
    assert_eq!(f.count("PATCH-rule"), 4);
}

#[tokio::test]
async fn existing_resources_without_state_are_refused_unless_adopted() {
    let e = env("aws-adopt");
    let f = Fake::for_env(&e);
    applied(&f, &e).await;
    std::fs::remove_file(&e.state).unwrap();
    std::fs::remove_file(&e.cert).unwrap();
    std::fs::remove_file(Fake::updater_key(&e)).unwrap();
    let mut s = Setup::open(client(&f), "test-home", &e.state)
        .await
        .unwrap();
    let err = s.apply(&params(&e)).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("not created by this setup"),
        "{err:#}"
    );
    assert!(
        State::load(&e.state)
            .unwrap()
            .is_none_or(|s| s.resources.is_empty())
    );
    // nothing was changed by the refused run
    assert_eq!(f.count("PutRolePolicy"), 2);

    let mut p = params(&e);
    p.adopt = true;
    s.apply(&p).await.unwrap();
    assert_eq!(
        f.count("POST-certificate"),
        1,
        "certificate found through the thing's principals"
    );
    assert_eq!(std::fs::read_to_string(&e.cert).unwrap(), e.pem);
    assert_eq!(f.count("CreateAccessKey"), 2);
    assert_eq!(
        f.count("DeleteAccessKey"),
        0,
        "an adopted user keeps its other keys"
    );
    let st = State::load(&e.state).unwrap().unwrap();
    assert_eq!(
        st.origin(Kind::DynamoTable, "ahb-test-home"),
        Some(Origin::Adopted)
    );
    // destroy leaves adopted resources alone; the certificate carries our key and goes
    let before = f.log().len();
    s.destroy(false).await.unwrap();
    let ops: Vec<String> = f.log()[before..].iter().map(|x| x.op.clone()).collect();
    assert!(ops.contains(&"DELETE-certificate".to_string()));
    assert!(!ops.contains(&"DeleteTable".to_string()));
    assert!(!ops.contains(&"DELETE-function-self".to_string()));
}

#[tokio::test]
async fn foreign_function_is_refused() {
    let e = env("aws-foreign-fn");
    let f = Fake::for_env(&e);
    {
        let mut i = f.0.lock().unwrap();
        i.set.insert("fn:ahb-test-home".into());
        i.vals.insert("sha:ahb-test-home".into(), "x".into());
    }
    let mut s = Setup::open(client(&f), "test-home", &e.state)
        .await
        .unwrap();
    let err = s.apply(&params(&e)).await.unwrap_err();
    assert!(format!("{err:#}").contains("OpenTofu"), "{err:#}");
    assert!(
        f.ops()
            .iter()
            .all(|o| o != "PUT-function-code" && o != "PUT-function-configuration")
    );
    assert!(f.ops().iter().all(|o| o != "PutParameter"));
}

#[tokio::test]
async fn certificate_with_another_key_is_replaced() {
    let e = env("aws-newkey");
    let f = Fake::for_env(&e);
    applied(&f, &e).await;
    let (csr, pem) = key_material();
    std::fs::write(&e.csr, csr).unwrap();
    f.0.lock().unwrap().vals.insert("pem".into(), pem.clone());
    applied(&f, &e).await;
    assert_eq!(f.count("POST-certificate"), 2);
    assert_eq!(std::fs::read_to_string(&e.cert).unwrap(), pem);
    // the old one was detached and deactivated
    assert!(
        f.log()
            .iter()
            .any(|x| x.op == "PUT-certificate" && x.url.contains("cert100"))
    );
    assert_eq!(
        State::load(&e.state)
            .unwrap()
            .unwrap()
            .certificate_id
            .as_deref(),
        Some("cert200")
    );
}

#[tokio::test]
async fn transient_lambda_conflict_is_retried_not_adopted() {
    let e = env("aws-conflict");
    let f = Fake::for_env(&e);
    f.0.lock().unwrap().conflict_once = 2;
    applied(&f, &e).await;
    assert_eq!(f.count("POST-function-create"), 3);
}

#[tokio::test]
async fn delete_conflicts_are_retried() {
    let e = env("aws-delconflict");
    let f = Fake::for_env(&e);
    let mut s = applied(&f, &e).await;
    f.0.lock().unwrap().fail_delete = 3;
    s.destroy(false).await.unwrap();
    assert_eq!(f.count("DELETE-certificate"), 4);
}

#[tokio::test]
async fn other_account_is_refused() {
    let e = env("aws-account");
    let f = Fake::for_env(&e);
    applied(&f, &e).await;
    f.0.lock()
        .unwrap()
        .vals
        .insert("account".into(), "999999999999".into());
    assert!(Setup::from_state(client(&f), &e.state).await.is_err());
}

#[tokio::test]
async fn changed_iot_policy_gets_a_new_version() {
    let e = env("aws-policyver");
    let f = Fake::for_env(&e);
    applied(&f, &e).await;
    assert_eq!(f.count("POST-policy-version"), 0);
    f.0.lock()
        .unwrap()
        .vals
        .insert("pdoc:ahb-test-home".into(), "{}".into());
    applied(&f, &e).await;
    assert_eq!(f.count("POST-policy-version"), 1);
    assert_eq!(f.count("DELETE-policy-version"), 1);
}

#[tokio::test]
async fn updater_key_that_does_not_match_the_state_is_rotated() {
    let e = env("aws-keyrotate");
    let f = Fake::for_env(&e);
    applied(&f, &e).await;
    std::fs::write(
        Fake::updater_key(&e),
        r#"{"access_key_id":"AKIAOTHER","secret_access_key":"x"}"#,
    )
    .unwrap();
    assert!(read_updater_key(&e.state).is_err());
    applied(&f, &e).await;
    assert_eq!(f.count("CreateAccessKey"), 2);
    assert!(read_updater_key(&e.state).is_ok());
    assert!(
        Fake::updater_key(&e)
            .to_string_lossy()
            .ends_with("setup.updater.key")
    );
}

#[tokio::test]
async fn request_shapes() {
    let e = env("aws-shapes");
    let f = Fake::for_env(&e);
    applied(&f, &e).await;
    let log = f.log();
    let by = |op: &str| log.iter().find(|x| x.op == op).unwrap().clone();
    // IAM is global and signed for us-east-1; STS is regional
    assert!(
        by("CreateRole")
            .url
            .starts_with("https://iam.amazonaws.com/")
    );
    assert!(
        by("CreateRole")
            .auth
            .contains("/us-east-1/iam/aws4_request")
    );
    assert!(
        by("GetCallerIdentity")
            .url
            .starts_with("https://sts.eu-west-1.amazonaws.com/")
    );
    assert!(by("CreateRole").body.starts_with("Action=CreateRole&Version=2010-05-08&RoleName=ahb-test-home-iot-rules&AssumeRolePolicyDocument=%7B"));
    // IoT control plane signs as execute-api; query values are encoded
    let ep = by("DescribeEndpoint");
    assert_eq!(
        ep.url,
        "https://iot.eu-west-1.amazonaws.com/endpoint?endpointType=iot%3AData-ATS"
    );
    assert!(ep.auth.contains("/eu-west-1/iot/aws4_request"));
    assert!(
        by("POST-certificate")
            .url
            .ends_with("/certificates?setAsActive=true")
    );
    // Lambda
    let create: Value = serde_json::from_str(&by("POST-function-create").body).unwrap();
    assert_eq!(create["Architectures"], json!(["arm64"]));
    assert_eq!(create["Runtime"], "provided.al2023");
    assert_eq!(
        create["Environment"]["Variables"]["IOT_DATA_ENDPOINT"],
        "fake-ats.iot.eu-west-1.amazonaws.com"
    );
    assert_eq!(
        create["Environment"]["Variables"]["EVENT_GATEWAY_URL"],
        "https://api.eu.amazonalexa.com/v3/events"
    );
    assert_eq!(
        create["Role"],
        "arn:aws:iam::123456789012:role/ahb-test-home-lambda"
    );
    assert!(
        by("POST-function-policy")
            .url
            .ends_with("/policy?Qualifier=live")
    );
    // topic rule: the body is the rule payload itself
    let rule: Value = serde_json::from_str(&by("POST-rule").body).unwrap();
    assert_eq!(rule["awsIotSqlVersion"], "2016-03-23");
    assert!(rule["actions"][0].get("lambda").is_some());
    assert_eq!(
        by("POST-rule").url,
        "https://iot.eu-west-1.amazonaws.com/rules/ahb_test_home_disc"
    );
    // table
    let t: Value = serde_json::from_str(&by("CreateTable").body).unwrap();
    assert_eq!(t["ProvisionedThroughput"]["ReadCapacityUnits"], 25);
    assert_eq!(t["KeySchema"][0]["AttributeName"], "pk");
    // callers is never overwritten, the client id is
    let puts: Vec<Value> = log
        .iter()
        .filter(|x| x.op == "PutParameter")
        .map(|x| serde_json::from_str(&x.body).unwrap())
        .collect();
    assert_eq!(puts[0]["Name"], "/ahb/test-home/callers");
    assert_eq!(puts[0]["Overwrite"], false);
    assert_eq!(puts[1]["Overwrite"], true);
    // credentials never appear in a request body or URL
    for x in &log {
        assert!(!x.body.contains("wJalrXUt") && !x.url.contains("wJalrXUt"));
    }
}

#[tokio::test]
async fn role_propagation_is_retried() {
    let e = env("aws-retry");
    let f = Fake::for_env(&e);
    f.0.lock().unwrap().fail_assume = 3;
    applied(&f, &e).await;
    assert_eq!(f.count("POST-function-create"), 4);
}

#[tokio::test]
async fn skill_grant_and_secret_params() {
    let e = env("aws-skill");
    let f = Fake::for_env(&e);
    let mut s = applied(&f, &e).await;
    assert!(s.grant_skill("not-a-skill").await.is_err());
    s.grant_skill("amzn1.ask.skill.1234").await.unwrap();
    s.grant_skill("amzn1.ask.skill.5678").await.unwrap();
    s.grant_skill("amzn1.ask.skill.5678").await.unwrap(); // same token: nothing to do
    let alexa: Vec<_> = f
        .log()
        .into_iter()
        .filter(|x| x.op == "POST-function-policy" && x.body.contains("\"AlexaSmartHome\""))
        .collect();
    assert_eq!(alexa.len(), 2);
    assert!(
        alexa[1]
            .body
            .contains("\"EventSourceToken\":\"amzn1.ask.skill.5678\"")
    );
    assert!(alexa[1].body.contains("alexa-connectedhome.amazon.com"));
    assert_eq!(
        State::load(&e.state).unwrap().unwrap().skill_id.as_deref(),
        Some("amzn1.ask.skill.5678")
    );

    s.put_secret_params(&SecretParams {
        event_client_id: Some(Secret::new("cid")),
        event_client_secret: Some(Secret::new("csecret")),
        ..SecretParams::default()
    })
    .await
    .unwrap();
    let types =
        f.0.lock()
            .unwrap()
            .vals
            .get("ssm:/ahb/test-home/event_client_secret")
            .cloned();
    assert_eq!(types.as_deref(), Some("SecureString"));
    assert!(
        !std::fs::read_to_string(&e.state)
            .unwrap()
            .contains("csecret")
    );
    assert_eq!(format!("{:?}", Secret::new("csecret")), "Secret(***)");
}

#[tokio::test]
async fn update_lambda_with_updater_key() {
    let e = env("aws-update");
    let f = Fake::for_env(&e);
    applied(&f, &e).await;
    let key = read_updater_key(&e.state).unwrap();
    let mut u = Setup::from_state(Client::new(f.clone(), key, "eu-west-1"), &e.state)
        .await
        .unwrap();
    assert_eq!(
        u.update_lambda(&e.zip).await.unwrap(),
        UpdateOutcome::Unchanged
    );
    let n = f.count("PUT-function-code");
    std::fs::write(&e.zip, "zip-two").unwrap();
    let r = u.update_lambda(&e.zip).await.unwrap();
    assert_eq!(
        r,
        UpdateOutcome::Updated {
            version: "2".into()
        }
    );
    assert_eq!(f.count("PUT-function-code"), n + 1);
    assert!(f.log().iter().any(|x| x.op == "PUT-function-aliases" && x.body.contains("\"FunctionVersion\":\"2\"")));
    assert_eq!(
        u.update_lambda(&e.zip).await.unwrap(),
        UpdateOutcome::Unchanged
    );
    // the updater only uses the four allowed Lambda calls
    let allowed = [
        "GET-function-self",
        "PUT-function-code",
        "POST-function-versions",
        "PUT-function-aliases",
    ];
    assert!(
        f.ops()
            .iter()
            .rev()
            .take(6)
            .all(|o| allowed.contains(&o.as_str()))
    );
}

#[tokio::test]
async fn status_reports_missing_resources() {
    let e = env("aws-status");
    let f = Fake::for_env(&e);
    let s = applied(&f, &e).await;
    let lines = s.status().await;
    // only the skill step's parameters are still missing
    let open: Vec<_> = lines
        .iter()
        .filter(|l| l.problem.is_some())
        .map(|l| l.label.clone())
        .collect();
    assert_eq!(
        open,
        [
            "SSM parameter /ahb/test-home/event_client_id",
            "SSM parameter /ahb/test-home/event_client_secret"
        ]
    );
    assert!(
        !lines.iter().any(|l| l.label.contains("AlexaSmartHome")),
        "skill not granted yet"
    );
    f.forget("rule:ahb_test_home_hb");
    let lines = s.status().await;
    let bad: Vec<_> = lines.iter().filter(|l| l.problem.is_some()).collect();
    assert_eq!(bad.len(), 3);
    assert!(bad.iter().any(|b| b.label.contains("ahb_test_home_hb")));
}

#[tokio::test]
async fn destroy_removes_in_reverse_order() {
    let e = env("aws-destroy");
    let f = Fake::for_env(&e);
    let mut s = applied(&f, &e).await;
    let start = f.log().len();
    s.destroy(false).await.unwrap();
    let ops: Vec<String> = f.log()[start..].iter().map(|x| x.op.clone()).collect();
    let first = |op: &str| {
        ops.iter()
            .position(|o| o == op)
            .unwrap_or_else(|| panic!("{op} missing in {ops:?}"))
    };
    let order = [
        "DeleteUser",
        "DELETE-rule",
        "DeleteParameter",
        "DELETE-function-self",
        "DELETE-certificate",
        "DELETE-iot-thing",
        "DELETE-iot-policy",
        "DeleteRole",
        "DeleteLogGroup",
        "DeleteTable",
    ];
    for w in order.windows(2) {
        assert!(
            first(w[0]) < first(w[1]),
            "{} before {} in {ops:?}",
            w[0],
            w[1]
        );
    }
    assert!(!e.state.exists());
    assert!(!Fake::updater_key(&e).exists());
    // the certificate was detached and deactivated before deletion
    assert!(first("POST-target-policy") < first("DELETE-certificate"));
    assert!(first("DELETE-thing-principals") < first("DELETE-certificate"));
    // nothing left in the fake
    let left: Vec<String> = f.0.lock().unwrap().set.iter().cloned().collect();
    assert!(
        left.iter().all(|k| k.starts_with("perm:")
            || k.starts_with("tagged:")
            || k == "ttl"
            || k == "alias"),
        "{left:?}"
    );
}

#[tokio::test]
async fn state_of_another_account_or_name_is_refused() {
    let e = env("aws-mismatch");
    let f = Fake::for_env(&e);
    applied(&f, &e).await;
    assert!(Setup::open(client(&f), "other", &e.state).await.is_err());
    let _ = &e.dir;
}

#[test]
fn credentials_debug_is_redacted() {
    let c = Credentials::new("AKIDEXAMPLE", "topsecret", Some("sessiontoken"));
    let d = format!("{c:?}");
    assert!(!d.contains("topsecret") && !d.contains("sessiontoken"));
}

#[test]
fn xml_helpers() {
    let x = "<A><Code>NoSuch</Code><V>a&amp;b</V><V>c</V></A>";
    assert_eq!(xml_text(x, "Code").as_deref(), Some("NoSuch"));
    assert_eq!(xml_text(x, "V").as_deref(), Some("a&b"));
    assert!(xml_text(x, "Nope").is_none());
}

impl Fake {
    fn updater_key(e: &Env) -> PathBuf {
        State::updater_key_path(&e.state)
    }
}
