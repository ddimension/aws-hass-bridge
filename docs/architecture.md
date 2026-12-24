# Architecture

aws-hass-bridge connects an Alexa Smart Home skill to a Home Assistant (HA) instance
**without any inbound access to HA**. HA keeps doing all Alexa capability mapping through its
own Alexa code, reached either through the YAML `alexa: smart_home:` integration (HTTP, default) or through the
optional `aws_hass_bridge` custom integration (WebSocket); this project only transports messages and caches state.

```
Alexa ──► Lambda (Rust, arm64) ──┬─ Discover / ReportState ──► DynamoDB (cache)
              ▲                  └─ other directives ──► IoT Core (HTTPS publish) ──MQTT──► bridge
              │                                                                          │
              └──── response: DynamoDB item  ◄── IoT Rule (Basic Ingest) ◄───────────────┘
bridge ──HTTP keep-alive──► HA /api/alexa/smart_home      (directives, ReportState, Discover; ha.api = "http")
bridge ──WebSocket────────► HA /api/websocket             (state_changed, registry changes, labels;
                                                           plus aws_hass_bridge/directive when ha.api = "websocket")
bridge ──Basic Ingest─────► IoT Rules ──► Lambda (state, discovery) ──► Alexa Event Gateway
```

## Components
| Component | Runs | Role |
|---|---|---|
| `crates/protocol` | library | Topic names, message envelopes, versioning. Shared by bridge and Lambda. |
| `crates/bridge` | container next to HA (static binary, `FROM scratch`) | Outbound MQTT (mTLS) to AWS IoT Core; WebSocket + HTTP to HA; exposure filter by HA label; per-caller HA tokens; state/discovery publishing; heartbeat. Helper subcommands: `keygen`, `smapi-login`, `ha-setup`, `doctor`. |
| `crates/lambda` | AWS Lambda `provided.al2023`, arm64 | Skill endpoint. Caller check via Login with Amazon (LWA). Answers Discover/ReportState from cache, forwards other directives to the bridge, handles AcceptGrant, sends ChangeReport / AddOrUpdateReport / DeleteReport. Also invoked by IoT Rules for state and discovery updates. |
| `ha-integration/` | HA custom integration `aws_hass_bridge` (optional) | Answers `aws_hass_bridge/directive` WebSocket commands with HA's Alexa smart-home handler (`alexa.smart_home.async_handle_message`). Exposure by label, names by entity aliases, display categories by labels; no YAML. Registers no HTTP view. |
| `addon/` | Home Assistant add-on | Runs the bridge on the HA host; Ingress setup wizard (`aws-setup`, `skill`) creates the IoT thing/cert/policy/rules, DynamoDB, Lambda, SSM parameters and the skill via SMAPI. |

## Design rules
- **HA is the source of truth** for Alexa payloads. The bridge never builds Alexa capability JSON itself; it calls HA (`Discover`, `ReportState`, directives) and forwards the result.
- **No inbound connections** to HA. The only network paths are bridge → IoT Core (8883, mTLS) and bridge → HA (local).
- **Cost first**: one Lambda function, DynamoDB provisioned 5 RCU / 5 WCU (always-free tier), IoT Basic Ingest (no messaging charge), SSM Standard parameters (free), logs at WARN plus one INFO line per request, 7 days retention, Lambda platform logs (START/END/REPORT) off.
- **Callers**: every Alexa request carries an LWA token of a linked Amazon account. The Lambda maps the Amazon `user_id` to a configured caller name (e.g. `alice`, `bob`); unknown accounts are rejected. The bridge executes requests with that caller's own HA token, so the HA logbook shows the real person. Smart Home directives carry no Echo device id or voice profile, so attribution is per Amazon account.
- **Exposure**: an entity is exposed if it has the HA label `Alexa Skill` (configurable) and is not on the hard deny list. Per caller, an optional label set restricts the visible entities further. In `http` mode HA's own `alexa: smart_home: filter:` must include at least these entities (recommended: broad `include_domains`); in `websocket` mode the integration exposes entities by the same label, so no YAML filter exists.
- **Logging**: `tracing` with structured fields, text or JSON (`LOG_FORMAT`), level via `RUST_LOG`. Every request carries one id end-to-end: Alexa `messageId` → MQTT request id → log lines in Lambda and bridge. Secrets (tokens, keys, certificates, refresh tokens) are never logged.

## Lambda is stateless
The Lambda keeps no state in memory. Everything cached (states, discovery, token→caller, grants,
responses) lives in DynamoDB and is shared by all instances. Per instance it only reuses SDK/HTTP
clients (a warm instance reuses its TLS connections) and reads its SSM configuration once at cold start.

## Failure behaviour
| Situation | Alexa receives |
|---|---|
| Heartbeat older than `HEARTBEAT_MAX_AGE` (default 180 s) | `ErrorResponse` `BRIDGE_UNREACHABLE` |
| No cached state for the endpoint, or HA reports it unavailable | `ErrorResponse` `ENDPOINT_UNREACHABLE` (as cached from HA) |
| Directive response not received within `RESPONSE_TIMEOUT` (default 4 s) | `ErrorResponse` `BRIDGE_UNREACHABLE` |
| Unknown Amazon account | `ErrorResponse` `INVALID_AUTHORIZATION_CREDENTIAL` |
| Endpoint not visible to caller | `ErrorResponse` `NO_SUCH_ENDPOINT` |
| Internal error | `ErrorResponse` `INTERNAL_ERROR` |

See [protocol.md](protocol.md) for topics and message formats.
