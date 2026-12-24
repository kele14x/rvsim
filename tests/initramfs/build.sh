#!/bin/bash

set -euo pipefail

CROSS_COMPILE="${CROSS_COMPILE:-riscv32-unknown-linux-gnu-}"
HOSTCC="${HOSTCC:-cc}"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
BUSYBOX_SRC="$REPO_ROOT/tests/busybox"
BUILD_DIR="$SCRIPT_DIR/_build"
OUTPUT_DIR="$REPO_ROOT/tests/initramfs-bin"
LINUX_DIR="$REPO_ROOT/tests/linux"
MODE="${1:-initramfs}"
case "$MODE" in
    initramfs) sources=(tests/busybox tests/linux) ;;
    rootfs)
        OUTPUT_DIR="${BUSYBOX_ROOTFS_DIR:-$REPO_ROOT/tests/linux-bin/busybox}"
        BUILD_DIR="$OUTPUT_DIR/build"
        sources=(tests/busybox)
        ;;
    *) printf 'Unknown BusyBox build mode: %s\n' "$MODE" >&2; exit 1 ;;
esac

if [ "$(uname -s)" != Linux ]; then
    printf '%s\n' 'busybox-build needs a Linux host; use a Linux container or VM.' >&2
    exit 1
fi
if ! command -v "${CROSS_COMPILE}gcc" >/dev/null; then
    printf 'Missing %sgcc; install the official RV32 GNU Linux/glibc toolchain.\n' "$CROSS_COMPILE" >&2
    exit 1
fi

for source in "${sources[@]}"; do
    if [ ! -f "$REPO_ROOT/$source/Makefile" ]; then
        git -C "$REPO_ROOT" submodule update --init --depth 1 -- "$source"
    fi
    actual="$(git -C "$REPO_ROOT/$source" rev-parse HEAD)"
    expected="$(git -C "$REPO_ROOT" rev-parse ":$source")"
    if [ "$actual" != "$expected" ]; then
        printf '%s must be at the pinned revision (git submodule update -- %s).\n' "$source" "$source" >&2
        exit 1
    fi
done

mkdir -p "$BUILD_DIR" "$OUTPUT_DIR"
make_args=(-C "$BUSYBOX_SRC" O="$BUILD_DIR" ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE"
    EXTRA_CFLAGS="-march=rv32gc -mabi=ilp32d" EXTRA_LDFLAGS="-march=rv32gc -mabi=ilp32d")
make "${make_args[@]}" defconfig
sed -i \
    -e 's/^# CONFIG_STATIC is not set$/CONFIG_STATIC=y/' \
    -e 's/^# CONFIG_FEATURE_PREFER_APPLETS is not set$/CONFIG_FEATURE_PREFER_APPLETS=y/' \
    -e 's/^# CONFIG_FEATURE_SH_STANDALONE is not set$/CONFIG_FEATURE_SH_STANDALONE=y/' \
    -e 's/^CONFIG_SHA1_HWACCEL=y$/# CONFIG_SHA1_HWACCEL is not set/' \
    -e 's/^CONFIG_SHA256_HWACCEL=y$/# CONFIG_SHA256_HWACCEL is not set/' \
    -e 's/^CONFIG_TC=y$/# CONFIG_TC is not set/' \
    -e 's/^CONFIG_IFCONFIG=y$/# CONFIG_IFCONFIG is not set/' \
    -e 's/^CONFIG_ROUTE=y$/# CONFIG_ROUTE is not set/' \
    -e 's/^CONFIG_IP=y$/# CONFIG_IP is not set/' \
    -e 's/^CONFIG_PING=y$/# CONFIG_PING is not set/' \
    -e 's/^CONFIG_WGET=y$/# CONFIG_WGET is not set/' \
    -e 's/^CONFIG_NETSTAT=y$/# CONFIG_NETSTAT is not set/' \
    -e 's/^CONFIG_FEATURE_IPV6=y$/# CONFIG_FEATURE_IPV6 is not set/' \
    -e 's/^CONFIG_FEATURE_IFUPDOWN_IP=y$/# CONFIG_FEATURE_IFUPDOWN_IP is not set/' \
    -e 's/^CONFIG_MODPROBE=y$/# CONFIG_MODPROBE is not set/' \
    -e 's/^CONFIG_RMMOD=y$/# CONFIG_RMMOD is not set/' \
    -e 's/^CONFIG_INSMOD=y$/# CONFIG_INSMOD is not set/' \
    -e 's/^CONFIG_LSMOD=y$/# CONFIG_LSMOD is not set/' \
    -e 's/^CONFIG_MODINFO=y$/# CONFIG_MODINFO is not set/' \
    -e 's/^CONFIG_DEPMOD=y$/# CONFIG_DEPMOD is not set/' \
    -e 's/^CONFIG_FEATURE_2_4_MODULES=y$/# CONFIG_FEATURE_2_4_MODULES is not set/' \
    "$BUILD_DIR/.config"
if [ "$MODE" = initramfs ]; then
    sed -i \
        -e 's/^CONFIG_INIT=y$/# CONFIG_INIT is not set/' \
        -e 's/^CONFIG_LINUXRC=y$/# CONFIG_LINUXRC is not set/' \
        -e 's/^CONFIG_FEATURE_USE_INITTAB=y$/# CONFIG_FEATURE_USE_INITTAB is not set/' \
        "$BUILD_DIR/.config"
fi
make "${make_args[@]}" oldconfig < <(yes '')
make "${make_args[@]}" -j"$(nproc)"
"${CROSS_COMPILE}readelf" -h "$BUILD_DIR/busybox"

if [ "$MODE" = rootfs ]; then
    cp "$BUILD_DIR/busybox" "$OUTPUT_DIR/busybox"
    printf 'Built %s\n' "$OUTPUT_DIR/busybox"
    exit 0
fi

"$HOSTCC" -O2 -o "$BUILD_DIR/gen_init_cpio" "$LINUX_DIR/usr/gen_init_cpio.c"
sed \
    -e "s@^file /bin/busybox .*@file /bin/busybox $BUILD_DIR/busybox 0755 0 0@" \
    -e "s@^file /init .*@file /init $SCRIPT_DIR/init.sh 0755 0 0@" \
    "$SCRIPT_DIR/initramfs_list.txt" > "$BUILD_DIR/initramfs.list"
"$BUILD_DIR/gen_init_cpio" "$BUILD_DIR/initramfs.list" > "$OUTPUT_DIR/initramfs.cpio"
printf 'Built %s\n' "$OUTPUT_DIR/initramfs.cpio"
printf '%s\n' 'Next: make linux-build LINUX_INITRAMFS=tests/initramfs-bin/initramfs.cpio && make linux'
