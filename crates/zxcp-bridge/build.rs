// SPDX-License-Identifier: GPL-3.0-or-later

//! Embeds the bridge JAR when one is available, so `cargo build` needs no extra step.

use std::{env, ffi::OsString, fs, path::PathBuf};

fn main() {
    if let Err(error) = embed_jar() {
        eprintln!("zxcp-bridge build script: {error}");
        std::process::exit(1);
    }
}

fn embed_jar() -> Result<(), String> {
    println!("cargo:rerun-if-env-changed=ZXCP_BRIDGE_JAR");

    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or("CARGO_MANIFEST_DIR is not set")?;
    let override_path = env::var_os("ZXCP_BRIDGE_JAR").filter(|value: &OsString| !value.is_empty());
    let jar = match override_path {
        Some(path) => {
            let path = PathBuf::from(path);
            if path.is_absolute() {
                path
            } else {
                manifest_dir.join(path)
            }
        }
        None => manifest_dir.join("../../bridge-jvm/build/libs/bridge.jar"),
    };

    println!("cargo:rerun-if-changed={}", jar.display());
    if let Some(parent) = jar.parent() {
        println!("cargo:rerun-if-changed={}", parent.display());
    }

    if !jar.is_file() {
        return Ok(());
    }

    let out_dir = env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .ok_or("OUT_DIR is not set")?;
    let destination = out_dir.join("bridge.jar");
    fs::copy(&jar, &destination).map_err(|error| {
        format!(
            "cannot copy {} to {}: {error}",
            jar.display(),
            destination.display()
        )
    })?;
    println!("cargo:rustc-cfg=zxcp_embedded_bridge");
    Ok(())
}
