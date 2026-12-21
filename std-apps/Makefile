TARGET := i686-unknown-popugos
CARGO ?= cargo
PROFILE ?= release
ROOTFS ?= ../rootfs
POPUGOS_SDK ?= ../../popugos-sdk
export OPENSSL_DIR ?= $(abspath $(POPUGOS_SDK)/.state/runtime/$(TARGET))
export OPENSSL_STATIC ?= 1
APPS := inputd keymap thread-smoke tokio-smoke netbench telnetd ui-smoke filemanager twitch-radio
LOCAL_CARGO_CONFIG := .cargo/config.local.toml
CARGO_CONFIG_ARG := $(if $(wildcard $(LOCAL_CARGO_CONFIG)),--config "$(LOCAL_CARGO_CONFIG)",)
SSE2_CARGO_CONFIG := .cargo/config.sse2.toml
SSE2_TARGET_DIR := target-sse2

.PHONY: all build build-sse2 install image run clean sdk-check

all: build

sdk-check:
	@test -f "$(LOCAL_CARGO_CONFIG)" || { echo "Run make dev-config in the PopugOS SDK first." >&2; exit 1; }
	@test -f "$(OPENSSL_DIR)/lib/libssl.a" && test -f "$(OPENSSL_DIR)/lib/libcrypto.a" || { echo "Run make openssl in the PopugOS SDK first." >&2; exit 1; }

build: sdk-check
	$(CARGO) $(CARGO_CONFIG_ARG) build --target "$(TARGET)" --profile "$(PROFILE)"

build-sse2: sdk-check
	CARGO_TARGET_DIR="$(SSE2_TARGET_DIR)" $(CARGO) $(CARGO_CONFIG_ARG) --config "$(SSE2_CARGO_CONFIG)" build --target "$(TARGET)" --profile "$(PROFILE)" -p twitch-radio

install: build build-sse2
	@mkdir -p "$(ROOTFS)/bin"
	@for app in $(APPS); do \
		cp -f "target/$(TARGET)/$(PROFILE)/$$app" "$(ROOTFS)/bin/$$app"; \
		case "$$app" in netbench|twitch-radio) strip --strip-unneeded "$(ROOTFS)/bin/$$app" ;; esac; \
		echo "installed $(ROOTFS)/bin/$$app"; \
	done
	@cp -f "$(SSE2_TARGET_DIR)/$(TARGET)/$(PROFILE)/twitch-radio" "$(ROOTFS)/bin/twitch-radio-sse2"
	@strip --strip-unneeded "$(ROOTFS)/bin/twitch-radio-sse2"
	@echo "installed $(ROOTFS)/bin/twitch-radio-sse2"

image: install
	$(MAKE) -C .. image

run: install
	$(MAKE) -C .. run

clean:
	$(CARGO) $(CARGO_CONFIG_ARG) clean
	rm -rf "$(SSE2_TARGET_DIR)"
