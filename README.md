# aws-hass-bridge

Connects an Alexa Smart Home skill to a Home Assistant instance without any inbound access to
Home Assistant: a small Rust Lambda talks to Alexa, and an outbound-only bridge next to Home
Assistant relays messages through AWS IoT Core.

This project is not affiliated with, endorsed by or sponsored by Amazon or Home Assistant.
Alexa, AWS and Home Assistant are trademarks of their respective owners.

**Status: work in progress.** The protocol crate, the bridge (daemon plus the helper subcommands
`keygen`, `ha-setup`, `doctor`, `smapi-login`) and the Lambda exist. Cameras via WebRTC/WHEP (v1.1) work in the Alexa app on the home Wi-Fi (mediamtx); Fire TV and mobile data are not tested yet. The AWS resources and the skill are
created by the bridge itself (`aws-setup`, `skill`; also from the add-on's setup wizard, see
[docs/aws-setup.md](docs/aws-setup.md) and [docs/skill-setup.md](docs/skill-setup.md)).

Optional: the HA custom integration [`aws_hass_bridge`](ha-integration/README.md) with `ha.api = "websocket"` replaces
the YAML `alexa:` block; entities, names and categories are managed with HA labels and aliases in the UI.

## Documentation
- [Setup, end to end](docs/setup.md) · [Roadmap](docs/roadmap.md) · Privacy policy template ([en](docs/privacy-policy.en.md), [de](docs/privacy-policy.de.md))
- [Architecture](docs/architecture.md)
- [Home Assistant add-on](docs/addon.md): add the repository `https://github.com/ddimension/aws-hass-bridge` in the add-on store
- [AWS provisioning without OpenTofu (`aws-setup`)](docs/aws-setup.md) · [Alexa skill setup (`skill`)](docs/skill-setup.md)
- [Bridge: CLI, configuration, HA permissions](docs/bridge.md)
- [Lambda: behaviour, configuration, DynamoDB items](docs/lambda.md)
- [Protocol v1](docs/protocol.md)
- [Development](docs/development.md)

## Build
```
make lint test      # checks
make bridge         # static binaries into dist/
make lambda         # dist/lambda.zip
make image          # container image
```
See [docs/development.md](docs/development.md) for building into an external directory.

## Layout
- `crates/protocol`: shared wire protocol (`ahb-protocol`)
- `crates/bridge`: bridge binary `aws-hass-bridge`
- `addon/`, `repository.yaml`: Home Assistant add-on repository (images built by `.github/workflows/release.yml`)
- `ha-integration/`: optional HA custom integration `aws_hass_bridge` (HACS-ready)
- `crates/lambda`: Lambda binary `bootstrap`
- `docs/`: architecture, bridge, lambda, protocol, development
- `config.example.toml`: bridge configuration template

## License

MIT, see [LICENSE](LICENSE).
