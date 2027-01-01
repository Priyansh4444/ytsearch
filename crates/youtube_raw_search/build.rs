//! Builds the moment count in `blood/moments` into the static library this crate links.

use std::{env, error::Error, path::PathBuf, process::Command};

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../..");
    let library_dir = env::var("OUT_DIR")?;
    for input in [
        "blood/workspace.blood",
        "blood/moments",
        "scripts/setup-blood.sh",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(input).display());
    }

    let setup = Command::new(root.join("scripts/setup-blood.sh")).output()?;
    if !setup.status.success() {
        return Err(String::from_utf8_lossy(&setup.stderr).into());
    }
    let toolchain = PathBuf::from(String::from_utf8(setup.stdout)?.trim());

    // The generic CPU target runs on any x86-64 Fly host. `youtube_time` links a
    // Blood library too, so this one needs runtime names of its own.
    let build = Command::new(toolchain.join("blood"))
        .current_dir(root.join("blood"))
        .env("BLOOD_CPU", "generic")
        .args(["build", "ytsearch.moments.abi", "--emit", "staticlib"])
        .args(["--rt-prefix", "ytsearch_moments_rt", "-o"])
        .arg(format!("{library_dir}/libytsearch_moments.a"))
        .output()?;
    if !build.status.success() {
        return Err(format!(
            "blood build failed (it needs Clang 16 or newer):\n{}{}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        )
        .into());
    }

    println!("cargo:rustc-link-search=native={library_dir}");
    println!("cargo:rustc-link-lib=static=ytsearch_moments");
    Ok(())
}
