"""Constants for aws-hass-bridge."""

DOMAIN = "aws_hass_bridge"

CONF_LABEL = "label"  # legacy: only kept for the 0.8.0 migration, no longer in the form
CONF_EXPOSE_MODE = "expose_mode"
CONF_EXPOSED_ENTITIES = "exposed_entities"
CONF_EXCLUDED_ENTITIES = "excluded_entities"
EXPOSE_ALL = "all"
EXPOSE_SELECTED = "selected"
EXPOSE_MODES = (EXPOSE_ALL, EXPOSE_SELECTED)
DEFAULT_EXPOSE_MODE = EXPOSE_SELECTED
CONFIG_ENTRY_VERSION = 2
CONF_LOCALE = "locale"
CONF_CATEGORY_LABELS = "category_labels"
CONF_MERGE_LABEL = "merge_label"
CONF_MERGE_DEVICE = "merge_device"
DEFAULT_MERGE_DEVICE = True

# Mirrors homeassistant/components/alexa/const.py:47-64 (CONF_SUPPORTED_LOCALES).
SUPPORTED_LOCALES = (
    "de-DE",
    "en-AU",
    "en-CA",
    "en-GB",
    "en-IN",
    "en-US",
    "es-ES",
    "es-MX",
    "es-US",
    "fr-CA",
    "fr-FR",
    "hi-IN",
    "it-IT",
    "ja-JP",
    "nl-NL",
    "pt-BR",
)

WS_DIRECTIVE = f"{DOMAIN}/directive"
WS_INFO = f"{DOMAIN}/info"
WS_STATUS = f"{DOMAIN}/status"
SIGNAL_STATUS = f"{DOMAIN}_status"
# status older than this (3 heartbeats) = bridge offline
STATUS_MAX_AGE_S = 180
# Bridge device (0.9.0)
SIGNAL_REQUEST = f"{DOMAIN}_request"  # an Alexa directive arrived (throttled)
SIGNAL_ACCOUNTS = f"{DOMAIN}_accounts"  # assigned/pending accounts may have changed
EVENT_REDISCOVER = f"{DOMAIN}_rediscover"  # button: the bridge re-announces every endpoint to Alexa
REQUEST_WRITE_INTERVAL_S = 10.0  # max. state writes of "last Alexa request"
TEST_FILE = "aws_hass_bridge_test.json"

# Alexa accounts (docs/linking.md)
WS_ACCOUNT = f"{DOMAIN}/account"
WS_CALLERS = f"{DOMAIN}/callers"
EVENT_CALLERS_UPDATED = f"{DOMAIN}_callers_updated"
STORAGE_ACCOUNTS = f"{DOMAIN}.accounts"
STORAGE_ACCOUNTS_VERSION = 1
ISSUE_NEW_ACCOUNT = "new_account"
STATUS_PENDING = "pending"
STATUS_ASSIGNED = "assigned"
WS_CAMERA_OFFER = f"{DOMAIN}/camera_offer"
WS_CAMERA_CLOSE = f"{DOMAIN}/camera_close"
