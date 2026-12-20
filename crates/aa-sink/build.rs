fn main() {
    let dir = "vendor/google-libsbc";
    cc::Build::new()
        .include(dir)
        .file(format!("{dir}/sbc.c"))
        .file(format!("{dir}/bits.c"))
        .file("src/msbc_bridge.c")
        .flag_if_supported("-std=c11")
        .compile("cp2aa_msbc");
    println!("cargo:rerun-if-changed={dir}");
    println!("cargo:rerun-if-changed=src/msbc_bridge.c");
}
