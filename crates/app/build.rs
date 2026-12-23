//! Puts the icons and the version information into the exe.
//! Icon resource ids: 1 is the app icon (also Explorer's), 2 the grey one for "turned off".

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../assets/squircast.ico");
    println!("cargo:rerun-if-changed=../../assets/squircast-off.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    winresource::WindowsResource::new()
        .set_icon_with_id("../../assets/squircast.ico", "1")
        .set_icon_with_id("../../assets/squircast-off.ico", "2")
        .set("ProductName", "Squircast")
        .set("FileDescription", "Squircast")
        .set("InternalName", "squircast")
        .set("OriginalFilename", "squircast.exe")
        .compile()
        .expect("could not embed the icons and version information");
}
