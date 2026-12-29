//! OmniPilot 服务端二进制入口。
//!
//! Phase 0 只提供版本/帮助查询，HTTP 服务与 API 路由将在后续 Phase 接入。

use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

use mimalloc::MiMalloc;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

const USAGE: &str = "\
omnipilot — MoviePilot v3 的纯 Rust 重构

用法:
  omnipilot --version    输出版本号
  omnipilot --help       输出本帮助

Phase 0 仅提供版本查询，服务端能力在后续阶段接入。";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Version,
    Help,
    Unknown(String),
    InvalidUtf8,
}

fn main() -> ExitCode {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    match parse_args(env::args_os().skip(1)) {
        Command::Version => write_line(&mut stdout, &version_text()),
        Command::Help => write_line(&mut stdout, USAGE),
        Command::Unknown(arg) => {
            let _ = writeln!(stderr, "error: unrecognized argument '{arg}'");
            let _ = writeln!(stderr, "{USAGE}");
            ExitCode::from(2)
        }
        Command::InvalidUtf8 => {
            let _ = writeln!(stderr, "error: argument is not valid UTF-8");
            let _ = writeln!(stderr, "{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Command {
    let mut parts = Vec::new();
    for arg in args {
        match arg.into_string() {
            Ok(text) => parts.push(text),
            Err(_) => return Command::InvalidUtf8,
        }
    }
    match parts.as_slice() {
        [] => Command::Help,
        [arg] if arg == "--version" || arg == "-V" => Command::Version,
        [arg] if arg == "--help" || arg == "-h" => Command::Help,
        _ => Command::Unknown(parts.join(" ")),
    }
}

fn version_text() -> String {
    format!("omnipilot {}", env!("CARGO_PKG_VERSION"))
}

fn write_line(out: &mut impl Write, text: &str) -> ExitCode {
    match writeln!(out, "{text}") {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::process::ExitCode;

    use super::{Command, parse_args, version_text, write_line};

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(|value| OsString::from(*value)).collect()
    }

    #[test]
    fn parses_version_flag() {
        assert_eq!(parse_args(args(&["--version"])), Command::Version);
        assert_eq!(parse_args(args(&["-V"])), Command::Version);
    }

    #[test]
    fn parses_help_and_empty_args() {
        assert_eq!(parse_args(args(&["--help"])), Command::Help);
        assert_eq!(parse_args(args(&["-h"])), Command::Help);
        assert_eq!(parse_args(args(&[])), Command::Help);
    }

    #[test]
    fn rejects_unknown_args() {
        assert_eq!(
            parse_args(args(&["--bogus"])),
            Command::Unknown("--bogus".to_owned())
        );
        assert_eq!(
            parse_args(args(&["--version", "extra"])),
            Command::Unknown("--version extra".to_owned())
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn rejects_non_utf8_args() {
        #[cfg(unix)]
        let invalid = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(vec![0xff])
        };
        #[cfg(windows)]
        let invalid = {
            use std::os::windows::ffi::OsStringExt;
            OsString::from_wide(&[0xd800])
        };
        assert_eq!(parse_args([invalid]), Command::InvalidUtf8);
    }

    #[test]
    fn version_text_contains_crate_version() {
        let text = version_text();
        assert_eq!(text, format!("omnipilot {}", env!("CARGO_PKG_VERSION")));
        assert!(text.starts_with("omnipilot "));
    }

    #[test]
    fn write_line_appends_newline() {
        let mut buffer = Vec::new();
        let code = write_line(&mut buffer, "omnipilot 0.1.0");
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(
            String::from_utf8(buffer).expect("version output is valid UTF-8"),
            "omnipilot 0.1.0\n"
        );
    }
}
