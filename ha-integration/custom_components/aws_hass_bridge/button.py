"""Button `button.aws_bridge_rediscover`: announce all endpoints to Alexa again."""

from __future__ import annotations

from typing import Any

from homeassistant.components.button import ButtonEntity
from homeassistant.const import EntityCategory
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddEntitiesCallback

from .bridge_device import device_info
from .const import EVENT_REDISCOVER


async def async_setup_entry(hass: HomeAssistant, entry: Any, async_add_entities: AddEntitiesCallback) -> None:
    async_add_entities([RediscoverButton(entry.entry_id)])


class RediscoverButton(ButtonEntity):
    """Fires `aws_hass_bridge_rediscover`; the bridge (debounced 30 s) sends AddOrUpdateReport for every endpoint."""

    _attr_should_poll = False
    _attr_has_entity_name = True
    _attr_translation_key = "rediscover"
    _attr_entity_category = EntityCategory.CONFIG

    def __init__(self, entry_id: str) -> None:
        self.entity_id = "button.aws_bridge_rediscover"
        self._attr_unique_id = f"{entry_id}_rediscover"
        self._attr_device_info = device_info(entry_id)

    async def async_press(self) -> None:
        self.hass.bus.async_fire(EVENT_REDISCOVER)
