# DualFusion Native (Rust + Win32 / Direct2D)

面向 Windows 10/11 x64 的全自包含、**零 .NET / 零 WinUI / 零 WebView2 运行时依赖**的原生 DualSense / DualSense Edge 蓝牙满血连接工具（单文件 Release EXE 仅 **461.5 KB**，便携 ZIP 仅 **243.8 KB**）。

> **致敬与协议参考声明**：本项目作为「极致体积与引擎/UI 解耦」架构探索，从零以纯 Rust + 原生 Win32/Direct2D 重写，其 DualSense 蓝牙完整协议与声学触觉方案致敬并参考了开源项目 [AkiR1n/DualFusion](https://github.com/AkiR1n/DualFusion)（特别是 `0x31`/`0x32`/`0x33`/`0x36`/`0xD4` 协议细节、二阶巴特沃斯低通滤波与 4ch 抽样、HidHide 安全接管与 `usbip-win2` 复合设备架构研究）。

## 实测体积与性能基准（Windows 11 x64）

| 指标 | 实测结果 | 说明 |
| --- | --- | --- |
| **未压缩单文件 EXE** | **472,576 B（461.50 KB / 0.451 MB）** | `opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = "symbols"` |
| **ZIP 便携压缩包** | **249,675 B（243.82 KB / 0.238 MB）** | 压缩率 52.8%，解压即用 |
| **PE 运行时依赖** | **仅 18 个 Windows 系统原生 DLL** | 零 `.NET`、零 `WinUI`、零 `WebView2Loader.dll`、零 `libgcc`/`vcruntime` |
| **冷初始化耗时（`--self-check`）** | **12.77 ms** | 含 Direct2D/DirectWrite、矢量托盘图标、高分辨率定时器与后台引擎启动 |
| **完整 Direct2D 窗口首帧显示** | **24.59 ms** | GPU 加速暗色圆角窗口 + Per-Monitor V2 HiDPI |
| **后台驻留内存占用** | **13.72 MB Working Set / 4.59 MB Private** | 窗口最小化到托盘时自动释放 GPU `ID2D1HwndRenderTarget` |
| **单元测试** | **12 / 12 全部通过** | 覆盖全协议栈、DSP/重采样、实时起搏线程、HidHide、USB/IP 与蓝牙引导 FSM |

## 架构亮点

- **零外部运行时、极致体积**：采用 Rust (`x86_64-pc-windows-gnu` 自包含链接) + 原生 Win32 + Direct2D / DirectWrite，仅依赖 Windows 系统自带 DLL（`d2d1.dll`、`dwrite.dll`、`dwmapi.dll`、`hid.dll`、`setupapi.dll`、`cfgmgr32.dll`、`bluetoothapis.dll` 等）。
- **引擎 / UI 彻底解耦**：
  - `crates/dualfusion-core`：无 UI、零 GC 的核心协议与引擎库（支持进程内宿主，并预留 `\\.\pipe\DualFusionNative.Engine` 命名管道 IPC 协议以便后续无 UAC 后台 Windows Service 模式）。
  - `crates/dualfusion-app`：原生 Direct2D/DirectWrite 暗色高 DPI 主控台 + 内存动态绘制矢量托盘图标（零外置 `.ico` 资源）+ 3 步首次蓝牙配对引导。
- **完整 DualSense 蓝牙满血协议栈**：
  - USB `0x01`/`0x02` 与蓝牙 `0x01`/`0x31`（IEEE CRC32 `0xA1`/`0xA2`）完整输入解析与输出封包（含蓝牙简报滚动计数防泄漏防护）；
  - 蓝牙高清声学触觉 `0x32` / 状态复用 `0x33`（Win10/11 `CreateWaitableTimerExW(HIGH_RESOLUTION)` 精确 10.667 ms 起搏 + 1150 Hz 二阶巴特沃斯低通滤波 + 4ch 16:1 抽样至 3 kHz 立体声 PCM）；
  - `libopus` (`opus.dll`) 零硬依赖动态加载：48 kHz 160 kbps CBR CELT 立体声扬声器/3.5mm 耳机（`0x36`，含 512→480 时钟比线性重采样）与 `0xD4` 48 kHz 单声道无线麦克风上行解码（缺失 `opus.dll` 时自动平滑降级为 `0x32` 纯触觉）；
  - 游戏 USB `0x02` 自适应扳机 / 灯条无损透传合并（`merge_state_body47`）与 Voice-Coil DSP 初始化；
  - `\\.\HidHide` 原生 IOCTL 防双输入接管、安全规则规划器与 `--filter-guard <pid>` 崩溃自动恢复守护；
  - `usbip-win2` USB/IP v1.1.1 复合设备协议帧 + DualSense 4 接口复合描述符 + 驱动栈实时检测与一键安装引导；
  - Windows `BluetoothAPIs` 实时蓝牙适配器/已配对 DualSense 探测 + 3 步 `Create + PS` 首次连接引导状态机（一键打开 `ms-settings:bluetooth`，连上后自动衔接蓝牙满血模式）。

## 目录结构

```text
dualfusion-native/
├── Cargo.toml
├── LICENSE
├── README.md
└── crates/
    ├── dualfusion-core/         # 核心协议、DSP、蓝牙起搏器、HidHide、USB/IP、蓝牙引导 FSM、引擎宿主
    │   └── src/
    │       ├── protocol.rs      # CRC32、USB/BT 报告解析与封包、自适应扳机、0x02 透传与无损合并
    │       ├── dsp.rs           # 1150Hz 巴特沃斯低通滤波、4ch 抽样、512→480 重采样、0x32/0x33/0x36/0xD4
    │       ├── opus.rs          # opus.dll 动态 LoadLibraryW C ABI 接口与测试 Mock
    │       ├── pacer.rs         # CreateWaitableTimerExW 高分辨率 10.667ms 起搏器与自检波形
    │       ├── hid.rs           # SetupAPI/HID/CfgMgr32 物理枚举、防环回与异步超时 I/O
    │       ├── hidhide.rs       # \\.\HidHide IOCTL、规则安全规划与崩溃守护恢复
    │       ├── usbip.rs         # USB/IP v1.1.1 协议帧、复合描述符与驱动状态探测
    │       ├── bluetooth.rs     # Windows BluetoothAPIs 探测与 3 步首次配对引导 FSM
    │       ├── config.rs        # 零 serde 独立配置持久化 (%APPDATA%\DualFusionNative\config.ini)
    │       └── service.rs       # 引擎/UI 解耦宿主与 Windows Service 命名管道协议
    └── dualfusion-app/          # 原生 Win32 + Direct2D/DirectWrite 客户端与系统托盘
        └── src/
            ├── main.rs          # 窗口消息循环、DWM 深色圆角、单实例互斥、自检入口
            ├── ui.rs            # Direct2D 主控台、3 步首次蓝牙引导页、驱动诊断页
            └── tray.rs          # 内存矢量 HICON 与托盘右键菜单
```

## 构建与验证

```powershell
# 运行全工作区单元测试
cargo test --workspace

# 编译体积优化 Release 单文件 EXE
cargo build --release

# 运行核心组件 + Direct2D + 内存自检
.\target\release\dualfusion-native.exe --self-check

# 运行真实 GUI 窗口 + Direct2D 渲染 + 托盘端到端冒烟验证（500ms 后自动优雅退出）
.\target\release\dualfusion-native.exe --smoke-gui-ms 500
```

## 开源许可

本项目采用 [MIT License](./LICENSE) 开源。

