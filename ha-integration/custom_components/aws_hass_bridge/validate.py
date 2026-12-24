"""Last Discover post-processing step: check every endpoint against the Alexa Smart Home v3 rules
and repair what can be repaired, because Alexa rejects a whole AddOrUpdateReport (the bridge sends
batches of 15 endpoints) when a single endpoint in it is invalid.

`validate_discovery(response)` is pure (no HA imports; the HA side is `sync_problems` below, which
imports lazily). It returns a repaired deep copy and the list of problems
`{"endpoint_id", "friendly_name", "action", "detail"}`; `action` is "repaired", "dropped" (endpoint,
capability or name entry removed, the detail says which) or "reported" (seen, not changed).

Rules (Alexa docs: Discover response / endpoint object / capability object):
- endpointId: 1-256 chars of `[A-Za-z0-9 _\\-=#;:?@&]`, unique in the response; else the endpoint is dropped.
- friendlyName: non-empty, at most 128 chars, no control characters; description and manufacturerName:
  non-empty, at most 128 chars (default "Home Assistant").
- displayCategories: empty or only unknown categories -> ["OTHER"]; unknown ones next to known ones are kept and reported.
- capabilities: at most 100; the interface "Alexa" must be present (added if missing); each
  (interface, instance) pair only once (first one wins); Toggle/Range/ModeController need an instance and
  capabilityResources whose friendlyNames are unique inside the endpoint (text names get " 2", " 3", ...,
  a repeated asset id cannot be renamed, so that name entry or, if it was the only one, the capability is dropped).
- RangeController: supportedRange needs minimumValue < maximumValue and precision > 0, else the capability is dropped.
- cookie: must be a dict of strings (other values are converted); more than 5000 bytes is only reported
  (dropping keys would break bridge features).

Not enforced because the limit is not documented reliably: the length of a text friendly name in
capabilityResources, the character set of instance names, mode names inside a ModeController.
"""

from __future__ import annotations

import copy
import logging
import re
import unicodedata
from typing import Any

_LOGGER = logging.getLogger(__name__)

ENDPOINT_ID_RE = re.compile(r"[A-Za-z0-9 _\-=#;:?@&]{1,256}")
MAX_TEXT = 128  # description, manufacturerName
MAX_NAME = 256  # friendlyName (discovery objects page)
MAX_CAPABILITIES = 100
MAX_COOKIE_BYTES = 5000
DEFAULT_MANUFACTURER = "Home Assistant"
NAMED_INTERFACES = ("Alexa.ToggleController", "Alexa.RangeController", "Alexa.ModeController")
RANGE_INTERFACE = "Alexa.RangeController"

# https://developer.amazon.com/en-US/docs/alexa/device-apis/alexa-discovery.html#display-categories
DISPLAY_CATEGORIES = frozenset({
    "ACTIVITY_TRIGGER", "AIR_CONDITIONER", "AIR_FRESHENER", "AIR_PURIFIER", "SMARTPHONE", "AUTO_ACCESSORY",
    "BLUETOOTH_SPEAKER", "CAMERA", "CHRISTMAS_TREE", "COFFEE_MAKER", "COMPUTER", "CONTACT_SENSOR", "DEHUMIDIFIER",
    "DOOR", "DOORBELL", "DISHWASHER", "DRYER", "ELECTRIC_KETTLE", "EXTERIOR_BLIND", "FAN", "GAME_CONSOLE", "GARAGE_DOOR",
    "HEADPHONES", "HEATER", "HUB", "HUMIDIFIER", "INTERIOR_BLIND", "LAPTOP", "LIGHT", "MICROWAVE", "MOBILE_PHONE",
    "MOTION_SENSOR", "MUSIC_SYSTEM", "NETWORK_HARDWARE", "OTHER", "OVEN", "PHONE", "PRINTER", "ROUTER", "SCENE_TRIGGER",
    "SCREEN", "SECURITY_PANEL", "SECURITY_SYSTEM", "SLOW_COOKER", "SMARTLOCK", "SMARTPLUG", "SPEAKER", "STREAMING_DEVICE",
    "SWITCH", "TABLET", "TEMPERATURE_SENSOR", "THERMOSTAT", "TV", "TRAMPOLINE", "VACUUM_CLEANER", "VEHICLE", "WASHER",
    "WATER_HEATER", "WEARABLE", "WINDOW", "WATER_PURIFIER", "WATER_SOFTENER", "WIFI_ROUTER", "WIRELESS_RECEIVER",
    "AIR_QUALITY_MONITOR", "ALEXA_VOICE_ENABLED", "REMOTE", "VACUUM",
})


def is_discover(response: Any) -> bool:
    try:
        return response["event"]["header"]["name"] == "Discover.Response"
    except (KeyError, TypeError):
        return False


def _clean(value: Any) -> str:
    """Text without control characters (a non-string counts as empty)."""
    if not isinstance(value, str):
        return ""
    return "".join(ch for ch in value if unicodedata.category(ch) != "Cc")


def _fit(value: Any, limit: int = MAX_TEXT) -> str:
    """Control characters removed and cut to `limit`; otherwise unchanged (no trimming)."""
    return _clean(value)[:limit]


def _derived_name(endpoint_id: str) -> str:
    tail = endpoint_id.split("#", 1)[-1]
    return " ".join(re.sub(r"[._]+", " ", tail).split())[:MAX_TEXT].strip() or "Device"


def _name_key(entry: Any) -> tuple[Any, ...] | None:
    """Identity of one capabilityResources friendly name: asset id, or (locale, lower-cased text)."""
    if not isinstance(entry, dict) or not isinstance(entry.get("value"), dict):
        return None
    value = entry["value"]
    if "assetId" in value:
        return ("asset", value["assetId"])
    if isinstance(value.get("text"), str):
        return ("text", value.get("locale"), value["text"].casefold())
    return None


def _valid_range(capability: dict[str, Any]) -> bool:
    try:
        rng = capability["configuration"]["supportedRange"]
        lo, hi, step = rng["minimumValue"], rng["maximumValue"], rng["precision"]
    except (KeyError, TypeError):
        return False
    nums = (lo, hi, step)
    if any(isinstance(n, bool) or not isinstance(n, (int, float)) for n in nums):
        return False
    return lo < hi and step > 0


class _Endpoint:
    def __init__(self, endpoint: dict[str, Any], problems: list[dict[str, str]]) -> None:
        self.ep = endpoint
        self.problems = problems

    def note(self, action: str, detail: str) -> None:
        eid = self.ep.get("endpointId")
        self.problems.append({
            "endpoint_id": eid if isinstance(eid, str) else str(eid),
            "friendly_name": str(self.ep.get("friendlyName", "")),
            "action": action,
            "detail": detail,
        })

    def texts(self) -> None:
        ep = self.ep
        name = _fit(ep.get("friendlyName"), MAX_NAME)
        if not name.strip():
            name = _derived_name(ep["endpointId"])
        if name != ep.get("friendlyName"):
            self.note("repaired", f"friendlyName {str(ep.get('friendlyName'))[:40]!r} -> {name!r}")
            ep["friendlyName"] = name
        for key, default in (("description", None), ("manufacturerName", DEFAULT_MANUFACTURER)):
            value = _fit(ep.get(key))
            if not value.strip():
                value = default or DEFAULT_MANUFACTURER
            if value != ep.get(key):
                self.note("repaired", f"{key} fixed")
                ep[key] = value

    def categories(self) -> None:
        cats = self.ep.get("displayCategories")
        if not isinstance(cats, list):
            cats = []
        strings = [c for c in cats if isinstance(c, str) and c]
        unknown = [c for c in strings if c not in DISPLAY_CATEGORIES]
        if not strings or len(unknown) == len(strings):
            # nothing Alexa surely knows: fall back to OTHER
            self.note("repaired", f"displayCategories {cats!r} -> ['OTHER']")
            self.ep["displayCategories"] = ["OTHER"]
        elif unknown:
            # our list may lag behind Amazon's: keep them, only report
            self.note("reported", f"unknown displayCategories {unknown!r} kept")

    def cookie(self) -> None:
        if "cookie" not in self.ep:
            return
        cookie = self.ep["cookie"]
        if not isinstance(cookie, dict):
            self.note("dropped", "cookie is not an object, removed")
            del self.ep["cookie"]
            return
        fixed = {str(k): v if isinstance(v, str) else str(v) for k, v in cookie.items()}
        if fixed != cookie:
            self.note("repaired", "cookie values converted to strings")
            self.ep["cookie"] = fixed
        size = sum(len(k.encode()) + len(v.encode()) for k, v in fixed.items())
        if size > MAX_COOKIE_BYTES:
            self.note("reported", f"cookie is {size} bytes (limit {MAX_COOKIE_BYTES})")

    def capabilities(self) -> None:
        caps = self.ep.get("capabilities")
        if not isinstance(caps, list):
            caps = []
            self.note("repaired", "capabilities missing, set to empty")
        kept: list[dict[str, Any]] = []
        seen: set[tuple[Any, Any]] = set()
        used_names: set[tuple[Any, ...]] = set()
        for cap in caps:
            if not isinstance(cap, dict) or not isinstance(cap.get("interface"), str):
                self.note("dropped", "capability without interface")
                continue
            interface, instance = cap["interface"], cap.get("instance")
            label = f"{interface}{'/' + str(instance) if instance else ''}"
            if (interface, instance) in seen:
                self.note("dropped", f"duplicate capability {label}")
                continue
            if interface in NAMED_INTERFACES:
                cap = self._named(cap, label, used_names)
                if cap is None:
                    continue
            if interface == RANGE_INTERFACE and not _valid_range(cap):
                self.note("dropped", f"capability {label} has an invalid supportedRange")
                continue
            seen.add((interface, instance))
            kept.append(cap)
        if not any(c["interface"] == "Alexa" for c in kept):
            kept.insert(0, {"type": "AlexaInterface", "interface": "Alexa", "version": "3"})
            self.note("repaired", "capability Alexa added")
        if len(kept) > MAX_CAPABILITIES:
            self.note("dropped", f"{len(kept) - MAX_CAPABILITIES} capabilities beyond {MAX_CAPABILITIES}")
            kept = kept[:MAX_CAPABILITIES]
        if kept != self.ep.get("capabilities"):
            self.ep["capabilities"] = kept

    def _named(self, cap: dict[str, Any], label: str, used: set[tuple[Any, ...]]) -> dict[str, Any] | None:
        """Instance and friendly names of one Toggle/Range/ModeController; `used` is shared by the endpoint."""
        if not isinstance(cap.get("instance"), str) or not cap["instance"]:
            self.note("dropped", f"capability {label} has no instance")
            return None
        resources = cap.get("capabilityResources")
        names = resources.get("friendlyNames") if isinstance(resources, dict) else None
        if not isinstance(names, list) or not names:
            self.note("dropped", f"capability {label} has no friendly names")
            return None
        out: list[Any] = []
        mine: set[tuple[Any, ...]] = set()
        for entry in names:
            key = _name_key(entry)
            if key is None:
                self.note("dropped", f"capability {label}: unusable friendly name removed")
                continue
            if key in used or key in mine:
                if key[0] == "asset":
                    self.note("dropped", f"capability {label}: repeated asset name {key[1]} removed")
                    continue
                entry = copy.deepcopy(entry)
                base, n = entry["value"]["text"], 2
                while True:
                    entry["value"]["text"] = f"{base} {n}"
                    new = _name_key(entry)
                    if new not in used and new not in mine:
                        break
                    n += 1
                self.note("repaired", f"capability {label}: friendly name {base!r} -> {entry['value']['text']!r}")
                key = new
            mine.add(key)
            out.append(entry)
        if not out:
            self.note("dropped", f"capability {label} has no usable friendly name left")
            return None
        used |= mine
        if out != names:
            cap = {**cap, "capabilityResources": {**resources, "friendlyNames": out}}
        return cap


def validate_discovery(response: Any) -> tuple[Any, list[dict[str, str]]]:
    """Repaired copy of a Discover.Response and the problems found. Anything that is not a
    Discover response with an endpoint list comes back unchanged with no problems."""
    problems: list[dict[str, str]] = []
    if not is_discover(response):
        return response, problems
    endpoints = response["event"].get("payload", {}).get("endpoints") if isinstance(response["event"].get("payload"), dict) else None
    if not isinstance(endpoints, list):
        return response, problems
    result = copy.deepcopy(response)
    kept: list[Any] = []
    ids: set[str] = set()
    for ep in result["event"]["payload"]["endpoints"]:
        if not isinstance(ep, dict):
            problems.append({"endpoint_id": "?", "friendly_name": "", "action": "dropped", "detail": "endpoint is not an object"})
            continue
        eid = ep.get("endpointId")
        v = _Endpoint(ep, problems)
        if not isinstance(eid, str) or not ENDPOINT_ID_RE.fullmatch(eid):
            v.note("dropped", "endpointId is empty, longer than 256 or has characters Alexa rejects")
            continue
        if eid in ids:
            v.note("dropped", "duplicate endpointId")
            continue
        ids.add(eid)
        v.texts()
        v.categories()
        v.capabilities()
        v.cookie()
        kept.append(ep)
    result["event"]["payload"]["endpoints"] = kept
    return result, problems


# --- Home Assistant side (lazy imports: the pure part above is testable without HA) -------------
ISSUE_ID = "invalid_endpoints"
MAX_LISTED = 10


def _plain_id(value: Any) -> str:
    """Endpoint id for markdown: verbatim except backticks and line breaks (ids may contain # and _)."""
    return " ".join(str(value).replace("`", "").split())[:256] or "?"


def placeholders(problems: list[dict[str, str]]) -> dict[str, str]:
    from .accounts import clean_text  # noqa: PLC0415

    lines = []
    for p in problems[:MAX_LISTED]:
        lines.append(
            f"- {clean_text(p['friendly_name']) or '?'} (`{_plain_id(p['endpoint_id'])}`): "
            f"{clean_text(p['detail']) or '?'}"
        )
    if len(problems) > MAX_LISTED:
        lines.append(f"- ... +{len(problems) - MAX_LISTED}")
    return {"count": str(len(problems)), "list": "\n".join(lines)}


def sync_problems(hass: Any, problems: list[dict[str, str]]) -> None:
    """Store the problems of the latest Discover, log a changed set once, create/refresh/delete the issue."""
    from homeassistant.helpers import issue_registry as ir  # noqa: PLC0415

    from .const import DOMAIN  # noqa: PLC0415

    data = hass.data.setdefault(DOMAIN, {})
    data["discovery_problems"] = problems
    signature = tuple((p["endpoint_id"], p["action"], p["detail"]) for p in problems)
    if signature != data.get("discovery_problems_logged"):
        data["discovery_problems_logged"] = signature
        for p in problems:
            _LOGGER.warning("Alexa endpoint %s (%s) %s: %s", p["endpoint_id"], p["friendly_name"], p["action"], p["detail"])
    if not problems:
        ir.async_delete_issue(hass, DOMAIN, ISSUE_ID)
        return
    ir.async_create_issue(
        hass,
        DOMAIN,
        ISSUE_ID,
        is_fixable=False,
        severity=ir.IssueSeverity.WARNING,
        translation_key=ISSUE_ID,
        translation_placeholders=placeholders(problems),
    )
