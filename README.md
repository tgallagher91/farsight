# Farsight

Self-hosted remote desktop access for Windows.

Status: early development. Nothing here is ready to use yet.

## Building

Needs Docker and bash. Every step runs in the image from `docker/build.Dockerfile`, which the script builds on first use.

```
./x check    # rustfmt and clippy for Linux, Windows and WebAssembly
./x test     # tests on Linux, and the viewer's WebAssembly under Node
./x agent    # dist/farsight.exe for Windows x64, with its third-party licences
./x server   # dist/farsight-server for Linux x64
./x web      # the viewer's WebAssembly into web/pkg
./x all
```

Caches live in `${XDG_CACHE_HOME:-~/.cache}/farsight`.

The agent links libvpx (BSD-3-Clause, with Google's patent grant). That grant covers only Google's patents; other parties, such as the Sisvel VP9 pool, claim patents on VP9.

`farsight.exe` must ship with `THIRD-PARTY-LICENSES.txt` and `THIRD-PARTY-LICENSES-rust-std.html`, which `./x agent` writes next to it.
