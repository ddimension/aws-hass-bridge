# Lambda

`crates/lambda` builds the binary `bootstrap` (AWS Lambda `provided.al2023`, arm64, static musl, about
1.5 MB zipped). One function serves two kinds of events. It uses no AWS SDK: `aws.rs` signs requests
itself (SigV4, tested against the AWS test vectors) and talks to DynamoDB, IoT Data and SSM over
HTTPS (reqwest with rustls on ring, one client per instance, connections are reused while warm).

## Event dispatch
| Event | Handled as |
|---|---|
| has `directive` | Alexa request |
| has `v` and `type` = `state` or `discovery` | IoT rule event (protocol messages) |
| anything else | WARN, returns `{}` |

## Alexa requests
1. **Caller.** The token is read from `directive.endpoint.scope.token`, else `payload.scope.token`, else
   `payload.grantee.token` (AcceptGrant). Key `tok#<sha256 hex of the token>` in DynamoDB gives the caller.
   On a miss the Lambda calls `https://api.amazon.com/user/profile`, maps `user_id` through the SSM `callers`
   map and caches `{caller, ttl = now + 3600}`. Unknown `user_id`: with `AUTO_APPROVE_LINKING=true` the caller is
   `acct-` + first 12 hex of SHA-256(user_id); the Lambda stores `acct#<caller>` and publishes an Account message
   (failures only warn; log "account auto-approved", no name/email), see `linking.md`. Otherwise, and for a rejected
   token: `INVALID_AUTHORIZATION_CREDENTIAL`.
2. **Cached data.** One eventually consistent `BatchGetItem` for `hb`, `discv` and `state#<endpointId>`; `disc`
   (~130 KB, 10 RCU) is kept per Lambda instance and re-read only when `discv.ver` changes
   (in parallel with the token lookup).
3. **By directive:**
   - `Alexa.Discovery/Discover`: the endpoints of `disc` whose `visibility` lists the caller (empty list without `disc`).
   - `Alexa/ReportState`: answered from `state#<endpointId>`; the cached report gets a new `messageId`, the request's
     `correlationToken` and `endpoint`. A cached `ErrorResponse` is returned the same way.
   - `Alexa.Authorization/AcceptGrant`: exchanges `payload.grant.code` at the LWA token endpoint and stores
     `grant#<caller>`. Failure: `ErrorResponse` (namespace `Alexa.Authorization`) `ACCEPT_GRANT_FAILED`.
   - everything else (control directives): the request (`id` = `messageId`, tokens redacted) is published to
     `ahb/<thing>/req/<id>` over IoT Data (QoS 1). The Lambda then polls `resp#<id>` (eventually consistent) after
     25, 50, 75, 100 ms and then every 150 ms until `RESPONSE_TIMEOUT_MS`. HA's response is returned with the request's
     original `endpoint.scope` put back.

Order of checks: stale heartbeat, endpoint not visible, then the actual work.

## Error mapping
| Situation | ErrorResponse type |
|---|---|
| no/invalid token, unknown Amazon account | `INVALID_AUTHORIZATION_CREDENTIAL` |
| heartbeat missing or older than `HEARTBEAT_MAX_AGE`; bridge `stale`, `ha_unreachable`; no response in time | `BRIDGE_UNREACHABLE` |
| endpoint not in `disc.visibility` for the caller; bridge `forbidden` | `NO_SUCH_ENDPOINT` |
| ReportState without cached state | `ENDPOINT_UNREACHABLE` |
| bridge `ha_http_*` or other error, DynamoDB/IoT failure, malformed response | `INTERNAL_ERROR` |
| unusable `messageId` (it becomes part of the MQTT topic) | `INVALID_DIRECTIVE` |
| AcceptGrant exchange failed | `ACCEPT_GRANT_FAILED` |

## IoT rule events
- **state**: `PutItem state#<endpoint_id>` (whole message plus `pk`) with `ReturnValues: ALL_OLD`. If the new report is a
  `StateReport` and there was an old item, the context properties are compared (namespace, name, instance, value;
  `timeOfSample` and `uncertaintyInMilliseconds` are ignored). For every caller in `disc.visibility[endpoint_id]` with
  a `grant#<caller>` a `ChangeReport` (cause `PHYSICAL_INTERACTION`, changed properties in the payload, the others in
  the context) is POSTed to `EVENT_GATEWAY_URL`. The stored access token is used while it is valid for at least
  60 more seconds, otherwise it is refreshed with the refresh token and written back. 202 is expected, anything else
  is logged at WARN. The first state of an endpoint (no old item) sends nothing.
- **discovery**: skipped when `discv.ver` (sha256 of the item without `ts` and `reannounce`) is unchanged (the bridge resends hourly; before 2026-12-10 `ts` was hashed too, so every hourly resend was rewritten); else
  `PutItem disc` with `ALL_OLD` (one request instead of get plus put), then `PutItem discv`. The old discovery is compared per
  caller: new or changed endpoints go into `Alexa.Discovery/AddOrUpdateReport` (batches of 15), endpoints that are no
  longer visible get one `DeleteReport` each (batched DeleteReports returned HTTP 500). The first discovery sends nothing.
  `reannounce: true` (HA button "An Alexa neu melden") skips the unchanged check and sends every visible endpoint of every
  caller as AddOrUpdateReport, also on the first discovery; removals still come only from the diff.
- If DynamoDB fails, the invocation fails and Lambda's asynchronous retry applies. Failures towards the event
  gateway or LWA are only logged.

## Configuration
Environment (set by `aws-setup apply`): `THING`, `TABLE`, `IOT_DATA_ENDPOINT`, `EVENT_GATEWAY_URL` (default
`https://api.eu.amazonalexa.com/v3/events`), `SSM_PREFIX` (default `/ahb/<thing>/`), `HEARTBEAT_MAX_AGE` (180 s), `AUTO_APPROVE_LINKING` (`true` enables; default false),
`RESPONSE_TIMEOUT_MS` (4000 if unset; infra sets 5500 so a 4 s WHEP or HA call still fits, must stay below the Lambda timeout of 7 s), `LOG_LEVEL` (`info`). `LOG_FORMAT` is ignored, logs are always JSON.
AWS credentials and region come from the Lambda runtime (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
`AWS_SESSION_TOKEN`, `AWS_REGION`).

SSM parameters (read once per cold start, on first need): `event_client_id`, `event_client_secret` (SecureString,
the skill's Alexa Skill Messaging client, not the LWA security profile), `callers` (`{"<amazon user_id>":"<caller>"}`).

## DynamoDB items
| pk | Written by | Used for |
|---|---|---|
| `hb` | IoT rule | heartbeat age |
| `disc` | Lambda | Discover, visibility, discovery diff |
| `discv` | Lambda | `{ver}`: version of `disc`, read on every request |
| `state#<endpoint_id>` | Lambda | ReportState, ChangeReport diff |
| `resp#<id>` | IoT rule | control directive responses (TTL 300 s) |
| `tok#<sha256>` | Lambda | token to caller (TTL 3600 s) |
| `acct#<caller>` | Lambda | auto-approved account: `caller`, `name`, `email`, `last_seen` (s) |
| `grant#<caller>` | Lambda | `refresh_token`, `access_token`, `expires_at` |

The Lambda keeps no state between invocations other than the HTTP client and the SSM values.

## Logging
JSON on stdout, level from `LOG_LEVEL`. Exactly one INFO line per Alexa request with `id caller ns name endpoint result ms`
(`result` is `ok` or the error type); failures also log a WARN with `reason`. IoT events log at INFO only for
discovery, at DEBUG for states. Tokens, codes, secrets and full directives are never logged.

## Cost notes
Per Alexa request: one GetItem and one BatchGetItem (eventually consistent, half an RCU per item) for
Discover/ReportState; control directives add one PutItem-free publish and about 4 to 10 GetItems for the response.
A state message costs one PutItem (1 WCU per KB). Provisioned 5 RCU / 5 WCU is enough for a household; a Discover
with many endpoints reads one large `disc` item (up to 128 KB, roughly 16 RCU once, eventually consistent). Lambda
needs 128 MB, runs about 30 ms warm for cached requests.

## Not yet supported
- Doorbell press and other event sources (`DoorbellPress`, `Alexa.DoorbellEventSource`): they would need a dedicated
  event message from the bridge and a matching event report; v1 only sends ChangeReports for property changes.
- ChangeReports for the transition to an unreachable endpoint (cached `ErrorResponse`).
