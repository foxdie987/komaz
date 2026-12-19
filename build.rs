fn main() {
    println!("cargo:rerun-if-changed=assets/komaz.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/komaz.ico")
            .set("ProductName", "Komaz")
            .set("FileDescription", "Komaz — Comic & Light Novel Reader");
        res.compile()
            .expect("Failed to embed Windows icon resource");
    }
}
