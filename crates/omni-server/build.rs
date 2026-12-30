//! 自动探测 `web/dist/index.html`，存在时启用内置 Web UI 嵌入。

use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo::rustc-check-cfg=cfg(omni_embed_ui)");
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let dist_dir = manifest_dir.join("../../web/dist");
    println!("cargo::rerun-if-changed=../../web/dist");
    println!("cargo::rerun-if-changed=../../web/dist/index.html");
    if dist_dir.join("index.html").is_file() {
        reject_symlinks(&dist_dir);
        println!("cargo::rustc-cfg=omni_embed_ui");
    }
}

/// 递归检查 `web/dist`，任何符号链接都让构建失败；同时为目录登记变更监听。
fn reject_symlinks(path: &Path) {
    let metadata = fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("failed to inspect {}: {error}", path.display()));
    if metadata.file_type().is_symlink() {
        panic!("web/dist must not contain symlinks: {}", path.display());
    }
    if metadata.is_dir() {
        println!("cargo::rerun-if-changed={}", path.display());
        let entries = fs::read_dir(path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        for entry in entries {
            let entry = entry.unwrap_or_else(|error| {
                panic!("failed to read entry in {}: {error}", path.display())
            });
            reject_symlinks(&entry.path());
        }
    } else {
        println!("cargo::rerun-if-changed={}", path.display());
    }
}
