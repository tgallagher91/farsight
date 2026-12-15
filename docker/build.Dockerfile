# Build image: the Rust toolchain from rust-toolchain.toml, mingw-w64, wasm-bindgen, cargo-about,
# and a static libvpx (with its licence files) with generated bindings for each native target under /opt/libvpx.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates curl gcc g++ libc6-dev make perl nasm mingw-w64 clang libclang-dev \
 && rm -rf /var/lib/apt/lists/*

ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
ARG RUSTUP_VERSION=1.29.3
ARG RUSTUP_SHA256=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
COPY rust-toolchain.toml /tmp/toolchain/
RUN curl -sSfL -o /tmp/rustup-init \
      https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/x86_64-unknown-linux-gnu/rustup-init \
 && echo "${RUSTUP_SHA256}  /tmp/rustup-init" | sha256sum -c - \
 && chmod +x /tmp/rustup-init \
 && /tmp/rustup-init -y --no-modify-path --profile minimal --default-toolchain none \
 && rm /tmp/rustup-init \
 && cd /tmp/toolchain && rustup toolchain install \
 && rustup default "$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)" \
 && cargo install --locked --root /usr/local wasm-bindgen-cli --version 0.2.130 \
 && cargo install --locked --root /usr/local bindgen-cli --version 0.73.2 \
 && cargo install --locked --root /usr/local cargo-about --version 0.9.3 --features cli \
 && rm -rf /opt/cargo/registry /opt/cargo/git \
 && chmod -R a+rX /opt

ARG LIBVPX_VERSION=1.17.0
ARG LIBVPX_SHA256=1020f184046187baa2985dbde38e0691f49c44088bca7a1842b0236c6081dc0a
ARG LIBVPX_CONFIGURE="--disable-shared --enable-static --disable-vp8 --disable-vp9-decoder \
      --enable-realtime-only --disable-examples --disable-tools --disable-docs \
      --disable-unit-tests --disable-install-bins --as=nasm"
ARG BINDGEN_ARGS="--rust-target 1.85 --rust-edition 2024 --no-layout-tests --no-prepend-enum-name \
      --allowlist-function vpx_.* --allowlist-type (vpx|vp8e|vp9e)_.* --allowlist-var (VPX|VP8|VP9)_.*"
RUN curl -sSfL -o /tmp/libvpx.tar.gz \
      https://github.com/webmproject/libvpx/archive/refs/tags/v${LIBVPX_VERSION}.tar.gz \
 && echo "${LIBVPX_SHA256}  /tmp/libvpx.tar.gz" | sha256sum -c - \
 && mkdir /tmp/libvpx && tar xzf /tmp/libvpx.tar.gz -C /tmp/libvpx --strip-components=1 \
 && L=/opt/libvpx/x86_64-unknown-linux-gnu \
 && mkdir /tmp/linux && cd /tmp/linux \
 && /tmp/libvpx/configure --target=x86_64-linux-gcc --enable-pic --prefix=$L $LIBVPX_CONFIGURE \
 && make -j"$(nproc)" install \
 && bindgen $BINDGEN_ARGS -o $L/bindings.rs $L/include/vpx/vp8cx.h -- -I$L/include \
 && W=/opt/libvpx/x86_64-pc-windows-gnu \
 && mkdir /tmp/windows && cd /tmp/windows \
 && CROSS=x86_64-w64-mingw32- /tmp/libvpx/configure --target=x86_64-win64-gcc --prefix=$W $LIBVPX_CONFIGURE \
 && make -j"$(nproc)" install \
 && bindgen $BINDGEN_ARGS -o $W/bindings.rs $W/include/vpx/vp8cx.h -- -I$W/include --target=x86_64-w64-mingw32 \
 && cp /tmp/libvpx/LICENSE /tmp/libvpx/PATENTS /opt/libvpx/ \
 && cp /tmp/libvpx/third_party/x86inc/LICENSE /opt/libvpx/x86inc-LICENSE \
 && rm -rf /tmp/libvpx* /tmp/linux /tmp/windows

# Node runs the WebAssembly tests.
RUN apt-get update \
 && apt-get install -y --no-install-recommends nodejs \
 && rm -rf /var/lib/apt/lists/*
