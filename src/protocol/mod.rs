//! Device-independent battery protocol abstraction.

pub mod atk_a9;

use std::fmt;

/// Physical link the mouse is currently using.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkType {
    /// 星闪 (NearLink) link.
    NearLink,
    /// Proprietary 2.4G link.
    Wireless24G,
    Unknown,
}

impl LinkType {
    /// Chinese label used in the tray tooltip.
    pub fn label(self) -> &'static str {
        match self {
            LinkType::NearLink => "星闪",
            LinkType::Wireless24G => "2.4G",
            LinkType::Unknown => "未知链路",
        }
    }

    /// Parse the `link` field from the config file.
    pub fn from_config_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "nearlink" | "星闪" | "nk" => Some(LinkType::NearLink),
            "2.4g" | "24g" | "wireless24g" | "wireless" => Some(LinkType::Wireless24G),
            "unknown" | "auto" => Some(LinkType::Unknown),
            _ => None,
        }
    }
}

/// High-level battery state exposed to the tray UI and the state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatteryState {
    Discharging { percent: u8, link: LinkType },
    Charging { percent: Option<u8> },
    Sleeping { last_percent: Option<u8> },
    Offline,
    Error(String),
}

impl BatteryState {
    #[cfg(test)]
    pub fn percent(&self) -> Option<u8> {
        match self {
            BatteryState::Discharging { percent, .. } => Some(*percent),
            BatteryState::Charging { percent } => *percent,
            BatteryState::Sleeping { last_percent } => *last_percent,
            BatteryState::Offline | BatteryState::Error(_) => None,
        }
    }

    pub fn is_online(&self) -> bool {
        matches!(
            self,
            BatteryState::Discharging { .. } | BatteryState::Charging { .. }
        )
    }
}

impl fmt::Display for BatteryState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BatteryState::Discharging { percent, link } => {
                write!(f, "放电中 {}% ({})", percent, link.label())
            }
            BatteryState::Charging { percent: Some(p) } => write!(f, "充电中 {}%", p),
            BatteryState::Charging { percent: None } => write!(f, "充电中"),
            BatteryState::Sleeping {
                last_percent: Some(p),
            } => write!(f, "休眠中 (上次 {}%)", p),
            BatteryState::Sleeping { last_percent: None } => write!(f, "休眠中"),
            BatteryState::Offline => write!(f, "离线"),
            BatteryState::Error(e) => write!(f, "错误: {}", e),
        }
    }
}

/// Which physical link a request is addressed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryMode {
    /// Mouse behind the wireless receiver / dongle.
    Wireless,
    /// Mouse directly attached over USB data cable (charging).
    Wired,
}

/// A ready-to-send HID report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub mode: QueryMode,
    pub bytes: Vec<u8>,
}

/// Result of decoding one HID input report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeResult {
    /// A real, usable battery reading.
    State(BatteryState),
    /// The device answered, but reports the mouse as asleep / absent behind
    /// the receiver.
    Sleeping,
    /// The receiver answered with a 0% / 0 mV placeholder.
    Placeholder,
    /// This report does not belong to the issued query.
    NotMatching,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    InvalidPercent(u8),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtocolError::InvalidPercent(p) => write!(f, "协议返回了非法电量值: {}", p),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// A device protocol: knows how to build the query reports and how to decode
/// a report read back from the HID interface.
pub trait BatteryProtocol: Send + Sync {
    /// Short identifier used in diagnostics.
    fn name(&self) -> &'static str;

    /// Queries to try in order for one battery probe.
    fn queries(&self, link_hint: LinkType) -> Vec<Query>;

    /// Decode one raw HID input report (including the report-ID byte as
    /// returned by `hidapi`).
    fn decode(
        &self,
        raw: &[u8],
        query: &Query,
        link_hint: LinkType,
    ) -> Result<DecodeResult, ProtocolError>;
}

/// Pick the protocol implementation based on the vendor-defined HID interface.
///
/// Only vendor usage `0x0001` is accepted. Standard keyboard / mouse
/// collections (`usage_page == 0x0001`) are *never* mapped to a protocol so
/// they can never be opened by this app.
pub fn protocol_for_interface(usage_page: u16, usage: u16) -> Option<Box<dyn BatteryProtocol>> {
    if usage_page == 0x0001 {
        // 标准键鼠接口：0x0001:0x0002 (Mouse) / 0x0001:0x0006 (Keyboard) 等，严禁使用。
        return None;
    }
    match (usage_page, usage) {
        // A9 Plus 2.0 NK（星闪）/ Nordic 54 系列：64 字节报告，0x72 命令。
        (0xFF05, 0x0001) => Some(Box::new(atk_a9::AtkNordic54)),
        // 老款 ATK / VXE / Compx 协议：17 字节 0x04 GetBatteryLevel 命令。
        // 0xFF02 接口在社区抓包中通常是 usage 0x0002；
        // 0xFFB3 / 0xFFB1 参考信息里是 usage 0x0001，这里两者都兼容。
        (0xFF02, 0x0001 | 0x0002) | (0xFFB1 | 0xFFB3, 0x0001) => Some(Box::new(atk_a9::AtkCompx)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_standard_keyboard_mouse_interfaces() {
        assert!(protocol_for_interface(0x0001, 0x0002).is_none());
        assert!(protocol_for_interface(0x0001, 0x0006).is_none());
        assert!(protocol_for_interface(0x0001, 0x0001).is_none());
    }

    #[test]
    fn maps_known_atk_vendor_pages() {
        assert_eq!(
            protocol_for_interface(0xFF05, 0x0001).unwrap().name(),
            "atk-nordic54"
        );
        assert_eq!(
            protocol_for_interface(0xFFB3, 0x0001).unwrap().name(),
            "atk-compx"
        );
        assert_eq!(
            protocol_for_interface(0xFFB1, 0x0001).unwrap().name(),
            "atk-compx"
        );
        assert!(protocol_for_interface(0xFF05, 0x0002).is_none());
        assert_eq!(
            protocol_for_interface(0xFF02, 0x0002).unwrap().name(),
            "atk-compx"
        );
    }

    #[test]
    fn link_type_labels_and_parsing() {
        assert_eq!(LinkType::NearLink.label(), "星闪");
        assert_eq!(LinkType::Wireless24G.label(), "2.4G");
        assert_eq!(
            LinkType::from_config_str("nearlink"),
            Some(LinkType::NearLink)
        );
        assert_eq!(
            LinkType::from_config_str("2.4G"),
            Some(LinkType::Wireless24G)
        );
        assert_eq!(LinkType::from_config_str("nope"), None);
    }
}
