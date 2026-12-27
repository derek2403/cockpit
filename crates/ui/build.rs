fn main() {
    // Unoptimized Leptos views exceed wasm-ld's 1 MiB stack during initial
    // rendering. Keep the smaller default for the optimized distribution.
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32")
        && std::env::var("OPT_LEVEL").as_deref() == Ok("0")
    {
        println!("cargo:rustc-link-arg=-zstack-size=8388608");
    }
}
