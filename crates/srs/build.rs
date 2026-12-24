//! Builds the hook DLL, which srs.exe carries inside: one for x64 games and one for x86 games, as
//! a process can only load DLLs of its own kind.

use std::env;
use std::path::PathBuf;
use std::process::Command;

/// The targets the hook is built for, and the variable that tells srs.exe where each one is.
const HOOKS: [(&str, &str); 2] =
    [("x86_64-pc-windows-msvc", "SRS_HOOK_X64"), ("i686-pc-windows-msvc", "SRS_HOOK_X86")];

fn main() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    for name in ["bus", "dllhost", "hook", "platform", "winhook"] {
        println!("cargo:rerun-if-changed={}", root.join("crates").join(name).display());
    }
    println!("cargo:rerun-if-changed={}", root.join("Cargo.toml").display());
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");

    let sha = env::var("GITHUB_SHA")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&root)
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();
    println!("cargo:rustc-env=SRS_GIT_SHA={sha}");
    // srs.exe takes the DLLs of Windows from Windows, not from the folder it is in. That is the
    // folder of the game, where loaders of mods put DLLs under such names for the game to load:
    // the one of BepInEx is called winhttp.dll, would be loaded into srs.exe too, and tells
    // every program that srs.exe starts from then on, the game included, to leave it out.
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");

    // A target directory of its own: ours is locked while this runs.
    let target_dir = PathBuf::from(env::var("OUT_DIR").unwrap()).join("hook");
    let profile = env::var("PROFILE").unwrap();
    for (target, var) in HOOKS {
        let mut cargo = Command::new(env::var("CARGO").unwrap());
        cargo.current_dir(&root).args(["build", "-p", "hook", "--target", target]);
        cargo.arg("--target-dir").arg(&target_dir);
        if profile == "release" {
            cargo.arg("--release");
        }
        let built = cargo.status().unwrap().success();
        assert!(
            built,
            "building the hook DLL for {target} failed; is the target installed? (rustup target add {target})"
        );
        let dll = target_dir.join(target).join(&profile).join("srs_hook.dll");
        println!("cargo:rustc-env={var}={}", dll.display());
    }
}
