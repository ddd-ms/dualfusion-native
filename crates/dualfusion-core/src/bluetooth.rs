//! Live Windows Bluetooth radio / DualSense paired-device probe (`BluetoothAPIs`)
//! and 3-step First-Time DualSense Bluetooth Pairing Onboarding State Machine.

use windows::Win32::Devices::Bluetooth::{
    BluetoothFindDeviceClose, BluetoothFindFirstDevice, BluetoothFindFirstRadio,
    BluetoothFindNextDevice, BluetoothFindRadioClose, BluetoothGetRadioInfo,
    BluetoothIsConnectable, BLUETOOTH_DEVICE_INFO, BLUETOOTH_DEVICE_SEARCH_PARAMS,
    BLUETOOTH_FIND_RADIO_PARAMS, BLUETOOTH_RADIO_INFO,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE};

use crate::usbip::open_shell_uri;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PairedDualSenseInfo {
    pub name: String,
    pub address: u64,
    pub connected: bool,
    pub remembered: bool,
    pub is_edge: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BluetoothEnvironment {
    pub has_adapter: bool,
    pub radio_enabled: bool,
    pub radio_name: String,
    pub paired_controllers: Vec<PairedDualSenseInfo>,
}

impl BluetoothEnvironment {
    pub fn has_paired_dualsense(&self) -> bool {
        !self.paired_controllers.is_empty()
    }

    pub fn has_connected_dualsense_bt(&self) -> bool {
        self.paired_controllers.iter().any(|c| c.connected)
    }
}

/// Checks whether a Bluetooth device friendly name matches Sony DualSense / DualSense Edge.
pub fn is_dualsense_bt_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("dualsense")
        || lower.contains("wireless controller")
        || lower.contains("ps5")
}

/// Probes the local Windows Bluetooth radio and paired/connected DualSense controllers via `BluetoothAPIs`.
pub fn probe_bluetooth_environment() -> BluetoothEnvironment {
    let mut env = BluetoothEnvironment::default();

    let radio_params = BLUETOOTH_FIND_RADIO_PARAMS {
        dwSize: std::mem::size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32,
    };
    let mut radio_handle = HANDLE::default();
    let find_radio = unsafe { BluetoothFindFirstRadio(&radio_params, &mut radio_handle) };
    let Ok(find_radio) = find_radio else {
        return env;
    };

    env.has_adapter = true;
    let mut info = BLUETOOTH_RADIO_INFO {
        dwSize: std::mem::size_of::<BLUETOOTH_RADIO_INFO>() as u32,
        ..Default::default()
    };
    if unsafe { BluetoothGetRadioInfo(radio_handle, &mut info) } == 0 {
        let end = info.szName.iter().position(|&c| c == 0).unwrap_or(info.szName.len());
        env.radio_name = String::from_utf16_lossy(&info.szName[..end]);
    }
    env.radio_enabled = unsafe { BluetoothIsConnectable(radio_handle).as_bool() };

    let search = BLUETOOTH_DEVICE_SEARCH_PARAMS {
        dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32,
        fReturnAuthenticated: true.into(),
        fReturnRemembered: true.into(),
        fReturnUnknown: false.into(),
        fReturnConnected: true.into(),
        fIssueInquiry: false.into(),
        cTimeoutMultiplier: 0,
        hRadio: radio_handle,
    };
    let mut dev_info = BLUETOOTH_DEVICE_INFO {
        dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
        ..Default::default()
    };
    if let Ok(h_dev) = unsafe { BluetoothFindFirstDevice(&search, &mut dev_info) } {
        loop {
            let end = dev_info
                .szName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(dev_info.szName.len());
            let name = String::from_utf16_lossy(&dev_info.szName[..end]);
            if is_dualsense_bt_name(&name) {
                let addr = unsafe { dev_info.Address.Anonymous.ullLong };
                let is_edge = name.to_ascii_lowercase().contains("edge");
                env.paired_controllers.push(PairedDualSenseInfo {
                    name,
                    address: addr,
                    connected: dev_info.fConnected.as_bool(),
                    remembered: dev_info.fRemembered.as_bool(),
                    is_edge,
                });
            }
            if unsafe { BluetoothFindNextDevice(h_dev, &mut dev_info) }.is_err() {
                break;
            }
        }
        unsafe {
            let _ = BluetoothFindDeviceClose(h_dev);
        }
    }

    unsafe {
        let _ = CloseHandle(radio_handle);
        let _ = BluetoothFindRadioClose(find_radio);
    }
    env
}

/// Opens Windows 10/11 Bluetooth pairing settings (`ms-settings:bluetooth`).
pub fn open_windows_bluetooth_settings() -> bool {
    open_shell_uri("ms-settings:bluetooth")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnboardingStep {
    /// No Bluetooth adapter detected on Windows.
    NoAdapter,
    /// Bluetooth adapter detected, but radio is switched off.
    RadioOff,
    /// Radio ready; guide user through 3-step `Create + PS` pairing & `ms-settings:bluetooth`.
    PairGuideCreatePs,
    /// DualSense is paired in Windows; ask user to tap `PS` to wake and connect.
    PairedWaitingConnect,
    /// DualSense just connected via Bluetooth; auto-engaging Full-Feature Engine!
    ConnectedEngagingFull,
    /// DualSense connected over Bluetooth with Full-Feature Mode active.
    FullFeatureReady,
}

impl OnboardingStep {
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::NoAdapter => 0,
            Self::RadioOff => 1,
            Self::PairGuideCreatePs => 2,
            Self::PairedWaitingConnect => 3,
            Self::ConnectedEngagingFull => 4,
            Self::FullFeatureReady => 5,
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::NoAdapter,
            1 => Self::RadioOff,
            2 => Self::PairGuideCreatePs,
            3 => Self::PairedWaitingConnect,
            4 => Self::ConnectedEngagingFull,
            5 => Self::FullFeatureReady,
            _ => Self::PairGuideCreatePs,
        }
    }

    pub const fn step_number(self) -> u8 {
        match self {
            Self::NoAdapter | Self::RadioOff => 0,
            Self::PairGuideCreatePs => 1,
            Self::PairedWaitingConnect => 2,
            Self::ConnectedEngagingFull | Self::FullFeatureReady => 3,
        }
    }

    pub const fn title_zh(self) -> &'static str {
        match self {
            Self::NoAdapter => "未检测到蓝牙适配器",
            Self::RadioOff => "请先开启 Windows 蓝牙开关",
            Self::PairGuideCreatePs => "首次蓝牙配对（Create + PS 3步引导）",
            Self::PairedWaitingConnect => "已发现配对手柄，按一下 PS 键唤醒连接",
            Self::ConnectedEngagingFull => "蓝牙已连上，正在自动衔接满血模式…",
            Self::FullFeatureReady => "蓝牙满血模式已就绪",
        }
    }

    pub const fn detail_zh(self) -> &'static str {
        match self {
            Self::NoAdapter => "请插入支持蓝牙 5.0+ 的适配器，或改用 USB 有线直连。",
            Self::RadioOff => "检测到蓝牙硬件但开关处于关闭状态，点击下方按钮一键打开系统蓝牙设置。",
            Self::PairGuideCreatePs => "① 拔掉 USB 线并关机  ② 同时长按 Create + PS 键 3 秒至灯条双闪  ③ 点击打开蓝牙设置添加「DualSense Wireless Controller」。",
            Self::PairedWaitingConnect => "Windows 蓝牙列表中已配对 DualSense，轻按手柄 PS 键即可自动回连并进入满血模式。",
            Self::ConnectedEngagingFull => "已检测到 DualSense 蓝牙连接，正在激活 0x31 扩展报告与声学触觉起搏引擎。",
            Self::FullFeatureReady => "支持高清声学触觉 (0x32)、Opus 双帧/单帧音频 (0x39/0x36) 与游戏自适应扳机透传。",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnboardingTransition {
    pub step: OnboardingStep,
    /// Becomes `true` on the exact transition into Bluetooth connectivity so the engine auto-engages BT Full Mode.
    pub auto_engage_full_mode: bool,
}

/// Deterministic state machine driving First-Time DualSense Bluetooth Pairing & Auto-Handoff.
#[derive(Debug, Clone)]
pub struct BtOnboardingFsm {
    step: OnboardingStep,
    saw_unconnected_bt: bool,
    auto_engaged: bool,
}

impl BtOnboardingFsm {
    pub const fn new() -> Self {
        Self {
            step: OnboardingStep::PairGuideCreatePs,
            saw_unconnected_bt: false,
            auto_engaged: false,
        }
    }

    pub const fn step(&self) -> OnboardingStep {
        self.step
    }

    pub fn reset(&mut self) {
        self.saw_unconnected_bt = false;
        self.auto_engaged = false;
        self.step = OnboardingStep::PairGuideCreatePs;
    }

    /// Evaluates live Bluetooth adapter/device state + physical HID BT status + full-mode activation.
    pub fn evaluate(
        &mut self,
        bt_env: &BluetoothEnvironment,
        hid_bt_connected: bool,
        bt_full_mode_active: bool,
        _usbip_ready: bool,
    ) -> OnboardingTransition {
        let bt_connected = hid_bt_connected || bt_env.has_connected_dualsense_bt();

        let next = if !bt_env.has_adapter && !hid_bt_connected {
            self.saw_unconnected_bt = true;
            self.auto_engaged = false;
            OnboardingStep::NoAdapter
        } else if !bt_env.radio_enabled && !bt_connected {
            self.saw_unconnected_bt = true;
            self.auto_engaged = false;
            OnboardingStep::RadioOff
        } else if bt_connected {
            if bt_full_mode_active {
                OnboardingStep::FullFeatureReady
            } else {
                OnboardingStep::ConnectedEngagingFull
            }
        } else if bt_env.has_paired_dualsense() {
            self.saw_unconnected_bt = true;
            self.auto_engaged = false;
            OnboardingStep::PairedWaitingConnect
        } else {
            self.saw_unconnected_bt = true;
            self.auto_engaged = false;
            OnboardingStep::PairGuideCreatePs
        };

        let should_auto_engage = bt_connected
            && !bt_full_mode_active
            && self.saw_unconnected_bt
            && !self.auto_engaged;
        if should_auto_engage {
            self.auto_engaged = true;
        }
        self.step = next;

        OnboardingTransition {
            step: next,
            auto_engage_full_mode: should_auto_engage,
        }
    }
}

impl Default for BtOnboardingFsm {
    fn default() -> Self {
        Self::new()
    }
}
