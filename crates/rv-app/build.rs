//! Embed `assets/app-icon.png` as Windows icon resource 1.
//!
//! GPUI loads that resource (`LoadImageW` with id 1) for the window class.
//! Without it the taskbar button has no icon. The notification-area icon
//! uses the same resource.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../assets/app-icon.png");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }
    embed_icon();
}

#[cfg(windows)]
fn embed_icon() {
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let png_path = manifest_dir.join("../../assets/app-icon.png");
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ico_path = out_dir.join("app-icon.ico");

    let source = image::open(&png_path)
        .unwrap_or_else(|error| panic!("open {}: {error}", png_path.display()))
        .into_rgba8();

    let mut dir = ico::IconDir::new(ico::ResourceType::Icon);
    for size in [16u32, 24, 32, 48, 64, 256] {
        let resized =
            image::imageops::resize(&source, size, size, image::imageops::FilterType::Lanczos3);
        let image = ico::IconImage::from_rgba_data(size, size, resized.into_raw());
        let entry = ico::IconDirEntry::encode(&image)
            .unwrap_or_else(|error| panic!("encode {size}px icon: {error}"));
        dir.add_entry(entry);
    }
    let file = std::fs::File::create(&ico_path)
        .unwrap_or_else(|error| panic!("create {}: {error}", ico_path.display()));
    dir.write(file)
        .unwrap_or_else(|error| panic!("write {}: {error}", ico_path.display()));

    let mut res = winresource::WindowsResource::new();
    // Resource id "1" is what GPUI asks LoadImageW for.
    res.set_icon_with_id(ico_path.to_str().expect("icon path is utf-8"), "1");
    res.compile()
        .unwrap_or_else(|error| panic!("embed Windows icon: {error}"));
}

#[cfg(not(windows))]
fn embed_icon() {
    println!("cargo:warning=Windows icon was not embedded: the build host is not Windows");
}
