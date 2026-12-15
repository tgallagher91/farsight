#!/usr/bin/env bash
# Runs every build step inside the build image. Usage: ./x check|test|agent|server|web|all|cargo ARGS...
set -euo pipefail
cd "$(dirname "$0")"

win=x86_64-pc-windows-gnu
cache="${XDG_CACHE_HOME:-$HOME/.cache}/farsight"
mkdir -p "$cache/cargo" "$cache/target" dist

# FARSIGHT_IMAGE names a prebuilt image (CI builds it with layer caching).
image="${FARSIGHT_IMAGE:-farsight-build:$(cat docker/build.Dockerfile rust-toolchain.toml | sha256sum | cut -c1-16)}"
if [ -z "${FARSIGHT_IMAGE:-}" ] && ! docker image inspect "$image" >/dev/null 2>&1; then
  docker build -t "$image" -f docker/build.Dockerfile .
fi

run() {
  docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp \
    -v "$PWD:/src" -w /src -v "$cache:/cache" \
    -e CARGO_HOME=/cache/cargo -e CARGO_TARGET_DIR=/cache/target \
    "$image" "$@"
}

case "${1:-}" in
  check)
    run cargo fmt --all --check
    run cargo clippy --locked --workspace --all-targets -- -D warnings
    run cargo clippy --locked -p farsight -p farsight-proto --all-targets --target "$win" -- -D warnings
    run cargo clippy --locked -p farsight-proto --target wasm32-unknown-unknown --features wasm -- -D warnings
    run cargo clippy --locked -p farsight-proto --target wasm32-unknown-unknown --all-features -- -D warnings
    ;;
  test)
    run cargo test --locked --workspace
    # The viewer's WebAssembly, with the agent side exported too, run under Node.
    run cargo rustc --locked -p farsight-proto --target wasm32-unknown-unknown --features test-agent --crate-type cdylib
    run wasm-bindgen --target web --out-dir /cache/wasm-test /cache/target/wasm32-unknown-unknown/debug/farsight_proto.wasm
    run node crates/proto/wasm-test.mjs /cache/wasm-test
    ;;
  agent)
    run cargo build --locked --release -p farsight --target "$win"
    cp "$cache/target/$win/release/farsight.exe" dist/
    dlls=$(run x86_64-w64-mingw32-objdump -p dist/farsight.exe | sed -n 's/.*DLL Name: //p')
    echo "dist/farsight.exe imports: ${dlls//$'\n'/ }"
    if grep -qiE 'libgcc|libwinpthread|libstdc' <<<"$dlls"; then
      echo "error: dist/farsight.exe depends on a mingw runtime DLL" >&2
      exit 1
    fi
    run cargo about generate --locked --fail --manifest-path crates/agent/Cargo.toml \
      -o dist/THIRD-PARTY-LICENSES.txt crates/agent/about.hbs
    run bash -euc '
      add() { printf "\n%s\n%s\n\n" "================================================================================" "$1"; cat "$2"; }
      {
        add "libvpx" /opt/libvpx/LICENSE
        add "libvpx: additional IP rights grant" /opt/libvpx/PATENTS
        add "libvpx: x86inc.asm from x264" /opt/libvpx/x86inc-LICENSE
        add "mingw-w64 runtime" /usr/share/doc/mingw-w64-x86-64-dev/copyright
      } >> dist/THIRD-PARTY-LICENSES.txt
      cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" dist/THIRD-PARTY-LICENSES-rust-std.html'
    ;;
  server)
    run cargo build --locked --release -p farsight-server
    cp "$cache/target/release/farsight-server" dist/
    ;;
  web)
    run cargo rustc --locked --release -p farsight-proto --target wasm32-unknown-unknown --features wasm --crate-type cdylib
    run wasm-bindgen --target web --out-dir web/pkg /cache/target/wasm32-unknown-unknown/release/farsight_proto.wasm
    ;;
  all)
    for step in check test agent server web; do "$0" "$step"; done
    ;;
  cargo)
    shift
    run cargo "$@"
    ;;
  *)
    echo "usage: ./x check|test|agent|server|web|all|cargo ARGS..." >&2
    exit 2
    ;;
esac
