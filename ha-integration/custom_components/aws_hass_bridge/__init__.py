"""aws-hass-bridge: Alexa smart-home handling over the HA WebSocket API.

The bridge sends Alexa directives as `aws_hass_bridge/directive` WebSocket commands instead of
POSTing them to `/api/alexa/smart_home`. That HTTP view only exists when `alexa: smart_home:`
is in configuration.yaml: `alexa/__init__.py:async_setup` returns at once when `alexa` is not in
the YAML config (alexa/__init__.py:102-105), and `smart_home.async_setup`, which registers the
view (smart_home.py:162), is only called from alexa/__init__.py:118 (checked: no other caller in
the 2026.12.1 sources of alexa/websocket_api). This integration only imports the alexa modules
(module level code defines classes and schemas, it registers nothing) and calls
`smart_home.async_handle_message` (smart_home.py:213) directly, as the `cloud` integration does
(see the docstring at smart_home.py:153-158).
"""

from __future__ import annotations

import importlib
import logging
from typing import TYPE_CHECKING, Any

from homeassistant.config_entries import ConfigEntry
from homeassistant.core import Event, HomeAssistant, callback
from homeassistant.helpers.typing import ConfigType

from .const import CONF_LABEL, CONFIG_ENTRY_VERSION, DOMAIN

if TYPE_CHECKING:
    from .alexa_config import BridgeAlexaConfig

_LOGGER = logging.getLogger(__name__)

PLATFORMS = ["binary_sensor", "button", "climate", "switch", "sensor"]  # bridge device; test device entities (climate.py)

type BridgeConfigEntry = ConfigEntry[BridgeAlexaConfig]


async def async_setup(hass: HomeAssistant, config: ConfigType) -> bool:
    """Register the WebSocket commands once (the websocket_api has no unregister)."""
    from . import websocket  # noqa: PLC0415

    websocket.async_register(hass)
    return True


async def async_migrate_entry(hass: HomeAssistant, entry: ConfigEntry) -> bool:
    """Version 1 -> 2: the expose label becomes an explicit entity list (resolve.migrate_options)."""
    if entry.version > CONFIG_ENTRY_VERSION:
        return False  # downgrade
    if entry.version < 2:
        from homeassistant.helpers import (  # noqa: PLC0415
            entity_registry as er,
            label_registry as lr,
        )

        from .resolve import DEFAULT_LABEL, migrate_options  # noqa: PLC0415

        name = str(entry.options.get(CONF_LABEL, DEFAULT_LABEL))
        label = lr.async_get(hass).async_get_label_by_name(name)
        labelled: list[str] = []
        if label is not None:
            labelled = [e.entity_id for e in er.async_get(hass).entities.values() if label.label_id in (e.labels or ())]
        options = migrate_options({**entry.options, CONF_LABEL: name}, labelled)
        hass.config_entries.async_update_entry(entry, options=options, version=2)
        _LOGGER.info("migrated to explicit exposure: %d entities of label %r", len(labelled), name)
    return True


async def async_setup_entry(hass: HomeAssistant, entry: BridgeConfigEntry) -> bool:
    """Create the Alexa config. The alexa modules import many platforms: use the executor."""
    module = await hass.async_add_import_executor_job(
        importlib.import_module, f"{__package__}.alexa_config"
    )
    from . import accounts  # noqa: PLC0415

    store = accounts.AccountStore(hass)
    await store.async_load()
    hass.data.setdefault(DOMAIN, {})["accounts"] = store  # read by websocket.py / repairs.py
    accounts.sync_all_issues(hass, store)  # pending accounts need their repair issue after a restart
    _listen(hass, entry, store)
    config = module.BridgeAlexaConfig(hass, entry)
    config.async_start()
    entry.runtime_data = config
    entry.async_on_unload(config.async_deinitialize)
    entry.async_on_unload(entry.add_update_listener(_options_updated))
    await hass.config_entries.async_forward_entry_setups(entry, PLATFORMS)
    # a bridge connected before this setup got `not_loaded` for callers: let it reload now
    accounts.fire_updated(hass)
    _LOGGER.debug("aws_hass_bridge ready (expose mode %s)", config.expose_mode)
    return True


async def async_unload_entry(hass: HomeAssistant, entry: BridgeConfigEntry) -> bool:
    """Listeners are removed through `async_on_unload`; the WS commands answer `not_loaded`."""
    from . import websocket  # noqa: PLC0415

    websocket.close_camera_sessions(hass)
    unloaded = await hass.config_entries.async_unload_platforms(entry, PLATFORMS)
    if unloaded:
        hass.data.get(DOMAIN, {}).pop("accounts", None)  # `account`/`callers` answer not_loaded
    return unloaded


async def async_remove_config_entry_device(
    hass: HomeAssistant, entry: BridgeConfigEntry, device_entry: Any
) -> bool:
    """Allow deleting leftover devices (e.g. the removed test device) in the UI; the bridge device stays."""
    return (DOMAIN, entry.entry_id) not in device_entry.identifiers


async def async_remove_entry(hass: HomeAssistant, entry: BridgeConfigEntry) -> None:
    """Entry deleted: drop the stored accounts and their repair issues."""
    from . import accounts  # noqa: PLC0415

    store = accounts.AccountStore(hass)
    await store.async_load()
    for caller in store.all():
        accounts.delete_issue(hass, caller)
    await store.async_remove()


def _listen(hass: HomeAssistant, entry: BridgeConfigEntry, store: Any) -> None:
    """Label registry or user changes can change what `callers` returns: tell the bridge."""
    from . import accounts  # noqa: PLC0415

    @callback
    def labels_changed(event: Event) -> None:
        accounts.fire_updated(hass)

    try:
        from homeassistant.helpers.label_registry import EVENT_LABEL_REGISTRY_UPDATED  # noqa: PLC0415
    except ImportError:  # constant moved: the event name has been the same for years
        EVENT_LABEL_REGISTRY_UPDATED = "label_registry_updated"  # noqa: N806
    entry.async_on_unload(hass.bus.async_listen(EVENT_LABEL_REGISTRY_UPDATED, labels_changed))

    @callback
    def user_removed(event: Event) -> None:
        user_id = event.data.get("user_id")
        if isinstance(user_id, str):
            entry.async_create_background_task(hass, _revoke_user(hass, store, user_id), "aws_hass_bridge revoke user")

    @callback
    def user_updated(event: Event) -> None:
        # deactivated users drop out of `callers`: the bridge must reload
        user_id = event.data.get("user_id")
        if any(e.get("user_id") == user_id for e in store.all().values()):
            accounts.fire_updated(hass)

    try:
        from homeassistant.auth import EVENT_USER_REMOVED, EVENT_USER_UPDATED  # noqa: PLC0415
    except ImportError:
        EVENT_USER_REMOVED, EVENT_USER_UPDATED = "user_removed", "user_updated"  # noqa: N806
    entry.async_on_unload(hass.bus.async_listen(EVENT_USER_REMOVED, user_removed))
    entry.async_on_unload(hass.bus.async_listen(EVENT_USER_UPDATED, user_updated))


async def _revoke_user(hass: HomeAssistant, store: Any, user_id: str) -> None:
    from . import accounts  # noqa: PLC0415

    callers = await store.async_revoke_user(user_id)
    for caller in callers:
        accounts.sync_issue(hass, caller, store.all()[caller])  # pending: the repair issue comes back
    if callers:
        accounts.fire_updated(hass)


async def _options_updated(hass: HomeAssistant, entry: BridgeConfigEntry) -> None:
    """Options are read live; only the caches need to go. The bridge re-discovers on this event."""
    from . import accounts  # noqa: PLC0415

    entry.runtime_data.invalidate()
    accounts.fire_updated(hass)
