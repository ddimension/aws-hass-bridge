# Alexa skill setup without scripts (`skill`)

`aws-hass-bridge skill` creates and updates the Alexa Smart Home skill through the Skill Management API
(SMAPI). It is the Rust port of `infra/scripts/smapi.sh`, `smapi-create-skill.sh`, `lib.sh`, the manifest
template and the account-linking local of `infra/modules/skill`, and it is part B of the setup wizard
(part A: [aws-setup](aws-setup.md)). No `aws`, `curl`, `jq`, `python3`, browser on the host or OpenTofu is needed.

Source: `crates/bridge/src/skill/` (`lwa`: Login with Amazon, `smapi`: HTTP trait + client, `package`: the
skill package zip with the icons from `crates/bridge/assets/skill/`, `cli`).

## What you do once in the Amazon developer console

1. Create (or open) a **developer account** at developer.amazon.com with the Amazon account that owns the skill.
2. Under *Login with Amazon* create a **security profile** (name, description, privacy notice URL).
3. In the profile's *Web Settings* note the **Client ID** and **Client Secret**, and add an **Allowed Return URL**.
   Use `https://localhost/ahb-setup`: nothing listens there, the browser shows a connection error after the
   login, and that is intended (you copy the address bar). The same value must be passed as `--redirect-uri` below.
4. Run `aws-setup apply ... --lwa-client-id <Client ID>` (part A) so the Lambda and `skill apply` know the id.

## Commands

AWS credentials (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN`) are those of the
admin key from `aws-setup policy`; it already may read and write `/ahb/<name>/*` in SSM.

| Command | Credentials | What it does |
|---------|-------------|--------------|
| `skill login-url --state setup.json [--client-id ID] --redirect-uri URI` | none with `--client-id`, else the AWS admin key (reads `lwa_client_id` from SSM) | prints the Login with Amazon URL (scopes `alexa::ask:skills:readwrite`, `alexa::ask:models:readwrite`, `alexa::ask:skills:test`) with a random `state`, kept in `<state stem>.login.json` (mode 0600) |
| `skill login --state setup.json [--client-id ID] --redirect-uri URI --redirect-url '<address bar>'` | AWS admin key and `AHB_LWA_CLIENT_SECRET` | checks `state`, takes `code`, exchanges it at `https://api.amazon.com/auth/o2/token`, stores `smapi_refresh_token` and `lwa_client_secret` in SSM, deletes the login file as soon as the state matched (single use). `--client-id` defaults to `lwa_client_id` in SSM and is refused if it differs from it |
| `skill import-token --state setup.json` | AWS admin key, `AHB_SMAPI_REFRESH_TOKEN` and `AHB_LWA_CLIENT_SECRET` | instead of the browser login: takes an existing SMAPI refresh token (ASK CLI, older setup) of the security profile whose id is `lwa_client_id` in SSM, checks it by fetching one access token, then stores it and the client secret in SSM like `skill login` |
| `skill apply --state setup.json --skill-name NAME [--locale de-DE] [--country DE ...] [--privacy-url URL] [--vendor-id V] [--skill-id amzn1.ask.skill...] [--beta-tester EMAIL ...] [--example-phrase P ...] [--summary S] [--description D] [--testing-instructions T]` | AWS admin key | creates or updates the skill, see below |
| `skill status --state setup.json` | AWS admin key | read-only: manifest status, account linking configured, beta test status and expiry date; exit 1 on a problem. Warnings (no effect on the exit code): the beta test expires in under 14 days or has expired (testers lose access), the temporary Lambda permission `AlexaSmartHomeBootstrap` of an interrupted `skill apply` is still present (run `skill apply` again), the Lambda policy cannot be read |
| `skill delete --state setup.json [--yes]` | AWS admin key | prints the consequences; with `--yes` deletes the skill in the console and clears `skill_id` in the state (Lambda permission and SSM parameters stay; not part of `aws-setup destroy`) |

The client secret is read from the environment variable `AHB_LWA_CLIENT_SECRET`, never from an argument. Without the flags, `skill login` reads the address from `AHB_LWA_REDIRECT_URL` and `skill apply` the beta testers from `AHB_BETA_TESTERS` (comma separated); the setup UI uses these so that the one-time code and e-mail addresses stay out of argv.
Example, from the browser machine's point of view:

```sh
aws-hass-bridge skill login-url --state setup.json --client-id amzn1.application-oa2-client.xxx \
  --redirect-uri https://localhost/ahb-setup
# open the URL, log in, allow; copy the address the browser ends on
AHB_LWA_CLIENT_SECRET=... aws-hass-bridge skill login --state setup.json --client-id amzn1.application-oa2-client.xxx \
  --redirect-uri https://localhost/ahb-setup --redirect-url 'https://localhost/ahb-setup?code=...&state=...'
aws-hass-bridge skill apply --state setup.json --skill-name "Home Assistant" --privacy-url https://example.org/privacy
```

A wrong or missing `state` is refused before anything is sent to Amazon; Login with Amazon errors are shown
with `error` / `error_description` only.

## What `skill apply` does

1. Reads `lwa_client_id`, `lwa_client_secret` and `smapi_refresh_token` from SSM (`/ahb/<name>/`, decrypted) and
   gets an access token with the refresh token.
2. If the state has no `skill_id` (and `--skill-id` is not given): picks the vendor (`--vendor-id`, else the only
   vendor of the account; several are an error that lists the ids), lists the vendor's skills (`GET /v1/skills`,
   all pages) and **adopts** one whose smart home endpoint is our Lambda alias (a lost answer of an earlier run, or a
   hand-made skill). Otherwise `POST /v1/skills` with the manifest **without icon fields** (the import sets them).
   That call is **not retried** after a transport error or 5xx (it may have succeeded); the error says to check the
   developer console and rerun, with `--skill-id` if needed. `skill_id` is **saved in the state at once**. A created
   skill's manifest status is awaited (up to 2 min); a `FAILED` there is only a warning. Before the create a
   **temporary invoke permission without skill id** (`AlexaSmartHomeBootstrap`, `Setup::grant_bootstrap`) is added:
   Amazon checks the Lambda trigger at creation and silently drops a new skill whose first manifest fails (live
   2026-12-23: the skill id was returned, but the skill never appeared and every later call answered 404).
   `--skill-id` adopts a given skill the same way.
3. Lambda invoke permission for the skill (`Setup::grant_skill`), before the import; then the temporary permission is
   removed (`Setup::revoke_bootstrap`, also on every later run, so a leftover from an aborted run disappears).
4. Imports the skill package (a plain manifest PUT only accepts public https icons): zip in memory with
   `skill-package/skill.json` and the two icons (`file://assets/images/...`), `POST /v1/skills/uploads`, upload to
   the presigned URL (no auth header), `POST /v1/skills/{id}/imports` (not retried), polls up to 30 x 4 s, requires
   `SUCCEEDED` (the error messages of a failed import are shown), then waits for the manifest status, which **must**
   succeed now.
5. Stores the skill messaging client (`event_client_id`, `event_client_secret`) in SSM. Until then the Lambda
   cannot work (`aws-setup status` reports it).
6. Sets account linking (`AUTH_CODE`, Login with Amazon, scope `profile:user_id`, `HTTP_BASIC`, client secret from SSM).
7. With `--beta-tester`: creates the beta test (409 = exists), invites only testers that are not invited yet (a failed tester list is a warning, a 400 "already invited" on add counts as done),
   starts it (409 = already running; 400 is a warning, typically a missing privacy policy URL). Output has counts,
   never e-mail addresses.

A re-run reuses `skill_id` from the state and repeats steps 3 to 7 (idempotent). The manifest mirrors
`infra/modules/skill/manifest.json.tftpl` and uses the same defaults; the endpoint is the Lambda alias ARN from the
state for the default endpoint, plus the region key of the Lambda's region (`eu-*` EU, `us-east-1` NA, `us-west-2` FE;
other regions get only the default endpoint). The default example phrase is "Alexa, schalte die Klimaanlage ein".

## Security and robustness

* Access, refresh and client secrets exist only in memory and in SSM. They never appear in output, errors, `Debug`
  or the state file; API errors show the API's own messages only. The account-linking body contains the client
  secret and is only sent, not logged.
* SMAPI calls retry transport errors, 429 and 5xx up to 4 times (2, 4, 8, 16 s; a 429 `Retry-After` wins, capped at 30 s). Non-idempotent calls (create skill, package import, add testers, the LWA code exchange) retry only 429.
* The upload is sent with the content type `curl --data-binary` used in `smapi.sh`.

## Tests

`cargo test -p aws-hass-bridge skill` runs against a fake SMAPI/LWA (an `Http` trait) and the fake AWS of part A:
create path, re-run without a second create, early `skill_id` save, failed import messages, vendor choice, login
state mismatch, LWA errors, beta 409/400, secrets not in errors, retries, status, delete, and the zip writer
(CRC-32 check value; read back with `python3 -m zipfile` semantics when python3 exists). Nothing talks to Amazon;
verify with a live run on a throwaway skill and `skill delete --yes`.
