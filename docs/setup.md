# Setup, end to end

Order of the steps (manual setup without the add-on wizard). `aws-hass-bridge` is the bridge binary, `config.toml` its configuration
(see [bridge.md](bridge.md) and [`config.example.toml`](../config.example.toml)).

## One-time manual steps (cannot be automated)
1. **Login with Amazon security profile** (developer.amazon.com, Login with Amazon). Note the client id and
   secret. Under *Web Settings* allow these return URLs:
   - `http://127.0.0.1:9090/cb` (used by `smapi-login`)
   - the account-linking redirect URLs of the Alexa skill, shown in the skill console under
     *Account Linking* (several `https://...amazon.com/api/skill/link/...` URLs, one per region).
2. **Browser login for SMAPI**: opening the URL printed by `smapi-login` and logging in (step 7).
3. **Link the skill in the Alexa app**, once per Amazon account (every person who should control
   the house, see the `callers` below).

## Order
1. **Write `config.toml`** with `thing`, `[ha]`, and one `[callers.<name>]` per person. `iot_endpoint`,
   `cert` and `key` can follow later.
2. **`keygen`**: `aws-hass-bridge keygen --dir /data --config /data/config.toml` creates `key.pem` (stays on
   the host) and `csr.pem`.
3. **`aws-setup apply`**: IoT thing, policy and rules, DynamoDB, Lambda and an updater user; the device
   certificate is issued from `csr.pem` and saved as `cert.pem`, see [aws-setup.md](aws-setup.md).
   Fill `iot_endpoint` and `cert` in the config.
4. **`ha-setup`**: `aws-hass-bridge ha-setup --config /data/config.toml --admin-token-file <admin.token>`
   (try `--dry-run` first). Creates labels, the bridge user `aws-hass-bridge` (administrator, local-only) and its
   token, and prints the `alexa:` YAML for `configuration.yaml` if HA has none. Add it, restart HA, run
   `ha-setup` again. Delete the admin token file afterwards.
   *Optional: skip the `alexa:` YAML and install the HA integration instead, see
   [Install the HA integration](#optional-install-the-ha-integration).*
5. **Callers' tokens**: every person creates a long-lived token in the HA profile (Security) and saves it
   as the `token_file` of their `[callers.<name>]`. Without a token file the bridge token is used and the HA
   logbook shows the bridge user. Label the entities in HA with `Alexa Skill` (`ha.expose_label`).
6. **`run`** the bridge (container or binary) and **`doctor`** to check everything:
   `aws-hass-bridge doctor --config /data/config.toml`. Fix every `FAIL`.
7. **Create the skill**: `aws-hass-bridge skill login` (once, Login with Amazon; or `skill import-token` with an
   existing refresh token), then `skill apply`, see [skill-setup.md](skill-setup.md).
8. **`skill status`** checks the manifest, account linking and the beta test.
9. **Link the skill** in the Alexa app for every account, then discover devices.

## Optional: install the HA integration
Instead of the YAML `alexa: smart_home:` block (step 4) you can use the custom integration in
[`ha-integration/`](../ha-integration/README.md). Entities, names and display categories are then managed with
labels and aliases in the HA UI, and the HTTP endpoint `/api/alexa/smart_home` does not exist at all.
1. Copy `ha-integration/custom_components/aws_hass_bridge` to `<HA config>/custom_components/` (or add the repo as
   a HACS custom repository), restart HA.
2. *Settings > Devices & services > Add integration > aws-hass-bridge*; choose the exposure (all supported entities, or select entities individually).
3. Set `api = "websocket"` in `[ha]` of `config.toml`, restart the bridge, run `doctor`. If it warns that HA still
   serves `/api/alexa/smart_home`, remove `alexa:` from `configuration.yaml` and restart HA.
Migration details and limits: [ha-integration/README.md](../ha-integration/README.md).

## Maintenance
- Key rotation: `keygen --force`, issue a new certificate (infra), replace `cert.pem`, restart the bridge. The old key
  stays as `key.pem.bak-<time>`.
- `doctor` warns 30 days before the certificate expires.

## Run the bridge as a container

Build: `make oci` writes `aws-hass-bridge-<version>-{amd64,arm64}.oci.tar` to `$(DIST)` without Docker
(`scripts/mkoci.py`: one layer with the static binary, entrypoint `run --config /data/config.toml`).
The `Dockerfile` builds the same layout for Docker/Podman users.

### Docker / Podman
```
docker run -d --name aws-hass-bridge --restart unless-stopped -v /srv/ahb:/data aws-hass-bridge:dev
```
`/srv/ahb` holds `config.toml`, `cert.pem`, `key.pem` and the token files; paths in `config.toml` point to `/data/...`.

### Proxmox OCI container
`scripts/deploy-proxmox.sh` creates the CT on first run and on later runs replaces the binary and restarts it:
```
PVE=root@pve VMID=200 IP=192.168.1.57/24 GW=192.168.1.254 NS=192.168.1.5 \
NAME=ahb.example.lan SEARCH=example.lan VLAN=1 DATA=/path/to/data DIST=/path/to/dist \
  scripts/deploy-proxmox.sh
```
Notes:
- A scratch image has no `/etc/os-release`, so Proxmox uses ostype `unmanaged` and writes no
  `resolv.conf`/`hosts`; the script writes them into the rootfs.
- The CT is unprivileged: files in `/data` must belong to uid 100000 on the host (the script does this).
- Logs go to the CT console (stdout). Do not `tail` a console FIFO you do not own (it steals output).
- Only one bridge per thing may run: IoT Core drops the older MQTT session when a second client
  connects with the same client id, and both keep reconnecting.
