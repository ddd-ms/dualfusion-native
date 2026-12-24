# DualFusion Native (Rust + Win32 / Direct2D)

面向 Windows 10/11 x64 的全自包含、**零 .NET / 零 WinUI / 零 WebView2 运行时依赖**的原生 DualSense / DualSense Edge 蓝牙满血连接工具（`v0.2.0` 单文件 Release EXE 仅 **549.50 KB**，便携 ZIP 仅 **~294 KB**，仍远低于 1 MB）。

> **致敬与协议参考声明**：本项目作为「极致体积与引擎/UI 彻底解耦」架构探索，从零以纯 Rust + 原生 Win32/Direct2D 重写，其 DualSense 蓝牙完整协议与声学触觉方案致敬并参考了开源项目 [AkiR1n/DualFusion](https://github.com/AkiR1n/DualFusion)（含 `0x31`/`0x32`/`0x33`/`0x36`/`0x39`/`0xD4` 协议、6 Hz DC Blocker + 误差扩散 + -3 dBFS Soft-Knee Limiter、HidHide 安全接管与 `usbip-win2` 4 接口复合设备架构研究）。

## `v0.2.0` 核心进化

1. **本地 loopback USB/IP v1.1.1 虚拟复合 DualSense / Edge Server + 全套 USB/HID/UAC1 URB 引擎**：
   - 内置 `127.0.0.1` TCP USB/IP v1.1.1 服务端，完整实现 `OP_REQ_DEVLIST`/`OP_REP_DEVLIST`、`OP_REQ_IMPORT`/`OP_REP_IMPORT` 与 `USBIP_CMD_SUBMIT`/`USBIP_RET_SUBMIT`/`USBIP_CMD_UNLINK`/`USBIP_RET_UNLINK`；
   - 完整构造标准 DualSense (`054C:0CE6`) 与 DualSense Edge (`054C:0DF2`) 的 **4 接口复合 USB 描述符集**（227 B Configuration Descriptor：MI_00 UAC1 Control、MI_01 UAC1 4ch 48 kHz Speaker+Haptics ISO Out、MI_02 UAC1 2ch 48 kHz Mic ISO In、MI_03 HID Gamepad + 真实 273 B Sony HID Report Descriptor + String Descriptors）；
   - 完整响应 EP0 控制请求（`GET_DESCRIPTOR`、`SET_CONFIGURATION`、`SET_INTERFACE`、HID `GET_REPORT` Feature `0x05`/`0x20`/`0x09` 与 `SET_REPORT`、UAC1 音量/静音 `GET_CUR`/`SET_CUR`/`GET_MIN`/`GET_MAX`/`GET_RES` 实时同步至 `BluetoothPacer`）；
   - 全双工数据面直通：EP `0x84` HID Interrupt IN 实时推送 64 B USB `0x01` 报告、EP `0x03` HID Interrupt OUT 拦截游戏 `0x02` 自适应扳机/灯条/震动无缝透传蓝牙、EP `0x01` UAC1 ISO OUT 将 4ch 48 kHz PCM 直接泵入 `haptic_ring`/`audio_ring`、EP `0x82` UAC1 ISO IN 将 `0xD4` 解码无线麦 PCM 返回虚拟麦克风；
   - 原生适配 **`usbip-win2 0.9.8.1+`** VHCI 设备接口枚举与 `IOCTL_USBIP_VHCI_PLUGIN_HARDWARE_ONCE`/`PLUGOUT_HARDWARE`（含 `usbip.exe` 自动回退及未安装/非管理员优雅提示）。
2. **真实 Win32 Named Pipe IPC + 无 UAC 后台守护 / Windows Service 运行模式**：
   - 落地受当前用户 SID SDDL/DACL 安全描述符保护的 Win32 Named Pipe 服务端/客户端（`\\.\pipe\DualFusionNative.Engine`），支持并发连接、双向 `ServiceCommand` 执行与 `EngineSnapshot` 实时快照查询/订阅推送（`GET_SNAPSHOT` / `SUBSCRIBE`）；
   - 新增 `--engine-daemon`（无界面、零 GPU 后台引擎常驻，实测仅 12.32 MB Working Set / 3.59 MB Private）、`--service`（原生 Windows Service `DualFusionNativeSvc` SCM 入口）与 `--ui-only` / 自动发现模式（启动 UI 时若检测到后台引擎管道在线即以标准权限无 UAC 挂载控制；否则无缝回退进程内引擎）。
3. **对齐上游最新蓝牙高清触觉 DSP & Sony `0x39` 双帧音频包**：
   - 集成 1 阶 ~6.1 Hz DC Blocker（彻底消除直流偏置误触发）+ 有泄漏 1 阶误差扩散（保留草地马蹄/拔刀等低于 0.5 LSB 的细腻微触觉）+ `-3 dBFS`（23170）平滑 `tanh` Soft-Knee Limiter（防高爆发破音）；
   - 支持 Sony 官方 547 字节 **`0x39` 双帧批量音频+触觉包**（21.333 ms / 46.875 pkt/s，零冗余填充、蓝牙射频发包率减半），并可按需切换至单帧 `0x36`。

## 实测体积与性能基准（Windows 11 x64，`v0.2.0`）

| 指标 | 实测结果 | 说明 |
| --- | --- | --- |
| **未压缩单文件 EXE** | **562,688 B（549.50 KB / 0.537 MB）** | `opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = "symbols"` |
| **ZIP 便携压缩包** | **~294 KB（0.29 MB）** | 含单文件 EXE + README + LICENSE，解压即用 |
| **PE 运行时依赖** | **仅 19 个 Windows 系统原生 DLL** | 零 `.NET`、零 `WinUI`、零 `WebView2`、零 `libgcc`/`vcruntime`（相对 v0.1.0 仅增系统原生 `ws2_32.dll`） |
| **冷初始化耗时（`--self-check`）** | **15.93 ms** | 含 Direct2D/DirectWrite、矢量托盘图标、高分辨率定时器、USB/IP 环回自检与 SDDL 管道自检 |
| **完整 Direct2D 窗口首帧显示** | **31.73 ms** | GPU 加速暗色圆角窗口 + Per-Monitor V2 HiDPI（`--smoke-gui-ms 500`） |
| **无界面守护模式内存（`--engine-daemon`）** | **12.32 MB Working Set / 3.59 MB Private** | 零 GPU / 零窗口占用，支持 Windows Service / 计划任务无 UAC 常驻 |
| **自检无窗口内存占用（`--self-check`）** | **14.84 MB Working Set / 5.09 MB Private** | 窗口最小化至托盘时自动释放 GPU `ID2D1HwndRenderTarget` |
| **单元与端到端测试** | **15 / 15 全部通过（0.38 s）** | 覆盖真实 TCP USB/IP 全闭环、真实 Win32 Named Pipe SDDL 双向/推送闭环、DSP/`0x39` 与全协议栈 |

## 架构与目录结构

```text
dualfusion-native/
├── Cargo.toml
├── LICENSE
├── README.md
└── crates/
    ├── dualfusion-core/         # 无 UI、零 GC 核心协议、DSP、USB/IP、Named Pipe、蓝牙起搏与引擎宿主
    │   └── src/
    │       ├── protocol.rs      # CRC32、USB/BT 报告解析与封包、自适应扳机、0x02 透传与无损合并
    │       ├── dsp.rs           # 6Hz DC blocker、1150Hz LPF、误差扩散、-3dBFS soft-knee、0x32/0x33/0x36/0x39/0xD4
    │       ├── opus.rs          # opus.dll 动态 LoadLibraryW C ABI 接口与测试 Mock
    │       ├── pacer.rs         # CreateWaitableTimerExW 高分辨率 10.667ms 起搏器、0x39/0x36 切换与 PacerHandle
    │       ├── usbip.rs         # 本地 loopback USB/IP v1.1.1 Server、4 接口 DualSense/Edge 描述符、EP0/HID/UAC1 URB 与 usbip-win2 0.9.8.1 VHCI 适配
    │       ├── service.rs       # SDDL Win32 Named Pipe Server/Client、实时快照推送、Windows Service 与 EngineHost
    │       ├── hid.rs           # SetupAPI/HID/CfgMgr32 物理枚举、防环回与异步超时 I/O
    │       ├── hidhide.rs       # \\.\HidHide IOCTL、规则安全规划与崩溃守护恢复
    │       ├── bluetooth.rs     # Windows BluetoothAPIs 探测与 3 步首次配对引导 FSM
    │       └── config.rs        # 零 serde 独立配置持久化 (%APPDATA%\DualFusionNative\config.ini)
    └── dualfusion-app/          # 原生 Win32 + Direct2D/DirectWrite 客户端、托盘与守护入口
        └── src/
            ├── main.rs          # 窗口消息循环、--engine-daemon / --service / --ui-only、单实例与自检入口
            ├── ui.rs            # Direct2D 主控台、3 步首次蓝牙引导页、驱动与 USB/IP/IPC 诊断页
            └── tray.rs          # 内存矢量 HICON 与托盘右键菜单
```

## 运行模式与 CLI 参数

```powershell
# 默认模式：自动发现后台 Named Pipe 守护引擎（在线则无 UAC 挂载控制；否则无缝回退进程内引擎）
.\dualfusion-native.exe

# 无界面后台守护模式（可由管理员/计划任务启动，暴露 SDDL 保护的 \\.\pipe\DualFusionNative.Engine）
.\dualfusion-native.exe --engine-daemon

# 仅启动标准权限 Direct2D UI，等待并挂载后台守护引擎管道
.\dualfusion-native.exe --ui-only

# 作为 Windows Service (DualFusionNativeSvc) 由 SCM 启动
.\dualfusion-native.exe --service

# 最小化启动到系统托盘
.\dualfusion-native.exe --minimized
```

## 构建与验证

```powershell
# 运行全工作区单元与端到端测试（15/15）
cargo test --workspace

# 编译体积优化 Release 单文件 EXE
cargo build --release

# 运行核心组件 + Direct2D + USB/IP + Named Pipe SDDL 自检
.\target\release\dualfusion-native.exe --self-check

# 运行真实 GUI 窗口 + Direct2D 渲染 + 托盘端到端冒烟验证（500ms 后自动优雅退出）
.\target\release\dualfusion-native.exe --smoke-gui-ms 500
```

## 开源许可

本项目采用 [MIT License](./LICENSE) 开源。

