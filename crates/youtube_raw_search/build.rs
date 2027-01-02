//! Builds the Blood packages this crate links: the moment count in `blood/moments`,
//! the pair lists in `blood/pairs`, and the query parsers in `blood/query`.

use std::{env, error::Error, path::PathBuf, process::Command};

const PACKAGES: [&str; 3] = ["moments", "pairs", "query"];

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../..");
    let library_dir = env::var("OUT_DIR")?;
    for input in ["blood/workspace.blood", "scripts/setup-blood.sh"] {
        println!("cargo:rerun-if-changed={}", root.join(input).display());
    }

    let setup = Command::new(root.join("scripts/setup-blood.sh")).output()?;
    if !setup.status.success() {
        return Err(String::from_utf8_lossy(&setup.stderr).into());
    }
    let toolchain = PathBuf::from(String::from_utf8(setup.stdout)?.trim());

    println!("cargo:rustc-link-search=native={library_dir}");
    for package in PACKAGES {
        let source = root.join("blood").join(package);
        println!("cargo:rerun-if-changed={}", source.display());
        // The generic CPU target runs on any x86-64 Fly host. Libraries that end
        // up in one binary each need runtime names of their own.
        let build = Command::new(toolchain.join("blood"))
            .current_dir(root.join("blood"))
            .env("BLOOD_CPU", "generic")
            .args(["build", &format!("ytsearch.{package}.abi")])
            .args(["--emit", "staticlib"])
            .args(["--rt-prefix", &format!("ytsearch_{package}_rt"), "-o"])
            .arg(format!("{library_dir}/libytsearch_{package}.a"))
            .output()?;
        if !build.status.success() {
            return Err(format!(
                "blood build of {package} failed (it needs Clang 16 or newer):\n{}{}",
                String::from_utf8_lossy(&build.stdout),
                String::from_utf8_lossy(&build.stderr)
            )
            .into());
        }
        println!("cargo:rustc-link-lib=static=ytsearch_{package}");
    }
    Ok(())
}
