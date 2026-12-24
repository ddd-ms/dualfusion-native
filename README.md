# DualFusion Native (Rust + Win32 / Direct2D)

面向 Windows 10/11 x64 的全自包含、**零 .NET / 零 WinUI / 零 WebView2 运行时依赖**的原生 DualSense / DualSense Edge 蓝牙满血连接工具（`v0.3.0` 单文件 Release EXE 仅 **595.50 KB**，便携 ZIP 仅 **~318 KB**，严格远低于 1 MB）。

> **致敬与协议参考声明**：本项目作为「极致体积与引擎/UI 彻底解耦」架构探索，从零以纯 Rust + 原生 Win32/Direct2D 重写，其 DualSense 蓝牙完整协议与声学触觉方案致敬并参考了开源项目 [AkiR1n/DualFusion](https://github.com/AkiR1n/DualFusion)（含 `0x31`/`0x32`/`0x33`/`0x36`/`0x39`/`0xD4` 协议、6 Hz DC Blocker + 误差扩散 + -3 dBFS Soft-Knee Limiter、HidHide 安全接管、CoreAudio 防默认声卡劫持/4ch Quad 与 `usbip-win2` 4 接口复合设备架构研究）。

## `v0.3.0` 实战级核心进化

1. **独立高优先级物理 HID 读取线程（满速 250–1000 Hz 零轮询延迟 + 实时 Hz 遥测）**：
   - 将物理 DualSense / Edge 的 USB `0x01`（250–1000 Hz）与蓝牙 `0x31`（250–500 Hz）读取从主 worker 循环彻底拆出为独立高优先级线程（`THREAD_PRIORITY_ABOVE_NORMAL`），彻底消除 60 ms 轮询周期延迟；
   - `0xD4` 无线麦 Opus 上行帧立即直喂 `BluetoothPacer`；游戏手柄输入帧零分配直转 64 B USB `0x01` 报告并原子推入无锁分离的 `UsbipCompositeServer` EP `0x84` 环形队列（带瞬时唤醒通知，端到端输入转发延迟 `< 1 ms`）；
   - 内置零分配滑窗实时回报率测速器（`polling_hz`）与电量/充电状态原子发布，经 Named Pipe 快照同步至 Direct2D 主面板与系统托盘实时展示（如 `蓝牙 · 250 Hz` / `USB · 1000 Hz`）。
2. **原生 Win32 COM 音频护航模块（`audio_guard.rs`：防默认声卡劫持 + 自动四声道 Quadraphonic `0x33`）**：
   - 零外部重型音频 crate，直接调用 `MMDeviceEnumerator` + `IPolicyConfig` COM vtable + `IAudioEndpointVolume`；
   - **防默认声卡劫持（Anti-Hijack）**：在 `usbip-win2` 挂载虚拟 DualSense 复合声卡前快照当前非 DualSense 的系统默认播放/录制端点（Console/Multimedia/Communications），并在挂载后窗口内检测若 Windows 将默认声卡切至虚拟 DualSense 即静默还原为用户的原声卡；
   - **自动四声道 `0x33` 与 100% 音量就绪**：通过 PnP 父链精准识别虚拟 DualSense 播放端点（`VID_054C` & `PID_0CE6`/`0DF2` + 虚拟总线判定），自动将 2ch Stereo 升格为 48 kHz 4ch Quadraphonic（40 B `WAVEFORMATEXTENSIBLE`，`dwChannelMask = 0x33`）并设为 100% 非静音，Direct2D 诊断页实时展示声道状态（`4ch Quad 就绪` / `2ch` / `未挂载`）与一键触发/恢复按钮。
3. **一键 Windows Service 生命周期管理（免 UAC 开机常驻闭环）**：
   - 在 `service.rs` 落地完整原生 Win32 SCM 接口：`install_windows_service`（`CreateServiceW` 自动注册 `DualFusionNativeSvc`，`SERVICE_AUTO_START` + `LocalSystem`，注入 `--service --pipe-user-sid <SID>` 精确授权当前用户访问 Named Pipe）、`start_windows_service`、`stop_windows_service`、`uninstall_windows_service`（先平滑 `SERVICE_CONTROL_STOP` 再 `DeleteService`）；
   - `dualfusion-app` 接入 `--install-service` / `--uninstall-service` / `--start-service` / `--stop-service` CLI 参数（非管理员时自动通过 `ShellExecuteExW("runas")` 单次提权）及 Direct2D 诊断页交互按钮。
4. **智能 `opus.dll` 多路径自动发现 & 延续 `v0.2.0` 全协议栈**：
   - 自动按优先级探测：`DUALFUSION_OPUS_DLL` 环境变量 → 可执行文件同目录 → 工作目录 → `%LOCALAPPDATA%\Programs\DualFusion\opus.dll` → 系统 DLL 搜索路径，零配置自动点亮 160 kbps CBR 无线扬声器/耳机与无线麦，并在诊断页展示加载版本与路径；
   - 完整保留 `v0.2.0` 本地 loopback USB/IP v1.1.1 4 接口复合 DualSense/Edge Server、SDDL 保护 Named Pipe 守护进程与 6 Hz DC Blocker + 误差扩散 + `-3 dBFS` Soft-Knee Limiter + Sony `0x39` 双帧包。

## 实测体积与性能基准（Windows 11 x64，`v0.3.0`）

| 指标 | 实测结果 | 说明 |
| --- | --- | --- |
| **未压缩单文件 EXE** | **609,792 B（595.50 KB / 0.582 MB）** | `opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = "symbols"` |
| **ZIP 便携压缩包** | **~318 KB（0.31 MB）** | 含单文件 EXE + README + LICENSE，解压即用 |
| **PE 运行时依赖** | **仅 20 个 Windows 系统原生 DLL** | 零 `.NET`、零 `WinUI`、零 `WebView2`、零 `libgcc`/`vcruntime`、零第三方 DLL |
| **冷初始化耗时（`--self-check`）** | **16.26 ms** | 含 Direct2D/DirectWrite、矢量托盘图标、高分辨率定时器、USB/IP 环回自检、SDDL 管道与 CoreAudio `IPolicyConfig` 只读自检 |
| **完整 Direct2D 窗口首帧显示** | **32.70 ms** | GPU 加速暗色圆角窗口 + Per-Monitor V2 HiDPI（`--smoke-gui-ms 500`） |
| **无界面守护模式内存（`--engine-daemon`）** | **14.57 MB Working Set / 3.80 MB Private** | 零 GPU / 零窗口占用，支持 Windows Service 免 UAC 开机常驻 |
| **自检无窗口内存占用（`--self-check`）** | **17.11 MB Working Set / 4.73 MB Private** | 窗口最小化至托盘时自动释放 GPU `ID2D1HwndRenderTarget` |
| **单元与端到端测试** | **20 / 20 全部通过（0.34 s）** | 覆盖独立 HID 读线程 & 实时 Hz 测速、USB/IP HID IN 即时转发、`audio_guard` 40B `WAVEFORMATEXTENSIBLE`/VID-PID/防劫持、SCM 命令行/SDDL、`opus.dll` 多路径与全协议栈 |

## 架构与目录结构

```text
dualfusion-native/
├── Cargo.toml
├── LICENSE
├── README.md
└── crates/
    ├── dualfusion-core/         # 无 UI、零 GC 核心协议、DSP、USB/IP、AudioGuard、Named Pipe、SCM 与引擎宿主
    │   └── src/
    │       ├── protocol.rs      # CRC32、USB/BT 报告解析与封包、自适应扳机、0x02 透传与无损合并
    │       ├── dsp.rs           # 6Hz DC blocker、1150Hz LPF、误差扩散、-3dBFS soft-knee、0x32/0x33/0x36/0x39/0xD4
    │       ├── opus.rs          # opus.dll 多路径智能探测 (DUALFUSION_OPUS_DLL / 同目录 / DualFusion) 与 C ABI
    │       ├── pacer.rs         # CreateWaitableTimerExW 高分辨率 10.667ms 起搏器、0x39/0x36 切换与 PacerHandle
    │       ├── usbip.rs         # 本地 loopback USB/IP v1.1.1 Server、零分配锁分离 HID IN 队列与 usbip-win2 0.9.8.1 VHCI 适配
    │       ├── audio_guard.rs   # 纯 Rust + 原生 Win32 CoreAudio COM (MMDeviceEnumerator + IPolicyConfig vtable) 防劫持 & 4ch Quad 0x33
    │       ├── service.rs       # SDDL Win32 Named Pipe Server/Client、原生 SCM 服务安装/启停/卸载与 EngineHost
    │       ├── hid.rs           # SetupAPI/HID/CfgMgr32 物理枚举、防环回与独立高优先级 PhysicalHidReader + PollingRateMeter
    │       ├── hidhide.rs       # \\.\HidHide IOCTL、规则安全规划与崩溃守护恢复
    │       ├── bluetooth.rs     # Windows BluetoothAPIs 探测与 3 步首次配对引导 FSM
    │       └── config.rs        # 零 serde 独立配置持久化 (%APPDATA%\DualFusionNative\config.ini)
    └── dualfusion-app/          # 原生 Win32 + Direct2D/DirectWrite 客户端、托盘与守护/SCM CLI 入口
        └── src/
            ├── main.rs          # 窗口消息循环、--engine-daemon / --service / --install-service 等 CLI 与自检入口
            ├── ui.rs            # Direct2D 主控台（含实时 Hz 遥测）、3 步首次蓝牙引导页、驱动/AudioGuard/SCM 诊断页
            └── tray.rs          # 内存矢量 HICON、实时 Hz/电量托盘提示与右键菜单
```

## 运行模式与 CLI 参数

```powershell
# 默认模式：自动发现后台 Named Pipe 守护引擎（在线则无 UAC 挂载控制；否则无缝回退进程内引擎）
.\dualfusion-native.exe

# 无界面后台守护模式（可由管理员/计划任务启动，暴露 SDDL 保护的 \\.\pipe\DualFusionNative.Engine）
.\dualfusion-native.exe --engine-daemon

# 仅启动标准权限 Direct2D UI，等待并挂载后台守护引擎管道
.\dualfusion-native.exe --ui-only

# 一键免 UAC Windows Service 生命周期管理（非管理员时自动单次 UAC 提权）
.\dualfusion-native.exe --install-service     # 注册 DualFusionNativeSvc (开机自动启动 + 精确授权当前用户 SID)
.\dualfusion-native.exe --start-service       # 启动后台服务
.\dualfusion-native.exe --stop-service        # 停止后台服务
.\dualfusion-native.exe --uninstall-service   # 平滑停止并卸载服务

# 由 Windows SCM 调用的服务入口（支持 --pipe-user-sid <SID>）
.\dualfusion-native.exe --service --pipe-user-sid S-1-5-21-...

# 最小化启动到系统托盘
.\dualfusion-native.exe --minimized
```

## 构建与验证

```powershell
# 运行全工作区单元与端到端测试（20/20）
cargo test --workspace

# 编译体积优化 Release 单文件 EXE
cargo build --release

# 运行核心组件 + Direct2D + USB/IP + Named Pipe SDDL + AudioGuard/SCM 只读自检
.\target\release\dualfusion-native.exe --self-check

# 运行真实 GUI 窗口 + Direct2D 渲染 + 托盘端到端冒烟验证（500ms 后自动优雅退出）
.\target\release\dualfusion-native.exe --smoke-gui-ms 500
```

## 开源许可

本项目采用 [MIT License](./LICENSE) 开源。

