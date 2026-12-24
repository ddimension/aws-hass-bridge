#!/usr/bin/with-contenv bash
# Add-on entrypoint: prepares token and integration, starts the setup UI (ingress) and, once configured, the bridge.
# Never enable `set -x`: the Supervisor token and camera URLs must not reach the log.
set -euo pipefail
umask 077

OPTIONS=${OPTIONS:-/data/options.json}
CONF_DIR=${CONF_DIR:-/config}
HA_CONFIG_DIR=${HA_CONFIG_DIR:-/homeassistant}
INTEGRATION_SRC=${INTEGRATION_SRC:-/opt/integration/aws_hass_bridge}
BIN=${BIN:-/usr/bin/aws-hass-bridge}
RUN_DIR=${RUN_DIR:-/tmp}
LAMBDA_ZIP=${LAMBDA_ZIP:-/opt/lambda.zip}
UI_PORT=${UI_PORT:-8099}

log() { echo "[aws-hass-bridge add-on] $*"; }
die() { log "ERROR: $*"; exit 1; }
opt() { jq -r "$1" "$OPTIONS"; }

# 1. Supervisor access
[ -n "${SUPERVISOR_TOKEN:-}" ] || die "SUPERVISOR_TOKEN is not set (homeassistant_api must be enabled)"
TOKEN_FILE=$RUN_DIR/ha.token
printf '%s' "$SUPERVISOR_TOKEN" >"$TOKEN_FILE"
AUTH_HDR=$RUN_DIR/auth.hdr
printf 'Authorization: Bearer %s\n' "$SUPERVISOR_TOKEN" >"$AUTH_HDR"
export AHB_HA_URL=http://supervisor/core
export AHB_HA_WS_URL=ws://supervisor/core/websocket
export AHB_HA_TOKEN_FILE=$TOKEN_FILE
RUST_LOG=$(opt '.log_level // "info"')
export RUST_LOG

# 2. Integration
if [ "$(opt '.install_integration')" != "false" ]; then
  src_ver=$(jq -r .version "$INTEGRATION_SRC/manifest.json")
  dst=$HA_CONFIG_DIR/custom_components/aws_hass_bridge
  dst_ver=$(jq -r .version "$dst/manifest.json" 2>/dev/null || true)
  if [ "$src_ver" != "$dst_ver" ]; then
    log "installing integration aws_hass_bridge $src_ver (installed: ${dst_ver:-none})"
    mkdir -p "$HA_CONFIG_DIR/custom_components"
    tmp=$dst.new
    rm -rf "$tmp" "$dst.old"
    cp -r "$INTEGRATION_SRC" "$tmp"
    if [ -e "$dst" ]; then mv "$dst" "$dst.old"; fi
    mv "$tmp" "$dst"
    rm -rf "$dst.old"
    msg="Integration aws_hass_bridge $src_ver installed. Restart Home Assistant to load it."
    jq -n --arg m "$msg" '{title: "AWS Hass Bridge", message: $m, notification_id: "aws_hass_bridge_integration"}' |
      curl -sS -f -m 10 -X POST -H @"$AUTH_HDR" \
        -H "Content-Type: application/json" -d @- \
        http://supervisor/core/api/services/persistent_notification/create >/dev/null ||
      log "could not create the HA notification (continuing)"
  else
    log "integration $src_ver is up to date"
  fi
fi

# 3. Setup UI (HA ingress panel) runs next to the bridge, in its own restart loop: a UI problem must never
#    take the bridge down
UI_PID=""
BRIDGE_PID=""
LAMBDA_PID=""
stop_children() {
  trap - EXIT TERM INT
  for p in $LAMBDA_PID $BRIDGE_PID $UI_PID; do kill "$p" 2>/dev/null || true; done
  for p in $LAMBDA_PID $BRIDGE_PID $UI_PID; do wait "$p" 2>/dev/null || true; done
}
trap stop_children EXIT
trap 'exit 143' TERM INT
nap() { sleep "$1" & wait $!; } # interruptible by the trap, unlike a plain sleep

ui_loop() {
  local child=""
  trap '[ -z "$child" ] || kill "$child" 2>/dev/null; exit 0' TERM INT
  while :; do
    "$BIN" setup-ui --conf-dir "$CONF_DIR" --listen "0.0.0.0:$UI_PORT" --lambda-zip "$LAMBDA_ZIP" --options "$OPTIONS" &
    child=$!
    wait "$child" || true
    log "the setup UI exited, restarting in 5 s"
    nap 5
  done
}
mkdir -p "$CONF_DIR"
ui_loop &
UI_PID=$!

# 4. Wait until the bridge can run: configured (config.toml written by the UI or by hand, or the options
#    thing and iot_endpoint), key and certificate present. Nothing here exits: the UI keeps running.
cert=$CONF_DIR/cert.pem
key=$CONF_DIR/key.pem
last_msg=""
say_once() { if [ "$1" != "$last_msg" ]; then log "$1"; last_msg=$1; fi; }
options_set() { [ -n "$(opt '.thing // ""')" ] && [ -n "$(opt '.iot_endpoint // ""')" ]; }
while :; do
  if [ ! -f "$CONF_DIR/config.toml" ] && ! options_set; then
    say_once "not configured yet, open the add-on's web UI (sidebar entry 'Alexa Bridge') to set everything up; waiting"
  elif [ ! -f "$key" ]; then
    if [ -f "$CONF_DIR/config.toml" ]; then
      kg=(--config "$CONF_DIR/config.toml")
    else
      kg=(--cn "$(opt '.thing')")
    fi
    if "$BIN" keygen --dir "$CONF_DIR" "${kg[@]}"; then
      log "generated a new private key and a CSR in $CONF_DIR"
    else
      say_once "keygen failed"
    fi
  elif [ ! -f "$cert" ]; then
    say_once "cert.pem is missing in $CONF_DIR: create the certificate from csr.pem (infra/OpenTofu, docs/setup.md) and save it there, or use the add-on's web UI; waiting"
  else
    break
  fi
  nap 3
done
log "configuration, key and certificate found"

# 6. Config
# TOML of the cameras in the add-on options, minus the ids in $1 (JSON array); $2 = "true" if cameras without
# whep (source "ha") are usable (ha.api = "websocket"). One mapping for both paths below.
camera_blocks() {
  jq -r --argjson skip "$1" --argjson ws "$2" '
    def s: tojson;
    ((.cameras // [])[] | select(.id as $i | ($skip | index($i)) | not) | select($ws or ((.whep // "") != "")) |
      "",
      "[[cameras]]",
      "id = \(.id | s)",
      "name = \(.name | s)",
      (if (.whep // "") != "" then "whep = \(.whep | s)" else empty end),
      (if (.whep_auth // "") != "" then "whep_auth = \(.whep_auth | s)" else empty end),
      (if (.description // "") != "" then "description = \(.description | s)" else empty end),
      (if (.ha_entity // "") != "" then "ha_entity = \(.ha_entity | s)" else empty end),
      (if (.attach_to // "") != "" then "attach_to = \(.attach_to | s)" else empty end),
      (if (.ice_hosts // "") != "" then
        "ice_hosts = [\(.ice_hosts | split(",") | map(gsub("^\\s+|\\s+$"; "")) | map(select(. != "")) | map(s) | join(", "))]"
       else empty end),
      (if (.audio_codec // "") != "" then "audio_codec = \(.audio_codec | s)" else empty end),
      (if .two_way_audio == true then "two_way_audio = true" else empty end))
  ' "$OPTIONS"
}

if [ -f "$CONF_DIR/config.toml" ]; then
  CONFIG=$CONF_DIR/config.toml
  # camera ids already defined in the file (ids only occur in [[cameras]])
  have=$(sed -n 's/^[[:space:]]*id[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$CONFIG" | jq -R . | jq -s -c .)
  if [ "$(opt '(.cameras // []) | length')" != "0" ]; then
    for id in $(jq -r --argjson have "$have" '(.cameras // [])[] | select(.id as $i | $have | index($i)) | .id' "$OPTIONS"); do
      log "camera option '$id' ignored: a camera with this id is already defined in config.toml"
    done
    # a camera without whep needs `api = "websocket"` (config.rs: HaApiMode, default http)
    ws=false
    if grep -Eq '^[[:space:]]*api[[:space:]]*=[[:space:]]*"websocket"' "$CONFIG"; then ws=true; fi
    if [ "$ws" = false ]; then
      for id in $(jq -r '(.cameras // [])[] | select((.whep // "") == "") | .id' "$OPTIONS"); do
        log "camera option '$id' ignored: it has no whep (source ha), which needs api = \"websocket\" in the [ha] section of config.toml"
      done
    fi
    CONFIG=$RUN_DIR/config.toml
    { cat "$CONF_DIR/config.toml"; camera_blocks "$have" "$ws"; } >"$CONFIG"
    log "using config.toml from the add-on config folder plus the camera options; other options are ignored except log_level/install_integration"
  else
    log "using config.toml from the add-on config folder; options are ignored except log_level/install_integration"
  fi
else
  [ -n "$(opt '.thing // ""')" ] || die "option 'thing' is empty"
  [ -n "$(opt '.iot_endpoint // ""')" ] || die "option 'iot_endpoint' is empty"
  CONFIG=$RUN_DIR/config.toml
  {
    jq -r --arg cert "$cert" --arg key "$key" --arg tf "$TOKEN_FILE" '
      def s: tojson;
      "thing = \(.thing | s)",
      "iot_endpoint = \(.iot_endpoint | s)",
      "cert = \($cert | s)",
      "key = \($key | s)",
      "",
      "[ha]",
      "url = \("http://supervisor/core" | s)",
      "api = \("websocket" | s)",
      "token_file = \($tf | s)",
      "deny = [\((.deny // []) | map(s) | join(", "))]"
    ' "$OPTIONS"
    camera_blocks '[]' true
  } >"$CONFIG"
fi

# 7. Run. The add-on lives as long as the bridge: when it exits, the Supervisor restarts the add-on.
log "starting the bridge"
"$BIN" run --config "$CONFIG" &
BRIDGE_PID=$!

# Lambda code of a wizard setup follows the add-on version (in the background, failure is only a warning)
if [ -f "$CONF_DIR/setup.json" ] && [ -f "$CONF_DIR/setup.updater.key" ] && [ -f "$LAMBDA_ZIP" ]; then
  (
    log "checking the Lambda code"
    timeout 300 "$BIN" aws-setup update-lambda --state "$CONF_DIR/setup.json" --lambda-zip "$LAMBDA_ZIP" ||
      log "WARNING: the Lambda update failed or timed out (continuing with the deployed code)"
  ) &
  LAMBDA_PID=$!
fi

rc=0
wait "$BRIDGE_PID" || rc=$?
[ "$rc" -ne 0 ] || rc=1
log "the bridge exited (status $rc), stopping the add-on"
exit "$rc"
