"""Virtual test thermostat `climate.ahb_test` (only when `<config>/aws_hass_bridge_test.json` exists).

For experiments with what the Alexa app accepts: label it "Alexa Skill", change its mode and
setpoints in HA, and patch the Alexa messages for it through the JSON file (see adjust.apply_overrides).
"""

from __future__ import annotations

from typing import Any

from homeassistant.components.climate import (
    ATTR_TARGET_TEMP_HIGH,
    ATTR_TARGET_TEMP_LOW,
    ClimateEntity,
    ClimateEntityFeature,
    HVACMode,
)
from homeassistant.const import ATTR_TEMPERATURE, UnitOfTemperature
from homeassistant.core import HomeAssistant
from homeassistant.helpers.device_registry import DeviceInfo
from homeassistant.helpers.entity_platform import AddEntitiesCallback

from .const import DOMAIN, TEST_FILE

# All test entities (climate, switch, sensor) share this device, so that the merge feature can be tried.
TEST_DEVICE = DeviceInfo(identifiers={(DOMAIN, "ahb_test")}, name="AHB Test")


async def test_file_exists(hass: HomeAssistant) -> bool:
    return await hass.async_add_executor_job(lambda: __import__("os").path.exists(hass.config.path(TEST_FILE)))


async def async_setup_entry(hass: HomeAssistant, entry: Any, async_add_entities: AddEntitiesCallback) -> None:
    if await test_file_exists(hass):
        async_add_entities([TestThermostat()])


class TestThermostat(ClimateEntity):
    _attr_should_poll = False
    _attr_name = "Test Thermostat"
    _attr_unique_id = "ahb_test_thermostat"
    _attr_device_info = TEST_DEVICE
    _attr_temperature_unit = UnitOfTemperature.CELSIUS
    # like a Homematic radiator thermostat: heat-only, one setpoint
    _attr_hvac_modes = [HVACMode.OFF, HVACMode.HEAT, HVACMode.AUTO]
    _attr_supported_features = (
        ClimateEntityFeature.TARGET_TEMPERATURE
        | ClimateEntityFeature.TURN_ON
        | ClimateEntityFeature.TURN_OFF
    )
    _attr_min_temp = 5.0
    _attr_max_temp = 30.0
    _attr_target_temperature_step = 0.5
    _attr_current_temperature = 20.0
    _attr_hvac_mode = HVACMode.HEAT
    _attr_target_temperature = 21.0
    _attr_target_temperature_low = None
    _attr_target_temperature_high = None

    def __init__(self) -> None:
        self.entity_id = "climate.ahb_test"

    async def async_set_hvac_mode(self, hvac_mode: HVACMode) -> None:
        self._attr_hvac_mode = hvac_mode
        if hvac_mode == HVACMode.HEAT_COOL:
            base = self._attr_target_temperature or 21.0
            self._attr_target_temperature_low = self._attr_target_temperature_low or base - 1
            self._attr_target_temperature_high = self._attr_target_temperature_high or base + 3
            self._attr_target_temperature = None
        else:
            self._attr_target_temperature = self._attr_target_temperature or self._attr_target_temperature_low or 21.0
            self._attr_target_temperature_low = None
            self._attr_target_temperature_high = None
        self.async_write_ha_state()

    async def async_set_temperature(self, **kwargs: Any) -> None:
        if (t := kwargs.get(ATTR_TEMPERATURE)) is not None:
            self._attr_target_temperature = t
        if (low := kwargs.get(ATTR_TARGET_TEMP_LOW)) is not None:
            self._attr_target_temperature_low = low
        if (high := kwargs.get(ATTR_TARGET_TEMP_HIGH)) is not None:
            self._attr_target_temperature_high = high
        self.async_write_ha_state()

    async def async_turn_off(self) -> None:
        await self.async_set_hvac_mode(HVACMode.OFF)

    async def async_turn_on(self) -> None:
        await self.async_set_hvac_mode(HVACMode.HEAT)
