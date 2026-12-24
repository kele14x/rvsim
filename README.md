# RVSIM

A **R**ISC-**V** **sim**ulator (RV32GC + Sv32 MMU) in Rust that boots Linux.

## Run ISA Tests

### Prerequisite

Install the RISC-V cross-compiler toolchain.

#### Linux

On Linux the easiest way is to download the release binaries from <https://github.com/riscv-collab/riscv-gnu-toolchain>. Ensure you download the following 4 files:

- riscv32-elf-ubuntu-24.04-gcc.tar.xz
- riscv32-glibc-ubuntu-24.04-gcc.tar.xz
- riscv64-elf-ubuntu-24.04-gcc.tar.xz
- riscv64-glibc-ubuntu-24.04-gcc.tar.xz

Many distros ship a `riscv64-linux-gnu-` toolchain, but they often have issues.

Unzip them to a proper folder (for example `/opt/riscv`):

``` bash
tar xvf riscv32-elf-ubuntu-24.04-gcc.tar.xz -C /opt
tar xvf riscv32-glibc-ubuntu-24.04-gcc.tar.xz -C /opt
tar xvf riscv64-elf-ubuntu-24.04-gcc.tar.xz -C /opt
tar xvf riscv64-glibc-ubuntu-24.04-gcc.tar.xz -C /opt
```

Setup your environment variables:

``` bash
export PATH="/opt/riscv/bin:$PATH"
export RISCV="/opt/riscv"
```

You can add the above two lines to your `~/.bashrc` or `~/.zshrc`.

#### MacOS

On MacOS, there is a [brew package](https://github.com/riscv-software-src/homebrew-riscv) that ships the toolchain. However this toolchain was not able to compile OpenSBI. And I did not manage to compile it from source. Suggest you use a VM to run the Linux toolchain.

#### Windows

On Windows the easiest way is to use WSL and follow the Linux instructions.

### Build riscv-tests

Check out the **riscv-tests** repo:

``` bash
git submodule update --init --recursive --depth 1 tests/riscv-tests
cd tests/riscv-tests
```

Build it:

``` bash
autoconf
./configure --with-xlen=32 --prefix=$RISCV/target
make
```

Then copy the RISC-V ISA test binaries to folder **riscv-tests-bin**.

``` bash
cp isa/rv32ui-* /path/to/rvsim/tests/riscv-tests-bin
cp isa/rv32um-* /path/to/rvsim/tests/riscv-tests-bin
cp isa/rv32ua-* /path/to/rvsim/tests/riscv-tests-bin
cp isa/rv32uc-* /path/to/rvsim/tests/riscv-tests-bin
cp isa/rv32uf-* /path/to/rvsim/tests/riscv-tests-bin
cp isa/rv32ud-* /path/to/rvsim/tests/riscv-tests-bin
cp isa/rv32mi-* /path/to/rvsim/tests/riscv-tests-bin
cp isa/rv32si-* /path/to/rvsim/tests/riscv-tests-bin
```

### Run tests

From the project root, run:

``` bash
cargo build
cargo test
cargo run -- tests/riscv-tests-bin/rv32ui-p-add    # run a single riscv-test
make riscv-tests   # run all riscv-tests
```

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
# Debian / Ubuntu; tested with LLVM 19
sudo apt install build-essential ca-certificates git clang lld llvm python3 \
    flex bison bc libssl-dev libelf-dev device-tree-compiler cpio xz-utils pkg-config
make -j"$(nproc)" opensbi-build
make -j"$(nproc)" linux-build
make device-tree
```

`opensbi-build` writes `tests/opensbi-bin/fw_jump.elf`. `linux-build` writes
`tests/linux-bin/Image` with the smoke-test `/init` embedded; it is not an
interactive shell. Both targets use the submodule revisions pinned in rvsim.
For a custom kernel or a BusyBox shell, see the manual build below.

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
make CROSS_COMPILE=riscv64-unknown-linux-gnu- \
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
> **linux-6.12.92.tar.xz**) and extract it into `tests/linux/`.

### Configure the Kernel

Start from the default RISC-V 32-bit defconfig, then apply the options
rvsim needs. A minimal `.config` can be produced with:

```bash
make ARCH=riscv CROSS_COMPILE=riscv64-unknown-linux-gnu- rv32_defconfig
```

Optional:

Tweak the config — open `.config` in an editor or use `menuconfig`:

```bash
make ARCH=riscv CROSS_COMPILE=riscv64-unknown-linux-gnu- menuconfig
```

### Build

```bash
make ARCH=riscv CROSS_COMPILE=riscv64-unknown-linux-gnu- -j$(nproc)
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

`tests/initramfs/init.c` is a tiny C program that prints a message and
sleeps forever. Useful for testing that Linux boots to userspace.

```bash
cd tests/initramfs
riscv32-unknown-linux-gnu-gcc -march=rv32gc -mabi=ilp32d -static -o init init.c
```

Create a cpio archive using the kernel's `gen_init_cpio` and the
manifest file `tests/initramfs/minimal_list.txt`:

```bash
# Build gen_init_cpio (one-time):
cd tests/linux && make usr/gen_init_cpio && cd -

cd tests/initramfs
../../tests/linux/usr/gen_init_cpio minimal_list.txt > ../initramfs-bin/initramfs.cpio
```

### Option B: BusyBox initramfs (interactive shell)

This gives you a real shell (`/bin/sh`) and standard utilities (`ls`,
`cat`, `grep`, `vi`, `ps`, `dmesg`, etc.) after boot.

#### Automated build

Run the build script on a Linux machine with the RV32 toolchain:

```bash
git submodule update --init tests/busybox
cd tests/initramfs
./build.sh
```

This builds BusyBox from the `tests/busybox` submodule (1.37, statically
linked for RV32GC) and produces `tests/initramfs-bin/initramfs.cpio`.
You can override the compiler:

```bash
CROSS_COMPILE=riscv32-unknown-linux-gnu- ./build.sh
```

#### Manual build

```bash
# 1. Build BusyBox from the submodule
git submodule update --init tests/busybox
cd tests/busybox

make ARCH=riscv CROSS_COMPILE=riscv32-unknown-linux-gnu- defconfig
sed -i \
    -e 's/^# CONFIG_STATIC is not set$/CONFIG_STATIC=y/' \
    -e 's/^CONFIG_SHA1_HWACCEL=y$/# CONFIG_SHA1_HWACCEL is not set/' \
    -e 's/^CONFIG_SHA256_HWACCEL=y$/# CONFIG_SHA256_HWACCEL is not set/' \
    -e 's/^CONFIG_TC=y$/# CONFIG_TC is not set/' \
    .config
yes "" | make ARCH=riscv CROSS_COMPILE=riscv32-unknown-linux-gnu- oldconfig
make ARCH=riscv CROSS_COMPILE=riscv32-unknown-linux-gnu- -j$(nproc)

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
make ARCH=riscv CROSS_COMPILE=riscv64-unknown-linux-gnu- -j$(nproc)
cp arch/riscv/boot/Image ../linux-bin/Image
```

## Booting Linux

rvsim boots Linux via OpenSBI (fw_jump) → Linux kernel → userspace init.
You need three binaries plus a device-tree blob:

| Component          | File                                 | How to get                                    |
|--------------------|--------------------------------------|-----------------------------------------------|
| OpenSBI firmware   | `tests/opensbi-bin/fw_jump.elf`      | Build from source (see above)                 |
| Device tree blob   | `tests/device-tree-bin/rvsim.dtb`    | Compiled from `rvsim.dts` (see above)         |
| Linux kernel Image | `tests/linux-bin/Image`              | Build from source (see above)                 |
| initramfs (cpio)   | `tests/initramfs-bin/initramfs.cpio` | Build from source (see below)                 |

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

### Read-only virtio-blk storage smoke test

Build a separate storage-test kernel on Linux (or in a Linux container on
macOS), without replacing the boot-smoke kernel:

```bash
make -j"$(nproc)" linux-storage-build
```

This writes `tests/linux-bin/storage/Image` and
`tests/device-tree-bin/storage.dtb`. Copy these and `fw_jump.elf` back to the
simulator host if using a separate builder. On the host:

```bash
make storage-disk
make storage-smoke
# Or use a directory containing Image, storage.dtb, and fw_jump.elf:
make storage-smoke STORAGE_SMOKE_ARTIFACTS=/path/to/storage-artifacts
```

The fixture is a 16 KiB raw image at `tests/linux-bin/storage/disk.raw`;
`storage-disk` refuses to overwrite an existing image. The storage `/init`
mounts devtmpfs, reads and checks all 4096 bytes from `/dev/vda` against a
sector-dependent pattern, and verifies the device's read-only status with
`BLKROGET`. Only then does it print `RVSIM_STORAGE_OK`. The test reports steps and
wall time and saves `target/storage-smoke.log` on success or failure. Override
`STORAGE_DISK`, `STORAGE_SMOKE_TIMEOUT` (default 120 seconds), and
`STORAGE_SMOKE_LOG` as needed. A custom disk must contain the same pattern to
pass this fixture. `RVSIM_STORAGE_FAIL stage=N` fails immediately: stages 1–5
identify devtmpfs mount, device open, read, byte comparison, and read-only
status checks respectively.

For interactive guests with a virtio-enabled kernel and the storage DTB,
attach any nonempty, 512-byte-aligned raw image with `--disk /path/to/disk.raw`.
The simulator opens the backing file read-only, advertises `VIRTIO_BLK_F_RO`,
and rejects block writes. The device uses modern virtio-MMIO at `0x10001000`,
PLIC source 1, and one split queue; indirect descriptors and event-index
features are not advertised. The existing `linux-smoke` target, kernel
fixture, and device tree remain separate and unchanged.

### Debug environment variables

| Variable             | Effect                                                            |
|----------------------|-------------------------------------------------------------------|
| `RVSIM_TRACE=1`      | Print PC, privilege mode, and key CSRs every cycle (very verbose) |
| `RVSIM_UART_TRACE=1` | Log every UART register read/write                                |
| `RVSIM_SBI_LOG=1`    | Log SBI ecalls from S-mode to M-mode                              |
