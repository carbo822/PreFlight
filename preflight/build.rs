fn main() {
    println!("cargo:rerun-if-changed=Designer.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("Designer.ico");
        resource.set("ProductName", "Blu-ray Video Preflight");
        if let Err(error) = resource.compile() {
            println!("cargo:warning=Could not embed the executable icon: {error}");
        }
    }
}
