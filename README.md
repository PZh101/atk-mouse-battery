# ATK Mouse Battery

轻量级 Windows 系统托盘工具：通过 HID 直接读取 **ATK A9 Plus** 鼠标在 **星闪（NearLink）/ 2.4G / 插线充电** 下的电量。

- 托盘：`tray-icon` + `tao`（无 WebView、无常驻 GC、无后台服务）
- 通信：`hidapi`（Windows 原生 HID 后端）
- 图标：纯内存 32×32 RGBA 位图动态绘制（电量数字 / 充电闪电 / 休眠灰显 / 离线 `-` / 错误 `!`）

## 目录结构

```text
ATKMouseBattery/
├── Cargo.toml
├── Cargo.lock
├── README.md
└── src/
    ├── main.rs              # 入口、--dump-hid / --once、托盘与菜单事件循环
    ├── cli.rs               # --dump-hid / --debug / --once / --config 解析 + 十六进制日志
    ├── config.rs            # 白名单 VID/PID、usage_page 优先级、轮询间隔、标准键鼠接口黑名单
    ├── icon.rs              # 位图图标与 tooltip 渲染
    ├── monitor.rs           # 后台轮询线程、探针、BatteryState 状态机、退避重连、诊断信息
    ├── hid/
    │   ├── mod.rs
    │   └── transport.rs     # hidapi 封装与错误分类（不存在/驱动占用/超时/IO）
    └── protocol/
        ├── mod.rs           # BatteryProtocol trait、BatteryState、内建接口筛选
        └── atk_a9.rs        # ATK Nordic54 (0xFF05/0x72) 与 Compx (0xFF02/0x04) 编解码
```

## 构建

```powershell
cargo build --release
# 产物: target\release\atk-mouse-battery.exe
```

> 本项目使用 `edition = 2021`，MSVC 工具链（`stable-x86_64-pc-windows-msvc`）可直接构建。

## 无控制台窗口

可执行文件使用 Windows GUI 子系统（`#![windows_subsystem = "windows"]`），从资源管理器 / 桌面双击启动时不会出现黑色控制台窗口，关闭控制台导致程序退出的问题也不存在。

命令行模式（`--dump-hid`、`--once`、`--debug`、`--help`）会在 `main` 开头自动 `AttachConsole(ATTACH_PARENT_PROCESS)` 接到调用它的终端；在没有终端时自动 `AllocConsole()` 新建一个控制台。stdout/stderr 已被重定向（管道或文件）时保持原样，因此 `--dump-hid > hid.txt` 仍然有效。

## 命令行

```text
atk-mouse-battery                 # 启动托盘
atk-mouse-battery --dump-hid      # 枚举并打印所有 ATK/目标接口（只读元数据，不发报文）
atk-mouse-battery --once --debug  # 探测一次并打印收发十六进制报文，然后退出
atk-mouse-battery --config <路径> # 使用自定义配置
```

配置默认路径：`%APPDATA%\ATK Mouse Battery\config.toml`（首次运行自动生成）。

## 配置文件要点

- `targets`：VID/PID 白名单，默认包含：
  - `0x373B:0x1224`（社区参考的 A9 Plus 2.0 NK 星闪）
  - `0x373B:0x10C9`（本机 `--dump-hid` 实测的 `Nearlink Mouse Dongle`，接口 `0xFF02:0x0002`）
  - 不同批次 / 2.4G / 插线后鼠标本体若枚举为别的 PID，把 `--dump-hid` 查到的 PID 追加到这里即可
- `usage_page_priority`：默认 `0xFF05 > 0xFF02 > 0xFFB3 > 0xFFB1`
- `poll_interval_secs = 60`（放电常规轮询）
- `transient_interval_secs = 3`（充电 / 休眠 / 重连瞬态轮询）
- `max_backoff_secs = 30`（重连指数退避上限）

## 安全与防冲突

- 只会打开白名单内、且 `usage_page` 为厂商自定义页（`0xFF05` / `0xFF02` / `0xFFB3` / `0xFFB1`）的接口。
- `usage_page == 0x0001` 的标准键鼠接口（`0x0001:0x0002` Mouse、`0x0001:0x0006` Keyboard 等）在协议映射层直接拒绝，永远不会被写入或读取。
- 每次探测都是 **open → write → read → close**，句柄在探测结束立即释放，尽量不与 ATK 官方驱动抢接口。
- 打开接口失败时按错误信息区分“设备不存在”“接口被占用”“读取超时”“其他 IO 错误”；占用时按退避重试。
- **超时 / 失败 / 休眠占位包（0% + 0 mV）绝不会被映射成 0% 电量**，会保留上次有效电量或显示错误/休眠。

## 本地验证步骤（本机 ATK 驱动已安装）

1. **确认接口与 VID/PID**
   ```powershell
   .\atk-mouse-battery.exe --dump-hid
   ```
   在星闪、2.4G、插线充电三种状态下分别执行，对比输出的 `vid / pid / interface_number / usage_page / usage / path / product_string`。
   - 本机实测星闪接收器：`vid=0x373B pid=0x10C9 interface_number=1 usage_page=0xFF02 usage=0x0002`，product 为 `Nearlink Mouse Dongle`。
   - 同一接口下有两个集合（`Col04`、`Col05`），只有其中一个接受输出报文；程序会按优先级依次尝试候选接口，直到返回有效读数。
   - 把新出现的 PID 追加到 `config.toml` 的 `targets`。

2. **确认收发字节与电量字节**
   ```powershell
   .\atk-mouse-battery.exe --once --debug
   ```
   本机实测输出示例（放电 70%）：
   ```text
   TX (17 bytes): 08 04 00 00 00 00 00 00 00 00 00 00 00 00 00 00 49
   RX (17 bytes): 08 04 00 00 00 02 46 00 0F 24 00 00 00 00 00 00 CE
   tooltip: ATK A9 Plus: 70% (星闪)
   ```
   - Compx 17 字节协议：`RX[1]=0x04` 命令回显，`RX[6]` 电量百分比（`0x46=70`），`RX[7]` 非 0 表示插线/充电，`RX[8..10]` 实测值为 `0x0F24`（大端 3876，接近该电量下的电芯 mV，可作交叉验证）。
   - Nordic 64 字节协议（0xFF05）：`RX[1]=0x72`、`RX[5]=0x07`，`RX[7]` 电量，`RX[8..10]` 为小端电压 mV；请求帧 `[5]` 区分接收器（1）/ 直连（0）。

3. **三种状态核对**
   - **星闪 / 2.4G**：`--once --debug` 应显示 `Discharging { percent, link }`，tooltip 形如 `ATK A9 Plus: 78% (星闪)` 或 `(2.4G)`。
   - **插线充电**：若鼠标本体以另一个 PID 枚举，先用 `--dump-hid` 找到并加入 `targets`；`--once` 应显示 `Charging { percent: Some(..) }` 或 `Charging { percent: None }`。
   - **休眠**：停用鼠标后应显示 `Sleeping { last_percent: Some(上次值) }`，而不是 0%。

4. **托盘验证**
   双击或命令行启动程序；右键菜单包含 `立即刷新`、`复制诊断信息`、`打开配置文件`、`开机自启`（勾选项，实时读写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 的 `ATKMouseBattery` 值，无需管理员权限，状态每 3 秒与注册表自动核对）、`退出`。用 `--config` 启动时，勾选开机自启写入的命令行会自动带上同一个配置文件路径。悬停 tooltip 检查电量与链路文字；插拔接收器/数据线观察 3 秒瞬态轮询与退避重连。
