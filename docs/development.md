# Development

Requirements: Rust (stable), and for release builds `cargo-zigbuild` + `zig` with the targets
`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` (`rustup target add ...`).

```
make lint     # cargo fmt --check, clippy -D warnings
make test     # cargo test --workspace
make bridge   # static musl binaries for x86_64 and aarch64 in dist/
make lambda   # dist/lambda.zip (arm64 `bootstrap`)
make image    # docker build -t aws-hass-bridge:dev .
```

## External build directory

Build output can be redirected with `TARGET_DIR` and `DIST` (exported as `CARGO_TARGET_DIR`).
The maintainer's convention is to build outside the source tree:

```
make TARGET_DIR=/path/to/build/target DIST=/path/to/build/dist lint test bridge lambda
```

Plain `cargo` commands need `CARGO_TARGET_DIR` set the same way.

## HA integration
`ha-integration/` is plain Python. Checks: `python3 -m py_compile` on every file, `ruff check ha-integration`, and
`python3 -m unittest discover -s ha-integration/tests` (pure helpers only, no Home Assistant needed).
