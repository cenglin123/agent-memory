//! Keep the Windows reader compatible with the crate's minimum Rust version.
//! The release compiler exposes the primary thread handle on std::process::Child.
use std::{env, process::Command};

fn supports_thread_handle() -> Option<bool> {
    let rustc = env::var_os("RUSTC")?;
    let output = Command::new(rustc).arg("-vV").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let info = std::str::from_utf8(&output.stdout).ok()?;
    let release = info
        .lines()
        .find_map(|line| line.strip_prefix("release: "))?;
    let mut parts = release.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    Some((major, minor) >= (1, 100))
}

fn main() {
    println!("cargo:rerun-if-changed=src/build_compiler.rs");
    println!("cargo:rerun-if-env-changed=RUSTC");
    println!("cargo:rustc-check-cfg=cfg(am_main_thread_handle)");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && supports_thread_handle() == Some(true)
    {
        println!("cargo:rustc-cfg=am_main_thread_handle");
    }
}
