//! Puts the app icon into the Windows exe, so Explorer, the taskbar and the
//! start menu show it. Nothing to do anywhere else.

fn main() {
    println!("cargo::rerun-if-env-changed=FRAMECORDER_NIGHTLY");
    if let Ok(nightly) = std::env::var("FRAMECORDER_NIGHTLY") {
        if !nightly.is_empty() {
            println!("cargo::rustc-env=FRAMECORDER_NIGHTLY={nightly}");
        }
    }
    println!("cargo::rerun-if-changed=../assets/icons/icon.ico");
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../assets/icons/icon.ico");
        res.compile().expect("couldn't put the icon in the exe");
    }
}
