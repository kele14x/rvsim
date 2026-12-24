# Convenience targets for common rvsim workflows.
# Run `make help` for a list.

# =============================================================================
# Tool configuration
# =============================================================================

CARGO        ?= cargo
CARGO_FLAGS  ?=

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

# riscv-tests suite prefixes. Override on the command line, e.g.
#   make riscv-tests RISCV_TEST_SUITES='rv32ui-p rv32uc-p'
RISCV_TEST_SUITES    ?= rv32ui-p rv32um-p rv32ua-p rv32uc-p rv32uf-p rv32ud-p \
                         rv32mi-p rv32si-p rv32ui-v rv32um-v rv32ua-v rv32uc-v \
                         rv32uf-v rv32ud-v

# Sentinel stamps (placed in bin dirs to avoid rebuild loops)
RISCV_TESTS_STAMP    := $(RISCV_TESTS_BIN_DIR)/.built
OPENSBI_STAMP        := $(OPENSBI_BIN_DIR)/.built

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

.PHONY: help build release-build test clippy fmt check riscv-tests riscv-tests-clean \
        opensbi opensbi-clean device-tree device-tree-clean linux linux-smoke clean

help:
	@echo "Targets:"
	@echo "  build              Build all crates (debug)"
	@echo "  release-build      Build all crates (release)"
	@echo "  test               Run unit tests"
	@echo "  clippy             Lint with clippy"
	@echo "  fmt                Format with rustfmt"
	@echo "  check              build + test + clippy"
	@echo "  clean              cargo clean"
	@echo "  riscv-tests        Run the full riscv-tests suite (auto-builds on first run)"
	@echo "  riscv-tests-clean  Remove built test binaries to force a fresh rebuild"
	@echo "  device-tree        Compile device tree blob (auto-builds on first run)"
	@echo "  device-tree-clean  Remove compiled device tree blob"
	@echo "  opensbi            Boot OpenSBI fw_jump.elf (auto-builds on first run)"
	@echo "  opensbi-clean      Remove built OpenSBI binaries to force a fresh rebuild"
	@echo "  linux              Boot Linux (OpenSBI + kernel + DTB, release)"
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

# Sentinel file — runs fetch + build once, skipped on subsequent invocations
# unless riscv-tests-clean was run.
$(RISCV_TESTS_STAMP):
	@# Fetch source if not already present (keeps stamp independent of PHONY fetch).
	@if [ ! -f $(RISCV_TESTS_DIR)/configure ]; then \
		git submodule update --init --recursive --depth 1 $(RISCV_TESTS_DIR); \
	fi
	cd $(RISCV_TESTS_DIR) && autoconf && ./configure --with-xlen=32
	$(MAKE) -C $(RISCV_TESTS_DIR)
	@mkdir -p $(RISCV_TESTS_BIN_DIR)
	@cp $(RISCV_TESTS_DIR)/isa/rv32ui-* $(RISCV_TESTS_BIN_DIR)/
	@cp $(RISCV_TESTS_DIR)/isa/rv32um-* $(RISCV_TESTS_BIN_DIR)/
	@cp $(RISCV_TESTS_DIR)/isa/rv32ua-* $(RISCV_TESTS_BIN_DIR)/
	@cp $(RISCV_TESTS_DIR)/isa/rv32uc-* $(RISCV_TESTS_BIN_DIR)/
	@cp $(RISCV_TESTS_DIR)/isa/rv32uf-* $(RISCV_TESTS_BIN_DIR)/
	@cp $(RISCV_TESTS_DIR)/isa/rv32ud-* $(RISCV_TESTS_BIN_DIR)/
	@cp $(RISCV_TESTS_DIR)/isa/rv32mi-* $(RISCV_TESTS_BIN_DIR)/
	@cp $(RISCV_TESTS_DIR)/isa/rv32si-* $(RISCV_TESTS_BIN_DIR)/
	@touch $@
	@echo "riscv-tests binaries copied to $(RISCV_TESTS_BIN_DIR)/"

# Run the full riscv-tests suite.  Automatically fetches and builds the test
# binaries if they haven't been built yet (or after a clean).
# Exits non-zero if any test failed.
riscv-tests: build $(RISCV_TESTS_STAMP)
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

# Remove built artifacts and copied binaries so the next riscv-tests
# run rebuilds from scratch.
riscv-tests-clean:
	@# Clean the riscv-tests build output (isa/ binaries).
	@if [ -f $(RISCV_TESTS_DIR)/Makefile ]; then \
		$(MAKE) -C $(RISCV_TESTS_DIR) clean; \
	fi
	@# Remove autoconf / configure artifacts.
	@rm -f $(RISCV_TESTS_DIR)/Makefile
	@rm -f $(RISCV_TESTS_DIR)/config.status
	@rm -f $(RISCV_TESTS_DIR)/config.log
	@rm -f $(RISCV_TESTS_DIR)/configure
	@rm -rf $(RISCV_TESTS_DIR)/autom4te.cache
	@# Remove copied test binaries and sentinel.
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32ui-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32um-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32ua-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32uc-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32uf-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32ud-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32mi-*
	@rm -f $(RISCV_TESTS_BIN_DIR)/rv32si-*
	@rm -f $(RISCV_TESTS_STAMP)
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

# Sentinel file — builds OpenSBI and payload once, skipped on subsequent
# invocations unless opensbi-clean was run.
$(OPENSBI_STAMP):
	@if [ ! -f $(OPENSBI_DIR)/Makefile ]; then \
		git submodule update --init --depth 1 $(OPENSBI_DIR); \
	fi
	$(MAKE) -C $(OPENSBI_DIR) \
		CROSS_COMPILE=riscv64-unknown-linux-gnu- \
		PLATFORM=generic \
		PLATFORM_RISCV_XLEN=32 \
		PLATFORM_RISCV_ISA=rv32gc \
		FW_JUMP_ADDR=0x80400000 \
		FW_JUMP_FDT_ADDR=0x82200000 \
		-j$$(nproc)
	$(MAKE) -C $(OPENSBI_PAYLOAD_DIR)
	@mkdir -p $(OPENSBI_BIN_DIR)
	@cp $(OPENSBI_DIR)/build/platform/generic/firmware/fw_jump.elf $(OPENSBI_BIN_DIR)/
	@touch $@
	@echo "OpenSBI fw_jump.elf and payload copied to $(OPENSBI_BIN_DIR)/"

opensbi: release-build $(OPENSBI_STAMP) device-tree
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
	@rm -f $(OPENSBI_PAYLOAD_ELF)
	@rm -f $(OPENSBI_PAYLOAD_BIN)
	@rm -f $(OPENSBI_STAMP)
	@echo "opensbi cleaned"

# =============================================================================
# Linux
# =============================================================================

linux: release-build $(OPENSBI_STAMP) device-tree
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
