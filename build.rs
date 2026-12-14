//! Windows: embeds the icon and copies the bundled ffmpeg next to the built
//! executable.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=ffmpeg");
    // Other systems take ffmpeg from a package or from the app bundle.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    embed_icon();

    // OUT_DIR is somewhere below target/<profile>/build; how deep depends on
    // the Cargo version.
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let Some(target) = out.ancestors().find(|p| p.ends_with("build")).and_then(|p| p.parent()) else {
        return;
    };

    let source = PathBuf::from("ffmpeg");
    if !source.join("ffmpeg.exe").is_file() {
        println!("cargo:warning=ffmpeg/ffmpeg.exe not found; castapp will need ffmpeg on PATH");
        return;
    }
    // The license travels with the binary.
    for (from, to) in [("ffmpeg.exe", "ffmpeg.exe"), ("LICENSE", "ffmpeg-LICENSE.txt")] {
        if let Err(e) = std::fs::copy(source.join(from), target.join(to)) {
            println!("cargo:warning=could not copy {from}: {e}");
        }
    }
}

// Build scripts are compiled for the machine doing the build.
#[cfg(windows)]
fn embed_icon() {
    println!("cargo:rerun-if-changed=assets/dualen.ico");
    let mut resource = winresource::WindowsResource::new();
    resource.set_icon("assets/dualen.ico");
    resource.set("ProductName", "Dualen");
    resource.set("FileDescription", "Dualen");
    if let Err(e) = resource.compile() {
        println!("cargo:warning=could not embed the icon: {e}");
    }
}

#[cfg(not(windows))]
fn embed_icon() {}
