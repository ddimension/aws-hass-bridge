"""Connectivity sensor `binary_sensor.aws_bridge`: on while the bridge pushes its status and is
connected to AWS IoT (status via the `aws_hass_bridge/status` WebSocket command, every heartbeat)."""

from __future__ import annotations

import time
from datetime import timedelta
from typing import Any

from homeassistant.components.binary_sensor import BinarySensorDeviceClass, BinarySensorEntity
from homeassistant.core import HomeAssistant, callback
from homeassistant.helpers.dispatcher import async_dispatcher_connect
from homeassistant.helpers.entity_platform import AddEntitiesCallback
from homeassistant.helpers.event import async_track_time_interval

from .bridge_device import device_info, parse_status
from .const import DOMAIN, SIGNAL_STATUS, STATUS_MAX_AGE_S


async def async_setup_entry(hass: HomeAssistant, entry: Any, async_add_entities: AddEntitiesCallback) -> None:
    async_add_entities([BridgeStatus(entry.entry_id, parse_status(hass.data.get(DOMAIN, {}).get("status"))["version"])])


class BridgeStatus(BinarySensorEntity):
    _attr_should_poll = False
    _attr_has_entity_name = True
    _attr_translation_key = "connection"
    _attr_unique_id = "aws_hass_bridge_status"  # unchanged since 0.6.0
    _attr_device_class = BinarySensorDeviceClass.CONNECTIVITY

    def __init__(self, entry_id: str, version: str | None = None) -> None:
        self.entity_id = "binary_sensor.aws_bridge"  # only used for the first registration
        self._attr_device_info = device_info(entry_id, version)

    def _status(self) -> dict[str, Any]:
        return self.hass.data.get(DOMAIN, {}).get("status") or {}

    @property
    def is_on(self) -> bool:
        st = self._status()
        fresh = time.time() - st.get("received", 0) < STATUS_MAX_AGE_S
        return fresh and bool(st.get("aws_connected"))

    @property
    def extra_state_attributes(self) -> dict[str, Any]:
        st = self._status()
        attrs = {k: st[k] for k in ("version", "aws_connected", "endpoints") if k in st}
        if "received" in st:
            attrs["last_status"] = time.strftime("%Y-%m-%dT%H:%M:%S%z", time.localtime(st["received"]))
        return attrs

    async def async_added_to_hass(self) -> None:
        self.async_on_remove(async_dispatcher_connect(self.hass, SIGNAL_STATUS, self._update))
        # re-evaluate so that a silent bridge turns the sensor off
        self.async_on_remove(async_track_time_interval(self.hass, self._update, timedelta(seconds=30)))

    @callback
    def _update(self, *_: Any) -> None:
        self.async_write_ha_state()
