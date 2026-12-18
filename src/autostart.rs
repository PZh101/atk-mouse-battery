//! Windows 开机自启（HKCU\Software\Microsoft\Windows\CurrentVersion\Run）。
//!
//! 由托盘右键菜单里的“开机自启”勾选项实时开关：
//! * 勾选   -> 写入/更新当前用户的 Run 键（无需管理员权限）
//! * 取消   -> 删除本程序写入的 Run 键
//!
//! 菜单勾选状态直接从注册表读取，不依赖配置文件；`--dump-hid` / `--once`
//! 等一次性命令不会修改注册表。

use std::path::Path;

/// Registry value name under the Run key. Kept stable across versions.
pub const RUN_VALUE_NAME: &str = "ATKMouseBattery";

/// 本程序写入的命令行：`"<exe>"`，若启动时显式传了 `--config` 则一并带上，
/// 保证开机自启使用的还是同一个配置文件。
pub fn launch_command(exe: &Path, config_override: Option<&Path>) -> String {
    let mut cmd = format!("\"{}\"", exe.display());
    if let Some(cfg) = config_override {
        let cfg = std::path::absolute(cfg).unwrap_or_else(|_| cfg.to_path_buf());
        cmd.push_str(&format!(" --config \"{}\"", cfg.display()));
    }
    cmd
}

/// 根据 `enabled` 同步注册表。幂等：值已一致时不写注册表。
pub fn sync_auto_start(enabled: bool, command: &str) -> Result<(), String> {
    imp::sync(enabled, command)
}

/// 自动检查当前是否已开启开机自启（读取本程序写入的 Run 值是否存在）。
pub fn is_auto_start_enabled() -> Result<bool, String> {
    imp::is_enabled()
}

pub fn current_launch_command(config_override: Option<&Path>) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前可执行文件路径: {}", e))?;
    Ok(launch_command(&exe, config_override))
}

#[cfg(windows)]
mod imp {
    use super::RUN_VALUE_NAME;
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
        REG_SZ, REG_VALUE_TYPE,
    };

    const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn win32_err(action: &str, code: u32) -> String {
        format!("{} 失败 (Win32 错误码 {})", action, code)
    }

    unsafe fn read_value() -> Result<Option<String>, String> {
        let subkey = to_wide(RUN_SUBKEY);
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey);
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if rc != 0 {
            return Err(win32_err("RegOpenKeyExW", rc));
        }

        let name = to_wide(RUN_VALUE_NAME);
        let mut value_type: REG_VALUE_TYPE = 0;
        let mut size: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            name.as_ptr(),
            std::ptr::null(),
            &mut value_type,
            std::ptr::null_mut(),
            &mut size,
        );
        if rc == ERROR_FILE_NOT_FOUND {
            RegCloseKey(hkey);
            return Ok(None);
        }
        if rc != 0 {
            RegCloseKey(hkey);
            return Err(win32_err("RegQueryValueExW(读取长度)", rc));
        }
        if size == 0 {
            RegCloseKey(hkey);
            return Ok(Some(String::new()));
        }

        // REG_SZ 的 size 是字节数（包含结尾 NUL 的 UTF-16 码元）。
        let mut buf: Vec<u16> = vec![0u16; (size as usize).div_ceil(2) + 1];
        let mut data_size = (buf.len() * std::mem::size_of::<u16>()) as u32;
        let rc = RegQueryValueExW(
            hkey,
            name.as_ptr(),
            std::ptr::null(),
            &mut value_type,
            buf.as_mut_ptr() as *mut u8,
            &mut data_size,
        );
        RegCloseKey(hkey);
        if rc != 0 {
            return Err(win32_err("RegQueryValueExW(读取数据)", rc));
        }
        let units = (data_size as usize / std::mem::size_of::<u16>()).min(buf.len());
        let text = String::from_utf16_lossy(&buf[..units]);
        Ok(Some(text.trim_end_matches('\0').to_string()))
    }

    unsafe fn write_value(command: &str) -> Result<(), String> {
        let subkey = to_wide(RUN_SUBKEY);
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        );
        if rc != 0 {
            return Err(win32_err("RegCreateKeyExW", rc));
        }

        let name = to_wide(RUN_VALUE_NAME);
        let data = to_wide(command);
        let rc = RegSetValueExW(
            hkey,
            name.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *mut u8,
            (data.len() * std::mem::size_of::<u16>()) as u32,
        );
        RegCloseKey(hkey);
        if rc != 0 {
            return Err(win32_err("RegSetValueExW", rc));
        }
        Ok(())
    }

    unsafe fn delete_value() -> Result<(), String> {
        let subkey = to_wide(RUN_SUBKEY);
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if rc != 0 {
            return Err(win32_err("RegOpenKeyExW", rc));
        }

        let name = to_wide(RUN_VALUE_NAME);
        let rc = RegDeleteValueW(hkey, name.as_ptr());
        RegCloseKey(hkey);
        if rc == 0 || rc == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(win32_err("RegDeleteValueW", rc))
        }
    }

    pub fn sync(enabled: bool, command: &str) -> Result<(), String> {
        unsafe {
            let existing = read_value()?;
            if enabled {
                if existing.as_deref() == Some(command) {
                    return Ok(());
                }
                write_value(command)
            } else {
                if existing.is_none() {
                    return Ok(());
                }
                delete_value()
            }
        }
    }

    pub fn is_enabled() -> Result<bool, String> {
        unsafe { Ok(read_value()?.is_some()) }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn sync(_enabled: bool, _command: &str) -> Result<(), String> {
        Err("开机自启仅支持 Windows".to_string())
    }

    pub fn is_enabled() -> Result<bool, String> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn launch_command_quotes_exe_and_config() {
        let exe = PathBuf::from(r"C:\Program Files\ATK Mouse\atk-mouse-battery.exe");
        let plain = launch_command(&exe, None);
        assert_eq!(
            plain,
            r#""C:\Program Files\ATK Mouse\atk-mouse-battery.exe""#
        );

        let cfg = PathBuf::from(r"D:\cfg dir\config.toml");
        let with_cfg = launch_command(&exe, Some(&cfg));
        assert!(with_cfg
            .starts_with(r#""C:\Program Files\ATK Mouse\atk-mouse-battery.exe" --config ""#));
        assert!(with_cfg.ends_with("config.toml\""));
    }
}
