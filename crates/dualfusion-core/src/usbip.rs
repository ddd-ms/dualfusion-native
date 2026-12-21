//! `usbip-win2` composite virtual DualSense USB/IP v1.1.1 protocol framing,
//! authentic 4-interface DualSense USB descriptors (UAC1 4ch Speaker+Haptics + Mic + HID),
//! and Windows driver stack detection & one-click installation guidance.

use windows::core::PCWSTR;
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE,
    SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::hidhide::HidHideDriver;
use crate::opus::probe_libopus_version;
use crate::protocol::{ControllerModel, SONY_VID};

pub const USBIP_PROTOCOL_VERSION: u16 = 0x0111;
pub const OP_REQ_DEVLIST: u16 = 0x8005;
pub const OP_REP_DEVLIST: u16 = 0x0005;
pub const OP_REQ_IMPORT: u16 = 0x8003;
pub const OP_REP_IMPORT: u16 = 0x0003;

pub const USBIP_CMD_SUBMIT: u32 = 0x0001;
pub const USBIP_CMD_UNLINK: u32 = 0x0002;
pub const USBIP_RET_SUBMIT: u32 = 0x0003;
pub const USBIP_RET_UNLINK: u32 = 0x0004;

pub const USBIP_DIR_OUT: u32 = 0;
pub const USBIP_DIR_IN: u32 = 1;

pub const URL_USBIP_WIN2: &str = "https://github.com/vadimgrn/usbip-win2/releases";
pub const URL_HIDHIDE: &str = "https://github.com/nefarius/HidHide/releases";
pub const URL_VIGEMBUS: &str = "https://github.com/nefarius/ViGEmBus/releases";

/// USB/IP v1.1.1 operation header (8 bytes, big-endian network order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbipOpHeader {
    pub version: u16,
    pub code: u16,
    pub status: u32,
}

impl UsbipOpHeader {
    pub const LEN: usize = 8;

    pub const fn new(code: u16, status: u32) -> Self {
        Self {
            version: USBIP_PROTOCOL_VERSION,
            code,
            status,
        }
    }

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out[0..2].copy_from_slice(&self.version.to_be_bytes());
        out[2..4].copy_from_slice(&self.code.to_be_bytes());
        out[4..8].copy_from_slice(&self.status.to_be_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < Self::LEN {
            return None;
        }
        Some(Self {
            version: u16::from_be_bytes([raw[0], raw[1]]),
            code: u16::from_be_bytes([raw[2], raw[3]]),
            status: u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]),
        })
    }
}

/// USB/IP basic URB header (20 bytes, big-endian) preceding CMD_SUBMIT / RET_SUBMIT payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbipHeaderBasic {
    pub command: u32,
    pub seqnum: u32,
    pub devid: u32,
    pub direction: u32,
    pub ep: u32,
}

impl UsbipHeaderBasic {
    pub const LEN: usize = 20;

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out[0..4].copy_from_slice(&self.command.to_be_bytes());
        out[4..8].copy_from_slice(&self.seqnum.to_be_bytes());
        out[8..12].copy_from_slice(&self.devid.to_be_bytes());
        out[12..16].copy_from_slice(&self.direction.to_be_bytes());
        out[16..20].copy_from_slice(&self.ep.to_be_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < Self::LEN {
            return None;
        }
        Some(Self {
            command: u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]),
            seqnum: u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]),
            devid: u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]),
            direction: u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]),
            ep: u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]),
        })
    }
}

/// Composite DualSense USB device descriptor (18 bytes) exposed to `usbip-win2` UDE VHCI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompositeDeviceIdentity {
    pub vid: u16,
    pub pid: u16,
    pub bcd_device: u16,
    pub num_interfaces: u8,
    pub bus_id: &'static str,
}

impl CompositeDeviceIdentity {
    pub const fn for_model(model: ControllerModel) -> Self {
        Self {
            vid: SONY_VID,
            pid: model.pid(),
            bcd_device: 0x0100,
            // MI_00 UAC1 Control, MI_01 UAC1 4ch Speaker+Haptics Out, MI_02 UAC1 Mic In, MI_03 HID Gamepad
            num_interfaces: 4,
            bus_id: match model {
                ControllerModel::DualSense => "1-1",
                ControllerModel::DualSenseEdge => "1-2",
            },
        }
    }

    pub fn usb_device_descriptor(&self) -> [u8; 18] {
        let mut d = [0u8; 18];
        d[0] = 18;   // bLength
        d[1] = 0x01; // DT_DEVICE
        d[2] = 0x00; // bcdUSB = 2.00
        d[3] = 0x02;
        d[4] = 0x00; // per-interface class (composite)
        d[5] = 0x00;
        d[6] = 0x00;
        d[7] = 64;   // bMaxPacketSize0
        d[8..10].copy_from_slice(&self.vid.to_le_bytes());
        d[10..12].copy_from_slice(&self.pid.to_le_bytes());
        d[12..14].copy_from_slice(&self.bcd_device.to_le_bytes());
        d[14] = 1; // iManufacturer ("Sony Interactive Entertainment")
        d[15] = 2; // iProduct ("DualSense Wireless Controller")
        d[16] = 3; // iSerialNumber
        d[17] = 1; // bNumConfigurations
        d
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverState {
    NotInstalled,
    InstalledStopped,
    Running,
}

impl DriverState {
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Running | Self::InstalledStopped)
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Running => "已就绪",
            Self::InstalledStopped => "已安装(按需启动)",
            Self::NotInstalled => "未安装",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DriverStackStatus {
    pub usbip_win2: DriverState,
    pub hidhide: DriverState,
    pub vigembus: DriverState,
    pub opus_available: bool,
    pub opus_version: String,
    pub windows_service_installed: bool,
}

impl Default for DriverStackStatus {
    fn default() -> Self {
        Self {
            usbip_win2: DriverState::NotInstalled,
            hidhide: DriverState::NotInstalled,
            vigembus: DriverState::NotInstalled,
            opus_available: false,
            opus_version: String::new(),
            windows_service_installed: false,
        }
    }
}

impl DriverStackStatus {
    pub fn bt_full_ready(&self) -> bool {
        self.usbip_win2.is_ready()
    }
}

fn query_scm_service(scm: SC_HANDLE, names: &[&str]) -> DriverState {
    for name in names {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        if let Ok(svc) = unsafe { OpenServiceW(scm, PCWSTR(wide.as_ptr()), SERVICE_QUERY_STATUS) } {
            let mut st = SERVICE_STATUS::default();
            let state = if unsafe { QueryServiceStatus(svc, &mut st) }.is_ok() {
                if st.dwCurrentState == SERVICE_RUNNING {
                    DriverState::Running
                } else {
                    DriverState::InstalledStopped
                }
            } else {
                DriverState::InstalledStopped
            };
            unsafe {
                let _ = CloseServiceHandle(svc);
            }
            return state;
        }
    }
    DriverState::NotInstalled
}

/// Probes all optional Windows drivers (`usbip-win2`, `HidHide`, `ViGEmBus`, `libopus`, and DualFusion Service).
pub fn inspect_driver_stack() -> DriverStackStatus {
    let mut status = DriverStackStatus::default();
    if let Ok(scm) = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) } {
        status.usbip_win2 = query_scm_service(
            scm,
            &["usbip2_ude", "usbip_vhci", "usbip2_vhci", "usbip_ude"],
        );
        status.hidhide = query_scm_service(scm, &["HidHide"]);
        status.vigembus = query_scm_service(scm, &["ViGEmBus"]);
        status.windows_service_installed =
            query_scm_service(scm, &["DualFusionNativeSvc"]) != DriverState::NotInstalled;
        unsafe {
            let _ = CloseServiceHandle(scm);
        }
    }

    if HidHideDriver::is_available() {
        status.hidhide = DriverState::Running;
    }

    if let Some(ver) = probe_libopus_version() {
        status.opus_available = true;
        status.opus_version = ver.to_string();
    }
    status
}

/// Launches an official driver download/install page or Windows Settings URI via `ShellExecuteW`.
pub fn open_shell_uri(uri: &str) -> bool {
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = uri.encode_utf16().chain(std::iter::once(0)).collect();
    let res = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    (res.0 as isize) > 32
}

pub fn open_usbip_install_guide() -> bool {
    open_shell_uri(URL_USBIP_WIN2)
}

pub fn open_hidhide_install_guide() -> bool {
    open_shell_uri(URL_HIDHIDE)
}

pub fn open_vigem_install_guide() -> bool {
    open_shell_uri(URL_VIGEMBUS)
}
