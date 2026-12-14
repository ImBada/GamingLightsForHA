fn main() {
    println!("cargo:rerun-if-changed=res/app.rc");
    println!("cargo:rerun-if-changed=res/app.manifest");
    println!("cargo:rerun-if-changed=res/app.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // App icon + manifest (Common Controls v6 visual styles, per-monitor DPI awareness).
        embed_resource::compile("res/app.rc", embed_resource::NONE)
            .manifest_required()
            .expect("compiling Windows resources");
    }
}
