fn main() {
    println!("cargo:rerun-if-changed=installer/nexus-mc.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let mut res = winresource::WindowsResource::new();
    res.set_icon("installer/nexus-mc.ico");
    res.set("ProductName", "NEXUS MC");
    res.set(
        "FileDescription",
        "NEXUS MC - Minecraft Java Edition launcher",
    );
    res.set("LegalCopyright", "Copyright (C) 2026 NEXUS MC contributors");
    res.set("OriginalFilename", "nexus-mc.exe");
    res.set("ProductVersion", env!("CARGO_PKG_VERSION"));
    res.set("FileVersion", env!("CARGO_PKG_VERSION"));
    res.compile().expect("failed to compile Windows resources");
}
