//! Stamps the icon and version block onto the .exe.
//!
//! Cosmetic, so a missing resource compiler warns rather than failing the build:
//! an iconless binary is worse than nothing to look at, but not worse than no
//! binary at all.

fn main() {
    println!("cargo:rerun-if-changed=assets/nnsr.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/nnsr.ico");
    // Defaults to the crate name, which shows up as a lowercase "nnsr" in Task
    // Manager and the file properties dialog.
    res.set("ProductName", "NNSR");
    res.set("FileDescription", "No Nonsense Screen Recorder");
    res.set(
        "LegalCopyright",
        "Copyright (c) 2026 Matt Magdon. MIT licensed.",
    );
    if let Err(e) = res.compile() {
        println!("cargo:warning=could not embed the icon ({e}); building without one");
    }
}
