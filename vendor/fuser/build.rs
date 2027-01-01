fn main() {
    // Register rustc cfg for switching between mount implementations.
    println!(
        "cargo::rustc-check-cfg=cfg(fuser_mount_impl, values(\"pure-rust\", \"fskit\", \"nfs\"))"
    );

    let target_os =
        std::env::var("CARGO_CFG_TARGET_OS").expect("CARGO_CFG_TARGET_OS should be set");

    match target_os.as_str() {
        "linux" | "android" | "freebsd" | "dragonfly" | "openbsd" | "netbsd" => {
            println!("cargo::rustc-cfg=fuser_mount_impl=\"pure-rust\"");
        }
        other => panic!(
            "vendored fuser only supports pure-rust Unix targets, got target_os = \"{other}\""
        ),
    }
}
