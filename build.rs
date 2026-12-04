fn main() {
    println!("cargo:rerun-if-changed=Assets/disk-atlas.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("Assets/disk-atlas.ico");
        resource.set("ProductName", "Disk Atlas");
        resource.set("FileDescription", "Disk Atlas");
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu") {
            resource.set_windres_path("windres");
            resource.set_ar_path("ar");
        }
        resource.compile().expect("compile the Disk Atlas icon");
    }
}
