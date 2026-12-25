FROM ubuntu:24.04 AS tools

ARG TARGETARCH
RUN if [ "$TARGETARCH" != amd64 ]; then \
        printf 'The prebuilt toolchain requires --platform linux/amd64.\n' >&2; exit 1; \
    fi \
    && apt-get update --error-on=any \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        autoconf automake autotools-dev bc bison build-essential ca-certificates \
        cpio curl device-tree-compiler e2fsprogs file flex gawk git gperf \
        libelf-dev libexpat1-dev libgmp-dev libmpc-dev libmpfr-dev libncurses-dev \
        libpython3-dev libreadline-dev libssl-dev libtool libzstd-dev \
        patchutils pkg-config python3 python3-tomli texinfo xz-utils zlib1g-dev \
    && rm -rf /var/lib/apt/lists/*

FROM tools AS toolchain

ARG TOOLCHAIN_RELEASE=2026.12.24
ARG TOOLCHAIN_SHA256=52eca0edb858be40ddc4ef7f68c74f59225637317b5685614f092163c1dce808

RUN set -eu; \
    mkdir -p /tmp/toolchain-download /opt/riscv; \
    curl --fail --location --retry 3 \
        "https://github.com/riscv-collab/riscv-gnu-toolchain/releases/download/${TOOLCHAIN_RELEASE}/riscv32-glibc-ubuntu-24.04-gcc.tar.xz" \
        --output /tmp/toolchain-download/toolchain.tar.xz; \
    printf '%s  %s\n' "$TOOLCHAIN_SHA256" /tmp/toolchain-download/toolchain.tar.xz | sha256sum --check -; \
    tar -xJf /tmp/toolchain-download/toolchain.tar.xz -C /opt/riscv --strip-components=1

FROM tools

COPY --from=toolchain /opt/riscv /opt/riscv
ENV PATH="/opt/riscv/bin:${PATH}" \
    CROSS_COMPILE=riscv32-unknown-linux-gnu-

RUN set -eu; \
    test "$(riscv32-unknown-linux-gnu-gcc -dumpmachine)" = riscv32-unknown-linux-gnu; \
    riscv32-unknown-linux-gnu-gcc --version; \
    riscv32-unknown-linux-gnu-gdb --version; \
    printf '#include <stdio.h>\n_Static_assert(sizeof(void *) == 4, "RV32 required");\nint main(void) { return puts("RV32 glibc") < 0; }\n' > /tmp/toolchain-smoke.c; \
    riscv32-unknown-linux-gnu-gcc -march=rv32gc -mabi=ilp32d -static \
        -Werror /tmp/toolchain-smoke.c -o /tmp/toolchain-smoke; \
    riscv32-unknown-linux-gnu-readelf -h /tmp/toolchain-smoke; \
    rm /tmp/toolchain-smoke.c /tmp/toolchain-smoke

WORKDIR /work/rvsim
CMD ["bash"]
