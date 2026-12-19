use std::{env, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-env-changed=FELIX_RUNTIME_DIR");
    let root = env::var_os("FELIX_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let output = Command::new("rustc")
                .args(["+popugos", "--print", "sysroot"])
                .output()
                .expect("Install popugos-sdk or set FELIX_RUNTIME_DIR");
            assert!(
                output.status.success(),
                "Cannot resolve PopugOS SDK sysroot"
            );
            PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
                .join("lib/rustlib/i686-unknown-popugos")
        });
    assert!(
        root.join("lib/libfelixrt.a").is_file(),
        "Run popugos-sdk make runtime/toolchain first"
    );
    println!("cargo:rustc-env=FELIX_RUNTIME_DIR={}", root.display());
    println!("cargo:rustc-link-search=native={}/lib", root.display());
    println!("cargo:rerun-if-changed={}/lib/libfelixrt.a", root.display());
    println!(
        "cargo:rerun-if-changed={}/include/felix/abi.rs",
        root.display()
    );
}
