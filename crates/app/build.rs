//! Windows: puts the icon and the version details into the exe.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon.ico");
    res.set("ProductName", "steamlink-host");
    res.set("FileDescription", "steamlink-host");
    if let Err(e) = res.compile() {
        println!("cargo:warning=the exe gets no icon: {e}");
    }
}
