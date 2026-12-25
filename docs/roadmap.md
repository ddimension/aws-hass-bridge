# Roadmap

Version 1 (implemented): Smart Home skill tunnel, state cache, label exposure, per-caller HA tokens,
automatic AddOrUpdate/DeleteReport, ChangeReports from AWS, LWA account linking, OpenTofu setup.

## v1.0.1 Optional HA integration, WebSocket mode
**Implemented** (not yet tested against a live HA). Custom integration `aws_hass_bridge` ([ha-integration](../ha-integration/README.md))
plus `ha.api = "websocket"` in the bridge: no `alexa:` YAML, exposure/names/categories by labels and aliases.
Open: tests with the HA test harness, a HACS default-repository listing, per-caller entity visibility inside
the integration (today only the bridge's `callers.*.labels` do that).

## v1.0.2 Merged endpoints (live, tested 2026-12-09 in the Alexa app with the test device)
Since integration 0.3.0 also a 1:1 mode (one HA device = one Alexa device, default on).
Integration 0.2.0: entities of one HA device that carry the label "Alexa Zusatz" (`merge_label`) become extra
capabilities of the exposed entity of that device (toggle for switches, read-only range for numeric sensors,
sensor interfaces, instance controllers), state and directives are routed per `"<entity_id>|<instance>"`. The
bridge maps `cookie.ahb_merged` to republish the primary when a secondary changes. See the integration README.
Open: check on a live HA and Echo (the Alexa app's rendering of read-only range controllers), per-secondary
caller visibility.

## v1.1 Cameras via WebRTC (`Alexa.RTCSessionController`)
**Implemented, not yet tested with real devices.** See [bridge.md](bridge.md#cameras). Deviations from the plan
below: the config is `[[cameras]] id/name/whep/...` (no HA entity), and camera state is published with every
discovery and reconnect instead of on its own timer.
- Signalling only through the existing tunnel, no inbound port, no public certificate.
  Alexa `InitiateSessionWithOffer` (SDP offer) → Lambda → MQTT → bridge → **WHEP** (`POST /<path>/whep`
  on a WebRTC server such as mediamtx or go2rtc) → SDP answer returned synchronously.
  `SessionConnected` / `SessionDisconnected` are acknowledged (and logged).
- Media flows directly between the Echo Show / Fire TV and the WebRTC server. Within the home network
  host candidates are enough if the server has an address in the viewers' network; remote viewing
  needs STUN/TURN candidates.
- Bridge config maps camera endpoints to WHEP URLs (`[[cameras]] entity = "camera.garden",
  whep = "http://mediamtx:8889/<path>/whep"`); the bridge adds the camera endpoints (display category
  `CAMERA`, `Alexa.RTCSessionController`, `Alexa.EndpointHealth`) to discovery itself, because
  HA's Alexa integration does not support WebRTC for Alexa.
- Resolutions 480p–1080p, H.264 video; audio codec per Alexa SDP offer (check Opus support of the server).
- Fallback `Alexa.CameraStreamController` (RTSP/HLS over TLS on port 443, `expirationTime`) only for
  devices without WebRTC; needs a publicly valid certificate (split DNS possible) and one-time URLs
  from a URL handler (see below).

### v1.1a Cameras per Amazon's camera template (planned)
Amazon's camera template: `CAMERA` only, `RTCSessionController`*, `SmartVision.SnapshotProvider`*,
`SmartVision.ObjectDetectionSensor`*, optional `RangeController` `Camera.Zoom`/`Pan`/`Tilt`.
- Object detection: HA's person/pet/vehicle binary sensors of the camera's HA device become
  `ObjectDetectionSensor` events (proactive, via the event gateway); Alexa shows them in the app's event
  history and can notify ("Person an der Gardencam"). Replaces the plain `MotionSensor` on camera devices.
- Snapshot: `SnapshotProvider` answers with an HA camera snapshot (`camera_proxy`), served via the
  token media host (v1.2a).
- Zoom: an HA `number.*_zoom` of the camera device as `RangeController` instance `Camera.Zoom`
  ("Alexa, zoome die Gardencam").
- Cameras are linked to HA via `ha_entity` (done 2026-12-10); attached devices keep `CAMERA` first.

## v1.2 Intercom audio (two-way)
- **Camera talkback done (2026-12-25):** `two_way_audio` with a go2rtc stream that has a backchannel source
  (docs/bridge.md "Sound and two-way audio"). Open: a door intercom (SIP) as such a source.
- Same RTC session path with `isFullDuplexAudioSupported = true` (e.g. door intercom answered from an
  Echo Dot). Needs a WebRTC endpoint that both sends and receives audio; a plain WHEP read endpoint is
  receive-only for the viewer. Requires a bridge to the intercom's SIP/audio (to be designed).

## v1.2a Token-protected public media host (prerequisite for v1.3, also for app cameras)
- Second public vhost (e.g. `webrtc-<name>.example.net`) on a reverse proxy in front of
  the same backends; UDP/TURN media unchanged (ICE credentials are per session, from the SDP exchange).
- A `forwardAuth`-style middleware → the bridge's new `/verify` endpoint (LAN only, on the bridge host):
  short-lived tokens bound to a path and an expiry, signed with a key kept in SSM.
  Token in `?token=` or `Authorization: Bearer`; on success a short-lived path cookie, so follow-up requests
  of a player page (scripts, WHEP POST/DELETE) pass too.
- Routes: `/cam/*` → mediamtx (WHEP + player page), `/media/*` → bridge (audio, see v1.3).
- mediamtx: anonymous read only from the LAN and the proxy addresses; no `webrtcTrustedProxies` for
  the proxy (mediamtx must see the proxy address, not the client). The bridge itself keeps calling WHEP on the LAN (optional basic auth).
- Token issuers: HA integration (signed-path page `/api/aws_hass_bridge/cam/<id>` that redirects to the
  vhost with a fresh token, so dashboards stay unchanged), Lambda (v1.3 audio URLs).

## v1.3 Audio playback: Echos as HA media players (Custom Skill with `AudioPlayer`)
Decided 2026-12-09: progressive streams (no HLS), trigger a) (no Amazon login in HA).

- **Custom skill "Hausradio"** in the same project, same Lambda binary (second entry point), manifest and
  interaction model via SMAPI/OpenTofu, same account linking. Handles LaunchRequest, Pause/Resume/Stop,
  and AudioPlayer events.
- **HA side:** the integration `aws_hass_bridge` creates one `media_player` per Echo (a normal HA audio
  sink): `play_media` accepts anything HA can play (TTS, Radio Browser, local media, Music Assistant,
  Snapcast streams). State (playing/paused/idle) comes from the AudioPlayer events. The mapping Echo ↔
  Alexa `deviceId` is learned on the first skill launch on that device.
- **Trigger a) (no Amazon login in HA):** a skill may only start playback in answer to a request on that
  Echo. Per Echo the bridge exposes a virtual contact sensor ("Hausradio <Raum>") as its own endpoint (like
  cameras); an Alexa routine "sensor opens → custom action: `öffne Hausradio`" runs on that Echo
  (created once, via the Alexa web API or by hand). Stop/pause from HA work the same way with further
  sensors/routines (`stopp`, `pause`). Expected latency to sound: about 3–6 s.
- **Play flow:** HA `play_media` → bridge stores a pending play order (MQTT → DynamoDB `play#<deviceId>`)
  and opens the sensor → routine opens the skill → Lambda answers the LaunchRequest with
  `AudioPlayer.Play` and a URL with a one-time token → the Echo fetches
  `https://<media vhost>/media/<token>`. Without a pending order the skill plays the last source.
- **Streams, no HLS:** the bridge serves `/media/<token>` (behind the v1.2a vhost):
  - MP3, AAC (ADTS) and MP4/M4A files or live streams are passed through unchanged when Alexa accepts them
    (HTTPS 443, valid certificate, 16–384 kbit/s, 22.05–48 kHz; to be re-checked against Amazon's docs).
  - Anything else is transcoded live by ffmpeg to MP3 192 kbit/s (or AAC): **MP2** (e.g. DVB radio from
    TVHeadend), PCM from Snapcast, FLAC, Opus, Vorbis. Optional loudness normalisation.
  - Progressive HTTP (chunked) keeps latency at about 1–3 s; the token is checked only when the
    connection opens, so a running live stream is not cut when the token expires.
- **Snapcast:** per Snapcast stream a tap on `snapserver` (pipe/TCP source) → ffmpeg → `/media/…`, offered
  in HA as a media source ("Snapcast: <stream>"). Not synchronous with Snapcast rooms (Echo buffer);
  synchronous playback stays with the Bluetooth bridge (snapclient → Echo).
- **Limits:** playback always starts via the skill (the Echo may say a short word); per Echo, multi-room
  groups probably not; volume is the Echo's (from HA only via routine/text).
- **Effort (estimate):** v1.2a vhost/verify/`/media` 1.5 d, skill + AudioPlayer 1.5 d, `media_player` +
  trigger 1 d, Snapcast taps 0.5 d, tests 0.5 d.

## v1.3b Channels: dynamic catalog, voice selection, HA sources
Decided 2026-12-09: catalog sources = **Snapcast streams** and a **fixed list** in the bridge config
(TVHeadend radio and HA favourites possible later as further adapters).

- **Catalog:** the bridge builds the channel list and publishes it like discovery (MQTT → DynamoDB item
  `chan`: id, name, synonyms, source, format).
  - Snapcast: `snapserver` JSON-RPC (`Server.GetStatus`, notification `Stream.OnUpdate`); a new or removed
    stream changes the catalog at once.
  - Fixed list: `[[channels]]` in the bridge config (id, name, synonyms, URL or command, format).
- **Voice:** custom slot type `SENDER` in the "Hausradio" interaction model, filled from the catalog and
  re-uploaded via SMAPI when the catalog changes (debounced, at most every few minutes; Amazon rebuilds the
  model in about 1–2 min). Fallback `AMAZON.SearchQuery` with fuzzy matching in the Lambda against the
  current catalog, so new channels and spelling variants ("Eins Live"/"1LIVE") work before the rebuild.
  - "Alexa, frag Hausradio nach <Sender>", "Alexa, öffne Hausradio" (last channel),
    "Alexa, nächster/vorheriger" (also Echo buttons and the app via `PlaybackController`),
    "Alexa, frag Hausradio, was läuft" (channel name, title from Snapcast/ICY metadata if known).
- **HA:** every Echo `media_player` gets the catalog as `source_list` (`select_source` in automations and
  dashboards) and a media browser folder "Hausradio".
- **Several channels at once:** each Echo plays its own channel; the bridge runs at most one ffmpeg per
  channel and fans it out to all Echos listening to it.
- **Effort (estimate, on top of v1.3):** catalog + Snapcast/fixed adapters 1 d, SMAPI model update +
  fuzzy matching 0.5 d, HA `source_list`/browser 0.5 d.

## v1.4 Home Assistant add-on and guided setup
1. **Bridge as HA add-on**: static binary in an add-on image, options form in HA (callers, labels, cameras),
   HA access via the Supervisor token (no extra HA user/token). Own add-on repository for updates. Replaces the LXC container
   for users with Supervisor. Note: options (IoT key, camera URLs) end up unencrypted in `/data/options.json` and in
   HA backups. **Implemented (local add-on), public repository open.** See `docs/addon.md`.
2. **HA integration via HACS**, or copied in by the add-on on start (with an update notice). **Implemented (local add-on copies it and notifies), public repository open.**
3. **Setup wizard** (planned 2026-12-20, add-on ingress panel "Setup", served by the bridge itself). **Status: parts A (`aws-setup`, `docs/aws-setup.md`), B (`skill`, `docs/skill-setup.md`) and C (`setup-ui`, ingress panel, `docs/addon.md`) are implemented and unit-tested; nothing has run against real AWS/Amazon or inside a real Supervisor yet.** Open: live test with a throwaway name, the region choice from the Alexa marketplace (the UI offers eu-west-1/us-east-1/us-west-2), a public add-on repository.
   - Steps, each idempotent and re-runnable; created resource ids in `setup.json` in the add-on config folder:
     1. Amazon developer account + Login-with-Amazon security profile: manual, with instructions; client id/secret entered in the wizard.
     2. AWS access: the user creates an access key with a least-privilege bootstrap policy shown by the wizard.
        The key is kept **in memory only**, never written.
     3. "AWS einrichten": the same resources as the OpenTofu modules (IoT thing, policy, 4 topic rules + role,
        certificate from the CSR the add-on already creates, DynamoDB table, Lambda + alias `live` + permissions,
        log groups, SSM parameters). The Lambda zip ships in the add-on. Region from the Alexa marketplace (DE -> eu-west-1).
     4. **Update user**: the wizard creates an IAM user that may only update this Lambda (UpdateFunctionCode,
        PublishVersion, UpdateAlias); its key is stored in the add-on config folder (lands in HA backups) and the add-on
        updates the Lambda automatically after an add-on update.
     5. "Create the Alexa skill": SMAPI login (LWA authorization code; the user pastes the redirect URL back, no callback
        into HA), then skill package import (manifest, icons), account linking, messaging client -> SSM
        (port of `scripts/smapi.sh` / `smapi-create-skill.sh` to Rust).
     6. Start the bridge; the user enables the skill in the Alexa app; the repair "Neues Alexa-Konto" assigns it.
   - Also: page "Check" (doctor), button "Remove everything" (teardown of everything in `setup.json`).
   - Tech: in the bridge (Rust), AWS calls signed with the small `aws-sigv4` crate + reqwest (no AWS SDK), plain HTML page.
     OpenTofu stays the path for advanced users and for our own setup; wizard-created resources are not in tofu state.
   - Effort: AWS client + resources 2 d, SMAPI in Rust 1–1.5 d, Lambda update 0.5 d, page 1 d, teardown/doctor/docs 0.5–1 d.

## Certificate rotation and revocation
The device certificate is issued by AWS IoT from the bridge's CSR (`keygen`); AWS-signed certificates are valid until
2049-12-31, so expiry is not the driver, compromise and key hygiene are.
- `aws-hass-bridge rotate-cert`: new key + CSR, `CreateCertificateFromCsr`, attach policy and thing, write cert/key,
  reconnect with the new cert, then set the old one INACTIVE and delete it after a grace period. Same flow in the
  add-on wizard (button) and as OpenTofu (`create_before_destroy` on the certificate, already set).
- Revoke on compromise: set the certificate INACTIVE (immediate disconnect), rotate, delete the old one.
- `doctor` warns about certificates older than a configurable age and about inactive/revoked certificates.
- Same for the other secrets: LWA client secret and the skill messaging client (re-run `scripts/smapi.sh` /
  `skill import-token`), HA token of the bridge user (`ha-setup` re-issues it).

## Token issuing (replaces the former "URL handler" idea)
One signing key (bridge `secrets/`, Lambda via SSM). Tokens are short-lived, bound to one path and
action (read), and checked by the bridge's `/verify` (Traefik `forwardAuth`) and `/media`. Issuers: the
HA integration (app/dashboards), the Lambda (Alexa audio URLs), the bridge itself. mediamtx keeps
`authMethod: internal`; switching it to `jwt` is not needed with the proxy check.
