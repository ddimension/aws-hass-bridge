"""Schema library: HA 2026.12 uses `probatio` (alexa/__init__.py:8, websocket_api/decorators.py:7)."""

try:
    import probatio as vol
except ImportError:  # older Home Assistant
    import voluptuous as vol  # type: ignore[no-redef]

__all__ = ["vol"]
