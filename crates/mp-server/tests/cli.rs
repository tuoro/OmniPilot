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

#[test]
fn help_prints_serve_usage() {
    for flag in ["--help", "-h"] {
        let output = Command::new(env!("CARGO_BIN_EXE_omnipilot"))
            .arg(flag)
            .output()
            .expect("omnipilot binary must start");
        assert!(output.status.success(), "status: {:?}", output.status);
        let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
        assert!(stdout.contains("omnipilot serve"), "stdout: {stdout}");
        assert!(stdout.contains("--host"), "stdout: {stdout}");
        assert!(stdout.contains("--port"), "stdout: {stdout}");
        assert!(stdout.contains("--data-dir"), "stdout: {stdout}");
    }
}

#[test]
fn serve_help_prints_usage() {
    let output = Command::new(env!("CARGO_BIN_EXE_omnipilot"))
        .args(["serve", "--help"])
        .output()
        .expect("omnipilot binary must start");
    assert!(output.status.success(), "status: {:?}", output.status);
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    assert!(stdout.contains("omnipilot serve"), "stdout: {stdout}");
}

#[test]
fn invalid_serve_port_exits_with_code_2() {
    let output = Command::new(env!("CARGO_BIN_EXE_omnipilot"))
        .args(["serve", "--port", "not-a-port"])
        .output()
        .expect("omnipilot binary must start");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).expect("stderr is UTF-8");
    assert!(stderr.contains("invalid port"), "stderr: {stderr}");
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
