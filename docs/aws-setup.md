# AWS provisioning without OpenTofu (`aws-setup`)

`aws-hass-bridge aws-setup` creates the same AWS resources as the OpenTofu modules in `infra/`
(`modules/store`, `modules/iot`, `modules/lambda`), using hand-signed API calls (SigV4, no AWS SDK, no AWS CLI).
It is the engine of the add-on's setup wizard (roadmap v1.4, step 3) and works standalone.
OpenTofu stays the path for advanced users; resources created here are **not** in any tofu state.
Names are derived from `--name` (see below). **Ownership:** a resource is marked `pending` in the state before
its create call and `created` once the call succeeded. If a create call reports "already exists" and the state
has no entry, the resource is foreign (typically a tofu setup with the same name) and `apply` stops with a clear
message. `--adopt` takes such resources over and marks them `adopted`; `destroy` leaves adopted resources alone
unless `--include-adopted` is given. An existing Lambda function without matching state is always reported as a
probable tofu setup. Where the API supports tags (IAM roles/user, Lambda, DynamoDB, log groups, IoT policy and
rules) the resource gets `ahb:managed-by=aws-setup`; `destroy` removes a `pending` resource only if the tag is
there (checked for Lambda, roles and the user). The IoT thing and certificate cannot be tagged by this API; the
certificate is recognised by its public key.

Source: `crates/bridge/src/aws/` (`client`: signing and transport, `resources`: the tofu port,
`provision`: the steps, `state`, `policy`, `cli`). The signer is `crates/lambda/src/sigv4.rs`, included by
path (tested against AWS vectors), so no new crate besides `hmac` and `base64` was needed.

## Commands

Credentials come from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and optional `AWS_SESSION_TOKEN`; they are
held in memory only. Progress is printed per step, never a secret.

| Command | Credentials | What it does |
|---------|-------------|--------------|
| `aws-setup policy [--name N]` | none | prints the least-privilege IAM policy for the key that runs the setup. It is longer than 2048 characters, so it must be a **customer-managed** policy (an inline user policy is too small); a note on stderr says so |
| `aws-setup apply --state setup.json --name N --region R --csr csr.pem --cert-out cert.pem --lambda-zip lambda.zip [--lwa-client-id ID] [--auto-approve-linking] [--event-gateway-url URL] [--adopt]` | admin key | creates or completes everything, idempotent |
| `aws-setup grant-skill --state setup.json --skill-id amzn1.ask.skill...` | admin key | Alexa Smart Home invoke permission (replaces one with another skill id, skips if the same token is set) |
| `aws-setup update-lambda --state setup.json --lambda-zip lambda.zip` | updater key from `<state stem>.updater.key` | update code, wait, publish, move alias `live`; skips if the code is deployed |
| `aws-setup status --state setup.json` | admin key | read-only check; exit code 1 if something is missing. `event_client_id` and `event_client_secret` are reported as missing until `skill apply` ([skill-setup.md](skill-setup.md), part B) wrote them: **the Lambda cannot work before that** |
| `aws-setup destroy --state setup.json [--include-adopted]` | admin key | removes the resources this setup created, in reverse order |

`apply`, `grant-skill`, `status` and `destroy` first call `sts:GetCallerIdentity` and stop if the account differs from the state; so does `update-lambda` with the updater key.

Library entry points used by the SMAPI step (part B, [skill-setup.md](skill-setup.md)): `provision::Setup::{open, from_state, apply, grant_skill,
put_secret_params, get_param, skill_id, set_skill_id, lambda_alias_arn, update_lambda, status, destroy}`. `put_secret_params(&SecretParams { event_client_id,
event_client_secret, lwa_client_secret, smapi_refresh_token })` writes the SecureString parameters
`/ahb/<name>/<key>`; `skill login`, `skill import-token` and `skill apply` call it.

## What `apply` creates (name `N`, thing = `N`, `N_us` = `N` with `-` as `_`)

| Resource | Name | tofu source |
|----------|------|-------------|
| DynamoDB table (pk string, 25/25 RCU/WCU provisioned, TTL attribute `ttl`) | `ahb-N` | `store` |
| Log groups, retention 7 days | `/aws/lambda/ahb-N`, `/aws/iot/ahb-N-rule-errors` | `lambda`, `iot` |
| IAM role for the topic rules + inline policy `rules` | `ahb-N-iot-rules` | `iot` |
| IAM role for the Lambda + inline policy `ahb` | `ahb-N-lambda` | `lambda` |
| IoT policy (connect, subscribe/receive `ahb/N/req/*`, publish to the 4 rules); an existing policy with a different document gets a new default version | `ahb-N` | `iot` |
| IoT thing, certificate from the CSR (active), policy and thing attached | `N` | `iot` |
| Lambda `provided.al2023`, arm64, 128 MB, 7 s, same env vars, version + alias `live` | `ahb-N` | `lambda` |
| Lambda permissions for the rules `state` and `disc` (qualifier `live`) | `IotRule-state`, `IotRule-disc` | `lambda` |
| Topic rules `resp`, `hb` (DynamoDB v2) and `state`, `disc` (Lambda alias), same SQL, error action to CloudWatch | `ahb_N_us_<key>` | `iot` |
| SSM `/ahb/N/callers` (`{}`, never overwritten) and `/ahb/N/lwa_client_id` (if given) | | `lambda` |
| Updater IAM user, policy `update-lambda`, one access key | `ahb-N-updater` | wizard only |

Differences from tofu: `kms:Decrypt` of the Lambda role is allowed on any key in the account/region, but only via
SSM (tofu pins the key behind `alias/aws/ssm`, which exists only after the first SecureString was written);
IoT thing and certificate are not tagged; log-group ARNs in the role policies list the group and `group:*`; `callers` starts empty (accounts are assigned in HA, see `linking.md`), so the wizard
normally passes `--auto-approve-linking`; the event gateway is derived from the region
(eu-west-1 EU, us-east-1 NA, us-west-2 FE) unless overridden. `grant-skill` is a separate step because the
skill id exists only after the skill was created (`skill apply` calls it); nothing in SSM depends on it.

## State file and updater key

`setup.json` (mode 0600, written atomically after every recorded resource) holds region, account id, name,
IoT endpoint, certificate id/ARN, Lambda ARNs, skill id, updater user and access key **id**, the CodeSha256 of
the last deploy, and the list of created resources (kind + name). It contains no secret. A re-run reads it and
continues. A crash between a create call and its record leaves a `pending` entry that the next `apply` settles;
until then `destroy` removes it only if its tag proves it is ours.

The updater's secret key lives in `<state stem>.updater.key` (`setup.updater.key`) next to the state file (mode
0600, JSON with the key id and secret). The id must equal `updater_access_key_id` in the state; otherwise the file
is treated as missing and the next `apply` deletes the user's keys (only on a user this setup created) and issues a
new one. Both files end up in HA backups when stored in the
add-on config folder (accepted in the roadmap: the key can only update this one function).

The certificate is found again without state through the thing's principals; the private key never leaves the
machine (the CSR comes from `aws-hass-bridge keygen`).

## Security notes

* Bootstrap policy: actions per service, resources with the exact names of one setup (all `ahb-*` without
  `--name`, which is why `--name` is preferred: `ahb-a-*` would also reach setup `a-b`),
  `iam:PassRole` only for those roles and only to `lambda.amazonaws.com`/`iot.amazonaws.com`. Region and
  account are wildcards because the key is created before the wizard knows them. Delete the key (or the user)
  after the setup; teardown needs it again.
* The updater policy allows `lambda:UpdateFunctionCode`, `PublishVersion`, `UpdateAlias`, `GetFunction` on this
  function and its versions/aliases only. `update-lambda` therefore moves the alias with UpdateAlias and never
  creates it.
* Secrets (access keys, secret values) never appear in logs, errors, `Debug` output or the state file;
  request headers are not printed (`HttpRequest` has a redacted `Debug`).
* IAM changes propagate slowly: Lambda creation retries for up to about a minute while a new role "cannot be
  assumed", a policy call right after CreateRole/CreateUser retries on NoSuchEntity, and the updater key is retried
  for ~30 s after its creation. Throttling, 5xx and transient Lambda conflicts ("update in progress") are retried a
  few times; CreateCertificateFromCsr is not (it may have succeeded), a lost answer is resolved by looking for a
  certificate with the CSR's public key. Deleting IoT certificate/thing/policy retries conflicts for ~60 s.
* A certificate found on the thing is reused only if its public key equals the CSR's; otherwise it is detached,
  deactivated and a new one is created. A table that is still being deleted is waited for before it is created.
* The IoT control plane is signed with the name `iot` (botocore `signingName`).
* Error text of SecureString writes is reduced to the error code.

## Tests

`cargo test -p aws-hass-bridge aws` runs against a fake AWS behind the `Transport` trait (no network):
signing snapshot and AWS vectors, request shapes per API style, idempotent re-runs, adoption without state,
role propagation retry, skill grant, updater calls, status, teardown order. Nothing here talks to real AWS;
verify with a live run using a throwaway `--name` and `aws-setup destroy`.
