//! Gives mach.exe its icon. Nothing to do on other systems.

fn main() {
    println!("cargo:rerun-if-changed=assets/mach.ico");
    #[cfg(windows)]
    winresource::WindowsResource::new().set_icon("assets/mach.ico").compile().expect("embed the icon");
}
