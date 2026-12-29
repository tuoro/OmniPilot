//! `omnipilot` 二进制的 CLI 行为测试。

use std::process::Command;

#[test]
fn version_prints_crate_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_omnipilot"))
        .arg("--version")
        .output()
        .expect("omnipilot binary must start");
    assert!(output.status.success(), "status: {:?}", output.status);
    assert_eq!(
        String::from_utf8(output.stdout).expect("stdout is UTF-8"),
        format!("omnipilot {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[cfg(unix)]
#[test]
fn non_utf8_argument_exits_with_code_2() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let output = Command::new(env!("CARGO_BIN_EXE_omnipilot"))
        .arg(OsString::from_vec(vec![0xff]))
        .output()
        .expect("omnipilot binary must start");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).expect("stderr is UTF-8");
    assert!(
        stderr.contains("argument is not valid UTF-8"),
        "stderr: {stderr}"
    );
}
