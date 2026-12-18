//! Background polling, probe logic and the battery state machine.

use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hidapi::HidApi;

use crate::cli::{hex_string, log_debug, log_hex};
use crate::config::{Config, ATK_VENDOR_ID};
use crate::hid::transport::{open_interface, HidDeviceInfo, HidTransport, TransportError};
use crate::protocol::{
    protocol_for_interface, BatteryProtocol, BatteryState, DecodeResult, LinkType,
};

/// Result of one low-level probe, before state-machine caching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// Valid reading (Discharging or Charging).
    Reading(BatteryState),
    /// Device answered but the mouse is asleep / not answering behind the receiver.
    Sleeping,
    /// No complete report arrived before the read timeout.
    Timeout,
    /// No whitelisted interface / device present.
    DeviceAbsent,
    /// Interface exists but could not be opened because another process holds it.
    Busy(String),
    /// Other HID / protocol error.
    Error(String),
}

/// Timing knobs extracted from `Config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryTiming {
    pub read_timeout_ms: i32,
    pub read_attempts: u32,
    pub write_delay_ms: u64,
}

impl QueryTiming {
    pub fn from_config(config: &Config) -> Self {
        Self {
            read_timeout_ms: config.read_timeout_ms,
            read_attempts: config.read_attempts,
            write_delay_ms: config.write_delay_ms,
        }
    }
}

/// Full result of a probe, including diagnostic details.
#[derive(Debug, Clone)]
pub struct ProbeReport {
    pub outcome: ProbeOutcome,
    pub device: Option<String>,
    pub protocol: Option<String>,
    pub target_name: Option<String>,
    pub raw: Option<Vec<u8>>,
    pub note: Option<String>,
}

impl ProbeReport {
    fn new(outcome: ProbeOutcome) -> Self {
        Self {
            outcome,
            device: None,
            protocol: None,
            target_name: None,
            raw: None,
            note: None,
        }
    }
}

struct Candidate {
    info: HidDeviceInfo,
    protocol: Box<dyn BatteryProtocol>,
    link_hint: LinkType,
    target_name: String,
    priority: usize,
}

fn infer_link_type(configured: LinkType, product: Option<&str>) -> LinkType {
    if configured != LinkType::Unknown {
        return configured;
    }
    let lower = product.unwrap_or("").to_ascii_lowercase();
    if lower.contains("nearlink") || lower.contains("nk") || lower.contains("星闪") {
        LinkType::NearLink
    } else if lower.contains("2.4g") || lower.contains("24g") {
        LinkType::Wireless24G
    } else {
        LinkType::Unknown
    }
}

/// Filter and prioritize HID interfaces.
///
/// Safety rules:
/// * VID/PID must be in the config whitelist;
/// * standard keyboard/mouse interfaces (`usage_page == 0x0001`) are skipped;
/// * only known vendor usage pages (`usage_page_priority` + protocol mapping) are kept.
fn select_candidates(devices: &[HidDeviceInfo], config: &Config) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    for dev in devices {
        if !config.is_whitelisted(dev.vid, dev.pid) {
            continue;
        }
        let target = match config.target_for(dev.vid, dev.pid) {
            Some(t) => t,
            None => continue,
        };
        if config.is_forbidden_interface(dev.usage_page, dev.usage) {
            log_debug(&format!(
                "skip forbidden standard interface: {}",
                dev.short()
            ));
            continue;
        }
        let priority = match config.usage_page_priority(dev.usage_page) {
            Some(p) => p,
            None => continue,
        };
        let protocol = match protocol_for_interface(dev.usage_page, dev.usage) {
            Some(p) => p,
            None => continue,
        };
        let link_hint = infer_link_type(target.link_type(), dev.product_string.as_deref());
        out.push(Candidate {
            info: dev.clone(),
            protocol,
            link_hint,
            target_name: target.name.clone(),
            priority,
        });
    }
    out.sort_by(|a, b| {
        (
            a.priority,
            a.info.interface_number,
            a.info.path_string.as_str(),
        )
            .cmp(&(
                b.priority,
                b.info.interface_number,
                b.info.path_string.as_str(),
            ))
    });
    out
}

fn unmatched_note(devices: &[HidDeviceInfo], config: &Config) -> Option<String> {
    if devices.is_empty() {
        return Some("未枚举到任何 HID 设备".to_string());
    }
    let mut seen: Vec<String> = Vec::new();
    for dev in devices {
        let same_vendor =
            dev.vid == ATK_VENDOR_ID || config.targets.iter().any(|t| t.vid == dev.vid);
        if same_vendor {
            let line = format!(
                "{} product={:?}",
                dev.short(),
                dev.product_string.as_deref().unwrap_or("")
            );
            if !seen.contains(&line) {
                seen.push(line);
            }
        }
    }
    if seen.is_empty() {
        None
    } else {
        seen.truncate(8);
        Some(format!(
            "发现厂商设备但未被白名单/usage page 规则匹配（用 --dump-hid 查看并把 PID 加入 config）: {}",
            seen.join(" | ")
        ))
    }
}

fn log_query_result(outcome: &ProbeOutcome, raw: &Option<Vec<u8>>) {
    if !crate::cli::debug_enabled() {
        return;
    }
    if let Some(bytes) = raw {
        log_debug(&format!("raw response: {}", hex_string(bytes)));
    }
    log_debug(&format!("probe outcome: {:?}", outcome));
}

/// Send the protocol's queries over a transport and decode responses.
///
/// Generic over `HidTransport`, so this is exactly what the mock transport
/// tests exercise. Timeouts / errors are returned as errors and never as 0%.
pub fn query_transport(
    transport: &mut dyn HidTransport,
    protocol: &dyn BatteryProtocol,
    link_hint: LinkType,
    timing: QueryTiming,
) -> (ProbeOutcome, Option<Vec<u8>>) {
    let queries = protocol.queries(link_hint);
    let mut saw_sleeping = false;
    let mut saw_placeholder = false;
    let mut last_error: Option<String> = None;
    let mut last_raw: Option<Vec<u8>> = None;

    for query in &queries {
        log_debug(&format!(
            "query {} mode={:?} link_hint={:?}",
            protocol.name(),
            query.mode,
            link_hint
        ));
        log_hex("TX", &query.bytes);
        match transport.write(&query.bytes) {
            Ok(n) => log_debug(&format!("write ok: {} bytes", n)),
            Err(TransportError::InterfaceBusy(msg)) => return (ProbeOutcome::Busy(msg), last_raw),
            Err(TransportError::DeviceNotFound) => return (ProbeOutcome::DeviceAbsent, last_raw),
            Err(TransportError::Timeout) => {
                continue;
            }
            Err(TransportError::Io(msg)) => {
                last_error = Some(msg);
                continue;
            }
        }

        if timing.write_delay_ms > 0 {
            thread::sleep(Duration::from_millis(timing.write_delay_ms));
        }

        for _ in 0..timing.read_attempts {
            let mut buf = [0u8; 64];
            match transport.read(&mut buf, timing.read_timeout_ms) {
                Ok(n) => {
                    let raw = &buf[..n];
                    log_hex("RX", raw);
                    last_raw = Some(raw.to_vec());
                    match protocol.decode(raw, query, link_hint) {
                        Ok(DecodeResult::State(state)) => {
                            let outcome = ProbeOutcome::Reading(state);
                            log_query_result(&outcome, &last_raw);
                            return (outcome, last_raw);
                        }
                        Ok(DecodeResult::Sleeping) => {
                            saw_sleeping = true;
                            break;
                        }
                        Ok(DecodeResult::Placeholder) => {
                            saw_placeholder = true;
                            break;
                        }
                        Ok(DecodeResult::NotMatching) => {
                            // Could be another report (e.g. mouse movement); keep reading.
                            continue;
                        }
                        Err(e) => {
                            last_error = Some(e.to_string());
                            break;
                        }
                    }
                }
                Err(TransportError::Timeout) => {
                    continue;
                }
                Err(TransportError::InterfaceBusy(msg)) => {
                    return (ProbeOutcome::Busy(msg), last_raw)
                }
                Err(TransportError::DeviceNotFound) => {
                    return (ProbeOutcome::DeviceAbsent, last_raw)
                }
                Err(TransportError::Io(msg)) => {
                    last_error = Some(msg);
                    break;
                }
            }
        }
    }

    let outcome = if saw_sleeping || saw_placeholder {
        // 只要有设备应答“休眠/占位”，就说明设备存在但鼠标未给出真实电量。
        ProbeOutcome::Sleeping
    } else if let Some(err) = last_error {
        ProbeOutcome::Error(err)
    } else {
        ProbeOutcome::Timeout
    };
    log_query_result(&outcome, &last_raw);
    (outcome, last_raw)
}

/// Full device probe: enumerate, filter, open one interface at a time, query,
/// and release the interface immediately afterwards.
pub fn probe_device(config: &Config) -> ProbeReport {
    let api = match HidApi::new() {
        Ok(api) => api,
        Err(e) => {
            return ProbeReport::new(ProbeOutcome::Error(format!("hidapi 初始化失败: {}", e)))
        }
    };
    let devices: Vec<HidDeviceInfo> = api.device_list().map(HidDeviceInfo::from).collect();
    log_debug(&format!("enumerated {} HID interfaces", devices.len()));

    let candidates = select_candidates(&devices, config);
    if candidates.is_empty() {
        let mut report = ProbeReport::new(ProbeOutcome::DeviceAbsent);
        report.note = unmatched_note(&devices, config);
        return report;
    }

    let timing = QueryTiming::from_config(config);
    let mut last_busy: Option<String> = None;
    let mut last_error: Option<String> = None;
    let mut last_note: Option<String> = None;

    for cand in candidates {
        log_debug(&format!(
            "candidate interface: {} protocol={} link_hint={:?}",
            cand.info.detail(),
            cand.protocol.name(),
            cand.link_hint
        ));

        let mut opened = None;
        for attempt in 0..=config.open_retries {
            if attempt > 0 && config.open_retry_delay_ms > 0 {
                thread::sleep(Duration::from_millis(config.open_retry_delay_ms));
            }
            match open_interface(&cand.info, &api) {
                Ok(handle) => {
                    opened = Some(handle);
                    break;
                }
                Err(TransportError::InterfaceBusy(msg)) => {
                    log_debug(&format!(
                        "open busy (attempt {}/{}): {}",
                        attempt + 1,
                        config.open_retries + 1,
                        msg
                    ));
                    last_busy = Some(msg);
                    continue;
                }
                Err(TransportError::DeviceNotFound) => {
                    last_note = Some("打开接口时设备已移除".to_string());
                    break;
                }
                Err(e) => {
                    last_error = Some(e.to_string());
                    break;
                }
            }
        }

        let mut handle = match opened {
            Some(h) => h,
            None => continue,
        };

        // One file-name/out handle is held only for the duration of this probe.
        let (outcome, raw) =
            query_transport(&mut handle, cand.protocol.as_ref(), cand.link_hint, timing);
        // Explicitly drop before returning so the ATK driver can access the interface.
        drop(handle);

        let report = ProbeReport {
            outcome: outcome.clone(),
            device: Some(cand.info.short()),
            protocol: Some(cand.protocol.name().to_string()),
            target_name: Some(cand.target_name),
            raw,
            note: None,
        };

        match &outcome {
            // A real answer (or an explicit "mouse asleep" answer) is final.
            ProbeOutcome::Reading(_) | ProbeOutcome::Sleeping => return report,
            // Otherwise remember this interface's failure and try the next
            // candidate: another collection on the same interface may be the
            // one that accepts output reports.
            ProbeOutcome::Busy(msg) => last_busy = Some(msg.clone()),
            ProbeOutcome::Error(msg) => last_error = Some(msg.clone()),
            ProbeOutcome::Timeout | ProbeOutcome::DeviceAbsent => {}
        }
        if matches!(outcome, ProbeOutcome::Timeout) {
            last_note = Some("候选接口均无响应（读取超时）".to_string());
        }
    }

    let outcome = if let Some(msg) = last_busy {
        ProbeOutcome::Busy(msg)
    } else if let Some(msg) = last_error {
        ProbeOutcome::Error(msg)
    } else if last_note
        .as_deref()
        .map(|n| n.contains("超时"))
        .unwrap_or(false)
    {
        ProbeOutcome::Timeout
    } else {
        ProbeOutcome::DeviceAbsent
    };
    ProbeReport {
        outcome,
        device: None,
        protocol: None,
        target_name: None,
        raw: None,
        note: last_note.or_else(|| Some("所有候选接口均无法打开或没有响应".to_string())),
    }
}

/// Battery state machine: caches the last valid reading, preserves it on
/// transient timeouts / busy interfaces, and computes the next poll interval.
#[derive(Debug, Clone)]
pub struct StateTracker {
    poll_interval: Duration,
    transient_interval: Duration,
    max_backoff: Duration,
    max_timeouts_before_sleep: u32,
    last_percent: Option<u8>,
    state: BatteryState,
    failures: u32,
    timeouts: u32,
}

impl StateTracker {
    pub fn from_config(config: &Config) -> Self {
        Self::new(
            Duration::from_secs(config.poll_interval_secs),
            Duration::from_secs(config.transient_interval_secs),
            Duration::from_secs(config.max_backoff_secs),
            config.max_timeouts_before_sleep,
        )
    }

    pub fn new(
        poll_interval: Duration,
        transient_interval: Duration,
        max_backoff: Duration,
        max_timeouts_before_sleep: u32,
    ) -> Self {
        Self {
            poll_interval,
            transient_interval,
            max_backoff,
            max_timeouts_before_sleep,
            last_percent: None,
            state: BatteryState::Offline,
            failures: 0,
            timeouts: 0,
        }
    }

    #[cfg(test)]
    pub fn last_percent(&self) -> Option<u8> {
        self.last_percent
    }

    /// Apply one probe outcome and return the new UI state.
    pub fn apply(&mut self, outcome: ProbeOutcome) -> BatteryState {
        match outcome {
            ProbeOutcome::Reading(state) => {
                match &state {
                    BatteryState::Discharging { percent, .. } => {
                        self.last_percent = Some(*percent);
                    }
                    BatteryState::Charging { percent: Some(p) } => {
                        self.last_percent = Some(*p);
                    }
                    BatteryState::Charging { percent: None } => {}
                    _ => {}
                }
                self.state = state;
                self.failures = 0;
                self.timeouts = 0;
            }
            ProbeOutcome::Sleeping => {
                // Device present, mouse asleep: keep the last valid percentage.
                self.state = BatteryState::Sleeping {
                    last_percent: self.last_percent,
                };
                self.failures = 0;
                self.timeouts = 0;
            }
            ProbeOutcome::Timeout => {
                self.timeouts = self.timeouts.saturating_add(1);
                self.failures = self.failures.saturating_add(1);
                let online = self.state.is_online();
                if online && self.timeouts < self.max_timeouts_before_sleep {
                    // 偶发超时：保留上一次有效状态，按瞬态间隔重试。
                } else if self.timeouts >= self.max_timeouts_before_sleep
                    || matches!(self.state, BatteryState::Sleeping { .. })
                {
                    self.state = BatteryState::Sleeping {
                        last_percent: self.last_percent,
                    };
                } else {
                    // 从未拿到过有效读数时也不能把它当成 0%。
                    self.state = BatteryState::Error("读取超时（设备未响应）".to_string());
                }
            }
            ProbeOutcome::DeviceAbsent => {
                self.failures = self.failures.saturating_add(1);
                self.timeouts = 0;
                self.state = BatteryState::Offline;
            }
            ProbeOutcome::Busy(msg) => {
                self.failures = self.failures.saturating_add(1);
                self.timeouts = 0;
                if self.state.is_online() && self.last_percent.is_some() {
                    // 接口被 ATK 驱动短暂占用：保留上次有效读数，退避重试。
                } else {
                    self.state =
                        BatteryState::Error(format!("接口被 ATK 驱动或其他程序占用: {}", msg));
                }
            }
            ProbeOutcome::Error(msg) => {
                self.failures = self.failures.saturating_add(1);
                self.timeouts = 0;
                self.state = BatteryState::Error(msg);
            }
        }
        self.state.clone()
    }

    fn backoff(&self) -> Duration {
        let exp = self.failures.saturating_sub(1).min(20);
        let base_ms = self.transient_interval.as_millis();
        let max_ms = self.max_backoff.as_millis();
        let millis = base_ms.saturating_mul(1u128 << exp).min(max_ms);
        Duration::from_millis(millis.max(1) as u64)
    }

    /// Interval until the next poll.
    pub fn next_interval(&self) -> Duration {
        match &self.state {
            BatteryState::Charging { .. } | BatteryState::Sleeping { .. } => {
                self.transient_interval
            }
            BatteryState::Discharging { .. } => {
                if self.failures > 0 {
                    self.backoff()
                } else {
                    self.poll_interval
                }
            }
            BatteryState::Offline | BatteryState::Error(_) => self.backoff(),
        }
    }
}

/// Diagnostic snapshot stored in shared memory so the tray menu can copy it.
#[derive(Debug, Clone)]
pub struct Diagnostics {
    pub config_path: String,
    pub config_error: Option<String>,
    pub poll_count: u64,
    pub last_update_unix_ms: Option<u128>,
    pub state: Option<BatteryState>,
    pub device: Option<String>,
    pub protocol: Option<String>,
    pub raw_hex: Option<String>,
    pub note: Option<String>,
    pub consecutive_failures: u32,
    pub next_interval_ms: u64,
}

impl Diagnostics {
    pub fn new(config_path: &Path, config_error: Option<String>) -> Self {
        Self {
            config_path: config_path.display().to_string(),
            config_error,
            poll_count: 0,
            last_update_unix_ms: None,
            state: None,
            device: None,
            protocol: None,
            raw_hex: None,
            note: None,
            consecutive_failures: 0,
            next_interval_ms: 0,
        }
    }

    pub fn update_from_probe(
        &mut self,
        report: &ProbeReport,
        state: &BatteryState,
        tracker: &StateTracker,
    ) {
        self.last_update_unix_ms = Some(unix_millis());
        self.state = Some(state.clone());
        self.device = report.device.clone();
        self.protocol = report.protocol.clone();
        self.raw_hex = report.raw.as_ref().map(|b| hex_string(b));
        self.note = report.note.clone();
        self.consecutive_failures = tracker.failures;
        self.next_interval_ms = tracker.next_interval().as_millis() as u64;
    }

    /// Human-readable diagnostics text for "复制诊断信息".
    pub fn render(&self) -> String {
        let mut s = String::new();
        s.push_str("ATK Mouse Battery 诊断信息\n");
        s.push_str(&format!(
            "上次更新(Unix ms): {}\n",
            self.last_update_unix_ms
                .map(|v| v.to_string())
                .unwrap_or_else(|| "无".to_string())
        ));
        s.push_str(&format!(
            "配置文件: {}{}\n",
            self.config_path,
            self.config_error
                .as_ref()
                .map(|e| format!(" [警告: {}]", e))
                .unwrap_or_default()
        ));
        s.push_str(&format!("轮询次数: {}\n", self.poll_count));
        s.push_str(&format!(
            "当前状态: {}\n",
            self.state
                .as_ref()
                .map(|st| format!("{:?}", st))
                .unwrap_or_else(|| "未知".to_string())
        ));
        s.push_str(&format!(
            "设备: {}\n",
            self.device.as_deref().unwrap_or("无")
        ));
        s.push_str(&format!(
            "协议: {}\n",
            self.protocol.as_deref().unwrap_or("无")
        ));
        s.push_str(&format!(
            "最近报文: {}\n",
            self.raw_hex.as_deref().unwrap_or("无")
        ));
        if let Some(note) = &self.note {
            s.push_str(&format!("备注: {}\n", note));
        }
        s.push_str(&format!("连续失败: {}\n", self.consecutive_failures));
        s.push_str(&format!("下次轮询间隔(ms): {}\n", self.next_interval_ms));
        s
    }
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorCommand {
    Refresh,
    Stop,
}

/// Update delivered from the monitor thread to the UI thread.
#[derive(Debug, Clone)]
pub struct MonitorUpdate {
    pub state: BatteryState,
    pub device_name: String,
}

/// Spawn the background polling thread.
pub fn spawn_monitor<F>(
    config: Config,
    diagnostics: Arc<Mutex<Diagnostics>>,
    command_rx: Receiver<MonitorCommand>,
    on_update: F,
) -> JoinHandle<()>
where
    F: Fn(MonitorUpdate) + Send + 'static,
{
    thread::Builder::new()
        .name("atk-battery-monitor".to_string())
        .spawn(move || {
            let mut tracker = StateTracker::from_config(&config);
            let default_name = config.default_tooltip_name();
            let mut poll_count: u64 = 0;

            loop {
                poll_count += 1;
                let report = probe_device(&config);
                let device_name = report
                    .target_name
                    .clone()
                    .unwrap_or_else(|| default_name.clone());
                let state = tracker.apply(report.outcome.clone());
                if let Ok(mut diag) = diagnostics.lock() {
                    diag.poll_count = poll_count;
                    diag.update_from_probe(&report, &state, &tracker);
                }
                log_debug(&format!("poll #{} -> {:?}", poll_count, state));
                on_update(MonitorUpdate {
                    state: state.clone(),
                    device_name,
                });

                let interval = tracker.next_interval();
                let stop = match command_rx.recv_timeout(interval) {
                    Ok(MonitorCommand::Refresh) => false,
                    Ok(MonitorCommand::Stop) | Err(RecvTimeoutError::Disconnected) => true,
                    Err(RecvTimeoutError::Timeout) => false,
                };
                if stop {
                    break;
                }
            }
            log_debug("monitor thread stopped");
        })
        .expect("无法启动后台监控线程")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::transport::mock::MockTransport;
    use crate::protocol::atk_a9::{build_compx_query, AtkCompx, AtkNordic54};
    use std::ffi::CString;

    fn timing_one_read() -> QueryTiming {
        QueryTiming {
            read_timeout_ms: 10,
            read_attempts: 1,
            write_delay_ms: 0,
        }
    }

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

    fn dummy_info(iface: i32, usage_page: u16, usage: u16, vid: u16, pid: u16) -> HidDeviceInfo {
        let path = CString::new(format!("path-{}-{}", iface, usage_page)).unwrap();
        HidDeviceInfo {
            vid,
            pid,
            interface_number: iface,
            usage_page,
            usage,
            path_string: path.to_string_lossy().into_owned(),
            path,
            product_string: Some("ATK A9 PLUS 2.0 NK".to_string()),
            manufacturer_string: Some("ATK".to_string()),
        }
    }

    // ---------- protocol + mock transport integration ----------

    #[test]
    fn mock_transport_reads_discharging_state() {
        let protocol = AtkNordic54;
        let mut mock = MockTransport::with_response(nordic_response(0, 78, 3902));
        let (outcome, raw) =
            query_transport(&mut mock, &protocol, LinkType::NearLink, timing_one_read());
        assert_eq!(
            outcome,
            ProbeOutcome::Reading(BatteryState::Discharging {
                percent: 78,
                link: LinkType::NearLink
            })
        );
        assert!(raw.is_some());
        assert_eq!(mock.written.len(), 1);
        assert_eq!(
            &mock.written[0][..8],
            &[0x08, 0x7D, 0x72, 0x02, 0x00, 0x01, 0x07, 0x01]
        );
        assert_eq!(mock.written[0].len(), 64);
    }

    #[test]
    fn mock_transport_sleeping_response_is_not_zero_percent() {
        let protocol = AtkNordic54;
        let mut mock = MockTransport::with_response(nordic_response(1, 0, 0));
        let (outcome, _) =
            query_transport(&mut mock, &protocol, LinkType::NearLink, timing_one_read());
        assert_eq!(outcome, ProbeOutcome::Sleeping);
        assert!(!matches!(
            outcome,
            ProbeOutcome::Reading(BatteryState::Discharging { percent: 0, .. })
        ));
    }

    #[test]
    fn mock_transport_placeholder_zero_is_sleeping() {
        let protocol = AtkNordic54;
        let mut mock = MockTransport::with_response(nordic_response(0, 0, 0));
        let (outcome, _) =
            query_transport(&mut mock, &protocol, LinkType::NearLink, timing_one_read());
        assert_eq!(outcome, ProbeOutcome::Sleeping);
    }

    #[test]
    fn mock_transport_falls_back_to_wired_query_for_charging() {
        let protocol = AtkNordic54;
        let mut mock = MockTransport::new();
        // First (wireless) query times out...
        mock.push_timeout();
        // ...then the direct-USB query returns a charging reading.
        mock.push_response(nordic_response(0, 64, 4150));
        let (outcome, _) =
            query_transport(&mut mock, &protocol, LinkType::NearLink, timing_one_read());
        assert_eq!(
            outcome,
            ProbeOutcome::Reading(BatteryState::Charging { percent: Some(64) })
        );
        assert_eq!(mock.written.len(), 2);
        assert_eq!(mock.written[1][1], 0x7C);
        assert_eq!(mock.written[1][5], 0x00);
    }

    #[test]
    fn mock_transport_timeout_is_reported_as_timeout() {
        let protocol = AtkNordic54;
        let mut mock = MockTransport::new();
        let (outcome, _) =
            query_transport(&mut mock, &protocol, LinkType::NearLink, timing_one_read());
        assert_eq!(outcome, ProbeOutcome::Timeout);
        assert!(!mock.written.is_empty());
    }

    #[test]
    fn mock_transport_busy_write_is_reported_as_busy() {
        let protocol = AtkNordic54;
        let mut mock = MockTransport::new();
        mock.write_error = Some(TransportError::InterfaceBusy("Access is denied.".into()));
        let (outcome, _) =
            query_transport(&mut mock, &protocol, LinkType::NearLink, timing_one_read());
        assert!(matches!(outcome, ProbeOutcome::Busy(_)));
    }

    #[test]
    fn mock_transport_compx_protocol_works() {
        let protocol = AtkCompx;
        let mut raw = vec![0u8; 17];
        raw[0] = 0x08;
        raw[1] = 0x04;
        raw[6] = 55;
        let mut mock = MockTransport::with_response(raw);
        let (outcome, _) = query_transport(
            &mut mock,
            &protocol,
            LinkType::Wireless24G,
            timing_one_read(),
        );
        assert_eq!(
            outcome,
            ProbeOutcome::Reading(BatteryState::Discharging {
                percent: 55,
                link: LinkType::Wireless24G
            })
        );
        assert_eq!(mock.written[0], build_compx_query());
    }

    // ---------- interface selection ----------

    #[test]
    fn selection_skips_standard_interfaces_and_orders_by_usage_priority() {
        let cfg = Config::default();
        let devices = vec![
            dummy_info(1, 0xFFB3, 0x0001, 0x373B, 0x1224),
            dummy_info(2, 0x0001, 0x0006, 0x373B, 0x1224), // keyboard: forbidden
            dummy_info(2, 0x0001, 0x0002, 0x373B, 0x1224), // mouse: forbidden
            dummy_info(2, 0xFF05, 0x0001, 0x373B, 0x1224),
            dummy_info(0, 0xFF05, 0x0001, 0x1234, 0x5678), // not whitelisted
        ];
        let candidates = select_candidates(&devices, &cfg);
        assert_eq!(candidates.len(), 2);
        // 0xFF05 has priority 0, 0xFFB3 has priority 1.
        assert_eq!(candidates[0].info.usage_page, 0xFF05);
        assert_eq!(candidates[0].protocol.name(), "atk-nordic54");
        assert_eq!(candidates[0].link_hint, LinkType::NearLink);
        assert_eq!(candidates[1].info.usage_page, 0xFFB3);
        assert_eq!(candidates[1].protocol.name(), "atk-compx");
        assert!(candidates.iter().all(|c| c.info.usage_page != 0x0001));
    }

    // ---------- StateTracker state machine ----------

    fn tracker() -> StateTracker {
        StateTracker::new(
            Duration::from_secs(60),
            Duration::from_secs(3),
            Duration::from_secs(30),
            3,
        )
    }

    fn discharging(p: u8) -> ProbeOutcome {
        ProbeOutcome::Reading(BatteryState::Discharging {
            percent: p,
            link: LinkType::NearLink,
        })
    }

    #[test]
    fn discharging_uses_regular_interval_and_caches_percent() {
        let mut t = tracker();
        let s = t.apply(discharging(78));
        assert_eq!(
            s,
            BatteryState::Discharging {
                percent: 78,
                link: LinkType::NearLink
            }
        );
        assert_eq!(t.last_percent(), Some(78));
        assert_eq!(t.next_interval(), Duration::from_secs(60));
    }

    #[test]
    fn charging_uses_transient_interval() {
        let mut t = tracker();
        t.apply(discharging(70));
        let s = t.apply(ProbeOutcome::Reading(BatteryState::Charging {
            percent: Some(71),
        }));
        assert_eq!(s, BatteryState::Charging { percent: Some(71) });
        assert_eq!(t.last_percent(), Some(71));
        assert_eq!(t.next_interval(), Duration::from_secs(3));
    }

    #[test]
    fn sleeping_preserves_last_valid_percent() {
        let mut t = tracker();
        t.apply(discharging(78));
        let s = t.apply(ProbeOutcome::Sleeping);
        assert_eq!(
            s,
            BatteryState::Sleeping {
                last_percent: Some(78)
            }
        );
        assert_eq!(t.next_interval(), Duration::from_secs(3));
    }

    #[test]
    fn single_timeout_keeps_previous_valid_state_and_retries_fast() {
        let mut t = tracker();
        t.apply(discharging(78));
        let s = t.apply(ProbeOutcome::Timeout);
        // Not 0% and not immediately asleep: keep the last valid reading.
        assert_eq!(
            s,
            BatteryState::Discharging {
                percent: 78,
                link: LinkType::NearLink
            }
        );
        // Reconnect/retry uses transient interval (with backoff).
        assert_eq!(t.next_interval(), Duration::from_secs(3));
    }

    #[test]
    fn repeated_timeouts_eventually_become_sleeping_with_last_percent() {
        let mut t = tracker();
        t.apply(discharging(78));
        t.apply(ProbeOutcome::Timeout);
        t.apply(ProbeOutcome::Timeout);
        let s = t.apply(ProbeOutcome::Timeout);
        assert_eq!(
            s,
            BatteryState::Sleeping {
                last_percent: Some(78)
            }
        );
        assert_eq!(t.next_interval(), Duration::from_secs(3));
    }

    #[test]
    fn timeout_without_any_valid_reading_never_reports_zero() {
        let mut t = tracker();
        let s = t.apply(ProbeOutcome::Timeout);
        assert!(matches!(s, BatteryState::Error(_)));
        assert_eq!(s.percent(), None);
        for _ in 0..3 {
            let s = t.apply(ProbeOutcome::Timeout);
            assert!(!matches!(s, BatteryState::Discharging { percent: 0, .. }));
        }
    }

    #[test]
    fn device_absent_goes_offline_and_backs_off_capped() {
        let mut t = tracker();
        t.apply(discharging(78));
        let s = t.apply(ProbeOutcome::DeviceAbsent);
        assert_eq!(s, BatteryState::Offline);
        assert_eq!(t.next_interval(), Duration::from_secs(3)); // failures=1
        t.apply(ProbeOutcome::DeviceAbsent);
        assert_eq!(t.next_interval(), Duration::from_secs(6)); // failures=2
        t.apply(ProbeOutcome::DeviceAbsent);
        assert_eq!(t.next_interval(), Duration::from_secs(12)); // failures=3
        t.apply(ProbeOutcome::DeviceAbsent);
        assert_eq!(t.next_interval(), Duration::from_secs(24)); // failures=4
        t.apply(ProbeOutcome::DeviceAbsent);
        assert_eq!(t.next_interval(), Duration::from_secs(30)); // capped
    }

    #[test]
    fn busy_interface_keeps_cached_reading_when_online() {
        let mut t = tracker();
        t.apply(discharging(78));
        let s = t.apply(ProbeOutcome::Busy("Access is denied.".into()));
        assert_eq!(
            s,
            BatteryState::Discharging {
                percent: 78,
                link: LinkType::NearLink
            }
        );
        assert_eq!(t.next_interval(), Duration::from_secs(3));
    }

    #[test]
    fn busy_interface_before_first_reading_surfaces_error() {
        let mut t = tracker();
        let s = t.apply(ProbeOutcome::Busy("Access is denied.".into()));
        assert!(matches!(s, BatteryState::Error(_)));
        assert_eq!(s.percent(), None);
    }

    #[test]
    fn error_is_transient_and_does_not_overwrite_cached_percent() {
        let mut t = tracker();
        t.apply(discharging(78));
        let s = t.apply(ProbeOutcome::Error("读取失败".into()));
        assert!(matches!(s, BatteryState::Error(_)));
        assert_eq!(t.last_percent(), Some(78));
        // Recover later.
        let s = t.apply(ProbeOutcome::Sleeping);
        assert_eq!(
            s,
            BatteryState::Sleeping {
                last_percent: Some(78)
            }
        );
    }

    #[test]
    fn diagnostics_render_contains_key_fields() {
        let diag = Diagnostics::new(Path::new("C:/cfg.toml"), Some("warn".into()));
        let text = diag.render();
        assert!(text.contains("C:/cfg.toml"));
        assert!(text.contains("warn"));
        assert!(text.contains("轮询次数"));
    }
}
