# Bridge (`aws-hass-bridge`)

Static binary that runs next to Home Assistant (HA). It only makes outbound connections: MQTT over
TLS to AWS IoT Core, and HTTP plus WebSocket to HA. See [architecture.md](architecture.md) and
[protocol.md](protocol.md) for the big picture and the message formats.

## CLI
```
aws-hass-bridge run     [--config <path>] [--no-mqtt]
aws-hass-bridge request [--config <path>] --caller <name> --directive <file.json>
aws-hass-bridge keygen  --dir <dir> [--cn <thing>] [--config <path>] [--force]
aws-hass-bridge ha-setup --config <path> --admin-token-file <file> [--dry-run]
aws-hass-bridge doctor  --config <path> [--skip-mqtt]
aws-hass-bridge smapi-login --client-id <id> --client-secret-file <file> --out <file> [--port 9090]
aws-hass-bridge --version
```
`--config` defaults to `/data/config.toml` for `run` and `request`. The helper subcommands are
described [below](#helper-subcommands); the order of use is in [setup.md](setup.md).

- `run`: the daemon. Stops cleanly on SIGINT/SIGTERM (exit 0).
- `run --no-mqtt`: no MQTT connection and no request subscription. Every message the bridge would
  publish is printed to stdout as one line `{"topic":"...","payload":{...}}`. Logs go to stderr.
  `iot_endpoint`, `cert` and `key` may be missing. HA is still contacted.
- `request`: runs one request through the same path as an incoming MQTT request (age check is trivially
  met, caller check, visibility check, HA call with the caller's token) and prints the Response message
  as JSON. The directive file holds the Alexa directive, either bare (`{"header":...,"endpoint":...,"payload":...}`)
  or wrapped as `{"directive":{...}}`. If the directive names an endpoint, the bridge first loads
  the HA registries and runs Discover to learn what the caller may see.

## Configuration
TOML, unknown keys are rejected. See [`config.example.toml`](../config.example.toml).

| Field | Default | Meaning |
|---|---|---|
| `thing` | required | IoT thing name, `[a-z0-9-]{1,64}`. Also the MQTT client id. |
| `iot_endpoint` | none | IoT data endpoint, port 8883. Required unless `--no-mqtt` / `request`. |
| `cert`, `key` | none | PEM client certificate and key. Required unless `--no-mqtt` / `request`. |
| `ha.url` | required | `http(s)://host:port`. The WebSocket URL is derived (`ws(s)://.../api/websocket`). |
| `ha.api` | `"http"` | How directives, Discover and ReportState reach HA: `"http"` (POST `/api/alexa/smart_home`, needs `alexa:` in configuration.yaml) or `"websocket"` (`aws_hass_bridge/directive` over the existing WebSocket, needs the [custom integration](#websocket-mode)). |
| `ha.token_file` | required | Token for Discover, ReportState and the WebSocket. |
| `ha.expose_label` | `"Alexa Skill"` | Label name an entity needs to be exposed. **Only used with `ha.api = "http"`**; in websocket mode it is ignored (integration >= 0.8.0 decides, see below) and can be left out. |
| `ha.deny` | `[]` | Entity ids that are never exposed. |
| `callers.<name>.token_file` | none | Token used for that caller's requests. Without it the bridge token is used (logged once at startup; the HA logbook then shows the bridge user instead of the person). |
| `callers.<name>.labels` | all | List of label names. If set, the caller only sees exposed entities with at least one of them. `[]` means the caller sees nothing. |
| `tuning.state_debounce_ms` | 500 | Per-entity debounce of state reports. |
| `tuning.discovery_debounce_ms` | 5000 | Debounce after registry changes before re-discovering. |
| `tuning.discovery_interval_s` | 3600 | A Discovery message is always sent at this interval. |
| `tuning.heartbeat_interval_s` | 60 | Heartbeat interval. |
| `tuning.request_max_age_s` | 10 | Older requests are answered with `stale`. |
| `tuning.ha_timeout_ms` | 3500 | Timeout of every HA call (HTTP request, or WebSocket command in websocket mode). |

| `cameras[]` | none | Cameras handled by the bridge itself, see [Cameras](#cameras). |

Token files are read once at startup and trimmed. Label names in the config that do not exist in HA
are logged once as a warning and match nothing.

TLS to AWS uses the Mozilla root set built into the binary (`webpki-roots`, includes Amazon Root CA 1),
so no CA file is needed. HTTPS to HA uses the same root set, so a private CA or self-signed certificate
for HA is not accepted: use plain `http://` on the local network.

## Home Assistant permissions
- The `config/label_registry/list` and `config/entity_registry/list` WebSocket commands, and
  `subscribe_events`, require an **administrator**. Create a dedicated admin user (for example
  `aws-hass-bridge`, local-only login) and a long-lived token for it as `ha.token_file`.
- `ha-setup` automates this user and token (see above).
- Caller tokens are normal long-lived tokens of the real persons (optional; without one the bridge token is used). They are only used for the
  `/api/alexa/smart_home` endpoint, so no admin rights are needed. The HA logbook shows the person.
- `ha.api = "http"`: HA's `alexa: smart_home:` integration must be configured, and its `filter:` must let the exposed
  entities through (the bridge applies its own `ha.expose_label` filter on top).
- `ha.api = "websocket"`: the `aws_hass_bridge` integration must be installed; see below. The `aws_hass_bridge/*`
  commands need an administrator, which the bridge user already is. Caller tokens are only used to learn the HA
  user id (`auth/current_user`); directives travel over the bridge's own connection.

## WebSocket mode
Optional. With `ha.api = "websocket"` the bridge no longer calls `/api/alexa/smart_home`. Every Discover,
ReportState and directive is sent as the WebSocket command `aws_hass_bridge/directive` on the connection the
bridge keeps anyway (see [protocol.md](protocol.md#websocket-mode-bridge--ha)). The custom integration in
[`ha-integration/`](../ha-integration/README.md) answers it with HA's own Alexa code, so the response is the same
Alexa event JSON as over HTTP. Exposure, names and display categories then come from HA labels and entity
aliases in the UI instead of the YAML `filter:` / `entity_config:`, and `alexa:` can be removed from
`configuration.yaml` (the HTTP endpoint disappears).

- **One connection, many requests**: the WebSocket session task owns the connection and executes commands from
  all request tasks through a queue (64 entries); each has its own reply and is bounded by `tuning.ha_timeout_ms`.
  Commands whose caller already gave up are dropped, so nothing stale is executed after a reconnect.
- **Caller attribution**: at start and after every reconnect the bridge resolves each caller's HA `user_id`
  (short WebSocket session with the caller's token, `auth/current_user`) and sends it with the command; the
  integration runs the directive with that user's context, so the logbook shows the person. Callers without
  own token, and callers whose lookup failed (logged as a warning), run as the bridge user.
- **Linked callers** (account linking, [linking.md](linking.md)): the bridge loads `aws_hass_bridge/callers` after every
  (re)connect and when the event `aws_hass_bridge_callers_updated` arrives (an integration without the command counts
  as none). Effective callers = config callers plus these (config wins on a name clash). A linked caller sees all exposed
  entities, or only those with its label names; cameras without a `callers` list are visible to it as well. Its directives
  run as the HA user from the integration (no token lookup); an unknown caller still gets `forbidden`. Changes trigger a
  discovery. A Lambda `Account` message (new auto-approved account) is forwarded as `aws_hass_bridge/account`; no response is
  published. In HTTP mode there are no linked callers and the message is only logged.
- **Re-announce button** (integration 0.9.0, optional): the bridge also subscribes to the HA event `aws_hass_bridge_rediscover`
  (button "An Alexa neu melden"). It runs a forced discovery: the Discovery message carries `reannounce: true`, so the Lambda
  stores it even if unchanged and sends an AddOrUpdateReport with all visible endpoints to every linked caller
  ([protocol.md](protocol.md)); then all states are published. Debounce: a request less than 30 s after the previous one is
  ignored (logged). The Lambda must be redeployed for this (an old Lambda only stores/diffs as before).
- **Errors**: not connected, queue full, timeout or lost connection: `ha_unreachable`; HA rejected the command
  (integration missing: `unknown_command`; unknown `user_id`; not admin): `ha_ws_error`. See the table in
  protocol.md.
- Exposure (since integration 0.8.0, bridge `MIN_INTEGRATION` 0.8.0): the bridge does **not** filter by label any more in
  websocket mode. Every endpoint in the integration's Discover response is exposed, minus `ha.deny`; then the per-caller
  label restrictions apply as before. What the integration returns is set in its options (`expose_mode` = all supported
  entities or a selected list, plus `excluded_entities`). REST mode (`ha.api = "http"`) still filters by `ha.expose_label`.
  A change of the integration options makes the bridge re-discover (the integration fires `aws_hass_bridge_callers_updated`).
- `request` works in both modes. `ha-setup` is unchanged; in websocket mode it only reports that the HTTP endpoint
  is absent, and without that mode it prints a hint about the integration.

### Cameras attached to an HA device
The HA integration puts the HA device id into each endpoint's cookie (`ahb_device`); the bridge loads the entity
registry (entity -> device). A camera from `[[cameras]]` with `ha_entity` (its HA camera entity) is attached to the
endpoint of that entity's HA device (with several, the one other entities were merged into, i.e. with
`cookie.ahb_merged`), or to `attach_to` (an entity id; `""` disables it). The endpoint gets the camera's name,
`CAMERA` as first category (otherwise the Alexa app hides the video) and `Alexa.RTCSessionController`; the separate
`camera#<id>` endpoint is not exposed. RTCSessionController directives for that endpoint are answered by the bridge,
everything else goes to HA. A camera is only attached when every caller who sees the endpoint may see the camera;
otherwise it stays separate (INFO log "camera not attached"). Without a match it stays its own endpoint.

### Merged endpoints (`cookie.ahb_merged`)
With integration >= 0.2.0 several HA entities of one device can form one Alexa endpoint (see the integration
README, "Merging entities into one Alexa device"). The integration marks the primary endpoint in Discover with
`cookie.ahb_merged = "<secondary entity ids, comma-separated>"` (Alexa cookie values must be strings; a list fails the discovery schema). The bridge reads that cookie on every discovery and keeps a map
secondary entity id -> primary endpoint id (`exposure::merged_map`). A `state_changed` event of a secondary
therefore pushes the **primary** endpoint into the state debouncer (`exposure::state_target`; the entity's own
endpoint wins when it is exposed itself, a primary that is not visible is never published). The ReportState of the
primary then contains the secondaries' properties. Directives with `header.instance = "<entity_id>|<orig>"` are
forwarded unchanged: the integration routes them to the secondary. Exposure and visibility rules are not changed;
the secondaries normally carry the merge label, and are not exposed themselves.

## Cameras
HA's Alexa integration cannot do WebRTC for Alexa, so the bridge adds camera endpoints itself and
answers their directives itself. The video comes from a WHEP server (`whep`) or from an HA camera entity (source "ha", below). Each `[[cameras]]` entry:

| Field | Default | Meaning |
|---|---|---|
| `id` | required | `[a-z0-9_]+`, unique. The endpoint id is `camera#<id>`. |
| `name` | required | Alexa friendly name. |
| `whep` | none | Source "whep": WHEP URL (`http(s)://`) of the WebRTC server. **Secret**: never logged (only the camera id is), kept out of `Debug` output. A secret path prefix on the server is the intended protection. |
| `whep_auth` | none | `user:password` (secret, same redaction as `whep`; needs a `:` and a non-empty user). Sent as `Authorization: Basic …` on every WHEP request of the camera (offer POST and session DELETE). Needed for go2rtc, which only supports HTTP Basic auth on its API. Wins over userinfo (`user:pass@host`) in the `whep` URL if both are set. The DELETE carries it only when the session `Location` has the same origin (scheme, host, port) as `whep`; redirects are not followed. |
| `ha_entity` | none | HA camera entity (`camera.<name>`). Without `whep`: source "ha" (below). With `whep`: only attaches the video to the Alexa device of that entity's HA device. |
| `description` | `Camera via aws-hass-bridge` | Alexa description. |
| `callers` | all callers | Callers who see the camera: config callers or linked accounts `acct-<12 hex>` (docs/linking.md); other names are rejected. |
| `ice_hosts` | `[]` | IPv4 host candidates to keep in the SDP answer. Empty: keep all host candidates except loopback and link-local. |
| `two_way_audio` | `false` | `isFullDuplexAudioSupported`. Off: the bridge turns `a=sendrecv` in the offer's audio/video sections into `a=recvonly` before sending it to the media server (needed when the stream has no backchannel). On: the offer stays sendrecv (talkback); set `audio_codec` then. Tested with go2rtc 1.11 and a second stream source that has a backchannel (RTSP, ONVIF style) accepting Opus: Alexa's microphone audio reaches the camera's speaker while the camera audio still plays. go2rtc gives every consumer the first audio track of the stream it can use, converting if needed, so put the Opus track first (`ffmpeg:<src>#audio=opus#audio=copy`); with AAC first it transcoded to PCMU and the app stayed silent. |
| `audio_codec` | none | Audio codec the media server must send. Without `two_way_audio` it becomes the only audio codec in the offer (other payload types and their rtpmap/fmtp/rtcp-fb lines removed); with it, it moves to the front of the `m=audio` list. **Set `"opus"`:** the Alexa app gets the media through an Amazon media server that forwarded no PCMU audio in our test (0 audio packets at the phone), while Opus played. go2rtc on its own picked PCMU for a stream that had both. The stream then needs an Opus track (go2rtc: `ffmpeg:<stream>#audio=opus`). |

The endpoint (display category `CAMERA`, `Alexa.RTCSessionController`, `Alexa.EndpointHealth`) is
part of the discovery message and its hash, so config changes reach Alexa as AddOrUpdate/DeleteReport.
A camera replaces an HA endpoint with the same id. The bridge publishes a StateReport with
`EndpointHealth.connectivity = OK` for each camera after every discovery (start, hourly) and every MQTT
reconnect; `ReportState` itself is answered by the Lambda from that cache.

Exactly one source per camera: `whep` (optionally `whep_auth`), or neither of them and `ha_entity` (source "ha");
`whep_auth` without `whep` is an error.

### Source "ha": the camera through Home Assistant's go2rtc
```toml
[ha]
api = "websocket"          # required: the offer goes through the aws_hass_bridge integration (>= 0.11.0)

[[cameras]]
id = "gardencam"
name = "Gardencam"
ha_entity = "camera.gardencam_main"
ice_hosts = ["192.0.2.8"]
```
The bridge sends `aws_hass_bridge/camera_offer` (`entity_id`, `offer`, `gather_ms` = 1500) to the integration, which
hands the offer to the camera entity's WebRTC API (`Camera.async_handle_async_webrtc_offer`) and returns the answer.
go2rtc puts its candidates into the answer; that answer is returned unchanged, because Alexa did not accept it with
the trickled duplicates (extra `ufrag`/`generation` fields, STUN results) and `a=end-of-candidates` added. Only an
answer without candidates gets the ones HA trickles within `gather_ms` merged in (no `a=end-of-candidates`). `SessionDisconnected` sends `camera_close`. The bridge also sends `budget_ms` = 2700: HA stops
there (no answer: it closes the session itself), gathering ends after 300 ms without a new candidate, after `gather_ms`
or at the budget. The bridge call times out after 3.0 s (Lambda limit 4 s); failure: `ENDPOINT_UNREACHABLE`. HA error
texts are fixed ("camera offer failed", ...), details only at HA debug level. Sessions are closed when the bridge sends
`camera_close`, when its WebSocket connection closes, or after an hour (sweep); the bridge ends a session whose Alexa
`sessionId` is reused and expired ones (HA ones for sure).
- Needs a WebRTC provider for the entity: HA's **go2rtc integration** (built in, or an **external go2rtc server** set with
  `go2rtc: url:` in `configuration.yaml`) or a camera with native WebRTC. The bridge does not care which.
- The camera needs no URL or password in the bridge config, and the entity is a normal HA camera.
- ICE candidates come from that go2rtc server: the Echo / Fire TV must reach its WebRTC port (default 8555, or the
  port in `go2rtc.yaml` `webrtc: listen`) on the address in the candidate; with HA in another VLAN than the Echos check the
  routing/firewall. `ice_hosts` filters host candidates as for WHEP (without it all except loopback/link-local are kept).
- Alexa needs Opus audio (or none): whether HA's go2rtc transcodes the camera's AAC is not guaranteed.
- Without the integration or with `ha.api = "http"` a camera without `whep` is refused when the config loads.

Directives (checked for age and visibility like all requests, then handled locally):
- `InitiateSessionWithOffer`: the SDP offer is POSTed to `whep` (`Content-Type: application/sdp`, timeout 4 s,
  201 expected). The answer is filtered and returned as `AnswerGeneratedForSession`. The `Location` header
  (resolved against the WHEP URL) is remembered per `sessionId` for one hour. Failure, timeout or non-201:
  `ENDPOINT_UNREACHABLE`.
- `SessionConnected`: acknowledged and logged.
- `SessionDisconnected`: HTTP DELETE on the remembered session URL (2 s, errors only warned), or `camera_close` for source "ha", then acknowledged.
- Any other namespace on a camera: `INVALID_DIRECTIVE`. Unknown camera or caller not allowed: `NO_SUCH_ENDPOINT`.

Answer filtering: `a=candidate` lines are removed if they are IPv6 (Alexa supports IPv4 only), or `typ host`
with an IP not in `ice_hosts` (without `ice_hosts`: loopback, link-local, host names such as mDNS).
`srflx` and `relay` candidates and all other lines (including `a=end-of-candidates`) are kept; line endings
are preserved. Set `ice_hosts` to the server's address in the viewers' network (for example the IoT VLAN)
so Echo Show and Fire TV get a reachable candidate.

WHEP servers: mediamtx (`http://host:8889/<path>/whep`, enable `webrtcAdditionalHosts` for the address the
viewers use) or go2rtc (WHEP at `<base_path>/api/webrtc?src=<stream>`, e.g. `http://host:1984/api/webrtc?src=garden`; it accepts the SDP offer POST, sends no `Location` header so there is no session DELETE, and only supports HTTP Basic auth: set `whep_auth = "user:password"` to match `api.username`/`api.password`). The server
must offer H.264 and an audio codec from Alexa's offer. The Lambda `RESPONSE_TIMEOUT_MS` (default 4000) is
the same as the WHEP timeout; raise it (for example to 6000) if the server is slow. Logging: SDPs appear
only at DEBUG (offer and answer), at INFO only their length.

### Sound and two-way audio (talkback) with go2rtc
The Alexa app receives the media through an Amazon media server that plays only **Opus** (PCMU arrived as 0 audio
packets at the phone). go2rtc gives every consumer the **first** audio track of the stream it can use and transcodes
to the offered codec if needed, so the Opus track must come first:

```yaml
# go2rtc.yaml
streams:
  garden:
    - ffmpeg:rtsp://camera.example.net/main#video=copy#audio=opus#audio=copy   # Opus first, original AAC kept
    - rtsp://127.0.0.1:8561/garden_backchannel                                   # optional: source with a backchannel
```

```toml
[[cameras]]
id = "gardencam"
name = "Gardencam"
whep = "https://webrtc.example.net/<secret>/api/webrtc?src=garden"
whep_auth = "user:password"
audio_codec = "opus"
two_way_audio = true     # only for a camera with a speaker and a backchannel source
```

- **Without `two_way_audio`** the offer goes out `recvonly`; with `audio_codec = "opus"` Opus is its only audio
  codec, so the server cannot pick another one. Use this for every camera without a speaker.
- **With `two_way_audio`** the discovery reports `isFullDuplexAudioSupported = true`, the microphone button in the
  Alexa app becomes active, and the offer stays `sendrecv`, with the `audio_codec` codec first (other codecs follow). go2rtc then sends the
  camera audio on the same audio track and passes the Opus audio it receives from Alexa to the stream's backchannel
  source. Talkback needs that source: go2rtc's `ffmpeg:` source has none. Sources with a backchannel are for example RTSP
  with ONVIF backchannel, or a proxy that speaks the camera's own talk protocol and offers it as such an RTSP backchannel.
  The backchannel must accept Opus or be converted on the way to the camera.
- Tested with go2rtc 1.11 and the Alexa app on Android: camera sound in the app and the microphone at the camera's
  speaker at the same time. In go2rtc's `/api/streams` the WHEP consumer shows Opus sent and received.
- Alexa remembers the capability per endpoint: after changing `two_way_audio`, restart the bridge (it re-sends the
  discovery) and restart the Alexa app if the microphone button stays grey.
- Other consumers of the same stream (for example a recorder that wants AAC) can still ask go2rtc for the original
  track explicitly, e.g. `rtsp://go2rtc:8554/garden?video&audio=aac`.

## Helper subcommands

`ha-setup` and `doctor` print one line per item, `OK|CREATE|WARN|FAIL <text>`, and exit with 1 if
any line is `FAIL`. They never print tokens, keys or passwords.

### `keygen`
Creates `<dir>/key.pem` (ECDSA P-256, PKCS#8, mode 0600) and `<dir>/csr.pem` (mode 0644, subject
CN = `--cn`, default the `thing` of `--config`; one of the two is required). The CSR is signed in
AWS IoT by `aws-setup apply` to produce the device certificate, so the private key never leaves the host.
Idempotent: an existing `key.pem` is kept and only the CSR is rewritten. `--force` renames the old key to
`key.pem.bak-<unix time>` and creates a new one (key rotation). Prints only the paths and the SHA-256
fingerprint of the public key (SubjectPublicKeyInfo DER, hex).

### `ha-setup`
Idempotent preparation of HA. The **admin token** (`--admin-token-file`, a long-lived token of an HA
administrator) is used only by this command and is not stored.
1. Labels: `ha.expose_label` (REST mode only) and every label named in `callers.*.labels` are created if missing.
2. Bridge token: if `ha.token_file` exists and authenticates over WebSocket it is kept. Otherwise the
   command creates the admin user `aws-hass-bridge` (local-only; or resets its password if it exists),
   logs in as that user through the HTTP login flow with a random 32-character password that is neither
   printed nor stored, creates a long-lived token (10 years) and writes it to `ha.token_file` (0600).
   The user must be an administrator because the daemon uses `config/*` WebSocket commands.
3. Caller tokens: each `callers.*.token_file` must exist and authenticate. Otherwise the output says to
   create a long-lived token as that user in the HA profile (Security) and save it there. HA cannot create
   tokens for other users, so this step stays manual.
4. HA's Alexa endpoint: a Discover with the bridge token. On HTTP 404 the YAML snippet for `configuration.yaml`
   (`alexa: smart_home: filter: include_domains:` with the domains of the labelled entities) is printed together with a
   hint about the optional `aws_hass_bridge` integration; HA must be restarted afterwards. With `ha.api = "websocket"`
   a 404 is the expected answer and nothing is printed. If it works, labelled entities that HA does not discover (blocked by its
   filter) are reported as `WARN`.

`--dry-run` only reports what would be done (`CREATE ... (dry run, not created)`) and changes nothing.

### `doctor`
Read-only checklist:
- the config parses; token and key files exist and are not group/world readable (`WARN`);
- the certificate (if `cert` is set): subject, `notAfter` (`WARN` below 30 days, `FAIL` if expired) and whether it matches `key`;
- HA: REST reachable and bridge token valid, WebSocket auth and registries, labels from the config exist,
  Discover works, number of exposed endpoints in total and per caller;
- every caller token authenticates;
- websocket mode: `aws_hass_bridge/info` works (reports integration version, `expose_mode` and the number of exposed entities; warns if the
  version is older than 0.8.0), every caller with a token resolves to an HA user id, Discover works through the integration, and
  a `WARN` appears if HA still serves `/api/alexa/smart_home` (the `alexa:` YAML block can then be removed);
- MQTT (if `iot_endpoint`, `cert` and `key` are set): connects to IoT Core, subscribes to the request
  filter, waits for the SubAck, disconnects (10 s timeout) and reports the latency. **`--skip-mqtt` skips this check**: a second
  connection with the thing's client id disconnects the running bridge (the setup UI always uses the flag);
- websocket mode: state of `binary_sensor.aws_bridge` (the integration's heartbeat sensor).

The AWS calls use hand-written SigV4 (no AWS SDK); end-to-end Lambda tests run against a real deployment.

### `smapi-login`
One-time Login with Amazon (LWA) authorization-code flow for the Alexa Skill Management API (SMAPI).
It prints an authorization URL (no browser is started), listens on `127.0.0.1:<port>` (default 9090)
for `GET /cb?code=...&state=...` for up to 5 minutes, checks the random `state`, exchanges the code at
`https://api.amazon.com/auth/o2/token` and writes the **refresh token** to `--out` (0600). The client secret
is read from `--client-secret-file`. Only "refresh token written to <file>" is printed.
The LWA security profile must list `http://127.0.0.1:9090/cb` as an allowed return URL. Newer setups use `skill login`, which stores the refresh
token in SSM itself. Run it on a machine with a browser (or forward the
port with `ssh -L 9090:127.0.0.1:9090`).

## What is published, and when
| Message | When |
|---|---|
| Discovery | At start, after label/entity registry changes (debounced), and every `discovery_interval_s`. Sent when the endpoints hash or the visibility changed, and always on the interval. Only once HA reports `RUNNING` (`GET /api/config`, polled every 5 s, up to 10 min): during startup HA's Discover answer is incomplete, and publishing it would make the Lambda send DeleteReports, which drops those devices from Alexa groups and routines. |
| State | For cameras: with every discovery and MQTT reconnect (no HA call). Otherwise after an exposed entity's `state_changed` (debounced per entity), after every successful discovery, and after every MQTT (re)connect. The payload is HA's answer to ReportState, including an `ErrorResponse`. |
| Heartbeat | At start, on MQTT connect, then every `heartbeat_interval_s` (QoS 0). |
| Response | For each request: `ok` with HA's answer, or an error code `stale`, `forbidden`, `ha_unreachable`, `ha_http_<status>`; for cameras also `endpoint_unreachable`, `invalid_directive`. |

Messages over 128 KB are not sent; an ERROR is logged. The bridge reconnects to HA (WebSocket) and to
IoT Core with exponential backoff from 1 s to 60 s and resynchronises after each reconnect. Up to 16
requests are processed in parallel.

## Logging
`RUST_LOG` (default `info`) selects the level, `LOG_FORMAT=json` switches to JSON lines; output goes to stderr.
Each handled request logs one INFO line with the fields `id`, `caller`, `ns`, `name`, `endpoint`, `result`, `ms`:
```
INFO request id=... caller=alice ns=Alexa.PowerController name=TurnOn endpoint=switch#x result=ok ms=42
```
Tokens, keys and certificates are never logged. Full directives appear only at TRACE, with tokens
replaced by `bridge`.

## Local testing without AWS
```
aws-hass-bridge run --config config.toml --no-mqtt          # see what would be published
aws-hass-bridge request --config config.toml --caller alice --directive turn_on.json
```
