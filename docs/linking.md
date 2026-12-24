# Account linking and caller assignment (v1.5)

Goal: a new person links the skill in the Alexa app and gets a working channel immediately, but sees
**no devices** until an HA admin assigns the Amazon account to an HA user in Home Assistant.

## Why automatic acceptance is safe
While the skill is **not published** (development stage), only members of the Amazon developer account
(Developer Console → Settings → User Permissions) and invited beta testers can enable and link it; Amazon
enforces that before any request reaches us. Even with a published skill nobody sees devices without an
assignment in HA. `auto_approve_linking` is still off by default; turn it on only for unpublished skills.

## Caller ids
- **Configured callers** (SSM `callers` map Amazon user id → name, bridge `[callers.<name>]`): unchanged, e.g. `alice`.
- **Linked callers** (auto-approved): `acct-` + first 12 hex chars of SHA-256 of the Amazon `user_id`, e.g.
  `acct-3f9a1c0b7d2e`. Deterministic, short, no account id in keys and logs. Configured callers win.

## Flow
1. Linking: Alexa sends `AcceptGrant` (and later directives) with the LWA token. The Lambda resolves the profile
   (`https://api.amazon.com/user/profile`, scope `profile:user_id` → `user_id` only; LWA rejected `profile` for this security profile on 2026-12-10, so name/email are usually absent and HA shows the caller id).
2. `user_id` in SSM `callers` → that caller (as today). Else, with `AUTO_APPROVE_LINKING=true`, caller =
   `acct-…`; the Lambda stores `acct#<caller>` `{caller, name, email, last_seen}` and publishes an **Account**
   message to the bridge. Else `INVALID_AUTHORIZATION_CREDENTIAL` (as today).
3. The token cache (`tok#…`, 1 h) and the grant (`grant#<caller>`) work as for configured callers.
4. Discover for an unassigned caller returns no endpoints (it is not in `visibility`); directives give
   `NO_SUCH_ENDPOINT`.
5. The bridge forwards the Account message to the integration (`aws_hass_bridge/account`). HA shows a repair issue
   "Neues Alexa-Konto: <name> (<email>)" with a fix flow: HA user (required), labels (optional, default: all
   exposed entities).
6. On assignment the integration fires the HA event `aws_hass_bridge_callers_updated`. The bridge reloads the
   assigned callers (`aws_hass_bridge/callers`), recomputes visibility and re-sends Discovery; the Lambda then sends
   `AddOrUpdateReport` for the new caller (existing per-caller discovery diff). Devices appear without a new search.
7. The HA user is only for attribution (logbook/context); visibility is restricted by labels. Revoke in the integration options: the account goes back to "pending"; next Discovery drops it from
   `visibility`; the Lambda sends `DeleteReport`s.

## Protocol additions (version 1, new message type)
### Account (Lambda → bridge), topic `ahb/{thing}/req/acct-<caller>`
```json
{"v":1,"type":"account","caller":"acct-3f9a1c0b7d2e","name":"Bob","email":"b@example.org","ts":1765300000000}
```
`name`/`email` may be absent. Sent on every profile resolution of an unknown, auto-approved account (at most
about once per hour per token because of the token cache); receivers deduplicate.

### HA WebSocket commands (bridge → integration, admin)
```json
{"type":"aws_hass_bridge/account","account":{"caller":"acct-…","name":"Bob","email":"…"}}  // -> null
{"type":"aws_hass_bridge/callers"}  // -> {"callers":{"acct-…":{"user_id":"<HA user id>","labels":null,"name":"Bob"}}}
```
`labels`: `null` = all exposed entities, else a list of label **names** (as in `[callers.x] labels`); `[]` = a
restriction whose labels were all deleted (the account sees nothing). The integration stores label ids and resolves
them to names per request. Accounts whose HA user is deleted or deactivated are not listed.
HA event `aws_hass_bridge_callers_updated` (no data): the bridge subscribes and reloads `callers`. It is fired on
assignment, revoke, forget, label registry changes, user removal/update and at the end of the integration setup.
On connect the bridge loads `callers` **before** its first discovery and retries for up to 120 s while the
integration answers `not_loaded` (HA accepts WebSocket connections before custom integrations are set up);
without that, the first discovery after an HA restart withdrew every linked caller's devices (2026-12-10).
A failing reload later keeps the previous set.

## Components
- **Lambda**: env `AUTO_APPROVE_LINKING` (`true`/`false`, default false); resolve_caller as above;
  publish Account; `acct#` item.
- **Infra**: skill account linking scope stays `profile:user_id` (`profile` was rejected by LWA); variable `auto_approve_linking`
  (default false; home: true) → Lambda env.
- **Bridge**: handle Account (forward, websocket mode only); effective callers = config callers ∪ integration
  callers (config wins); integration callers carry their HA `user_id` directly; reload on connect and on the
  event; re-run discovery when they change.
- **Integration**: `Store` `aws_hass_bridge.accounts` `{caller: {name, email, first_seen, status:
  "pending"|"assigned", user_id, label_ids}}` (0.7.0 stored names as `labels`, migrated to ids on load); repair issue per pending account with fix flow; options step
  "Alexa-Konten" (assign, change, revoke, forget; deleting the HA user revokes to pending); the two WebSocket commands; the event.
