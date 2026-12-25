# AWS Hass Bridge

Runs the aws-hass-bridge daemon inside Home Assistant. It connects to AWS IoT Core and turns the Alexa Smart Home
requests of your own Alexa skill into calls to Home Assistant. It talks to Home Assistant through the Supervisor
(no extra user or long-lived token needed) and installs the `aws_hass_bridge` custom integration for you.

## Setup (web UI)

Open the add-on's web UI (sidebar entry "Alexa Bridge", or "Open web UI" on the add-on page). The wizard creates the
whole AWS side and the Alexa skill in your own accounts, no OpenTofu or AWS CLI needed:

1. Amazon developer account and a Login with Amazon security profile (instructions in the UI; Allowed Return URL
   `https://localhost/ahb-setup`).
2. AWS: an access key with the IAM policy shown in the UI; the wizard creates IoT thing, certificate, rules, table and
   Lambda. The key is only kept in memory.
3. Amazon login: open a link, copy the address the browser ends on (a connection error page) back into the UI.
4. Skill: name, language, countries, optional privacy policy URL and beta testers.
5. Finish: writes `config.toml`; the bridge starts by itself. Then enable the skill in the Alexa app and add the
   "AWS Hass Bridge" integration in Home Assistant (restart HA once if the add-on installed it).

AWS keys and Amazon secrets stay in the UI's memory (forgotten after 30 minutes without activity) and are never
written to disk. The pages "Status" (checks AWS, skill and bridge) and "Remove everything" (removes skill and AWS
resources, then the local files) need the AWS key again. The wizard writes `setup.json`, `setup.ui.json`,
`setup.updater.key` (an IAM user that may only update this Lambda), `cert.pem`, `key.pem` and `config.toml` to the app
config folder; on every start the add-on updates the Lambda code with that updater key if the add-on brought a newer one.

If the config folder has a `config.toml` or the options `thing` and `iot_endpoint` are set, but there is no `setup.json` (set up
with OpenTofu or by hand), the UI shows "Set up externally" and offers only the check (doctor, without the IoT connection
test, so it never disconnects the running bridge). The wizard and the removal are off. After "Remove everything" stop or
restart the add-on.

## Alternative: AWS side created elsewhere

Create it with the OpenTofu module (`infra/`) or `docs/setup.md`, then either put `config.toml`, `cert.pem` and `key.pem`
in the app config folder (see below), or fill the options `thing` and `iot_endpoint` and start the add-on once: it
generates `key.pem` and `csr.pem` (`/addon_configs/<slug>`; in the SSH add-on `/root/app_configs/<slug>`) and stops.
Create the AWS IoT certificate from `csr.pem` and save it as `cert.pem`; the add-on waits for it and starts the bridge by
itself. Without `config.toml` and without these options it only runs the web UI.

## Options

| Option | Meaning |
|--------|---------|
| `thing` | AWS IoT thing name (lowercase letters, digits, `-`) |
| `iot_endpoint` | IoT data endpoint (ATS), e.g. `xxxx-ats.iot.eu-west-1.amazonaws.com` |
| `deny` | Entity ids that are never exposed |
| `install_integration` | Copy/update the custom integration into `/config/custom_components` (default on) |
| `log_level` | `error`, `warn`, `info`, `debug` |
| `cameras` | Cameras exposed to Alexa via WebRTC: `id`, `name`, then either `whep` (secret URL) or, without `whep`, `ha_entity` (source "ha": the HA camera through HA's go2rtc, built in or external via `go2rtc: url:`; the Echos must reach the go2rtc WebRTC port, `ice_hosts` filters candidates), optional `whep_auth` (secret `user:password`, HTTP Basic auth for e.g. go2rtc), `description`, `ha_entity`, `attach_to`, `ice_hosts` (comma separated IPv4), `two_way_audio` (talkback from the Alexa app microphone; needs a stream source with a backchannel, see docs/bridge.md "Sound and two-way audio"), `audio_codec` (audio codec the server must send; use `opus`, the Alexa app played no PCMU) |

Which entities are exposed and which Alexa accounts see them is configured in the integration, not here.

## Own config.toml

If the app config folder contains `config.toml`, it is used and the options above are ignored (except
`log_level`, `install_integration` and **`cameras`**: option cameras are appended to a generated copy of the file, so
they show up in the HA UI. An option camera whose `id` already exists in the file is skipped with a log message;
a camera without `whep` needs `api = "websocket"` in the file's `[ha]` section, otherwise it is skipped with a log line). The duplicate check only recognises ids written as `id = "..."` with double quotes in the file. The wizard writes one (and copies `deny` and `cameras` into it once; edit the file
afterwards). Use it for `callers`, `tuning` and everything else the form does not
cover; see `config.example.toml`. Set `cert = "/config/cert.pem"` and `key = "/config/key.pem"`. The add-on always overrides `ha.url`,
`ha.token_file` and the WebSocket URL with the Supervisor values (the `[ha]` section must still contain `url` and
`token_file`; any value works).

## Notes

- Options and the config folder (key, cert, camera URLs) are stored unencrypted and end up in Home Assistant
  backups. Protect your backups.
- Only one bridge per IoT thing may run at a time. Stop a standalone bridge before starting the add-on.
- The integration is installed and updated automatically when the add-on starts with a different version. Home
  Assistant must be restarted afterwards.
