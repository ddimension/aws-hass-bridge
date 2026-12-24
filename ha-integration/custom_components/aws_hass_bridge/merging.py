"""HA-facing glue for merged endpoints; the pure logic is in `merge.py`.

How the secondaries' capabilities are obtained: a separate, internal Discover directive goes through
HA's own `smart_home.async_handle_message` (smart_home.py:213) while `BridgeAlexaConfig.should_expose`
also accepts the secondaries (context variable in alexa_config.py). HA's `alexa/entities.py:async_get_entities`
(which `async_api_discovery` calls, smart_home.py:263ff) then builds the `AlexaEntity` objects of those
entities exactly as for exposed ones. The result is not sent anywhere; `merge.merge_endpoint` folds it into
the primary endpoint. ReportState of a secondary also goes through HA; numeric sensors that HA does not map
are read from the state machine.
"""

from __future__ import annotations

import logging
from typing import Any
import uuid

from homeassistant.core import Context, HomeAssistant
from homeassistant.helpers import entity_registry as er

from . import merge

_LOGGER = logging.getLogger(__name__)

# Merge plan per primary entity, as the last Discover decided it. ReportState uses it instead of two
# internal full Discovers per request (the Alexa app fires ~50 ReportStates at once). Rebuilt on Discover.
# Value: (secondary entity ids the plan was built for, plan); a changed set makes the plan stale.
_PLANS: dict[str, tuple[frozenset[str], list[dict[str, Any]]]] = {}


def _scope() -> dict[str, str]:
    return {"type": "BearerToken", "token": "ahb-internal"}


def _discover_directive() -> dict[str, Any]:
    return {
        "header": {
            "namespace": "Alexa.Discovery", "name": "Discover",
            "payloadVersion": "3", "messageId": str(uuid.uuid4()),
        },
        "payload": {"scope": _scope()},
    }


def _report_directive(entity_id: str) -> dict[str, Any]:
    return {
        "header": {
            "namespace": "Alexa", "name": "ReportState", "payloadVersion": "3",
            "messageId": str(uuid.uuid4()), "correlationToken": str(uuid.uuid4()),
        },
        "endpoint": {"endpointId": merge.entity_to_endpoint(entity_id), "scope": _scope(), "cookie": {}},
        "payload": {},
    }


async def _handle(hass: HomeAssistant, config: Any, smart_home: Any, directive: dict[str, Any],
                  context: Context, extra: set[str]) -> Any:
    token = config.with_extra_exposed(frozenset(extra))
    try:
        return await smart_home.async_handle_message(
            hass, config, {"directive": directive}, context=context, enabled=True
        )
    finally:
        config.reset_extra_exposed(token)


async def _discover(hass: HomeAssistant, config: Any, smart_home: Any, context: Context,
                    entity_ids: set[str]) -> dict[str, dict[str, Any]]:
    """Alexa endpoints (by endpointId) HA builds for `entity_ids`, via an internal Discover."""
    response = await _handle(hass, config, smart_home, _discover_directive(), context, entity_ids)
    try:
        endpoints = response["event"]["payload"]["endpoints"]
    except (KeyError, TypeError):
        return {}
    wanted = {merge.entity_to_endpoint(e) for e in entity_ids}
    return {ep["endpointId"]: ep for ep in endpoints if ep.get("endpointId") in wanted}


def _secondary_inputs(hass: HomeAssistant, config: Any, entity_ids: list[str],
                      found: dict[str, dict[str, Any]]) -> list[dict[str, Any]]:
    out = []
    for eid in entity_ids:
        state = hass.states.get(eid)
        conf = config.entity_conf(eid)
        # alias, else the entity's own name (without the device name HA puts in front), else state name
        entry = er.async_get(hass).async_get(eid)  # entity_registry.py:1409
        own = (entry.name or entry.original_name) if entry else None
        name = conf.get("name") or (own if isinstance(own, str) else None) or (state.name if state else None)
        out.append({
            "entity_id": eid,
            "endpoint": found.get(merge.entity_to_endpoint(eid)),
            "name": name,
            "state": state.state if state else None,
            "unit": state.attributes.get("unit_of_measurement") if state else None,
        })
    return out


async def merge_response(hass: HomeAssistant, config: Any, smart_home: Any, response: Any,
                         context: Context) -> Any:
    """Discover: merge secondaries into their primaries. Others: append the secondaries' properties."""
    if not isinstance(response, dict):
        return response
    groups = config.merge_groups()
    if not groups:
        return response
    event = response.get("event")
    if not isinstance(event, dict):
        return response
    locale = config.locale or "en-US"
    payload = event.get("payload")
    if isinstance(payload, dict) and isinstance(payload.get("endpoints"), list):
        primaries = [
            ep for ep in payload["endpoints"]
            if isinstance(ep, dict) and merge.endpoint_to_entity(str(ep.get("endpointId"))) in groups
        ]
        if not primaries:
            return response
        wanted = {s for ep in primaries for s in groups[merge.endpoint_to_entity(ep["endpointId"])]}
        found = await _discover(hass, config, smart_home, context, wanted)
        _PLANS.clear()
        for i, ep in enumerate(payload["endpoints"]):
            if ep not in primaries:
                continue
            primary_eid = merge.endpoint_to_entity(ep["endpointId"])
            secs = groups[primary_eid]
            try:
                merged, plan = merge.merge_endpoint(ep, _secondary_inputs(hass, config, secs, found), locale)
            except Exception:  # noqa: BLE001
                _LOGGER.exception("merging into %s failed, keeping the unmerged endpoint", ep.get("endpointId"))
                _PLANS.pop(primary_eid, None)
                continue
            _PLANS[primary_eid] = (frozenset(secs), plan)
            payload["endpoints"][i] = merged
            _LOGGER.debug("merged %s into %s", [p["entity_id"] for p in plan], ep["endpointId"])
        return response
    eid = merge.response_endpoint_id(response)
    if eid is None or merge.is_error(response):
        return response
    primary = merge.endpoint_to_entity(eid)
    secs = groups.get(primary)
    context_part = response.get("context")
    if not secs or not isinstance(context_part, dict) or not isinstance(context_part.get("properties"), list):
        return response
    cached = _PLANS.get(primary)
    if cached is None or cached[0] != frozenset(secs):
        try:
            found = await _discover(hass, config, smart_home, context, set(secs))
            plan = await _plan(hass, config, smart_home, context, primary, secs, found, locale)
        except Exception:  # noqa: BLE001
            _LOGGER.exception("merge plan for %s failed, answering without merged state", primary)
            return response
        _PLANS[primary] = (frozenset(secs), plan)
    else:
        plan = cached[1]
    inputs: dict[str, dict[str, Any]] = {}
    for entry in plan:
        sid = entry["entity_id"]
        state = hass.states.get(sid)
        data: dict[str, Any] = {"state": state.state if state else None, "properties": None}
        if not entry["range"]:
            report = await _handle(hass, config, smart_home, _report_directive(sid), context, {sid})
            if isinstance(report, dict) and not merge.is_error(report):
                data["properties"] = (report.get("context") or {}).get("properties")
        inputs[sid] = data
    return merge.merge_response_state(response, plan, inputs)


async def _plan(hass: HomeAssistant, config: Any, smart_home: Any, context: Context, primary: str,
                secs: list[str], found: dict[str, dict[str, Any]], locale: str) -> list[dict[str, Any]]:
    """Merge plan as Discover decides it: repeat the merge against the primary's own Discover endpoint."""
    discovered = await _discover(hass, config, smart_home, context, {primary})
    primary_ep = discovered.get(merge.entity_to_endpoint(primary))
    if primary_ep is None:
        return []
    _, plan = merge.merge_endpoint(primary_ep, _secondary_inputs(hass, config, secs, found), locale)
    return plan


async def handle_routed(hass: HomeAssistant, config: Any, smart_home: Any, directive: dict[str, Any],
                        route: dict[str, Any], context: Context, run: Any) -> dict[str, Any]:
    """Directive for a merged secondary: run it on the secondary, answer with the primary's merged state.

    `run(directive)` processes a directive for the primary through the normal pipeline (incl. merge).
    """
    eid = directive["endpoint"]["endpointId"]
    secondary = route["entity_id"]
    if secondary not in config.merge_groups().get(merge.endpoint_to_entity(eid), []):
        return merge.error_response(directive, "NO_SUCH_ENDPOINT", f"{secondary} is not merged into {eid}")
    if route["error"]:
        return merge.error_response(directive, *route["error"])
    response = await _handle(hass, config, smart_home, route["directive"], context, {secondary})
    if not isinstance(response, dict) or merge.is_error(response):
        return merge.retarget_response(response, directive["endpoint"]) if isinstance(response, dict) else response
    report = await run(merge.report_state_directive(directive))
    return merge.as_control_response(report, directive)


DEVICE_COOKIE = "ahb_device"


def tag_devices(hass: HomeAssistant, response: Any) -> Any:
    """Discover: put the HA device id into each endpoint's cookie (`ahb_device`), so the bridge can attach
    its own cameras (config `ha_entity`) to the Alexa device of that entity's HA device."""
    try:
        endpoints = response["event"]["payload"]["endpoints"]
    except (KeyError, TypeError):
        return response
    ents = er.async_get(hass)
    for ep in endpoints:
        if not isinstance(ep, dict):
            continue
        entry = ents.async_get(merge.endpoint_to_entity(str(ep.get("endpointId"))))
        if entry and entry.device_id:
            cookie = ep.get("cookie") if isinstance(ep.get("cookie"), dict) else {}
            cookie[DEVICE_COOKIE] = str(entry.device_id)
            ep["cookie"] = cookie
    return response
