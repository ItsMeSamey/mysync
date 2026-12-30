fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        // Main's Android app requires API 28. Bionic 28/29 use the original
        // Android-specific RELR tags; later versions retain that format.
        // These arguments are scoped to this final cdylib, never Rust deps or
        // desktop binaries. Keep panic/unwind, optimization and page layout.
        println!("cargo:rustc-link-arg-cdylib=-Wl,--pack-dyn-relocs=android+relr");
        println!("cargo:rustc-link-arg-cdylib=-Wl,--use-android-relr-tags");
        // Optional private qualification map stays inside Cargo's owned output
        // directory. No arbitrary path, no additional normal release artifact.
        println!("cargo:rerun-if-env-changed=MYSYNC_ANDROID_LINK_MAP");
        if std::env::var_os("MYSYNC_ANDROID_LINK_MAP").as_deref() == Some(std::ffi::OsStr::new("1"))
        {
            let map = std::path::PathBuf::from(
                std::env::var_os("OUT_DIR").expect("Cargo output directory"),
            )
            .join("android-bridge-link.map");
            let map = map.to_str().expect("UTF-8 Cargo output directory");
            assert!(
                !map.bytes().any(|b| matches!(b, b',' | b'\n' | b'\r')),
                "Invalid linker map path"
            );
            println!("cargo:rustc-link-arg-cdylib=-Wl,-Map={map}");
        }
    }
}
