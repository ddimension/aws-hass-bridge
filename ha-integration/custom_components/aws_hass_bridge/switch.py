"""Test switch `switch.ahb_test_boost` on the test device (only when the test file exists)."""

from __future__ import annotations

from typing import Any

from homeassistant.components.switch import SwitchEntity
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddEntitiesCallback

from .climate import TEST_DEVICE, test_file_exists


async def async_setup_entry(hass: HomeAssistant, entry: Any, async_add_entities: AddEntitiesCallback) -> None:
    if await test_file_exists(hass):
        async_add_entities([TestBoost()])


class TestBoost(SwitchEntity):
    _attr_should_poll = False
    _attr_name = "Test Boost"
    _attr_unique_id = "ahb_test_boost"
    _attr_device_info = TEST_DEVICE
    _attr_is_on = False

    def __init__(self) -> None:
        self.entity_id = "switch.ahb_test_boost"

    async def async_turn_on(self, **kwargs: Any) -> None:
        self._attr_is_on = True
        self.async_write_ha_state()

    async def async_turn_off(self, **kwargs: Any) -> None:
        self._attr_is_on = False
        self.async_write_ha_state()
