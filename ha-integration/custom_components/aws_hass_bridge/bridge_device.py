"""The bridge as one HA device: shared device info and pure helpers (no HA imports at module level)."""

from __future__ import annotations

from typing import Any

from .const import DOMAIN, REQUEST_WRITE_INTERVAL_S, STATUS_ASSIGNED, STATUS_PENDING

DEVICE_NAME = "AWS Hass Bridge"


def parse_status(status: Any) -> dict[str, Any]:
    """Tolerant view of the status the bridge pushes: {version: str|None, aws_connected: bool, endpoints: int|None}.
    A newer or older bridge may send other fields or omit these; wrong types become None/False."""
    st = status if isinstance(status, dict) else {}
    version = st.get("version")
    endpoints = st.get("endpoints")
    return {
        "version": version.strip() if isinstance(version, str) and version.strip() else None,
        "aws_connected": st.get("aws_connected") is True,
        "endpoints": endpoints if isinstance(endpoints, int) and not isinstance(endpoints, bool) and endpoints >= 0 else None,
    }


def should_write_request(last_write: float | None, now: float, interval: float = REQUEST_WRITE_INTERVAL_S) -> bool:
    """Throttle for the "last Alexa request" state: at most one write per `interval` seconds (monotonic clock)."""
    return last_write is None or now - last_write >= interval or now < last_write


def count_accounts(accounts: Any) -> tuple[int, int]:
    """(assigned, pending) from the stored accounts `{caller: {status, ...}}`."""
    if not isinstance(accounts, dict):
        return 0, 0
    entries = [e for e in accounts.values() if isinstance(e, dict)]
    return (
        sum(1 for e in entries if e.get("status") == STATUS_ASSIGNED),
        sum(1 for e in entries if e.get("status") == STATUS_PENDING),
    )


def device_info(entry_id: str, sw_version: str | None = None) -> Any:
    """DeviceInfo shared by all bridge entities (identifiers (DOMAIN, entry_id))."""
    from homeassistant.helpers.device_registry import DeviceEntryType, DeviceInfo  # noqa: PLC0415

    info = DeviceInfo(
        identifiers={(DOMAIN, entry_id)},
        name=DEVICE_NAME,
        manufacturer="aws-hass-bridge",
        model="Alexa bridge",
        entry_type=DeviceEntryType.SERVICE,
    )
    if sw_version:  # a present key, even None, would overwrite the version set from the status
        info["sw_version"] = sw_version
    return info


def update_sw_version(hass: Any, version: str | None) -> None:
    """Device `sw_version` follows the bridge version (device_info is only read when an entity is added)."""
    if not version:
        return
    from homeassistant.helpers import device_registry as dr  # noqa: PLC0415

    registry = dr.async_get(hass)
    for entry in hass.config_entries.async_loaded_entries(DOMAIN):
        device = registry.async_get_device(identifiers={(DOMAIN, entry.entry_id)})
        if device is not None and device.sw_version != version:
            registry.async_update_device(device.id, sw_version=version)
