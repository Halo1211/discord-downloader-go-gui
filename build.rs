// Embeds the program logo and version metadata into the Windows executable.
fn main() {
    println!("cargo:rerun-if-changed=assets/logo.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winres::WindowsResource::new();
    res.set_icon("assets/logo.ico")
        .set("ProductName", "Discord Downloader")
        .set("FileDescription", "Discord Downloader");
    if let Err(error) = res.compile() {
        panic!("failed to embed Windows resources: {error}");
    }
}
