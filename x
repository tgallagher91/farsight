#!/usr/bin/env bash
# Runs every build step inside the build image. Usage: ./x check|test|agent|server|web|windows|e2e|all|cargo ARGS...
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
    run cargo clippy --locked --workspace --all-targets -- -D warnings -D clippy::undocumented_unsafe_blocks
    run cargo clippy --locked -p farsight -p farsight-proto --all-targets --target "$win" -- -D warnings -D clippy::undocumented_unsafe_blocks
    run cargo clippy --locked -p farsight-proto --target wasm32-unknown-unknown --features wasm -- -D warnings
    run cargo clippy --locked -p farsight-proto --target wasm32-unknown-unknown --all-features -- -D warnings
    ;;
  test)
    run cargo test --locked --workspace
    # The viewer's WebAssembly, with the agent side exported too, run under Node.
    run cargo rustc --locked -p farsight-proto --target wasm32-unknown-unknown --features test-agent --crate-type cdylib
    run wasm-bindgen --target web --out-dir /cache/wasm-test /cache/target/wasm32-unknown-unknown/debug/farsight_proto.wasm
    run node crates/proto/wasm-test.mjs /cache/wasm-test
    run node --test web/test/logic.test.mjs
    ;;
  agent)
    run cargo build --locked --release -p farsight --target "$win"
    cp "$cache/target/$win/release/farsight.exe" dist/
    addr=$(run x86_64-w64-mingw32-nm dist/farsight.exe | sed -n 's/ R _load_config_used$//p')
    run perl crates/agent/post-link.pl dist/farsight.exe "$addr"
    dlls=$(run x86_64-w64-mingw32-objdump -p dist/farsight.exe | sed -n 's/.*DLL Name: //p')
    echo "dist/farsight.exe imports: ${dlls//$'\n'/ }"
    if grep -qiE 'libgcc|libwinpthread|libstdc' <<<"$dlls"; then
      echo "error: dist/farsight.exe depends on a mingw runtime DLL" >&2
      exit 1
    fi
    # Static imports that tests/windows/dll-planting.ps1 found safe from planting. Anything
    # else must be delay loaded (DELAYED in crates/agent/build.rs) or tested and added here.
    other=$(grep -viE '^(advapi32|bcryptprimitives|combase|gdi32|kernel32|msvcrt|ntdll|ole32|oleaut32|rpcrt4|shell32|user32|ws2_32|api-ms-win-core-[a-z0-9-]+)\.dll$' <<<"$dlls" || true)
    if [ -n "$other" ]; then
      echo "error: dist/farsight.exe imports DLLs that are not on the allowed list: ${other//$'\n'/ }" >&2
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
  windows)
    # What the Windows runner tests need, in dist/: the agent, the server for Windows,
    # the agent's unit tests built for Windows, web/pkg, and for the DLL planting test
    # the agent without its DLL search hardening.
    run env FARSIGHT_UNHARDENED=1 cargo build --locked --release -p farsight --target "$win"
    mkdir -p dist/unhardened
    cp "$cache/target/$win/release/farsight.exe" dist/unhardened/
    "$0" agent
    "$0" web
    run cargo build --locked --release -p farsight-server --target "$win"
    cp "$cache/target/$win/release/farsight-server.exe" dist/
    rm -rf dist/unit && mkdir -p dist/unit
    run cargo test --locked --release --no-run -p farsight -p farsight-proto --target "$win" \
      --message-format=json | sed -n 's|.*"executable":"/cache/\([^"]*\)".*|\1|p' |
      while read -r exe; do cp "$cache/$exe" dist/unit/; done
    ls dist/unit
    ;;
  e2e)
    # The server and the agent with its test pattern, driven through the web page in
    # headless Chromium from the Playwright image. `./x e2e measure` measures instead.
    "$0" web
    run cargo build --locked --release -p farsight-server -p farsight
    docker run --rm --init --user "$(id -u):$(id -g)" -e HOME=/tmp -e npm_config_update_notifier=false \
      -v "$PWD:/src" -w /src/tests/e2e -v "$cache:/cache" -e FARSIGHT_BIN=/cache/target/release \
      mcr.microsoft.com/playwright:v1.62.1-noble@sha256:c091b21d9fae78c76e85cd4356431e9b018402f172a214fc7d7a5e9a7e29d8ac \
      bash -c 'npm ci --no-audit --no-fund --loglevel=error && node e2e.mjs "$@"' e2e "${@:2}"
    ;;
  all)
    for step in check test agent server web e2e; do "$0" "$step"; done
    ;;
  cargo)
    shift
    run cargo "$@"
    ;;
  *)
    echo "usage: ./x check|test|agent|server|web|windows|e2e|all|cargo ARGS..." >&2
    exit 2
    ;;
esac
