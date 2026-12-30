//! 自动探测 `web/dist/index.html`，存在时启用内置 Web UI 嵌入。

use std::path::PathBuf;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(omni_embed_ui)");
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let dist_dir = manifest_dir.join("../../web/dist");
    println!("cargo::rerun-if-changed=../../web/dist");
    println!("cargo::rerun-if-changed=../../web/dist/index.html");
    if dist_dir.join("index.html").is_file() {
        println!("cargo::rustc-cfg=omni_embed_ui");
    }
}
