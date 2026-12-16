// Links the static libvpx and bindings that docker/build.Dockerfile builds for each target,
// and on Windows the manifest, icon, version and event message resources.
use std::path::{Path, PathBuf};
use std::process::Command;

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

    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        resources();
        println!("cargo::rerun-if-env-changed=FARSIGHT_UNHARDENED");
        // Only for the DLL planting test's comparison build.
        if std::env::var_os("FARSIGHT_UNHARDENED").is_none() {
            delay_load();
        }
    }
}

/// Imports that are not KnownDLLs and themselves import DLLs that are not, such as
/// secur32 (sspicli), ncrypt (ntasn1) and crypt32 (msasn1 on some versions), with every
/// function any crate here uses. The
/// load configuration covers only the exe's own imports, and before `main` the loader
/// would take theirs from the exe's folder. Delay loaded, they load on first use, after
/// `main` has restricted the search to System32. `./x agent` checks that none of them
/// is still imported directly, which happens when a crate starts using another function.
const DELAYED: [(&str, &[&str]); 6] = [
    (
        "crypt32",
        &[
            "CertAddCertificateContextToStore",
            "CertAddEncodedCTLToStore",
            "CertAddEncodedCertificateToStore",
            "CertCloseStore",
            "CertCreateCTLEntryFromCertificateContextProperties",
            "CertCreateCertificateContext",
            "CertDeleteCertificateFromStore",
            "CertDuplicateCertificateChain",
            "CertDuplicateCertificateContext",
            "CertDuplicateStore",
            "CertEnumCertificatesInStore",
            "CertFreeCTLContext",
            "CertFreeCertificateChain",
            "CertFreeCertificateContext",
            "CertGetCertificateChain",
            "CertGetCertificateContextProperty",
            "CertGetEnhancedKeyUsage",
            "CertOpenStore",
            "CertSetCertificateContextProperty",
            "CertVerifyCertificateChainPolicy",
            "CertVerifyTimeValidity",
            "CryptAcquireCertificatePrivateKey",
            "CryptBinaryToStringA",
            "CryptDecodeObjectEx",
            "CryptEncodeObjectEx",
            "CryptHashCertificate",
            "CryptMsgEncodeAndSignCTL",
            "CryptStringToBinaryA",
            "PFXExportCertStore",
            "PFXImportCertStore",
        ],
    ),
    ("d3d11", &["D3D11CreateDevice"]),
    ("dxgi", &["CreateDXGIFactory1"]),
    ("ncrypt", &["NCryptFreeObject"]),
    (
        "secur32",
        &[
            "AcceptSecurityContext",
            "AcquireCredentialsHandleA",
            "AcquireCredentialsHandleW",
            "DecryptMessage",
            "DeleteSecurityContext",
            "EncryptMessage",
            "FreeContextBuffer",
            "FreeCredentialsHandle",
            "InitializeSecurityContextW",
            "QueryContextAttributesW",
        ],
    ),
    ("userenv", &["GetUserProfileDirectoryW"]),
];

fn delay_load() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let dlltool = format!(
        "{}-w64-mingw32-dlltool",
        std::env::var("CARGO_CFG_TARGET_ARCH").unwrap()
    );
    println!("cargo::rustc-link-search=native={}", out.display());
    for (dll, functions) in DELAYED {
        let def = out.join(format!("{dll}.def"));
        std::fs::write(&def, format!("EXPORTS\n{}\n", functions.join("\n"))).unwrap();
        run(Command::new(&dlltool)
            .arg("-d")
            .arg(&def)
            .args(["-D", &format!("{dll}.dll"), "-y"])
            .arg(out.join(format!("libdelay_{dll}.a"))));
        // Whole, so that these define the import symbols before the libraries that rustc
        // generates for the same functions are searched.
        println!("cargo::rustc-link-lib=static:+whole-archive=delay_{dll}");
    }
}

fn resources() {
    let env = |k: &str| std::env::var(k).unwrap();
    let out = PathBuf::from(env("OUT_DIR"));
    let res = Path::new(&env("CARGO_MANIFEST_DIR")).join("res");
    println!("cargo::rerun-if-changed=res");
    let tool = |name: &str| format!("{}-w64-mingw32-{name}", env("CARGO_CFG_TARGET_ARCH"));

    std::fs::write(out.join("farsight.ico"), icon()).unwrap();
    std::fs::write(
        out.join("messages.mc"),
        "LanguageNames=(English=0x409:MSG00409)\r\nMessageId=1\r\nLanguage=English\r\n%1\r\n.\r\n",
    )
    .unwrap();
    run(Command::new(tool("windmc"))
        .current_dir(&out)
        .args(["-r", ".", "-h", ".", "messages.mc"]));

    let v = |k: &str| env(&format!("CARGO_PKG_VERSION_{k}"));
    let (major, minor, patch) = (v("MAJOR"), v("MINOR"), v("PATCH"));
    let obj = out.join("resource.o");
    run(Command::new(tool("windres"))
        .current_dir(&out)
        .arg("-I")
        .arg(&res)
        .args(["-I", "."])
        .arg(format!("-DVER_NUM={major},{minor},{patch},0"))
        .arg(format!("-DVER_STR={major}.{minor}.{patch}"))
        .arg("-i")
        .arg(res.join("farsight.rc"))
        .args(["-O", "coff", "-o"])
        .arg(&obj));
    // An object in a static library would be dropped by the linker, so pass it directly.
    println!("cargo::rustc-link-arg-bins={}", obj.display());
    // Keeps the load configuration in the image; see `_load_config_used` in src/win.
    println!("cargo::rustc-link-arg-bins=-Wl,--require-defined=_load_config_used");
}

fn run(cmd: &mut Command) {
    let status = cmd.status().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(status.success(), "{cmd:?} failed: {status}");
}

/// A 32x32 icon: a blue disc with a white ring, as a 32-bit BMP inside an ICO.
fn icon() -> Vec<u8> {
    const N: i32 = 32;
    let pixels = (N * N * 4) as u32;
    let mask = (N * 4) as u32;
    let size = 40 + pixels + mask;
    let mut ico = Vec::new();
    for v in [0u16, 1, 1] {
        ico.extend(v.to_le_bytes());
    }
    ico.extend([N as u8, N as u8, 0, 0]);
    ico.extend(1u16.to_le_bytes());
    ico.extend(32u16.to_le_bytes());
    ico.extend(size.to_le_bytes());
    ico.extend(22u32.to_le_bytes());
    // BITMAPINFOHEADER: the height counts the colour and mask halves.
    for v in [40u32, N as u32, 2 * N as u32] {
        ico.extend(v.to_le_bytes());
    }
    ico.extend(1u16.to_le_bytes());
    ico.extend(32u16.to_le_bytes());
    ico.extend([0u8; 24]);
    for y in (0..N).rev() {
        for x in 0..N {
            let (dx, dy) = (2 * x - N + 1, 2 * y - N + 1);
            let r2 = dx * dx + dy * dy;
            let bgra = match r2 {
                _ if r2 > 30 * 30 => [0, 0, 0, 0],
                _ if r2 > 15 * 15 => [0xeb, 0x63, 0x25, 0xff],
                _ if r2 > 9 * 9 => [0xff, 0xff, 0xff, 0xff],
                _ => [0x3a, 0x1e, 0x0f, 0xff],
            };
            ico.extend(bgra);
        }
    }
    ico.extend(std::iter::repeat_n(0u8, mask as usize));
    ico
}
