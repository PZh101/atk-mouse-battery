//! Configuration loading, defaults and interface-safety rules.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::protocol::LinkType;

/// ATK vendor ID (used to show every ATK interface in `--dump-hid`).
pub const ATK_VENDOR_ID: u16 = 0x373B;

/// A `u16` that serializes as a readable hex string ("0xFF05") and accepts
/// either a string or a TOML integer when deserializing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HexU16(pub u16);

impl fmt::Display for HexU16 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:04X}", self.0)
    }
}

impl Serialize for HexU16 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("0x{:04X}", self.0))
    }
}

impl<'de> Deserialize<'de> for HexU16 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_hex_u16(deserializer).map(HexU16)
    }
}

pub fn serialize_hex_u16<S: Serializer>(value: &u16, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format!("0x{:04X}", value))
}

pub fn deserialize_hex_u16<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u16, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Int(u16),
        Str(String),
    }
    match Raw::deserialize(deserializer)? {
        Raw::Int(v) => Ok(v),
        Raw::Str(s) => parse_hex_u16(&s).map_err(serde::de::Error::custom),
    }
}

/// Parse "0x373B" / "373B" style hexadecimal strings.
pub fn parse_hex_u16(input: &str) -> Result<u16, String> {
    let trimmed = input.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty() {
        return Err(format!("无效的十六进制数: {:?}", input));
    }
    u16::from_str_radix(hex, 16).map_err(|_| format!("无效的十六进制数: {:?}", input))
}

/// One whitelisted mouse / receiver PID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    #[serde(with = "serde_hex_u16")]
    pub vid: u16,
    #[serde(with = "serde_hex_u16")]
    pub pid: u16,
    #[serde(default = "default_target_name")]
    pub name: String,
    /// Link label when the device answers: "nearlink" / "2.4g" / "unknown".
    #[serde(default = "default_link")]
    pub link: String,
}

mod serde_hex_u16 {
    pub use super::{deserialize_hex_u16 as deserialize, serialize_hex_u16 as serialize};
}

fn default_target_name() -> String {
    "ATK A9 Plus".to_string()
}

fn default_link() -> String {
    "nearlink".to_string()
}

impl Target {
    pub fn link_type(&self) -> LinkType {
        LinkType::from_config_str(&self.link).unwrap_or(LinkType::Unknown)
    }

    pub fn display(&self) -> String {
        format!(
            "{} (VID=0x{:04X} PID=0x{:04X}, link={})",
            self.name, self.vid, self.pid, self.link
        )
    }
}

fn default_targets() -> Vec<Target> {
    vec![
        Target {
            vid: 0x373B,
            pid: 0x1224,
            name: default_target_name(),
            link: default_link(),
        },
        // 本机实测到的 ATK "Nearlink Mouse Dongle"（产品字符串如此，usage 0xFF02:0x0002）。
        Target {
            vid: 0x373B,
            pid: 0x10C9,
            name: default_target_name(),
            link: default_link(),
        },
    ]
}

fn default_usage_page_priority() -> Vec<HexU16> {
    vec![
        HexU16(0xFF05),
        HexU16(0xFF02),
        HexU16(0xFFB3),
        HexU16(0xFFB1),
    ]
}

const fn default_poll_interval_secs() -> u64 {
    60
}
const fn default_transient_interval_secs() -> u64 {
    3
}
const fn default_max_backoff_secs() -> u64 {
    30
}
const fn default_read_timeout_ms() -> i32 {
    200
}
const fn default_read_attempts() -> u32 {
    4
}
const fn default_write_delay_ms() -> u64 {
    60
}
const fn default_open_retries() -> u32 {
    2
}
const fn default_open_retry_delay_ms() -> u64 {
    150
}
const fn default_max_timeouts_before_sleep() -> u32 {
    3
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// Whitelisted VID/PID pairs. Different batches, 2.4G vs NearLink, and the
    /// wired mouse body may enumerate with different PIDs — add them here.
    #[serde(default = "default_targets")]
    pub targets: Vec<Target>,

    /// Vendor HID usage pages to probe, in priority order.
    #[serde(default = "default_usage_page_priority")]
    pub usage_page_priority: Vec<HexU16>,

    /// Normal polling interval while discharging.
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,

    /// Fast polling interval while charging / sleeping / reconnecting.
    #[serde(default = "default_transient_interval_secs")]
    pub transient_interval_secs: u64,

    /// Upper bound of exponential reconnect backoff.
    #[serde(default = "default_max_backoff_secs")]
    pub max_backoff_secs: u64,

    /// Per-read timeout passed to hidapi.
    #[serde(default = "default_read_timeout_ms")]
    pub read_timeout_ms: i32,

    /// How many `read_timeout` calls per query before giving up.
    #[serde(default = "default_read_attempts")]
    pub read_attempts: u32,

    /// Short delay between write and read (receiver needs a few ms to answer).
    #[serde(default = "default_write_delay_ms")]
    pub write_delay_ms: u64,

    /// Retry count when opening an interface that is momentarily held by the ATK driver.
    #[serde(default = "default_open_retries")]
    pub open_retries: u32,

    /// Delay between open retries.
    #[serde(default = "default_open_retry_delay_ms")]
    pub open_retry_delay_ms: u64,

    /// Consecutive read timeouts tolerated before showing "Sleeping" instead of
    /// preserving the previous valid reading.
    #[serde(default = "default_max_timeouts_before_sleep")]
    pub max_timeouts_before_sleep: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            targets: default_targets(),
            usage_page_priority: default_usage_page_priority(),
            poll_interval_secs: default_poll_interval_secs(),
            transient_interval_secs: default_transient_interval_secs(),
            max_backoff_secs: default_max_backoff_secs(),
            read_timeout_ms: default_read_timeout_ms(),
            read_attempts: default_read_attempts(),
            write_delay_ms: default_write_delay_ms(),
            open_retries: default_open_retries(),
            open_retry_delay_ms: default_open_retry_delay_ms(),
            max_timeouts_before_sleep: default_max_timeouts_before_sleep(),
        }
    }
}

impl Config {
    /// Clamp intervals / retry counts into safe ranges.
    pub fn sanitized(mut self) -> Self {
        self.poll_interval_secs = self.poll_interval_secs.clamp(5, 3600);
        self.transient_interval_secs = self.transient_interval_secs.clamp(1, 600);
        self.max_backoff_secs = self
            .max_backoff_secs
            .clamp(self.transient_interval_secs, 3600);
        self.read_timeout_ms = self.read_timeout_ms.clamp(50, 5000);
        self.read_attempts = self.read_attempts.clamp(1, 10);
        self.write_delay_ms = self.write_delay_ms.min(2000);
        self.open_retries = self.open_retries.min(10);
        self.open_retry_delay_ms = self.open_retry_delay_ms.min(5000);
        self.max_timeouts_before_sleep = self.max_timeouts_before_sleep.clamp(1, 10);
        // Deduplicate usage pages while preserving order.
        let mut seen = Vec::new();
        self.usage_page_priority.retain(|p| {
            if seen.contains(&p.0) {
                false
            } else {
                seen.push(p.0);
                true
            }
        });
        self
    }

    pub fn target_for(&self, vid: u16, pid: u16) -> Option<&Target> {
        self.targets.iter().find(|t| t.vid == vid && t.pid == pid)
    }

    pub fn is_whitelisted(&self, vid: u16, pid: u16) -> bool {
        self.target_for(vid, pid).is_some()
    }

    /// Standard keyboard / mouse interfaces must never be opened.
    ///
    /// `0x0001` is the HID Generic Desktop usage page; it contains
    /// `0x0001:0x0002` (Mouse) and `0x0001:0x0006` (Keyboard), which are
    /// handled by Windows / the ATK driver. This program only ever talks to
    /// vendor-defined interfaces.
    pub fn is_forbidden_interface(&self, usage_page: u16, usage: u16) -> bool {
        usage_page == 0x0001 || (usage_page == 0x0000 && matches!(usage, 0x0001 | 0x0002 | 0x0006))
    }

    /// Priority index of a usage page; `None` means "not probed at all".
    pub fn usage_page_priority(&self, usage_page: u16) -> Option<usize> {
        self.usage_page_priority
            .iter()
            .position(|p| p.0 == usage_page)
    }

    pub fn default_tooltip_name(&self) -> String {
        self.targets
            .first()
            .map(|t| t.name.clone())
            .unwrap_or_else(|| "ATK A9 Plus".to_string())
    }
}

/// Default config file text (written on first run). Keep in sync with
/// `Config::default()` — a unit test checks this.
pub const DEFAULT_CONFIG_TEMPLATE: &str = r#"# ATK A9 Plus 电量托盘配置
# vid / pid / usage page 支持 "0x373B" 这样的十六进制字符串，也可以直接写 TOML 整数。

# 目标设备白名单。
# 不同批次、2.4G 与星闪模式下的 PID 可能不同；插上数据线后鼠标本体也可能以另一个 PID 枚举。
# 先用 `atk-mouse-battery.exe --dump-hid` 查看本机实际枚举出的 VID/PID，再在这里追加。
targets = [
    { vid = "0x373B", pid = "0x1224", name = "ATK A9 Plus", link = "nearlink" },
    # 本机 --dump-hid 实测：ATK "Nearlink Mouse Dongle"（0xFF02:0x0002）
    { vid = "0x373B", pid = "0x10C9", name = "ATK A9 Plus", link = "nearlink" },
    # { vid = "0x373B", pid = "0xXXXX", name = "ATK A9 Plus (2.4G)", link = "2.4g" },
    # { vid = "0x373B", pid = "0xXXXX", name = "ATK A9 Plus (有线)", link = "unknown" },
]

# 厂商自定义 HID usage page 优先级：电量接口 0xFF05 最优先。
# 0xFF05 = Nordic 54 (0x72 命令)；0xFF02 / 0xFFB3 / 0xFFB1 = 老款 Compx (0x04 命令)。
usage_page_priority = ["0xFF05", "0xFF02", "0xFFB3", "0xFFB1"]

# 常规轮询间隔（秒）——放电状态使用
poll_interval_secs = 60
# 瞬态轮询间隔（秒）——充电 / 休眠 / 重连时使用
transient_interval_secs = 3
# 重连退避上限（秒）
max_backoff_secs = 30

# HID 读超时（毫秒）、每次查询最多读几次
read_timeout_ms = 200
read_attempts = 4
# 写入后等待接收器回包的毫秒数
write_delay_ms = 60
# 接口被 ATK 驱动短暂占用时的重试次数与间隔
open_retries = 2
open_retry_delay_ms = 150
# 连续读取超时多少次后，把界面从“保留上次值”切换为“休眠”
max_timeouts_before_sleep = 3
"#;

/// Resolve the config path: explicit override > `ATK_MOUSE_BATTERY_CONFIG` env
/// var > `%APPDATA%\ATK Mouse Battery\config.toml`.
pub fn config_path(override_path: Option<&Path>) -> PathBuf {
    if let Some(p) = override_path {
        return p.to_path_buf();
    }
    if let Some(p) = std::env::var_os("ATK_MOUSE_BATTERY_CONFIG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    base.join("ATK Mouse Battery").join("config.toml")
}

/// Create the config file with the default template if missing.
pub fn ensure_config_file(path: &Path) -> io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, DEFAULT_CONFIG_TEMPLATE)
}

/// Load config. Never panics: on any read/parse error, returns defaults together
/// with an error message suitable for diagnostics.
pub fn load_config(override_path: Option<&Path>) -> (Config, PathBuf, Option<String>) {
    let path = config_path(override_path);
    let mut error = None;
    if let Err(e) = ensure_config_file(&path) {
        error = Some(format!("无法创建默认配置文件 {}: {}", path.display(), e));
    }
    let config = if error.is_none() {
        match fs::read_to_string(&path) {
            Ok(text) => match toml::from_str::<Config>(&text) {
                Ok(cfg) => cfg.sanitized(),
                Err(e) => {
                    error = Some(format!("配置文件解析失败，已使用内置默认值: {}", e));
                    Config::default()
                }
            },
            Err(e) => {
                error = Some(format!("读取配置文件失败，已使用内置默认值: {}", e));
                Config::default()
            }
        }
    } else {
        Config::default()
    };
    (config, path, error)
}

/// Force a parse of the built-in template (used by tests and to keep the
/// template and defaults aligned).
#[cfg(test)]
pub fn parse_template() -> Result<Config, toml::de::Error> {
    toml::from_str::<Config>(DEFAULT_CONFIG_TEMPLATE).map(Config::sanitized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_template_matches_builtin_defaults() {
        let parsed = parse_template().unwrap();
        assert_eq!(parsed, Config::default());
    }

    #[test]
    fn default_target_contains_known_a9_plus_nearlink_pid() {
        let cfg = Config::default();
        let t = cfg.target_for(0x373B, 0x1224).unwrap();
        assert_eq!(t.name, "ATK A9 Plus");
        assert_eq!(t.link_type(), LinkType::NearLink);
        assert!(cfg.is_whitelisted(0x373B, 0x1224));
        assert!(!cfg.is_whitelisted(0x373B, 0x1264));
    }

    #[test]
    fn hex_u16_accepts_string_and_int() {
        let cfg: Config = toml::from_str(
            r#"
            targets = [
                { vid = "0x373B", pid = 0x1224, name = "A", link = "2.4g" },
                { vid = 0x373B, pid = "1225", name = "B", link = "unknown" },
            ]
            usage_page_priority = ["0xFF05", 0xFFB3]
            "#,
        )
        .unwrap();
        assert_eq!(cfg.targets[0].vid, 0x373B);
        assert_eq!(cfg.targets[0].pid, 0x1224);
        assert_eq!(cfg.targets[0].link_type(), LinkType::Wireless24G);
        assert_eq!(cfg.targets[1].pid, 0x1225);
        assert_eq!(cfg.usage_page_priority[0], HexU16(0xFF05));
        assert_eq!(cfg.usage_page_priority[1], HexU16(0xFFB3));
        assert_eq!(parse_hex_u16("0xFF05"), Ok(0xFF05));
        assert!(parse_hex_u16("xyz").is_err());
    }

    #[test]
    fn standard_keyboard_and_mouse_interfaces_are_forbidden() {
        let cfg = Config::default();
        assert!(cfg.is_forbidden_interface(0x0001, 0x0002)); // Mouse
        assert!(cfg.is_forbidden_interface(0x0001, 0x0006)); // Keyboard
        assert!(cfg.is_forbidden_interface(0x0001, 0x0001));
        assert!(!cfg.is_forbidden_interface(0xFF05, 0x0001));
        assert!(!cfg.is_forbidden_interface(0xFFB3, 0x0001));
    }

    #[test]
    fn sanitize_clamps_bad_values_and_dedups_usage_pages() {
        let cfg = Config {
            poll_interval_secs: 0,
            transient_interval_secs: 0,
            max_backoff_secs: 0,
            read_timeout_ms: 1,
            read_attempts: 0,
            max_timeouts_before_sleep: 0,
            usage_page_priority: vec![HexU16(0xFF05), HexU16(0xFF05), HexU16(0xFFB1)],
            ..Default::default()
        }
        .sanitized();
        assert_eq!(cfg.poll_interval_secs, 5);
        assert_eq!(cfg.transient_interval_secs, 1);
        assert_eq!(cfg.max_backoff_secs, 1);
        assert_eq!(cfg.read_timeout_ms, 50);
        assert_eq!(cfg.read_attempts, 1);
        assert_eq!(cfg.max_timeouts_before_sleep, 1);
        assert_eq!(cfg.usage_page_priority.len(), 2);
        assert_eq!(cfg.usage_page_priority(0xFF05), Some(0));
        assert_eq!(cfg.usage_page_priority(0xFFB1), Some(1));
        assert_eq!(cfg.usage_page_priority(0xFF02), None);
    }

    #[test]
    fn invalid_toml_returns_defaults_with_error() {
        let tmp = std::env::temp_dir().join(format!(
            "atk-mouse-battery-test-{}.toml",
            std::process::id()
        ));
        std::fs::write(&tmp, "this is not toml = [").unwrap();
        let (cfg, path, err) = load_config(Some(&tmp));
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(path, tmp);
        assert!(err.is_some());
        assert_eq!(cfg, Config::default());
    }
}
