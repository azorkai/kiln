//! Embeds the application icon into the Windows executable. A failure is only a warning:
//! the program is fully functional without the Explorer icon.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    #[cfg(windows)]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("assets/icon.ico");
            res.set("ProductName", "kiln");
            res.set(
                "FileDescription",
                "kiln - a tiny native USB / SD card image writer",
            );
            if let Err(e) = res.compile() {
                println!("cargo:warning=could not embed the Windows icon: {e}");
            }
        }
    }
}
