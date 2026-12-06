//! Windows builds made with scripts/build-windows.sh link libopus into the program, from
//! `OPUS_STATIC_DIR`, instead of loading opus.dll at runtime.

fn main() {
    println!("cargo:rustc-check-cfg=cfg(opus_static)");
    println!("cargo:rerun-if-env-changed=OPUS_STATIC_DIR");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if let Ok(dir) = std::env::var("OPUS_STATIC_DIR") {
        println!("cargo:rustc-link-search=native={dir}/lib");
        println!("cargo:rustc-link-lib=static=opus");
        println!("cargo:rustc-cfg=opus_static");
    }
}
