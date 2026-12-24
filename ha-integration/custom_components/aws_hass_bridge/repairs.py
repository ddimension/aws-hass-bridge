"""Fix flow of the repair issue "new Alexa account": assign an HA user (and optional labels)."""

from __future__ import annotations

from typing import Any

from homeassistant.components.repairs import RepairsFlow
from homeassistant.core import HomeAssistant
from homeassistant.data_entry_flow import FlowResult
from homeassistant.helpers import selector

from ._compat import vol
from .accounts import (
    existing_label_ids,
    display_name,
    fire_updated,
    get_store,
    user_options,
)

CONF_USER_ID = "user_id"
CONF_LABELS = "labels"


async def async_create_fix_flow(
    hass: HomeAssistant, issue_id: str, data: dict[str, str | int | float | None] | None
) -> RepairsFlow:
    """Called by repairs/issue_handler.py (RepairsFlowManager.async_create_flow)."""
    return AccountRepairFlow()


class AccountRepairFlow(RepairsFlow):
    """`self.data` = issue data ({"caller"}); finishing with create_entry deletes the issue
    (issue_handler.py `async_finish_flow`)."""

    async def async_step_init(self, user_input: dict[str, Any] | None = None) -> FlowResult:
        # the flow manager passes {"issue_id": …} as user_input of the first step
        return await self.async_step_assign()

    async def async_step_assign(self, user_input: dict[str, Any] | None = None) -> FlowResult:
        store = get_store(self.hass)
        caller = (self.data or {}).get("caller")
        entry = store.all().get(caller) if store and caller else None
        if entry is None:
            return self.async_abort(reason="unknown_account")
        if user_input is not None:
            await store.async_assign(
                caller, user_input[CONF_USER_ID], user_input.get(CONF_LABELS)  # label ids
            )
            fire_updated(self.hass)
            return self.async_create_entry(data={})
        name, email = display_name(caller, entry)
        label_ids = existing_label_ids(self.hass, entry.get("label_ids"))  # kept from an earlier assignment
        schema = vol.Schema(
            {
                vol.Required(CONF_USER_ID): selector.SelectSelector(
                    selector.SelectSelectorConfig(options=await user_options(self.hass))
                ),
                vol.Optional(CONF_LABELS, default=label_ids): selector.LabelSelector(
                    selector.LabelSelectorConfig(multiple=True)
                ),
            }
        )
        return self.async_show_form(
            step_id="assign",
            data_schema=schema,
            description_placeholders={"name": name, "email": email},
        )
