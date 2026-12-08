//! Builds the hook DLL, which srs.exe carries inside.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    for name in ["bus", "devices", "hook", "platform", "plugins", "srs-plugin", "winhook"] {
        println!("cargo:rerun-if-changed={}", root.join("crates").join(name).display());
    }
    println!("cargo:rerun-if-changed={}", root.join("Cargo.toml").display());

    // A target directory of its own: ours is locked while this runs.
    let target_dir = PathBuf::from(env::var("OUT_DIR").unwrap()).join("hook");
    let target = env::var("TARGET").unwrap();
    let mut cargo = Command::new(env::var("CARGO").unwrap());
    cargo.current_dir(&root).args(["build", "-p", "hook", "--target", &target]);
    cargo.arg("--target-dir").arg(&target_dir);
    let profile = env::var("PROFILE").unwrap();
    if profile == "release" {
        cargo.arg("--release");
    }
    assert!(cargo.status().unwrap().success(), "building the hook DLL failed");

    let dll = target_dir.join(target).join(profile).join("srs_hook.dll");
    println!("cargo:rustc-env=SRS_HOOK_DLL={}", dll.display());
}
