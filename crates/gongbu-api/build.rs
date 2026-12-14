fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if cfg!(feature = "proof") && std::env::var("PROFILE").as_deref() == Ok("release") {
        panic!("gongbu-api/proof is forbidden in release builds");
    }
}
