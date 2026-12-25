# Changelog

## 0.3.1.0.11.1
- Setup UI in English.

## 0.3.0.0.11.1
- Prebuilt images for amd64 and aarch64 on ghcr.io: the add-on installs from the repository URL.
- Cameras: the offer goes to the media server as receive-only; new option `audio_codec` (use `opus`: the Alexa app played no PCMU audio). `two_way_audio` keeps the offer sendrecv for talkback.
- Integration 0.11.1: a go2rtc answer with candidates is passed on unchanged.
- Cameras: `whep_auth` (HTTP Basic auth for WHEP, e.g. go2rtc).
- Cameras: `whep` is optional; a camera with only `ha_entity` uses the HA camera and its go2rtc (integration 0.11.0). With an own `config.toml`, the `cameras` option is merged in (ids already in the file win).
- Setup UI (ingress panel "Alexa Bridge"): wizard for the AWS side and the Alexa skill, status check, removal.
- The add-on no longer stops without `thing`/`iot_endpoint`: it runs only the UI until configured. Lambda code is updated on start for wizard setups.

## 0.1.0
- First version of the add-on: bridge via Supervisor, options form, automatic install of the integration.
