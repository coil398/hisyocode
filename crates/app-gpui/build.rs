fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=assets/hisyocode.rc");
        println!("cargo:rerun-if-changed=assets/hisyocode.ico");
        embed_resource::compile("assets/hisyocode.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("Windows のアイコンを埋め込めない");
    }
}
