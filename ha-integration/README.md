# aws-hass-bridge: Home Assistant integration (optional)

Custom integration `aws_hass_bridge` for [aws-hass-bridge](../README.md). It answers Alexa smart-home
directives over the **HA WebSocket API** (`aws_hass_bridge/directive`), using HA's own Alexa code
(`alexa.smart_home.async_handle_message`). Because of that you can delete the `alexa:` block from
`configuration.yaml`: the HTTP endpoint `/api/alexa/smart_home` is then gone completely.

What you gain: exposure, names and Alexa device categories are managed with **labels and aliases in the HA UI**,
without YAML and without restarting HA. Written against the HA 2026.12.1 sources, not yet run on a live HA (needs HA 2026.12 or newer; see Limits).

## Install
- Manual: copy `custom_components/aws_hass_bridge` into `<HA config>/custom_components/` and restart HA.
- HACS: *Custom repositories* > add this repository (category *Integration*), install, restart HA.

Then *Settings > Devices & services > Add integration > aws-hass-bridge* (one instance only).

## Configure
**Upgrade to 0.8.0 (config entry version 2):** on the first start the old option *Label* is migrated: `expose_mode` = `selected`, and
*Exposed entities* = all entities that carried the label at that moment (the old label name is kept in the options for the migration only).
Update the bridge to a version that needs integration 0.8.0 together with this (the old bridge still filtered by label).
Options (also under *Configure* afterwards, no restart needed):

| Option | Default | Meaning |
|---|---|---|
| Exposure (`expose_mode`) | `selected` | `all` = every entity HA's Alexa code supports, except hidden, disabled and `config`/`diagnostic` entities. **Large installations:** `all` can mean hundreds of Alexa devices; the bridge's discovery item in DynamoDB is limited to 400 KB (about 130 KB per 50 endpoints), so prefer `selected`. `selected` = only the entities in *Exposed entities*. |
| Exposed entities | (migrated) | Entity picker, used in `selected` mode. |
| Excluded entities | empty | Entity picker, never exposed, in both modes. |
| Locale | `de-DE` | Alexa locale of the skill. |
| Merge label | `Alexa Zusatz` | Label (by **name**) for entities that are merged into the Alexa device of their HA device, see below. |
| Category labels | `Alexa Licht=LIGHT, Alexa Schalter=SWITCH, Alexa Lautsprecher=SPEAKER` | `Label=CATEGORY` pairs, separated by commas. An entity that carries one of these labels gets that [Alexa display category](https://developer.amazon.com/en-US/docs/alexa/device-apis/alexa-discovery.html#display-categories); the first matching pair wins. |

In the bridge `config.toml`: `[ha] api = "websocket"`, then `aws-hass-bridge doctor` (checks `aws_hass_bridge/info`).

### Labels and aliases
- **Expose**: pick the entity under *Exposed entities* (mode `selected`), or use mode `all` and *Excluded entities*. The bridge exposes
  whatever this integration returns (bridge 0.8.0 behaviour; its `ha.expose_label` is only used in REST mode). The expose label is gone.
  Note: `all` together with *One HA device = one Alexa device* produces one Alexa endpoint per exposed entity (entities that are exposed
  themselves stay separate endpoints), i.e. very many; use `selected` for merged devices.
- **Name**: the first alias of the entity (entity settings > Voice assistants / aliases) becomes the Alexa name. Without an alias HA's default name is used. If the first alias is HA's "computed name" entry, the default applies too.
- **Category**: add one of the category labels (for example `Alexa Licht`) to the entity. Automations default to `SWITCH` (HA would send `ACTIVITY_TRIGGER`, for which Alexa cannot read the state).
- **Safety valve**: a `climate.*` entity that also has the label `Alexa Never` is never exposed, even when it is exposed.
  Create that label once if you want it; it does nothing otherwise.
- Changes show up in Alexa after the bridge re-discovers (a few seconds after a registry change).

## Migrate from the YAML `alexa:` block
1. Install and configure the integration as above; give the entities the labels you used with the bridge. Names that you set in `entity_config:` (`name:`, `display_categories:`) must become aliases and category labels.
2. Set `api = "websocket"` in the bridge config, restart the bridge, run `doctor`: it should report the integration and `Discover works`.
3. Remove `alexa:` from `configuration.yaml` and restart HA. `doctor` then reports `HA has no /api/alexa/smart_home endpoint`.
   (`doctor` warns while the endpoint still exists.) Endpoint ids stay the same, so Alexa keeps its devices and groups.

Going back: set `api = "http"` and restore the `alexa:` block.

## How it works
- Admin-only WebSocket commands: `aws_hass_bridge/directive` (`directive`, optional `user_id`; returns the Alexa response object) `aws_hass_bridge/camera_offer` (0.11.0; `entity_id`, `offer`, optional `gather_ms` ≤ 3000; WebRTC offer to an HA camera, built-in or external go2rtc; returns `session_id` and `answer` with the trickled ICE candidates merged in only if the answer carries none (0.11.1); error code `camera_error`), `aws_hass_bridge/camera_close` (`session_id`), and `aws_hass_bridge/info` (`version`, `expose_mode`, `exposed_count`, `locale`, `category_labels`, `merge_label`, `merge_device`).
- With `user_id` the directive runs in that user's context (HA logbook shows the person); an unknown id is an error. The bridge resolves each caller's id itself.
- No entities, no YAML, no `.storage/alexa` file, no proactive state reports (the bridge sends those itself), no Alexa tokens.
- Importing HA's alexa modules does not register `/api/alexa/smart_home`: that view is only created by `alexa/smart_home.py:async_setup`, which `alexa/__init__.py` calls only when `alexa:` is in the YAML config.

## Limits
- Relies on internals of HA's `alexa` component (`AbstractConfig`, `async_handle_message`); a core release may change them. Pin the integration version to your HA version.
- Entity visibility per caller is still done by the bridge (`callers.<name>.labels`), not by the integration.
- Flash briefings and custom intents of `alexa:` are not provided (they are unrelated to this bridge).
- HA >= 2026.12 is assumed (the schema library is `probatio`; the code falls back to `voluptuous` for older releases, untested).
- Tests: `python3 -m unittest discover -s tests` covers the pure helpers in `resolve.py` (option parser, names, categories, exposure rule). The HA-facing code is not covered by automated tests.

## Thermostats
What the Alexa app needs to show a thermostat page (found 2026-12-09 with the test thermostat below):
- **No `Alexa.PowerController`** on thermostats. HA adds it to climate entities; the integration removes it
  (discovery and state). "Off" is `thermostatMode = OFF`.
- **AUTO needs `lowerSetpoint` and `upperSetpoint`.** With only `targetSetpoint` the page shows a spinner.
  Heat-only thermostats (no `cool`/`heat_cool` in `hvac_modes`, e.g. Homematic, where "auto" is the week
  program) declare both and report them equal to HA's target while in AUTO; HEAT/OFF keep `targetSetpoint`.
  A `SetTargetTemperature` with lower/upper is turned into one target (the value that changed).
- **Alexa keeps the setpoint kind from when the endpoint was first added.** Endpoints that existed before this
  version must be forgotten in Alexa and discovered again, otherwise AUTO keeps spinning.
- Not needed: COOL in `supportedModes`, different lower/upper values, `supportsScheduling`, interface 3.2.

## Bridge status
The bridge pushes its health on every heartbeat (`aws_hass_bridge/status` with one `status` object, so newer
bridges with more fields stay compatible; WebSocket mode only). Bridge ≥ 0.2.0 needs integration ≥ 0.6.1.
`binary_sensor.aws_bridge` (connectivity) is on while a status arrived in the last 180 s and the bridge is
connected to AWS IoT; attributes `version`, `aws_connected`, `endpoints`, `last_status`. Use it for notifications.

## Bridge device
Since 0.9.0 the integration creates one HA device **AWS Hass Bridge** (service, manufacturer `aws-hass-bridge`, model
`Alexa bridge`, `sw_version` = bridge version from the status). `binary_sensor.aws_bridge` belongs to it; its entity id and
unique id are unchanged (its friendly name is now "AWS Hass Bridge Verbindung"/"Connection"). More entities (names in de/en):
| Entity | Content |
|---|---|
| `sensor.aws_bridge_bridge_version` (diagnostic) | `status.version` |
| `sensor.aws_bridge_integration_version` (diagnostic) | manifest version |
| `sensor.aws_bridge_alexa_devices` | `status.endpoints` (measurement) |
| `sensor.aws_bridge_last_request` (timestamp) | last Alexa directive of any kind; state written at most every 10 s |
| `sensor.aws_bridge_linked_accounts` | assigned accounts, attribute `pending` |
| `button.aws_bridge_rediscover` (config) | "An Alexa neu melden": fires `aws_hass_bridge_rediscover` |
The button makes the bridge send AddOrUpdateReport for all endpoints to every linked account, even if nothing changed
(use it when devices are missing in the Alexa app). It needs the bridge from this change **and** the matching Lambda;
with an older bridge the event is ignored. After the update, entities of the existing config entry appear after a restart
(new platform `button`). The test device entities are separate.

## Amazon device templates
The integration adapts HA's output to Amazon's device templates where HA differs:
- Thermostats without PowerController (see "Thermostats").
- Climate devices that can cool: display category `AIR_CONDITIONER` instead of `THERMOSTAT`.
- Covers (`INTERIOR_BLIND`/`EXTERIOR_BLIND`): position as `RangeController` instance `Blind.Lift`, no PowerController
  (directives with `Blind.Lift` are mapped back to HA's `cover.position`).

## Merging entities into one Alexa device
HA maps one entity to one Alexa endpoint. With the merge label (option *Merge label*, default `Alexa Zusatz`) several
entities of one **HA device** become one Alexa device, e.g. "Thermostat Büro" = climate + humidity sensor + battery
sensor + boost switch.

**1:1 mode** (option *One HA device = one Alexa device*, default on, since 0.3.0): no merge label needed. Every
enabled, visible entity of an HA device that has an exposed entity becomes part of that Alexa device,
except settings (`entity_category: config`) and diagnostics (`diagnostic`; battery entities are kept). Entities
Alexa cannot represent (events, buttons, updates, text sensors, cameras…) are skipped. The merge label still works for single
entities in either mode. Entities that are exposed themselves stay separate Alexa devices (Amazon's
templates keep e.g. a camera's floodlight a separate LIGHT; inside a CAMERA device the app would not show it).
Every endpoint carries its HA device id in `cookie.ahb_device` (the bridge attaches its cameras by that id).

Rules
- **Primary**: an exposed entity (`should_expose`: selected list or all-mode rule). **Secondary**: an entity with the merge label that has the same HA
  device (`device_id`) as a primary. Several primaries on one device: the one whose entity_id sorts first wins (warning
  in the log, once). A secondary without a primary (or without a device) is ignored. A secondary is never an endpoint of
  its own, even when exposed (warning).
- The secondary's capabilities come from HA's own Alexa code (an internal Discover that also accepts the secondaries) and
  are added to the primary: `Alexa` and `Alexa.EndpointHealth` are not duplicated; `Toggle/Range/ModeController` are copied
  with instance `"<entity_id>|<original instance>"`; a `PowerController` (switch, light, fan, input_boolean, automation)
  becomes a `ToggleController` with instance `"<entity_id>|power"`; sensor interfaces (`Alexa.*Sensor`) are added when the
  primary does not have them yet; a `sensor.*` with a unit and a numeric state that HA does not map (humidity, battery,
  valve %) becomes a read-only `RangeController` `"<entity_id>|value"` (0..100 for `%`, else -1000..100000; units `%` and
  `°C` are announced). Other controllers (brightness, thermostat, ...) of a secondary are not taken over.
  Names of converted capabilities are the entity's first alias, else its name.
- `cookie.ahb_merged` on the primary endpoint lists the contributing secondaries, comma-separated (Alexa cookie values must be strings). The bridge republishes the primary
  when one of them changes.
- ReportState (and every response with `context.properties`) of the primary also carries the secondaries' properties
  (unavailable secondaries are left out).
- A directive with `header.instance = "<entity_id>|..."` goes to that secondary (`ToggleController` TurnOn/TurnOff on `|power`
  becomes `PowerController`); the answer is a Response with the primary's merged state. Read-only ranges answer
  `INVALID_DIRECTIVE`. Only entities that are secondaries of that primary are accepted.

Limits
- **Alexa keeps the capability shape of an endpoint from the first add.** After adding or removing secondaries, forget the
  device in Alexa and let it be discovered again.
- A numeric sensor that is `unavailable` at discovery time is still declared when it has a unit; a sensor without unit is
  not merged until the next discovery.
- No per-caller visibility for secondaries; they follow their primary.
- How the Alexa app renders read-only range controllers is untested.
- Written against the HA 2026.12 sources, not yet run on a live HA: the internal Discover relies on `should_expose` being
  consulted by `async_get_entities` (`alexa/entities.py`).

## Automatic repair of Alexa endpoints
Alexa rejects a whole `AddOrUpdateReport` (the bridge sends batches of 15 endpoints) when one endpoint in it is invalid. Since 0.10.0
the last step of every Discover (`validate.py`, after all other post-processing; a failure of the step never breaks Discover) checks
each endpoint and repairs what it can (camera endpoints are added later by the bridge and are not checked here):
- `endpointId`: 1-256 characters of `A-Za-z0-9 _-=#;:?@&`, unique; otherwise the endpoint is **dropped**.
- `friendlyName`: control characters removed, at most 256 characters (description and manufacturerName 128), empty -> derived from the endpointId; `description` and
  `manufacturerName` non-empty, at most 128 (default "Home Assistant").
- `displayCategories`: empty or only unknown categories -> `["OTHER"]`; unknown ones next to known ones are kept and only reported (the list may lag behind Amazon's).
- Capabilities: at most 100 (extras dropped); the `Alexa` interface is added if missing; a repeated (interface, instance) is dropped
  (first wins); Toggle/Range/ModeController need an instance and friendly names that are unique inside the endpoint (per locale,
  case-insensitive): duplicate text names get " 2", " 3", ...; a repeated asset id cannot be renamed, so that name (or the capability
  if it was the only one) is dropped. RangeController needs `minimumValue < maximumValue` and `precision > 0`, else it is dropped.
- `cookie`: values are converted to strings; more than 5000 bytes is only reported (nothing is dropped, bridge features need the keys).
- Not enforced (limits not reliably documented): the length of text friendly names in `capabilityResources`, the character set of
  instance names, mode names inside a ModeController.

Every repair is a problem `{endpoint_id, friendly_name, action: repaired|dropped|reported, detail}`. The problems of the latest
Discover are kept in `hass.data["aws_hass_bridge"]["discovery_problems"]` and counted in the `info` command (`discovery_problems`),
each changed set is logged once at WARNING, and a (not fixable) repair issue "Alexa-Geräte automatisch korrigiert" lists up to 10 of them
(texts cleaned of markup characters, so `#` and `_` of the ids are not shown). Only Discover updates the issue; it disappears when a Discover finds nothing.

## Test thermostat
If `<config>/aws_hass_bridge_test.json` exists at startup, the integration creates `climate.ahb_test`
("Test Thermostat", heat-only like a radiator thermostat). The file is read on every request and patches what
Alexa gets for single endpoints (`{"climate#ahb_test": {"capabilities": {...}, "properties": {...}}}`, see
`adjust.apply_overrides`), so message variants can be tried without restarting HA.

The same test device ("AHB Test") also has `switch.ahb_test_boost` ("Test Boost") and `sensor.ahb_test_humidity`
("Test Luftfeuchte", 55 %): add the climate entity to the exposed entities and the two others with the merge label to try
merging.

## Alexa accounts
Since 0.7.0 the integration keeps the Amazon accounts that linked the skill (`aws_hass_bridge.accounts` storage). A new account
shows up as a repair issue "Neues Alexa-Konto" with a fix flow: pick the HA user (and optionally labels; empty = all exposed
entities). Until then the account sees no devices. Change or revoke an assignment under Settings > Devices & services >
aws-hass-bridge > Configure > "Alexa-Konten" (there you can also forget an account: it appears again when it links anew). The HA user is only for attribution (logbook); restrict the visible devices with labels. Labels are stored as ids (a rename does not matter); if all labels of a restriction are deleted the account sees nothing, not everything. Accounts whose user is deleted go back to pending, accounts of deactivated users are not passed to the bridge. The bridge uses the WebSocket commands `aws_hass_bridge/account` and
`aws_hass_bridge/callers` and the event `aws_hass_bridge_callers_updated`. Details: [../docs/linking.md](../docs/linking.md).
