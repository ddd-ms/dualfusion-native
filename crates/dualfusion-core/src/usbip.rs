//! Local loopback USB/IP v1.1.1 virtual composite DualSense / DualSense Edge server,
//! authentic 4-interface Sony USB descriptors (MI_00 UAC1 Control, MI_01 UAC1 4ch 48kHz
//! Speaker+Haptics ISO Out, MI_02 UAC1 48kHz Mic ISO In, MI_03 HID Gamepad + 273B Sony
//! HID Report Descriptor), full EP0/HID/UAC1 URB engine, and `usbip-win2 0.9.8.1` VHCI
//! device enumeration & IOCTL/`usbip.exe` attach adapter.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, GENERIC_READ,
    GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE,
    SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::dsp::{map_host_mic_db_to_pct, map_host_speaker_db_to_pct};
use crate::hidhide::HidHideDriver;
use crate::opus::probe_libopus_info;
use crate::pacer::PacerHandle;
use crate::protocol::{
    strip_to_usb_input_body63, ControllerModel, SONY_VID, USB_INPUT_REPORT_LEN,
};

pub const USBIP_PROTOCOL_VERSION: u16 = 0x0111;
pub const USBIP_DEFAULT_PORT: u16 = 3240;

pub const OP_REQ_DEVLIST: u16 = 0x8005;
pub const OP_REP_DEVLIST: u16 = 0x0005;
pub const OP_REQ_IMPORT: u16 = 0x8003;
pub const OP_REP_IMPORT: u16 = 0x0003;

pub const USBIP_ST_OK: u32 = 0;
pub const USBIP_ST_NA: u32 = 1;
pub const USBIP_ST_DEV_BUSY: u32 = 2;
pub const USBIP_ST_DEV_ERR: u32 = 3;
pub const USBIP_ST_NODEV: u32 = 4;
pub const USBIP_ST_ERROR: u32 = 5;

pub const USBIP_CMD_SUBMIT: u32 = 0x0001;
pub const USBIP_CMD_UNLINK: u32 = 0x0002;
pub const USBIP_RET_SUBMIT: u32 = 0x0003;
pub const USBIP_RET_UNLINK: u32 = 0x0004;

pub const USBIP_DIR_OUT: u32 = 0;
pub const USBIP_DIR_IN: u32 = 1;

pub const USB_SPEED_HIGH: u32 = 3; // USB 2.0 High-Speed (matches real Sony DualSense)

pub const USBIP_USB_DEVICE_WIRE_LEN: usize = 312;
pub const USBIP_HEADER_LEN: usize = 48;
pub const USBIP_ISO_DESC_LEN: usize = 16;

// USB endpoint addresses of Sony DualSense 4-interface composite device
pub const EP_AUDIO_ISO_OUT: u32 = 1; // 0x01 (MI_01 4ch 48kHz Speaker+Haptics)
pub const EP_MIC_ISO_IN: u32 = 2;    // 0x82 (MI_02 2ch 48kHz Mic)
pub const EP_HID_INT_OUT: u32 = 3;   // 0x03 (MI_03 Gamepad 0x02 Output)
pub const EP_HID_INT_IN: u32 = 4;    // 0x84 (MI_03 Gamepad 0x01 Input)

// Linux/USBIP negative errno values for URB status
const URB_STATUS_OK: i32 = 0;
const URB_STATUS_EPIPE: i32 = -32;

pub const URL_USBIP_WIN2: &str = "https://github.com/vadimgrn/usbip-win2/releases";
pub const URL_HIDHIDE: &str = "https://github.com/nefarius/HidHide/releases";
pub const URL_VIGEMBUS: &str = "https://github.com/nefarius/ViGEmBus/releases";

/// `usbip-win2` UDE VHCI device interface GUID (`{B4030C06-DC5F-4FCC-87EB-E5515A0935C0}`).
pub const GUID_DEVINTERFACE_USBIP_VHCI: GUID =
    GUID::from_u128(0xB4030C06_DC5F_4FCC_87EB_E5515A0935C0);

/// `CTL_CODE(FILE_DEVICE_UNKNOWN=0x22, fn, METHOD_BUFFERED=0, FILE_READ_DATA|FILE_WRITE_DATA=3)`
pub const fn usbip_vhci_ioctl(function: u32) -> u32 {
    (0x0000_0022 << 16) | (0x0003 << 14) | (function << 2)
}

pub const IOCTL_USBIP_VHCI_PLUGIN_HARDWARE: u32 = usbip_vhci_ioctl(0x800);
pub const IOCTL_USBIP_VHCI_PLUGOUT_HARDWARE: u32 = usbip_vhci_ioctl(0x801);
pub const IOCTL_USBIP_VHCI_GET_IMPORTED_DEVICES: u32 = usbip_vhci_ioctl(0x802);
pub const IOCTL_USBIP_VHCI_STOP_ATTACH_ATTEMPTS: u32 = usbip_vhci_ioctl(0x805);
pub const IOCTL_USBIP_VHCI_PLUGIN_HARDWARE_ONCE: u32 = usbip_vhci_ioctl(0x806);

/// Binary-compatible `usbip::vhci::ioctl::plugin_hardware` layout for `usbip-win2 0.9.8.1+`.
#[repr(C)]
#[derive(Clone)]
pub struct PluginHardwareIoctl {
    pub size: u32,
    pub port: i32,
    pub location_hash: u32,
    pub busid: [u8; 32],
    pub service: [u8; 32],
    pub host: [u8; 1025],
    pub serial: [u8; 16],
    pub wsk_events: u8,
    pub _pad: [u8; 2],
}

const _: () = assert!(std::mem::size_of::<PluginHardwareIoctl>() == 1120);

impl PluginHardwareIoctl {
    pub fn new(host: &str, tcp_port: u16, busid: &str, serial: &str, low_latency_wsk: bool) -> Self {
        let mut s = Self {
            size: std::mem::size_of::<Self>() as u32,
            port: 0,
            location_hash: 0,
            busid: [0u8; 32],
            service: [0u8; 32],
            host: [0u8; 1025],
            serial: [0u8; 16],
            wsk_events: u8::from(low_latency_wsk),
            _pad: [0u8; 2],
        };
        copy_cstr(&mut s.busid, busid);
        copy_cstr(&mut s.service, &tcp_port.to_string());
        copy_cstr(&mut s.host, host);
        copy_cstr(&mut s.serial, serial);
        s
    }
}

/// Binary-compatible `usbip::vhci::ioctl::plugout_hardware` layout for `usbip-win2 0.9.8.1+`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PlugoutHardwareIoctl {
    pub size: u32,
    pub port: i32,
}

const _: () = assert!(std::mem::size_of::<PlugoutHardwareIoctl>() == 8);

impl PlugoutHardwareIoctl {
    pub const fn new(port: i32) -> Self {
        Self {
            size: std::mem::size_of::<Self>() as u32,
            port,
        }
    }
}

fn copy_cstr(dst: &mut [u8], src: &str) {
    dst.fill(0);
    let max = dst.len().saturating_sub(1);
    let bytes = src.as_bytes();
    let n = bytes.len().min(max);
    dst[..n].copy_from_slice(&bytes[..n]);
}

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

/// Full 48-byte USB/IP `USBIP_CMD_SUBMIT` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbipCmdSubmit {
    pub basic: UsbipHeaderBasic,
    pub transfer_flags: u32,
    pub transfer_buffer_length: i32,
    pub start_frame: i32,
    pub number_of_packets: i32,
    pub interval: i32,
    pub setup: [u8; 8],
}

impl UsbipCmdSubmit {
    pub fn encode(&self) -> [u8; USBIP_HEADER_LEN] {
        let mut out = [0u8; USBIP_HEADER_LEN];
        out[0..20].copy_from_slice(&self.basic.encode());
        out[20..24].copy_from_slice(&self.transfer_flags.to_be_bytes());
        out[24..28].copy_from_slice(&self.transfer_buffer_length.to_be_bytes());
        out[28..32].copy_from_slice(&self.start_frame.to_be_bytes());
        out[32..36].copy_from_slice(&self.number_of_packets.to_be_bytes());
        out[36..40].copy_from_slice(&self.interval.to_be_bytes());
        out[40..48].copy_from_slice(&self.setup);
        out
    }

    pub fn decode(raw: &[u8; USBIP_HEADER_LEN]) -> Self {
        let basic = UsbipHeaderBasic::decode(raw).unwrap();
        let mut setup = [0u8; 8];
        setup.copy_from_slice(&raw[40..48]);
        Self {
            basic,
            transfer_flags: u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]),
            transfer_buffer_length: i32::from_be_bytes([raw[24], raw[25], raw[26], raw[27]]),
            start_frame: i32::from_be_bytes([raw[28], raw[29], raw[30], raw[31]]),
            number_of_packets: i32::from_be_bytes([raw[32], raw[33], raw[34], raw[35]]),
            interval: i32::from_be_bytes([raw[36], raw[37], raw[38], raw[39]]),
            setup,
        }
    }
}

/// Full 48-byte USB/IP `USBIP_RET_SUBMIT` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbipRetSubmit {
    pub basic: UsbipHeaderBasic,
    pub status: i32,
    pub actual_length: i32,
    pub start_frame: i32,
    pub number_of_packets: i32,
    pub error_count: i32,
}

impl UsbipRetSubmit {
    pub fn encode(&self) -> [u8; USBIP_HEADER_LEN] {
        let mut out = [0u8; USBIP_HEADER_LEN];
        out[0..20].copy_from_slice(&self.basic.encode());
        out[20..24].copy_from_slice(&self.status.to_be_bytes());
        out[24..28].copy_from_slice(&self.actual_length.to_be_bytes());
        out[28..32].copy_from_slice(&self.start_frame.to_be_bytes());
        out[32..36].copy_from_slice(&self.number_of_packets.to_be_bytes());
        out[36..40].copy_from_slice(&self.error_count.to_be_bytes());
        out
    }

    pub fn decode(raw: &[u8; USBIP_HEADER_LEN]) -> Self {
        let basic = UsbipHeaderBasic::decode(raw).unwrap();
        Self {
            basic,
            status: i32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]),
            actual_length: i32::from_be_bytes([raw[24], raw[25], raw[26], raw[27]]),
            start_frame: i32::from_be_bytes([raw[28], raw[29], raw[30], raw[31]]),
            number_of_packets: i32::from_be_bytes([raw[32], raw[33], raw[34], raw[35]]),
            error_count: i32::from_be_bytes([raw[36], raw[37], raw[38], raw[39]]),
        }
    }
}

/// 16-byte big-endian USB/IP isochronous packet descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbipIsoPacketDescriptor {
    pub offset: u32,
    pub length: u32,
    pub actual_length: u32,
    pub status: u32,
}

impl UsbipIsoPacketDescriptor {
    pub fn encode(&self) -> [u8; USBIP_ISO_DESC_LEN] {
        let mut out = [0u8; USBIP_ISO_DESC_LEN];
        out[0..4].copy_from_slice(&self.offset.to_be_bytes());
        out[4..8].copy_from_slice(&self.length.to_be_bytes());
        out[8..12].copy_from_slice(&self.actual_length.to_be_bytes());
        out[12..16].copy_from_slice(&self.status.to_be_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < USBIP_ISO_DESC_LEN {
            return None;
        }
        Some(Self {
            offset: u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]),
            length: u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]),
            actual_length: u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]),
            status: u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]),
        })
    }
}

/// Authentic 273-byte Sony DualSense USB HID Report Descriptor (MI_03).
/// Declares Input `0x01` (64B), Output `0x02` (48B), and all Sony Feature Reports (`0x05`, `0x08`,
/// `0x09`, `0x0A`, `0x20`, `0x21`, `0x22`, `0x80..0x85`, `0xA0`, `0xE0`, `0xF0..0xF5`).
pub const DUALSENSE_USB_HID_REPORT_DESCRIPTOR: [u8; 273] = [
    0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0x85, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x32, 0x09, 0x35,
    0x09, 0x33, 0x09, 0x34, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x75, 0x08, 0x95, 0x06, 0x81, 0x02, 0x06,
    0x00, 0xFF, 0x09, 0x20, 0x95, 0x01, 0x81, 0x02, 0x05, 0x01, 0x09, 0x39, 0x15, 0x00, 0x25, 0x07,
    0x35, 0x00, 0x46, 0x3B, 0x01, 0x65, 0x14, 0x75, 0x04, 0x95, 0x01, 0x81, 0x42, 0x65, 0x00, 0x05,
    0x09, 0x19, 0x01, 0x29, 0x0F, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x0F, 0x81, 0x02, 0x06,
    0x00, 0xFF, 0x09, 0x21, 0x95, 0x0D, 0x81, 0x02, 0x06, 0x00, 0xFF, 0x09, 0x22, 0x15, 0x00, 0x26,
    0xFF, 0x00, 0x75, 0x08, 0x95, 0x34, 0x81, 0x02, 0x85, 0x02, 0x09, 0x23, 0x95, 0x2F, 0x91, 0x02,
    0x85, 0x05, 0x09, 0x33, 0x95, 0x28, 0xB1, 0x02, 0x85, 0x08, 0x09, 0x34, 0x95, 0x2F, 0xB1, 0x02,
    0x85, 0x09, 0x09, 0x24, 0x95, 0x13, 0xB1, 0x02, 0x85, 0x0A, 0x09, 0x25, 0x95, 0x1A, 0xB1, 0x02,
    0x85, 0x20, 0x09, 0x26, 0x95, 0x3F, 0xB1, 0x02, 0x85, 0x21, 0x09, 0x27, 0x95, 0x04, 0xB1, 0x02,
    0x85, 0x22, 0x09, 0x40, 0x95, 0x3F, 0xB1, 0x02, 0x85, 0x80, 0x09, 0x28, 0x95, 0x3F, 0xB1, 0x02,
    0x85, 0x81, 0x09, 0x29, 0x95, 0x3F, 0xB1, 0x02, 0x85, 0x82, 0x09, 0x2A, 0x95, 0x09, 0xB1, 0x02,
    0x85, 0x83, 0x09, 0x2B, 0x95, 0x3F, 0xB1, 0x02, 0x85, 0x84, 0x09, 0x2C, 0x95, 0x3F, 0xB1, 0x02,
    0x85, 0x85, 0x09, 0x2D, 0x95, 0x02, 0xB1, 0x02, 0x85, 0xA0, 0x09, 0x2E, 0x95, 0x01, 0xB1, 0x02,
    0x85, 0xE0, 0x09, 0x2F, 0x95, 0x3F, 0xB1, 0x02, 0x85, 0xF0, 0x09, 0x30, 0x95, 0x3F, 0xB1, 0x02,
    0x85, 0xF1, 0x09, 0x31, 0x95, 0x3F, 0xB1, 0x02, 0x85, 0xF2, 0x09, 0x32, 0x95, 0x0F, 0xB1, 0x02,
    0x85, 0xF4, 0x09, 0x35, 0x95, 0x3F, 0xB1, 0x02, 0x85, 0xF5, 0x09, 0x36, 0x95, 0x03, 0xB1, 0x02,
    0xC0,
];

/// Authentic 227-byte (`0x00E3`) 4-interface Sony DualSense composite USB Configuration Descriptor:
/// - MI_00: UAC1 Audio Control (IT#1 4ch USB -> FU#2 Mute/Vol -> OT#3 Speaker; IT#4 2ch Headset -> FU#5 -> OT#6 USB)
/// - MI_01: UAC1 Audio Streaming OUT (Alt 0 idle; Alt 1 4ch 16-bit 48kHz PCM, EP 0x01 ISO OUT 392B)
/// - MI_02: UAC1 Audio Streaming IN  (Alt 0 idle; Alt 1 2ch 16-bit 48kHz PCM, EP 0x82 ISO IN  196B)
/// - MI_03: HID Gamepad (HID 1.11, 273B Report Descriptor, EP 0x84 INT IN 64B, EP 0x03 INT OUT 64B)
pub const DUALSENSE_USB_CONFIG_DESCRIPTOR: [u8; 227] = [
    // Configuration Descriptor (9 bytes, wTotalLength = 227 = 0x00E3, bNumInterfaces = 4)
    0x09, 0x02, 0xE3, 0x00, 0x04, 0x01, 0x00, 0xC0, 0xFA,
    // ---- MI_00: Interface 0 Audio Control (9 + 73 = 82 bytes) ----
    0x09, 0x04, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00,
    // AC HEADER (10B, bcdADC=1.00, wTotalLength=0x0049=73, bInCollection=2, [1, 2])
    0x0A, 0x24, 0x01, 0x00, 0x01, 0x49, 0x00, 0x02, 0x01, 0x02,
    // AC INPUT_TERMINAL ID=1 (12B, USB Streaming 0x0101, assoc=6, 4ch, wChannelConfig=0x0033 L/R/LS/RS)
    0x0C, 0x24, 0x02, 0x01, 0x01, 0x01, 0x06, 0x04, 0x33, 0x00, 0x00, 0x00,
    // AC FEATURE_UNIT ID=2 (12B, source=1, controlSize=1, master=Mute|Volume 0x03, 4ch=0)
    0x0C, 0x24, 0x06, 0x02, 0x01, 0x01, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00,
    // AC OUTPUT_TERMINAL ID=3 (9B, Speaker 0x0301, assoc=4, source=2)
    0x09, 0x24, 0x03, 0x03, 0x01, 0x03, 0x04, 0x02, 0x00,
    // AC INPUT_TERMINAL ID=4 (12B, Headset 0x0402, assoc=3, 2ch, wChannelConfig=0x0003 L/R)
    0x0C, 0x24, 0x02, 0x04, 0x02, 0x04, 0x03, 0x02, 0x03, 0x00, 0x00, 0x00,
    // AC FEATURE_UNIT ID=5 (9B, source=4, controlSize=1, master=Mute|Volume 0x03)
    0x09, 0x24, 0x06, 0x05, 0x04, 0x01, 0x03, 0x00, 0x00,
    // AC OUTPUT_TERMINAL ID=6 (9B, USB Streaming 0x0101, assoc=1, source=5)
    0x09, 0x24, 0x03, 0x06, 0x01, 0x01, 0x01, 0x05, 0x00,
    // ---- MI_01: Interface 1 Audio Streaming OUT 4ch 48kHz Speaker+Haptics (52 bytes) ----
    // Alt 0 (zero bandwidth)
    0x09, 0x04, 0x01, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00,
    // Alt 1 (active streaming)
    0x09, 0x04, 0x01, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00,
    // AS_GENERAL (7B, terminal=1, delay=1, format=PCM 0x0001)
    0x07, 0x24, 0x01, 0x01, 0x01, 0x01, 0x00,
    // FORMAT_TYPE_I (11B, 4ch, subframe=2B, 16-bit, 1 discrete rate = 48000 Hz = 0x00BB80)
    0x0B, 0x24, 0x02, 0x01, 0x04, 0x02, 0x10, 0x01, 0x80, 0xBB, 0x00,
    // Endpoint 0x01 ISO OUT Adaptive (9B, wMaxPacketSize=0x0188=392B, bInterval=4)
    0x09, 0x05, 0x01, 0x09, 0x88, 0x01, 0x04, 0x00, 0x00,
    // AS_EP_GENERAL (7B)
    0x07, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00,
    // ---- MI_02: Interface 2 Audio Streaming IN 2ch 48kHz Mic (52 bytes) ----
    // Alt 0 (zero bandwidth)
    0x09, 0x04, 0x02, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00,
    // Alt 1 (active streaming)
    0x09, 0x04, 0x02, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00,
    // AS_GENERAL (7B, terminal=6, delay=1, format=PCM 0x0001)
    0x07, 0x24, 0x01, 0x06, 0x01, 0x01, 0x00,
    // FORMAT_TYPE_I (11B, 2ch, subframe=2B, 16-bit, 1 discrete rate = 48000 Hz)
    0x0B, 0x24, 0x02, 0x01, 0x02, 0x02, 0x10, 0x01, 0x80, 0xBB, 0x00,
    // Endpoint 0x82 ISO IN Async (9B, wMaxPacketSize=0x00C4=196B, bInterval=4)
    0x09, 0x05, 0x82, 0x05, 0xC4, 0x00, 0x04, 0x00, 0x00,
    // AS_EP_GENERAL (7B)
    0x07, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00,
    // ---- MI_03: Interface 3 HID Gamepad (32 bytes) ----
    0x09, 0x04, 0x03, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00,
    // HID Class Descriptor (9B, bcdHID=1.11, Report desc len = 273 = 0x0111)
    0x09, 0x21, 0x11, 0x01, 0x00, 0x01, 0x22, 0x11, 0x01,
    // Endpoint 0x84 INT IN (7B, wMaxPacketSize=64B, bInterval=6)
    0x07, 0x05, 0x84, 0x03, 0x40, 0x00, 0x06,
    // Endpoint 0x03 INT OUT (7B, wMaxPacketSize=64B, bInterval=6)
    0x07, 0x05, 0x03, 0x03, 0x40, 0x00, 0x06,
];

/// Composite DualSense USB device descriptor identity exposed over USB/IP v1.1.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompositeDeviceIdentity {
    pub model: ControllerModel,
    pub vid: u16,
    pub pid: u16,
    pub bcd_device: u16,
    pub num_interfaces: u8,
    pub busnum: u32,
    pub devnum: u32,
    pub bus_id: &'static str,
    pub serial: &'static str,
}

impl CompositeDeviceIdentity {
    pub const fn for_model(model: ControllerModel) -> Self {
        Self {
            model,
            vid: SONY_VID,
            pid: model.pid(),
            bcd_device: 0x0100,
            // MI_00 UAC1 Control, MI_01 UAC1 4ch Speaker+Haptics Out, MI_02 UAC1 Mic In, MI_03 HID Gamepad
            num_interfaces: 4,
            busnum: 1,
            devnum: match model {
                ControllerModel::DualSense => 1,
                ControllerModel::DualSenseEdge => 2,
            },
            bus_id: match model {
                ControllerModel::DualSense => "1-1",
                ControllerModel::DualSenseEdge => "1-2",
            },
            serial: match model {
                ControllerModel::DualSense => "DFNATIVE0001",
                ControllerModel::DualSenseEdge => "DFNATIVE0002",
            },
        }
    }

    pub const fn devid(&self) -> u32 {
        (self.busnum << 16) | (self.devnum & 0xFFFF)
    }

    pub const fn product_string(&self) -> &'static str {
        match self.model {
            ControllerModel::DualSense => "DualSense Wireless Controller",
            ControllerModel::DualSenseEdge => "DualSense Edge Wireless Controller",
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
        d[14] = 1; // iManufacturer
        d[15] = 2; // iProduct
        d[16] = 3; // iSerialNumber
        d[17] = 1; // bNumConfigurations
        d
    }

    pub fn usb_configuration_descriptor(&self) -> &'static [u8; 227] {
        &DUALSENSE_USB_CONFIG_DESCRIPTOR
    }

    pub fn usb_hid_descriptor(&self) -> [u8; 9] {
        let mut d = [0u8; 9];
        d.copy_from_slice(&DUALSENSE_USB_CONFIG_DESCRIPTOR[204..213]);
        d
    }

    pub fn usb_hid_report_descriptor(&self) -> &'static [u8; 273] {
        &DUALSENSE_USB_HID_REPORT_DESCRIPTOR
    }

    pub fn usb_string_descriptor(&self, index: u8) -> Option<Vec<u8>> {
        match index {
            0 => Some(vec![4, 0x03, 0x09, 0x04]), // LANGID = en-US (0x0409)
            1 => Some(encode_usb_string_desc("Sony Interactive Entertainment")),
            2 => Some(encode_usb_string_desc(self.product_string())),
            3 => Some(encode_usb_string_desc(self.serial)),
            _ => None,
        }
    }

    /// Encodes the 312-byte big-endian `usbip_usb_device` wire payload for `OP_REP_DEVLIST` / `OP_REP_IMPORT`.
    pub fn encode_usbip_device(&self) -> [u8; USBIP_USB_DEVICE_WIRE_LEN] {
        let mut buf = [0u8; USBIP_USB_DEVICE_WIRE_LEN];
        let sys_path = format!("/sys/devices/pci0000:00/0000:00:14.0/usb1/{}", self.bus_id);
        copy_cstr(&mut buf[0..256], &sys_path);
        copy_cstr(&mut buf[256..288], self.bus_id);
        buf[288..292].copy_from_slice(&self.busnum.to_be_bytes());
        buf[292..296].copy_from_slice(&self.devnum.to_be_bytes());
        buf[296..300].copy_from_slice(&USB_SPEED_HIGH.to_be_bytes());
        buf[300..302].copy_from_slice(&self.vid.to_be_bytes());
        buf[302..304].copy_from_slice(&self.pid.to_be_bytes());
        buf[304..306].copy_from_slice(&self.bcd_device.to_be_bytes());
        buf[306] = 0x00; // bDeviceClass
        buf[307] = 0x00; // bDeviceSubClass
        buf[308] = 0x00; // bDeviceProtocol
        buf[309] = 0x01; // bConfigurationValue
        buf[310] = 0x01; // bNumConfigurations
        buf[311] = self.num_interfaces;
        buf
    }

    /// Encodes the 4 composite `usbip_usb_interface` descriptors (16 bytes total) for `OP_REP_DEVLIST`.
    pub fn encode_usbip_interfaces(&self) -> [u8; 16] {
        [
            0x01, 0x01, 0x00, 0x00, // MI_00: Audio Control
            0x01, 0x02, 0x00, 0x00, // MI_01: Audio Streaming OUT (4ch 48kHz)
            0x01, 0x02, 0x00, 0x00, // MI_02: Audio Streaming IN  (2ch 48kHz Mic)
            0x03, 0x00, 0x00, 0x00, // MI_03: HID Gamepad
        ]
    }
}

fn encode_usb_string_desc(text: &str) -> Vec<u8> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let len = (2 + units.len() * 2).min(254);
    let mut out = Vec::with_capacity(len);
    out.push(len as u8);
    out.push(0x03); // DT_STRING
    for u in units.into_iter().take((len - 2) / 2) {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// Builds a default unit-gain 41-byte Sony Feature `0x05` IMU calibration report.
pub fn default_feature_05_calibration() -> [u8; 41] {
    let mut r = [0u8; 41];
    r[0] = 0x05;
    // gyro_pitch/yaw/roll bias = 0 at [1..7]
    let vals: [(usize, i16); 14] = [
        (7, 8192),   // gyro_pitch_plus
        (9, -8192),  // gyro_pitch_minus
        (11, 8192),  // gyro_yaw_plus
        (13, -8192), // gyro_yaw_minus
        (15, 8192),  // gyro_roll_plus
        (17, -8192), // gyro_roll_minus
        (19, 540),   // gyro_speed_plus
        (21, 540),   // gyro_speed_minus
        (23, 8192),  // accel_x_plus
        (25, -8192), // accel_x_minus
        (27, 8192),  // accel_y_plus
        (29, -8192), // accel_y_minus
        (31, 8192),  // accel_z_plus
        (33, -8192), // accel_z_minus
    ];
    for (off, v) in vals {
        r[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    r
}

/// Builds a 20-byte Sony Feature `0x09` pairing / MAC identity report.
pub fn default_feature_09_pairing(model: ControllerModel) -> [u8; 20] {
    let mut r = [0u8; 20];
    r[0] = 0x09;
    let tag = if model == ControllerModel::DualSenseEdge { 0xE2 } else { 0xE6 };
    // Controller MAC (reversed) + Sony hardware tag + Host MAC
    r[1..7].copy_from_slice(&[tag, 0xDF, 0x4E, 0x54, 0x54, 0x00]);
    r[7..10].copy_from_slice(&[0x08, 0x25, 0x00]);
    r[10..16].copy_from_slice(&[0x01, 0x00, 0x5E, 0x00, 0xDF, 0x10]);
    r
}

/// Builds a 64-byte Sony Feature `0x20` firmware & hardware info report (v0403 / Edge v0208).
pub fn default_feature_20_firmware(model: ControllerModel) -> [u8; 64] {
    let mut r = [0u8; 64];
    r[0] = 0x20;
    r[1..12].copy_from_slice(b"Sep 21 2023");
    r[12..20].copy_from_slice(b"12:00:00");
    r[20..22].copy_from_slice(&0x0001u16.to_le_bytes()); // fw_type
    r[22..24].copy_from_slice(&0x0000u16.to_le_bytes()); // sw_series
    let hw_info: u32 = if model == ControllerModel::DualSenseEdge {
        0x0000_0500
    } else {
        0x0000_0400
    };
    let main_fw: u32 = if model == ControllerModel::DualSenseEdge {
        0x0002_0008
    } else {
        0x0004_0003
    };
    let upd_ver: u16 = if model == ControllerModel::DualSenseEdge {
        0x0208
    } else {
        0x0403
    };
    r[24..28].copy_from_slice(&hw_info.to_le_bytes());
    r[28..32].copy_from_slice(&main_fw.to_le_bytes());
    r[44..46].copy_from_slice(&upd_ver.to_le_bytes());
    r[46] = 0x01; // update_image_info
    r[48..52].copy_from_slice(&0x0100_0000u32.to_le_bytes()); // sbl_fw_version
    r[52..56].copy_from_slice(&0x0001_0000u32.to_le_bytes()); // venom_fw_version
    r[56..60].copy_from_slice(&0x0001_0000u32.to_le_bytes()); // spider_dsp_fw_version
    r
}

fn default_neutral_usb_input64(seq: u8) -> [u8; USB_INPUT_REPORT_LEN] {
    let mut r = [0u8; USB_INPUT_REPORT_LEN];
    r[0] = 0x01;
    r[1] = 128; // LX
    r[2] = 128; // LY
    r[3] = 128; // RX
    r[4] = 128; // RY
    r[7] = seq;
    r[8] = 0x08; // neutral hat
    r[33] = 0x80; // touch 1 inactive
    r[37] = 0x80; // touch 2 inactive
    r[53] = 0x28; // battery full/ready
    r
}

/// Live telemetry snapshot of the loopback USB/IP composite virtual DualSense server.
#[derive(Debug, Clone, Default)]
pub struct UsbipServerStats {
    pub running: bool,
    pub port: u16,
    pub client_connected: bool,
    pub vhci_attached_port: Option<i32>,
    pub vhci_status_msg: String,
    pub urbs_total: u64,
    pub hid_in_reports: u64,
    pub hid_out_reports: u64,
    pub iso_out_packets: u64,
    pub iso_in_packets: u64,
    pub unlinks_handled: u64,
}

const HID_IN_RING_CAP: usize = 16;

struct HidInRing {
    slots: [[u8; USB_INPUT_REPORT_LEN]; HID_IN_RING_CAP],
    head: usize,
    tail: usize,
    count: usize,
    latest: [u8; USB_INPUT_REPORT_LEN],
}

/// Zero-allocation, lock-separated HID Interrupt IN queue with instant wakeup notification
/// (`< 1 ms` end-to-end forwarding from the high-priority physical HID reader thread to EP `0x84`).
pub struct HidInQueue {
    ring: Mutex<HidInRing>,
    cv: Condvar,
    seq: AtomicU8,
    pushed: AtomicU64,
}

impl HidInQueue {
    fn new() -> Self {
        let neutral = default_neutral_usb_input64(0);
        Self {
            ring: Mutex::new(HidInRing {
                slots: [neutral; HID_IN_RING_CAP],
                head: 0,
                tail: 0,
                count: 0,
                latest: neutral,
            }),
            cv: Condvar::new(),
            seq: AtomicU8::new(0),
            pushed: AtomicU64::new(0),
        }
    }

    /// Zero-allocation push of a 64-byte USB `0x01` gamepad input report + instant Condvar wake.
    #[inline]
    pub fn push_usb_report64(&self, report: &[u8; USB_INPUT_REPORT_LEN]) {
        if let Ok(mut r) = self.ring.lock() {
            let tail = r.tail;
            r.slots[tail] = *report;
            r.tail = (tail + 1) & (HID_IN_RING_CAP - 1);
            if r.count == HID_IN_RING_CAP {
                r.head = (r.head + 1) & (HID_IN_RING_CAP - 1);
            } else {
                r.count += 1;
            }
            r.latest = *report;
            self.pushed.fetch_add(1, Ordering::Relaxed);
            self.cv.notify_one();
        }
    }

    /// Zero-allocation conversion of a physical USB `0x01` (64B) or BT `0x31` (78B) report into
    /// a 64-byte USB `0x01` report pushed atomically to EP `0x84` with instant wake.
    #[inline]
    pub fn push_physical_raw(&self, raw: &[u8], edge: bool) -> bool {
        let next_seq = self.seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let Some(body63) = strip_to_usb_input_body63(raw, next_seq, edge) else {
            return false;
        };
        let mut usb64 = [0u8; USB_INPUT_REPORT_LEN];
        usb64[0] = 0x01;
        usb64[1..USB_INPUT_REPORT_LEN].copy_from_slice(&body63);
        self.push_usb_report64(&usb64);
        true
    }

    /// Pops the next queued 64B report immediately, or blocks up to `timeout` until woken by a push.
    fn pop_or_wait(&self, timeout: Duration) -> [u8; USB_INPUT_REPORT_LEN] {
        let mut guard = match self.ring.lock() {
            Ok(g) => g,
            Err(poison) => poison.into_inner(),
        };
        if guard.count == 0 {
            guard = match self.cv.wait_timeout(guard, timeout) {
                Ok((g, _)) => g,
                Err(poison) => poison.into_inner().0,
            };
        }
        if guard.count > 0 {
            // Trim stale burst backlog > 4 frames so latency stays sub-millisecond under 1000 Hz input
            while guard.count > 4 {
                guard.head = (guard.head + 1) & (HID_IN_RING_CAP - 1);
                guard.count -= 1;
            }
            let head = guard.head;
            let report = guard.slots[head];
            guard.head = (head + 1) & (HID_IN_RING_CAP - 1);
            guard.count -= 1;
            report
        } else {
            guard.latest
        }
    }

    fn latest_report(&self) -> [u8; USB_INPUT_REPORT_LEN] {
        self.ring
            .lock()
            .map(|r| r.latest)
            .unwrap_or_else(|_| default_neutral_usb_input64(0))
    }

    fn wake_all(&self) {
        self.cv.notify_all();
    }
}

/// Lightweight cloneable zero-allocation handle held by the high-priority physical HID reader
/// thread to push gamepad input frames directly into `UsbipCompositeServer`'s EP `0x84` queue.
#[derive(Clone)]
pub struct UsbipInputHandle {
    hid_in: Arc<HidInQueue>,
    is_edge: bool,
}

impl UsbipInputHandle {
    #[inline]
    pub fn push_physical_raw(&self, raw: &[u8]) -> bool {
        self.hid_in.push_physical_raw(raw, self.is_edge)
    }

    #[inline]
    pub fn push_usb_report64(&self, report: &[u8; USB_INPUT_REPORT_LEN]) {
        self.hid_in.push_usb_report64(report);
    }

    pub fn pushed_count(&self) -> u64 {
        self.hid_in.pushed.load(Ordering::Relaxed)
    }
}

struct VirtualDeviceState {
    identity: CompositeDeviceIdentity,
    configuration: u8,
    alt_mi01: u8,
    alt_mi02: u8,
    hid_idle: u8,
    hid_protocol: u8,
    // UAC1 Feature Unit #2 (Speaker+Haptics) & #5 (Mic), 1/256 dB fixed-point
    speaker_muted: bool,
    speaker_vol_q8: i16,
    mic_muted: bool,
    mic_vol_q8: i16,
    feature_05: [u8; 41],
    feature_09: [u8; 20],
    feature_20: [u8; 64],
    hid_in: Arc<HidInQueue>,
    pacer: Option<PacerHandle>,
}

impl VirtualDeviceState {
    fn new(model: ControllerModel, pacer: Option<PacerHandle>, hid_in: Arc<HidInQueue>) -> Self {
        let identity = CompositeDeviceIdentity::for_model(model);
        Self {
            identity,
            configuration: 0,
            alt_mi01: 0,
            alt_mi02: 0,
            hid_idle: 0,
            hid_protocol: 1,
            speaker_muted: false,
            speaker_vol_q8: -1024, // -4.0 dB (~80%)
            mic_muted: false,
            mic_vol_q8: 6144, // +24.0 dB (50%)
            feature_05: default_feature_05_calibration(),
            feature_09: default_feature_09_pairing(model),
            feature_20: default_feature_20_firmware(model),
            hid_in,
            pacer,
        }
    }

    fn handle_ep0(&mut self, setup: &[u8; 8], out_data: &[u8]) -> Result<Vec<u8>, i32> {
        let bm_req_type = setup[0];
        let b_request = setup[1];
        let w_value = u16::from_le_bytes([setup[2], setup[3]]);
        let w_index = u16::from_le_bytes([setup[4], setup[5]]);
        let w_length = u16::from_le_bytes([setup[6], setup[7]]) as usize;
        let req_type = (bm_req_type >> 5) & 0x03;

        match req_type {
            // Standard USB device / interface / endpoint requests
            0 => match b_request {
                0x00 => {
                    // GET_STATUS: Self-powered device (0x0001) or interface/EP (0x0000)
                    let val: u16 = if (bm_req_type & 0x1F) == 0 { 0x0001 } else { 0x0000 };
                    let bytes = val.to_le_bytes();
                    Ok(bytes[..w_length.min(2)].to_vec())
                }
                0x01 | 0x03 => Ok(Vec::new()), // CLEAR_FEATURE / SET_FEATURE
                0x06 => {
                    // GET_DESCRIPTOR
                    let desc_type = (w_value >> 8) as u8;
                    let desc_idx = (w_value & 0xFF) as u8;
                    let full: Vec<u8> = match desc_type {
                        0x01 => self.identity.usb_device_descriptor().to_vec(),
                        0x02 => self.identity.usb_configuration_descriptor().to_vec(),
                        0x03 => self
                            .identity
                            .usb_string_descriptor(desc_idx)
                            .ok_or(URB_STATUS_EPIPE)?,
                        0x21 if (w_index & 0xFF) == 3 => self.identity.usb_hid_descriptor().to_vec(),
                        0x22 if (w_index & 0xFF) == 3 => {
                            self.identity.usb_hid_report_descriptor().to_vec()
                        }
                        _ => return Err(URB_STATUS_EPIPE),
                    };
                    let n = full.len().min(w_length);
                    Ok(full[..n].to_vec())
                }
                0x08 => Ok(vec![self.configuration][..w_length.min(1)].to_vec()), // GET_CONFIGURATION
                0x09 => {
                    // SET_CONFIGURATION
                    let cfg = (w_value & 0xFF) as u8;
                    if cfg > 1 {
                        return Err(URB_STATUS_EPIPE);
                    }
                    self.configuration = cfg;
                    Ok(Vec::new())
                }
                0x0A => {
                    // GET_INTERFACE
                    let alt = match w_index & 0xFF {
                        1 => self.alt_mi01,
                        2 => self.alt_mi02,
                        _ => 0,
                    };
                    Ok(vec![alt][..w_length.min(1)].to_vec())
                }
                0x0B => {
                    // SET_INTERFACE: notifies BluetoothPacer when MI_01 (Speaker+Haptics) or MI_02 (Mic) starts/stops!
                    let iface = (w_index & 0xFF) as u8;
                    let alt = (w_value & 0xFF) as u8;
                    match iface {
                        1 => {
                            self.alt_mi01 = alt;
                            if let Some(ref pacer) = self.pacer {
                                pacer.set_audio_streaming(alt == 1);
                            }
                        }
                        2 => {
                            self.alt_mi02 = alt;
                            if let Some(ref pacer) = self.pacer {
                                pacer.set_mic_streaming(alt == 1);
                            }
                        }
                        _ => {}
                    }
                    Ok(Vec::new())
                }
                _ => Err(URB_STATUS_EPIPE),
            },
            // Class-specific requests (HID on MI_03, UAC1 on MI_00)
            1 => {
                let iface = (w_index & 0xFF) as u8;
                let entity = (w_index >> 8) as u8;
                if iface == 3 {
                    self.handle_hid_class_req(b_request, w_value, w_length, out_data)
                } else if iface == 0 {
                    self.handle_uac1_class_req(b_request, w_value, entity, w_length, out_data)
                } else {
                    Ok(Vec::new())
                }
            }
            _ => Err(URB_STATUS_EPIPE),
        }
    }

    fn handle_hid_class_req(
        &mut self,
        b_request: u8,
        w_value: u16,
        w_length: usize,
        out_data: &[u8],
    ) -> Result<Vec<u8>, i32> {
        let report_type = (w_value >> 8) as u8; // 1=Input, 2=Output, 3=Feature
        let report_id = (w_value & 0xFF) as u8;
        match b_request {
            0x01 => {
                // HID GET_REPORT
                let payload: Vec<u8> = match (report_type, report_id) {
                    (1, 0x01) => self.hid_in.latest_report().to_vec(),
                    (3, 0x05) => self.feature_05.to_vec(),
                    (3, 0x09) => self.feature_09.to_vec(),
                    (3, 0x20) => self.feature_20.to_vec(),
                    (3, id) => {
                        let mut z = vec![0u8; w_length.clamp(1, 64)];
                        z[0] = id;
                        z
                    }
                    _ => return Err(URB_STATUS_EPIPE),
                };
                let n = payload.len().min(w_length);
                Ok(payload[..n].to_vec())
            }
            0x09 => {
                // HID SET_REPORT
                if report_type == 2 && report_id == 0x02 {
                    self.forward_hid_output_02(out_data);
                } else if report_type == 3 && report_id == 0x05 && out_data.len() >= 41 {
                    self.feature_05.copy_from_slice(&out_data[..41]);
                }
                Ok(Vec::new())
            }
            0x02 => Ok(vec![self.hid_idle][..w_length.min(1)].to_vec()), // GET_IDLE
            0x0A => {
                self.hid_idle = (w_value >> 8) as u8;
                Ok(Vec::new())
            }
            0x03 => Ok(vec![self.hid_protocol][..w_length.min(1)].to_vec()), // GET_PROTOCOL
            0x0B => {
                self.hid_protocol = (w_value & 0xFF) as u8;
                Ok(Vec::new())
            }
            _ => Err(URB_STATUS_EPIPE),
        }
    }

    fn handle_uac1_class_req(
        &mut self,
        b_request: u8,
        w_value: u16,
        entity: u8,
        w_length: usize,
        out_data: &[u8],
    ) -> Result<Vec<u8>, i32> {
        let cs = (w_value >> 8) as u8; // 0x01 = Mute, 0x02 = Volume
        match (entity, cs) {
            // Feature Unit #2: Speaker + Haptics (Mute & Volume -100..0 dB)
            (2, 0x01) => match b_request {
                0x81 => Ok(vec![u8::from(self.speaker_muted)][..w_length.min(1)].to_vec()),
                0x01 => {
                    if let Some(&m) = out_data.first() {
                        self.speaker_muted = m != 0;
                        self.sync_uac_speaker_to_pacer();
                    }
                    Ok(Vec::new())
                }
                _ => Err(URB_STATUS_EPIPE),
            },
            (2, 0x02) => match b_request {
                0x81 => Ok(self.speaker_vol_q8.to_le_bytes()[..w_length.min(2)].to_vec()), // GET_CUR
                0x82 => Ok((-25_600i16).to_le_bytes()[..w_length.min(2)].to_vec()),        // GET_MIN (-100 dB)
                0x83 => Ok(0i16.to_le_bytes()[..w_length.min(2)].to_vec()),                // GET_MAX (0 dB)
                0x84 => Ok(256i16.to_le_bytes()[..w_length.min(2)].to_vec()),              // GET_RES (1 dB)
                0x01 => {
                    if out_data.len() >= 2 {
                        let raw = i16::from_le_bytes([out_data[0], out_data[1]]);
                        self.speaker_vol_q8 = raw.clamp(-25_600, 0);
                        self.sync_uac_speaker_to_pacer();
                    }
                    Ok(Vec::new())
                }
                _ => Err(URB_STATUS_EPIPE),
            },
            // Feature Unit #5: Microphone (Mute & Volume 0..+48 dB)
            (5, 0x01) => match b_request {
                0x81 => Ok(vec![u8::from(self.mic_muted)][..w_length.min(1)].to_vec()),
                0x01 => {
                    if let Some(&m) = out_data.first() {
                        self.mic_muted = m != 0;
                        self.sync_uac_mic_to_pacer();
                    }
                    Ok(Vec::new())
                }
                _ => Err(URB_STATUS_EPIPE),
            },
            (5, 0x02) => match b_request {
                0x81 => Ok(self.mic_vol_q8.to_le_bytes()[..w_length.min(2)].to_vec()), // GET_CUR
                0x82 => Ok(0i16.to_le_bytes()[..w_length.min(2)].to_vec()),            // GET_MIN (0 dB)
                0x83 => Ok(12_288i16.to_le_bytes()[..w_length.min(2)].to_vec()),       // GET_MAX (+48 dB)
                0x84 => Ok(256i16.to_le_bytes()[..w_length.min(2)].to_vec()),          // GET_RES (1 dB)
                0x01 => {
                    if out_data.len() >= 2 {
                        let raw = i16::from_le_bytes([out_data[0], out_data[1]]);
                        self.mic_vol_q8 = raw.clamp(0, 12_288);
                        self.sync_uac_mic_to_pacer();
                    }
                    Ok(Vec::new())
                }
                _ => Err(URB_STATUS_EPIPE),
            },
            _ => Err(URB_STATUS_EPIPE),
        }
    }

    fn sync_uac_speaker_to_pacer(&self) {
        if let Some(ref pacer) = self.pacer {
            let db = (self.speaker_vol_q8 as f64) / 256.0;
            let pct = map_host_speaker_db_to_pct(db);
            pacer.set_host_speaker_control(pct, self.speaker_muted);
        }
    }

    fn sync_uac_mic_to_pacer(&self) {
        if let Some(ref pacer) = self.pacer {
            let db = (self.mic_vol_q8 as f64) / 256.0;
            let pct = map_host_mic_db_to_pct(db);
            pacer.set_host_mic_control(pct, self.mic_muted);
        }
    }

    fn forward_hid_output_02(&self, raw: &[u8]) {
        if let Some(ref pacer) = self.pacer {
            if raw.len() >= 5 && raw[0] == 0x02 {
                pacer.enqueue_game_state_02(&raw[1..raw.len().min(48)]);
            } else if raw.len() >= 4 {
                pacer.enqueue_game_state_02(&raw[..raw.len().min(47)]);
            }
        }
    }
}

struct ServerShared {
    stop: AtomicBool,
    client_connected: AtomicBool,
    urbs_total: AtomicU64,
    hid_in_reports: AtomicU64,
    hid_out_reports: AtomicU64,
    iso_out_packets: AtomicU64,
    iso_in_packets: AtomicU64,
    unlinks_handled: AtomicU64,
    hid_in: Arc<HidInQueue>,
    state: Mutex<VirtualDeviceState>,
}

/// Live local loopback USB/IP v1.1.1 virtual composite DualSense/Edge server.
/// Listens on `127.0.0.1:<port>`, implements `OP_REQ_DEVLIST`, `OP_REQ_IMPORT`,
/// `USBIP_CMD_SUBMIT`/`USBIP_RET_SUBMIT`, and `USBIP_CMD_UNLINK`/`USBIP_RET_UNLINK`.
pub struct UsbipCompositeServer {
    port: u16,
    identity: CompositeDeviceIdentity,
    shared: Arc<ServerShared>,
    worker: Option<JoinHandle<()>>,
}

impl UsbipCompositeServer {
    /// Starts the loopback USB/IP v1.1.1 server on `127.0.0.1:<bind_port>` (use `0` for OS-assigned ephemeral port).
    pub fn start(
        model: ControllerModel,
        bind_port: u16,
        pacer: Option<PacerHandle>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", bind_port))
            .map_err(|e| format!("USB/IP bind 127.0.0.1:{bind_port} failed: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("USB/IP set_nonblocking failed: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("USB/IP local_addr failed: {e}"))?
            .port();

        let identity = CompositeDeviceIdentity::for_model(model);
        let hid_in = Arc::new(HidInQueue::new());
        let shared = Arc::new(ServerShared {
            stop: AtomicBool::new(false),
            client_connected: AtomicBool::new(false),
            urbs_total: AtomicU64::new(0),
            hid_in_reports: AtomicU64::new(0),
            hid_out_reports: AtomicU64::new(0),
            iso_out_packets: AtomicU64::new(0),
            iso_in_packets: AtomicU64::new(0),
            unlinks_handled: AtomicU64::new(0),
            hid_in: Arc::clone(&hid_in),
            state: Mutex::new(VirtualDeviceState::new(model, pacer, hid_in)),
        });

        let thread_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("dualfusion-usbip-srv".into())
            .spawn(move || usbip_accept_loop(listener, thread_shared))
            .map_err(|e| format!("USB/IP server thread spawn failed: {e}"))?;

        Ok(Self {
            port,
            identity,
            shared,
            worker: Some(worker),
        })
    }

    pub const fn port(&self) -> u16 {
        self.port
    }

    pub const fn identity(&self) -> CompositeDeviceIdentity {
        self.identity
    }

    pub const fn bus_id(&self) -> &'static str {
        self.identity.bus_id
    }

    /// Returns a cloneable zero-allocation handle for pushing physical HID frames directly to EP `0x84`.
    pub fn input_handle(&self) -> UsbipInputHandle {
        UsbipInputHandle {
            hid_in: Arc::clone(&self.shared.hid_in),
            is_edge: self.identity.model == ControllerModel::DualSenseEdge,
        }
    }

    /// Updates or clears the live `BluetoothPacer` bridge handle.
    pub fn set_pacer(&self, pacer: Option<PacerHandle>) {
        if let Ok(mut st) = self.shared.state.lock() {
            st.pacer = pacer;
        }
    }

    /// Overrides the Feature `0x05` IMU calibration report with real hardware calibration bytes.
    pub fn set_calibration_05(&self, cal41: [u8; 41]) {
        if let Ok(mut st) = self.shared.state.lock() {
            st.feature_05 = cal41;
        }
    }

    /// Feeds a physical controller input report (USB 64B `0x01` or BT 78B `0x31`) into the virtual HID IN endpoint.
    pub fn update_physical_input(&self, raw: &[u8]) -> bool {
        let edge = self.identity.model == ControllerModel::DualSenseEdge;
        self.shared.hid_in.push_physical_raw(raw, edge)
    }

    pub fn stats(&self) -> UsbipServerStats {
        UsbipServerStats {
            running: !self.shared.stop.load(Ordering::Acquire),
            port: self.port,
            client_connected: self.shared.client_connected.load(Ordering::Relaxed),
            vhci_attached_port: None,
            vhci_status_msg: String::new(),
            urbs_total: self.shared.urbs_total.load(Ordering::Relaxed),
            hid_in_reports: self.shared.hid_in_reports.load(Ordering::Relaxed),
            hid_out_reports: self.shared.hid_out_reports.load(Ordering::Relaxed),
            iso_out_packets: self.shared.iso_out_packets.load(Ordering::Relaxed),
            iso_in_packets: self.shared.iso_in_packets.load(Ordering::Relaxed),
            unlinks_handled: self.shared.unlinks_handled.load(Ordering::Relaxed),
        }
    }
}

impl Drop for UsbipCompositeServer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.hid_in.wake_all();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn usbip_accept_loop(listener: TcpListener, shared: Arc<ServerShared>) {
    while !shared.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(80)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                handle_usbip_connection(stream, &shared);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(12));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn read_exact_stoppable(stream: &mut TcpStream, buf: &mut [u8], stop: &AtomicBool) -> std::io::Result<bool> {
    let mut off = 0usize;
    while off < buf.len() {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        match stream.read(&mut buf[off..]) {
            Ok(0) => return Ok(false),
            Ok(n) => off += n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn handle_usbip_connection(mut stream: TcpStream, shared: &Arc<ServerShared>) {
    let mut op_raw = [0u8; UsbipOpHeader::LEN];
    let Ok(true) = read_exact_stoppable(&mut stream, &mut op_raw, &shared.stop) else {
        return;
    };
    let Some(op) = UsbipOpHeader::decode(&op_raw) else {
        return;
    };
    if op.version != USBIP_PROTOCOL_VERSION {
        return;
    }

    let identity = match shared.state.lock() {
        Ok(st) => st.identity,
        Err(_) => return,
    };

    match op.code {
        OP_REQ_DEVLIST => {
            let mut resp = Vec::with_capacity(12 + USBIP_USB_DEVICE_WIRE_LEN + 16);
            resp.extend_from_slice(&UsbipOpHeader::new(OP_REP_DEVLIST, USBIP_ST_OK).encode());
            resp.extend_from_slice(&1u32.to_be_bytes()); // ndev = 1
            resp.extend_from_slice(&identity.encode_usbip_device());
            resp.extend_from_slice(&identity.encode_usbip_interfaces());
            let _ = stream.write_all(&resp);
            let _ = stream.flush();
        }
        OP_REQ_IMPORT => {
            let mut busid_buf = [0u8; 32];
            let Ok(true) = read_exact_stoppable(&mut stream, &mut busid_buf, &shared.stop) else {
                return;
            };
            let end = busid_buf.iter().position(|&b| b == 0).unwrap_or(busid_buf.len());
            let req_busid = std::str::from_utf8(&busid_buf[..end]).unwrap_or("");
            if req_busid != identity.bus_id {
                let rep = UsbipOpHeader::new(OP_REP_IMPORT, USBIP_ST_NODEV).encode();
                let _ = stream.write_all(&rep);
                let _ = stream.flush();
                return;
            }
            let mut resp = Vec::with_capacity(8 + USBIP_USB_DEVICE_WIRE_LEN);
            resp.extend_from_slice(&UsbipOpHeader::new(OP_REP_IMPORT, USBIP_ST_OK).encode());
            resp.extend_from_slice(&identity.encode_usbip_device());
            if stream.write_all(&resp).is_err() || stream.flush().is_err() {
                return;
            }
            shared.client_connected.store(true, Ordering::Release);
            run_urb_loop(&mut stream, shared);
            shared.client_connected.store(false, Ordering::Release);
        }
        _ => {}
    }
}

fn run_urb_loop(stream: &mut TcpStream, shared: &Arc<ServerShared>) {
    let mut hdr_raw = [0u8; USBIP_HEADER_LEN];
    while !shared.stop.load(Ordering::Acquire) {
        match read_exact_stoppable(stream, &mut hdr_raw, &shared.stop) {
            Ok(true) => {}
            _ => break,
        }
        let Some(basic) = UsbipHeaderBasic::decode(&hdr_raw) else {
            break;
        };

        match basic.command {
            USBIP_CMD_SUBMIT => {
                let cmd = UsbipCmdSubmit::decode(&hdr_raw);
                let buf_len = cmd.transfer_buffer_length.max(0) as usize;
                if buf_len > 262_144 {
                    break;
                }
                let mut out_data = Vec::new();
                if cmd.basic.direction == USBIP_DIR_OUT && buf_len > 0 {
                    out_data.resize(buf_len, 0);
                    if !matches!(read_exact_stoppable(stream, &mut out_data, &shared.stop), Ok(true)) {
                        break;
                    }
                }

                let num_iso = cmd.number_of_packets.clamp(0, 1024) as usize;
                let mut iso_descs = Vec::with_capacity(num_iso);
                if num_iso > 0 {
                    let mut iso_raw = vec![0u8; num_iso * USBIP_ISO_DESC_LEN];
                    if !matches!(read_exact_stoppable(stream, &mut iso_raw, &shared.stop), Ok(true)) {
                        break;
                    }
                    for chunk in iso_raw.chunks_exact(USBIP_ISO_DESC_LEN) {
                        if let Some(d) = UsbipIsoPacketDescriptor::decode(chunk) {
                            iso_descs.push(d);
                        }
                    }
                }

                shared.urbs_total.fetch_add(1, Ordering::Relaxed);
                let (status, in_data, actual_len) =
                    dispatch_urb(shared, &cmd, &out_data, &mut iso_descs, buf_len);

                let ret = UsbipRetSubmit {
                    basic: UsbipHeaderBasic {
                        command: USBIP_RET_SUBMIT,
                        seqnum: cmd.basic.seqnum,
                        devid: 0,
                        direction: 0,
                        ep: 0,
                    },
                    status,
                    actual_length: actual_len as i32,
                    start_frame: cmd.start_frame,
                    number_of_packets: cmd.number_of_packets,
                    error_count: 0,
                };

                let mut wire = Vec::with_capacity(
                    USBIP_HEADER_LEN + in_data.len() + iso_descs.len() * USBIP_ISO_DESC_LEN,
                );
                wire.extend_from_slice(&ret.encode());
                if cmd.basic.direction == USBIP_DIR_IN && !in_data.is_empty() {
                    wire.extend_from_slice(&in_data);
                }
                for d in &iso_descs {
                    wire.extend_from_slice(&d.encode());
                }
                if stream.write_all(&wire).is_err() {
                    break;
                }
            }
            USBIP_CMD_UNLINK => {
                shared.unlinks_handled.fetch_add(1, Ordering::Relaxed);
                let mut ret = [0u8; USBIP_HEADER_LEN];
                let ret_basic = UsbipHeaderBasic {
                    command: USBIP_RET_UNLINK,
                    seqnum: basic.seqnum,
                    devid: 0,
                    direction: 0,
                    ep: 0,
                };
                ret[0..20].copy_from_slice(&ret_basic.encode());
                // status = 0 (clean unlink acknowledgement)
                if stream.write_all(&ret).is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
}

fn dispatch_urb(
    shared: &Arc<ServerShared>,
    cmd: &UsbipCmdSubmit,
    out_data: &[u8],
    iso_descs: &mut [UsbipIsoPacketDescriptor],
    buf_len: usize,
) -> (i32, Vec<u8>, usize) {
    match (cmd.basic.ep, cmd.basic.direction) {
        // EP0: Standard + HID Class + UAC1 Class control transfers
        (0, dir) => {
            let res = shared
                .state
                .lock()
                .map_err(|_| URB_STATUS_EPIPE)
                .and_then(|mut st| st.handle_ep0(&cmd.setup, out_data));
            match res {
                Ok(data) => {
                    if dir == USBIP_DIR_IN {
                        let n = data.len();
                        (URB_STATUS_OK, data, n)
                    } else {
                        (URB_STATUS_OK, Vec::new(), out_data.len())
                    }
                }
                Err(st) => (st, Vec::new(), 0),
            }
        }
        // EP 0x84: HID Interrupt IN (64B USB 0x01 Gamepad Report — dedicated zero-alloc queue + instant wake)
        (EP_HID_INT_IN, USBIP_DIR_IN) => {
            let report = shared.hid_in.pop_or_wait(Duration::from_millis(8));
            shared.hid_in_reports.fetch_add(1, Ordering::Relaxed);
            let n = buf_len.min(report.len());
            (URB_STATUS_OK, report[..n].to_vec(), n)
        }
        // EP 0x03: HID Interrupt OUT (48B/64B Game 0x02 Adaptive Triggers / Lightbar / Rumble)
        (EP_HID_INT_OUT, USBIP_DIR_OUT) => {
            if let Ok(st) = shared.state.lock() {
                st.forward_hid_output_02(out_data);
            }
            shared.hid_out_reports.fetch_add(1, Ordering::Relaxed);
            (URB_STATUS_OK, Vec::new(), out_data.len())
        }
        // EP 0x01: UAC1 ISO OUT (4ch 48 kHz 16-bit LE Speaker + Voice-Coil Haptics PCM)
        (EP_AUDIO_ISO_OUT, USBIP_DIR_OUT) => {
            if let Ok(st) = shared.state.lock() {
                if let Some(ref pacer) = st.pacer {
                    if iso_descs.is_empty() {
                        if !out_data.is_empty() {
                            pacer.push_usb_audio_pcm(out_data, 4);
                        }
                    } else {
                        for d in iso_descs.iter_mut() {
                            let start = (d.offset as usize).min(out_data.len());
                            let end = start.saturating_add(d.length as usize).min(out_data.len());
                            if end > start {
                                pacer.push_usb_audio_pcm(&out_data[start..end], 4);
                            }
                            d.actual_length = (end - start) as u32;
                            d.status = 0;
                        }
                    }
                } else {
                    for d in iso_descs.iter_mut() {
                        d.actual_length = d.length;
                        d.status = 0;
                    }
                }
            }
            let pkts = iso_descs.len().max(1) as u64;
            shared.iso_out_packets.fetch_add(pkts, Ordering::Relaxed);
            (URB_STATUS_OK, Vec::new(), out_data.len())
        }
        // EP 0x82: UAC1 ISO IN (2ch 48 kHz 16-bit LE Wireless Mic PCM decoded from BT 0xD4)
        (EP_MIC_ISO_IN, USBIP_DIR_IN) => {
            let pacer = shared.state.lock().ok().and_then(|st| st.pacer.clone());
            let mut in_buf = vec![0u8; buf_len];
            let actual = if iso_descs.is_empty() {
                if let Some(ref p) = pacer {
                    p.drain_mic_stereo_pcm(&mut in_buf)
                } else {
                    buf_len
                }
            } else {
                let mut total = 0usize;
                for d in iso_descs.iter_mut() {
                    let start = (d.offset as usize).min(in_buf.len());
                    let end = start.saturating_add(d.length as usize).min(in_buf.len());
                    let wrote = if let Some(ref p) = pacer {
                        p.drain_mic_stereo_pcm(&mut in_buf[start..end])
                    } else {
                        end - start
                    };
                    d.actual_length = wrote as u32;
                    d.status = 0;
                    total += wrote;
                }
                total
            };
            let pkts = iso_descs.len().max(1) as u64;
            shared.iso_in_packets.fetch_add(pkts, Ordering::Relaxed);
            in_buf.truncate(actual);
            (URB_STATUS_OK, in_buf, actual)
        }
        _ => (URB_STATUS_EPIPE, Vec::new(), 0),
    }
}

// ==================== usbip-win2 0.9.8.1 VHCI ENUMERATION & ATTACH ADAPTER ====================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VhciAttachError {
    DriverNotInstalled,
    AccessDeniedAdminRequired,
    DeviceBusy,
    IoFailed(String),
}

impl VhciAttachError {
    pub fn friendly_message_zh(&self) -> String {
        match self {
            Self::DriverNotInstalled => {
                "未检测到 usbip-win2 (0.9.8.1+) VHCI 虚拟主机控制器驱动；请先安装 usbip-win2 以启用蓝牙虚拟复合 DualSense。".into()
            }
            Self::AccessDeniedAdminRequired => {
                "挂载 usbip-win2 VHCI 需要管理员权限；建议以管理员启动 `--engine-daemon` 后台无 UAC 守护引擎。".into()
            }
            Self::DeviceBusy => "usbip-win2 VHCI 端口已被占用，请稍后重试或清理旧挂载端口。".into(),
            Self::IoFailed(msg) => format!("usbip-win2 VHCI 挂载失败：{msg}"),
        }
    }
}

/// Enumerates present `usbip-win2` UDE VHCI device interface paths via SetupAPI.
pub fn enumerate_vhci_device_paths() -> Vec<String> {
    let mut paths = Vec::new();
    let dev_info = match unsafe {
        SetupDiGetClassDevsW(
            Some(&GUID_DEVINTERFACE_USBIP_VHCI),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    } {
        Ok(h) => h,
        Err(_) => return paths,
    };

    let mut index = 0u32;
    loop {
        let mut iface_data = SP_DEVICE_INTERFACE_DATA {
            cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        if unsafe {
            SetupDiEnumDeviceInterfaces(
                dev_info,
                None,
                &GUID_DEVINTERFACE_USBIP_VHCI,
                index,
                &mut iface_data,
            )
        }
        .is_err()
        {
            break;
        }
        index += 1;

        let mut required = 0u32;
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &iface_data,
                None,
                0,
                Some(&mut required),
                None,
            )
        };
        if required == 0 || required > 16_384 {
            continue;
        }
        let mut buf = vec![0u8; required as usize];
        let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        unsafe {
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        }
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &iface_data,
                Some(detail),
                required,
                None,
                None,
            )
        }
        .is_ok()
        {
            let ptr = unsafe { std::ptr::addr_of!((*detail).DevicePath) as *const u16 };
            let mut len = 0usize;
            let max_u16 = (required as usize) / 2;
            unsafe {
                while len < max_u16 && *ptr.add(len) != 0 {
                    len += 1;
                }
                let s = OsString::from_wide(std::slice::from_raw_parts(ptr, len))
                    .to_string_lossy()
                    .into_owned();
                if !s.is_empty() {
                    paths.push(s);
                }
            }
        }
    }

    unsafe {
        let _ = SetupDiDestroyDeviceInfoList(dev_info);
    }
    paths
}

/// Locates installed `usbip.exe` from standard `usbip-win2` installation folders or `PATH`.
pub fn find_usbip_cli_exe() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(pf) = std::env::var("ProgramFiles") {
        candidates.push(PathBuf::from(&pf).join("usbip-win2").join("usbip.exe"));
        candidates.push(PathBuf::from(&pf).join("usbip-win2").join("bin").join("usbip.exe"));
    }
    if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
        candidates.push(PathBuf::from(&pf86).join("usbip-win2").join("usbip.exe"));
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in path_var.split(';') {
            if !dir.trim().is_empty() {
                candidates.push(PathBuf::from(dir.trim()).join("usbip.exe"));
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Attaches the local loopback USB/IP DualSense server to `usbip-win2 0.9.8.1` VHCI
/// via native `IOCTL_USBIP_VHCI_PLUGIN_HARDWARE_ONCE` (with graceful `PLUGIN_HARDWARE` and `usbip.exe` fallback).
pub fn vhci_attach_local(
    tcp_port: u16,
    bus_id: &str,
    serial: &str,
    low_latency_wsk: bool,
) -> Result<i32, VhciAttachError> {
    let paths = enumerate_vhci_device_paths();
    let Some(vhci_path) = paths.first() else {
        // Fallback: if VHCI interface wasn't enumerated yet, check CLI tool
        if let Some(cli) = find_usbip_cli_exe() {
            return attach_via_usbip_cli(&cli, tcp_port, bus_id);
        }
        return Err(VhciAttachError::DriverNotInstalled);
    };

    let wide: Vec<u16> = vhci_path.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = match unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    } {
        Ok(h) if h != INVALID_HANDLE_VALUE => h,
        _ => {
            let err = unsafe { GetLastError() };
            if err == ERROR_ACCESS_DENIED {
                return Err(VhciAttachError::AccessDeniedAdminRequired);
            }
            return Err(VhciAttachError::IoFailed(format!(
                "CreateFileW(VHCI) failed (Win32 error {})",
                err.0
            )));
        }
    };

    let mut req = PluginHardwareIoctl::new("127.0.0.1", tcp_port, bus_id, serial, low_latency_wsk);
    let mut bytes_ret = 0u32;
    let out_len = 8u32; // offsetof(port) + sizeof(port)

    let mut ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_USBIP_VHCI_PLUGIN_HARDWARE_ONCE,
            Some(&req as *const _ as *const _),
            std::mem::size_of::<PluginHardwareIoctl>() as u32,
            Some(&mut req as *mut _ as *mut _),
            out_len,
            Some(&mut bytes_ret),
            None,
        )
        .is_ok()
    };

    if !ok && unsafe { GetLastError() } == ERROR_INVALID_FUNCTION {
        ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_USBIP_VHCI_PLUGIN_HARDWARE,
                Some(&req as *const _ as *const _),
                std::mem::size_of::<PluginHardwareIoctl>() as u32,
                Some(&mut req as *mut _ as *mut _),
                out_len,
                Some(&mut bytes_ret),
                None,
            )
            .is_ok()
        };
    }

    let last_err = unsafe { GetLastError() };
    unsafe {
        let _ = CloseHandle(handle);
    }

    if ok && bytes_ret >= 8 && req.port > 0 {
        return Ok(req.port);
    }

    // If direct IOCTL failed (e.g. older usbip-win2 ABI), attempt `usbip.exe` CLI fallback
    if let Some(cli) = find_usbip_cli_exe() {
        if let Ok(port) = attach_via_usbip_cli(&cli, tcp_port, bus_id) {
            return Ok(port);
        }
    }

    if last_err == ERROR_ACCESS_DENIED {
        Err(VhciAttachError::AccessDeniedAdminRequired)
    } else {
        Err(VhciAttachError::IoFailed(format!(
            "DeviceIoControl(PLUGIN_HARDWARE) failed (Win32 error {})",
            last_err.0
        )))
    }
}

fn attach_via_usbip_cli(cli: &PathBuf, tcp_port: u16, bus_id: &str) -> Result<i32, VhciAttachError> {
    let out = Command::new(cli)
        .args([
            "attach",
            "--terse",
            "-r",
            "127.0.0.1",
            "--tcp-port",
            &tcp_port.to_string(),
            "-b",
            bus_id,
        ])
        .output()
        .map_err(|e| VhciAttachError::IoFailed(format!("usbip.exe exec failed: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.to_ascii_lowercase().contains("access") || stderr.contains("denied") {
            return Err(VhciAttachError::AccessDeniedAdminRequired);
        }
        return Err(VhciAttachError::IoFailed(if stderr.is_empty() {
            format!("usbip.exe exited with {}", out.status)
        } else {
            stderr
        }));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    for token in stdout.split_whitespace().rev() {
        if let Ok(port) = token.parse::<i32>() {
            if port > 0 {
                return Ok(port);
            }
        }
    }
    Ok(1)
}

/// Detaches a virtual device from `usbip-win2` VHCI hub port `vhci_port`.
pub fn vhci_detach_port(vhci_port: i32) -> Result<(), VhciAttachError> {
    let paths = enumerate_vhci_device_paths();
    if let Some(vhci_path) = paths.first() {
        let wide: Vec<u16> = vhci_path.encode_utf16().chain(std::iter::once(0)).collect();
        if let Ok(handle) = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        } {
            if handle != INVALID_HANDLE_VALUE {
                let req = PlugoutHardwareIoctl::new(vhci_port);
                let mut ret = 0u32;
                let ok = unsafe {
                    DeviceIoControl(
                        handle,
                        IOCTL_USBIP_VHCI_PLUGOUT_HARDWARE,
                        Some(&req as *const _ as *const _),
                        std::mem::size_of::<PlugoutHardwareIoctl>() as u32,
                        None,
                        0,
                        Some(&mut ret),
                        None,
                    )
                    .is_ok()
                };
                unsafe {
                    let _ = CloseHandle(handle);
                }
                if ok {
                    return Ok(());
                }
            }
        }
    }
    if let Some(cli) = find_usbip_cli_exe() {
        let status = Command::new(cli)
            .args(["detach", "-p", &vhci_port.to_string()])
            .status()
            .map_err(|e| VhciAttachError::IoFailed(format!("usbip.exe detach failed: {e}")))?;
        if status.success() {
            return Ok(());
        }
    }
    Err(VhciAttachError::DriverNotInstalled)
}

/// RAII handle for an active `usbip-win2` VHCI port attachment (auto-detaches on `Drop`).
pub struct UsbipVhciLease {
    port: i32,
}

impl UsbipVhciLease {
    pub fn attach(
        tcp_port: u16,
        bus_id: &str,
        serial: &str,
        low_latency_wsk: bool,
    ) -> Result<Self, VhciAttachError> {
        let port = vhci_attach_local(tcp_port, bus_id, serial, low_latency_wsk)?;
        Ok(Self { port })
    }

    pub const fn vhci_port(&self) -> i32 {
        self.port
    }
}

impl Drop for UsbipVhciLease {
    fn drop(&mut self) {
        let _ = vhci_detach_port(self.port);
    }
}

// ==================== WINDOWS DRIVER STACK DETECTION ====================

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

    pub const fn to_u8(self) -> u8 {
        match self {
            Self::NotInstalled => 0,
            Self::InstalledStopped => 1,
            Self::Running => 2,
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::InstalledStopped,
            2 => Self::Running,
            _ => Self::NotInstalled,
        }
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
    pub opus_path: String,
    pub windows_service_installed: bool,
    pub windows_service_running: bool,
}

impl Default for DriverStackStatus {
    fn default() -> Self {
        Self {
            usbip_win2: DriverState::NotInstalled,
            hidhide: DriverState::NotInstalled,
            vigembus: DriverState::NotInstalled,
            opus_available: false,
            opus_version: String::new(),
            opus_path: String::new(),
            windows_service_installed: false,
            windows_service_running: false,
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
        let svc_state = query_scm_service(scm, &["DualFusionNativeSvc"]);
        status.windows_service_installed = svc_state != DriverState::NotInstalled;
        status.windows_service_running = svc_state == DriverState::Running;
        unsafe {
            let _ = CloseServiceHandle(scm);
        }
    }

    if !enumerate_vhci_device_paths().is_empty() {
        status.usbip_win2 = DriverState::Running;
    }
    if HidHideDriver::is_available() {
        status.hidhide = DriverState::Running;
    }

    if let Some((ver, path)) = probe_libopus_info() {
        status.opus_available = true;
        status.opus_version = ver.to_string();
        status.opus_path = path.to_string();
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
