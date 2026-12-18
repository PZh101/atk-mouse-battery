//! ATK A9 Plus (and compatible ATK / VXE Nordic 54 / Compx) battery protocol.
//!
//! # 需要在本机核对的字节偏移
//!
//! 下面所有标着 `待核对` 的常量，都是根据社区抓包整理出的常见值。
//! 不同固件 / 批次（尤其是 A9 Plus 星闪 2.0 NK, PID 0x1224）可能存在差异。
//! 请用本程序的 `--dump-hid` 确认接口，再用 `--debug` 对照十六进制收发报文核对：
//!
//! ```text
//! Nordic 54 协议（usage_page 0xFF05 / usage 0x0001，64 字节报告）：
//!
//! 请求（输出报告，数组下标从 0 开始，[0] 为 report ID）：
//!   [0]        0x08                report ID
//!   [1]        0x7D / 0x7C         帧头：无线 0x7D，有线 0x7C（待核对）
//!   [2]        0x72                命令：读电量（待核对）
//!   [3]        0x02                固定字节（待核对）
//!   [4]        0x00                固定字节（待核对）
//!   [5]        0x01 / 0x00         链路：0x01 = 鼠标挂在接收器/星闪接收器后，
//!                                  0x00 = 数据线直连鼠标本体（待核对）
//!   [6]        0x07                子索引（待核对）
//!   [7]        0x01                固定字节（待核对）
//!   [8..64]    0x00                padding
//!
//! 应答（输入报告）：
//!   [0]        0x08                report ID（与请求一致）
//!   [1]        0x72                命令回显
//!   [2]        0x00                状态/handler：0x00 = 鼠标本人应答；
//!                                  非 0 = 接收器在、鼠标休眠/未应答（待核对）
//!   [5]        0x07                子索引回显
//!   [7]        0..=100            电量百分比（待核对）
//!   [8..9]     u16 LE             电芯电压 mV；用于过滤 0% / 0 mV 占位包（待核对）
//! ```
//!
//! Compx 老协议（usage_page 0xFFB3 / 0xFFB1 / 0xFF02，17 字节报告）：
//!
//! 请求（命令区 16 字节，参考 libatk-rs 的 Command 布局）：
//!   [0]        0x08                report ID
//!   [1]        0x04                CommandId::GetBatteryLevel
//!   [2]        0x00                status
//!   [3..5]     0x00 0x00           EEPROM 地址（此命令不寻址 EEPROM，置 0）
//!   [5]        0x00                data_len
//!   [6..16]    0x00                data（10 字节）
//!   [16]       checksum            = 0x55 - sum(report_id + cmd[0..15])，默认 0x49
//!
//! 应答：
//!   [0]        0x08                report ID
//!   [1]        0x04                命令回显
//!   [2]        0x00                status（待核对：非 0 暂按休眠/未就绪处理）
//!   [6]        0..=100            电量百分比（待核对）
//!   [7]        非 0 = wired       表示插线/充电（待核对）

use super::{
    BatteryProtocol, BatteryState, DecodeResult, LinkType, ProtocolError, Query, QueryMode,
};

/// Report ID shared by both ATK report families.
pub const ATK_REPORT_ID: u8 = 0x08;

/// Nordic 54 output/input report size.
pub const NORDIC_REPORT_LEN: usize = 64;
/// Compx (libatk-rs style) command report size: report ID + 16-byte command.
pub const COMPX_REPORT_LEN: usize = 17;

// ---- Nordic 54 offsets (待用 --debug 核对) ----
const NORDIC_HEADER_WIRELESS: u8 = 0x7D;
const NORDIC_HEADER_WIRED: u8 = 0x7C;
const NORDIC_CMD_OFFSET: usize = 2;
const NORDIC_CMD_BATTERY: u8 = 0x72;
/// 请求里的子索引偏移（待核对）。
const NORDIC_REQ_SUB_OFFSET: usize = 6;
/// 应答里的子索引回显偏移（待核对；参考实现里是 raw[5]，与请求的 [6] 不同）。
const NORDIC_RESP_SUB_OFFSET: usize = 5;
const NORDIC_SUB_BATTERY: u8 = 0x07;
const NORDIC_LINK_OFFSET: usize = 5;
const NORDIC_STATUS_OFFSET: usize = 2;
const NORDIC_PERCENT_OFFSET: usize = 7;
const NORDIC_VOLTAGE_OFFSET: usize = 8;
/// 电压低于该值且电量为 0 时，视为接收器的占位应答（鼠标未应答）。
const PLACEHOLDER_MIN_MV: u16 = 2000;

// ---- Compx offsets (待用 --debug 核对) ----
const COMPX_CMD_OFFSET: usize = 1;
const COMPX_CMD_BATTERY: u8 = 0x04;
const COMPX_STATUS_OFFSET: usize = 2;
const COMPX_PERCENT_OFFSET: usize = 6;
const COMPX_WIRED_OFFSET: usize = 7;

/// Build a Nordic 54 battery query report.
///
/// * `wired == false` -> wireless framing (`[1]=0x7D`, `[5]=0x01`)
/// * `wired == true`  -> direct USB framing (`[1]=0x7C`, `[5]=0x00`)
pub fn build_nordic_query(wired: bool) -> Vec<u8> {
    let mut buf = vec![0u8; NORDIC_REPORT_LEN];
    buf[0] = ATK_REPORT_ID;
    buf[1] = if wired {
        NORDIC_HEADER_WIRED
    } else {
        NORDIC_HEADER_WIRELESS
    };
    buf[NORDIC_CMD_OFFSET] = NORDIC_CMD_BATTERY;
    buf[3] = 0x02; // 待核对: 固定字节
    buf[4] = 0x00; // 待核对: 固定字节
    buf[NORDIC_LINK_OFFSET] = if wired { 0x00 } else { 0x01 };
    buf[NORDIC_REQ_SUB_OFFSET] = NORDIC_SUB_BATTERY;
    buf[7] = 0x01; // 待核对: 固定字节
    buf
}

/// Build a Nordic 54 wired query using the alternate header (`0x7D` even with
/// link selector `0x00`). Some firmware revisions accept only this variant;
/// we try it as the last wired fallback.
pub fn build_nordic_query_compat_wired() -> Vec<u8> {
    let mut buf = build_nordic_query(true);
    buf[1] = NORDIC_HEADER_WIRELESS;
    buf[NORDIC_LINK_OFFSET] = 0x00;
    buf
}

/// Build the 17-byte Compx `GetBatteryLevel` query, including checksum.
pub fn build_compx_query() -> Vec<u8> {
    let mut buf = vec![0u8; COMPX_REPORT_LEN];
    buf[0] = ATK_REPORT_ID;
    buf[COMPX_CMD_OFFSET] = COMPX_CMD_BATTERY;
    // status = 0, EEPROM address = 0x0000, data_len = 0, data = zeros.
    buf[16] = compx_checksum(&buf[..16]);
    buf
}

/// checksum = 0x55 - sum(bytes) (wrapping), where `bytes` include the report ID.
pub fn compx_checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0x55u8.wrapping_sub(sum)
}

/// Nordic 54 / 0x72 protocol implementation (usage page 0xFF05).
#[derive(Debug, Default, Clone, Copy)]
pub struct AtkNordic54;

impl BatteryProtocol for AtkNordic54 {
    fn name(&self) -> &'static str {
        "atk-nordic54"
    }

    fn queries(&self, _link_hint: LinkType) -> Vec<Query> {
        vec![
            Query {
                mode: QueryMode::Wireless,
                bytes: build_nordic_query(false),
            },
            Query {
                mode: QueryMode::Wired,
                bytes: build_nordic_query(true),
            },
            Query {
                mode: QueryMode::Wired,
                bytes: build_nordic_query_compat_wired(),
            },
        ]
    }

    fn decode(
        &self,
        raw: &[u8],
        query: &Query,
        link_hint: LinkType,
    ) -> Result<DecodeResult, ProtocolError> {
        // 最短需要读到 [9] 电压高字节。
        if raw.len() < 10 {
            return Ok(DecodeResult::NotMatching);
        }
        // 待核对: hidapi 返回的报文是否带 report ID；参考实现里 raw[0] == 0x08。
        if raw[0] != ATK_REPORT_ID
            || raw[1] != NORDIC_CMD_BATTERY
            || raw[NORDIC_RESP_SUB_OFFSET] != NORDIC_SUB_BATTERY
        {
            return Ok(DecodeResult::NotMatching);
        }

        // 待核对: 状态字节偏移 [2] 及其非 0 语义（休眠 / 未应答）。
        if raw[NORDIC_STATUS_OFFSET] != 0 {
            return Ok(DecodeResult::Sleeping);
        }

        let percent = raw[NORDIC_PERCENT_OFFSET];
        let voltage_mv =
            u16::from_le_bytes([raw[NORDIC_VOLTAGE_OFFSET], raw[NORDIC_VOLTAGE_OFFSET + 1]]);

        if percent > 100 {
            return Err(ProtocolError::InvalidPercent(percent));
        }

        // 接收器在、鼠标不在时会回 0% / 0 mV 占位数据，绝不能当成真实 0%。
        if percent == 0 && voltage_mv < PLACEHOLDER_MIN_MV {
            return Ok(DecodeResult::Placeholder);
        }

        let state = match query.mode {
            QueryMode::Wireless => BatteryState::Discharging {
                percent,
                link: link_hint,
            },
            QueryMode::Wired => BatteryState::Charging {
                percent: if percent == 0 && voltage_mv >= PLACEHOLDER_MIN_MV {
                    None
                } else {
                    Some(percent)
                },
            },
        };
        Ok(DecodeResult::State(state))
    }
}

/// Compx / legacy 17-byte protocol implementation (usage page 0xFFB3 / 0xFFB1 / 0xFF02).
#[derive(Debug, Default, Clone, Copy)]
pub struct AtkCompx;

impl BatteryProtocol for AtkCompx {
    fn name(&self) -> &'static str {
        "atk-compx"
    }

    fn queries(&self, _link_hint: LinkType) -> Vec<Query> {
        vec![Query {
            mode: QueryMode::Wireless,
            bytes: build_compx_query(),
        }]
    }

    fn decode(
        &self,
        raw: &[u8],
        _query: &Query,
        link_hint: LinkType,
    ) -> Result<DecodeResult, ProtocolError> {
        if raw.len() < 8 {
            return Ok(DecodeResult::NotMatching);
        }
        if raw[0] != ATK_REPORT_ID || raw[COMPX_CMD_OFFSET] != COMPX_CMD_BATTERY {
            return Ok(DecodeResult::NotMatching);
        }
        // 待核对: 回复 status 非 0 的语义；暂时按“设备在但未就绪/休眠”处理。
        if raw[COMPX_STATUS_OFFSET] != 0 {
            return Ok(DecodeResult::Sleeping);
        }
        let percent = raw[COMPX_PERCENT_OFFSET];
        if percent > 100 {
            return Err(ProtocolError::InvalidPercent(percent));
        }
        // 待核对: [7] 非 0 表示插线（充电）。
        let wired = raw[COMPX_WIRED_OFFSET] != 0;
        let state = if wired {
            BatteryState::Charging {
                percent: Some(percent),
            }
        } else {
            BatteryState::Discharging {
                percent,
                link: link_hint,
            }
        };
        Ok(DecodeResult::State(state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nordic_query(mode: QueryMode) -> Query {
        AtkNordic54
            .queries(LinkType::NearLink)
            .into_iter()
            .find(|q| q.mode == mode)
            .unwrap()
    }

    /// Response frame as returned by hidapi (report ID at byte 0).
    fn nordic_response(status: u8, percent: u8, mv: u16) -> Vec<u8> {
        let mut raw = vec![0u8; 64];
        raw[0] = 0x08;
        raw[1] = 0x72;
        raw[2] = status;
        raw[5] = 0x07;
        raw[7] = percent;
        raw[8..10].copy_from_slice(&mv.to_le_bytes());
        raw
    }

    #[test]
    fn nordic_wireless_query_layout() {
        let q = build_nordic_query(false);
        assert_eq!(q.len(), 64);
        assert_eq!(&q[..8], &[0x08, 0x7D, 0x72, 0x02, 0x00, 0x01, 0x07, 0x01]);
        assert!(q[8..].iter().all(|&b| b == 0));
    }

    #[test]
    fn nordic_wired_queries_layout() {
        let q = build_nordic_query(true);
        assert_eq!(&q[..8], &[0x08, 0x7C, 0x72, 0x02, 0x00, 0x00, 0x07, 0x01]);
        let compat = build_nordic_query_compat_wired();
        assert_eq!(
            &compat[..8],
            &[0x08, 0x7D, 0x72, 0x02, 0x00, 0x00, 0x07, 0x01]
        );
    }

    #[test]
    fn nordic_queries_order_wireless_then_wired() {
        let queries = AtkNordic54.queries(LinkType::NearLink);
        assert_eq!(queries.len(), 3);
        assert_eq!(queries[0].mode, QueryMode::Wireless);
        assert_eq!(queries[1].mode, QueryMode::Wired);
        assert_eq!(queries[2].mode, QueryMode::Wired);
    }

    #[test]
    fn nordic_decodes_discharging_with_link() {
        let q = nordic_query(QueryMode::Wireless);
        let raw = nordic_response(0, 78, 3902);
        let out = AtkNordic54.decode(&raw, &q, LinkType::NearLink).unwrap();
        assert_eq!(
            out,
            DecodeResult::State(BatteryState::Discharging {
                percent: 78,
                link: LinkType::NearLink
            })
        );
    }

    #[test]
    fn nordic_decodes_wired_as_charging() {
        let q = nordic_query(QueryMode::Wired);
        let raw = nordic_response(0, 65, 4120);
        let out = AtkNordic54.decode(&raw, &q, LinkType::NearLink).unwrap();
        assert_eq!(
            out,
            DecodeResult::State(BatteryState::Charging { percent: Some(65) })
        );
    }

    #[test]
    fn nordic_status_nonzero_means_sleeping() {
        let q = nordic_query(QueryMode::Wireless);
        let raw = nordic_response(1, 0, 0);
        let out = AtkNordic54.decode(&raw, &q, LinkType::NearLink).unwrap();
        assert_eq!(out, DecodeResult::Sleeping);
    }

    #[test]
    fn nordic_placeholder_zero_is_not_a_real_zero_percent() {
        let q = nordic_query(QueryMode::Wireless);
        let raw = nordic_response(0, 0, 0);
        let out = AtkNordic54.decode(&raw, &q, LinkType::NearLink).unwrap();
        assert_eq!(out, DecodeResult::Placeholder);
    }

    #[test]
    fn nordic_rejects_out_of_range_percent() {
        let q = nordic_query(QueryMode::Wireless);
        let raw = nordic_response(0, 0xFE, 3900);
        let err = AtkNordic54
            .decode(&raw, &q, LinkType::NearLink)
            .unwrap_err();
        assert_eq!(err, ProtocolError::InvalidPercent(0xFE));
    }

    #[test]
    fn nordic_ignores_foreign_reports() {
        let q = nordic_query(QueryMode::Wireless);
        let mut raw = nordic_response(0, 78, 3902);
        raw[1] = 0x71;
        assert_eq!(
            AtkNordic54.decode(&raw, &q, LinkType::NearLink).unwrap(),
            DecodeResult::NotMatching
        );
        assert_eq!(
            AtkNordic54
                .decode(&raw[..6], &q, LinkType::NearLink)
                .unwrap(),
            DecodeResult::NotMatching
        );
    }

    #[test]
    fn compx_query_checksum_matches_reference() {
        let q = build_compx_query();
        assert_eq!(q.len(), 17);
        assert_eq!(q[0], 0x08);
        assert_eq!(q[1], 0x04);
        assert_eq!(q[16], 0x49);
        assert_eq!(compx_checksum(&q[..16]), 0x49);
    }

    #[test]
    fn compx_decodes_discharging_and_charging() {
        let protocol = AtkCompx;
        let query = &protocol.queries(LinkType::Wireless24G)[0];

        let mut raw = vec![0u8; 17];
        raw[0] = 0x08;
        raw[1] = 0x04;
        raw[6] = 55;
        raw[7] = 0;
        assert_eq!(
            protocol.decode(&raw, query, LinkType::Wireless24G).unwrap(),
            DecodeResult::State(BatteryState::Discharging {
                percent: 55,
                link: LinkType::Wireless24G
            })
        );

        raw[6] = 55;
        raw[7] = 1;
        assert_eq!(
            protocol.decode(&raw, query, LinkType::Wireless24G).unwrap(),
            DecodeResult::State(BatteryState::Charging { percent: Some(55) })
        );

        raw[2] = 0x01;
        assert_eq!(
            protocol.decode(&raw, query, LinkType::Wireless24G).unwrap(),
            DecodeResult::Sleeping
        );
    }
}
