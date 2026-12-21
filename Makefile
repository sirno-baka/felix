.DEFAULT_GOAL := all
UNAME := $(shell uname)

# Custom JSON targets used by the kernel/boot/userspace are no_std and need
# Cargo to build their core/alloc/compiler_builtins. Keep this explicit here
# instead of in .cargo/config.toml so std-apps can use the prebuilt PopugOS std.
BUILD_STD_FLAGS := -Z build-std=core,compiler_builtins,alloc \
	-Z build-std-features=compiler-builtins-mem
STD_APPS_LOCAL_CONFIG := std-apps/.cargo/config.local.toml
STD_APPS_CONFIG_ARG := $(if $(wildcard $(STD_APPS_LOCAL_CONFIG)),--config "$(STD_APPS_LOCAL_CONFIG)",)
STD_APPS_SSE2_CONFIG := std-apps/.cargo/config.sse2.toml
STD_APPS_SSE2_CONFIG_ARG := --config "$(STD_APPS_SSE2_CONFIG)"
STD_APPS_SSE2_TARGET_DIR := std-apps/target-sse2

# Every cargo invocation needs both the custom getrandom backend selected by
# Felix and warning suppression. Recipe-local `export` commands do not persist
# between Makefile lines, so keep this as an exported make variable.

#MacOS tools
ifeq ($(UNAME), Darwin)
	SFDISK := $(shell brew --prefix util-linux)/sbin/sfdisk
	OBJCOPY := $(shell brew --prefix binutils)/bin/objcopy
endif

ifeq ($(UNAME), Linux)
	SFDISK := /sbin/sfdisk
	OBJCOPY := objcopy
endif

# ext2 tools
ifeq ($(UNAME), Darwin)
	E2MKFS := $(shell brew --prefix e2fsprogs)/sbin/mkfs.ext2
	E2CP   := $(shell brew --prefix e2tools)/bin/e2cp
	E2MKDIR := $(shell brew --prefix e2tools)/bin/e2mkdir
endif

ifeq ($(UNAME), Linux)
	E2MKFS := mkfs.ext2
	E2CP   := e2cp
	E2MKDIR := e2mkdir
endif

# Native userspace = every apps/<name> except applications already migrated to std userspace.
NATIVE_APPS := $(sort $(filter-out filemanager shell,$(patsubst apps/%/Cargo.toml,%,$(wildcard apps/*/Cargo.toml))))
POPUGOS_SDK ?= ../popugos-sdk
export FELIX_RUNTIME_DIR := $(abspath $(POPUGOS_SDK)/.state/runtime/i686-unknown-popugos)

.PHONY: export-sdk-abi runtime
export-sdk-abi:
	@mkdir -p $(POPUGOS_SDK)/runtime/include/felix
	@cp crates/popugos-abi/src/syscall.rs $(POPUGOS_SDK)/runtime/include/felix/abi.rs
	@cp crates/popugos-abi/src/input.rs $(POPUGOS_SDK)/runtime/include/felix/input.rs

runtime: export-sdk-abi
	@$(MAKE) -C $(POPUGOS_SDK) runtime

KERNEL_FEATURES ?=
KERNEL_FEATURE_ARGS = $(if $(KERNEL_FEATURES),--features $(KERNEL_FEATURES),)

STD_RUNTIME_APPS := inputd keymap tokio-smoke netbench telnetd twitch-radio filemanager taskpanel startmenu
STD_RUNTIME_PACKAGES := $(STD_RUNTIME_APPS)
ROOTFS_FILES := $(shell find rootfs -type f ! -name README ! -name '.gitkeep' 2>/dev/null)

.PHONY: all
all: get-deps build objcopy image
	@echo "Popug OS has been successfully built!"

.PHONY: get-deps
get-deps:
ifeq ($(UNAME), Darwin)
	@echo "Downloading MacOS build tools..."
	@brew list util-linux > /dev/null || brew install util-linux
	@brew list e2fsprogs > /dev/null || brew install e2fsprogs
	@brew list binutils > /dev/null || brew install binutils
	@brew list e2tools > /dev/null || brew install e2tools
endif

ifeq ($(UNAME), Linux)
	@echo "Downloading Linux build tools..."
endif

.PHONY: build
build: runtime
	@export RUSTFLAGS='--cfg test_disabled --cfg getrandom_backend=\"custom\" -Awarnings'docker

	@echo "Building Popug OS..."
	@echo "  native apps: $(NATIVE_APPS)"
	@cargo build $(BUILD_STD_FLAGS) --target=x86_16-felix.json --package=felix-boot --release -Z json-target-spec
	@cargo build $(BUILD_STD_FLAGS) --target=x86_16-felix.json --package=felix-bootloader --release -Z json-target-spec
	@cargo build $(BUILD_STD_FLAGS) --target=x86_32-felix.json --package=felix-kernel $(KERNEL_FEATURE_ARGS) -Z json-target-spec
	@#cargo build $(BUILD_STD_FLAGS) --target=x86_32-felix.json --package=felix-kernel --release -Z json-target-spec
	@for p in $(NATIVE_APPS); do \
		echo "  cargo build $$p"; \
		cargo build $(BUILD_STD_FLAGS) --target=x86_32-felix.json --package=$$p --release -Z json-target-spec; \
	done

.PHONY: objcopy
objcopy:
	@echo "Copying Popug OS..."
	@mkdir -p build/apps
	@$(OBJCOPY) -I elf32-i386 -O binary -S --strip-all \
        target/x86_16-felix/release/felix-boot build/boot.bin
	@$(OBJCOPY) -I elf32-i386 -O binary target/x86_16-felix/release/felix-bootloader build/bootloader.bin
	@$(OBJCOPY) -I elf32-i386 -O binary target/x86_32-felix/debug/felix-kernel build/kernel.bin
	@for p in $(NATIVE_APPS); do \
		cp -f target/x86_32-felix/release/$$p build/$$p; \
		cp -f target/x86_32-felix/release/$$p build/apps/$$p; \
		echo "  → build/$$p"; \
	done

# Copy userspace + rootfs extras into an ext2 image ($1 = image path).
define populate_ext2
	@echo "=== Populating $(1) ==="
	@$(E2CP) -p build/kernel.bin $(1):/kernel.bin && echo "  → /kernel.bin"
	@for dir in bin etc lib home home/user usr usr/share usr/share/felix tmp var; do \
		$(E2MKDIR) $(1):/$$dir || exit 1; \
	done
	@if [ -d rootfs ]; then \
		find rootfs -mindepth 1 -type d | while read -r d; do \
			$(E2MKDIR) $(1):/$${d#rootfs/} || true; \
		done; \
	fi
	@for p in $(NATIVE_APPS); do \
		if [ "$$p" = init ]; then dst=/init; else dst=/bin/$$p; fi; \
		$(E2CP) -p build/$$p $(1):$$dst && echo "  → $$dst"; \
	done
	@if [ -d rootfs ]; then \
		find rootfs -type f ! -name README ! -name '.gitkeep' | while read -r f; do \
			rel=$${f#rootfs/}; \
			$(E2CP) -p "$$f" $(1):/$$rel && echo "  → /$$rel"; \
		done; \
	fi
	@$(E2CP) -p build/boot.bin $(1):/usr/share/felix/boot.bin && echo "  → /usr/share/felix/boot.bin"
	@$(E2CP) -p build/bootloader.bin $(1):/usr/share/felix/bootloader.bin && echo "  → /usr/share/felix/bootloader.bin"
endef

.PHONY: floppy-image
floppy-image:
	@echo "=== Creating 1.44 MB floppy image ==="
	@rm -f build/floppy.img
	@dd if=/dev/zero of=build/floppy.img bs=1K count=1440 status=none
	@dd if=build/boot.bin of=build/floppy.img bs=512 conv=notrunc status=none
	@dd if=build/bootloader.bin of=build/floppy.img bs=512 seek=1 conv=notrunc status=none
	@dd if=build/kernel.bin of=build/floppy.img bs=512 seek=65 conv=notrunc status=none
	@rm -f build/ext2.img || true
	@KERNEL_BYTES=$$(wc -c < build/kernel.bin); \
	KERNEL_SECTORS=$$(( (KERNEL_BYTES + 555) / 512 )); \
	EXT2_START_SECTOR=$$((65 + KERNEL_SECTORS)); \
	EXT2_SIZE_SECTORS=$$((2880 - EXT2_START_SECTOR)); \
	EXT2_SIZE_BYTES=$$((EXT2_SIZE_SECTORS * 512)); \
	echo "Kernel size: $$KERNEL_BYTES bytes ($$KERNEL_SECTORS sectors)"; \
	echo "EXT2 starts at sector: $$EXT2_START_SECTOR, size: $$EXT2_SIZE_BYTES bytes"; \
	dd if=/dev/zero of=build/ext2.img bs=1 count=$$EXT2_SIZE_BYTES status=none; \
	mkfs.ext2 -I 128 -O ^64bit,^metadata_csum,^dir_index,^ext_attr,^resize_inode build/ext2.img
	$(call populate_ext2,build/ext2.img)
	@KERNEL_BYTES=$$(wc -c < build/kernel.bin); \
	KERNEL_SECTORS=$$(( (KERNEL_BYTES + 555) / 512 )); \
	EXT2_START_SECTOR=$$((65 + KERNEL_SECTORS)); \
	dd if=build/ext2.img of=build/floppy.img bs=512 seek=$$EXT2_START_SECTOR conv=notrunc status=none
	@echo "=== Floppy image ready ==="
	@ls -lh build/floppy.img

.PHONY: std-runtime-apps
std-runtime-apps: export OPENSSL_DIR = $(FELIX_RUNTIME_DIR)
std-runtime-apps: export OPENSSL_STATIC = 1
std-runtime-apps:
	@test -f "$(STD_APPS_LOCAL_CONFIG)" || { echo "Run make dev-config in the PopugOS SDK first." >&2; exit 1; }
	@test -f "$(FELIX_RUNTIME_DIR)/lib/libssl.a" && test -f "$(FELIX_RUNTIME_DIR)/lib/libcrypto.a" || { echo "Run make openssl in the PopugOS SDK first." >&2; exit 1; }
	@echo "Building std runtime apps: $(STD_RUNTIME_APPS)"
	@cargo +popugos $(STD_APPS_CONFIG_ARG) build --manifest-path std-apps/Cargo.toml --target i686-unknown-popugos --release $(addprefix -p ,$(STD_RUNTIME_PACKAGES))
	@mkdir -p rootfs/bin
	@set -e; for p in $(STD_RUNTIME_APPS); do \
		cp -f std-apps/target/i686-unknown-popugos/release/$$p rootfs/bin/$$p; \
		case "$$p" in netbench|twitch-radio) strip --strip-unneeded rootfs/bin/$$p ;; esac; \
		echo "  → rootfs/bin/$$p"; \
	done

# TCC toolchain bundle: stage the cross-built TinyCC plus the Popug OS C
# runtime into rootfs/ so populate_ext2 copies it into the disk image.
# Silently skipped while ../tcc has not been cross-built for Popug OS.
TCC_SRC ?= ../tcc
HOST_CC ?= gcc

.PHONY: tcc-bundle
tcc-bundle:
	@mkdir -p rootfs/home/user/tcc
	@cp -f tests/tcc/*.c tests/tcc/README.md rootfs/home/user/tcc/ 2>/dev/null || true
	@if [ ! -f $(TCC_SRC)/tcc ] || [ ! -f $(TCC_SRC)/libtcc1.a ]; then \
		echo "note: $(TCC_SRC)/tcc missing, skipping TCC bundle"; \
		exit 0; \
	fi; \
	echo "=== Staging TCC toolchain into rootfs/ ==="; \
	mkdir -p rootfs/bin rootfs/usr/lib/tcc/include rootfs/usr/include; \
	cp -f $(TCC_SRC)/tcc rootfs/bin/tcc && strip -s rootfs/bin/tcc; \
	cp -f $(TCC_SRC)/libtcc1.a rootfs/usr/lib/tcc/libtcc1.a; \
	cp -f $(TCC_SRC)/include/*.h $(TCC_SRC)/tcclib.h rootfs/usr/lib/tcc/include/; \
	cp -f $(FELIX_RUNTIME_DIR)/lib/crt0.o rootfs/usr/lib/crt0.o; \
	cp -f $(FELIX_RUNTIME_DIR)/lib/libpopugosrt.a rootfs/usr/lib/libpopugosrt.a; \
	strip --strip-debug rootfs/usr/lib/libpopugosrt.a; \
	cp -f $$($(HOST_CC) -m32 -print-file-name=libgcc.a) rootfs/usr/lib/libgcc.a; \
	strip --strip-debug rootfs/usr/lib/libgcc.a; \
	for header in $(FELIX_RUNTIME_DIR)/include/*; do \
		[ "$${header##*/}" = openssl ] && continue; \
		cp -a "$$header" rootfs/usr/include/ || exit 1; \
	done; \
	echo "  -> rootfs/bin/tcc, /usr/lib, /usr/include"

# zerostack bundle: stage the cross-built zerostack coding agent into
# rootfs/ so populate_ext2 copies it into the disk image.
# Defaults to release to keep the rootfs small and current.
# Override ZEROSTACK_PROFILE or ZEROSTACK_BIN for a different build.
ZEROSTACK_SRC ?= ../zerostack
ZEROSTACK_PROFILE ?= release
ZEROSTACK_BIN ?= $(ZEROSTACK_SRC)/target/i686-unknown-popugos/$(ZEROSTACK_PROFILE)/zerostack

.PHONY: zerostack-bundle
zerostack-bundle:
	@if [ ! -f $(ZEROSTACK_BIN) ]; then \
		echo "note: $(ZEROSTACK_BIN) missing, skipping zerostack bundle"; \
		exit 0; \
	fi; \
	echo "=== Staging zerostack into rootfs/ ==="; \
	mkdir -p rootfs/bin; \
	cp -f $(ZEROSTACK_BIN) rootfs/bin/zerostack && strip -s rootfs/bin/zerostack; \
	ls -lh rootfs/bin/zerostack; \
	echo "  -> rootfs/bin/zerostack"

.PHONY: std-twitch-radio-sse2
std-twitch-radio-sse2: export OPENSSL_DIR = $(FELIX_RUNTIME_DIR)
std-twitch-radio-sse2: export OPENSSL_STATIC = 1
std-twitch-radio-sse2:
	@test -f "$(STD_APPS_LOCAL_CONFIG)" || { echo "Run make dev-config in the PopugOS SDK first." >&2; exit 1; }
	@test -f "$(FELIX_RUNTIME_DIR)/lib/libssl.a" && test -f "$(FELIX_RUNTIME_DIR)/lib/libcrypto.a" || { echo "Run make openssl in the PopugOS SDK first." >&2; exit 1; }
	@echo "Building SSE2 Twitch player -> /bin/twitch-radio-sse2"
	@CARGO_TARGET_DIR="$(STD_APPS_SSE2_TARGET_DIR)" cargo +popugos $(STD_APPS_CONFIG_ARG) $(STD_APPS_SSE2_CONFIG_ARG) build --manifest-path std-apps/Cargo.toml --target i686-unknown-popugos --release -p twitch-radio
	@mkdir -p rootfs/bin
	@cp -f $(STD_APPS_SSE2_TARGET_DIR)/i686-unknown-popugos/release/twitch-radio rootfs/bin/twitch-radio-sse2
	@strip --strip-unneeded rootfs/bin/twitch-radio-sse2

.PHONY: image
image: std-runtime-apps tcc-bundle zerostack-bundle
	@echo "=== Creating 64 MiB bootable disk (MBR | bootloader | ext2) ==="
	@rm -f build/disk.img build/rootfs.img
	@dd if=/dev/zero of=build/disk.img bs=1M count=64 status=none
	@$(SFDISK) build/disk.img < disk.layout
	@$(SFDISK) --list build/disk.img
	@dd if=build/boot.bin of=build/disk.img bs=512 conv=notrunc status=none
	@dd if=build/bootloader.bin of=build/disk.img bs=512 seek=1 conv=notrunc status=none
	@dd if=/dev/zero of=build/rootfs.img bs=512 count=129024 status=none
	@$(E2MKFS) -I 128 -O ^64bit,^metadata_csum,^dir_index,^ext_attr,^resize_inode build/rootfs.img
	$(call populate_ext2,build/rootfs.img)
	@dd if=build/rootfs.img of=build/disk.img bs=512 seek=2048 conv=notrunc status=none
	@$(SFDISK) build/disk.img < disk.layout
	@$(SFDISK) --list build/disk.img
	@mkdir -p pxe/assets/popug-os pxe/assets/felix
	@cp -f build/disk.img pxe/assets/popug-os/disk.img 2>/dev/null || true
	@# Keep the legacy path for existing PXE configurations.
	@cp -f build/disk.img pxe/assets/felix/disk.img 2>/dev/null || true
	@cp -f build/disk.img pxe/assets/disk.img 2>/dev/null || true
	@rm -f build/rootfs.img
	@ls -lh build/disk.img
	@echo "=== Disk image ready ==="

.PHONY: clean
clean:
	@echo "Cleaning Popug OS..."
	@cargo clean
	@rm -rf build

.PHONY: run-floppy
run-floppy: all floppy-image
	@echo "Running Popug OS..."
	@killall qemu-system-i386 || true
	@qemu-system-i386 \
       -drive file=build/floppy.img,index=0,format=raw,if=floppy \
       -drive file=disk.img,index=0,media=disk,format=raw,if=ide \
       -netdev user,id=net0,hostfwd=udp::1234-:1234 \
         -device i82559er,netdev=net0,mac=52:54:00:12:34:56 \
         -object filter-dump,id=f1,netdev=net0,file=guest.pcap \
       -no-reboot -vga std -no-shutdown -m 128M \
       -debugcon file:debug.log -s -S &

.PHONY: usb-image
usb-image:
	@mkdir -p build
	@if [ ! -f build/usb.img ]; then \
		echo "=== Creating 64 MiB USB stick (MBR + FAT16 partition) ==="; \
		dd if=/dev/zero of=build/usb.img bs=1M count=64 status=none; \
		printf 'label: dos\nstart=2048, type=0e\n' | $(SFDISK) build/usb.img; \
		if command -v mkfs.vfat >/dev/null 2>&1; then \
			mkfs.vfat -F 16 -n FELIXUSB --offset 2048 build/usb.img; \
		elif command -v newfs_msdos >/dev/null 2>&1; then \
			newfs_msdos -F 16 -v FELIXUSB -S 512 -o 2048 build/usb.img; \
		else \
			echo "install dosfstools (mkfs.vfat)"; \
		fi; \
	fi

.PHONY: run
run: all usb-image
	@echo "Running Popug OS from HDD image..."
	@killall qemu-system-i386 || true
	@qemu-system-i386 \
		-drive file=build/disk.img,index=0,media=disk,format=raw,if=ide \
		-boot order=c \
		-netdev user,id=net0 \
		-device e1000e,netdev=net0,mac=52:54:00:12:34:56 \
		-device pci-ohci,id=ohci \
		-smp 8 \
		-no-reboot -no-shutdown -vga std -m 1280M \
		-debugcon file:debug.log -serial stdio

.PHONY: std-thread-smoke
std-thread-smoke:
	@cargo +popugos $(STD_APPS_CONFIG_ARG) build --manifest-path std-apps/Cargo.toml --target i686-unknown-popugos --release -p thread-smoke
	@mkdir -p rootfs/bin
	@cp -f std-apps/target/i686-unknown-popugos/release/thread-smoke rootfs/bin/thread-smoke

.PHONY: std-tokio-smoke
std-tokio-smoke:
	@cargo +popugos $(STD_APPS_CONFIG_ARG) build --manifest-path std-apps/Cargo.toml --target i686-unknown-popugos --release -p tokio-smoke
	@mkdir -p rootfs/bin
	@cp -f std-apps/target/i686-unknown-popugos/release/tokio-smoke rootfs/bin/tokio-smoke

.PHONY: smoke
smoke: std-thread-smoke std-tokio-smoke all usb-image
	@echo "Preparing smoke-only disk image..."
	@cp -f build/disk.img build/smoke-disk.img
	@dd if=build/smoke-disk.img of=build/smoke-rootfs.img bs=512 skip=2048 count=128488 status=none
	@{ \
		echo '# smoke-only services'; \
		echo 'once       /bin/selftest'; \
		echo 'once       /bin/thread-smoke'; \
		echo 'once       /bin/tokio-smoke'; \
		cat rootfs/etc/init.conf; \
	} > build/smoke-init.conf
	@$(E2CP) -p build/smoke-init.conf build/smoke-rootfs.img:/etc/init.conf
	@dd if=build/smoke-rootfs.img of=build/smoke-disk.img bs=512 seek=2048 conv=notrunc status=none
	@echo "Running Popug OS smoke test..."
	@rm -f build/smoke.log
	@set +e; \
		timeout 45s qemu-system-i386 \
			-drive file=build/smoke-disk.img,index=0,media=disk,format=raw,if=ide \
			-boot order=c \
			-netdev user,id=net0 \
			-device rtl8139,netdev=net0,mac=52:54:00:12:34:56 \
			-device pci-ohci,id=ohci \
			-audiodev none,id=smoke-audio -device AC97,audiodev=smoke-audio \
			-smp 3 \
			-drive if=none,id=usbstick,format=raw,file=build/usb.img \
			-device usb-storage,bus=ohci.0,drive=usbstick \
			-no-reboot -no-shutdown -vga std -m 128M \
			-display none -serial none -monitor none \
			-debugcon file:build/smoke.log; \
		rc=$$?; \
		set -e; \
		if [ $$rc -ne 0 ] && [ $$rc -ne 124 ]; then \
			echo "smoke: QEMU failed with status $$rc"; \
			cat build/smoke.log; \
			exit $$rc; \
		fi
	@if grep -q "=== KERNEL PANIC ===" build/smoke.log; then \
		echo "smoke: kernel panic"; \
		cat build/smoke.log; \
		exit 1; \
	fi
	@grep -q '\[!\] init spawned as pid=1' build/smoke.log || { echo "smoke: PID 1 was not spawned"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'Popug OS init: service manager pid=1' build/smoke.log || { echo "smoke: userspace init did not run as PID 1"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q '\[smp\] 3 processor(s) online' build/smoke.log || { echo "smoke: SMP did not bring 3 CPUs online"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'selftest: OK device-irqs' build/smoke.log || { echo "smoke: DMA/IRQ selftest failed"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'selftest: NIC shared IRQ observed' build/smoke.log || { echo "smoke: NIC IRQ was not observed"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'selftest: audio IRQ[0-9][0-9]* handled [0-9][0-9]* -> [1-9][0-9]*' build/smoke.log || { echo "smoke: audio DMA IRQ did not advance"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'selftest: OK threads' build/smoke.log || { echo "smoke: kernel thread test failed"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'selftest: OK parallel-timeouts' build/smoke.log || { echo "smoke: parallel thread timeout test failed"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'selftest: OK process-shared-mutex' build/smoke.log || { echo "smoke: process-shared mutex/futex test failed"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'selftest: OK process-reclaim' build/smoke.log || { echo "smoke: SMP process/thread reclaim test failed"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'selftest: PASS' build/smoke.log || { echo "smoke: userspace selftest failed"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'init: pid=.* exited status=0 /bin/selftest' build/smoke.log || { echo "smoke: PID 1 did not reap selftest cleanly"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'std::thread smoke: PASS' build/smoke.log || { echo "smoke: std::thread test failed"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'tokio: multithread runtime ready workers=3' build/smoke.log || { echo "smoke: Tokio multi-thread runtime failed"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'tokio: poll timeout works' build/smoke.log || { echo "smoke: Tokio Mio/timer test failed"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'init: started pid=.* /bin/terminal' build/smoke.log || { echo "smoke: terminal was not spawned"; tail -n 160 build/smoke.log; exit 1; }
	@grep -q 'terminal: spawned /bin/bash pid=' build/smoke.log || { echo "smoke: terminal did not spawn /bin/bash"; tail -n 160 build/smoke.log; exit 1; }
	@echo "smoke: PASS"

.PHONY: debug
debug: all usb-image
	@echo "Debugging Popug OS..."
	@killall qemu-system-i386 || true
	@qemu-system-i386 \
		-drive file=build/disk.img,index=0,media=disk,format=raw,if=ide \
		-boot order=c \
		-no-reboot -d int,guest_errors -debugcon file:debug.log -no-shutdown \
		-netdev user,id=net0,dns=10.0.2.3 \
                 -device rtl8139,netdev=net0,mac=52:54:00:12:34:56 \
                 -object filter-dump,id=f1,netdev=net0,file=guest.pcap \
                 -device pci-ohci,id=ohci \
                 -device AC97 \
                 -drive if=none,id=usbstick,format=raw,file=/media/sirno/b68c5baf-cda7-4901-a031-5acf01621548/Torrent/win98drvXP.img \
                 -device usb-storage,bus=ohci.0,drive=usbstick \
		-m 512M -s -S &

# Allocation cores on the host, then real 32-bit growth/reclaim and boot tests.
.PHONY: memory-test smoke-memory
memory-test:
	@mkdir -p build
	@rustc --edition=2021 --test tests/memory.rs -o build/memory-tests
	@build/memory-tests

smoke-memory: KERNEL_FEATURES = memory-selftest
smoke-memory: memory-test all
	@python3 tests/lowmem_boot.py

.PHONY: runtime-test std-runtime-smoke smoke-runtime
runtime-test:
	@bash $(POPUGOS_SDK)/scripts/test-runtime.sh

std-runtime-smoke: runtime
	@cargo +popugos $(STD_APPS_CONFIG_ARG) build --manifest-path std-apps/Cargo.toml --target i686-unknown-popugos --release -p runtime-smoke
	@bash $(POPUGOS_SDK)/scripts/build-runtime-smoke.sh
	@mkdir -p rootfs/bin rootfs/tmp
	@cp std-apps/target/i686-unknown-popugos/release/runtime-smoke rootfs/bin/
	@cp $(FELIX_RUNTIME_DIR)/bin/runtime-c-smoke $(FELIX_RUNTIME_DIR)/bin/libc-smoke rootfs/bin/

smoke-runtime: runtime-test std-runtime-smoke all usb-image
	@python3 tests/runtime_symbols.py
	@python3 tests/lowmem_boot.py --skip-kernel-selftest --runtime
