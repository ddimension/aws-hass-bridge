# AWS Hass Bridge

**Alexa Smart Home for Home Assistant through your own Alexa skill, without making Home Assistant reachable from
the internet.** No port forwarding, no reverse proxy, no public URL, no Nabu Casa subscription.

![Supports amd64][amd64] ![Supports aarch64][aarch64]

## How it works

```
Alexa ──► Lambda (your AWS account) ──► AWS IoT Core (MQTT, mTLS) ◄── this app in Home Assistant
```

The app opens one **outbound** MQTT connection with a client certificate. No port is opened to the internet, and
the Lambda never connects to Home Assistant. Commands and state updates travel over that connection, which keeps
them fast and makes the Alexa app show changes immediately.

## Highlights

### Private and cheap
- Your own skill in your own Amazon developer account and your own AWS account: no third-party cloud in between.
- Client-certificate authentication. The app talks to Home Assistant through the Supervisor, so no extra user and no long-lived token are needed.
- Built to cost next to nothing: one Lambda and a small DynamoDB table (always-free tier), IoT Basic Ingest (no
  messaging charge). AWS IoT connection minutes cost a few cents a month (free in the first 12 months).

### Set up from the Home Assistant UI
- Sidebar panel **"Alexa Bridge"** with a step-by-step wizard. It creates the whole AWS side and the Alexa skill
  with account linking for you: no OpenTofu, no AWS CLI, no skill JSON to paste. By hand: a Login with Amazon
  security profile in the developer console, and one Amazon login whose redirect address you paste back.
- Your AWS admin key is used only in memory during setup and is never written to disk. For later Lambda updates
  the wizard creates an IAM user that may update this one Lambda and nothing else.
- Lambda code updates arrive automatically with app updates (for setups made with the wizard).
- The **Status** page checks AWS, the skill and the bridge. **Remove** deletes the skill and all AWS resources again.

### Expose devices without YAML
- The bundled integration `aws_hass_bridge` is installed and updated by the app.
- Choose what Alexa sees in the integration options: everything, or single entities, with an exclude list.
- **Alexa names come from entity aliases**, so you can use a name that works by voice without renaming anything.
- **Labels set the Alexa category** (default labels "Alexa Licht", "Alexa Lautsprecher", "Alexa Schalter"; names
  configurable); automations show up as switches.
- New entities reach Alexa without a restart. A button re-announces all devices, and an HA restart does not make devices vanish from Alexa.

### Devices that look right in the Alexa app
- **One HA device becomes one Alexa device.** Switches, sensors and battery levels of a device are merged into it
  (toggles, read-only values) instead of a dozen loose endpoints.
- **Amazon's device types**, applied by the app:
  - Air conditioners become AIR_CONDITIONER.
  - Blinds and shades get a position slider.
  - Thermostats get the correct mode and setpoint model, including heat-only thermostats in "auto", whose Alexa app page otherwise keeps loading.
- Everything else uses Home Assistant's own Alexa capability mapping: dimming, colour, locks, media players, sensors.
- **Validated before sending:** one invalid endpoint makes Alexa reject a whole discovery, so every discovery is
  checked and repaired automatically. The fixes are listed as a Home Assistant repair issue.

### Cameras with sound
- Live video and audio in the Alexa app via WebRTC.
- Two sources:
  - any WHEP server, such as go2rtc or mediamtx, with optional HTTP Basic auth;
  - an HA camera entity through Home Assistant's own go2rtc, built in or external.
- The video joins the Alexa device of the camera's HA device, so camera and motion sensor are one Alexa device.
- Sound in the Alexa app: camera option `audio_codec: opus` makes the media server send Opus, which the app plays.
- Two-way audio: with `two_way_audio` the microphone button in the Alexa app talks to the camera's speaker while
  the camera sound keeps playing (tested with go2rtc and a backchannel source). Setup: docs/bridge.md.

### Several Amazon accounts
- Household members or testers who link the skill appear as a repair issue **"New Alexa account"**. Assign each
  to an HA user, optionally limited to labels. Until then the account sees nothing.

### Monitoring
- The HA device **"AWS Hass Bridge"** has these entities:
  - connection status;
  - bridge and integration versions;
  - number of Alexa devices;
  - last Alexa request;
  - linked accounts.
- A heartbeat every minute, so an automation can notify you when the bridge goes offline.

## What you need

- Home Assistant OS or Supervised, amd64 or aarch64.
- A free **Amazon developer account** and an **AWS account** (expect a few cents a month).
- The skill stays private in development/beta. You and invited testers can use it; it is not meant for publishing.
- AWS regions: EU (eu-west-1), NA (us-east-1), FE (us-west-2). The skill language and countries are selectable.

See the **Documentation** tab for the wizard steps, all options, cameras and existing setups made with OpenTofu.

Project, issues and source code: https://github.com/ddimension/aws-hass-bridge (MIT). Status: beta.
Not affiliated with Amazon or Home Assistant / Nabu Casa.

[amd64]: https://img.shields.io/badge/amd64-yes-green.svg
[aarch64]: https://img.shields.io/badge/aarch64-yes-green.svg
