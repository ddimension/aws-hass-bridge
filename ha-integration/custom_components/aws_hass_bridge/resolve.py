"""Pure helpers (no Home Assistant imports): option parsing, names and categories.

Kept separate so that they can be unit tested with plain `python3 -m unittest`.
"""

from __future__ import annotations

from collections.abc import Collection, Mapping, Sequence
from typing import Any

DEFAULT_LABEL = "Alexa Skill"
DEFAULT_LOCALE = "de-DE"
DEFAULT_MERGE_LABEL = "Alexa Zusatz"
DEFAULT_CATEGORY_LABELS: dict[str, str] = {
    "Alexa Licht": "LIGHT",
    "Alexa Schalter": "SWITCH",
    "Alexa Lautsprecher": "SPEAKER",
}
# Climate entities that carry this label are never exposed (safety valve).
NEVER_LABEL = "Alexa Never"

# Mirrors the DisplayCategory constants of homeassistant/components/alexa/entities.py:140-306.
VALID_CATEGORIES = frozenset(
    """ACTIVITY_TRIGGER AIR_CONDITIONER AIR_FRESHENER AIR_PURIFIER AUTO_ACCESSORY CAMERA
    CHRISTMAS_TREE COFFEE_MAKER COMPUTER CONTACT_SENSOR DOOR DOORBELL EXTERIOR_BLIND FAN
    GAME_CONSOLE GARAGE_DOOR HEADPHONES HUB INTERIOR_BLIND LAPTOP LIGHT MICROWAVE
    MOBILE_PHONE MOTION_SENSOR MUSIC_SYSTEM NETWORK_HARDWARE OTHER OVEN PHONE PRINTER
    REMOTE ROUTER SCENE_TRIGGER SCREEN SECURITY_PANEL SECURITY_SYSTEM SLOW_COOKER
    SMARTLOCK SMARTPLUG SPEAKER STREAMING_DEVICE SWITCH TABLET TEMPERATURE_SENSOR
    THERMOSTAT TV VACUUM_CLEANER WATER_HEATER WEARABLE""".split()
)


class CategoryParseError(ValueError):
    """The "Label=CATEGORY, ..." text is invalid. `code` is a translation key."""

    def __init__(self, code: str, detail: str) -> None:
        super().__init__(f"{code}: {detail}")
        self.code = code
        self.detail = detail


def parse_category_labels(text: str) -> dict[str, str]:
    """Parse "Alexa Licht=LIGHT, Alexa Schalter=SWITCH" (commas or newlines) into a dict.

    Order is kept: it decides which label wins when an entity carries several.
    """
    result: dict[str, str] = {}
    for raw in text.replace("\n", ",").split(","):
        item = raw.strip()
        if not item:
            continue
        label, sep, category = item.rpartition("=")
        label, category = label.strip(), category.strip().upper()
        if not sep or not label or not category:
            raise CategoryParseError("invalid_category_format", item)
        if category not in VALID_CATEGORIES:
            raise CategoryParseError("invalid_category", category)
        if label in result:
            raise CategoryParseError("duplicate_label", label)
        result[label] = category
    return result


def format_category_labels(mapping: Mapping[str, str]) -> str:
    """Inverse of `parse_category_labels`."""
    return ", ".join(f"{label}={category}" for label, category in mapping.items())


def first_alias_name(aliases: Sequence[Any]) -> str | None:
    """Name from the first entity-registry alias.

    The entity registry stores aliases as `str | COMPUTED_NAME` (entity_registry.py:106-113);
    COMPUTED_NAME is not a string and means "use HA's own computed name": return None then.
    """
    if not aliases or not isinstance(aliases[0], str):
        return None
    return aliases[0].strip() or None


def pick_category(
    domain: str,
    label_names: Collection[str],
    category_labels: Mapping[str, str],
) -> str | None:
    """Display category: first matching category label, else SWITCH for automations."""
    for label, category in category_labels.items():
        if label in label_names:
            return category
    if domain == "automation":
        # HA would send ACTIVITY_TRIGGER (entities.py:464): Alexa cannot query its state.
        return "SWITCH"
    return None


def build_entity_conf(
    entity_id: str,
    aliases: Sequence[Any],
    label_names: Collection[str],
    category_labels: Mapping[str, str],
) -> dict[str, str]:
    """Alexa `entity_config` entry (keys `name`, `display_categories`) for one entity."""
    conf: dict[str, str] = {}
    if (name := first_alias_name(aliases)) is not None:
        conf["name"] = name
    domain = entity_id.partition(".")[0]
    if (category := pick_category(domain, label_names, category_labels)) is not None:
        conf["display_categories"] = category
    return conf


def is_exposed(
    entity_id: str, label_names: Collection[str], expose_label: str
) -> bool:
    """Legacy label rule (integration < 0.8.0): carries `expose_label`, no climate with "Alexa Never"."""
    if expose_label not in label_names:
        return False
    return not (entity_id.startswith("climate.") and NEVER_LABEL in label_names)


def expose_decision(
    entity_id: str,
    mode: str,
    exposed: Collection[str],
    excluded: Collection[str],
    label_names: Collection[str],
    *,
    hidden: bool = False,
    disabled: bool = False,
    category: str | None = None,
) -> bool:
    """Exposure rule (integration 0.8.0, replaces the expose label).

    Never: excluded entities, and climate entities carrying the "Alexa Never" label.
    `selected`: only entities in `exposed` (explicit choice, hidden/disabled flags are not checked).
    `all`: every entity (HA's Alexa code drops unsupported ones itself) except hidden, disabled and
    `entity_category` config/diagnostic entities.
    """
    if entity_id in excluded:
        return False
    if entity_id.startswith("climate.") and NEVER_LABEL in label_names:
        return False
    if mode == "all":
        return not (hidden or disabled or category in ("config", "diagnostic"))
    return entity_id in exposed


def migrate_options(
    options: Mapping[str, Any], labelled_entity_ids: Collection[str]
) -> dict[str, Any]:
    """Options of config entry version 1 -> 2: label based exposure becomes an explicit list.

    `labelled_entity_ids` = entities that carry the old expose label (name in `options["label"]`).
    Options that already have `expose_mode` are returned unchanged; `label` is kept (migration only).
    """
    result = dict(options)
    if "expose_mode" in result:
        return result
    result["expose_mode"] = "selected"
    result["exposed_entities"] = sorted(set(labelled_entity_ids))
    result.setdefault("excluded_entities", [])
    return result
