# Convenience targets for common rvsim workflows.
# Run `make help` for a list.

# =============================================================================
# Tool configuration
# =============================================================================

CARGO        ?= cargo
CARGO_FLAGS  ?=
CROSS_COMPILE ?= riscv32-unknown-linux-gnu-

# =============================================================================
# Paths — each component has a source DIR and an output BIN_DIR
# =============================================================================

RISCV_TESTS_DIR      := tests/riscv-tests
RISCV_TESTS_BIN_DIR  := tests/riscv-tests-bin
OPENSBI_DIR          := tests/opensbi
OPENSBI_BIN_DIR      := tests/opensbi-bin
OPENSBI_PAYLOAD_DIR  := tests/opensbi-payload
DEVICE_TREE_DIR      := tests/device-tree
DEVICE_TREE_BIN_DIR  := tests/device-tree-bin
LINUX_DIR            := tests/linux
LINUX_BIN_DIR        := tests/linux-bin
LINUX_BUILD_DIR      := $(abspath $(LINUX_BIN_DIR)/build)
LINUX_SMOKE_INIT     := tests/initramfs/smoke-init.S
LINUX_INITRAMFS      ?= $(LINUX_BUILD_DIR)/initramfs.list

# riscv-tests suite prefixes. Override on the command line, e.g.
#   make riscv-tests RISCV_TEST_SUITES='rv32ui-p rv32uc-p'
RISCV_TEST_SUITES    ?= rv32ui-p rv32um-p rv32ua-p rv32uc-p rv32uf-p rv32ud-p \
                         rv32mi-p rv32si-p rv32ui-v rv32um-v rv32ua-v rv32uc-v \
                         rv32uf-v rv32ud-v

# Compiled binaries
OPENSBI_ELF          := $(OPENSBI_BIN_DIR)/fw_jump.elf
OPENSBI_PAYLOAD_ELF  := $(OPENSBI_BIN_DIR)/hello.elf
OPENSBI_PAYLOAD_BIN  := $(OPENSBI_BIN_DIR)/hello.bin
DEVICE_TREE_DTB      := $(DEVICE_TREE_BIN_DIR)/rvsim.dtb
LINUX_IMAGE          := $(LINUX_BIN_DIR)/Image
LINUX_SMOKE_ARTIFACTS ?=
LINUX_SMOKE_TIMEOUT   ?= 120
LINUX_SMOKE_LOG       ?= target/linux-smoke.log
LINUX_EXTRA_CONFIG   ?=
STORAGE_BIN_DIR      ?= tests/linux-bin/storage
STORAGE_IMAGE        := $(STORAGE_BIN_DIR)/Image
STORAGE_DTB          := $(DEVICE_TREE_BIN_DIR)/storage.dtb
STORAGE_DISK         ?= $(STORAGE_BIN_DIR)/ext4.raw
MKE2FS               ?= mke2fs
DEBUGFS              ?= debugfs
STORAGE_SMOKE_ARTIFACTS ?=
STORAGE_SMOKE_TIMEOUT ?= 120
STORAGE_SMOKE_LOG     ?= target/storage-smoke.log
STORAGE_SMOKE_OPTION  ?= --storage-smoke
STORAGE_SMOKE_LABEL   ?= Linux /dev/vda verification
STORAGE_DTB_FILE      ?= storage.dtb
STORAGE_SMOKE_DTB     ?= $(STORAGE_DTB)
ROOTFS_BIN_DIR        ?= tests/linux-bin/rootfs
ROOTFS_IMAGE          := $(ROOTFS_BIN_DIR)/Image
ROOTFS_INIT           := $(ROOTFS_BIN_DIR)/init
ROOTFS_DTB            := $(DEVICE_TREE_BIN_DIR)/rootfs.dtb
ROOTFS_DISK           ?= $(ROOTFS_BIN_DIR)/rootfs.raw
ROOTFS_SMOKE_ARTIFACTS ?=
ROOTFS_SMOKE_TIMEOUT  ?= 120
ROOTFS_SMOKE_LOG      ?= target/rootfs-smoke.log
BUSYBOX_ROOTFS_DIR     ?= tests/linux-bin/busybox
BUSYBOX_ROOTFS_BINARY  ?= $(BUSYBOX_ROOTFS_DIR)/busybox
BUSYBOX_ROOTFS_DISK    ?= $(BUSYBOX_ROOTFS_DIR)/busybox.raw
BUSYBOX_ROOTFS_ARTIFACTS ?=
DISK_PERSISTENCE_SIMULATOR ?= target/release/rvsim-cli
DISK_PERSISTENCE_TIMEOUT ?= 120
DISK_PERSISTENCE_LOG     ?= target/disk-persistence.log

# =============================================================================
# Targets
# =============================================================================

.PHONY: help build release-build test clippy fmt check riscv-tests riscv-tests-build riscv-tests-clean \
        opensbi opensbi-build opensbi-clean device-tree device-tree-clean \
        busybox-build linux linux-build linux-smoke linux-storage-build storage-disk storage-smoke \
        linux-rootfs-build rootfs-disk rootfs-smoke busybox-rootfs-build busybox-rootfs-disk busybox-rootfs \
        disk-persistence-smoke clean

help:
	@echo "Targets:"
	@echo "  build              Build all crates (debug)"
	@echo "  release-build      Build all crates (release)"
	@echo "  test               Run unit tests"
	@echo "  clippy             Lint with clippy"
	@echo "  fmt                Format with rustfmt"
	@echo "  check              build + test + clippy"
	@echo "  clean              cargo clean"
	@echo "  riscv-tests        Build and run the RV32GC riscv-tests suite"
	@echo "  riscv-tests-build  Build the RV32GC ISA tests with GNU without running"
	@echo "  riscv-tests-clean  Remove built test binaries to force a fresh rebuild"
	@echo "  device-tree        Compile device tree blob (auto-builds on first run)"
	@echo "  device-tree-clean  Remove compiled device tree blob"
	@echo "  opensbi            Boot OpenSBI with the hello payload"
	@echo "  opensbi-build      Build RV32 OpenSBI firmware with GNU without booting"
	@echo "  opensbi-clean      Remove built OpenSBI binaries to force a fresh rebuild"
	@echo "  busybox-build      Build the static GNU RV32 BusyBox initramfs (Linux host)"
	@echo "  linux              Boot Linux (OpenSBI + kernel + DTB, release)"
	@echo "  linux-build        Build the RV32 Linux smoke-test kernel with GNU (Linux host)"
	@echo "  linux-smoke        Verify Linux reaches /init using prebuilt boot artifacts"
	@echo "  linux-storage-build Build a separate Linux kernel for read-only storage verification"
	@echo "  storage-disk       Generate the ext4 disk fixture containing hello.txt"
	@echo "  storage-smoke      Verify read-only ext4 mount, file contents, and image integrity"
	@echo "  linux-rootfs-build Build a separate Linux kernel without an embedded /init"
	@echo "  rootfs-disk        Generate an ext4 root filesystem with /sbin/init"
	@echo "  rootfs-smoke       Verify Linux boots directly from read-only /dev/vda"
	@echo "  busybox-rootfs-build Build static GNU RV32 BusyBox with init and a shell (Linux host)"
	@echo "  busybox-rootfs-disk Create a separate BusyBox ext4 root filesystem"
	@echo "  busybox-rootfs     Boot the disk-root kernel into an interactive serial shell (Ctrl-C exits)"
	@echo "  disk-persistence-smoke Verify writable disk persistence across two boots of a disposable copy"

build:
	$(CARGO) build $(CARGO_FLAGS)

release-build:
	$(CARGO) build --release --quiet $(CARGO_FLAGS)

test:
	$(CARGO) test $(CARGO_FLAGS)

clippy:
	$(CARGO) clippy $(CARGO_FLAGS) -- -D warnings

fmt:
	$(CARGO) fmt

check: build test clippy

clean:
	$(CARGO) clean

# =============================================================================
# riscv-tests
# =============================================================================

riscv-tests-build:
	@if [ ! -f "$(RISCV_TESTS_DIR)/env/p/riscv_test.h" ]; then \
		git submodule update --init --recursive --depth 1 -- $(RISCV_TESTS_DIR); \
	fi
	@actual=$$(git -C $(RISCV_TESTS_DIR) rev-parse HEAD) && expected=$$(git rev-parse :$(RISCV_TESTS_DIR)) && \
		test "$$actual" = "$$expected" || \
		{ printf '%s\n' 'riscv-tests must be at the pinned revision (git submodule update -- tests/riscv-tests).' >&2; exit 1; }
	$(MAKE) -C $(RISCV_TESTS_DIR)/isa XLEN=32 RISCV_PREFIX="$(CROSS_COMPILE)" \
		RISCV_GCC_OPTS='-static -mcmodel=medany -fvisibility=hidden -nostdlib -nostartfiles -ffreestanding -fno-builtin -fno-pie -no-pie -march=rv32gc -mabi=ilp32d' \
		rv32ui rv32um rv32ua rv32uc rv32uf rv32ud rv32mi rv32si
	@mkdir -p "$(RISCV_TESTS_BIN_DIR)"
	@for group in rv32ui rv32um rv32ua rv32uc rv32uf rv32ud rv32mi rv32si; do \
		cp $(RISCV_TESTS_DIR)/isa/$$group-* "$(RISCV_TESTS_BIN_DIR)/" || exit $$?; \
	done

riscv-tests: build riscv-tests-build
	@pass=0; fail=0; fails=""; \
	for suite in $(RISCV_TEST_SUITES); do \
		for f in $(RISCV_TESTS_BIN_DIR)/$$suite-*; do \
			case "$$f" in *.dump|*.bin|*.txt) continue;; esac; \
			[ -f "$$f" ] || continue; \
			result=$$($(CARGO) run --quiet $(CARGO_FLAGS) -- "$$f" 2>&1 | tail -1); \
			if [ "$$result" = "PASS" ]; then \
				pass=$$((pass+1)); \
			else \
				fail=$$((fail+1)); \
				fails="$$fails\n  $$(basename $$f): $$result"; \
			fi; \
		done; \
	done; \
	if [ $$fail -gt 0 ]; then printf "Failures:$$fails\n"; fi; \
	echo "riscv-tests: PASS=$$pass FAIL=$$fail"; \
	if [ $$((pass+fail)) -eq 0 ]; then \
		echo "Error: no ISA test binaries found" >&2; exit 1; \
	fi; \
	[ $$fail -eq 0 ]

riscv-tests-clean:
	@if [ -f $(RISCV_TESTS_DIR)/isa/Makefile ]; then \
		$(MAKE) -C $(RISCV_TESTS_DIR)/isa XLEN=32 RISCV_PREFIX="$(CROSS_COMPILE)" clean; \
	fi
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32ui-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32um-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32ua-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32uc-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32uf-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32ud-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32mi-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32si-*
	@echo "riscv-tests cleaned"

# =============================================================================
# Device tree
# =============================================================================

# File target — compiled from .dts source via dtc, skipped if up to date.
$(DEVICE_TREE_DTB): $(DEVICE_TREE_DIR)/rvsim.dts
	@mkdir -p $(DEVICE_TREE_BIN_DIR)
	dtc -I dts -O dtb -o $@ $<

device-tree: $(DEVICE_TREE_DTB)

device-tree-clean:
	@rm -f $(DEVICE_TREE_DTB)
	@echo "device-tree cleaned"

# =============================================================================
# OpenSBI
# =============================================================================

opensbi-build:
	@if [ ! -f "$(OPENSBI_DIR)/Makefile" ]; then \
		git submodule update --init --depth 1 -- $(OPENSBI_DIR); \
	fi
	@actual=$$(git -C $(OPENSBI_DIR) rev-parse HEAD) && expected=$$(git rev-parse :$(OPENSBI_DIR)) && \
		test "$$actual" = "$$expected" || \
		{ printf '%s\n' 'OpenSBI must be at the pinned revision (git submodule update -- tests/opensbi).' >&2; exit 1; }
	$(MAKE) -C $(OPENSBI_DIR) CROSS_COMPILE="$(CROSS_COMPILE)" \
		PLATFORM=generic \
		PLATFORM_RISCV_XLEN=32 \
		PLATFORM_RISCV_ISA=rv32gc \
		FW_JUMP_ADDR=0x80400000 \
		FW_JUMP_FDT_ADDR=0x82200000 \
		FW_JUMP=y
	@mkdir -p "$(OPENSBI_BIN_DIR)"
	cp "$(OPENSBI_DIR)/build/platform/generic/firmware/fw_jump.elf" "$(OPENSBI_ELF)"

$(OPENSBI_ELF):
	$(MAKE) opensbi-build

opensbi: release-build $(OPENSBI_ELF) device-tree
	$(MAKE) -C $(OPENSBI_PAYLOAD_DIR) CROSS_COMPILE="$(CROSS_COMPILE)"
	$(CARGO) run --release $(CARGO_FLAGS) -- \
		$(OPENSBI_ELF) \
		--dtb $(DEVICE_TREE_DTB) \
		--kernel $(OPENSBI_PAYLOAD_BIN) \
		--tohost-elf $(OPENSBI_PAYLOAD_ELF)

opensbi-clean:
	@if [ -f $(OPENSBI_DIR)/Makefile ]; then \
		$(MAKE) -C $(OPENSBI_DIR) clean; \
	fi
	$(MAKE) -C $(OPENSBI_PAYLOAD_DIR) clean
	@rm -f $(OPENSBI_ELF)
	@echo "opensbi cleaned"

# =============================================================================
# Linux
# =============================================================================

busybox-build:
	CROSS_COMPILE="$(CROSS_COMPILE)" bash tests/initramfs/build.sh

busybox-rootfs-build:
	BUSYBOX_ROOTFS_DIR="$(abspath $(BUSYBOX_ROOTFS_DIR))" CROSS_COMPILE="$(CROSS_COMPILE)" bash tests/initramfs/build.sh rootfs

$(BUSYBOX_ROOTFS_BINARY): tests/initramfs/build.sh
	$(MAKE) busybox-rootfs-build

busybox-rootfs-disk: $(BUSYBOX_ROOTFS_BINARY)
	@mkdir -p "$$(dirname "$(BUSYBOX_ROOTFS_DISK)")"
	@test ! -e "$(BUSYBOX_ROOTFS_DISK)" || { printf '%s\n' 'Refusing to overwrite an existing disk image.' >&2; exit 1; }
	python3 -I tests/initramfs/storage-disk.py create "$(BUSYBOX_ROOTFS_DISK)" --busybox "$(BUSYBOX_ROOTFS_BINARY)" --mke2fs "$(MKE2FS)" --debugfs "$(DEBUGFS)"

busybox-rootfs: release-build
	$(CARGO) run --release $(CARGO_FLAGS) -- \
		"$(if $(BUSYBOX_ROOTFS_ARTIFACTS),$(BUSYBOX_ROOTFS_ARTIFACTS)/fw_jump.elf,$(OPENSBI_ELF))" \
		--dtb "$(if $(BUSYBOX_ROOTFS_ARTIFACTS),$(BUSYBOX_ROOTFS_ARTIFACTS)/rootfs.dtb,$(ROOTFS_DTB))" \
		--kernel "$(if $(BUSYBOX_ROOTFS_ARTIFACTS),$(BUSYBOX_ROOTFS_ARTIFACTS)/Image,$(ROOTFS_IMAGE))" \
		--disk-ro "$(BUSYBOX_ROOTFS_DISK)" --max-cycles 18446744073709551615

disk-persistence-smoke: release-build
	python3 -I tests/initramfs/disk-persistence.py \
		--simulator "$(DISK_PERSISTENCE_SIMULATOR)" \
		--firmware "$(if $(BUSYBOX_ROOTFS_ARTIFACTS),$(BUSYBOX_ROOTFS_ARTIFACTS)/fw_jump.elf,$(OPENSBI_ELF))" \
		--dtb "$(if $(BUSYBOX_ROOTFS_ARTIFACTS),$(BUSYBOX_ROOTFS_ARTIFACTS)/rootfs.dtb,$(ROOTFS_DTB))" \
		--kernel "$(if $(BUSYBOX_ROOTFS_ARTIFACTS),$(BUSYBOX_ROOTFS_ARTIFACTS)/Image,$(ROOTFS_IMAGE))" \
		--disk "$(BUSYBOX_ROOTFS_DISK)" --timeout "$(DISK_PERSISTENCE_TIMEOUT)" --log "$(DISK_PERSISTENCE_LOG)"

linux-build:
	@test "$$(uname -s)" = Linux || \
		{ printf '%s\n' 'linux-build needs a Linux host and a case-sensitive filesystem; use a Linux container or VM.' >&2; exit 1; }
	@if [ ! -f "$(LINUX_DIR)/Makefile" ]; then \
		git submodule update --init --depth 1 -- $(LINUX_DIR); \
	fi
	@actual=$$(git -C $(LINUX_DIR) rev-parse HEAD) && expected=$$(git rev-parse :$(LINUX_DIR)) && \
		test "$$actual" = "$$expected" || \
		{ printf '%s\n' 'Linux must be at the pinned revision (git submodule update -- tests/linux).' >&2; exit 1; }
	@mkdir -p "$(LINUX_BUILD_DIR)"
	$(CROSS_COMPILE)gcc -march=rv32gc -mabi=ilp32d -nostdlib -static -no-pie \
		-o "$(LINUX_BUILD_DIR)/smoke-init" "$(LINUX_SMOKE_INIT)"
	@printf '%s\n' 'dir /dev 0755 0 0' 'nod /dev/console 0600 0 0 c 5 1' \
		'file /init $(LINUX_BUILD_DIR)/smoke-init 0755 0 0' >"$(LINUX_BUILD_DIR)/initramfs.list"
	$(MAKE) -C $(LINUX_DIR) O="$(LINUX_BUILD_DIR)" ARCH=riscv CROSS_COMPILE="$(CROSS_COMPILE)" rv32_defconfig
	$(LINUX_DIR)/scripts/config --file "$(LINUX_BUILD_DIR)/.config" \
		--disable SMP --disable MODULES --disable NET --disable DRM --disable USB \
		--disable SOUND --disable BPF_SYSCALL --disable DEBUG_INFO --disable DEBUG_INFO_DWARF_TOOLCHAIN_DEFAULT \
		--enable BLK_DEV_INITRD --enable BINFMT_ELF --enable SERIAL_8250 --enable SERIAL_8250_CONSOLE \
		--enable SERIAL_OF_PLATFORM --set-str INITRAMFS_SOURCE "$(abspath $(LINUX_INITRAMFS))" $(LINUX_EXTRA_CONFIG)
	$(MAKE) -C $(LINUX_DIR) O="$(LINUX_BUILD_DIR)" ARCH=riscv CROSS_COMPILE="$(CROSS_COMPILE)" olddefconfig
	$(MAKE) -C $(LINUX_DIR) O="$(LINUX_BUILD_DIR)" ARCH=riscv CROSS_COMPILE="$(CROSS_COMPILE)" Image
	cp "$(LINUX_BUILD_DIR)/arch/riscv/boot/Image" "$(LINUX_IMAGE)"

linux-rootfs-build:
	@test "$$(uname -s)" = Linux || \
		{ printf '%s\n' 'linux-rootfs-build needs a Linux host and a case-sensitive filesystem; use a Linux container or VM.' >&2; exit 1; }
	@if [ ! -f "$(LINUX_DIR)/Makefile" ]; then \
		git submodule update --init --depth 1 -- $(LINUX_DIR); \
	fi
	@actual=$$(git -C $(LINUX_DIR) rev-parse HEAD) && expected=$$(git rev-parse :$(LINUX_DIR)) && \
		test "$$actual" = "$$expected" || \
		{ printf '%s\n' 'Linux must be at the pinned revision (git submodule update -- tests/linux).' >&2; exit 1; }
	@mkdir -p "$(abspath $(ROOTFS_BIN_DIR)/build)"
	$(MAKE) -C $(LINUX_DIR) O="$(abspath $(ROOTFS_BIN_DIR)/build)" ARCH=riscv CROSS_COMPILE="$(CROSS_COMPILE)" rv32_defconfig
	$(LINUX_DIR)/scripts/config --file "$(abspath $(ROOTFS_BIN_DIR)/build)/.config" \
		--disable SMP --disable MODULES --disable NET --disable DRM --disable USB \
		--disable SOUND --disable BPF_SYSCALL --disable DEBUG_INFO --disable DEBUG_INFO_DWARF_TOOLCHAIN_DEFAULT \
		--disable BLK_DEV_INITRD --set-str INITRAMFS_SOURCE "" --enable BINFMT_ELF \
		--enable SERIAL_8250 --enable SERIAL_8250_CONSOLE --enable SERIAL_OF_PLATFORM \
		--enable BLOCK --enable VIRTIO --enable VIRTIO_MMIO --enable VIRTIO_BLK \
		--enable EXT4_FS --enable DEVTMPFS --enable DEVTMPFS_MOUNT
	$(MAKE) -C $(LINUX_DIR) O="$(abspath $(ROOTFS_BIN_DIR)/build)" ARCH=riscv CROSS_COMPILE="$(CROSS_COMPILE)" olddefconfig
	$(MAKE) -C $(LINUX_DIR) O="$(abspath $(ROOTFS_BIN_DIR)/build)" ARCH=riscv CROSS_COMPILE="$(CROSS_COMPILE)" Image
	cp "$(abspath $(ROOTFS_BIN_DIR)/build)/arch/riscv/boot/Image" "$(ROOTFS_IMAGE)"
	$(MAKE) "$(ROOTFS_DTB)" "$(ROOTFS_INIT)"

$(ROOTFS_DTB): $(DEVICE_TREE_DIR)/rootfs.dts $(DEVICE_TREE_DIR)/storage.dts $(DEVICE_TREE_DIR)/rvsim.dts
	@mkdir -p "$(DEVICE_TREE_BIN_DIR)"
	dtc -I dts -O dtb -o "$@" "$<"

$(ROOTFS_INIT): tests/initramfs/rootfs-init.S
	@mkdir -p "$(ROOTFS_BIN_DIR)"
	$(CROSS_COMPILE)gcc -march=rv32gc -mabi=ilp32d -nostdlib -static -no-pie -o "$@" "$<"

rootfs-disk: $(ROOTFS_INIT)
	@mkdir -p "$$(dirname "$(ROOTFS_DISK)")"
	@test ! -e "$(ROOTFS_DISK)" || { printf '%s\n' 'Refusing to overwrite an existing disk image.' >&2; exit 1; }
	python3 -I tests/initramfs/storage-disk.py create "$(ROOTFS_DISK)" --init "$(ROOTFS_INIT)" --mke2fs "$(MKE2FS)" --debugfs "$(DEBUGFS)"

rootfs-smoke:
	$(MAKE) storage-smoke STORAGE_IMAGE="$(ROOTFS_IMAGE)" STORAGE_SMOKE_DTB="$(ROOTFS_DTB)" \
		STORAGE_DISK="$(ROOTFS_DISK)" STORAGE_SMOKE_ARTIFACTS="$(ROOTFS_SMOKE_ARTIFACTS)" \
		STORAGE_SMOKE_TIMEOUT="$(ROOTFS_SMOKE_TIMEOUT)" STORAGE_SMOKE_LOG="$(ROOTFS_SMOKE_LOG)" \
		STORAGE_SMOKE_OPTION=--rootfs-smoke STORAGE_SMOKE_LABEL='Linux disk-root /sbin/init' STORAGE_DTB_FILE=rootfs.dtb

linux-storage-build:
	$(MAKE) linux-build LINUX_BIN_DIR="$(STORAGE_BIN_DIR)" \
		LINUX_SMOKE_INIT=tests/initramfs/storage-init.S \
		LINUX_EXTRA_CONFIG='--enable BLOCK --enable VIRTIO --enable VIRTIO_MMIO --enable VIRTIO_BLK --enable DEVTMPFS --enable EXT4_FS'
	$(MAKE) "$(STORAGE_DTB)"

$(STORAGE_DTB): $(DEVICE_TREE_DIR)/storage.dts $(DEVICE_TREE_DIR)/rvsim.dts
	@mkdir -p "$(DEVICE_TREE_BIN_DIR)"
	dtc -I dts -O dtb -o "$@" "$<"

storage-disk:
	@mkdir -p "$$(dirname "$(STORAGE_DISK)")"
	@test ! -e "$(STORAGE_DISK)" || { printf '%s\n' 'Refusing to overwrite an existing disk image.' >&2; exit 1; }
	python3 -I tests/initramfs/storage-disk.py create "$(STORAGE_DISK)" --mke2fs "$(MKE2FS)" --debugfs "$(DEBUGFS)"

storage-smoke:
	@test ! "$(STORAGE_DISK)" -ef "$(STORAGE_SMOKE_LOG)" || { printf '%s\n' 'Refusing to use the backing image as the serial log.' >&2; exit 1; }
	@mkdir -p "$$(dirname "$(STORAGE_SMOKE_LOG)")"
	@result=0; \
	before=$$(python3 -I tests/initramfs/storage-disk.py sha256 "$(STORAGE_DISK)" 2>"$(STORAGE_SMOKE_LOG)") || { \
		cat "$(STORAGE_SMOKE_LOG)"; printf 'Serial log: %s\n' "$(STORAGE_SMOKE_LOG)"; exit 1; }; \
	$(CARGO) run --release --quiet $(CARGO_FLAGS) -- \
		"$(if $(STORAGE_SMOKE_ARTIFACTS),$(STORAGE_SMOKE_ARTIFACTS)/fw_jump.elf,$(OPENSBI_ELF))" \
		--dtb "$(if $(STORAGE_SMOKE_ARTIFACTS),$(STORAGE_SMOKE_ARTIFACTS)/$(STORAGE_DTB_FILE),$(STORAGE_SMOKE_DTB))" \
		--kernel "$(if $(STORAGE_SMOKE_ARTIFACTS),$(STORAGE_SMOKE_ARTIFACTS)/Image,$(STORAGE_IMAGE))" \
		--disk-ro "$(STORAGE_DISK)" $(STORAGE_SMOKE_OPTION) "$(STORAGE_SMOKE_TIMEOUT)" \
		</dev/null >"$(STORAGE_SMOKE_LOG)" 2>&1 || result=$$?; \
	if after=$$(python3 -I tests/initramfs/storage-disk.py sha256 "$(STORAGE_DISK)" 2>>"$(STORAGE_SMOKE_LOG)"); then \
		if [ "$$before" = "$$after" ]; then \
			printf 'PASS: backing image SHA-256 unchanged: %s\n' "$$after" >>"$(STORAGE_SMOKE_LOG)"; \
		else \
			printf 'FAIL: backing image SHA-256 changed\n' >>"$(STORAGE_SMOKE_LOG)"; result=1; \
		fi; \
	else \
		printf 'FAIL: backing image SHA-256 unavailable\n' >>"$(STORAGE_SMOKE_LOG)"; result=1; \
	fi; \
	if [ "$$result" -eq 0 ]; then \
		grep '^PASS: $(STORAGE_SMOKE_LABEL) reached ' "$(STORAGE_SMOKE_LOG)" || result=$$?; \
	fi; \
	if [ "$$result" -eq 0 ]; then \
		grep '^PASS: backing image SHA-256 unchanged: ' "$(STORAGE_SMOKE_LOG)" || result=$$?; \
	else \
		tail -n 15 "$(STORAGE_SMOKE_LOG)"; \
	fi; \
	printf 'Serial log: %s\n' "$(STORAGE_SMOKE_LOG)"; \
	exit "$$result"

linux: release-build $(OPENSBI_ELF) device-tree
	$(CARGO) run --release $(CARGO_FLAGS) -- \
		$(OPENSBI_ELF) \
		--dtb $(DEVICE_TREE_DTB) \
		--kernel $(LINUX_IMAGE)

linux-smoke:
	@mkdir -p "$$(dirname "$(LINUX_SMOKE_LOG)")"
	@result=0; \
	$(CARGO) run --release --quiet $(CARGO_FLAGS) -- \
		"$(if $(LINUX_SMOKE_ARTIFACTS),$(LINUX_SMOKE_ARTIFACTS)/fw_jump.elf,$(OPENSBI_ELF))" \
		--dtb "$(if $(LINUX_SMOKE_ARTIFACTS),$(LINUX_SMOKE_ARTIFACTS)/rvsim.dtb,$(DEVICE_TREE_DTB))" \
		--kernel "$(if $(LINUX_SMOKE_ARTIFACTS),$(LINUX_SMOKE_ARTIFACTS)/Image,$(LINUX_IMAGE))" \
		--linux-smoke "$(LINUX_SMOKE_TIMEOUT)" </dev/null >"$(LINUX_SMOKE_LOG)" 2>&1 || result=$$?; \
	if [ "$$result" -eq 0 ]; then \
		grep '^PASS: Linux /init reached ' "$(LINUX_SMOKE_LOG)" || result=$$?; \
	else \
		tail -n 15 "$(LINUX_SMOKE_LOG)"; \
	fi; \
	printf 'Serial log: %s\n' "$(LINUX_SMOKE_LOG)"; \
	exit "$$result"
