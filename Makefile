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

# =============================================================================
# Targets
# =============================================================================

.PHONY: help build release-build test clippy fmt check riscv-tests riscv-tests-build riscv-tests-clean \
        opensbi opensbi-build opensbi-clean device-tree device-tree-clean \
        busybox-build linux linux-build linux-smoke clean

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
		--enable SERIAL_OF_PLATFORM --set-str INITRAMFS_SOURCE "$(abspath $(LINUX_INITRAMFS))"
	$(MAKE) -C $(LINUX_DIR) O="$(LINUX_BUILD_DIR)" ARCH=riscv CROSS_COMPILE="$(CROSS_COMPILE)" olddefconfig
	$(MAKE) -C $(LINUX_DIR) O="$(LINUX_BUILD_DIR)" ARCH=riscv CROSS_COMPILE="$(CROSS_COMPILE)" Image
	cp "$(LINUX_BUILD_DIR)/arch/riscv/boot/Image" "$(LINUX_IMAGE)"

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
