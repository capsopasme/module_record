// Links the static libopus built by scripts/build-opus.sh (pinned commit, fixed-point).
// Everything else (AAudio, TEN VAD, libbinder_ndk) is dlopen()ed at run time, so the binary
// has no link-time dependency on NDK stubs and the same code type-checks on the host.

fn main() {
    println!("cargo:rerun-if-env-changed=OPUS_LIB_DIR");
    println!("cargo:rerun-if-changed=build.rs");

    let dir = std::env::var("OPUS_LIB_DIR").unwrap_or_else(|_| {
        panic!(
            "OPUS_LIB_DIR is not set: build libopus first (scripts/build-opus.sh host|android) \
             and point OPUS_LIB_DIR at the directory holding libopus.a"
        )
    });
    let lib = std::path::Path::new(&dir).join("libopus.a");
    if !lib.is_file() {
        panic!("{} not found", lib.display());
    }
    println!("cargo:rerun-if-changed={}", lib.display());
    println!("cargo:rustc-link-search=native={dir}");
    println!("cargo:rustc-link-lib=static=opus");
    println!("cargo:rustc-link-lib=dylib=m");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "android" {
        // 16 KB page alignment (Android 15+ devices with 16 KB pages; harmless on 4 KB kernels)
        println!("cargo:rustc-link-arg=-Wl,-z,max-page-size=16384");
        println!("cargo:rustc-link-lib=dylib=dl");
    }
}
