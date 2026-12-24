"""Merging several HA entities of one device into one Alexa endpoint (pure Python, no HA imports).

The primary endpoint comes from HA's Alexa code as usual. Secondaries (entities of the same HA device
that carry the merge label) are run through HA's Alexa Discover separately; this module folds their
capabilities and state properties into the primary endpoint and routes directives back.

Conventions
- Instance of a copied/converted capability: `"<secondary_entity_id>|<original instance>"`.
- A secondary `PowerController` becomes a `ToggleController` with instance `"<entity_id>|power"`.
- A numeric `sensor.*` that HA does not map becomes a read-only `RangeController`, instance `"<entity_id>|value"`.
- `cookie.ahb_merged` on the primary lists the secondaries that contributed (the Rust bridge uses it to
  republish the primary when a secondary changes).
"""

from __future__ import annotations

import copy
import logging
from typing import Any
import uuid

_LOGGER = logging.getLogger(__name__)

NS = "Alexa"
HEALTH = "Alexa.EndpointHealth"
POWER = "Alexa.PowerController"
TOGGLE = "Alexa.ToggleController"
RANGE = "Alexa.RangeController"
MODE = "Alexa.ModeController"
INSTANCE_INTERFACES = (TOGGLE, RANGE, MODE)
NEVER_MERGED = frozenset({NS, HEALTH})
COOKIE_KEY = "ahb_merged"
SEP = "|"
UNAVAILABLE = frozenset({"unavailable", "unknown", "none", ""})


def is_sensor_interface(name: str) -> bool:
    """`Alexa.TemperatureSensor`, `Alexa.ContactSensor`, `Alexa.MotionSensor`, ...

    Other non-instance interfaces are controllers (thermostat, brightness, ...): a directive for them
    would go to the primary entity, so they are never taken over from a secondary.
    """
    return name.endswith("Sensor")


def instance_id(entity_id: str, original: str) -> str:
    return f"{entity_id}{SEP}{original}"


def split_instance(instance: Any) -> tuple[str, str] | None:
    """`"switch.x|power"` -> (`switch.x`, `power`); None for ordinary instances."""
    if not isinstance(instance, str) or SEP not in instance:
        return None
    entity_id, _, original = instance.partition(SEP)
    if "." not in entity_id or not original:
        return None
    return entity_id, original


def endpoint_to_entity(endpoint_id: str) -> str:
    return endpoint_id.replace("#", ".", 1)


def entity_to_endpoint(entity_id: str) -> str:
    return entity_id.replace(".", "#", 1)


def friendly_names(name: str, locale: str) -> dict[str, Any]:
    return {"friendlyNames": [{"@type": "text", "value": {"text": name, "locale": locale}}]}


def _cap_name(cap: dict[str, Any]) -> str | None:
    names = (cap.get("capabilityResources") or {}).get("friendlyNames") or []
    for n in names:
        value = n.get("value") or {}
        key = value.get("text") or value.get("assetId")
        if key:
            return str(key)
    return None


def _unique_instance_names(caps: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Alexa rejects an endpoint whose instance capabilities share a friendly name: number merged duplicates."""
    seen: set[str] = set()
    for cap in caps:
        if not cap.get("instance"):
            continue
        name = _cap_name(cap)
        if name is None:
            continue
        if name.lower() in seen and split_instance(cap.get("instance")) is not None:
            locale = (((cap["capabilityResources"]["friendlyNames"][0]).get("value") or {}).get("locale")) or "en-US"
            n = 2
            while f"{name} {n}".lower() in seen:
                n += 1
            name = f"{name} {n}"
            cap["capabilityResources"] = friendly_names(name, locale)
        seen.add(name.lower())
    return caps


def _num(value: Any) -> float | None:
    try:
        number = float(value)
    except (TypeError, ValueError):
        return None
    return number if number == number and abs(number) != float("inf") else None


def is_numeric_sensor(entity_id: str, state: Any, unit: Any) -> bool:
    """Domain `sensor`, with a unit, and a numeric state (or not yet available: shape stays stable)."""
    if not entity_id.startswith("sensor.") or not isinstance(unit, str) or not unit.strip():
        return False
    if state is None or str(state).strip().lower() in UNAVAILABLE:
        return True
    return _num(state) is not None


def toggle_from_power(entity_id: str, name: str, locale: str) -> dict[str, Any]:
    return {
        "type": "AlexaInterface",
        "interface": TOGGLE,
        "version": "3",
        "instance": instance_id(entity_id, "power"),
        "capabilityResources": friendly_names(name, locale),
        "properties": {
            "supported": [{"name": "toggleState"}],
            "proactivelyReported": True,
            "retrievable": True,
        },
    }


def range_from_sensor(entity_id: str, unit: str, name: str, locale: str) -> dict[str, Any]:
    percent = unit.strip() == "%"
    if percent:
        supported = {"minimumValue": 0, "maximumValue": 100, "precision": 1}
    else:
        supported = {"minimumValue": -1000, "maximumValue": 100000, "precision": 0.1}
    config: dict[str, Any] = {"supportedRange": supported}
    if percent:
        config["unitOfMeasure"] = "Alexa.Unit.Percent"
    elif unit.strip() in ("°C", "℃"):
        config["unitOfMeasure"] = "Alexa.Unit.Temperature.Celsius"
    elif unit.strip().isascii() and unit.strip().isalpha():
        # Alexa has no unit for W, V, mA, Hz, kWh…: put it in the name ("Leistung in W"); only plain letters,
        # because an invalid friendly name makes Alexa reject the whole AddOrUpdateReport
        name = f"{name} in {unit.strip()}"
    return {
        "type": "AlexaInterface",
        "interface": RANGE,
        "version": "3",
        "instance": instance_id(entity_id, "value"),
        "capabilityResources": friendly_names(name, locale),
        "properties": {
            "supported": [{"name": "rangeValue"}],
            "proactivelyReported": True,
            "retrievable": True,
            "nonControllable": True,
        },
        "configuration": config,
    }


def merge_endpoint(
    primary: dict[str, Any], secondaries: list[dict[str, Any]], locale: str
) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Fold `secondaries` into a copy of the primary endpoint.

    Each secondary: `{"entity_id", "endpoint": <HA Discover endpoint or None>, "name": str|None,
    "state": str|None, "unit": str|None}`. Returns (merged endpoint, plan). The plan has one entry per
    contributing secondary: `{"entity_id", "interfaces": [added non-instance interfaces],
    "power": bool, "range": bool, "instances": [original instances copied]}`.
    """
    ep = copy.deepcopy(primary)
    caps: list[dict[str, Any]] = list(ep.get("capabilities") or [])
    have = {c.get("interface") for c in caps if not c.get("instance")}
    plan: list[dict[str, Any]] = []
    for sec in sorted(secondaries, key=lambda s: s["entity_id"]):
        eid = sec["entity_id"]
        entry: dict[str, Any] = {
            "entity_id": eid, "interfaces": [], "power": False, "range": False, "instances": [],
        }
        sep_ep = sec.get("endpoint")
        name = sec.get("name") or (sep_ep or {}).get("friendlyName") or eid
        if isinstance(sep_ep, dict):
            sec_caps = sep_ep.get("capabilities") or []
            # HA adds a ContactSensor to switch-like entities only so routines can trigger on them
            # (it mirrors powerState); as a toggle inside another device it would be noise.
            has_power = any(c.get("interface") == POWER for c in sec_caps)
            for cap in sec_caps:
                iface = cap.get("interface")
                if iface in NEVER_MERGED or (has_power and iface == "Alexa.ContactSensor"):
                    continue
                if iface == POWER:
                    caps.append(toggle_from_power(eid, name, locale))
                    entry["power"] = True
                elif iface in INSTANCE_INTERFACES and cap.get("instance"):
                    new = copy.deepcopy(cap)
                    new["instance"] = instance_id(eid, cap["instance"])
                    # HA names instance capabilities generically ("Value", asset Alexa.Setting.Preset);
                    # two of them in one endpoint fail Alexa's validation, so use the entity's name.
                    new["capabilityResources"] = friendly_names(name, locale)
                    caps.append(new)
                    entry["instances"].append(cap["instance"])
                elif is_sensor_interface(str(iface)) and not cap.get("instance"):
                    if iface in have:
                        _LOGGER.debug("merge: %s already on %s, skipped for %s", iface, ep.get("endpointId"), eid)
                        continue
                    caps.append(copy.deepcopy(cap))
                    have.add(iface)
                    entry["interfaces"].append(iface)
                else:
                    _LOGGER.debug("merge: %s of %s not merged (controller or unknown)", iface, eid)
        elif is_numeric_sensor(eid, sec.get("state"), sec.get("unit")):
            caps.append(range_from_sensor(eid, str(sec["unit"]), name, locale))
            entry["range"] = True
        else:
            _LOGGER.debug("merge: %s has nothing Alexa can use, skipped", eid)
        if entry["interfaces"] or entry["power"] or entry["range"] or entry["instances"]:
            plan.append(entry)
    ep["capabilities"] = _unique_instance_names(caps)
    if plan:
        cookie = ep.get("cookie")
        cookie = dict(cookie) if isinstance(cookie, dict) else {}
        # Alexa cookie values must be strings (a list fails the discovery schema): comma-separated
        old = [x for x in str(cookie.get(COOKIE_KEY) or "").split(",") if x]
        cookie[COOKIE_KEY] = ",".join(sorted(set(old) | {e["entity_id"] for e in plan}))
        ep["cookie"] = cookie
    return ep, plan


def _prop_key(p: dict[str, Any]) -> tuple[Any, Any, Any]:
    return p.get("namespace"), p.get("name"), p.get("instance")


def merge_state(
    primary_props: list[dict[str, Any]],
    plan: list[dict[str, Any]],
    inputs: dict[str, dict[str, Any]],
) -> list[dict[str, Any]]:
    """Primary properties plus those of the secondaries (copy).

    `inputs[entity_id]` = `{"properties": <HA ReportState context.properties or None>, "state": str|None}`.
    Secondaries that are unavailable (or whose ReportState failed) add nothing.
    """
    out = list(primary_props)
    seen = {_prop_key(p) for p in out}
    template = next((p for p in primary_props if isinstance(p, dict) and p.get("timeOfSample")), None)
    if template is None:
        for data in inputs.values():
            template = next((p for p in data.get("properties") or [] if p.get("timeOfSample")), None)
            if template:
                break

    def add(prop: dict[str, Any]) -> None:
        if _prop_key(prop) not in seen:
            seen.add(_prop_key(prop))
            out.append(prop)

    for entry in plan:
        eid = entry["entity_id"]
        data = inputs.get(eid) or {}
        state = data.get("state")
        if state is not None and str(state).strip().lower() == "unavailable":
            continue
        if entry["range"]:
            value = _num(state)
            if value is None:
                continue
            add({
                "namespace": RANGE, "instance": instance_id(eid, "value"), "name": "rangeValue",
                "value": value,
                "timeOfSample": (template or {}).get("timeOfSample"),
                "uncertaintyInMilliseconds": (template or {}).get("uncertaintyInMilliseconds", 0),
            })
            continue
        for prop in data.get("properties") or []:
            if not isinstance(prop, dict):
                continue
            ns, name = prop.get("namespace"), prop.get("name")
            if ns == POWER and name == "powerState" and entry["power"]:
                add({**prop, "namespace": TOGGLE, "instance": instance_id(eid, "power"),
                     "name": "toggleState"})
            elif ns in INSTANCE_INTERFACES and prop.get("instance") in entry["instances"]:
                add({**prop, "instance": instance_id(eid, prop["instance"])})
            elif ns in entry["interfaces"]:
                add(dict(prop))
    return out


def merge_response_state(
    response: dict[str, Any], plan: list[dict[str, Any]], inputs: dict[str, dict[str, Any]]
) -> dict[str, Any]:
    """Append the secondaries' properties to `response["context"]["properties"]` (in place)."""
    if not plan:
        return response
    context = response.get("context")
    if not isinstance(context, dict) or not isinstance(context.get("properties"), list):
        return response
    context["properties"] = merge_state(context["properties"], plan, inputs)
    return response


def response_endpoint_id(response: Any) -> str | None:
    try:
        eid = response["event"]["endpoint"]["endpointId"]
    except (KeyError, TypeError):
        return None
    return eid if isinstance(eid, str) else None


def is_error(response: Any) -> bool:
    try:
        return response["event"]["header"]["name"] == "ErrorResponse"
    except (KeyError, TypeError):
        return True


def route_directive(directive: Any) -> dict[str, Any] | None:
    """Directive aimed at a merged secondary (`header.instance` = `<entity_id>|<orig>`), else None.

    Returns `{"entity_id", "directive": <directive for the secondary or None>, "error": <type, message> or None}`.
    ToggleController TurnOn/TurnOff on `|power` becomes PowerController TurnOn/TurnOff; `|value` (read-only
    sensor range) and other unsupported combinations give INVALID_DIRECTIVE.
    """
    try:
        header = directive["header"]
        endpoint = directive["endpoint"]
    except (KeyError, TypeError):
        return None
    parts = split_instance(header.get("instance"))
    if parts is None:
        return None
    entity_id, original = parts
    base = {k: v for k, v in header.items() if k != "instance"}
    new_endpoint = {**endpoint, "endpointId": entity_to_endpoint(entity_id)}
    ns, name = header.get("namespace"), header.get("name")
    result: dict[str, Any] = {"entity_id": entity_id, "directive": None, "error": None}
    if original == "power":
        if ns == TOGGLE and name in ("TurnOn", "TurnOff"):
            result["directive"] = {
                **directive,
                "header": {**base, "namespace": POWER},
                "endpoint": new_endpoint,
                "payload": {},
            }
        else:
            result["error"] = ("INVALID_DIRECTIVE", f"{ns}.{name} is not supported for {entity_id}")
    elif entity_id.startswith("sensor.") or original == "value":
        result["error"] = ("INVALID_DIRECTIVE", f"{entity_id} is read-only")
    else:
        result["directive"] = {
            **directive,
            "header": {**base, "instance": original},
            "endpoint": new_endpoint,
        }
    return result


def error_response(directive: dict[str, Any], error_type: str, message: str) -> dict[str, Any]:
    """Alexa ErrorResponse for `directive` (same shape as HA's AlexaResponse)."""
    header = directive.get("header") or {}
    out_header = {
        "namespace": NS, "name": "ErrorResponse", "messageId": str(uuid.uuid4()), "payloadVersion": "3",
    }
    if header.get("correlationToken"):
        out_header["correlationToken"] = header["correlationToken"]
    event: dict[str, Any] = {"header": out_header, "payload": {"type": error_type, "message": message}}
    if isinstance(directive.get("endpoint"), dict):
        event["endpoint"] = {"endpointId": directive["endpoint"].get("endpointId")}
    return {"event": event}


def retarget_response(response: dict[str, Any], primary_endpoint: dict[str, Any]) -> dict[str, Any]:
    """Point an (error) response of a secondary back to the primary endpoint (in place)."""
    event = response.get("event")
    if isinstance(event, dict) and "endpoint" in event:
        event["endpoint"] = {**event["endpoint"], "endpointId": primary_endpoint.get("endpointId")}
    return response


def report_state_directive(directive: dict[str, Any]) -> dict[str, Any]:
    """ReportState for the endpoint of `directive` (keeps correlation token and scope)."""
    header = directive.get("header") or {}
    new_header = {
        "namespace": NS, "name": "ReportState", "payloadVersion": "3",
        "messageId": str(uuid.uuid4()),
    }
    if header.get("correlationToken"):
        new_header["correlationToken"] = header["correlationToken"]
    return {"header": new_header, "endpoint": directive.get("endpoint"), "payload": {}}


def as_control_response(report: dict[str, Any], directive: dict[str, Any]) -> dict[str, Any]:
    """Turn a merged StateReport of the primary into the `Alexa Response` for `directive`."""
    if is_error(report):
        return report
    header = dict(report["event"]["header"])
    header.update({"namespace": NS, "name": "Response", "messageId": str(uuid.uuid4())})
    token = (directive.get("header") or {}).get("correlationToken")
    if token:
        header["correlationToken"] = token
    else:
        header.pop("correlationToken", None)
    return {**report, "event": {**report["event"], "header": header}}


def build_groups(entities: list[dict[str, Any]]) -> tuple[dict[str, list[str]], list[str]]:
    """Assign secondaries to primaries per HA device.

    `entities`: `{"entity_id", "device_id", "expose": bool, "secondary": bool}` (label carriers only).
    Primary = exposed and not secondary. A device with several primaries uses the first by entity_id.
    Returns (`{primary: [secondaries sorted]}`, warnings). Secondaries without a primary are ignored.
    """
    warnings: list[str] = []
    by_device: dict[str, dict[str, list[str]]] = {}
    for e in entities:
        device = e.get("device_id")
        if not device:
            if e.get("secondary"):
                _LOGGER.debug("merge: %s has no device, ignored", e["entity_id"])
            continue
        slot = by_device.setdefault(device, {"primary": [], "secondary": []})
        if e.get("secondary"):
            slot["secondary"].append(e["entity_id"])
            if e.get("expose"):
                warnings.append(f"{e['entity_id']} has the expose and the merge label: treated as secondary")
        elif e.get("expose"):
            slot["primary"].append(e["entity_id"])
    groups: dict[str, list[str]] = {}
    for device, slot in by_device.items():
        if not slot["secondary"]:
            continue
        if not slot["primary"]:
            _LOGGER.debug("merge: device %s has secondaries but no primary, ignored", device)
            continue
        primaries = sorted(slot["primary"])
        if len(primaries) > 1:
            warnings.append(
                f"device {device} has several exposed entities {primaries}: merging into {primaries[0]}"
            )
        groups[primaries[0]] = sorted(slot["secondary"])
    return groups, warnings


# Domains that 1:1 device mode never pulls into another entity's Alexa device on its own.
NEVER_AUTO_SECONDARY_DOMAINS = frozenset(
    {"climate", "lock", "alarm_control_panel", "cover", "valve", "water_heater"}
)


def select_rows(
    entries: list[dict[str, Any]], expose_id: str | None, merge_id: str | None,
    never_id: str | None, merge_device: bool,
) -> list[dict[str, Any]]:
    """Rows for `build_groups` from entity registry entries.

    `entries`: `{"entity_id", "device_id", "labels": set, "disabled": bool, "hidden": bool,
    "category": "config"|"diagnostic"|None, "device_class": str|None}`.
    Primary = exposed (entry key `exposed`, else carries the expose label) and not the merge label. Secondary = carries the merge label, or,
    with `merge_device` (1:1 mode: one HA device = one Alexa device), any other enabled, visible entity of
    a device that has a primary (not climate, lock, alarm_control_panel, cover, valve, water_heater: those
    need the merge label), except settings (`entity_category` config) and diagnostics (diagnostic,
    but battery entities are kept). Entities with the expose label stay endpoints of their own (Amazon's
    templates keep e.g. a camera's floodlight a separate LIGHT). Entities with the never label are left out.
    """
    rows = []
    for e in entries:
        labels = e.get("labels") or set()
        if never_id is not None and never_id in labels:
            continue
        is_secondary = merge_id is not None and merge_id in labels
        if "exposed" in e:  # integration 0.8.0: decided by the exposure options, not by a label
            is_primary = bool(e["exposed"]) and not is_secondary
        else:
            is_primary = expose_id is not None and expose_id in labels
        if not is_secondary and not is_primary:
            if not merge_device or e.get("disabled") or e.get("hidden") or not e.get("device_id"):
                continue
            if str(e["entity_id"]).split(".", 1)[0] in NEVER_AUTO_SECONDARY_DOMAINS:
                continue  # controllable: only with the merge label (explicit)
            if e.get("category") == "config" or (
                e.get("category") == "diagnostic" and e.get("device_class") != "battery"
            ):
                continue
            is_secondary = True
        rows.append({
            "entity_id": e["entity_id"], "device_id": e.get("device_id"),
            "expose": is_primary, "secondary": is_secondary,
        })
    return rows
