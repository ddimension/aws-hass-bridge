"""Config flow (single instance) and options flow."""

from __future__ import annotations

from typing import Any

from homeassistant.config_entries import (
    ConfigEntry,
    ConfigFlow,
    ConfigFlowResult,
    OptionsFlow,
)
from homeassistant.core import callback
from homeassistant.helpers import selector

from ._compat import vol
from .accounts import (
    display_name,
    fire_updated,
    delete_issue,
    existing_label_ids,
    get_store,
    sync_issue,
    user_options,
)
from .const import (
    CONF_CATEGORY_LABELS,
    CONF_EXCLUDED_ENTITIES,
    CONF_EXPOSE_MODE,
    CONF_EXPOSED_ENTITIES,
    CONF_LABEL,
    CONFIG_ENTRY_VERSION,
    DEFAULT_EXPOSE_MODE,
    EXPOSE_MODES,
    CONF_LOCALE,
    CONF_MERGE_DEVICE,
    CONF_MERGE_LABEL,
    DEFAULT_MERGE_DEVICE,
    DOMAIN,
    STATUS_ASSIGNED,
    SUPPORTED_LOCALES,
)
from .resolve import (
    DEFAULT_CATEGORY_LABELS,
    DEFAULT_LOCALE,
    DEFAULT_MERGE_LABEL,
    CategoryParseError,
    format_category_labels,
    parse_category_labels,
)


def _entities(value: Any) -> list[str]:
    return sorted({str(v) for v in value or ()})


def _schema(d: dict[str, Any]) -> Any:
    return vol.Schema(
        {
            vol.Required(CONF_EXPOSE_MODE, default=d[CONF_EXPOSE_MODE]): selector.SelectSelector(
                selector.SelectSelectorConfig(
                    options=list(EXPOSE_MODES),
                    translation_key=CONF_EXPOSE_MODE,
                    mode=selector.SelectSelectorMode.DROPDOWN,
                )
            ),
            # suggested_value, not default: a cleared list must stay empty (a default would come back)
            vol.Optional(CONF_EXPOSED_ENTITIES, description={"suggested_value": d[CONF_EXPOSED_ENTITIES]}): selector.EntitySelector(selector.EntitySelectorConfig(multiple=True)),
            # suggested_value, not default: a cleared list must stay empty (a default would come back)
            vol.Optional(CONF_EXCLUDED_ENTITIES, description={"suggested_value": d[CONF_EXCLUDED_ENTITIES]}): selector.EntitySelector(selector.EntitySelectorConfig(multiple=True)),
            vol.Required(CONF_LOCALE, default=d[CONF_LOCALE]): vol.In(SUPPORTED_LOCALES),
            vol.Optional(CONF_CATEGORY_LABELS, default=d[CONF_CATEGORY_LABELS]): str,
            vol.Optional(CONF_MERGE_LABEL, default=d[CONF_MERGE_LABEL]): str,
            vol.Optional(CONF_MERGE_DEVICE, default=d[CONF_MERGE_DEVICE]): bool,
        }
    )


def _defaults(source: Any) -> dict[str, Any]:
    """Form values from stored options (or a previous submit)."""
    categories = source.get(CONF_CATEGORY_LABELS, DEFAULT_CATEGORY_LABELS)
    return {
        CONF_EXPOSE_MODE: source.get(CONF_EXPOSE_MODE, DEFAULT_EXPOSE_MODE),
        CONF_EXPOSED_ENTITIES: _entities(source.get(CONF_EXPOSED_ENTITIES)),
        CONF_EXCLUDED_ENTITIES: _entities(source.get(CONF_EXCLUDED_ENTITIES)),
        CONF_LOCALE: source.get(CONF_LOCALE, DEFAULT_LOCALE),
        CONF_CATEGORY_LABELS: categories if isinstance(categories, str) else format_category_labels(categories),
        CONF_MERGE_LABEL: source.get(CONF_MERGE_LABEL, DEFAULT_MERGE_LABEL),
        CONF_MERGE_DEVICE: source.get(CONF_MERGE_DEVICE, DEFAULT_MERGE_DEVICE),
    }


def _clean(user_input: dict[str, Any]) -> tuple[dict[str, Any], dict[str, str]]:
    """Validate the form. Returns (options, errors). The legacy `label` is added by the caller."""
    errors: dict[str, str] = {}
    mode = user_input.get(CONF_EXPOSE_MODE, DEFAULT_EXPOSE_MODE)
    if mode not in EXPOSE_MODES:
        errors[CONF_EXPOSE_MODE] = "invalid_mode"
    categories: dict[str, str] = {}
    try:
        categories = parse_category_labels(user_input.get(CONF_CATEGORY_LABELS, ""))
    except CategoryParseError as err:
        errors[CONF_CATEGORY_LABELS] = err.code
    merge_label = str(user_input.get(CONF_MERGE_LABEL, DEFAULT_MERGE_LABEL)).strip()
    if not merge_label:
        errors[CONF_MERGE_LABEL] = "empty_label"
    return (
        {
            CONF_EXPOSE_MODE: mode,
            CONF_EXPOSED_ENTITIES: _entities(user_input.get(CONF_EXPOSED_ENTITIES)),
            CONF_EXCLUDED_ENTITIES: _entities(user_input.get(CONF_EXCLUDED_ENTITIES)),
            CONF_LOCALE: user_input[CONF_LOCALE],
            CONF_CATEGORY_LABELS: categories,
            CONF_MERGE_LABEL: merge_label,
            CONF_MERGE_DEVICE: bool(user_input.get(CONF_MERGE_DEVICE, DEFAULT_MERGE_DEVICE)),
        },
        errors,
    )


class AwsHassBridgeConfigFlow(ConfigFlow, domain=DOMAIN):
    """One instance only (also enforced by `single_config_entry` in manifest.json)."""

    VERSION = CONFIG_ENTRY_VERSION

    async def async_step_user(self, user_input: dict[str, Any] | None = None) -> ConfigFlowResult:
        if self._async_current_entries():
            return self.async_abort(reason="single_instance_allowed")
        errors: dict[str, str] = {}
        if user_input is not None:
            options, errors = _clean(user_input)
            if not errors:
                return self.async_create_entry(title="aws-hass-bridge", data={}, options=options)
        return self.async_show_form(
            step_id="user",
            data_schema=_schema(_defaults(user_input or {})),
            errors=errors,
        )

    @staticmethod
    @callback
    def async_get_options_flow(config_entry: ConfigEntry) -> OptionsFlow:
        return AwsHassBridgeOptionsFlow()


class AwsHassBridgeOptionsFlow(OptionsFlow):
    """Menu: settings (label, locale, ...) and Alexa accounts (`self.config_entry` is set by HA)."""

    def __init__(self) -> None:
        self._caller: str | None = None

    async def async_step_init(self, user_input: dict[str, Any] | None = None) -> ConfigFlowResult:
        # config_entries.py: OptionsFlow steps may return async_show_menu (data_entry_flow.py)
        return self.async_show_menu(step_id="init", menu_options=["settings", "accounts"])

    async def async_step_settings(self, user_input: dict[str, Any] | None = None) -> ConfigFlowResult:
        errors: dict[str, str] = {}
        if user_input is not None:
            options, errors = _clean(user_input)
            if not errors:
                if CONF_LABEL in self.config_entry.options:  # legacy value, kept for the migration only
                    options[CONF_LABEL] = self.config_entry.options[CONF_LABEL]
                return self.async_create_entry(data=options)
        return self.async_show_form(
            step_id="settings",
            data_schema=_schema(_defaults(user_input or self.config_entry.options)),
            errors=errors,
        )

    async def async_step_accounts(self, user_input: dict[str, Any] | None = None) -> ConfigFlowResult:
        """Pick one of the accounts that linked the skill."""
        store = get_store(self.hass)
        accounts = store.all() if store else {}
        if not accounts:
            return self.async_abort(reason="no_accounts")
        if user_input is not None:
            self._caller = user_input["account"]
            return await self.async_step_account()
        options = []
        for caller, entry in accounts.items():
            name, email = display_name(caller, entry)
            mark = "\u2713" if entry.get("status") == STATUS_ASSIGNED else "\u2026"  # check = assigned, dots = pending
            options.append({"value": caller, "label": f"{mark} {name} ({email})"})
        return self.async_show_form(
            step_id="accounts",
            data_schema=vol.Schema(
                {
                    vol.Required("account"): selector.SelectSelector(
                        selector.SelectSelectorConfig(options=options)
                    )
                }
            ),
        )

    async def async_step_account(self, user_input: dict[str, Any] | None = None) -> ConfigFlowResult:
        """Assign, change or revoke one account; the entry options stay as they are."""
        store = get_store(self.hass)
        entry = store.all().get(self._caller) if store and self._caller else None
        if entry is None:
            return self.async_abort(reason="no_accounts")
        caller = self._caller
        errors: dict[str, str] = {}
        if user_input is not None:
            if user_input.get("forget"):
                await store.async_forget(caller)
                delete_issue(self.hass, caller)
                fire_updated(self.hass)
                return self.async_create_entry(data=self.config_entry.options)
            if user_input.get("revoke"):
                await store.async_revoke(caller)
            elif user_input.get("user_id"):
                if entry.get("label_ids") and not user_input.get("labels"):
                    # stored restriction (possibly to labels deleted since): never widen to "all" silently
                    errors["labels"] = "labels_required"
                else:
                    await store.async_assign(caller, user_input["user_id"], user_input.get("labels"))
            else:
                errors["user_id"] = "user_required"
            if not errors:
                sync_issue(self.hass, caller, store.all()[caller])  # revoke -> pending issue again
                fire_updated(self.hass)
                # nothing to change in the options: pass them through unchanged
                return self.async_create_entry(data=self.config_entry.options)
        users = await user_options(self.hass)
        fields: dict[Any, Any] = {}
        current_user = entry.get("user_id")
        if current_user and any(u["value"] == current_user for u in users):
            fields[vol.Optional("user_id", default=current_user)] = selector.SelectSelector(
                selector.SelectSelectorConfig(options=users)
            )
        else:
            fields[vol.Optional("user_id")] = selector.SelectSelector(
                selector.SelectSelectorConfig(options=users)
            )
        label_ids = existing_label_ids(self.hass, entry.get("label_ids"))
        fields[vol.Optional("labels", default=label_ids)] = selector.LabelSelector(
            selector.LabelSelectorConfig(multiple=True)
        )
        fields[vol.Optional("revoke", default=False)] = bool
        fields[vol.Optional("forget", default=False)] = bool
        name, email = display_name(caller, entry)
        return self.async_show_form(
            step_id="account",
            data_schema=vol.Schema(fields),
            description_placeholders={"name": name, "email": email},
            errors=errors,
        )
