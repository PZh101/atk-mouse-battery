//! ATK A9 Plus (NearLink / 2.4G) battery tray for Windows.

// 托盘模式使用 Windows GUI 子系统：从资源管理器/桌面双击启动时不会再弹出黑色控制台窗口。
// 命令行模式（--dump-hid / --once / --debug / --help）在 main 里按需 AttachConsole 输出。
// `cargo test` 的测试 harness 不受影响（not(test)）。
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod autostart;
mod cli;
mod config;
mod hid;
mod icon;
mod monitor;
mod protocol;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};

use config::{ensure_config_file, load_config, Config, ATK_VENDOR_ID};
use hid::transport::{enumerate_hid, HidDeviceInfo};
use monitor::{
    probe_device, spawn_monitor, Diagnostics, MonitorCommand, MonitorUpdate, StateTracker,
};
use protocol::{protocol_for_interface, BatteryState};

const MENU_REFRESH: &str = "refresh";
const MENU_COPY_DIAG: &str = "copy_diag";
const MENU_OPEN_CONFIG: &str = "open_config";
const MENU_AUTO_START: &str = "auto_start";
const MENU_QUIT: &str = "quit";

enum UserEvent {
    Update(MonitorUpdate),
    Menu(String),
}

fn main() {
    if let Err(err) = entry() {
        eprintln!("错误: {}", err);
        std::process::exit(1);
    }
}

fn entry() -> Result<(), String> {
    let args = match cli::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(err) => {
            // 参数错误通常来自终端里的命令行调用，先把控制台接上再打印。
            ensure_cli_console();
            return Err(err);
        }
    };
    cli::set_debug(args.debug);

    // 纯托盘模式不创建、不附着任何控制台；
    // 需要向终端打印内容的模式（help / dump / once / debug）才接上父控制台。
    if args.help || args.dump_hid || args.once || args.debug {
        ensure_cli_console();
    }

    if args.help {
        println!("{}", cli::USAGE);
        return Ok(());
    }

    let (config, config_path, config_error) = load_config(args.config.as_deref());
    if let Some(err) = &config_error {
        eprintln!("配置警告: {}", err);
    }

    if args.dump_hid {
        run_dump_hid(&config, &config_path, &config_error);
        return Ok(());
    }

    if args.once {
        run_once(&config);
        return Ok(());
    }

    run_gui(config, config_path, config_error, args.config.clone());
}

fn is_relevant_device(dev: &HidDeviceInfo, config: &Config) -> bool {
    if dev.vid == ATK_VENDOR_ID {
        return true;
    }
    if config.targets.iter().any(|t| t.vid == dev.vid) {
        return true;
    }
    if let Some(product) = &dev.product_string {
        let lower = product.to_ascii_lowercase();
        if lower.contains("atk") || lower.contains("vxe") || lower.contains("vgn") {
            return true;
        }
    }
    false
}

fn describe_interface(dev: &HidDeviceInfo, config: &Config) -> String {
    let mut notes: Vec<String> = Vec::new();
    if config.is_forbidden_interface(dev.usage_page, dev.usage) {
        notes.push("忽略: 标准键鼠接口(0x0001)，严禁打开".to_string());
    }
    match config.target_for(dev.vid, dev.pid) {
        Some(t) => notes.push(format!("白名单匹配: {} ({})", t.name, t.link)),
        None if dev.vid == ATK_VENDOR_ID => {
            notes.push("VID=0x373B 但该 PID 未在白名单（可加入 config.toml）".to_string())
        }
        None => {}
    }
    if !config.is_forbidden_interface(dev.usage_page, dev.usage) {
        match config.usage_page_priority(dev.usage_page) {
            Some(prio) => notes.push(format!("usage_page 优先级 #{}", prio)),
            None => notes.push("usage_page 不在探测优先级列表，不会探测".to_string()),
        }
        match protocol_for_interface(dev.usage_page, dev.usage) {
            Some(p) => notes.push(format!("协议: {}", p.name())),
            None => notes.push(
                "无匹配协议（支持 0xFF05:0x0001、0xFF02:0x0001/0x0002、0xFFB3/0xFFB1:0x0001）"
                    .to_string(),
            ),
        }
    }
    if config.is_whitelisted(dev.vid, dev.pid)
        && !config.is_forbidden_interface(dev.usage_page, dev.usage)
        && config.usage_page_priority(dev.usage_page).is_some()
        && protocol_for_interface(dev.usage_page, dev.usage).is_some()
    {
        notes.push("可探测".to_string());
    }
    notes.join(" | ")
}

fn run_dump_hid(config: &Config, config_path: &Path, config_error: &Option<String>) {
    println!("配置文件: {}", config_path.display());
    if let Some(err) = config_error {
        println!("配置警告: {}", err);
    }
    println!("白名单目标:");
    for t in &config.targets {
        println!("  - {}", t.display());
    }
    let priority: Vec<String> = config
        .usage_page_priority
        .iter()
        .map(|p| p.to_string())
        .collect();
    println!("usage_page 优先级: {}", priority.join(", "));
    println!(
        "目标: VID=0x373B (ATK) 以及白名单内的 VID/PID；仅在枚举阶段读取元数据，不打开任何设备。"
    );
    println!();

    match enumerate_hid() {
        Ok(devices) => {
            let mut relevant: Vec<&HidDeviceInfo> = devices
                .iter()
                .filter(|d| is_relevant_device(d, config))
                .collect();
            relevant.sort_by(|a, b| {
                (
                    a.vid,
                    a.pid,
                    a.interface_number,
                    a.usage_page,
                    a.usage,
                    a.path_string.as_str(),
                )
                    .cmp(&(
                        b.vid,
                        b.pid,
                        b.interface_number,
                        b.usage_page,
                        b.usage,
                        b.path_string.as_str(),
                    ))
            });

            println!(
                "共枚举到 {} 个 HID 接口，其中 ATK/目标相关 {} 个:",
                devices.len(),
                relevant.len()
            );
            if relevant.is_empty() {
                println!("未发现 VID=0x373B 或白名单内的设备。请确认接收器/数据线已连接后重试。");
            }
            for (i, d) in relevant.iter().enumerate() {
                println!(
                    "[{}] vid=0x{:04X} pid=0x{:04X} interface_number={} usage_page=0x{:04X} usage=0x{:04X}",
                    i, d.vid, d.pid, d.interface_number, d.usage_page, d.usage
                );
                println!(
                    "    product_string: {}",
                    d.product_string.as_deref().unwrap_or("<无>")
                );
                println!(
                    "    manufacturer_string: {}",
                    d.manufacturer_string.as_deref().unwrap_or("<无>")
                );
                println!("    path: {}", d.path_string);
                println!("    状态: {}", describe_interface(d, config));
                println!();
            }
        }
        Err(err) => println!("HID 枚举失败: {}", err),
    }
}

fn run_once(config: &Config) {
    let report = probe_device(config);
    let mut tracker = StateTracker::from_config(config);
    let state = tracker.apply(report.outcome.clone());
    let name = report
        .target_name
        .clone()
        .unwrap_or_else(|| config.default_tooltip_name());

    println!("state: {:?}", state);
    println!("tooltip: {}", icon::tooltip_text(&name, &state));
    println!("probe: {:?}", report.outcome);
    if let Some(device) = &report.device {
        println!("device: {}", device);
    }
    if let Some(protocol) = &report.protocol {
        println!("protocol: {}", protocol);
    }
    if let Some(raw) = &report.raw {
        println!("raw: {}", cli::hex_string(raw));
    }
    if let Some(note) = &report.note {
        println!("note: {}", note);
    }
}

fn run_gui(
    config: Config,
    config_path: PathBuf,
    config_error: Option<String>,
    config_override: Option<PathBuf>,
) -> ! {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let menu_proxy = event_loop.create_proxy();
    let monitor_proxy = event_loop.create_proxy();

    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let id = event.id.0.clone();
        let _ = menu_proxy.send_event(UserEvent::Menu(id));
    }));

    let shared_diag = Arc::new(Mutex::new(Diagnostics::new(&config_path, config_error)));
    let (cmd_tx, cmd_rx) = mpsc::channel::<MonitorCommand>();
    let mut pending_rx = Some(cmd_rx);
    let default_name = config.default_tooltip_name();
    let initial_state = BatteryState::Offline;

    let mut tray: Option<TrayIcon> = None;
    let mut current_name = default_name.clone();
    let mut auto_start_item: Option<CheckMenuItem> = None;
    let mut next_auto_check = Instant::now() + Duration::from_secs(3);

    event_loop.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::WaitUntil(next_auto_check);

        // 定期读取注册表，外部改动（组策略/注册表编辑器）也能实时反映到菜单勾选状态。
        if Instant::now() >= next_auto_check {
            if let Some(item) = &auto_start_item {
                if let Ok(enabled) = autostart::is_auto_start_enabled() {
                    if item.is_checked() != enabled {
                        item.set_checked(enabled);
                    }
                }
            }
            next_auto_check = Instant::now() + Duration::from_secs(3);
        }

        match event {
            Event::NewEvents(StartCause::Init) => {
                let auto_start_enabled = autostart::is_auto_start_enabled().unwrap_or(false);
                if cli::debug_enabled() {
                    eprintln!("[debug] 开机自启当前状态: {}", auto_start_enabled);
                }
                let menu = Menu::new();
                let refresh_item = MenuItem::with_id(MENU_REFRESH, "立即刷新", true, None);
                let copy_item = MenuItem::with_id(MENU_COPY_DIAG, "复制诊断信息", true, None);
                let open_item = MenuItem::with_id(MENU_OPEN_CONFIG, "打开配置文件", true, None);
                let auto_start_check = CheckMenuItem::with_id(
                    MENU_AUTO_START,
                    "开机自启",
                    true,
                    auto_start_enabled,
                    None,
                );
                let quit_item = MenuItem::with_id(MENU_QUIT, "退出", true, None);
                let separator = PredefinedMenuItem::separator();

                let append_result = (|| -> Result<(), Box<dyn std::error::Error>> {
                    menu.append(&refresh_item)?;
                    menu.append(&copy_item)?;
                    menu.append(&open_item)?;
                    menu.append(&auto_start_check)?;
                    menu.append(&separator)?;
                    menu.append(&quit_item)?;
                    Ok(())
                })();
                auto_start_item = Some(auto_start_check);
                if let Err(err) = append_result {
                    eprintln!("创建托盘菜单失败: {}", err);
                    std::process::exit(1);
                }

                let initial_icon = match icon::render_icon(&initial_state) {
                    Ok(icon) => icon,
                    Err(err) => {
                        eprintln!("生成托盘图标失败: {}", err);
                        std::process::exit(1);
                    }
                };

                match TrayIconBuilder::new()
                    .with_menu(Box::new(menu))
                    .with_tooltip(icon::tooltip_text(&current_name, &initial_state))
                    .with_icon(initial_icon)
                    .with_menu_on_left_click(false)
                    .build()
                {
                    Ok(t) => tray = Some(t),
                    Err(err) => {
                        eprintln!("创建托盘图标失败: {}", err);
                        std::process::exit(1);
                    }
                }

                let proxy = monitor_proxy.clone();
                if let Some(rx) = pending_rx.take() {
                    let _monitor =
                        spawn_monitor(config.clone(), shared_diag.clone(), rx, move |update| {
                            let _ = proxy.send_event(UserEvent::Update(update));
                        });
                }
            }
            Event::UserEvent(UserEvent::Update(update)) => {
                current_name = update.device_name;
                if let Some(tray_icon) = &tray {
                    if let Ok(icon) = icon::render_icon(&update.state) {
                        let _ = tray_icon.set_icon(Some(icon));
                    }
                    let tip = icon::tooltip_text(&current_name, &update.state);
                    let _ = tray_icon.set_tooltip(Some(&tip));
                }
            }
            Event::UserEvent(UserEvent::Menu(id)) => match id.as_str() {
                MENU_REFRESH => {
                    let _ = send_command(&cmd_tx, MonitorCommand::Refresh);
                }
                MENU_COPY_DIAG => {
                    let text = match shared_diag.lock() {
                        Ok(diag) => diag.render(),
                        Err(_) => "诊断信息暂不可用".to_string(),
                    };
                    if let Err(err) = set_clipboard(&text) {
                        eprintln!("复制诊断信息失败: {}", err);
                    }
                }
                MENU_OPEN_CONFIG => {
                    if let Err(err) = ensure_config_file(&config_path) {
                        eprintln!("无法创建配置文件: {}", err);
                    }
                    if let Err(err) = Command::new("notepad.exe").arg(&config_path).spawn() {
                        eprintln!("无法打开配置文件 {}: {}", config_path.display(), err);
                    }
                }
                MENU_AUTO_START => {
                    // 点击时重新读取注册表，不在内存里缓存状态，避免与外部改动不同步。
                    let currently_enabled = autostart::is_auto_start_enabled()
                        .unwrap_or_else(|_| {
                            auto_start_item
                                .as_ref()
                                .map(|item| item.is_checked())
                                .unwrap_or(false)
                        });
                    let desired = !currently_enabled;
                    let result = autostart::current_launch_command(config_override.as_deref())
                        .and_then(|command| autostart::sync_auto_start(desired, &command));
                    match result {
                        Ok(()) => {
                            if let Some(item) = &auto_start_item {
                                item.set_checked(desired);
                            }
                            if cli::debug_enabled() {
                                eprintln!("[debug] 开机自启: {}", desired);
                            }
                        }
                        Err(err) => eprintln!("切换开机自启失败: {}", err),
                    }
                }
                MENU_QUIT => {
                    let _ = send_command(&cmd_tx, MonitorCommand::Stop);
                    if let Some(t) = tray.take() {
                        drop(t);
                    }
                    *control_flow = ControlFlow::Exit;
                }
                _ => {}
            },
            _ => {}
        }
    });
}

fn send_command(tx: &Sender<MonitorCommand>, cmd: MonitorCommand) -> Result<(), ()> {
    tx.send(cmd).map_err(|_| ())
}

/// Attach stdout/stderr to a console for CLI modes.
///
/// With `windows_subsystem = "windows"` there is no console by default. When
/// the process was started from an existing terminal we attach to its console;
/// when started on its own (e.g. double-click running `--dump-hid`) we allocate
/// a new one. Redirected handles (pipe / file) are left untouched so
/// `--dump-hid > hid.txt` keeps working.
#[cfg(windows)]
fn ensure_cli_console() {
    use std::fs::OpenOptions;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_UNKNOWN};
    use windows_sys::Win32::System::Console::{
        AllocConsole, AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS,
        STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };

    fn usable(handle: HANDLE) -> bool {
        unsafe { !handle.is_null() && GetFileType(handle) != FILE_TYPE_UNKNOWN }
    }

    unsafe {
        let out_handle = GetStdHandle(STD_OUTPUT_HANDLE);
        let err_handle = GetStdHandle(STD_ERROR_HANDLE);
        let out_ok = usable(out_handle);
        let err_ok = usable(err_handle);
        if out_ok && err_ok {
            return;
        }

        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            let _ = AllocConsole();
        }

        // CONOUT$ 打开后的句柄交给进程标准句柄，File 不能 drop（否则句柄被关闭）。
        if !out_ok {
            if let Ok(file) = OpenOptions::new().read(true).write(true).open("CONOUT$") {
                let handle = file.as_raw_handle() as HANDLE;
                if SetStdHandle(STD_OUTPUT_HANDLE, handle) != 0 {
                    std::mem::forget(file);
                }
            }
        }
        if !err_ok {
            if let Ok(file) = OpenOptions::new().read(true).write(true).open("CONOUT$") {
                let handle = file.as_raw_handle() as HANDLE;
                if SetStdHandle(STD_ERROR_HANDLE, handle) != 0 {
                    std::mem::forget(file);
                }
            }
        }
    }
}

#[cfg(not(windows))]
fn ensure_cli_console() {}

/// Put UTF-16 text on the Windows clipboard (CF_UNICODETEXT).
#[cfg(windows)]
fn set_clipboard(text: &str) -> Result<(), String> {
    use std::ptr;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    const CF_UNICODETEXT: u32 = 13;

    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();

    unsafe {
        if OpenClipboard(ptr::null_mut()) == 0 {
            return Err("OpenClipboard 失败".to_string());
        }
        let result = (|| -> Result<(), String> {
            if EmptyClipboard() == 0 {
                return Err("EmptyClipboard 失败".to_string());
            }
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if hmem.is_null() {
                return Err("GlobalAlloc 失败".to_string());
            }
            let dst = GlobalLock(hmem);
            if dst.is_null() {
                return Err("GlobalLock 失败".to_string());
            }
            ptr::copy_nonoverlapping(wide.as_ptr(), dst as *mut u16, wide.len());
            GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                return Err("SetClipboardData 失败".to_string());
            }
            Ok(())
        })();
        CloseClipboard();
        result
    }
}

#[cfg(not(windows))]
fn set_clipboard(_text: &str) -> Result<(), String> {
    Err("仅支持 Windows".to_string())
}
