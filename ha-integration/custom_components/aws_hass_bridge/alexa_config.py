"""Alexa config backed by HA labels and entity-registry aliases (no YAML)."""

from __future__ import annotations

from collections.abc import Iterator, Mapping
from contextvars import ContextVar
import logging
from typing import Any, override

from homeassistant.components.alexa.config import AbstractConfig  # alexa/config.py:24
from homeassistant.config_entries import ConfigEntry
from homeassistant.core import Event, HomeAssistant, callback
from homeassistant.helpers import entity_registry as er, label_registry as lr

from .const import (
    CONF_CATEGORY_LABELS,
    CONF_EXCLUDED_ENTITIES,
    CONF_EXPOSE_MODE,
    CONF_EXPOSED_ENTITIES,
    DEFAULT_EXPOSE_MODE,
    CONF_LOCALE,
    CONF_MERGE_DEVICE,
    CONF_MERGE_LABEL,
    DEFAULT_MERGE_DEVICE,
)
from .merge import build_groups, select_rows
from .resolve import (
    DEFAULT_CATEGORY_LABELS,
    DEFAULT_LOCALE,
    DEFAULT_MERGE_LABEL,
    NEVER_LABEL,
    build_entity_conf,
    expose_decision,
)

_LOGGER = logging.getLogger(__name__)

# Entity ids that `should_expose` accepts in addition, only inside the current task. Used for the internal
# Discover that collects the capabilities of merge secondaries (see merging.py). A ContextVar keeps
# concurrent directives from seeing each other's extras.
_EXTRA_EXPOSED: ContextVar[frozenset[str]] = ContextVar("ahb_extra_exposed", default=frozenset())


class _EntityConfigView(Mapping[str, dict[str, Any]]):
    """`entity_config` computed per entity on access (alexa/entities.py:322,351,1008 use `.get`)."""

    def __init__(self, config: BridgeAlexaConfig) -> None:
        self._config = config

    @override
    def __getitem__(self, entity_id: str) -> dict[str, Any]:
        conf = self._config.entity_conf(entity_id)
        if not conf:
            raise KeyError(entity_id)
        return conf

    @override
    def __iter__(self) -> Iterator[str]:
        return iter(())

    @override
    def __len__(self) -> int:
        return 0


class BridgeAlexaConfig(AbstractConfig):
    """Same role as alexa/smart_home.py:AlexaConfig (line 41), driven by labels."""

    def __init__(self, hass: HomeAssistant, entry: ConfigEntry) -> None:
        super().__init__(hass)
        self._entry = entry
        self._label_ids: dict[str, str | None] = {}
        self._warned: set[str] = set()
        self._sets: dict[str, frozenset[str]] = {}
        self._view = _EntityConfigView(self)

    # --- lifecycle -------------------------------------------------------------------
    # `async_initialize` of AbstractConfig is deliberately not used: it creates the
    # `.storage/alexa` store (config.py:44-47), which would only track an "authorized" flag.

    @callback
    def async_start(self) -> None:
        """Invalidate the label-name cache when the label registry changes."""
        unsub = self.hass.bus.async_listen(
            lr.EVENT_LABEL_REGISTRY_UPDATED,  # label_registry.py:24
            self._label_registry_updated,
        )
        self._on_deinitialize.append(unsub)

    @callback
    def _label_registry_updated(self, _event: Event) -> None:
        self._label_ids.clear()

    @callback
    def invalidate(self) -> None:
        """Forget cached label ids and entity sets (options changed)."""
        self._label_ids.clear()
        self._sets.clear()

    # --- options ---------------------------------------------------------------------
    @property
    def expose_mode(self) -> str:
        return str(self._entry.options.get(CONF_EXPOSE_MODE, DEFAULT_EXPOSE_MODE))

    def _entity_set(self, key: str) -> frozenset[str]:
        if key not in self._sets:
            self._sets[key] = frozenset(self._entry.options.get(key) or ())
        return self._sets[key]

    @property
    def exposed_entities(self) -> frozenset[str]:
        return self._entity_set(CONF_EXPOSED_ENTITIES)

    @property
    def excluded_entities(self) -> frozenset[str]:
        return self._entity_set(CONF_EXCLUDED_ENTITIES)

    @property
    def merge_label(self) -> str:
        return str(self._entry.options.get(CONF_MERGE_LABEL, DEFAULT_MERGE_LABEL))

    @property
    def merge_device(self) -> bool:
        return bool(self._entry.options.get(CONF_MERGE_DEVICE, DEFAULT_MERGE_DEVICE))

    @property
    def category_labels(self) -> dict[str, str]:
        return dict(self._entry.options.get(CONF_CATEGORY_LABELS, DEFAULT_CATEGORY_LABELS))

    # --- AbstractConfig --------------------------------------------------------------
    @property
    @override
    def supports_auth(self) -> bool:
        return False

    @property
    @override
    def should_report_state(self) -> bool:
        # The bridge sends proactive events itself (ChangeReport via AWS), HA must not.
        return False

    @property
    @override
    def authorized(self) -> bool:
        return False

    @override
    async def set_authorized(self, authorized: bool) -> None:
        # async_handle_message calls this on every directive (smart_home.py:239); the base
        # implementation needs the store we do not create.
        return

    @property
    @override
    def endpoint(self) -> str | None:
        return None  # no event gateway: should_report_state is False

    @property
    @override
    def locale(self) -> str | None:
        return str(self._entry.options.get(CONF_LOCALE, DEFAULT_LOCALE))

    @callback
    @override
    def user_identifier(self) -> str:
        # Same value as the YAML integration (smart_home.py:116) so that discovery output
        # (additionalAttributes.customIdentifier) is identical after migrating.
        return ""

    @property
    @override
    def entity_config(self) -> Mapping[str, dict[str, Any]]:  # type: ignore[override]
        return self._view

    # --- label handling --------------------------------------------------------------
    def _label_id(self, name: str) -> str | None:
        if name not in self._label_ids:
            entry = lr.async_get(self.hass).async_get_label_by_name(name)  # label_registry.py:121
            self._label_ids[name] = entry.label_id if entry else None
        return self._label_ids[name]

    def _label_names(self, entry: er.RegistryEntry | None) -> set[str]:
        """Names of the relevant labels the entity carries (RegistryEntry.labels holds ids)."""
        if entry is None or not entry.labels:  # entity_registry.py:289
            return set()
        wanted = {self.merge_label, NEVER_LABEL, *self.category_labels}
        return {
            n for n in wanted if (i := self._label_id(n)) is not None and i in entry.labels
        }

    def entity_conf(self, entity_id: str) -> dict[str, Any]:
        entry = er.async_get(self.hass).async_get(entity_id)  # entity_registry.py:1409
        aliases = list(entry.aliases) if entry else []  # entity_registry.py:271
        return build_entity_conf(
            entity_id, aliases, self._label_names(entry), self.category_labels
        )

    @callback
    @override
    def should_expose(self, entity_id: str) -> bool:
        if entity_id in _EXTRA_EXPOSED.get():
            return True
        entry = er.async_get(self.hass).async_get(entity_id)
        names = self._label_names(entry)
        if self.merge_label in names:
            return False  # secondaries are never endpoints of their own
        return expose_decision(
            entity_id,
            self.expose_mode,
            self.exposed_entities,
            self.excluded_entities,
            names,
            hidden=entry is not None and entry.hidden_by is not None,
            disabled=entry is not None and entry.disabled_by is not None,
            category=str(entry.entity_category) if entry is not None and entry.entity_category else None,
        )

    # --- merging ---------------------------------------------------------------------
    @callback
    def merge_groups(self) -> dict[str, list[str]]:
        """`{primary entity_id: [secondary entity_ids]}` from labels and the device registry.

        Entity registry entries: `entity_registry.py:289` (`labels`), `device_id`; the registry's
        `.entities` mapping is iterated (EntityRegistryItems, a dict subclass of entity_id -> entry).
        """
        merge_id = self._label_id(self.merge_label)
        if merge_id is None and not self.merge_device:
            return {}
        entries = [
            {
                "exposed": self.should_expose(entry.entity_id),
                "entity_id": entry.entity_id,
                "device_id": entry.device_id,
                "labels": set(entry.labels or ()),
                "disabled": entry.disabled_by is not None,  # entity_registry.py: disabled_by
                "hidden": entry.hidden_by is not None,  # entity_registry.py: hidden_by
                "category": str(entry.entity_category) if entry.entity_category else None,
                "device_class": entry.device_class or entry.original_device_class,
            }
            for entry in er.async_get(self.hass).entities.values()
        ]
        rows = select_rows(entries, None, merge_id, self._label_id(NEVER_LABEL), self.merge_device)
        groups, warnings = build_groups(rows)
        for text in warnings:
            if text not in self._warned:
                self._warned.add(text)
                _LOGGER.warning("merge: %s", text)
        return groups

    def with_extra_exposed(self, entity_ids: frozenset[str]) -> Any:
        """Set the extra exposure for the current task; returns the token for `reset_extra_exposed`."""
        return _EXTRA_EXPOSED.set(entity_ids)

    def reset_extra_exposed(self, token: Any) -> None:
        _EXTRA_EXPOSED.reset(token)
