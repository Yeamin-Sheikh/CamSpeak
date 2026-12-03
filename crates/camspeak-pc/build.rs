//! Embeds the CamSpeak multi-resolution `.ico` icon and Per-Monitor V2 High-DPI manifest
//! directly into `camspeak.exe` so the window chrome, taskbar, and Alt-Tab icons look razor sharp.

fn main() {
    println!("cargo:rerun-if-changed=../../assets/logo/camspeak.ico");
    println!("cargo:rerun-if-changed=app.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winres::WindowsResource::new();
        res.set_icon("../../assets/logo/camspeak.ico");
        res.set("ProductName", "CamSpeak");
        res.set("FileDescription", "CamSpeak Phone Camera and Microphone Bridge");
        res.set("CompanyName", "CamSpeak");
        res.set_manifest_file("app.manifest");
        if let Err(e) = res.compile() {
            println!("cargo:warning=winres resource embedding skipped: {e}");
        }
    }
}
