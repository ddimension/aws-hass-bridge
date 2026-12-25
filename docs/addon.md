# Home Assistant add-on

The `addon/` folder holds a Supervisor add-on (called "app" in newer Home Assistant releases) that runs the bridge
next to Home Assistant. It uses the Supervisor token for HA access (no bridge user or long-lived token), builds
its config from an options form and copies the `aws_hass_bridge` integration into `/config/custom_components`
when its version differs (a persistent notification asks for an HA restart). Architectures: amd64, aarch64.

Environment overrides in the bridge (used by the add-on, usable elsewhere): `AHB_HA_URL`, `AHB_HA_TOKEN_FILE`,
`AHB_HA_WS_URL` replace `ha.url`, `ha.token_file` and `ha.websocket_url`. Under the Supervisor REST is
`http://supervisor/core/api/...` but the WebSocket is `ws://supervisor/core/websocket`, hence the separate setting.

## Setup UI (ingress)

The add-on runs `aws-hass-bridge setup-ui --conf-dir /config --listen 0.0.0.0:8099` next to the bridge; Home Assistant shows
it as the sidebar panel "Alexa Bridge" (`ingress: true`, port 8099). It is a small hand-written HTTP server (GET and
form POST, 64 KiB body limit, `Connection: close`, no JavaScript), English texts, links relative to `X-Ingress-Path`.
Only the Supervisor's ingress proxy (172.30.32.2) and 127.0.0.1 may connect. Every form carries a random per-process CSRF token (hidden field `csrf`, constant-time compare); a POST without it gets 403. Bodies may be `Transfer-Encoding: chunked` (as the ingress proxy sends them) or have a plain `Content-Length`; ambiguous framing (both headers, duplicates, other encodings) is rejected. With `RUST_LOG=debug` the header names of every POST are logged (to verify behind real ingress).

* Pages: Setup (steps 1-5, see `docs/aws-setup.md` and `docs/skill-setup.md` for what they run), Status, Remove everything.
* The UI never does the work itself: each step runs this binary as a child process (`keygen`, `aws-setup apply|status|destroy`,
  `skill login|apply|status|delete`, `doctor`) with an empty environment plus the needed credentials
  (`AWS_*`, `AHB_LWA_CLIENT_SECRET`, never argv), and shows its output. One job at a time; output is scrubbed of known secrets.
* Secrets (AWS key, LWA client secret) are in memory only, cleared after 30 minutes idle, after "Remove everything" starts, or by
  "Forget credentials held in memory". Non-secret progress is in `/config/setup.ui.json`; the AWS state is `/config/setup.json`.
* "Done" (step 5) writes `/config/config.toml` (thing, endpoint, cert/key in `/config`, `[ha]` Supervisor access, the add-on options
  `deny` and `cameras` copied once).
* `config.toml` or the add-on options `thing` + `iot_endpoint` without `setup.json` = "Set up externally": only doctor is offered, wizard and removal are off. The UI's doctor runs with `--skip-mqtt` (a second IoT connection with the thing's client id would disconnect the running bridge); it shows `binary_sensor.aws_bridge` instead.
* `run.sh` always starts the UI, in its own restart loop (a UI crash never stops the bridge). It then waits (never exits) until
  there is a configuration (`config.toml` or the options `thing` + `iot_endpoint`) plus `key.pem` and `cert.pem`, and starts the
  bridge by itself; a missing certificate only logs a message. The add-on lives as long as the bridge: when the bridge exits,
  the add-on exits and the Supervisor restarts it. With `setup.json` and `setup.updater.key` present, `aws-setup update-lambda`
  runs in the background after the bridge started (`timeout 300`, `/opt/lambda.zip` built into the add-on by `make addon`); a
  failure is only a warning. `make lambda` builds a reproducible zip, so the deployed code only changes when the bootstrap does.
* Credentials, the one-time redirect URL and beta tester e-mails reach the child processes through their environment
  (`AHB_LWA_REDIRECT_URL`, `AHB_BETA_TESTERS`, comma separated; the CLI flags still win), not through argv.
* After "Remove everything" the bridge keeps running with deleted credentials: stop or restart the add-on.

Try it without Home Assistant: `aws-hass-bridge setup-ui --conf-dir ./conf --listen 127.0.0.1:8099 --lambda-zip dist/lambda.zip`
and open http://127.0.0.1:8099/ (a non-local peer gets 403). Source: `crates/bridge/src/setup_ui/`.

## Install from the repository

[![Add repository](https://my.home-assistant.io/badges/supervisor_add_addon_repository.svg)](https://my.home-assistant.io/redirect/supervisor_add_addon_repository/?repository_url=https%3A%2F%2Fgithub.com%2Fddimension%2Faws-hass-bridge)

Or: Settings → Apps → App store → ⋮ → Repositories → add `https://github.com/ddimension/aws-hass-bridge`, then install
"AWS Hass Bridge". The Supervisor pulls the prebuilt image `ghcr.io/ddimension/{arch}-aws-hass-bridge` (amd64, aarch64).
A local add-on (`local_aws_hass_bridge`, below) and the repository add-on have different slugs and config folders: run
only one of them (same IoT thing).

## Releases

`addon/aws_hass_bridge/config.yaml` carries the add-on version (`<bridge>.<integration>`) and the `image:` line;
`make addon` fails if the version does not match `Cargo.toml` + the integration manifest or `CHANGELOG.md` has no
section for it, and removes `image:` for the local build. To release: bump versions, add the changelog section,
commit, push the tag `v<bridge version>` (e.g. `v0.3.0`). The workflow `.github/workflows/release.yml` lints and
tests, builds both architectures, pushes the images (`<version>` and `latest`) and creates a GitHub release with the
binaries and `lambda.zip`. `workflow_dispatch` only builds (never publishes). The store reads `config.yaml` from `main`, so push the commit
and the tag together (`git push origin main v<version>`); until the images exist, an update shown in the store fails. A new ghcr package is private: set it
to public once in the package settings on GitHub.

## Install as local add-on

Prerequisite: the AWS side exists (see `setup.md`), and the SSH add-on gives you a shell on the host.

```
make addon DIST=/path/to/build/dist
HOST=root@<ha-host> DIST=/path/to/build/dist scripts/deploy-addon.sh
```

The script copies the folder to the local apps folder (`/addons`; `/root/local_apps` in the SSH add-on, override with
`REMOTE_DIR`), reloads the store and installs or updates `local_aws_hass_bridge`. It does not start it unless
`START=1`. Then start it and open its web UI (the wizard above). With the AWS side from OpenTofu instead, set the options (`thing`,
`iot_endpoint`, cameras) or copy `config.toml`/`cert.pem`/`key.pem`: the first start with options creates `key.pem` and `csr.pem`
in the app config folder (`/addon_configs/<slug>`; `/root/app_configs/<slug>` in the SSH add-on) and stops; issue the
certificate from the CSR, save it as `cert.pem` there and start again.
The add-on version is `<bridge version>.<integration version>` (e.g. 0.2.0.0.10.0, numeric so the Supervisor orders it correctly), so every bridge or integration change shows up
as an update.

## Migrate from a standalone bridge

1. Stop the old bridge (only one bridge per IoT thing may run).
2. Copy `cert.pem` and `key.pem` into the app config folder. If the old config has cameras or callers, copy
   `config.toml` there too (use `/config/cert.pem` and `/config/key.pem` as paths); otherwise enter the cameras in the options.
3. Start the add-on. The integration's config entry stays as it is; restart HA only if the add-on updated the
   integration.

Options and the config folder are stored unencrypted and are part of HA backups.
