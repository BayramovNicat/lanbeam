fn main() {
    println!("cargo:rerun-if-changed=assets/lanbeam.ico");
    #[cfg(target_os = "windows")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/lanbeam.ico");
        res.compile().expect("failed to compile Windows resources");
    }
}
