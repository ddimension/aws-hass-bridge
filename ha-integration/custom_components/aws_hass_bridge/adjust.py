"""Post-processing of HA's Alexa responses (pure Python, no Home Assistant imports).

Thermostats: HA adds `Alexa.PowerController` to climate entities. With it, the Alexa app's
thermostat page never finished loading (its thermostat feature stayed without properties), so it is
removed from THERMOSTAT endpoints in Discover responses and from their state reports. Turning a
thermostat off then goes through `thermostatMode = OFF`, as Amazon's thermostat model intends.

AUTO: with only `targetSetpoint` the app page hangs in AUTO as well. Heat-only thermostats therefore
declare lowerSetpoint/upperSetpoint and report both (equal to HA's target) while in AUTO. Alexa keeps
the setpoint kind from when the endpoint was first added: endpoints that existed before must be
forgotten in Alexa and added again.
"""

from __future__ import annotations

from typing import Any

POWER = "Alexa.PowerController"
THERMOSTAT = "THERMOSTAT"


def _is_thermostat_id(endpoint_id: Any) -> bool:
    return isinstance(endpoint_id, str) and endpoint_id.startswith("climate#")


def strip_thermostat_power(response: Any) -> Any:
    """Remove PowerController from thermostat endpoints; returns the (mutated) response."""
    if not isinstance(response, dict):
        return response
    event = response.get("event")
    if not isinstance(event, dict):
        return response
    payload = event.get("payload")
    if isinstance(payload, dict) and isinstance(payload.get("endpoints"), list):
        for ep in payload["endpoints"]:
            if isinstance(ep, dict) and THERMOSTAT in (ep.get("displayCategories") or []):
                ep["capabilities"] = [
                    c for c in ep.get("capabilities") or [] if c.get("interface") != POWER
                ]
    endpoint = event.get("endpoint")
    context = response.get("context")
    if (
        isinstance(endpoint, dict)
        and _is_thermostat_id(endpoint.get("endpointId"))
        and isinstance(context, dict)
        and isinstance(context.get("properties"), list)
    ):
        context["properties"] = [
            p for p in context["properties"] if p.get("namespace") != POWER
        ]
    return response


def apply_overrides(response: Any, overrides: Any) -> Any:
    """Test hook: patch what Alexa gets for single endpoints (file `aws_hass_bridge_test.json`).

    `overrides` maps an endpoint id (`climate#ahb_test`) to
      {"capabilities": {"<interface>": {<keys merged into the capability>} | null (remove)},
       "properties":   {"<name>" or "<namespace>:<name>": <value> | null (remove)}}
    Capabilities apply to Discover responses, properties to `context.properties` of that endpoint's
    reports and responses (unknown names are added, namespace default Alexa.ThermostatController).
    """
    if not isinstance(response, dict) or not isinstance(overrides, dict) or not overrides:
        return response
    event = response.get("event")
    if not isinstance(event, dict):
        return response
    payload = event.get("payload")
    if isinstance(payload, dict) and isinstance(payload.get("endpoints"), list):
        for ep in payload["endpoints"]:
            patch = (overrides.get(ep.get("endpointId")) or {}).get("capabilities")
            if not isinstance(patch, dict):
                continue
            caps = []
            seen = set()
            for c in ep.get("capabilities") or []:
                name = c.get("interface")
                seen.add(name)
                if name in patch:
                    if patch[name] is None:
                        continue
                    c = {**c, **patch[name]}
                caps.append(c)
            for name, extra in patch.items():
                if name not in seen and isinstance(extra, dict):
                    caps.append({"type": "AlexaInterface", "interface": name, "version": "3", **extra})
            ep["capabilities"] = caps
    endpoint = event.get("endpoint")
    context = response.get("context")
    if isinstance(endpoint, dict) and isinstance(context, dict):
        patch = (overrides.get(endpoint.get("endpointId")) or {}).get("properties")
        props = context.get("properties")
        if isinstance(patch, dict) and isinstance(props, list):
            template = next((p for p in props if isinstance(p, dict)), {})
            for key, value in patch.items():
                ns, _, name = key.rpartition(":")
                ns = ns or TC_NS
                old = next((p for p in props if p.get("name") == name and (":" not in key or p.get("namespace") == ns)), None)
                if value is None:
                    if old is not None:
                        props.remove(old)
                elif old is not None:
                    old["value"] = value
                else:
                    props.append({
                        "namespace": ns, "name": name, "value": value,
                        "timeOfSample": template.get("timeOfSample"),
                        "uncertaintyInMilliseconds": template.get("uncertaintyInMilliseconds", 0),
                    })
    return response


TC = "Alexa.ThermostatController"
TC_NS = TC
DUAL = ("lowerSetpoint", "upperSetpoint")


def declare_dual_setpoints(response: Any, heat_only: Any) -> Any:
    """Discover: heat-only thermostats also list lowerSetpoint/upperSetpoint (used in AUTO)."""
    try:
        endpoints = response["event"]["payload"]["endpoints"]
    except (KeyError, TypeError):
        return response
    if not isinstance(endpoints, list):
        return response
    for ep in endpoints:
        eid = ep.get("endpointId") if isinstance(ep, dict) else None
        if not _is_thermostat_id(eid) or not heat_only(eid.replace("#", ".", 1)):
            continue
        for c in ep.get("capabilities") or []:
            if c.get("interface") != TC:
                continue
            supported = c.setdefault("properties", {}).setdefault("supported", [])
            names = {p.get("name") for p in supported}
            supported.extend({"name": n} for n in DUAL if n not in names)
    return response


def report_auto_dual(response: Any, heat_only: Any) -> Any:
    """In AUTO, heat-only thermostats report lower = upper = HA's target instead of targetSetpoint.

    Amazon pairs AUTO with lower/upper setpoints; with only targetSetpoint the Alexa app's
    thermostat page never finished loading.
    """
    if not isinstance(response, dict):
        return response
    event, context = response.get("event"), response.get("context")
    if not isinstance(event, dict) or not isinstance(context, dict):
        return response
    endpoint = event.get("endpoint")
    if not isinstance(endpoint, dict) or not _is_thermostat_id(endpoint.get("endpointId")):
        return response
    props = context.get("properties")
    if not isinstance(props, list):
        return response
    mode = next((p for p in props if isinstance(p, dict) and p.get("namespace") == TC
                 and p.get("name") == "thermostatMode"), None)
    target = next((p for p in props if isinstance(p, dict) and p.get("namespace") == TC
                   and p.get("name") == "targetSetpoint"), None)
    if mode is None or target is None or mode.get("value") != "AUTO":
        return response
    if not heat_only(endpoint["endpointId"].replace("#", ".", 1)):
        return response
    props.remove(target)
    for n in DUAL:
        props.append({**target, "name": n})
    return response


def single_setpoint_directive(directive: Any, heat_only: Any, current: Any) -> Any:
    """SetTargetTemperature with lower/upper for a heat-only thermostat → targetSetpoint.

    The value that differs from the current target wins (the user moved that one); else lower.
    `current(entity_id)` returns HA's current target temperature or None.
    """
    try:
        header, payload = directive["header"], directive["payload"]
        eid = directive["endpoint"]["endpointId"]
    except (KeyError, TypeError):
        return directive
    if (
        header.get("namespace") != TC
        or header.get("name") != "SetTargetTemperature"
        or "targetSetpoint" in payload
        or not _is_thermostat_id(eid)
        or not heat_only(eid.replace("#", ".", 1))
    ):
        return directive
    low, high = payload.get("lowerSetpoint"), payload.get("upperSetpoint")
    if not low and not high:
        return directive
    cur = current(eid.replace("#", ".", 1))
    pick = low or high
    if low and high and cur is not None and low.get("value") == cur:
        pick = high
    new_payload = {k: v for k, v in payload.items() if k not in DUAL}
    new_payload["targetSetpoint"] = pick
    return {**directive, "payload": new_payload}


AC = "AIR_CONDITIONER"
BLINDS = ("INTERIOR_BLIND", "EXTERIOR_BLIND")
RANGE = "Alexa.RangeController"
HA_COVER_POSITION = "cover.position"  # HA alexa/capabilities.py: AlexaRangeController instance for covers
BLIND_LIFT = "Blind.Lift"  # Amazon's blinds template


def _endpoints(response: Any) -> list[dict[str, Any]]:
    try:
        eps = response["event"]["payload"]["endpoints"]
    except (KeyError, TypeError):
        return []
    return [e for e in eps if isinstance(e, dict)] if isinstance(eps, list) else []


def _report(response: Any) -> tuple[str | None, list[dict[str, Any]] | None]:
    """(endpoint id, context properties) of a state/control response, else (None, None)."""
    if not isinstance(response, dict):
        return None, None
    endpoint = (response.get("event") or {}).get("endpoint") if isinstance(response.get("event"), dict) else None
    props = (response.get("context") or {}).get("properties") if isinstance(response.get("context"), dict) else None
    eid = endpoint.get("endpointId") if isinstance(endpoint, dict) else None
    return (eid if isinstance(eid, str) else None), (props if isinstance(props, list) else None)


def ac_category(response: Any, heat_only: Any) -> Any:
    """Climate devices that can cool: display category AIR_CONDITIONER (Amazon's template) instead of THERMOSTAT."""
    for ep in _endpoints(response):
        eid = str(ep.get("endpointId") or "")
        if eid.startswith("climate#") and THERMOSTAT in (ep.get("displayCategories") or []):
            if not heat_only(eid.replace("#", ".", 1)):
                ep["displayCategories"] = [AC]
    return response


def blinds_as_template(response: Any) -> Any:
    """Covers per Amazon's blinds template: position = RangeController `Blind.Lift`, no PowerController."""
    for ep in _endpoints(response):
        if not any(c in BLINDS for c in ep.get("displayCategories") or []):
            continue
        caps = []
        for cap in ep.get("capabilities") or []:
            if cap.get("interface") == POWER:
                continue
            if cap.get("interface") == RANGE and cap.get("instance") == HA_COVER_POSITION:
                cap = dict(cap, instance=BLIND_LIFT)
            caps.append(cap)
        ep["capabilities"] = caps
    eid, props = _report(response)
    if eid is not None and eid.startswith("cover#") and props is not None:
        out = []
        for p in props:
            if p.get("namespace") == POWER:
                continue
            if p.get("namespace") == RANGE and p.get("instance") == HA_COVER_POSITION:
                p = dict(p, instance=BLIND_LIFT)
            out.append(p)
        response["context"]["properties"] = out
    return response


def blinds_directive(directive: Any) -> Any:
    """`Blind.Lift` back to HA's instance name before HA handles the directive."""
    if not isinstance(directive, dict):
        return directive
    header = directive.get("header")
    endpoint = directive.get("endpoint")
    if (
        isinstance(header, dict) and header.get("instance") == BLIND_LIFT
        and isinstance(endpoint, dict) and str(endpoint.get("endpointId") or "").startswith("cover#")
    ):
        directive = dict(directive, header=dict(header, instance=HA_COVER_POSITION))
    return directive
