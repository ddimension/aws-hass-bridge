# Changelog

## Unreleased
- Cameras: `whep` is optional; a camera with only `ha_entity` uses the HA camera and its go2rtc (integration 0.11.0). With an own `config.toml`, the `cameras` option is merged in (ids already in the file win).
- Setup UI (ingress panel "Alexa Bridge"): wizard for the AWS side and the Alexa skill, status check, removal.
- The add-on no longer stops without `thing`/`iot_endpoint`: it runs only the UI until configured. Lambda code is updated on start for wizard setups.

## 0.1.0
- First version of the add-on: bridge via Supervisor, options form, automatic install of the integration.
