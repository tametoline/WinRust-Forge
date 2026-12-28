fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=../wintools/app.manifest");
    println!("cargo:rerun-if-changed=../wintools/icons/player.ico");
    embed_resource::compile("app.rc", embed_resource::NONE).manifest_required().unwrap();
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        for dll in ["d2d1", "dwrite"] {
            println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}.dll");
        }
        println!("cargo:rustc-link-arg=delayimp.lib");
    }
}
