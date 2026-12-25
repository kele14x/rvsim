# RVSIM

A **R**ISC-**V** **sim**ulator (RV32GC + Sv32 MMU) in Rust that boots Linux.

## Toolchain

All guest builds use one GNU RISC-V Linux/glibc toolchain from the
[official upstream](https://github.com/riscv-collab/riscv-gnu-toolchain):
GCC, GNU binutils, and the RV32 libc/sysroot. LLVM and a separate bare-metal
Newlib compiler are not required. Rust/Cargo builds the simulator for the host.

The Linux/glibc build supplies static libc, headers and libgcc for BusyBox;
it also builds freestanding firmware and ISA tests with `-nostdlib`.
All recipes default to `CROSS_COMPILE=riscv32-unknown-linux-gnu-`. Override
that one variable consistently if your equivalent RV32-capable GNU Linux
compiler has another prefix. A default RV64 sysroot without RV32 libraries is
not sufficient. ISA test C code uses `ilp32d` to match this sysroot.

Choose the build environment for your host:

| Host | Recommended guest-build environment |
| --- | --- |
| Linux x86-64 or ARM64 | Docker below for a pinned environment, or [native Linux tools](#native-linux-tools) for lower overhead. |
| macOS Intel | Docker Desktop or OrbStack, using `linux/amd64`. |
| macOS Apple Silicon | Docker Desktop or OrbStack, using `linux/arm64`; `linux/amd64` also works with emulation. |
| Windows x86-64 or ARM64 | Docker Desktop in Linux-container mode with WSL 2 integration, using the matching architecture. Run the commands below in WSL Bash, not PowerShell. Native tools inside WSL are another option. |

Rust/Cargo stays on the machine running the simulator; it is not included in
this guest-builder image. macOS and Windows do not need a native RISC-V C
compiler. The examples use Bash in a macOS/Linux terminal or WSL on Windows,
and start in the repository root.

### Docker toolchain image

[Dockerfile](Dockerfile) pins:

- Ubuntu `24.04` by its multi-architecture image digest, plus Alpine `3.23.0`
  by digest solely to bootstrap CA certificates for the HTTPS package service.
- Ubuntu packages to snapshot `20261224T000000Z` for both architectures.
- GNU toolchain release `2026.12.24` (GCC `16.1.0`): x86-64 downloads
  `riscv32-glibc-ubuntu-24.04-gcc.tar.xz` and verifies SHA-256
  `52eca0edb858be40ddc4ef7f68c74f59225637317b5685614f092163c1dce808`;
  ARM64 builds source revision `a25d14f4d45301e2878a49541cdfa573ea99de3d`
  and its pinned submodules for `rv32gc` / `ilp32d`.

Both images provide GCC, binutils, GDB, the RV32 glibc sysroot, and host tools
for ISA tests, OpenSBI, Linux, BusyBox, device trees and ext4 fixtures. The image
build checks the compiler target and links a static RV32 glibc program. These
pins freeze the inputs, not a guarantee of byte-identical image output; update
the pins together to pick up security fixes. Ubuntu snapshots are retained for
at least two years, so older pins may eventually need refreshing.

#### Build for x86-64 or ARM64

Select one pair matching the **container host**, not the RV32 guest:

```bash
# Intel/AMD Linux, Intel Mac, or x86-64 Windows/WSL:
PLATFORM=linux/amd64
IMAGE=rvsim-toolchain:2026.12.24-amd64

# Alternatively, ARM64 Linux, Apple Silicon, or ARM64 Windows/WSL:
# PLATFORM=linux/arm64
# IMAGE=rvsim-toolchain:2026.12.24-arm64

docker buildx build --load --platform "$PLATFORM" --tag "$IMAGE" - < Dockerfile
```

Passing the Dockerfile on stdin avoids sending the checkout, submodules or
host build outputs as a Docker build context. ARM64 compiles the toolchain
from source because upstream only publishes x86-64 binaries; allow substantial
time, several GB of RAM and tens of GB of free Docker disk space. It defaults
to four build jobs; append `--build-arg TOOLCHAIN_JOBS=2` before `-` on a
memory-constrained machine. Building for the other architecture requires
emulation support and is slower, especially the ARM64 source build. Docker
Desktop and OrbStack normally provide emulation; on Linux, prefer a native
builder for each architecture.

#### Build guests on a Linux filesystem

Use a Docker named volume for the checkout. A macOS/Windows bind mount can be
case-insensitive and is unsuitable for Linux kernel sources, even if the output
directory lives in a volume. On Windows with WSL, keep the original checkout
under the Linux home directory, not `/mnt/c`. A normal standalone clone is
required for this copy workflow, not a Git worktree with an external `.git`.

Copy the current checkout, including uncommitted changes and Git/submodule
metadata, into a new volume once:

```bash
docker volume create rvsim-work
docker run --rm --platform "$PLATFORM" \
    --mount type=volume,src=rvsim-work,dst=/work \
    --mount "type=bind,src=$PWD,dst=/input,readonly" \
    "$IMAGE" bash -euo pipefail -c '
        test -d /input/.git
        test ! -e /work/rvsim/.git
        tar -C /input --exclude=./target --exclude=./.qoder -cf - . |
            tar -C /work/rvsim --no-same-owner -xf -
    '
```

The copy refuses to overwrite an existing volume checkout. For a different
checkout, choose a new volume name in all commands. Subsequent host edits do
not automatically sync into the volume; edit there or explicitly copy changed
files before rebuilding. Do not copy kernel sources back to a case-insensitive
host filesystem.

Build only the guest artifacts, leaving simulator execution to the host:

```bash
docker run --rm --platform "$PLATFORM" \
    --mount type=volume,src=rvsim-work,dst=/work \
    "$IMAGE" bash -euc '
        make -j"$(nproc)" riscv-tests-build opensbi-build device-tree linux-build
    '
```

For an interactive builder shell, use the same volume:

```bash
docker run --rm -it --platform "$PLATFORM" \
    --mount type=volume,src=rvsim-work,dst=/work "$IMAGE"
```

Run other build-only targets there, such as `busybox-build`,
`linux-storage-build`, `storage-disk`, `linux-rootfs-build`, or
`busybox-rootfs-disk`. Targets that run the simulator (such as `linux`,
`riscv-tests`, and smoke tests) need host Rust/Cargo and should run outside
this image.

Export artifacts with `docker cp` from a stopped container attached to the
volume; removing this temporary container does not delete the volume:

```bash
BUILDER=$(docker create --platform "$PLATFORM" \
    --mount type=volume,src=rvsim-work,dst=/work "$IMAGE")
mkdir -p tests/riscv-tests-bin tests/opensbi-bin tests/device-tree-bin tests/linux-bin
docker cp "$BUILDER:/work/rvsim/tests/riscv-tests-bin/." tests/riscv-tests-bin/
docker cp "$BUILDER:/work/rvsim/tests/opensbi-bin/." tests/opensbi-bin/
docker cp "$BUILDER:/work/rvsim/tests/device-tree-bin/." tests/device-tree-bin/
docker cp "$BUILDER:/work/rvsim/tests/linux-bin/Image" tests/linux-bin/Image
docker rm "$BUILDER"
cargo run --release -- tests/opensbi-bin/fw_jump.elf \
    --dtb tests/device-tree-bin/rvsim.dtb --kernel tests/linux-bin/Image
```

Export additional artifacts from their corresponding output directories as
needed. The volume persists across container runs; deleting it also deletes
the builder checkout and all guest outputs. On Windows, the example runs the
Linux-host simulator in WSL; to run the native Windows simulator, copy the
artifacts into the Windows checkout and run the same Cargo command there.

### Native Linux tools

On Linux, Docker is optional. Native tools avoid container overhead and let you
build and run in the same checkout. Use a case-sensitive filesystem and avoid
spaces in checkout paths. On Debian / Ubuntu, install guest-build dependencies:

```bash
sudo apt update
sudo apt install build-essential ca-certificates git python3 flex bison bc gawk \
    libssl-dev libelf-dev device-tree-compiler cpio xz-utils pkg-config file e2fsprogs
```

For x86-64 Linux, use upstream release `2026.12.24`'s
`riscv32-glibc-ubuntu-24.04-gcc.tar.xz`, not the `elf` or `llvm` archive.
These Ubuntu 24.04 binaries require compatible host libraries; on other Linux
distributions, use Docker or build from source. Verify the SHA-256 above before
extracting into an empty directory, then add the extracted `riscv/bin` to `PATH`:

```bash
export PATH="/opt/riscv/bin:$PATH"
export CROSS_COMPILE=riscv32-unknown-linux-gnu-
"${CROSS_COMPILE}gcc" --version
"${CROSS_COMPILE}gcc" -print-sysroot
```

For ARM64 Linux, or to build on another compatible Linux distribution, install
the toolchain prerequisites from the upstream README (the Dockerfile lists
those used on Ubuntu), then build the same pinned source revision:

```bash
git clone https://github.com/riscv-collab/riscv-gnu-toolchain.git
cd riscv-gnu-toolchain
git checkout --detach a25d14f4d45301e2878a49541cdfa573ea99de3d
./configure --prefix="$HOME/opt/riscv" --with-arch=rv32gc --with-abi=ilp32d \
    --with-languages=c,c++
make -j4 linux
export PATH="$HOME/opt/riscv/bin:$PATH"
export CROSS_COMPILE=riscv32-unknown-linux-gnu-
```

Submodules are fetched at the revisions pinned by that commit on demand; do
not use `git submodule update --remote`. Adjust build parallelism for available
memory. Install Rust/Cargo separately to build and run the simulator.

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

The directory must contain `fw_jump.elf`, `rvsim.dtb`, and `Image`. Python 3 is
required. The shared `tests/initramfs/smoke.py` harness launches the ordinary
simulator, checks complete UART marker lines on stdout, enforces a host wall-clock
deadline, and terminates the simulator process group on every outcome. Smoke
markers and deadlines are test-harness concerns, not simulator CLI options.
The test reports host wall time at the marker and saves serial output and simulator
diagnostics to `target/linux-smoke.log` on pass or failure. Override the
120-second timeout with `LINUX_SMOKE_TIMEOUT` (in seconds) and the log path with
`LINUX_SMOKE_LOG`.

### Isolated virtio-net smoke test

On Linux, build the network-test kernel and DTB with the GNU guest toolchain:

```bash
make -j"$(nproc)" linux-net-build
```

With OpenSBI and these artifacts built, run `make net-smoke`. For prebuilt
artifacts from another machine, put `fw_jump.elf`, `net.dtb`, and `Image` in one
folder and run `make net-smoke NET_SMOKE_ARTIFACTS=/path/to/artifacts`. The test
uses Python 3 and Cargo's offline mode (Rust dependencies must already be
cached); it needs neither host root privileges nor external network access.
Override `NET_SMOKE_TIMEOUT` (120 seconds by default) or `NET_SMOKE_LOG`
(`target/net-smoke.log`).

The guest configures `eth0` as `192.0.2.2/24`, verifies a ping reply from
`192.0.2.1` and its ARP entry, then prints `RVSIM_NET_OK` over serial. To use the
same device with your own kernel and DTB, pass `--net`; the device uses modern
virtio-MMIO at `0x10002000` on PLIC IRQ 2. The peer only answers ARP and IPv4
ICMP echo requests in process. It opens no host sockets and does not provide
DHCP, routing, or access to the host or internet.

### Read-only virtio-blk storage smoke test

Build a separate storage-test kernel on Linux (or in a Linux container on
macOS), without replacing the boot-smoke kernel:

```bash
make -j"$(nproc)" linux-storage-build
```

This writes `tests/linux-bin/storage/Image` with ext4 and virtio-blk built in,
and `tests/device-tree-bin/storage.dtb`. On the Linux image builder:

```bash
sudo apt install e2fsprogs
make storage-disk
```

The fixture is a 16 MiB raw ext4 filesystem at
`tests/linux-bin/storage/ext4.raw`, containing `hello.txt` with exactly
`Hello from /dev/vda!` followed by a newline. It has no partition table: Linux
mounts the whole `/dev/vda` device. The builder fixes the filesystem UUID, hash
seed, timestamps, and ownership; repeated builds in the same e2fsprogs
environment produce identical images. `storage-disk` refuses to overwrite an existing image,
and the older patterned `disk.raw` is left untouched. Override `MKE2FS` and
`DEBUGFS` to select the e2fsprogs executables.

If using a separate builder, copy `Image`, `storage.dtb`, `fw_jump.elf`, and
`ext4.raw` back to the simulator host. Running prebuilt artifacts needs Python 3,
but not e2fsprogs:

```bash
make storage-smoke
# Or use a directory containing Image, storage.dtb, and fw_jump.elf:
make storage-smoke STORAGE_SMOKE_ARTIFACTS=/path/to/storage-artifacts \
    STORAGE_DISK=/path/to/storage-artifacts/ext4.raw
```

The single storage `/init` in `tests/initramfs/storage-init.S` mounts devtmpfs,
checks `BLKROGET`, mounts `/dev/vda` read-only at `/mnt`, and reads
`/mnt/hello.txt` to EOF. It checks the exact length and contents before printing
the text and `RVSIM_STORAGE_OK`. The target also checks the backing image's
SHA-256 before and after execution, including failed runs; any change fails the
test. The harness reports wall time and saves the serial output and checksum
result to `target/storage-smoke.log` on success or failure. Override
`STORAGE_DISK`, `STORAGE_SMOKE_TIMEOUT` (default 120 seconds), and
`STORAGE_SMOKE_LOG` as needed.

`RVSIM_STORAGE_FAIL stage=N` fails immediately: stages 1–7 identify devtmpfs
mount, device open/read-only status, mount-directory creation, ext4 mount, file
open, file read/length, and byte comparison respectively. A missing `hello.txt`
fails at stage 5, wrong contents at stage 7, and a non-ext4 image at stage 4.
A longer or shorter file fails at stage 6. A short timeout fails with `TIMEOUT`
and retains the partial serial log.

For interactive guests with a virtio-enabled kernel and the storage DTB,
attach any nonempty, 512-byte-aligned raw image with
`--disk-ro /path/to/disk.raw` for read-only access, or `--disk /path/to/disk.raw`
to run against a writable temporary copy (see
[Disk attachment modes](#disk-attachment-modes)). Read-only mode opens the
backing file read-only, advertises `VIRTIO_BLK_F_RO`, and rejects block
writes. The device uses modern virtio-MMIO at `0x10001000`,
PLIC source 1, and one split queue; indirect descriptors and event-index
features are not advertised. The existing `linux-smoke` target, kernel
fixture, and device tree remain separate and unchanged.

### Disk-root Linux smoke test

This uses a separate kernel with `CONFIG_BLK_DEV_INITRD` disabled, so no
embedded `/init` takes precedence over the disk. On the Linux guest builder:

```bash
make -j"$(nproc)" linux-rootfs-build
make rootfs-disk
```

Outputs are `tests/linux-bin/rootfs/Image`, `tests/device-tree-bin/rootfs.dtb`,
`tests/linux-bin/rootfs/init`, and `tests/linux-bin/rootfs/rootfs.raw`.
The 16 MiB ext4 image contains the statically linked RV32 executable at
`/sbin/init`, `hello.txt`, and `/dev`, `/proc`, and `/sys` directories; it is not
an interactive shell. The builder requires the GNU toolchain and e2fsprogs and refuses to
overwrite an existing image. Repeated builds in the same environment produce
identical images when the init executable is unchanged.

The dedicated DTB specifies `root=/dev/vda rootfstype=ext4 ro rootwait
init=/sbin/init`. Linux mounts the entire device as its root filesystem and
mounts devtmpfs at `/dev` before starting PID 1. The disk `/sbin/init` verifies
PID 1, ext4 and read-only status of `/`, `BLKROGET` on `/dev/vda`, and the exact
contents of `/hello.txt`, then prints `RVSIM_ROOTFS_OK`.

On the simulator host, run:

```bash
make rootfs-smoke
# Or copy Image, rootfs.dtb, fw_jump.elf, and rootfs.raw to one directory:
make rootfs-smoke ROOTFS_SMOKE_ARTIFACTS=/path/to/rootfs-artifacts \
    ROOTFS_DISK=/path/to/rootfs-artifacts/rootfs.raw
```

Running prebuilt artifacts requires neither the GNU toolchain nor e2fsprogs. The test uses
its own success/failure markers, checks unchanged backing-image SHA-256 even
on failure, and saves `target/rootfs-smoke.log`. Override `ROOTFS_DISK`,
`ROOTFS_SMOKE_TIMEOUT` (default 120 seconds), or `ROOTFS_SMOKE_LOG` as needed.
`RVSIM_ROOTFS_FAIL stage=N` identifies PID, root filesystem, block-device
read-only status, file open, read/length, and contents checks at stages 1–6.
A missing or non-executable `/sbin/init`, or an invalid filesystem, cannot
reach the marker and fails by timeout; the kernel diagnostics remain in the
log. The existing boot and storage smoke fixtures remain separate.

### BusyBox disk-root interactive shell

Reuse the disk-root kernel and DTB with a separate BusyBox image. On the Linux
builder with the GNU toolchain and e2fsprogs installed:

```bash
make -j"$(nproc)" linux-rootfs-build
make busybox-rootfs-disk
```

The second target builds static RV32 BusyBox with init enabled and creates
`tests/linux-bin/busybox/busybox.raw`, without replacing any smoke-test image.
BusyBox runs as `/sbin/init`, mounts `/proc`, `/sys`, and writable tmpfs at
`/tmp` and `/run`, then starts a login shell on `/dev/ttyS0`. Exiting the shell
respawns it. The ext4 root and virtio disk stay read-only.

On the simulator host:

```bash
make busybox-rootfs
# Or use a directory containing GNU-built Image, rootfs.dtb, and fw_jump.elf:
make busybox-rootfs BUSYBOX_ROOTFS_ARTIFACTS=/path/to/busybox-artifacts \
    BUSYBOX_ROOTFS_DISK=/path/to/busybox-artifacts/busybox.raw
```

At the `rvsim#` prompt, try `ls /`, `cat /hello.txt`, and
`echo hello >/tmp/note`. Writing to `/` is rejected; Ctrl-C stops the simulator
and restores the host terminal. Prebuilt images need no guest build tools.
Override `BUSYBOX_ROOTFS_DIR`, `BUSYBOX_ROOTFS_BINARY`, or
`BUSYBOX_ROOTFS_DISK` to select separate build outputs; image creation refuses
to overwrite an existing file. The existing smoke-test targets are unchanged.

### Disk attachment modes

Three options attach one nonempty, 512-byte-aligned raw virtio-blk disk image.
They cannot be combined, and none creates or truncates an image:

- `--disk <path>` — writable but ephemeral. The simulator copies the image to
  a uniquely named file in the system temporary directory, prints
  `Disk copy: <path>` on stderr, and runs the guest against that copy. The
  host image is only read. The copy can be inspected while the guest runs; it
  is deleted when the simulator exits normally or on SIGINT/SIGTERM. A crash
  or SIGKILL leaves the copy behind for debugging; remove it manually.
- `--disk-ro <path>` — read-only. Opens the host image directly without
  copying, advertises `VIRTIO_BLK_F_RO`, and rejects block writes. Smoke tests
  and the read-only BusyBox shell use this mode.
- `--disk-rw <path>` — writable and persistent. Writes go directly to the host
  file, so use a **disposable copy**, never your original image.

Both writable modes (`--disk` and `--disk-rw`) advertise virtio-blk flush
support instead of the read-only feature; writes stay within the image
capacity, and negotiated flush requests synchronize the backing file (the
temporary copy or the host file). If the guest does not negotiate flush support,
each successful write synchronizes the backing file before completion; a sync
failure returns IOERR. QueueNotify still completes DMA synchronously before
the CPU continues.

The storage and rootfs smoke harness always attaches images with `--disk-ro`
and checks their SHA-256 after the simulator has stopped, even on failure.

### Optional writable disk and reboot persistence

The separate persistence test reuses the GNU BusyBox disk-root artifacts:

```bash
make disk-persistence-smoke
# Or select prebuilt GNU artifacts and the base image:
make disk-persistence-smoke BUSYBOX_ROOTFS_ARTIFACTS=/path/to/busybox-artifacts \
    BUSYBOX_ROOTFS_DISK=/path/to/busybox-artifacts/busybox.raw
```

The harness makes a private temporary disk copy, boots it with `--disk-rw`,
verifies `BLKROGET=0`, remounts `/` writable, writes known bytes, runs `sync`,
and remounts `/` read-only. It then starts a **fresh simulator process** on the
same copy with `--disk-ro`, checking the persisted bytes with
`/bin/busybox sha256sum` against a host-computed checksum that includes the
payload's newline. The GNU BusyBox fixture enables `CONFIG_SHA256SUM=y`.
It also checks `BLKROGET=1` and disappearance of a tmpfs file. This is a cold
reboot test, not a guest reset-controller implementation. The rootfs DTB and
synchronous DMA implementation remain unchanged.

The copy is deleted on success, failure, or timeout. Both the original image
hash and the second-boot copy hash are checked, and serial logs remain at
`target/disk-persistence.log` on every test outcome. Log paths that alias input
artifacts, including hard links, are rejected before truncation.

Cleanup signals only the simulator's owned process group, including wrapper
descendants that remain in that group. Graceful shutdown, forced termination,
and serial draining are bounded; unrelated processes are not signaled.
Descendants that deliberately detach into another session or process group are
outside this cleanup boundary. Forced termination fails an otherwise successful
run without replacing an existing test failure or timeout.

Override `DISK_PERSISTENCE_TIMEOUT` (120 seconds **per boot**),
`DISK_PERSISTENCE_LOG`, or `DISK_PERSISTENCE_SIMULATOR` as needed. Success markers
are rejected after the per-boot deadline, even if already buffered. Prebuilt
guests need only Python 3 and the native Rust build tools; the original read-only
BusyBox launch and existing Linux, storage, and rootfs smoke targets are
unchanged.

### GDB remote debugging

Start the simulator paused at the ELF entry point:

```bash
cargo run -- program.elf --gdb 1234
```

In a separate terminal, use a RISC-V-capable GDB (for example `gdb-multiarch`):

```text
gdb-multiarch program.elf
(gdb) target remote 127.0.0.1:1234
(gdb) info registers
(gdb) x/8i $pc
(gdb) stepi
(gdb) break *0x80000010
(gdb) continue
```

`--gdb` accepts one decimal TCP port from 0 to 65535. Port 0 selects a free
port, reported on stderr as `GDB listening on 127.0.0.1:<port>`. The listener
binds **only to loopback** and accepts one connection; do not expose it through
an untrusted port forward, because the debugger can change guest state.
Without `--gdb`, execution is unchanged. The automated smoke harness runs the
simulator without GDB so that guest execution starts immediately.

The single-hart, all-stop target supports integer registers, PC, all 32 FP64
registers and FCSR, RAM reads and writes (including binary writes), single-step
and continue, and software/hardware execution breakpoints. Breakpoints are
logical PC checks: they never patch guest code and accept 2- or 4-byte lengths.
A single-step crosses a logical breakpoint. Guest `EBREAK`/`C.EBREAK` instead
stops at that instruction without delivering a guest trap; change PC to skip
it before resuming. GDB's Ctrl-C stops the guest without ending the simulator.

Debug memory uses physical addresses in M-mode or Bare mode, and the current
Sv32 mappings in S/U mode. It ignores guest access permissions, PMP and A/D
bits without modifying page-table flags. All translated addresses must refer
to RAM: MMIO access is rejected to avoid device side effects. Entire writes
are checked before any byte changes. Hex reads are limited to 2048 bytes per
request; binary writes may fill the advertised 4096-byte packet, including
the command header.

Paused time does not advance CPU/device counters or consume `--max-cycles`.
Serial output uses a bounded 64 KiB queue. If the host stops reading stdout,
guest execution waits without dropping bytes; debugger commands and host
signals remain responsive. Normal completion drains pending output for at
most one second; an output error or expired drain is a failure. Kill and host
signals do not wait for blocked serial output.

`detach` closes the connection and runs normally to `tohost` completion or the
cycle limit; `kill` ends the simulator successfully. An unexpected disconnect
is an error. Host SIGINT/SIGTERM still exits and restores terminal settings
and removes an ephemeral disk copy. `tohost` success/failure and cycle-limit
exhaustion are reported to GDB as target exit packets. Watchpoints, multiple
harts, reconnects, arbitrary CSR access and non-stop mode are not supported.
`RVSIM_TRACE` and `RVSIM_SBI_LOG` apply only to the normal execution loop.
`RVSIM_UART_TRACE` also works under GDB and writes synchronously to stderr;
keep stderr drained when enabling it.

### Debug environment variables

| Variable             | Effect                                                            |
|----------------------|-------------------------------------------------------------------|
| `RVSIM_TRACE=1`      | Print PC, privilege mode, and key CSRs every cycle (very verbose) |
| `RVSIM_UART_TRACE=1` | Log every UART register read/write                                |
| `RVSIM_SBI_LOG=1`    | Log SBI ecalls from S-mode to M-mode                              |
