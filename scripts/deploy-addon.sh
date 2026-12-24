#!/usr/bin/env bash
# Copy the assembled add-on to a Home Assistant host and install or rebuild it.
# Usage: HOST=root@ha scripts/deploy-addon.sh      (run `make addon` first)
# Env: HOST (required), DIST (default dist), REMOTE_DIR (default /root/local_apps/aws_hass_bridge,
#      the local apps folder as seen in the SSH add-on), START=1 to start the add-on afterwards.
set -euo pipefail

: "${HOST:?set HOST, e.g. HOST=root@homeassistant}"
DIST=${DIST:-dist}
REMOTE_DIR=${REMOTE_DIR:-/root/local_apps/aws_hass_bridge}
SRC=$DIST/addon/aws_hass_bridge
SLUG=local_aws_hass_bridge
[ -d "$SRC" ] || { echo "missing $SRC, run 'make addon' first" >&2; exit 1; }

STAGE=$(dirname "$REMOTE_DIR")/.$(basename "$REMOTE_DIR").new
OLD=$(dirname "$REMOTE_DIR")/.$(basename "$REMOTE_DIR").old

echo "copying $SRC to $HOST:$REMOTE_DIR"
tar -C "$SRC" -cf - . | ssh "$HOST" "set -e; rm -rf '$STAGE' '$OLD'; mkdir -p '$STAGE'; tar -C '$STAGE' -xf -; \
  if [ -e '$REMOTE_DIR' ]; then mv '$REMOTE_DIR' '$OLD'; fi; mv '$STAGE' '$REMOTE_DIR'; rm -rf '$OLD'"

# The HA CLI calls add-ons "apps" in newer releases.
ssh "$HOST" bash -s -- "$SLUG" "${START:-0}" <<'REMOTE'
set -euo pipefail
slug=$1 start=$2
if ha apps list >/dev/null 2>&1; then cmd=apps; else cmd=addons; fi
ha store reload
installed=$(ha "$cmd" info "$slug" --raw-json 2>/dev/null | jq -r 'if .data.installed == true or (.data.installed == null and .data.state != null and .data.state != "unknown") then .data.version // empty else empty end' 2>/dev/null || true)
if [ -n "$installed" ]; then
  # a new version (bumped in config.yaml) needs `update`; the same version needs `rebuild`
  echo "updating $slug (installed: $installed)"
  ha "$cmd" update "$slug" || ha "$cmd" rebuild "$slug"
else
  echo "installing $slug"
  ha "$cmd" install "$slug"
fi
if [ "$start" = 1 ]; then
  ha "$cmd" restart "$slug" || ha "$cmd" start "$slug"
else
  echo "not started. Start it with: ha $cmd start $slug   (or rerun with START=1)"
fi
REMOTE
