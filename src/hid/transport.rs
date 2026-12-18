//! Thin wrapper around `hidapi` that classifies failures so callers can tell
//! "device absent" apart from "interface busy" and "read timeout".
//!
//! A timeout or failure is *never* turned into a 0% battery reading.

use hidapi::{HidApi, HidDevice, HidError};
use std::ffi::CString;
use std::fmt;

/// Owned snapshot of a HID interface (hidapi's `DeviceInfo` borrows the API).
#[derive(Debug, Clone)]
pub struct HidDeviceInfo {
    pub vid: u16,
    pub pid: u16,
    pub interface_number: i32,
    pub usage_page: u16,
    pub usage: u16,
    pub path: CString,
    pub path_string: String,
    pub product_string: Option<String>,
    pub manufacturer_string: Option<String>,
}

impl From<&hidapi::DeviceInfo> for HidDeviceInfo {
    fn from(info: &hidapi::DeviceInfo) -> Self {
        let path = info.path().to_owned();
        let path_string = path.to_string_lossy().into_owned();
        Self {
            vid: info.vendor_id(),
            pid: info.product_id(),
            interface_number: info.interface_number(),
            usage_page: info.usage_page(),
            usage: info.usage(),
            path,
            path_string,
            product_string: info.product_string().map(|s| s.to_string()),
            manufacturer_string: info.manufacturer_string().map(|s| s.to_string()),
        }
    }
}

impl HidDeviceInfo {
    pub fn short(&self) -> String {
        format!(
            "VID=0x{:04X} PID=0x{:04X} iface={} usage_page=0x{:04X} usage=0x{:04X}",
            self.vid, self.pid, self.interface_number, self.usage_page, self.usage
        )
    }

    pub fn detail(&self) -> String {
        format!(
            "{} product={:?} path={:?}",
            self.short(),
            self.product_string.as_deref().unwrap_or(""),
            self.path_string
        )
    }
}

/// Error categories that matter to the monitor / state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// The device / interface is gone (unplugged, receiver removed).
    DeviceNotFound,
    /// The interface exists but could not be opened/written because another
    /// process (usually the ATK official driver) holds it exclusively.
    InterfaceBusy(String),
    /// The read timed out without a complete response.
    Timeout,
    /// Any other HID / OS error.
    Io(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::DeviceNotFound => write!(f, "设备不存在"),
            TransportError::InterfaceBusy(m) => {
                write!(f, "接口被其他程序（可能是 ATK 驱动）占用: {}", m)
            }
            TransportError::Timeout => write!(f, "读取超时"),
            TransportError::Io(m) => write!(f, "HID 通信错误: {}", m),
        }
    }
}

impl std::error::Error for TransportError {}

fn lower_message(err: &HidError) -> String {
    err.to_string().to_ascii_lowercase()
}

fn looks_busy(msg: &str) -> bool {
    const KEYS: &[&str] = &[
        "access is denied",
        "access denied",
        "denied",
        "permission",
        "busy",
        "in use",
        "used by another",
        "sharing violation",
        "cannot access",
        "拒绝",
        "占用",
    ];
    KEYS.iter().any(|k| msg.contains(k))
}

fn looks_not_found(msg: &str) -> bool {
    const KEYS: &[&str] = &[
        "not found",
        "no such device",
        "cannot find",
        "device not",
        "does not exist",
        "not exist",
        "找不到",
        "不存在",
    ];
    KEYS.iter().any(|k| msg.contains(k))
}

fn looks_timeout(msg: &str) -> bool {
    msg.contains("timeout") || msg.contains("timed out") || msg.contains("超时")
}

/// Classify an error returned while opening an interface.
///
/// `hidapi` on Windows only exposes error strings. If a device was just
/// enumerated but `open_path` fails without a clear "not found" message, the
/// most likely cause is exclusive access by the ATK driver or another tool,
/// so we surface it as `InterfaceBusy` and let the monitor retry.
pub fn classify_open_error(err: HidError) -> TransportError {
    let text = err.to_string();
    let lower = lower_message(&err);
    if looks_busy(&lower) {
        TransportError::InterfaceBusy(text)
    } else if looks_not_found(&lower) {
        TransportError::DeviceNotFound
    } else {
        TransportError::Io(text)
    }
}

fn classify_rw_error(err: HidError) -> TransportError {
    let text = err.to_string();
    let lower = lower_message(&err);
    if looks_timeout(&lower) {
        TransportError::Timeout
    } else if looks_busy(&lower) {
        TransportError::InterfaceBusy(text)
    } else if looks_not_found(&lower) {
        TransportError::DeviceNotFound
    } else {
        TransportError::Io(text)
    }
}

/// Enumerate all HID interfaces. This only reads device metadata; it does not
/// open any interface for data transfer.
pub fn enumerate_hid() -> Result<Vec<HidDeviceInfo>, TransportError> {
    let api = HidApi::new().map_err(classify_open_error)?;
    Ok(api.device_list().map(HidDeviceInfo::from).collect())
}

/// Owned open HID handle. It is dropped as soon as one probe finishes so the
/// official ATK driver can use the interface in between polls.
pub struct HidHandle {
    device: HidDevice,
}

/// Open a specific HID interface. Callers must already have filtered out the
/// forbidden standard keyboard / mouse collections.
pub fn open_interface(info: &HidDeviceInfo, api: &HidApi) -> Result<HidHandle, TransportError> {
    api.open_path(&info.path)
        .map(|device| HidHandle { device })
        .map_err(classify_open_error)
}

/// Abstraction over HID read/write so the protocol and state machine can be
/// unit-tested with a mock transport.
pub trait HidTransport {
    fn write(&mut self, data: &[u8]) -> Result<usize, TransportError>;
    fn read(&mut self, buf: &mut [u8], timeout_ms: i32) -> Result<usize, TransportError>;
}

impl HidTransport for HidHandle {
    fn write(&mut self, data: &[u8]) -> Result<usize, TransportError> {
        self.device.write(data).map_err(classify_rw_error)
    }

    fn read(&mut self, buf: &mut [u8], timeout_ms: i32) -> Result<usize, TransportError> {
        let n = self
            .device
            .read_timeout(buf, timeout_ms)
            .map_err(classify_rw_error)?;
        if n == 0 {
            // hidapi reports a timeout as 0 bytes read. Never map this to 0%.
            Err(TransportError::Timeout)
        } else {
            Ok(n)
        }
    }
}

#[cfg(test)]
pub mod mock {
    use super::{HidTransport, TransportError};
    use std::collections::VecDeque;

    /// One scripted read result.
    #[derive(Debug, Clone)]
    pub enum ReadStep {
        Data(Vec<u8>),
        Timeout,
    }

    /// Canned HID transport for tests.
    #[derive(Debug, Default)]
    pub struct MockTransport {
        pub written: Vec<Vec<u8>>,
        pub responses: VecDeque<ReadStep>,
        pub write_error: Option<TransportError>,
        pub read_error: Option<TransportError>,
        pub read_calls: usize,
    }

    impl MockTransport {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn with_response(response: Vec<u8>) -> Self {
            let mut mock = Self::default();
            mock.responses.push_back(ReadStep::Data(response));
            mock
        }

        pub fn push_response(&mut self, response: Vec<u8>) {
            self.responses.push_back(ReadStep::Data(response));
        }

        pub fn push_timeout(&mut self) {
            self.responses.push_back(ReadStep::Timeout);
        }
    }

    impl HidTransport for MockTransport {
        fn write(&mut self, data: &[u8]) -> Result<usize, TransportError> {
            if let Some(err) = self.write_error.take() {
                return Err(err);
            }
            self.written.push(data.to_vec());
            Ok(data.len())
        }

        fn read(&mut self, buf: &mut [u8], _timeout_ms: i32) -> Result<usize, TransportError> {
            self.read_calls += 1;
            if let Some(err) = self.read_error.take() {
                return Err(err);
            }
            match self.responses.pop_front() {
                Some(ReadStep::Data(raw)) => {
                    let n = raw.len().min(buf.len());
                    buf[..n].copy_from_slice(&raw[..n]);
                    Ok(n)
                }
                Some(ReadStep::Timeout) | None => Err(TransportError::Timeout),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mock::MockTransport;
    use super::*;

    #[test]
    fn timeout_is_an_error_never_zero_bytes_success() {
        let mut mock = MockTransport::new();
        let mut buf = [0u8; 64];
        assert_eq!(mock.read(&mut buf, 10), Err(TransportError::Timeout));
        assert_eq!(mock.read_calls, 1);
    }

    #[test]
    fn mock_returns_canned_response_and_records_writes() {
        let mut mock = MockTransport::with_response(vec![0x08, 0x72, 0x00]);
        assert_eq!(mock.write(&[1, 2, 3]), Ok(3));
        assert_eq!(mock.written, vec![vec![1, 2, 3]]);
        let mut buf = [0u8; 8];
        assert_eq!(mock.read(&mut buf, 10), Ok(3));
        assert_eq!(&buf[..3], &[0x08, 0x72, 0x00]);
    }

    #[test]
    fn busy_and_not_found_messages_are_classified() {
        let busy = HidError::HidApiError {
            message: "Access is denied.".to_string(),
        };
        assert!(matches!(
            classify_open_error(busy),
            TransportError::InterfaceBusy(_)
        ));

        let gone = HidError::HidApiError {
            message: "device not found".to_string(),
        };
        assert_eq!(classify_open_error(gone), TransportError::DeviceNotFound);

        let timeout = HidError::HidApiError {
            message: "operation timed out".to_string(),
        };
        assert_eq!(classify_rw_error(timeout), TransportError::Timeout);
    }
}
