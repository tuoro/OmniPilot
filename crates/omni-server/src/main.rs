//! OmniPilot 服务端二进制入口。

use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use mimalloc::MiMalloc;
use omni_core::AppConfig;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

const USAGE: &str = "\
omnipilot — OmniPilot 纯 Rust 媒体聚合与搜索服务（MCP-First / Route A）

用法:
  omnipilot serve [--host <addr>] [--port <port>] [--data-dir <dir>]
  omnipilot --version | -V
  omnipilot --help | -h

说明:
  serve 启动 HTTP 服务并执行数据库迁移；--port 0 使用系统分配的临时端口。";

#[derive(Debug, PartialEq, Eq)]
struct ServeOptions {
    host: Option<String>,
    port: Option<u16>,
    data_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Version,
    Help,
    Serve(ServeOptions),
    Unknown(String),
    InvalidValue(String),
    InvalidUtf8,
}

fn main() -> ExitCode {
    match parse_args(env::args_os().skip(1)) {
        Command::Version => print_to_stdout(&version_text()),
        Command::Help => print_to_stdout(USAGE),
        Command::Serve(options) => {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(16)
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("error: failed to start async runtime: {error}");
                    return ExitCode::from(1);
                }
            };
            match runtime.block_on(run_serve(options)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("error: {error}");
                    ExitCode::from(1)
                }
            }
        }
        Command::Unknown(arg) => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "error: unrecognized argument '{arg}'");
            let _ = writeln!(stderr, "{USAGE}");
            ExitCode::from(2)
        }
        Command::InvalidValue(message) => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "error: {message}");
            let _ = writeln!(stderr, "{USAGE}");
            ExitCode::from(2)
        }
        Command::InvalidUtf8 => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "error: argument is not valid UTF-8");
            let _ = writeln!(stderr, "{USAGE}");
            ExitCode::from(2)
        }
    }
}

async fn run_serve(options: ServeOptions) -> Result<(), String> {
    let mut config = AppConfig::from_env().map_err(|error| error.to_string())?;
    if let Some(host) = options.host {
        config.host = host;
    }
    if let Some(port) = options.port {
        config.port = port;
    }
    if let Some(data_dir) = options.data_dir {
        config.data_dir = data_dir;
    }
    omni_server::serve(config)
        .await
        .map_err(|error| error.to_string())
}

fn print_to_stdout(text: &str) -> ExitCode {
    let mut stdout = io::stdout().lock();
    write_line(&mut stdout, text)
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
        [first, rest @ ..] if first == "serve" => parse_serve(rest),
        _ => Command::Unknown(parts.join(" ")),
    }
}

fn parse_serve(args: &[String]) -> Command {
    let mut options = ServeOptions {
        host: None,
        port: None,
        data_dir: None,
    };
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--help" || arg == "-h" {
            return Command::Help;
        }
        if let Some(value) = arg.strip_prefix("--host=") {
            if value.is_empty() {
                return Command::InvalidValue("--host requires a value".to_owned());
            }
            options.host = Some(value.to_owned());
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--port=") {
            match value.parse::<u16>() {
                Ok(port) => {
                    options.port = Some(port);
                    index += 1;
                    continue;
                }
                Err(_) => return Command::InvalidValue(format!("invalid port '{value}'")),
            }
        }
        if let Some(value) = arg.strip_prefix("--data-dir=") {
            if value.is_empty() {
                return Command::InvalidValue("--data-dir requires a value".to_owned());
            }
            options.data_dir = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        match arg.as_str() {
            "--host" => match args.get(index + 1) {
                Some(value) if !value.is_empty() => {
                    options.host = Some(value.clone());
                    index += 2;
                }
                _ => return Command::InvalidValue("--host requires a value".to_owned()),
            },
            "--port" => match args.get(index + 1) {
                Some(value) => match value.parse::<u16>() {
                    Ok(port) => {
                        options.port = Some(port);
                        index += 2;
                    }
                    Err(_) => return Command::InvalidValue(format!("invalid port '{value}'")),
                },
                None => return Command::InvalidValue("--port requires a value".to_owned()),
            },
            "--data-dir" => match args.get(index + 1) {
                Some(value) if !value.is_empty() => {
                    options.data_dir = Some(PathBuf::from(value));
                    index += 2;
                }
                _ => return Command::InvalidValue("--data-dir requires a value".to_owned()),
            },
            _ => return Command::Unknown(format!("serve {arg}")),
        }
    }
    Command::Serve(options)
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
    use std::path::PathBuf;
    use std::process::ExitCode;

    use super::{Command, ServeOptions, parse_args, version_text, write_line};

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
        assert_eq!(parse_args(args(&["serve", "--help"])), Command::Help);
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
        assert_eq!(
            parse_args(args(&["serve", "--bogus"])),
            Command::Unknown("serve --bogus".to_owned())
        );
    }

    #[test]
    fn parses_serve_options_in_any_order() {
        assert_eq!(
            parse_args(args(&["serve"])),
            Command::Serve(ServeOptions {
                host: None,
                port: None,
                data_dir: None,
            })
        );
        assert_eq!(
            parse_args(args(&[
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--data-dir",
                "/tmp/omnipilot-test",
            ])),
            Command::Serve(ServeOptions {
                host: Some("127.0.0.1".to_owned()),
                port: Some(0),
                data_dir: Some(PathBuf::from("/tmp/omnipilot-test")),
            })
        );
        assert_eq!(
            parse_args(args(&[
                "serve",
                "--data-dir=/tmp/a",
                "--port=3002",
                "--host=0.0.0.0",
            ])),
            Command::Serve(ServeOptions {
                host: Some("0.0.0.0".to_owned()),
                port: Some(3002),
                data_dir: Some(PathBuf::from("/tmp/a")),
            })
        );
        assert_eq!(
            parse_args(args(&[
                "serve",
                "--port=3002",
                "--host=127.0.0.1",
                "--port",
                "3003",
            ])),
            Command::Serve(ServeOptions {
                host: Some("127.0.0.1".to_owned()),
                port: Some(3003),
                data_dir: None,
            })
        );
    }

    #[test]
    fn rejects_invalid_serve_values() {
        assert_eq!(
            parse_args(args(&["serve", "--port", "70000"])),
            Command::InvalidValue("invalid port '70000'".to_owned())
        );
        assert_eq!(
            parse_args(args(&["serve", "--port", "abc"])),
            Command::InvalidValue("invalid port 'abc'".to_owned())
        );
        assert_eq!(
            parse_args(args(&["serve", "--host"])),
            Command::InvalidValue("--host requires a value".to_owned())
        );
        assert_eq!(
            parse_args(args(&["serve", "--port"])),
            Command::InvalidValue("--port requires a value".to_owned())
        );
        assert_eq!(
            parse_args(args(&["serve", "--data-dir"])),
            Command::InvalidValue("--data-dir requires a value".to_owned())
        );
        assert_eq!(
            parse_args(args(&["serve", "--host="])),
            Command::InvalidValue("--host requires a value".to_owned())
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
