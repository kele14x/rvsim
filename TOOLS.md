# Tools quick reference

Run commands from the repository root. **Docker builds the RV32 guest artifacts;
Rust/Cargo builds and runs the simulator on your host.** Docker is not required
when running prebuilt guests or developing/testing the Rust crates.

## Host requirements

| Tool | Required for |
| --- | --- |
| Rust (`rustc`) and Cargo | Simulator builds, execution and unit tests. No Rust version is explicitly pinned. |
| Native C linker/build tools | Linking the host simulator: Command Line Tools on macOS, `build-essential` on Debian/Ubuntu, or the tools matching your Rust target on Windows. |
| `rustfmt` and Clippy | Formatting and linting during development. |
| Git | Checkout, guest source submodules and source management. |
| Bash and Make | Documented setup commands and Makefile workflows. |
| Python 3 | Linux, network, storage, rootfs and persistence smoke-test harnesses. |
| Docker with Buildx | Containerized guest builds; Docker Desktop or OrbStack on macOS, Docker Desktop with WSL 2 on Windows. |
| RISC-V-capable GDB | Optional remote debugging, for example `gdb-multiarch`. |

The container platform is always **`linux/amd64`**. Intel/AMD hosts run it
natively; Apple Silicon and other ARM64 hosts need x86-64 emulation. The compiler
still produces **RV32GC / ilp32d** guest binaries, not AMD64 binaries.

On Windows, use WSL Bash for the documented commands. Linux kernel and BusyBox
builds need a Linux environment and a case-sensitive filesystem. On macOS or
Windows, use the Docker named-volume checkout described in
[README.md](README.md#build-guests-on-a-linux-filesystem), not a case-insensitive
bind mount. Host edits do not automatically sync into that checkout.

## Docker image

Defined by [Dockerfile](Dockerfile):

| Input | Selection |
| --- | --- |
| Base image | Current `ubuntu:24.04`, without a digest pin; build with `--pull`. |
| System packages | Ubuntu's default live APT repositories. No Alpine or snapshot repository. |
| RISC-V toolchain | Prebuilt x86-64 GNU Linux/glibc release `2026.12.24` (GCC `16.1.0`). |
| Download | `riscv32-glibc-ubuntu-24.04-gcc.tar.xz` from upstream's release. |
| SHA-256 | `52eca0edb858be40ddc4ef7f68c74f59225637317b5685614f092163c1dce808` |
| Installation | `/opt/riscv`, with `/opt/riscv/bin` on `PATH`. |
| Cross prefix | `riscv32-unknown-linux-gnu-` (`CROSS_COMPILE`). |

Ubuntu and its packages can change between builds; the toolchain release and
checksum remain fixed. The image verifies the checksum, compiler target, GDB
and a static RV32 glibc compile/link. It never builds the toolchain from source.

### Tools provided inside Docker

| Tools | Purpose |
| --- | --- |
| RISC-V GCC/G++, GNU binutils | Compile, assemble, link and inspect guest binaries. |
| RISC-V GDB | Debugging tool supplied with the cross toolchain. |
| RV32 glibc sysroot, headers, static libc and libgcc | Linux userspace and BusyBox; the same compiler also builds freestanding firmware/tests. |
| Native GCC/G++, Make, Autotools and build libraries | Host-side helpers and guest source builds. |
| `dtc` (`device-tree-compiler`) | Compile device trees. |
| Python 3, `mke2fs`, `debugfs` (`e2fsprogs`) | Generate ext4 disk/rootfs fixtures. |
| Git, curl, CA certificates, archive utilities | Fetch and unpack sources/toolchain securely. |

**Rust/Cargo is not included.** LLVM and a separate bare-metal Newlib compiler
are not required. Running prebuilt disk guests does not require host e2fsprogs.

### Explicit APT packages

APT also installs the dependencies of these packages:

```text
autoconf automake autotools-dev bc bison build-essential ca-certificates
cpio curl device-tree-compiler e2fsprogs file flex gawk git gperf
libelf-dev libexpat1-dev libgmp-dev libmpc-dev libmpfr-dev libncurses-dev
libpython3-dev libreadline-dev libssl-dev libtool libzstd-dev
patchutils pkg-config python3 python3-tomli texinfo xz-utils zlib1g-dev
```

Initial preparation downloads the Ubuntu image, APT packages and pinned
compiler archive. Guest builds fetch source submodules as needed (riscv-tests,
OpenSBI, Linux and BusyBox), using revisions recorded by the repository, not
latest branches. Cargo separately downloads Rust dependencies pinned in
[Cargo.lock](Cargo.lock).

## Development and unit tests on the host

If using rustup, install the development components with
`rustup component add rustfmt clippy`.

```bash
cargo build
cargo fmt -- --check
cargo clippy -- -D warnings
cargo test
cargo build --release
make help
```

Use `cargo fmt` to apply formatting. Unit tests do not need Docker, a RISC-V
compiler, Linux kernel sources or guest images.

## Build the Docker image

```bash
PLATFORM=linux/amd64
IMAGE=rvsim-toolchain:2026.12.24-amd64
docker buildx build --pull --load --platform "$PLATFORM" --tag "$IMAGE" - < Dockerfile
```

`--pull` refreshes the Ubuntu image. Add `--no-cache` to refresh live APT
packages even if their installation layer is cached. Allow space for the
compiler, sources and build outputs; ARM64 emulation can slow guest builds.

## Build guest artifacts inside Docker

First prepare the `rvsim-work` named-volume checkout using the
[README instructions](README.md#build-guests-on-a-linux-filesystem).
Then, with `PLATFORM` and `IMAGE` set as above:

```bash
docker run --rm --platform "$PLATFORM" \
  --mount type=volume,src=rvsim-work,dst=/work \
  "$IMAGE" bash -euc '
    make -j"$(nproc)" riscv-tests-build opensbi-build device-tree linux-build
  '
```

Other build-only targets can replace the Make targets in that command:

| Target(s) | Output/purpose |
| --- | --- |
| `busybox-build` | Static BusyBox initramfs. |
| `linux-net-build` | Separate virtio-net kernel and DTB. |
| `linux-storage-build storage-disk` | Storage-test kernel, DTB and ext4 fixture. |
| `linux-rootfs-build rootfs-disk` | Disk-root kernel, DTB and minimal root filesystem. |
| `linux-rootfs-build busybox-rootfs-disk` | Disk-root kernel, DTB and BusyBox shell filesystem. |

Disk-generation targets refuse to overwrite existing images. Use build-only
targets in Docker: `make riscv-tests` also builds/runs the host simulator, so it
requires native Rust and cross-build tools and is not an image-only workflow.

Export the basic Linux boot artifacts to your host:

```bash
BUILDER=$(docker create --platform "$PLATFORM" \
  --mount type=volume,src=rvsim-work,dst=/work "$IMAGE")
mkdir -p tests/opensbi-bin tests/device-tree-bin tests/linux-bin
docker cp "$BUILDER:/work/rvsim/tests/opensbi-bin/." tests/opensbi-bin/
docker cp "$BUILDER:/work/rvsim/tests/device-tree-bin/." tests/device-tree-bin/
docker cp "$BUILDER:/work/rvsim/tests/linux-bin/Image" tests/linux-bin/Image
docker rm "$BUILDER"
```

Export additional kernel/disk fixtures from their corresponding directories
before running their tests. Removing this temporary container preserves the
volume; deleting the volume would delete the builder checkout and outputs.

## Run and integration-test on the host

With exported OpenSBI, DTB and kernel artifacts:

```bash
cargo run --release -- tests/opensbi-bin/fw_jump.elf \
  --dtb tests/device-tree-bin/rvsim.dtb --kernel tests/linux-bin/Image
make linux-smoke
```

| Host command | Required prebuilt artifacts |
| --- | --- |
| `make linux-smoke` | OpenSBI, boot-smoke kernel and `rvsim.dtb`. |
| `make net-smoke` | OpenSBI, network kernel and `net.dtb`; run `cargo fetch --locked` first because this target uses offline Cargo. |
| `make storage-smoke` | OpenSBI, storage kernel/DTB and ext4 fixture. |
| `make rootfs-smoke` | OpenSBI, disk-root kernel/DTB and minimal rootfs image. |
| `make busybox-rootfs` | OpenSBI, disk-root kernel/DTB and BusyBox rootfs image; interactive shell. |
| `make disk-persistence-smoke` | Same BusyBox artifacts; tests a disposable writable disk copy across two boots. |

Smoke tests require Python 3 and host Rust tools, not a host RISC-V compiler.
They save logs under `target/`; see [README.md](README.md#linux-boot-smoke-test)
for artifact-directory overrides and timeouts. The network test uses an
in-process ARP/ICMP peer and needs neither root privileges nor external networking.

For debugging, start `cargo run -- program.elf --gdb 1234`, then connect a
RISC-V-capable GDB to `127.0.0.1:1234`. The listener is loopback-only.

For native Linux guest builds without Docker, see
[Native Linux tools](README.md#native-linux-tools); install the guest dependencies
and compatible RV32 toolchain on that host instead.
