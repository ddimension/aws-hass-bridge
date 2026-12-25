# [Beta] AWS Hass Bridge: your own Alexa Smart Home skill for Home Assistant, no inbound access, no Nabu Casa

**AWS Hass Bridge** connects Home Assistant to Alexa through a private Smart Home skill in **your own** Amazon
and AWS accounts. Home Assistant never has to be reachable from the internet: no port forwarding, no reverse
proxy, no public URL, no Nabu Casa subscription. It ships as a Home Assistant **app** (add-on) with a setup
wizard, plus a custom integration that the app installs for you.

[![Add repository](https://my.home-assistant.io/badges/supervisor_add_addon_repository.svg)](https://my.home-assistant.io/redirect/supervisor_add_addon_repository/?repository_url=https%3A%2F%2Fgithub.com%2Fddimension%2Faws-hass-bridge)

GitHub: https://github.com/ddimension/aws-hass-bridge (MIT, Rust + Python)

## Why another Alexa integration?

The built-in `alexa: smart_home:` needs Home Assistant reachable from Amazon's Lambda (public HTTPS endpoint)
and a lot of YAML. AWS Hass Bridge turns that around:

```
Alexa ──► Lambda (your AWS account) ──► AWS IoT Core (MQTT, mTLS) ◄── bridge app in Home Assistant
```

The bridge only opens an **outbound** MQTT connection with a client certificate. No port is opened to the
internet, and the Lambda never talks to Home Assistant directly.

## Highlights

**No exposure, low cost**
- Outbound-only connection, client-certificate authentication, nothing to open in your router.
- Built to cost next to nothing: Lambda and DynamoDB in the always-free tier, IoT Basic Ingest; IoT connection minutes cost a few cents a month.
- Fast: Alexa commands and state reports go through a persistent MQTT link, no cold HTTP round trip into your home.

**Setup in the HA UI**
- Ingress panel "Alexa Bridge" with a wizard: it creates the AWS side (IoT thing, certificate, DynamoDB,
  Lambda, a minimal IAM user for Lambda updates) and the Alexa skill (via the Skill Management API, including
  account linking).
- Your AWS admin key is used only in memory during setup and never stored.
- Lambda updates are applied automatically when the app updates.
- A status check ("doctor") in the panel.

**Exposure and naming without YAML**
- Choose entities in the integration options: everything, or pick single entities, with an exclude list.
- The Alexa name is the entity's first **alias**, so you can give Alexa a name that works by voice without renaming the entity.
- Labels set the Alexa category (light, speaker, switch). Automations show up as switches.
- New entities reach Alexa without a restart. A button re-announces all devices, and a Home Assistant restart
  does not make devices disappear in Alexa.

**Devices that look right in the Alexa app**
- **One HA device = one Alexa device.** Switches, sensors and battery levels of a device are merged into a
  single Alexa device (toggles, read-only values) instead of a dozen loose endpoints.
- Device templates follow Amazon's types:
  - Air conditioners become AIR_CONDITIONER.
  - Blinds and shades get a position slider.
  - Everything else uses Home Assistant's own Alexa capability mapping (dimming, colour, locks, media players, ...), so nothing has to be reimplemented.
  - Thermostats get the right mode and setpoint model, including heat-only thermostats in "auto", which otherwise make the Alexa app spin.
- Every discovery is **validated and auto-repaired** before it is sent, because a single invalid endpoint makes
  Alexa reject the whole update. Fixes are listed as a Home Assistant repair issue.
- Proactive state reports: the Alexa app shows changes immediately.

**Cameras**
- Live video and audio in the Alexa app via WebRTC (tested in the app; Echo Show / Fire TV not tested yet).
- Two sources: any WHEP server (go2rtc, mediamtx; HTTP Basic auth supported), or an HA camera entity through
  Home Assistant's own go2rtc, either the built-in one or an external server.
- The video is attached to the Alexa device of the camera's HA device, so camera and motion sensor are one Alexa device.
- Sound: with `audio_codec: opus` the media server sends Opus, which the Alexa app plays. Two-way audio: the Alexa app microphone talks to the camera's speaker (tested with go2rtc and a backchannel source).

**Several Amazon accounts**
- Anyone who links the skill (household members, beta testers) shows up as a repair issue "New Alexa account".
  You assign the account to an HA user and optionally restrict it to labels. Until then it sees nothing.

**Monitoring**
- An HA device "AWS Hass Bridge" with entities:
  - connection status;
  - versions;
  - number of Alexa devices;
  - last Alexa request;
  - linked accounts.
- A heartbeat every minute, so a simple automation can notify you when the bridge goes offline.

## What you need

- Home Assistant OS or Supervised (for the app), amd64 or aarch64.
- An **AWS account** (a few cents a month) and an **Amazon developer account** (free).
- The skill stays private in development/beta. That is fine for your household: you and invited beta testers can use it. It is not meant for certification or publishing.
- Regions: EU (eu-west-1), NA (us-east-1) and FE (us-west-2). The skill locale can be set; tested with de-DE.

## Status

Beta. It has run our house since December 2026 with about 45 devices, including thermostats, ACs, lights,
covers, sensors and three cameras. Not tested yet: cameras on Echo Show / Fire TV, cameras over mobile data, colour lights.
Feedback, issues and pull requests are welcome on GitHub.

Not affiliated with Amazon or Home Assistant / Nabu Casa.
