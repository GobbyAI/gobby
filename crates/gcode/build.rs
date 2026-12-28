fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(gcode_postgres_tests)");
    // Always set: every database test compiles, and fails when DATABASE_URL is missing.
    // The `gcode_postgres_tests` attributes in this crate therefore select nothing any
    // more; they go away together with this cfg in a clean window.
    println!("cargo:rustc-cfg=gcode_postgres_tests");
}
