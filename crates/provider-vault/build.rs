use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=src/Enclave.swift");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let target = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64-apple-macosx11.0",
        "x86_64" => "x86_64-apple-macosx10.15",
        arch => panic!("unsupported macOS target {arch}"),
    };
    let compiler = Command::new("xcrun")
        .args(["--find", "swiftc"])
        .output()
        .expect("xcrun is required to build the provider vault");
    assert!(compiler.status.success(), "swiftc is required on macOS");
    let swiftc = PathBuf::from(String::from_utf8(compiler.stdout).unwrap().trim());
    let status = Command::new("xcrun")
        .args(["--sdk", "macosx", "swiftc"])
        .args([
            "-target",
            target,
            "-O",
            "-parse-as-library",
            "-emit-library",
            "-static",
            "-module-name",
            "HubuEnclave",
            "-module-cache-path",
        ])
        .arg(out.join("swift-cache"))
        .args(["src/Enclave.swift", "-o"])
        .arg(out.join("libHubuEnclave.a"))
        .status()
        .expect("could not launch swiftc");
    assert!(status.success(), "could not build the Secure Enclave shim");

    // swiftc normally adds the runtime import paths itself. rustc drives
    // the final link, including when this crate is consumed as an rlib.
    let runtime = swiftc.parent().unwrap().join("../lib/swift/macosx");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-search=native={}", runtime.display());
    println!("cargo:rustc-link-search=native=/usr/lib/swift");
    println!("cargo:rustc-link-lib=static=HubuEnclave");
}
