//! Command-line parsing and debug logging helpers.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

static DEBUG_ENABLED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliArgs {
    /// Enumerate ATK / target HID interfaces and print them without opening any device.
    pub dump_hid: bool,
    /// Print hexadecimal TX/RX HID reports to stderr.
    pub debug: bool,
    /// Probe the mouse once, print the result and exit (handy for verification).
    pub once: bool,
    /// Override the config file path.
    pub config: Option<PathBuf>,
    /// Print usage and exit.
    pub help: bool,
}

pub const USAGE: &str = "\
atk-mouse-battery - ATK A9 Plus 电量托盘

用法:
  atk-mouse-battery [选项]

选项:
  --dump-hid          枚举所有 ATK/目标设备接口并打印 vid/pid/interface/usage_page/usage/path/product_string
                      （只枚举，不打开设备，不会与 ATK 驱动抢占接口）
  --debug             打印十六进制 HID 收发报文（输出到 stderr）
  --once              只探测一次并打印结果，然后退出（不出托盘图标）
  --config <路径>     使用指定的配置文件（默认 %APPDATA%\\ATK Mouse Battery\\config.toml）
  -h, --help          显示本帮助
";

pub fn parse<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut out = CliArgs::default();
    let mut iter = args.into_iter().map(Into::into);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--dump-hid" => out.dump_hid = true,
            "--debug" => out.debug = true,
            "--once" => out.once = true,
            "-h" | "--help" => out.help = true,
            "--config" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--config 需要一个路径参数".to_string())?;
                out.config = Some(PathBuf::from(value));
            }
            other => {
                if let Some(value) = other.strip_prefix("--config=") {
                    if value.is_empty() {
                        return Err("--config= 后面不能为空".to_string());
                    }
                    out.config = Some(PathBuf::from(value));
                } else {
                    return Err(format!("未知参数: {}（使用 --help 查看用法）", other));
                }
            }
        }
    }
    Ok(out)
}

pub fn set_debug(enabled: bool) {
    DEBUG_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn debug_enabled() -> bool {
    DEBUG_ENABLED.load(Ordering::Relaxed)
}

/// Format bytes as uppercase space-separated hex, e.g. `08 7D 72 02`.
pub fn hex_string(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{:02X}", b))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Print a hex dump line when `--debug` is active.
pub fn log_hex(direction: &str, bytes: &[u8]) {
    if debug_enabled() {
        eprintln!(
            "[debug] {} ({} bytes): {}",
            direction,
            bytes.len(),
            hex_string(bytes)
        );
    }
}

/// Print a free-form debug line when `--debug` is active.
pub fn log_debug(msg: &str) {
    if debug_enabled() {
        eprintln!("[debug] {}", msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flags() {
        let a = parse(["--dump-hid", "--debug", "--once"]).unwrap();
        assert!(a.dump_hid && a.debug && a.once && !a.help);
        assert_eq!(a.config, None);
    }

    #[test]
    fn parses_config_in_both_forms() {
        let a = parse(["--config", "C:/tmp/x.toml"]).unwrap();
        assert_eq!(a.config, Some(PathBuf::from("C:/tmp/x.toml")));
        let b = parse(["--config=C:/tmp/y.toml"]).unwrap();
        assert_eq!(b.config, Some(PathBuf::from("C:/tmp/y.toml")));
    }

    #[test]
    fn rejects_unknown_and_missing_config_value() {
        assert!(parse(["--bogus"]).is_err());
        assert!(parse(["--config"]).is_err());
        assert!(parse(["--config="]).is_err());
    }

    #[test]
    fn hex_string_formatting() {
        assert_eq!(hex_string(&[0x08, 0x7d, 0x72, 0x02]), "08 7D 72 02");
        assert_eq!(hex_string(&[]), "");
    }
}
