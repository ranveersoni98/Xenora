// SPDX-License-Identifier: GPL-3.0-or-later
//! Embed the source revision (and working-tree dirtiness) for `xenora doctor`.
//! Best-effort and offline: any git failure falls back to "unknown".

use std::path::Path;
use std::process::Command;

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn main() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.join("../..");
    let revision = git(&root, &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_owned());
    // `status --porcelain` is non-empty when tracked files differ; untracked
    // files alone do not mark the build dirty.
    let dirty = git(&root, &["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|status| !status.is_empty());
    println!("cargo:rustc-env=XENORA_BUILD_REVISION={revision}");
    println!(
        "cargo:rustc-env=XENORA_BUILD_DIRTY={}",
        if dirty { "true" } else { "false" }
    );
    println!(
        "cargo:rerun-if-changed={}",
        root.join(".git/HEAD").display()
    );
}
