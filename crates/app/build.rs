//! Puts the icons and the version information into the exe.
//! Icon resource ids: 1 is the app icon (also Explorer's), 2 the grey one for "turned off".

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../assets/squircast.ico");
    println!("cargo:rerun-if-changed=../../assets/squircast-off.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    // Loaded when first used, so that a Windows without it gets a message and not a loader error.
    if std::env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "msvc") {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:mfplat.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
    winresource::WindowsResource::new()
        .set_icon_with_id("../../assets/squircast.ico", "1")
        .set_icon_with_id("../../assets/squircast-off.ico", "2")
        .set("ProductName", "SquirCast")
        .set("FileDescription", "SquirCast")
        .set("InternalName", "squircast")
        .set("OriginalFilename", "squircast.exe")
        .compile()
        .expect("could not embed the icons and version information");
}
