// Links the static libvpx and bindings that docker/build.Dockerfile builds for each target.
fn main() {
    println!("cargo::rerun-if-env-changed=LIBVPX_ROOT");
    let root = std::env::var("LIBVPX_ROOT").unwrap_or_else(|_| "/opt/libvpx".into());
    let dir = format!("{root}/{}", std::env::var("TARGET").unwrap());
    let bindings = format!("{dir}/bindings.rs");
    if !std::path::Path::new(&bindings).exists() {
        panic!("{bindings} not found: build with ./x, which runs cargo in the build image");
    }
    println!("cargo::rustc-link-search=native={dir}/lib");
    println!("cargo::rustc-link-lib=static=vpx");
    println!("cargo::rustc-env=VPX_BINDINGS={bindings}");
}
