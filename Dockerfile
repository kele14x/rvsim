FROM alpine:3.23.0@sha256:51183f2cfa6320055da30872f211093f9ff1d3cf06f39a0bdb212314c5dc7375 AS certificates

FROM ubuntu:24.04@sha256:541f4bc68ba6724c7bbf055e3f8e9fd1be134f690a5521a22e7904249ed82f09 AS tools

# Ubuntu's minimal base lacks CA roots needed by the snapshot service.
COPY --from=certificates /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
ARG UBUNTU_SNAPSHOT=20261224T000000Z
RUN printf 'Types: deb\nURIs: https://snapshot.ubuntu.com/ubuntu/%s/\nSuites: noble noble-updates noble-security\nComponents: main universe\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n' "$UBUNTU_SNAPSHOT" > /etc/apt/sources.list.d/ubuntu.sources \
    && apt-get update --error-on=any \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        autoconf automake autotools-dev bc bison build-essential ca-certificates \
        cpio curl device-tree-compiler e2fsprogs file flex gawk git gperf \
        libelf-dev libexpat1-dev libgmp-dev libmpc-dev libmpfr-dev libncurses-dev \
        libpython3-dev libreadline-dev libssl-dev libtool libzstd-dev \
        patchutils pkg-config python3 python3-tomli texinfo xz-utils zlib1g-dev \
    && rm -rf /var/lib/apt/lists/*

FROM tools AS toolchain

ARG TARGETARCH
ARG TOOLCHAIN_RELEASE=2026.12.24
ARG TOOLCHAIN_SHA256=52eca0edb858be40ddc4ef7f68c74f59225637317b5685614f092163c1dce808
ARG TOOLCHAIN_REVISION=a25d14f4d45301e2878a49541cdfa573ea99de3d
ARG TOOLCHAIN_JOBS=4

RUN set -eu; \
    case "$TARGETARCH" in \
        amd64) \
            mkdir -p /tmp/toolchain-download /opt/riscv; \
            curl --fail --location --retry 3 \
                "https://github.com/riscv-collab/riscv-gnu-toolchain/releases/download/${TOOLCHAIN_RELEASE}/riscv32-glibc-ubuntu-24.04-gcc.tar.xz" \
                --output /tmp/toolchain-download/toolchain.tar.xz; \
            printf '%s  %s\n' "$TOOLCHAIN_SHA256" /tmp/toolchain-download/toolchain.tar.xz | sha256sum --check -; \
            tar -xJf /tmp/toolchain-download/toolchain.tar.xz -C /opt/riscv --strip-components=1; \
            ;; \
        arm64) \
            mkdir -p /tmp/toolchain-source; \
            git -C /tmp/toolchain-source init; \
            git -C /tmp/toolchain-source remote add origin https://github.com/riscv-collab/riscv-gnu-toolchain.git; \
            git -C /tmp/toolchain-source fetch --depth 1 origin "$TOOLCHAIN_REVISION"; \
            git -C /tmp/toolchain-source checkout --detach FETCH_HEAD; \
            test "$(git -C /tmp/toolchain-source rev-parse HEAD)" = "$TOOLCHAIN_REVISION"; \
            mkdir -p /tmp/toolchain-build; \
            cd /tmp/toolchain-build; \
            /tmp/toolchain-source/configure --prefix=/opt/riscv \
                --with-arch=rv32gc --with-abi=ilp32d --with-languages=c,c++; \
            make -j"$TOOLCHAIN_JOBS" linux; \
            ;; \
        *) printf 'Unsupported toolchain host architecture: %s\n' "$TARGETARCH" >&2; exit 1 ;; \
    esac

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
