# RVSIM

A **R**ISC-**V** **sim**ulator (RV32GC + Sv32 MMU) in Rust that boots Linux.

## Toolchain

All guest builds use one GNU RISC-V Linux/glibc toolchain from the
[official upstream](https://github.com/riscv-collab/riscv-gnu-toolchain):
GCC, GNU binutils, and the RV32 libc/sysroot. LLVM and a separate bare-metal
Newlib compiler are not required. Rust/Cargo builds the simulator for the host.

### Linux

Use the upstream `riscv32-glibc-ubuntu-24.04-gcc.tar.xz` release artifact,
not the `elf` or `llvm` archive. Match the compiler's host architecture to your
Linux machine; the Ubuntu release binaries run on x86-64 Linux. Verify the
release's SHA-256 digest before extracting it. The guest build targets are
verified with upstream release `2026.12.24` (GCC `16.1.0`). Add its `bin`
directory to `PATH`, for example:

```bash
export PATH="/opt/riscv/bin:$PATH"
export CROSS_COMPILE=riscv32-unknown-linux-gnu-
"${CROSS_COMPILE}gcc" --version
"${CROSS_COMPILE}gcc" -print-sysroot
```

For another host architecture, build the same toolchain from upstream after
installing the prerequisites listed in its README:

```bash
git clone https://github.com/riscv-collab/riscv-gnu-toolchain.git
cd riscv-gnu-toolchain
./configure --prefix="$HOME/opt/riscv" --with-arch=rv32gc --with-abi=ilp32d
make -j"$(nproc)" linux
export PATH="$HOME/opt/riscv/bin:$PATH"
```

The Linux/glibc build supplies static libc, headers and libgcc for BusyBox;
it also builds freestanding firmware and ISA tests with `-nostdlib`.
All recipes default to `CROSS_COMPILE=riscv32-unknown-linux-gnu-`. Override
that one variable consistently if your equivalent RV32-capable GNU Linux
compiler has another prefix. A default RV64 sysroot without RV32 libraries is
not sufficient. ISA test C code uses `ilp32d` to match this sysroot.

Host dependencies for guest builds on Debian / Ubuntu:

```bash
sudo apt install build-essential ca-certificates git python3 flex bison bc gawk \
    libssl-dev libelf-dev device-tree-compiler cpio xz-utils pkg-config file
```

### macOS and Windows

On macOS, build guests inside a Linux container or VM, such as OrbStack.
Install the GNU toolchain and host dependencies inside it, and keep the Linux
checkout on its case-sensitive filesystem, not a macOS bind mount; avoid
spaces in checkout paths. On Apple Silicon, build the toolchain for Linux
ARM64 or use an x86-64 Linux container for the upstream x86-64 release.
On Windows, use WSL and follow the Linux instructions.

Copy the guest artifacts back to run the native host simulator; macOS does
not need its own RISC-V C compiler when using prebuilt guests.

## Run ISA Tests

From the project root:

```bash
make -j"$(nproc)" riscv-tests-build   # Build only, using the pinned sources
make riscv-tests                   # Build and run the full RV32GC suite
cargo test
cargo run -- tests/riscv-tests-bin/rv32ui-p-add
```

The build selects the integer, multiply/divide, atomic, compressed,
single/double floating-point, machine-mode and supervisor-mode groups.
Both bare-metal `*-p` and virtual-memory `*-v` tests are included where
upstream provides them; unrelated extensions and benchmarks are not built.
Binaries and disassembly go to `tests/riscv-tests-bin/`.
Run `make riscv-tests-clean` before rebuilding existing tests with a different
compiler or ABI.

To run only selected suites:

```bash
make riscv-tests RISCV_TEST_SUITES='rv32ui-p rv32ui-v'
```

On macOS with prebuilt ISA binaries, skip the Linux build step using
`make -o riscv-tests-build riscv-tests`.

---

## Compiling the Device Tree

You also need `dtc` (device-tree compiler):

```bash
# Debian / Ubuntu
sudo apt install device-tree-compiler
```

The DTB is compiled from `tests/device-tree/rvsim.dts`:

```bash
dtc -I dts -O dtb -o tests/device-tree-bin/rvsim.dtb tests/device-tree/rvsim.dts
```

## Building the smoke-test guest

Run the build targets from a Linux checkout. On macOS, use a Linux container
or VM (such as one managed by OrbStack), and check out the source on its
case-sensitive Linux filesystem rather than a macOS bind mount.

```bash
make -j"$(nproc)" opensbi-build
make -j"$(nproc)" linux-build
make device-tree
```

`opensbi-build` writes `tests/opensbi-bin/fw_jump.elf`. `linux-build` writes
`tests/linux-bin/Image` with the smoke-test `/init` embedded; it is not an
interactive shell. Both targets use the submodule revisions pinned in rvsim.
For an interactive BusyBox shell, use `busybox-build` and set
`LINUX_INITRAMFS` as shown below.

With a separate guest builder, copy just `fw_jump.elf`, `Image`, and
`rvsim.dtb` to one host directory and pass it as `LINUX_SMOKE_ARTIFACTS` to
`make linux-smoke`.

## Building OpenSBI manually

Check out the **opensbi** submodule:

``` bash
git submodule update --init --depth 1 tests/opensbi
cd tests/opensbi
```

Build it:

``` bash
make CROSS_COMPILE="$CROSS_COMPILE" \
     PLATFORM=generic \
     PLATFORM_RISCV_XLEN=32 \
     PLATFORM_RISCV_ISA=rv32gc \
     FW_JUMP_ADDR=0x80400000 \
     FW_JUMP_FDT_ADDR=0x82200000 \
     -j$(nproc)
```

Copy the binary to **opensbi-bin** folder:

``` bash
cp build/platform/generic/firmware/fw_jump.elf /path/to/rvsim/tests/opensbi-bin/
```

## Building a custom Linux kernel

### Prerequisites

You also need some standard build tools:

```bash
# Debian / Ubuntu
sudo apt install flex bison bc libssl-dev
```

### Get the Kernel source

The project includes a git submodule pointing to the **linux-6.12.y**
stable branch:

```bash
git submodule update --init --depth 1 tests/linux
cd tests/linux
```

> **Tip:** The Linux kernel repo is large — even a shallow clone can be
> slow on a poor connection. As an alternative you can download a tarball
> from [The Linux Kernel Archives](https://www.kernel.org/) (e.g.
> **linux-6.12.92.tar.xz**) and extract it into `tests/linux/`. This is only
> for manual custom builds; the automated targets require the pinned Git
> submodule revision.

### Configure the Kernel

Start from the default RISC-V 32-bit defconfig, then apply the options
rvsim needs. A minimal `.config` can be produced with:

```bash
make ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" rv32_defconfig
./scripts/config --disable SMP --disable MODULES --disable NET \
    --enable BLK_DEV_INITRD --enable BINFMT_ELF --enable SERIAL_8250 \
    --enable SERIAL_8250_CONSOLE --enable SERIAL_OF_PLATFORM
make ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" olddefconfig
```

Optional:

Tweak the config — open `.config` in an editor or use `menuconfig`:

```bash
make ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" menuconfig
```

### Build

```bash
make ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" -j$(nproc)
```

The kernel Image will be at:

```plaintext
arch/riscv/boot/Image
```

## Building the initramfs

The kernel needs a root filesystem. We provide two options: a minimal
hello-world init (for quick smoke tests) and a BusyBox-based initramfs
(for an interactive shell with real utilities).

### Option A: Minimal init (hello world)

`tests/initramfs/init.c` prints a message and echoes input until EOF.
For automated boot testing, `make linux-build` instead embeds the freestanding
`smoke-init.S`, which prints `RVSIM_LINUX_BOOT_OK` and stays alive.

From the project root:

```bash
"${CROSS_COMPILE}gcc" -march=rv32gc -mabi=ilp32d -static \
    -o tests/initramfs/init tests/initramfs/init.c
```

Create a cpio archive using the kernel's `gen_init_cpio` and the
manifest file `tests/initramfs/minimal_list.txt`:

```bash
cc -O2 -o tests/initramfs/gen_init_cpio tests/linux/usr/gen_init_cpio.c
mkdir -p tests/initramfs-bin
(cd tests/initramfs && ./gen_init_cpio minimal_list.txt > ../initramfs-bin/initramfs.cpio)
```

### Option B: BusyBox initramfs (interactive shell)

This gives you a real shell (`/bin/sh`) and standard utilities (`ls`,
`cat`, `grep`, `vi`, `ps`, `dmesg`, etc.) after boot.

#### Automated build

Run the build-only target on Linux with the same GNU Linux/glibc toolchain:

```bash
make busybox-build
make -j"$(nproc)" linux-build LINUX_INITRAMFS=tests/initramfs-bin/initramfs.cpio
make linux
```

The target calls `bash tests/initramfs/build.sh`, which also works directly
from any current directory and initializes the pinned BusyBox and Linux
sources as needed. It keeps build products in `tests/initramfs/_build/`
without cleaning or modifying the source trees.

This builds BusyBox from the `tests/busybox` submodule (1.37, statically
linked for RV32GC) and produces `tests/initramfs-bin/initramfs.cpio`.
You can override the compiler:

```bash
CROSS_COMPILE=/path/to/toolchain/bin/riscv32-unknown-linux-gnu- \
    bash tests/initramfs/build.sh
```

#### Manual build

```bash
# 1. Build BusyBox from the submodule
git submodule update --init tests/busybox
cd tests/busybox

make ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" defconfig
sed -i \
    -e 's/^# CONFIG_STATIC is not set$/CONFIG_STATIC=y/' \
    -e 's/^CONFIG_SHA1_HWACCEL=y$/# CONFIG_SHA1_HWACCEL is not set/' \
    -e 's/^CONFIG_SHA256_HWACCEL=y$/# CONFIG_SHA256_HWACCEL is not set/' \
    -e 's/^CONFIG_TC=y$/# CONFIG_TC is not set/' \
    .config
yes "" | make ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" oldconfig
make ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" \
    EXTRA_CFLAGS='-march=rv32gc -mabi=ilp32d' \
    EXTRA_LDFLAGS='-march=rv32gc -mabi=ilp32d' -j"$(nproc)"

# 2. Copy binary and build cpio
cp busybox ../initramfs/busybox
cd ../initramfs

# Build gen_init_cpio if needed:
cd ../linux && make usr/gen_init_cpio && cd -

../linux/usr/gen_init_cpio initramfs_list.txt > ../initramfs-bin/initramfs.cpio
```

### Embed in the kernel

Both options above produce `tests/initramfs-bin/initramfs.cpio`. Update
the kernel `.config` to embed it and rebuild:

```bash
cd tests/linux
./scripts/config --set-str CONFIG_INITRAMFS_SOURCE \
    "$(realpath ../initramfs-bin/initramfs.cpio)"
make ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" -j$(nproc)
cp arch/riscv/boot/Image ../linux-bin/Image
```

## Booting Linux

rvsim boots Linux via OpenSBI (fw_jump) → Linux kernel → userspace init.
At runtime, pass the firmware, kernel Image and device-tree blob. The
initramfs is embedded in the kernel Image, not loaded separately:

| Component          | File                                 | How to get                                    |
|--------------------|--------------------------------------|-----------------------------------------------|
| OpenSBI firmware   | `tests/opensbi-bin/fw_jump.elf`      | Build from source (see above)                 |
| Device tree blob   | `tests/device-tree-bin/rvsim.dtb`    | Compiled from `rvsim.dts` (see above)         |
| Linux kernel Image | `tests/linux-bin/Image`              | Build from source (see above)                 |
| initramfs (cpio)   | `tests/initramfs-bin/initramfs.cpio` | Build and embed in the kernel (see above)      |

### Run

```bash
cargo run -- \
  tests/opensbi-bin/fw_jump.elf \
  --dtb tests/device-tree-bin/rvsim.dtb \
  --kernel tests/linux-bin/Image
```

Kernel output appears on stdout. Use `--max-cycles` to control the
simulation length (default 1 billion cycles).

### Linux boot smoke test

Run `make linux-smoke` with prebuilt firmware, DTB, and a kernel whose embedded
initramfs `/init` prints `RVSIM_LINUX_BOOT_OK` on its own serial line. To use
artifacts built in OrbStack without copying them into the repository:

```bash
make linux-smoke LINUX_SMOKE_ARTIFACTS=/path/to/artifacts
```

The directory must contain `fw_jump.elf`, `rvsim.dtb`, and `Image`. The test
reports simulator steps and host wall time at the marker, and saves the serial
log and simulator diagnostics to `target/linux-smoke.log` on pass or failure.
Override the 120-second timeout with `LINUX_SMOKE_TIMEOUT` (in seconds) and the
log path with `LINUX_SMOKE_LOG`.

### Debug environment variables

| Variable             | Effect                                                            |
|----------------------|-------------------------------------------------------------------|
| `RVSIM_TRACE=1`      | Print PC, privilege mode, and key CSRs every cycle (very verbose) |
| `RVSIM_UART_TRACE=1` | Log every UART register read/write                                |
| `RVSIM_SBI_LOG=1`    | Log SBI ecalls from S-mode to M-mode                              |
