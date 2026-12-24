#!/usr/bin/env python3
"""Build a minimal OCI image archive (oci-archive) from a prebuilt static binary, without Docker.

Same runtime layout as the Dockerfile (binary at /aws-hass-bridge, config in /data), usable with
`pct create` (Proxmox OCI containers), `skopeo copy oci-archive:...` or `podman load`.

usage: mkoci.py <binary> <arch amd64|arm64> <version> <out.tar>
"""
import gzip, hashlib, io, json, sys, tarfile

binary, arch, version, out = sys.argv[1:5]
MTIME = 0


def add_dir(t, name):
    i = tarfile.TarInfo(name)
    i.type, i.mode, i.mtime = tarfile.DIRTYPE, 0o755, MTIME
    t.addfile(i)


def add_file(t, name, data, mode):
    i = tarfile.TarInfo(name)
    i.size, i.mode, i.mtime = len(data), mode, MTIME
    t.addfile(i, io.BytesIO(data))


raw = io.BytesIO()
with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT) as t:
    for d in ("data", "dev", "etc", "proc", "run", "sys", "tmp"):
        add_dir(t, d)
    for f in ("etc/hostname", "etc/hosts", "etc/resolv.conf"):
        add_file(t, f, b"", 0o644)
    add_file(t, "aws-hass-bridge", open(binary, "rb").read(), 0o755)
layer_raw = raw.getvalue()
layer_gz = gzip.compress(layer_raw, mtime=0)

sha = lambda b: "sha256:" + hashlib.sha256(b).hexdigest()
config = json.dumps({
    "architecture": arch, "os": "linux",
    "config": {
        "Entrypoint": ["/aws-hass-bridge"], "Cmd": ["run", "--config", "/data/config.toml"],
        "Env": ["PATH=/"], "WorkingDir": "/", "Volumes": {"/data": {}},
        "Labels": {"org.opencontainers.image.version": version,
                   "org.opencontainers.image.source": "aws-hass-bridge",
                   "org.opencontainers.image.licenses": "Apache-2.0"},
    },
    "rootfs": {"type": "layers", "diff_ids": [sha(layer_raw)]},
}, sort_keys=True).encode()
manifest = json.dumps({
    "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
    "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": sha(config), "size": len(config)},
    "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": sha(layer_gz), "size": len(layer_gz)}],
}, sort_keys=True).encode()
index = json.dumps({
    "schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json",
    "manifests": [{"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": sha(manifest),
                   "size": len(manifest), "platform": {"architecture": arch, "os": "linux"},
                   "annotations": {"org.opencontainers.image.ref.name": version}}],
}, sort_keys=True).encode()

with tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as t:
    add_dir(t, "blobs")
    add_dir(t, "blobs/sha256")
    for b in (layer_gz, config, manifest):
        add_file(t, "blobs/sha256/" + sha(b)[7:], b, 0o644)
    add_file(t, "oci-layout", b'{"imageLayoutVersion":"1.0.0"}', 0o644)
    add_file(t, "index.json", index, 0o644)
print(out, sha(manifest))
