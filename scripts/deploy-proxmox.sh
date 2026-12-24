#!/usr/bin/env bash
# Deploy or update the bridge as a Proxmox OCI container (idempotent).
#
# First run: creates the CT from the OCI archive (make oci), then installs config and secrets.
# Later runs: replace the binary in the CT rootfs, refresh DNS files, restart.
#
# Required env:
#   PVE=root@pve-host  VMID=200  IP=192.168.1.57/24  GW=192.168.1.254  NS=192.168.1.5
# Optional env:
#   NAME=ahb.example.lan  SEARCH=example.lan  VLAN=1  BRIDGE=vmbr0  STORAGE=rbd
#   DATA=<local dir with config.toml, cert.pem, key.pem, *.token>  (installed into /data, mode 0600;
#        paths inside config.toml must point to /data/...)
#   DIST=/path/to/dist  VERSION=0.1.0
set -euo pipefail
: "${PVE:?}" "${VMID:?}" "${IP:?}" "${GW:?}" "${NS:?}"
NAME=${NAME:-ahb}; SEARCH=${SEARCH:-}; VLAN=${VLAN:-}; BRIDGE=${BRIDGE:-vmbr0}; STORAGE=${STORAGE:-rbd}
DIST=${DIST:-dist}; VERSION=${VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$(dirname "$0")/../Cargo.toml" | head -1)}
TAR="$DIST/aws-hass-bridge-$VERSION-amd64.oci.tar"; BIN="$DIST/aws-hass-bridge-x86_64"
UID_ROOT=100000   # root inside an unprivileged CT
ssh_() { ssh -n -o BatchMode=yes "$PVE" "$@"; }

if ! ssh_ "pct status $VMID" >/dev/null 2>&1; then
  echo "== create CT $VMID"
  scp -q "$TAR" "$PVE:/var/lib/vz/template/cache/aws-hass-bridge-$VERSION-amd64.tar"
  ssh_ "pct create $VMID local:vztmpl/aws-hass-bridge-$VERSION-amd64.tar --hostname $NAME \
    --cores 1 --memory 128 --swap 0 --unprivileged 1 --onboot 1 \
    --rootfs $STORAGE:1 --mp0 $STORAGE:1,mp=/data,backup=1 \
    --net0 name=eth0,bridge=$BRIDGE${VLAN:+,tag=$VLAN},ip=$IP,gw=$GW \
    --nameserver $NS ${SEARCH:+--searchdomain $SEARCH} \
    --description 'aws-hass-bridge: Home Assistant <-> AWS IoT Core tunnel for the Alexa skill'"
fi

echo "== install files"
ssh_ "pct stop $VMID >/dev/null 2>&1 || true; pct mount $VMID >/dev/null"
R=/var/lib/lxc/$VMID/rootfs
scp -q "$BIN" "$PVE:$R/aws-hass-bridge.new"
if [ -n "${DATA:-}" ]; then
  for f in "$DATA"/config.toml "$DATA"/*.pem "$DATA"/*.token; do
    [ -e "$f" ] || continue
    ssh -o BatchMode=yes "$PVE" "umask 077; cat > $R/data/$(basename "$f")" < "$f"
  done
fi
# ostype "unmanaged" (no /etc/os-release in a scratch image): Proxmox writes no DNS files, so do it here.
{ [ -n "$SEARCH" ] && echo "search $SEARCH"; echo "nameserver $NS"; } | ssh -o BatchMode=yes "$PVE" "cat > $R/etc/resolv.conf"
printf '127.0.0.1 localhost\n::1 localhost\n%s %s\n' "${IP%/*}" "$NAME" | ssh -o BatchMode=yes "$PVE" "cat > $R/etc/hosts"
ssh_ "set -e; cd $R
  mv aws-hass-bridge.new aws-hass-bridge; chmod 0755 aws-hass-bridge
  echo '${NAME%%.*}' > etc/hostname
  chown $UID_ROOT:$UID_ROOT aws-hass-bridge etc/resolv.conf etc/hosts etc/hostname
  find data -maxdepth 1 -type f -exec chown $UID_ROOT:$UID_ROOT {} + -exec chmod 0600 {} +
  cd /; pct unmount $VMID
  pct start $VMID </dev/null >/dev/null 2>&1"
echo "== CT $VMID: $(ssh_ "pct status $VMID")"
