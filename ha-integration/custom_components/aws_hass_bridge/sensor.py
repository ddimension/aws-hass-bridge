"""Bridge device sensors (version, integration version, Alexa devices, last request, accounts) and the
test sensor `sensor.ahb_test_humidity` on the test device (only when the test file exists)."""

from __future__ import annotations

from datetime import datetime
from typing import Any

from homeassistant.components.sensor import SensorDeviceClass, SensorEntity, SensorStateClass
from homeassistant.const import PERCENTAGE, EntityCategory
from homeassistant.core import HomeAssistant, callback
from homeassistant.helpers.dispatcher import async_dispatcher_connect
from homeassistant.helpers.entity_platform import AddEntitiesCallback
from homeassistant.loader import async_get_integration

from .bridge_device import count_accounts, device_info, parse_status
from .climate import TEST_DEVICE, test_file_exists
from .const import DOMAIN, EVENT_CALLERS_UPDATED, SIGNAL_ACCOUNTS, SIGNAL_REQUEST, SIGNAL_STATUS


async def async_setup_entry(hass: HomeAssistant, entry: Any, async_add_entities: AddEntitiesCallback) -> None:
    integration = await async_get_integration(hass, DOMAIN)
    entities: list[SensorEntity] = [
        BridgeVersion(entry.entry_id),
        IntegrationVersion(entry.entry_id, str(integration.version)),
        AlexaDevices(entry.entry_id),
        LastRequest(entry.entry_id),
        LinkedAccounts(entry.entry_id),
    ]
    if await test_file_exists(hass):
        entities.append(TestHumidity())
    async_add_entities(entities)


class BridgeSensor(SensorEntity):
    """Base: has_entity_name sensor of the bridge device, refreshed by dispatcher signals."""

    _attr_should_poll = False
    _attr_has_entity_name = True
    _signals: tuple[str, ...] = (SIGNAL_STATUS,)
    _key = ""

    def __init__(self, entry_id: str) -> None:
        self._attr_translation_key = self._key
        self.entity_id = f"sensor.aws_bridge_{self._key}"
        self._attr_unique_id = f"{entry_id}_{self._key}"
        self._attr_device_info = device_info(entry_id)

    def _status(self) -> dict[str, Any]:
        return parse_status(self.hass.data.get(DOMAIN, {}).get("status"))

    async def async_added_to_hass(self) -> None:
        for signal in self._signals:
            self.async_on_remove(async_dispatcher_connect(self.hass, signal, self._update))

    @callback
    def _update(self, *_: Any) -> None:
        self.async_write_ha_state()


class BridgeVersion(BridgeSensor):
    _key = "bridge_version"
    _attr_entity_category = EntityCategory.DIAGNOSTIC

    @property
    def native_value(self) -> str | None:
        return self._status()["version"]


class IntegrationVersion(BridgeSensor):
    _key = "integration_version"
    _attr_entity_category = EntityCategory.DIAGNOSTIC

    def __init__(self, entry_id: str, version: str) -> None:
        super().__init__(entry_id)
        self._attr_native_value = version


class AlexaDevices(BridgeSensor):
    _key = "alexa_devices"
    _attr_state_class = SensorStateClass.MEASUREMENT

    @property
    def native_value(self) -> int | None:
        return self._status()["endpoints"]


class LastRequest(BridgeSensor):
    """Time of the last Alexa directive (written at most every 10 s, see websocket.note_request)."""

    _key = "last_request"
    _signals = (SIGNAL_REQUEST,)
    _attr_device_class = SensorDeviceClass.TIMESTAMP

    @property
    def native_value(self) -> datetime | None:
        return self.hass.data.get(DOMAIN, {}).get("last_request")


class LinkedAccounts(BridgeSensor):
    """Assigned Alexa accounts; attribute `pending` = accounts waiting for an HA user."""

    _key = "linked_accounts"
    _signals = (SIGNAL_ACCOUNTS, SIGNAL_STATUS)

    def _counts(self) -> tuple[int, int]:
        store = self.hass.data.get(DOMAIN, {}).get("accounts")
        return count_accounts(store.all() if store is not None else {})

    @property
    def native_value(self) -> int:
        return self._counts()[0]

    @property
    def extra_state_attributes(self) -> dict[str, Any]:
        return {"pending": self._counts()[1]}

    async def async_added_to_hass(self) -> None:
        await super().async_added_to_hass()
        self.async_on_remove(self.hass.bus.async_listen(EVENT_CALLERS_UPDATED, self._update))


class TestHumidity(SensorEntity):
    _attr_should_poll = False
    _attr_name = "Test Luftfeuchte"
    _attr_unique_id = "ahb_test_humidity"
    _attr_device_info = TEST_DEVICE
    _attr_device_class = SensorDeviceClass.HUMIDITY
    _attr_state_class = SensorStateClass.MEASUREMENT
    _attr_native_unit_of_measurement = PERCENTAGE
    _attr_native_value = 55

    def __init__(self) -> None:
        self.entity_id = "sensor.ahb_test_humidity"
