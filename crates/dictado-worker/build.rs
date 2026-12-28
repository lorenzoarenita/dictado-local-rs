use std::env;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo_root = manifest_dir.parent().unwrap().parent().unwrap();
    let sherpa_root = env::var("SHERPA_ONNX_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| repo_root.join("third_party/sherpa-onnx"));
    let include_dir = sherpa_root.join("include");
    let lib_dir = sherpa_root.join("lib");

    println!("cargo:rerun-if-changed=src/shim.c");
    println!("cargo:rerun-if-env-changed=SHERPA_ONNX_DIR");

    cc::Build::new()
        .file("src/shim.c")
        .include(&include_dir)
        .warnings(true)
        .compile("dictado_sherpa_shim");

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=sherpa-onnx-c-api");
    // RPATH para desarrollo local y para instalación .deb (/usr/lib/dictado-local)
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib/dictado-local");
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/dictado-local");
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
}
