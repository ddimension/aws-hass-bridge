TARGET_DIR ?= target
DIST ?= dist
export CARGO_TARGET_DIR := $(TARGET_DIR)

MUSL_X86 := x86_64-unknown-linux-musl
MUSL_ARM := aarch64-unknown-linux-musl

.PHONY: all fmt lint test bridge lambda oci image addon
all: lint test bridge lambda

fmt:
	cargo fmt

lint:
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings

test:
	cargo test --workspace

# shown as version "0.2.0+<commit>" in logs, heartbeat and the HA status sensor
export AHB_GIT := $(shell git rev-parse --short HEAD 2>/dev/null)

bridge:
	cargo zigbuild --release -p aws-hass-bridge --target $(MUSL_X86) --target $(MUSL_ARM)
	mkdir -p $(DIST)
	cp $(TARGET_DIR)/$(MUSL_X86)/release/aws-hass-bridge $(DIST)/aws-hass-bridge-x86_64
	cp $(TARGET_DIR)/$(MUSL_ARM)/release/aws-hass-bridge $(DIST)/aws-hass-bridge-aarch64

# Reproducible zip: the same bootstrap always gives the same bytes (fixed mtime, no extra attributes),
# so the Lambda CodeSha256 only changes when the code does.
lambda:
	cargo zigbuild --release -p lambda --target $(MUSL_ARM)
	mkdir -p $(DIST)
	rm -rf $(DIST)/lambda.zip $(DIST)/lambda-stage
	mkdir -p $(DIST)/lambda-stage
	cp $(TARGET_DIR)/$(MUSL_ARM)/release/bootstrap $(DIST)/lambda-stage/bootstrap
	touch -d @0 $(DIST)/lambda-stage/bootstrap
	if command -v zip >/dev/null; then \
	  (cd $(DIST)/lambda-stage && TZ=UTC zip -X -q ../lambda.zip bootstrap); \
	else \
	  python3 -c "import sys,zipfile; z=zipfile.ZipFile(sys.argv[2],'w'); i=zipfile.ZipInfo('bootstrap',(1980,1,1,0,0,0)); i.external_attr=0o755<<16; i.compress_type=zipfile.ZIP_DEFLATED; z.writestr(i,open(sys.argv[1],'rb').read()); z.close()" $(DIST)/lambda-stage/bootstrap $(DIST)/lambda.zip; \
	fi
	rm -rf $(DIST)/lambda-stage

VERSION ?= $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

oci: bridge
	python3 scripts/mkoci.py $(DIST)/aws-hass-bridge-x86_64 amd64 $(VERSION) $(DIST)/aws-hass-bridge-$(VERSION)-amd64.oci.tar
	python3 scripts/mkoci.py $(DIST)/aws-hass-bridge-aarch64 arm64 $(VERSION) $(DIST)/aws-hass-bridge-$(VERSION)-arm64.oci.tar

image:
	docker build -t aws-hass-bridge:dev .

# Home Assistant add-on folder (see docs/addon.md). The version is <bridge>.<integration> (numeric segments).
INTEGRATION_VERSION := $(shell sed -n 's/.*"version": *"\([^"]*\)".*/\1/p' ha-integration/custom_components/aws_hass_bridge/manifest.json | head -1)
ADDON_DIR := $(DIST)/addon/aws_hass_bridge
ADDON_VERSION := $(VERSION).$(INTEGRATION_VERSION)

.PHONY: addon-version
addon-version:
	@echo $(ADDON_VERSION)

addon: bridge lambda
	rm -rf $(ADDON_DIR)
	mkdir -p $(ADDON_DIR)/integration
	cp -r addon/aws_hass_bridge/. $(ADDON_DIR)/
	cp $(DIST)/aws-hass-bridge-x86_64 $(ADDON_DIR)/aws-hass-bridge-amd64
	cp $(DIST)/aws-hass-bridge-aarch64 $(ADDON_DIR)/aws-hass-bridge-aarch64
	cp $(DIST)/lambda.zip $(ADDON_DIR)/lambda.zip
	cp -r ha-integration/custom_components/aws_hass_bridge $(ADDON_DIR)/integration/
	find $(ADDON_DIR)/integration -name __pycache__ -type d -prune -exec rm -rf {} +
	@grep -q '^version: "$(ADDON_VERSION)"' addon/aws_hass_bridge/config.yaml || \
	  { echo "addon/aws_hass_bridge/config.yaml: version must be \"$(ADDON_VERSION)\" (<bridge>.<integration>)"; exit 1; }
	@grep -q '^## $(ADDON_VERSION)$$' addon/aws_hass_bridge/CHANGELOG.md || \
	  { echo "addon/aws_hass_bridge/CHANGELOG.md: section '## $(ADDON_VERSION)' missing"; exit 1; }
	@# local build: the Supervisor builds the image itself instead of pulling the release image
	sed -i '/^image:/d; /^# Prebuilt images/d' $(ADDON_DIR)/config.yaml
