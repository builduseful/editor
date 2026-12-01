//! `editor-gui` entry point. The native adapter is macOS-only; on other systems this binary
//! is a stub so `cargo test --workspace` builds everywhere.

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
fn main() {
    macos::main();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("editor-gui is only available on macOS");
    std::process::exit(1);
}
