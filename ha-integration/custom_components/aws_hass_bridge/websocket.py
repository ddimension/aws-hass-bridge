"""WebSocket commands `aws_hass_bridge/directive` and `aws_hass_bridge/info` (admin only)."""

from __future__ import annotations

import importlib
import json
import logging
import os
import time
from typing import Any

from homeassistant.components import websocket_api
from homeassistant.core import Context, HomeAssistant, callback
from homeassistant.helpers.dispatcher import async_dispatcher_send
from homeassistant.loader import async_get_integration
from homeassistant.util.dt import utcnow

from . import accounts, camera_offer, merge, validate
from .bridge_device import parse_status, should_write_request, update_sw_version
from ._compat import vol
from .adjust import (
    ac_category,
    apply_overrides,
    blinds_as_template,
    blinds_directive,
    declare_dual_setpoints,
    report_auto_dual,
    single_setpoint_directive,
    strip_thermostat_power,
)
from .const import (
    DOMAIN,
    SIGNAL_ACCOUNTS,
    SIGNAL_REQUEST,
    SIGNAL_STATUS,
    TEST_FILE,
    WS_ACCOUNT,
    WS_CALLERS,
    WS_CAMERA_CLOSE,
    WS_CAMERA_OFFER,
    WS_DIRECTIVE,
    WS_INFO,
    WS_STATUS,
)

ERR_NOT_LOADED = "not_loaded"
_LOGGER = logging.getLogger(__name__)


def note_request(hass: HomeAssistant) -> None:
    """Remember the time of an Alexa directive; the sensor state is written at most every 10 s."""
    data = hass.data.setdefault(DOMAIN, {})
    data["last_request"] = utcnow()
    now = time.monotonic()
    if should_write_request(data.get("last_request_write"), now):
        data["last_request_write"] = now
        async_dispatcher_send(hass, SIGNAL_REQUEST)


def _step(name: str, response: Any, func: Any) -> Any:
    """One post-processing step `func(response)`. A failure is logged and the step skipped; steps that
    mutate in place may leave the response partly adjusted (better than losing the whole Discover)."""
    try:
        return func(response)
    except Exception:  # noqa: BLE001
        _LOGGER.exception("post-processing step %s failed, keeping the previous response", name)
        return response


async def _astep(name: str, response: Any, func: Any) -> Any:
    try:
        return await func(response)
    except Exception:  # noqa: BLE001
        _LOGGER.exception("post-processing step %s failed, keeping the previous response", name)
        return response


def _validated(hass: HomeAssistant, response: Any) -> Any:
    """Last step, Discover only: repair invalid endpoints and refresh the repair issue. Never raises."""
    if not validate.is_discover(response):
        return response
    found: dict[str, Any] = {}

    def check(r: Any) -> Any:
        fixed, problems = validate.validate_discovery(r)
        found["problems"] = problems
        return fixed

    response = _step("validate_discovery", response, check)
    if "problems" in found:
        try:
            validate.sync_problems(hass, found["problems"])
        except Exception:  # noqa: BLE001 - the issue is informational
            _LOGGER.exception("could not update the invalid_endpoints issue")
    return response


def async_register(hass: HomeAssistant) -> None:
    """websocket_api.async_register_command: websocket_api/__init__.py:77-92."""
    websocket_api.async_register_command(hass, ws_directive)
    websocket_api.async_register_command(hass, ws_info)
    websocket_api.async_register_command(hass, ws_status)
    websocket_api.async_register_command(hass, ws_account)
    websocket_api.async_register_command(hass, ws_callers)
    websocket_api.async_register_command(hass, ws_camera_offer)
    websocket_api.async_register_command(hass, ws_camera_close)


_OVERRIDES: dict[str, Any] = {"mtime": None, "data": None, "checked": 0.0}
# check the test file at most this often (a burst of 50 requests needs one file check)
_OVERRIDES_CHECK_S = 5.0
_MODULES: dict[str, Any] = {}


def _overrides(hass: HomeAssistant) -> Any:
    """Test overrides; re-read only when the file changed, so experiments need no restart."""
    path = hass.config.path(TEST_FILE)
    try:
        mtime = os.stat(path).st_mtime
    except OSError:
        _OVERRIDES.update(mtime=None, data=None)
        return None
    if mtime != _OVERRIDES["mtime"]:
        try:
            with open(path, encoding="utf-8") as f:
                data = json.load(f)
        except (OSError, ValueError):
            data = None
        _OVERRIDES.update(mtime=mtime, data=data)
    return _OVERRIDES["data"]


async def _overrides_cached(hass: HomeAssistant) -> Any:
    now = time.monotonic()
    if now - _OVERRIDES["checked"] >= _OVERRIDES_CHECK_S:
        _OVERRIDES["checked"] = now
        await hass.async_add_executor_job(_overrides, hass)
    return _OVERRIDES["data"]


async def _module(hass: HomeAssistant, name: str) -> Any:
    """Import once (HA's import executor has a single thread), then reuse."""
    if name not in _MODULES:
        _MODULES[name] = await hass.async_add_import_executor_job(importlib.import_module, name)
    return _MODULES[name]


def _config(hass: HomeAssistant) -> Any | None:
    entries = hass.config_entries.async_loaded_entries(DOMAIN)
    return entries[0].runtime_data if entries else None


@websocket_api.websocket_command(
    {
        vol.Required("type"): WS_DIRECTIVE,
        vol.Required("directive"): dict,
        vol.Optional("user_id"): str,
    }
)
@websocket_api.require_admin  # websocket_api/decorators.py:54-69
@websocket_api.async_response  # decorators.py:31-48
async def ws_directive(
    hass: HomeAssistant, connection: websocket_api.ActiveConnection, msg: dict[str, Any]
) -> None:
    """Run one Alexa directive and return the Alexa event JSON, as the HTTP view would."""
    if msg.get("user_id"):  # Alexa requests run as the linked user; bridge-internal ones carry none
        try:
            note_request(hass)
        except Exception:  # noqa: BLE001 - a sensor must never break a directive
            _LOGGER.exception("last request sensor")
    config = _config(hass)
    if config is None:
        connection.send_error(msg["id"], ERR_NOT_LOADED, "aws_hass_bridge is not loaded")
        return
    directive = msg["directive"]
    header = directive.get("header")
    if not isinstance(header, dict) or header.get("payloadVersion") != "3":
        # async_handle_message asserts this (smart_home.py:226)
        connection.send_error(
            msg["id"], websocket_api.ERR_INVALID_FORMAT, "directive.header.payloadVersion must be 3"
        )
        return
    user_id = msg.get("user_id")
    if user_id is not None:
        user = await hass.auth.async_get_user(user_id)
        if user is None or not user.is_active:
            connection.send_error(msg["id"], websocket_api.ERR_NOT_FOUND, "unknown user_id")
            return
    def heat_only(entity_id: str) -> bool:
        state = hass.states.get(entity_id)
        modes = set(state.attributes.get("hvac_modes") or []) if state else set()
        return bool(modes) and not modes & {"cool", "heat_cool"}

    def current_target(entity_id: str) -> Any:
        state = hass.states.get(entity_id)
        return state.attributes.get("temperature") if state else None

    smart_home = await _module(hass, "homeassistant.components.alexa.smart_home")
    merging = await _module(hass, f"{__package__}.merging")
    context = Context(user_id=user_id)

    async def run(directive: dict[str, Any]) -> Any:
        """One directive through HA's Alexa code, then our post-processing (incl. merging)."""
        directive = single_setpoint_directive(directive, heat_only, current_target)
        directive = blinds_directive(directive)
        response = await smart_home.async_handle_message(  # smart_home.py:213-219
            hass, config, {"directive": directive}, context=context, enabled=True
        )
        response = _step("strip_thermostat_power", response, strip_thermostat_power)
        response = await _astep(
            "merge_response", response, lambda r: merging.merge_response(hass, config, smart_home, r, context)
        )
        response = _step("tag_devices", response, lambda r: merging.tag_devices(hass, r))
        response = _step("declare_dual_setpoints", response, lambda r: declare_dual_setpoints(r, heat_only))
        response = _step("report_auto_dual", response, lambda r: report_auto_dual(r, heat_only))
        response = _step("ac_category", response, lambda r: ac_category(r, heat_only))
        response = _step("blinds_as_template", response, blinds_as_template)
        overrides = await _overrides_cached(hass)
        response = _step("apply_overrides", response, lambda r: apply_overrides(r, overrides))
        return _validated(hass, response)

    route = merge.route_directive(directive)
    if route is not None:
        response = await merging.handle_routed(hass, config, smart_home, directive, route, context, run)
    else:
        response = await run(directive)
    connection.send_result(msg["id"], response)


async def _exposed_count(hass: HomeAssistant, config: Any) -> int | None:
    """Entities Alexa would get: HA's own list filtered by `should_expose` (None if unavailable)."""
    try:
        from homeassistant.components.alexa import entities as alexa_entities  # noqa: PLC0415

        # async_get_entities lists every Alexa-capable entity; the Discover handler filters later
        return sum(
            1 for e in alexa_entities.async_get_entities(hass, config) if config.should_expose(e.entity_id)
        )
    except Exception:  # noqa: BLE001 - informational only
        try:
            return sum(1 for eid in hass.states.async_entity_ids() if config.should_expose(eid))
        except Exception:  # noqa: BLE001
            return None


@websocket_api.websocket_command({vol.Required("type"): WS_INFO})
@websocket_api.require_admin
@websocket_api.async_response
async def ws_info(
    hass: HomeAssistant, connection: websocket_api.ActiveConnection, msg: dict[str, Any]
) -> None:
    """Version and effective options, used by the bridge's `doctor`."""
    config = _config(hass)
    if config is None:
        connection.send_error(msg["id"], ERR_NOT_LOADED, "aws_hass_bridge is not loaded")
        return
    integration = await async_get_integration(hass, DOMAIN)
    connection.send_result(
        msg["id"],
        {
            "version": str(integration.version),
            "expose_mode": config.expose_mode,
            "exposed_count": await _exposed_count(hass, config),
            "locale": config.locale,
            "category_labels": config.category_labels,
            "merge_label": config.merge_label,
            "merge_device": config.merge_device,
            "discovery_problems": len(hass.data.get(DOMAIN, {}).get("discovery_problems") or []),
        },
    )


@websocket_api.websocket_command(
    # one dict, so a newer bridge with more fields does not break an older integration
    {vol.Required("type"): WS_STATUS, vol.Required("status"): dict}
)
@websocket_api.require_admin
@callback
def ws_status(hass: HomeAssistant, connection: websocket_api.ActiveConnection, msg: dict[str, Any]) -> None:
    """Bridge health, pushed on every heartbeat; shown by binary_sensor.aws_bridge."""
    status = dict(msg["status"])
    status["received"] = time.time()
    hass.data.setdefault(DOMAIN, {})["status"] = status
    try:
        update_sw_version(hass, parse_status(status)["version"])
    except Exception:  # noqa: BLE001 - cosmetic
        _LOGGER.debug("could not update the device sw_version", exc_info=True)
    async_dispatcher_send(hass, SIGNAL_STATUS)
    connection.send_result(msg["id"])


@websocket_api.websocket_command({vol.Required("type"): WS_ACCOUNT, vol.Required("account"): dict})
@websocket_api.require_admin
@websocket_api.async_response
async def ws_account(
    hass: HomeAssistant, connection: websocket_api.ActiveConnection, msg: dict[str, Any]
) -> None:
    """A new Alexa account linked the skill (docs/linking.md): store it, raise a repair issue."""
    store = accounts.get_store(hass)
    if store is None:
        connection.send_error(msg["id"], ERR_NOT_LOADED, "aws_hass_bridge is not loaded")
        return
    try:
        caller, name, email = accounts.parse_account(msg["account"])
    except ValueError as err:
        connection.send_error(msg["id"], websocket_api.ERR_INVALID_FORMAT, str(err))
        return
    await store.async_upsert_pending(caller, name, email)
    accounts.sync_issue(hass, caller, store.all()[caller])  # no-op for assigned accounts
    async_dispatcher_send(hass, SIGNAL_ACCOUNTS)  # pending count of the accounts sensor
    connection.send_result(msg["id"])


@websocket_api.websocket_command({vol.Required("type"): WS_CALLERS})
@websocket_api.require_admin
@websocket_api.async_response
async def ws_callers(hass: HomeAssistant, connection: websocket_api.ActiveConnection, msg: dict[str, Any]) -> None:
    """Assigned accounts for the bridge: {"callers": {caller: {user_id, labels, name}}}.

    Accounts whose HA user is gone or deactivated are left out; `labels` are names resolved from the
    stored ids (null = all, [] = a restriction whose labels were deleted = nothing)."""
    store = accounts.get_store(hass)
    if store is None:
        connection.send_error(msg["id"], ERR_NOT_LOADED, "aws_hass_bridge is not loaded")
        return
    connection.send_result(msg["id"], {"callers": await accounts.async_assigned_for_bridge(hass, store)})


ERR_CAMERA = "camera_error"


def _camera_sessions(hass: HomeAssistant) -> camera_offer.Sessions:
    """session_id -> (camera entity_id, start) of the open WebRTC sessions."""
    return hass.data.setdefault(DOMAIN, {}).setdefault("camera_sessions", {})


def _camera_subs(hass: HomeAssistant) -> dict[str, tuple[Any, Any]]:
    """session_id -> (connection, message id) of the cleanup registered in `connection.subscriptions`."""
    return hass.data.setdefault(DOMAIN, {}).setdefault("camera_subs", {})


def _forget_sub(hass: HomeAssistant, session_id: str) -> None:
    entry = _camera_subs(hass).pop(session_id, None)
    if entry is not None:
        entry[0].subscriptions.pop(entry[1], None)


def _camera_lookup(hass: HomeAssistant, entity_id: str) -> Any | None:
    """The camera entity even when it is switched off (a session to close must still be found)."""
    from homeassistant.components.camera.const import DATA_COMPONENT  # noqa: PLC0415

    component = hass.data.get(DATA_COMPONENT)
    return component.get_entity(entity_id) if component is not None else None


def _close_camera_session(hass: HomeAssistant, session_id: str) -> None:
    camera_offer.close_by_id(_camera_sessions(hass), lambda eid: _camera_lookup(hass, eid), session_id)
    _forget_sub(hass, session_id)


def close_camera_sessions(hass: HomeAssistant) -> None:
    """Close every open camera session (integration unload)."""
    for session_id in list(_camera_sessions(hass)):
        _close_camera_session(hass, session_id)


@websocket_api.websocket_command(
    {
        vol.Required("type"): WS_CAMERA_OFFER,
        vol.Required("entity_id"): str,
        vol.Required("offer"): str,
        vol.Optional("gather_ms"): int,
        vol.Optional("budget_ms"): int,
    }
)
@websocket_api.require_admin
@websocket_api.async_response
async def ws_camera_offer(
    hass: HomeAssistant, connection: websocket_api.ActiveConnection, msg: dict[str, Any]
) -> None:
    """WebRTC offer to an HA camera (built-in or external go2rtc behind it): {session_id, answer}.

    The answer has the candidates of `gather_ms` (default 1500, max 3000) merged in, the whole call stops
    after `budget_ms` (default 2700, see camera_offer.py). Camera lookup and WebRTC check as
    camera/webrtc.py:require_webrtc_support (webrtc.py:213-249). Error texts are fixed: provider or exception
    text may contain stream URLs."""
    if _config(hass) is None:
        connection.send_error(msg["id"], ERR_NOT_LOADED, "aws_hass_bridge is not loaded")
        return
    from homeassistant.components.camera.const import StreamType  # noqa: PLC0415
    from homeassistant.components.camera.helper import get_camera_from_entity_id  # noqa: PLC0415
    from homeassistant.exceptions import HomeAssistantError  # noqa: PLC0415

    try:
        camera = get_camera_from_entity_id(hass, msg["entity_id"])
        supported = StreamType.WEB_RTC in camera.camera_capabilities.frontend_stream_types
    except HomeAssistantError as err:
        _LOGGER.debug("camera %s: %s", msg["entity_id"], type(err).__name__)
        supported = False
    if not supported:
        connection.send_error(msg["id"], ERR_CAMERA, camera_offer.MSG_UNAVAILABLE)
        return
    sessions = _camera_sessions(hass)
    camera_offer.sweep(sessions, lambda eid: _camera_lookup(hass, eid), time.monotonic())
    session_id = camera_offer.new_session_id()
    sessions[session_id] = (msg["entity_id"], time.monotonic())
    # like camera/webrtc.py:ws_webrtc_offer (webrtc.py:274): closing the connection closes the session
    connection.subscriptions[msg["id"]] = lambda: _close_camera_session(hass, session_id)
    _camera_subs(hass)[session_id] = (connection, msg["id"])
    try:
        answer = await camera_offer.negotiate(
            camera,
            msg["offer"],
            session_id,
            camera_offer.clamp_gather_ms(msg.get("gather_ms", camera_offer.DEFAULT_GATHER_MS)),
            camera_offer.clamp_budget_ms(msg.get("budget_ms", camera_offer.DEFAULT_BUDGET_MS)),
        )
    except camera_offer.CameraOfferError as err:
        _close_camera_session(hass, session_id)
        connection.send_error(msg["id"], ERR_CAMERA, str(err))
        return
    except Exception as err:  # noqa: BLE001 - provider bugs
        _LOGGER.debug("camera offer for %s: %s", msg["entity_id"], type(err).__name__)
        _close_camera_session(hass, session_id)
        connection.send_error(msg["id"], ERR_CAMERA, camera_offer.MSG_FAILED)
        return
    except BaseException:  # cancelled: negotiate closed the HA side
        _close_camera_session(hass, session_id)
        raise
    connection.send_result(msg["id"], {"session_id": session_id, "answer": answer})


@websocket_api.websocket_command({vol.Required("type"): WS_CAMERA_CLOSE, vol.Required("session_id"): str})
@websocket_api.require_admin
@callback
def ws_camera_close(hass: HomeAssistant, connection: websocket_api.ActiveConnection, msg: dict[str, Any]) -> None:
    """Close a camera session; unknown ids are ignored."""
    _close_camera_session(hass, msg["session_id"])
    connection.send_result(msg["id"])
