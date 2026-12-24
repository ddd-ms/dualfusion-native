//! Clean Engine-UI separation layer (`EngineHost` + `ServiceCommand` + `EngineSnapshot`)
//! with real Win32 Named Pipe IPC server & client (`\\.\pipe\DualFusionNative.Engine`)
//! protected by a current-user SID SDDL/DACL security descriptor, plus Windows Service
//! (`DualFusionNativeSvc`) and headless `--engine-daemon` support.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE,
    ERROR_CANCELLED, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS,
    ERROR_SERVICE_NOT_ACTIVE, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL,
    FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, WaitNamedPipeW,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
    RegisterServiceCtrlHandlerW, SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
    SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING,
    SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP, SERVICE_STOPPED, SERVICE_STOP_PENDING,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, ResetEvent, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::audio_guard::{AudioChannelState, AudioGuard, AudioGuardSnapshot};
use crate::bluetooth::{
    probe_bluetooth_environment, BluetoothEnvironment, BtOnboardingFsm, OnboardingStep,
    PairedDualSenseInfo,
};
use crate::config::AppConfig;
use crate::hid::{
    enumerate_physical_controllers, HidControllerStream, PhysicalHidReader, ProbedController,
};
use crate::hidhide::{recover_journal, HidHideTakeover};
use crate::opus::{DynamicOpusDecoder, DynamicOpusEncoder};
use crate::pacer::{BluetoothPacer, PacerConfig, PacerSnapshot};
use crate::protocol::{BtAudioRoute, ControllerModel, OutputMode, Transport};
use crate::usbip::{
    inspect_driver_stack, DriverStackStatus, DriverState, UsbipCompositeServer, UsbipServerStats,
    UsbipVhciLease,
};

pub const SERVICE_PIPE_NAME: &str = r"\\.\pipe\DualFusionNative.Engine";
pub const WINDOWS_SERVICE_NAME: &str = "DualFusionNativeSvc";
pub const WINDOWS_SERVICE_DISPLAY_NAME: &str = "DualFusion Native Engine Service";
pub const WINDOWS_SERVICE_DESCRIPTION: &str =
    "DualFusion Native zero-UAC DualSense Bluetooth full-feature background engine";
const SERVICE_DELETE_ACCESS: u32 = 0x0001_0000; // Win32 DELETE standard right

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineRunMode {
    InProcess = 0,
    DaemonPipe = 1,
}

impl EngineRunMode {
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::DaemonPipe,
            _ => Self::InProcess,
        }
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::InProcess => "进程内引擎",
            Self::DaemonPipe => "后台无 UAC 守护引擎 (Named Pipe)",
        }
    }
}

/// Commands accepted by the engine core from either in-process Direct2D UI or Named Pipe IPC clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceCommand {
    SetOutputMode(OutputMode),
    SetBtFullFeatures(bool),
    SetHidHideEnabled(bool),
    SetAudioRoute(BtAudioRoute),
    SetRumblePct(u8),
    SetSpeakerVolPct(u8),
    SetAllowBtMic(bool),
    SetMicMuted(bool),
    SetUseReport39(bool),
    TriggerHapticsTest,
    TriggerSpeakerTest,
    TriggerAdaptiveTest,
    AudioGuardPromoteQuad,
    AudioGuardRestoreDefaults,
    RefreshEnvironment,
}

impl ServiceCommand {
    /// Compact line-based IPC framing for Named Pipe / Windows Service communication.
    pub fn encode_ipc_line(&self) -> String {
        match *self {
            Self::SetOutputMode(m) => format!("MODE {}", m as u8),
            Self::SetBtFullFeatures(b) => format!("BTFULL {}", b as u8),
            Self::SetHidHideEnabled(b) => format!("HIDHIDE {}", b as u8),
            Self::SetAudioRoute(r) => format!("ROUTE {}", r as u8),
            Self::SetRumblePct(v) => format!("RUMBLE {}", v.min(100)),
            Self::SetSpeakerVolPct(v) => format!("SPKVOL {}", v.min(100)),
            Self::SetAllowBtMic(b) => format!("BTMIC {}", b as u8),
            Self::SetMicMuted(b) => format!("MICMUTE {}", b as u8),
            Self::SetUseReport39(b) => format!("USE39 {}", b as u8),
            Self::TriggerHapticsTest => "TEST_HAP".into(),
            Self::TriggerSpeakerTest => "TEST_SPK".into(),
            Self::TriggerAdaptiveTest => "TEST_TRIG".into(),
            Self::AudioGuardPromoteQuad => "AUDIO_QUAD".into(),
            Self::AudioGuardRestoreDefaults => "AUDIO_RESTORE".into(),
            Self::RefreshEnvironment => "REFRESH".into(),
        }
    }

    pub fn decode_ipc_line(line: &str) -> Option<Self> {
        let mut parts = line.trim().split_whitespace();
        let cmd = parts.next()?;
        let arg = parts.next();
        match cmd {
            "MODE" => OutputMode::from_u8(arg?.parse().ok()?).map(Self::SetOutputMode),
            "BTFULL" => Some(Self::SetBtFullFeatures(arg? == "1")),
            "HIDHIDE" => Some(Self::SetHidHideEnabled(arg? == "1")),
            "ROUTE" => Some(Self::SetAudioRoute(BtAudioRoute::from_u8(arg?.parse().ok()?))),
            "RUMBLE" => Some(Self::SetRumblePct(arg?.parse::<u8>().ok()?.min(100))),
            "SPKVOL" => Some(Self::SetSpeakerVolPct(arg?.parse::<u8>().ok()?.min(100))),
            "BTMIC" => Some(Self::SetAllowBtMic(arg? == "1")),
            "MICMUTE" => Some(Self::SetMicMuted(arg? == "1")),
            "USE39" => Some(Self::SetUseReport39(arg? == "1")),
            "TEST_HAP" => Some(Self::TriggerHapticsTest),
            "TEST_SPK" => Some(Self::TriggerSpeakerTest),
            "TEST_TRIG" => Some(Self::TriggerAdaptiveTest),
            "AUDIO_QUAD" => Some(Self::AudioGuardPromoteQuad),
            "AUDIO_RESTORE" => Some(Self::AudioGuardRestoreDefaults),
            "REFRESH" => Some(Self::RefreshEnvironment),
            _ => None,
        }
    }
}

/// Immutable snapshot read by the Direct2D UI & system tray on every paint/refresh tick.
#[derive(Debug, Clone)]
pub struct EngineSnapshot {
    pub config: AppConfig,
    pub engine_mode: EngineRunMode,
    pub pipe_connected: bool,
    pub connected: bool,
    pub model: Option<ControllerModel>,
    pub transport: Option<Transport>,
    pub polling_hz: u16,
    pub hid_frames_total: u64,
    pub battery_pct: Option<u8>,
    pub charging: bool,
    pub device_path: String,
    pub hidhide_active: bool,
    pub hidhide_warning: String,
    pub bt_env: BluetoothEnvironment,
    pub onboarding_step: OnboardingStep,
    pub drivers: DriverStackStatus,
    pub pacer: PacerSnapshot,
    pub usbip: UsbipServerStats,
    pub audio_guard: AudioGuardSnapshot,
    pub status_banner: String,
}

impl Default for EngineSnapshot {
    fn default() -> Self {
        Self {
            config: AppConfig::default(),
            engine_mode: EngineRunMode::InProcess,
            pipe_connected: false,
            connected: false,
            model: None,
            transport: None,
            polling_hz: 0,
            hid_frames_total: 0,
            battery_pct: None,
            charging: false,
            device_path: String::new(),
            hidhide_active: false,
            hidhide_warning: String::new(),
            bt_env: BluetoothEnvironment::default(),
            onboarding_step: OnboardingStep::PairGuideCreatePs,
            drivers: DriverStackStatus::default(),
            pacer: PacerSnapshot::default(),
            usbip: UsbipServerStats::default(),
            audio_guard: AudioGuardSnapshot::default(),
            status_banner: "等待 DualSense 手柄接入…".into(),
        }
    }
}

// ==================== ZERO-SERDE ENGINE SNAPSHOT IPC WIRE CODEC ====================

fn escape_ipc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%25"),
            ';' => out.push_str("%3B"),
            '=' => out.push_str("%3D"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_ipc(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex_str, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// Serializes an `EngineSnapshot` into a compact single-line `SNAP ...` Named Pipe wire frame.
pub fn encode_snapshot_ipc(s: &EngineSnapshot) -> String {
    let model_u8: u8 = match s.model {
        None => 0,
        Some(ControllerModel::DualSense) => 1,
        Some(ControllerModel::DualSenseEdge) => 2,
    };
    let tr_u8: u8 = match s.transport {
        None => 0,
        Some(Transport::Usb) => 1,
        Some(Transport::Bluetooth) => 2,
    };
    let batt_i16: i16 = s.battery_pct.map(|b| b as i16).unwrap_or(-1);
    let vhci_p: i32 = s.usbip.vhci_attached_port.unwrap_or(-1);
    format!(
        "SNAP mode={};btf={};hh={};auto={};route={};rmb={};spk={};mic={};mmute={};u39={};min={};\
         em={};pc={};conn={};mdl={};tr={};hz={};hfr={};batt={};chg={};path={};hha={};hhw={};\
         bta={};btr={};btrn={};btpc={};step={};\
         du={};dh={};dv={};do={};dov={};dop={};dsvc={};dsvcr={};\
         pa={};phr={};poa={};pov={};pvc={};pas={};pmd={};p31={};p32={};p36={};p39={};pmp={};pmdec={};pwe={};php={};pap={};pmpk={};perr={};\
         ur={};up={};uc={};uvp={};uvs={};uu={};uhi={};uho={};uio={};uii={};unl={};\
         agcs={};agen={};agch={};agsr={};agmk={};agvl={};agvb={};agdr={};agdc={};agar={};agrc={};agqp={};agpc={};agla={};banner={}",
        s.config.output_mode as u8,
        s.config.bt_full_features as u8,
        s.config.hidhide_enabled as u8,
        s.config.auto_engage_bt_full as u8,
        s.config.bt_audio_route as u8,
        s.config.rumble_pct,
        s.config.speaker_vol_pct,
        s.config.allow_bt_mic as u8,
        s.config.mic_muted as u8,
        s.config.use_report_39 as u8,
        s.config.start_minimized as u8,
        s.engine_mode.to_u8(),
        s.pipe_connected as u8,
        s.connected as u8,
        model_u8,
        tr_u8,
        s.polling_hz,
        s.hid_frames_total,
        batt_i16,
        s.charging as u8,
        escape_ipc(&s.device_path),
        s.hidhide_active as u8,
        escape_ipc(&s.hidhide_warning),
        s.bt_env.has_adapter as u8,
        s.bt_env.radio_enabled as u8,
        escape_ipc(&s.bt_env.radio_name),
        s.bt_env.paired_controllers.len(),
        s.onboarding_step.to_u8(),
        s.drivers.usbip_win2.to_u8(),
        s.drivers.hidhide.to_u8(),
        s.drivers.vigembus.to_u8(),
        s.drivers.opus_available as u8,
        escape_ipc(&s.drivers.opus_version),
        escape_ipc(&s.drivers.opus_path),
        s.drivers.windows_service_installed as u8,
        s.drivers.windows_service_running as u8,
        s.pacer.active as u8,
        s.pacer.high_res_timer as u8,
        s.pacer.opus_available as u8,
        escape_ipc(&s.pacer.opus_version),
        s.pacer.voice_coil_active as u8,
        s.pacer.audio_streaming as u8,
        s.pacer.mic_duplex_active as u8,
        s.pacer.packets_31,
        s.pacer.packets_32,
        s.pacer.packets_36,
        s.pacer.packets_39,
        s.pacer.mic_packets,
        s.pacer.mic_decoded,
        s.pacer.write_errors,
        s.pacer.haptic_peak_pct,
        s.pacer.audio_peak_pct,
        s.pacer.mic_peak_pct,
        escape_ipc(&s.pacer.last_error),
        s.usbip.running as u8,
        s.usbip.port,
        s.usbip.client_connected as u8,
        vhci_p,
        escape_ipc(&s.usbip.vhci_status_msg),
        s.usbip.urbs_total,
        s.usbip.hid_in_reports,
        s.usbip.hid_out_reports,
        s.usbip.iso_out_packets,
        s.usbip.iso_in_packets,
        s.usbip.unlinks_handled,
        s.audio_guard.channel_state.to_u8(),
        escape_ipc(&s.audio_guard.endpoint_name),
        s.audio_guard.channels,
        s.audio_guard.sample_rate,
        s.audio_guard.channel_mask,
        s.audio_guard.volume_pct,
        s.audio_guard.is_virtual_bus as u8,
        escape_ipc(&s.audio_guard.default_render_name),
        escape_ipc(&s.audio_guard.default_capture_name),
        s.audio_guard.anti_hijack_armed as u8,
        s.audio_guard.restore_count,
        s.audio_guard.quad_promotions,
        s.audio_guard.policy_config_available as u8,
        escape_ipc(&s.audio_guard.last_action),
        escape_ipc(&s.status_banner),
    )
}

/// Decodes a `SNAP ...` Named Pipe wire frame back into an `EngineSnapshot`.
pub fn decode_snapshot_ipc(line: &str) -> Option<EngineSnapshot> {
    let body = line.trim().strip_prefix("SNAP ")?;
    let mut s = EngineSnapshot::default();
    let mut paired_count = 0usize;

    for pair in body.split(';') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "mode" => {
                if let Some(m) = v.parse::<u8>().ok().and_then(OutputMode::from_u8) {
                    s.config.output_mode = m;
                }
            }
            "btf" => s.config.bt_full_features = v == "1",
            "hh" => s.config.hidhide_enabled = v == "1",
            "auto" => s.config.auto_engage_bt_full = v == "1",
            "route" => {
                if let Ok(n) = v.parse::<u8>() {
                    s.config.bt_audio_route = BtAudioRoute::from_u8(n);
                }
            }
            "rmb" => s.config.rumble_pct = v.parse().unwrap_or(85).min(100),
            "spk" => s.config.speaker_vol_pct = v.parse().unwrap_or(80).min(100),
            "mic" => s.config.allow_bt_mic = v == "1",
            "mmute" => s.config.mic_muted = v == "1",
            "u39" => s.config.use_report_39 = v == "1",
            "min" => s.config.start_minimized = v == "1",
            "em" => s.engine_mode = EngineRunMode::from_u8(v.parse().unwrap_or(0)),
            "pc" => s.pipe_connected = v == "1",
            "conn" => s.connected = v == "1",
            "mdl" => {
                s.model = match v {
                    "1" => Some(ControllerModel::DualSense),
                    "2" => Some(ControllerModel::DualSenseEdge),
                    _ => None,
                };
            }
            "tr" => {
                s.transport = match v {
                    "1" => Some(Transport::Usb),
                    "2" => Some(Transport::Bluetooth),
                    _ => None,
                };
            }
            "hz" => s.polling_hz = v.parse().unwrap_or(0),
            "hfr" => s.hid_frames_total = v.parse().unwrap_or(0),
            "batt" => {
                let b = v.parse::<i16>().unwrap_or(-1);
                s.battery_pct = if b >= 0 { Some((b as u8).min(100)) } else { None };
            }
            "chg" => s.charging = v == "1",
            "path" => s.device_path = unescape_ipc(v),
            "hha" => s.hidhide_active = v == "1",
            "hhw" => s.hidhide_warning = unescape_ipc(v),
            "bta" => s.bt_env.has_adapter = v == "1",
            "btr" => s.bt_env.radio_enabled = v == "1",
            "btrn" => s.bt_env.radio_name = unescape_ipc(v),
            "btpc" => paired_count = v.parse().unwrap_or(0).min(16),
            "step" => s.onboarding_step = OnboardingStep::from_u8(v.parse().unwrap_or(2)),
            "du" => s.drivers.usbip_win2 = DriverState::from_u8(v.parse().unwrap_or(0)),
            "dh" => s.drivers.hidhide = DriverState::from_u8(v.parse().unwrap_or(0)),
            "dv" => s.drivers.vigembus = DriverState::from_u8(v.parse().unwrap_or(0)),
            "do" => s.drivers.opus_available = v == "1",
            "dov" => s.drivers.opus_version = unescape_ipc(v),
            "dop" => s.drivers.opus_path = unescape_ipc(v),
            "dsvc" => s.drivers.windows_service_installed = v == "1",
            "dsvcr" => s.drivers.windows_service_running = v == "1",
            "pa" => s.pacer.active = v == "1",
            "phr" => s.pacer.high_res_timer = v == "1",
            "poa" => s.pacer.opus_available = v == "1",
            "pov" => s.pacer.opus_version = unescape_ipc(v),
            "pvc" => s.pacer.voice_coil_active = v == "1",
            "pas" => s.pacer.audio_streaming = v == "1",
            "pmd" => s.pacer.mic_duplex_active = v == "1",
            "p31" => s.pacer.packets_31 = v.parse().unwrap_or(0),
            "p32" => s.pacer.packets_32 = v.parse().unwrap_or(0),
            "p36" => s.pacer.packets_36 = v.parse().unwrap_or(0),
            "p39" => s.pacer.packets_39 = v.parse().unwrap_or(0),
            "pmp" => s.pacer.mic_packets = v.parse().unwrap_or(0),
            "pmdec" => s.pacer.mic_decoded = v.parse().unwrap_or(0),
            "pwe" => s.pacer.write_errors = v.parse().unwrap_or(0),
            "php" => s.pacer.haptic_peak_pct = v.parse().unwrap_or(0),
            "pap" => s.pacer.audio_peak_pct = v.parse().unwrap_or(0),
            "pmpk" => s.pacer.mic_peak_pct = v.parse().unwrap_or(0),
            "perr" => s.pacer.last_error = unescape_ipc(v),
            "ur" => s.usbip.running = v == "1",
            "up" => s.usbip.port = v.parse().unwrap_or(0),
            "uc" => s.usbip.client_connected = v == "1",
            "uvp" => {
                let p = v.parse::<i32>().unwrap_or(-1);
                s.usbip.vhci_attached_port = if p > 0 { Some(p) } else { None };
            }
            "uvs" => s.usbip.vhci_status_msg = unescape_ipc(v),
            "uu" => s.usbip.urbs_total = v.parse().unwrap_or(0),
            "uhi" => s.usbip.hid_in_reports = v.parse().unwrap_or(0),
            "uho" => s.usbip.hid_out_reports = v.parse().unwrap_or(0),
            "uio" => s.usbip.iso_out_packets = v.parse().unwrap_or(0),
            "uii" => s.usbip.iso_in_packets = v.parse().unwrap_or(0),
            "unl" => s.usbip.unlinks_handled = v.parse().unwrap_or(0),
            "agcs" => s.audio_guard.channel_state = AudioChannelState::from_u8(v.parse().unwrap_or(0)),
            "agen" => s.audio_guard.endpoint_name = unescape_ipc(v),
            "agch" => s.audio_guard.channels = v.parse().unwrap_or(0),
            "agsr" => s.audio_guard.sample_rate = v.parse().unwrap_or(0),
            "agmk" => s.audio_guard.channel_mask = v.parse().unwrap_or(0),
            "agvl" => s.audio_guard.volume_pct = v.parse().unwrap_or(0),
            "agvb" => s.audio_guard.is_virtual_bus = v == "1",
            "agdr" => s.audio_guard.default_render_name = unescape_ipc(v),
            "agdc" => s.audio_guard.default_capture_name = unescape_ipc(v),
            "agar" => s.audio_guard.anti_hijack_armed = v == "1",
            "agrc" => s.audio_guard.restore_count = v.parse().unwrap_or(0),
            "agqp" => s.audio_guard.quad_promotions = v.parse().unwrap_or(0),
            "agpc" => s.audio_guard.policy_config_available = v == "1",
            "agla" => s.audio_guard.last_action = unescape_ipc(v),
            "banner" => s.status_banner = unescape_ipc(v),
            _ => {}
        }
    }

    for i in 0..paired_count {
        s.bt_env.paired_controllers.push(PairedDualSenseInfo {
            name: format!("DualSense #{i}"),
            address: 0,
            connected: s.connected && s.transport == Some(Transport::Bluetooth),
            remembered: true,
            is_edge: s.model == Some(ControllerModel::DualSenseEdge),
        });
    }
    Some(s)
}

// ==================== WIN32 CURRENT-USER SID SDDL SECURITY DESCRIPTOR ====================

/// Queries the current Windows process token's user SID string (e.g. `S-1-5-21-...`).
pub fn current_user_sid_string() -> Result<String, String> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|e| format!("OpenProcessToken failed: {e}"))?;

    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if needed == 0 {
        unsafe {
            let _ = CloseHandle(token);
        }
        return Err("GetTokenInformation(TokenUser) returned size 0".into());
    }

    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut _),
            needed,
            &mut needed,
        )
    };
    unsafe {
        let _ = CloseHandle(token);
    }
    ok.map_err(|e| format!("GetTokenInformation(TokenUser) failed: {e}"))?;

    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut sid_pwstr = PWSTR::null();
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_pwstr) }
        .map_err(|e| format!("ConvertSidToStringSidW failed: {e}"))?;

    let sid_str = unsafe {
        let mut len = 0usize;
        while *sid_pwstr.0.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(sid_pwstr.0, len));
        let _ = LocalFree(HLOCAL(sid_pwstr.0 as *mut _));
        s
    };
    Ok(sid_str)
}

/// Builds a strict SDDL DACL string allowing only LocalSystem (`SY`), Builtin Admins (`BA`),
/// and the current user SID (plus an optional interactive user SID when running as a LocalSystem service).
pub fn build_pipe_sddl_for_sid(user_sid: &str, extra_user_sid: Option<&str>) -> String {
    if user_sid.eq_ignore_ascii_case("S-1-5-18") {
        // LocalSystem Windows Service: allow designated interactive user SID, or Authenticated Users R/W
        if let Some(extra) = extra_user_sid.filter(|s| s.starts_with("S-1-")) {
            format!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;{extra})")
        } else {
            "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)".to_string()
        }
    } else if let Some(extra) = extra_user_sid.filter(|s| s.starts_with("S-1-") && *s != user_sid) {
        format!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user_sid})(A;;GRGW;;;{extra})")
    } else {
        format!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user_sid})")
    }
}

/// RAII Win32 `PSECURITY_DESCRIPTOR` parsed from an SDDL DACL string (`LocalFree`'d on `Drop`).
pub struct PipeSecurityDescriptor {
    sd: PSECURITY_DESCRIPTOR,
    sddl: String,
}

// SAFETY: Immutable kernel security descriptor pointer freed once on `Drop`.
unsafe impl Send for PipeSecurityDescriptor {}
unsafe impl Sync for PipeSecurityDescriptor {}

impl PipeSecurityDescriptor {
    pub fn for_current_user(extra_user_sid: Option<&str>) -> Result<Self, String> {
        let user_sid = current_user_sid_string()?;
        let sddl = build_pipe_sddl_for_sid(&user_sid, extra_user_sid);
        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .map_err(|e| format!("ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {e}"))?;
        Ok(Self { sd, sddl })
    }

    pub fn sddl(&self) -> &str {
        &self.sddl
    }

    pub fn as_security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for PipeSecurityDescriptor {
    fn drop(&mut self) {
        if !self.sd.0.is_null() {
            unsafe {
                let _ = LocalFree(HLOCAL(self.sd.0));
            }
            self.sd = PSECURITY_DESCRIPTOR::default();
        }
    }
}

// ==================== WIN32 NAMED PIPE SERVER & CLIENT ====================

struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}
unsafe impl Sync for SendHandle {}

impl Drop for SendHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Real Win32 Named Pipe IPC server protected by current-user SID SDDL/DACL.
/// Supports concurrent clients, bidirectional `ServiceCommand` execution,
/// on-demand `GET_SNAPSHOT`, and real-time `SUBSCRIBE` snapshot push.
pub struct NamedPipeServer {
    pipe_name: String,
    sddl: String,
    stop: Arc<AtomicBool>,
    stop_event: Arc<SendHandle>,
    accept_thread: Option<JoinHandle<()>>,
}

impl NamedPipeServer {
    pub fn start(
        pipe_name: &str,
        host: Arc<EngineHost>,
        extra_user_sid: Option<&str>,
    ) -> Result<Self, String> {
        let sec = Arc::new(PipeSecurityDescriptor::for_current_user(extra_user_sid)?);
        let sddl = sec.sddl().to_string();
        let stop_ev = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW(pipe stop) failed: {e}"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_event = Arc::new(SendHandle(stop_ev));

        // Create the first pipe instance synchronously before returning so clients can connect immediately!
        let first_pipe = create_pipe_instance(pipe_name, &sec)?;

        let name_owned = pipe_name.to_string();
        let t_name = name_owned.clone();
        let t_stop = Arc::clone(&stop);
        let t_stop_ev = Arc::clone(&stop_event);
        let t_sec = Arc::clone(&sec);

        let accept_thread = thread::Builder::new()
            .name("dualfusion-pipe-srv".into())
            .spawn(move || {
                pipe_accept_loop(t_name, first_pipe, t_sec, host, t_stop, t_stop_ev);
            })
            .map_err(|e| format!("NamedPipeServer thread spawn failed: {e}"))?;

        Ok(Self {
            pipe_name: name_owned,
            sddl,
            stop,
            stop_event,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub fn sddl(&self) -> &str {
        &self.sddl
    }
}

impl Drop for NamedPipeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        unsafe {
            let _ = SetEvent(self.stop_event.0);
        }
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

fn create_pipe_instance(pipe_name: &str, sec: &PipeSecurityDescriptor) -> Result<SendHandle, String> {
    let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
    let sa = sec.as_security_attributes();
    let h = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            16_384,
            16_384,
            0,
            Some(&sa),
        )
    };
    if h == INVALID_HANDLE_VALUE || h.is_invalid() {
        let err = unsafe { GetLastError() };
        return Err(format!("CreateNamedPipeW({pipe_name}) failed (Win32 error {})", err.0));
    }
    Ok(SendHandle(h))
}

fn pipe_accept_loop(
    pipe_name: String,
    first_pipe: SendHandle,
    sec: Arc<PipeSecurityDescriptor>,
    host: Arc<EngineHost>,
    stop: Arc<AtomicBool>,
    stop_event: Arc<SendHandle>,
) {
    let Ok(conn_ev) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
        return;
    };
    let conn_ev = SendHandle(conn_ev);
    let mut current_pipe = Some(first_pipe);
    let mut client_threads: Vec<JoinHandle<()>> = Vec::new();

    while !stop.load(Ordering::Acquire) {
        // Reap finished client threads opportunistically
        client_threads.retain(|t| !t.is_finished());

        let pipe = match current_pipe.take() {
            Some(p) => p,
            None => match create_pipe_instance(&pipe_name, &sec) {
                Ok(p) => p,
                Err(_) => {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
            },
        };

        unsafe {
            let _ = ResetEvent(conn_ev.0);
        }
        let mut ov = OVERLAPPED {
            hEvent: conn_ev.0,
            ..Default::default()
        };

        let mut connected = false;
        match unsafe { ConnectNamedPipe(pipe.0, Some(&mut ov)) } {
            Ok(()) => connected = true,
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_PIPE_CONNECTED {
                    connected = true;
                } else if err == ERROR_IO_PENDING {
                    let handles = [stop_event.0, conn_ev.0];
                    let res = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    if res == WAIT_OBJECT_0 || stop.load(Ordering::Acquire) {
                        unsafe {
                            let _ = CancelIoEx(pipe.0, Some(&ov));
                        }
                        break;
                    }
                    let mut dummy = 0u32;
                    if unsafe { GetOverlappedResult(pipe.0, &ov, &mut dummy, false) }.is_ok() {
                        connected = true;
                    }
                }
            }
        }

        if connected && !stop.load(Ordering::Acquire) {
            let c_host = Arc::clone(&host);
            let c_stop = Arc::clone(&stop);
            let c_stop_ev = Arc::clone(&stop_event);
            if let Ok(jh) = thread::Builder::new()
                .name("dualfusion-pipe-cli".into())
                .spawn(move || handle_pipe_client(pipe, c_host, c_stop, c_stop_ev))
            {
                client_threads.push(jh);
            }
        }
    }

    for jh in client_threads {
        let _ = jh.join();
    }
}

fn overlapped_read_chunk(
    pipe: HANDLE,
    ev: HANDLE,
    stop_ev: HANDLE,
    buf: &mut [u8],
    timeout_ms: u32,
) -> Result<usize, bool> {
    // Err(true) = clean timeout, Err(false) = broken/closed/stopped
    unsafe {
        let _ = ResetEvent(ev);
    }
    let mut ov = OVERLAPPED {
        hEvent: ev,
        ..Default::default()
    };
    let mut read = 0u32;
    let res = unsafe { ReadFile(pipe, Some(buf), Some(&mut read), Some(&mut ov)) };
    if res.is_ok() {
        return Ok(read as usize);
    }
    let err = unsafe { GetLastError() };
    if err != ERROR_IO_PENDING {
        return Err(false);
    }
    let handles = [stop_ev, ev];
    let wait = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
    if wait == WAIT_OBJECT_0 {
        unsafe {
            let _ = CancelIoEx(pipe, Some(&ov));
        }
        return Err(false);
    }
    if wait.0 == WAIT_OBJECT_0.0 + 1 {
        let mut transferred = 0u32;
        if unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, false) }.is_ok() {
            return Ok(transferred as usize);
        }
        return Err(false);
    }
    // Timeout
    unsafe {
        let _ = CancelIoEx(pipe, Some(&ov));
        let mut transferred = 0u32;
        let _ = GetOverlappedResult(pipe, &ov, &mut transferred, true);
    }
    Err(true)
}

fn overlapped_write_all(pipe: HANDLE, ev: HANDLE, stop_ev: HANDLE, data: &[u8]) -> bool {
    let mut off = 0usize;
    while off < data.len() {
        unsafe {
            let _ = ResetEvent(ev);
        }
        let mut ov = OVERLAPPED {
            hEvent: ev,
            ..Default::default()
        };
        let mut written = 0u32;
        let res = unsafe { WriteFile(pipe, Some(&data[off..]), Some(&mut written), Some(&mut ov)) };
        if res.is_ok() {
            off += written as usize;
            continue;
        }
        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            return false;
        }
        let handles = [stop_ev, ev];
        let wait = unsafe { WaitForMultipleObjects(&handles, false, 2_000) };
        if wait.0 != WAIT_OBJECT_0.0 + 1 {
            unsafe {
                let _ = CancelIoEx(pipe, Some(&ov));
            }
            return false;
        }
        let mut transferred = 0u32;
        if unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, false) }.is_err() {
            return false;
        }
        off += transferred as usize;
    }
    true
}

fn handle_pipe_client(
    pipe: SendHandle,
    host: Arc<EngineHost>,
    stop: Arc<AtomicBool>,
    stop_event: Arc<SendHandle>,
) {
    let Ok(rd_ev) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
        return;
    };
    let Ok(wr_ev) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
        unsafe {
            let _ = CloseHandle(rd_ev);
        }
        return;
    };
    let rd_ev = SendHandle(rd_ev);
    let wr_ev = SendHandle(wr_ev);

    let mut acc = Vec::<u8>::with_capacity(512);
    let mut chunk = [0u8; 512];

    while !stop.load(Ordering::Acquire) {
        match overlapped_read_chunk(pipe.0, rd_ev.0, stop_event.0, &mut chunk, 100) {
            Ok(0) => break,
            Ok(n) => {
                acc.extend_from_slice(&chunk[..n]);
                while let Some(pos) = acc.iter().position(|&b| b == b'\n') {
                    let line_bytes: Vec<u8> = acc.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&line_bytes).trim().to_string();
                    if line.is_empty() {
                        continue;
                    }
                    if line == "PING" {
                        if !overlapped_write_all(pipe.0, wr_ev.0, stop_event.0, b"PONG\n") {
                            break;
                        }
                    } else if line == "GET_SNAPSHOT" {
                        let mut snap = host.snapshot();
                        snap.engine_mode = EngineRunMode::DaemonPipe;
                        snap.pipe_connected = true;
                        let mut msg = encode_snapshot_ipc(&snap);
                        msg.push('\n');
                        if !overlapped_write_all(pipe.0, wr_ev.0, stop_event.0, msg.as_bytes()) {
                            break;
                        }
                    } else if line == "SUBSCRIBE" {
                        run_pipe_subscription(pipe.0, wr_ev.0, stop_event.0, &host, &stop);
                        unsafe {
                            let _ = FlushFileBuffers(pipe.0);
                            let _ = DisconnectNamedPipe(pipe.0);
                        }
                        return;
                    } else if let Some(cmd) = ServiceCommand::decode_ipc_line(&line) {
                        host.send(cmd);
                        if !overlapped_write_all(pipe.0, wr_ev.0, stop_event.0, b"OK\n") {
                            break;
                        }
                    } else if !overlapped_write_all(pipe.0, wr_ev.0, stop_event.0, b"ERR UNKNOWN\n")
                    {
                        break;
                    }
                }
            }
            Err(true) => continue,
            Err(false) => break,
        }
    }

    unsafe {
        let _ = FlushFileBuffers(pipe.0);
        let _ = DisconnectNamedPipe(pipe.0);
    }
}

fn run_pipe_subscription(
    pipe: HANDLE,
    wr_ev: HANDLE,
    stop_ev: HANDLE,
    host: &Arc<EngineHost>,
    stop: &Arc<AtomicBool>,
) {
    let mut last_gen = u64::MAX;
    let mut last_push = Instant::now() - Duration::from_secs(1);

    while !stop.load(Ordering::Acquire) {
        let cur_gen = host.snapshot_generation();
        if cur_gen != last_gen || last_push.elapsed() >= Duration::from_millis(350) {
            let mut snap = host.snapshot();
            snap.engine_mode = EngineRunMode::DaemonPipe;
            snap.pipe_connected = true;
            let mut msg = encode_snapshot_ipc(&snap);
            msg.push('\n');
            if !overlapped_write_all(pipe, wr_ev, stop_ev, msg.as_bytes()) {
                break;
            }
            last_gen = cur_gen;
            last_push = Instant::now();
        }
        let w = unsafe { WaitForSingleObject(stop_ev, 35) };
        if w == WAIT_OBJECT_0 {
            break;
        }
    }
}

/// Checks whether a DualFusion Named Pipe engine daemon is currently online.
pub fn is_pipe_engine_online(pipe_name: &str, timeout_ms: u32) -> bool {
    let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
    if unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), timeout_ms).as_bool() } {
        return true;
    }
    // Probe direct open + PING when pipe instance is immediately available
    PipeEngineClient::connect(pipe_name, timeout_ms)
        .and_then(|mut c| c.ping())
        .is_ok()
}

/// Synchronous Win32 Named Pipe client for bidirectional commands & snapshot queries.
pub struct PipeEngineClient {
    handle: SendHandle,
    rx_buf: Vec<u8>,
}

impl PipeEngineClient {
    pub fn connect(pipe_name: &str, timeout_ms: u32) -> Result<Self, String> {
        let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);

        loop {
            match unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    (GENERIC_READ | GENERIC_WRITE).0,
                    Default::default(),
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            } {
                Ok(h) if h != INVALID_HANDLE_VALUE => {
                    return Ok(Self {
                        handle: SendHandle(h),
                        rx_buf: Vec::with_capacity(1024),
                    });
                }
                _ => {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_PIPE_BUSY && Instant::now() < deadline {
                        let rem = deadline
                            .saturating_duration_since(Instant::now())
                            .as_millis()
                            .min(200) as u32;
                        let _ = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), rem.max(10)) };
                        continue;
                    }
                    return Err(format!(
                        "Connect Named Pipe {pipe_name} failed (Win32 error {})",
                        err.0
                    ));
                }
            }
        }
    }

    fn write_line(&mut self, line: &str) -> Result<(), String> {
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\n');
        let mut off = 0usize;
        while off < bytes.len() {
            let mut written = 0u32;
            unsafe { WriteFile(self.handle.0, Some(&bytes[off..]), Some(&mut written), None) }
                .map_err(|e| format!("Named Pipe WriteFile failed: {e}"))?;
            off += written as usize;
        }
        Ok(())
    }

    fn read_line(&mut self) -> Result<String, String> {
        let mut tmp = [0u8; 1024];
        loop {
            if let Some(pos) = self.rx_buf.iter().position(|&b| b == b'\n') {
                let raw: Vec<u8> = self.rx_buf.drain(..=pos).collect();
                return Ok(String::from_utf8_lossy(&raw).trim().to_string());
            }
            let mut read = 0u32;
            let res = unsafe { ReadFile(self.handle.0, Some(&mut tmp), Some(&mut read), None) };
            if res.is_err() || read == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_BROKEN_PIPE || read == 0 {
                    return Err("Named Pipe disconnected".into());
                }
                return Err(format!("Named Pipe ReadFile failed (Win32 error {})", err.0));
            }
            self.rx_buf.extend_from_slice(&tmp[..read as usize]);
        }
    }

    pub fn ping(&mut self) -> Result<(), String> {
        self.write_line("PING")?;
        let resp = self.read_line()?;
        if resp == "PONG" {
            Ok(())
        } else {
            Err(format!("Unexpected PING reply: {resp}"))
        }
    }

    pub fn send_command(&mut self, cmd: &ServiceCommand) -> Result<(), String> {
        self.write_line(&cmd.encode_ipc_line())?;
        let resp = self.read_line()?;
        if resp == "OK" {
            Ok(())
        } else {
            Err(format!("Command rejected: {resp}"))
        }
    }

    pub fn query_snapshot(&mut self) -> Result<EngineSnapshot, String> {
        self.write_line("GET_SNAPSHOT")?;
        let resp = self.read_line()?;
        decode_snapshot_ipc(&resp).ok_or_else(|| format!("Malformed SNAP response: {resp}"))
    }

    /// Transitions this pipe client into real-time `SUBSCRIBE` snapshot push mode.
    pub fn into_subscription(mut self) -> Result<PipeSnapshotSubscription, String> {
        self.write_line("SUBSCRIBE")?;
        Ok(PipeSnapshotSubscription { client: self })
    }
}

/// Real-time push receiver consuming `EngineSnapshot` updates streamed by `NamedPipeServer`.
pub struct PipeSnapshotSubscription {
    client: PipeEngineClient,
}

impl PipeSnapshotSubscription {
    pub fn next_snapshot(&mut self) -> Result<EngineSnapshot, String> {
        let line = self.client.read_line()?;
        decode_snapshot_ipc(&line).ok_or_else(|| format!("Malformed pushed SNAP: {line}"))
    }
}

/// UI-facing proxy that connects to a remote Named Pipe daemon (auto-reconnecting in background)
/// with the exact same non-blocking `send()` / `snapshot()` contract as `EngineHost`.
pub struct RemoteEngineProxy {
    pipe_name: String,
    latest: Arc<Mutex<EngineSnapshot>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl RemoteEngineProxy {
    pub fn start(pipe_name: &str) -> Self {
        let mut init = EngineSnapshot::default();
        init.engine_mode = EngineRunMode::DaemonPipe;
        init.status_banner = "正在连接后台无 UAC 守护引擎管道…".into();
        let latest = Arc::new(Mutex::new(init));
        let stop = Arc::new(AtomicBool::new(false));
        let t_name = pipe_name.to_string();
        let t_latest = Arc::clone(&latest);
        let t_stop = Arc::clone(&stop);

        let worker = thread::Builder::new()
            .name("dualfusion-pipe-sub".into())
            .spawn(move || remote_sub_loop(t_name, t_latest, t_stop))
            .ok();

        Self {
            pipe_name: pipe_name.to_string(),
            latest,
            stop,
            worker,
        }
    }

    pub fn send(&self, cmd: ServiceCommand) {
        if let Ok(mut c) = PipeEngineClient::connect(&self.pipe_name, 250) {
            let _ = c.send_command(&cmd);
        }
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        self.latest.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Drop for RemoteEngineProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Thread exits cleanly when pipe closes or next heartbeat expires
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn remote_sub_loop(pipe_name: String, latest: Arc<Mutex<EngineSnapshot>>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        match PipeEngineClient::connect(&pipe_name, 300) {
            Ok(mut client) => {
                // Poll at 120 ms cadence so drop/stop exits promptly without blocking on sync ReadFile
                while !stop.load(Ordering::Acquire) {
                    match client.query_snapshot() {
                        Ok(mut snap) => {
                            snap.engine_mode = EngineRunMode::DaemonPipe;
                            snap.pipe_connected = true;
                            if let Ok(mut g) = latest.lock() {
                                *g = snap;
                            }
                        }
                        Err(_) => break,
                    }
                    thread::sleep(Duration::from_millis(120));
                }
            }
            Err(_) => {
                if let Ok(mut g) = latest.lock() {
                    g.engine_mode = EngineRunMode::DaemonPipe;
                    g.pipe_connected = false;
                    g.status_banner =
                        "未检测到后台守护引擎（等待 \\\\.\\pipe\\DualFusionNative.Engine 上线…）"
                            .into();
                }
                thread::sleep(Duration::from_millis(350));
            }
        }
    }
}

/// Unified controller facade allowing Direct2D UI & system tray to transparently drive
/// either an in-process `EngineHost` or a remote UAC-free Named Pipe daemon.
pub enum EngineController {
    InProcess(Arc<EngineHost>),
    RemotePipe(RemoteEngineProxy),
}

impl EngineController {
    /// Auto-discovers an online Named Pipe daemon first (UAC-free mode);
    /// seamlessly falls back to an in-process `EngineHost` if no daemon is running.
    pub fn auto_connect_or_start(initial_config: AppConfig, ui_only: bool) -> Self {
        if ui_only || is_pipe_engine_online(SERVICE_PIPE_NAME, 120) {
            Self::RemotePipe(RemoteEngineProxy::start(SERVICE_PIPE_NAME))
        } else {
            Self::InProcess(Arc::new(EngineHost::start(initial_config)))
        }
    }

    pub fn send(&self, cmd: ServiceCommand) {
        match self {
            Self::InProcess(h) => h.send(cmd),
            Self::RemotePipe(r) => r.send(cmd),
        }
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        match self {
            Self::InProcess(h) => h.snapshot(),
            Self::RemotePipe(r) => r.snapshot(),
        }
    }

    pub fn is_remote_daemon(&self) -> bool {
        matches!(self, Self::RemotePipe(_))
    }
}

// ==================== HEADLESS DAEMON & WINDOWS SERVICE ENTRYPOINTS ====================

/// Runs the engine + Named Pipe IPC server in headless daemon mode (zero GUI / zero GPU RAM).
/// Stops cleanly when `external_stop` becomes `true`.
pub fn run_headless_engine_daemon(
    initial_config: AppConfig,
    pipe_name: &str,
    extra_user_sid: Option<&str>,
    external_stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let host = Arc::new(EngineHost::start(initial_config));
    let _pipe_srv = NamedPipeServer::start(pipe_name, Arc::clone(&host), extra_user_sid)?;
    while !external_stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

static SVC_STATUS_HANDLE: Mutex<usize> = Mutex::new(0);
static SVC_STOP_FLAG: AtomicBool = AtomicBool::new(false);
static SVC_PIPE_USER_SID: Mutex<Option<String>> = Mutex::new(None);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsServiceState {
    NotInstalled,
    Stopped,
    StartPending,
    Running,
    StopPending,
    Unknown,
}

impl WindowsServiceState {
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::NotInstalled => "未安装",
            Self::Stopped => "已安装(已停止)",
            Self::StartPending => "启动中…",
            Self::Running => "运行中(免 UAC)",
            Self::StopPending => "停止中…",
            Self::Unknown => "状态未知",
        }
    }
}

/// Pure deterministic builder for the SCM `lpBinaryPathName` command line:
/// `"<exe_path>" --service --pipe-user-sid <SID>` (sanitizing SID to `S-1-[0-9-]+`).
pub fn build_service_binary_path(exe_path: &Path, user_sid: Option<&str>) -> String {
    let exe_str = exe_path.to_string_lossy().replace('"', "");
    if let Some(sid) = user_sid.map(str::trim).filter(|s| is_valid_windows_sid(s)) {
        format!("\"{exe_str}\" --service --pipe-user-sid {sid}")
    } else {
        format!("\"{exe_str}\" --service")
    }
}

pub fn is_valid_windows_sid(sid: &str) -> bool {
    sid.starts_with("S-1-")
        && sid.len() >= 6
        && sid.len() <= 128
        && sid
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'-' || b == b'S')
}

/// Checks whether the current process token is running with administrator elevation (UAC elevated).
pub fn is_process_elevated() -> bool {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let mut elev = TOKEN_ELEVATION::default();
    let mut ret_len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok()
    };
    unsafe {
        let _ = CloseHandle(token);
    }
    ok && elev.TokenIsElevated != 0
}

/// Re-launches the current executable once with UAC `"runas"` elevation to perform a privileged
/// SCM service command, waiting up to 15 seconds for its exit code.
pub fn run_self_elevated_action(cli_args: &str) -> Result<u32, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = exe
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let params: Vec<u16> = cli_args.encode_utf16().chain(std::iter::once(0)).collect();

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    if unsafe { ShellExecuteExW(&mut sei) }.is_err() {
        let err = unsafe { GetLastError() };
        if err == ERROR_CANCELLED {
            return Err("用户已取消 UAC 管理员提权".into());
        }
        return Err(format!("ShellExecuteExW(runas) 失败 (Win32 错误 {})", err.0));
    }
    let mut exit_code = 0u32;
    if !sei.hProcess.is_invalid() {
        let _ = unsafe { WaitForSingleObject(sei.hProcess, 15_000) };
        let _ = unsafe { GetExitCodeProcess(sei.hProcess, &mut exit_code) };
        unsafe {
            let _ = CloseHandle(sei.hProcess);
        }
    }
    Ok(exit_code)
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Read-only query of `DualFusionNativeSvc` registration & running state via Win32 SCM.
pub fn query_windows_service_state() -> WindowsServiceState {
    let Ok(scm) = (unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) })
    else {
        return WindowsServiceState::Unknown;
    };
    let name_w = to_wide_null(WINDOWS_SERVICE_NAME);
    let state = match unsafe { OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS) } {
        Ok(svc) => {
            let mut st = SERVICE_STATUS::default();
            let s = if unsafe { QueryServiceStatus(svc, &mut st) }.is_ok() {
                if st.dwCurrentState == SERVICE_RUNNING {
                    WindowsServiceState::Running
                } else if st.dwCurrentState == SERVICE_STOPPED {
                    WindowsServiceState::Stopped
                } else if st.dwCurrentState == SERVICE_START_PENDING {
                    WindowsServiceState::StartPending
                } else if st.dwCurrentState == SERVICE_STOP_PENDING {
                    WindowsServiceState::StopPending
                } else {
                    WindowsServiceState::Unknown
                }
            } else {
                WindowsServiceState::Unknown
            };
            unsafe {
                let _ = CloseServiceHandle(svc);
            }
            s
        }
        Err(_) => {
            if unsafe { GetLastError() } == ERROR_SERVICE_DOES_NOT_EXIST {
                WindowsServiceState::NotInstalled
            } else {
                WindowsServiceState::Unknown
            }
        }
    };
    unsafe {
        let _ = CloseServiceHandle(scm);
    }
    state
}

fn map_scm_error(op: &str) -> String {
    let err = unsafe { GetLastError() };
    if err == ERROR_ACCESS_DENIED {
        format!("{op} 失败：需要管理员权限 (ERROR_ACCESS_DENIED)")
    } else if err == ERROR_SERVICE_DOES_NOT_EXIST {
        format!("{op} 失败：服务 {WINDOWS_SERVICE_NAME} 尚未安装")
    } else {
        format!("{op} 失败 (Win32 错误 {})", err.0)
    }
}

/// Registers (or updates) `DualFusionNativeSvc` as a `SERVICE_AUTO_START` `LocalSystem` service
/// with `--service --pipe-user-sid <SID>` so standard-privilege UI processes connect with zero UAC.
pub fn install_windows_service(exe_path: &Path, user_sid: Option<&str>) -> Result<String, String> {
    let scm = unsafe {
        OpenSCManagerW(
            PCWSTR::null(),
            PCWSTR::null(),
            SC_MANAGER_CREATE_SERVICE | SC_MANAGER_CONNECT,
        )
    }
    .map_err(|_| map_scm_error("打开服务管理器 (OpenSCManagerW)"))?;

    let name_w = to_wide_null(WINDOWS_SERVICE_NAME);
    let display_w = to_wide_null(WINDOWS_SERVICE_DISPLAY_NAME);
    let bin_cmd = build_service_binary_path(exe_path, user_sid);
    let bin_w = to_wide_null(&bin_cmd);
    let mut desc_w = to_wide_null(WINDOWS_SERVICE_DESCRIPTION);

    let created = unsafe {
        CreateServiceW(
            scm,
            PCWSTR(name_w.as_ptr()),
            PCWSTR(display_w.as_ptr()),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(bin_w.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    };

    let (svc, updated) = match created {
        Ok(h) => (h, false),
        Err(_) if unsafe { GetLastError() } == ERROR_SERVICE_EXISTS => {
            let existing = unsafe {
                OpenServiceW(
                    scm,
                    PCWSTR(name_w.as_ptr()),
                    SERVICE_CHANGE_CONFIG | SERVICE_QUERY_STATUS,
                )
            }
            .map_err(|_| {
                unsafe {
                    let _ = CloseServiceHandle(scm);
                }
                map_scm_error("打开已存在服务 (OpenServiceW)")
            })?;
            let cfg_ok = unsafe {
                ChangeServiceConfigW(
                    existing,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(bin_w.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR(display_w.as_ptr()),
                )
            };
            if cfg_ok.is_err() {
                let msg = map_scm_error("更新服务配置 (ChangeServiceConfigW)");
                unsafe {
                    let _ = CloseServiceHandle(existing);
                    let _ = CloseServiceHandle(scm);
                }
                return Err(msg);
            }
            (existing, true)
        }
        Err(_) => {
            let msg = map_scm_error("创建服务 (CreateServiceW)");
            unsafe {
                let _ = CloseServiceHandle(scm);
            }
            return Err(msg);
        }
    };

    let desc = SERVICE_DESCRIPTIONW {
        lpDescription: PWSTR(desc_w.as_mut_ptr()),
    };
    unsafe {
        let _ = ChangeServiceConfig2W(
            svc,
            SERVICE_CONFIG_DESCRIPTION,
            Some(&desc as *const _ as *const _),
        );
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }

    if updated {
        Ok(format!(
            "已更新免 UAC 服务 {WINDOWS_SERVICE_NAME} 配置（自动启动，已授权当前用户管道访问）"
        ))
    } else {
        Ok(format!(
            "已安装免 UAC 服务 {WINDOWS_SERVICE_NAME}（LocalSystem 自动启动，已授权当前用户管道访问）"
        ))
    }
}

/// Starts `DualFusionNativeSvc` and waits up to 5 seconds until it reaches `SERVICE_RUNNING`.
pub fn start_windows_service() -> Result<String, String> {
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        .map_err(|_| map_scm_error("打开服务管理器"))?;
    let name_w = to_wide_null(WINDOWS_SERVICE_NAME);
    let svc = match unsafe {
        OpenServiceW(
            scm,
            PCWSTR(name_w.as_ptr()),
            SERVICE_START | SERVICE_QUERY_STATUS,
        )
    } {
        Ok(h) => h,
        Err(_) => {
            let msg = map_scm_error("打开服务");
            unsafe {
                let _ = CloseServiceHandle(scm);
            }
            return Err(msg);
        }
    };

    let start_res = unsafe { StartServiceW(svc, None) };
    if start_res.is_err() && unsafe { GetLastError() } != ERROR_SERVICE_ALREADY_RUNNING {
        let msg = map_scm_error("启动服务 (StartServiceW)");
        unsafe {
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
        }
        return Err(msg);
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut running = false;
    while Instant::now() < deadline {
        let mut st = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(svc, &mut st) }.is_ok()
            && st.dwCurrentState == SERVICE_RUNNING
        {
            running = true;
            break;
        }
        thread::sleep(Duration::from_millis(120));
    }

    unsafe {
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }

    if running {
        Ok(format!("后台服务 {WINDOWS_SERVICE_NAME} 已启动运行（Named Pipe 在线）"))
    } else {
        Ok(format!("已下发启动指令，服务 {WINDOWS_SERVICE_NAME} 正在启动中…"))
    }
}

/// Gracefully stops `DualFusionNativeSvc` via `SERVICE_CONTROL_STOP` and waits up to 5 seconds.
pub fn stop_windows_service() -> Result<String, String> {
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        .map_err(|_| map_scm_error("打开服务管理器"))?;
    let name_w = to_wide_null(WINDOWS_SERVICE_NAME);
    let svc = match unsafe {
        OpenServiceW(
            scm,
            PCWSTR(name_w.as_ptr()),
            SERVICE_STOP | SERVICE_QUERY_STATUS,
        )
    } {
        Ok(h) => h,
        Err(_) => {
            let msg = map_scm_error("打开服务");
            unsafe {
                let _ = CloseServiceHandle(scm);
            }
            return Err(msg);
        }
    };

    let mut st = SERVICE_STATUS::default();
    let ctrl_res = unsafe { ControlService(svc, SERVICE_CONTROL_STOP, &mut st) };
    if ctrl_res.is_err() && unsafe { GetLastError() } != ERROR_SERVICE_NOT_ACTIVE {
        let msg = map_scm_error("停止服务 (ControlService)");
        unsafe {
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
        }
        return Err(msg);
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if unsafe { QueryServiceStatus(svc, &mut st) }.is_ok()
            && st.dwCurrentState == SERVICE_STOPPED
        {
            break;
        }
        thread::sleep(Duration::from_millis(120));
    }

    unsafe {
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }
    Ok(format!("后台服务 {WINDOWS_SERVICE_NAME} 已停止"))
}

/// Smoothly stops (if running) and deletes `DualFusionNativeSvc` from Windows SCM.
pub fn uninstall_windows_service() -> Result<String, String> {
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        .map_err(|_| map_scm_error("打开服务管理器"))?;
    let name_w = to_wide_null(WINDOWS_SERVICE_NAME);
    let svc = match unsafe {
        OpenServiceW(
            scm,
            PCWSTR(name_w.as_ptr()),
            SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_DELETE_ACCESS,
        )
    } {
        Ok(h) => h,
        Err(_) => {
            let msg = map_scm_error("打开服务");
            unsafe {
                let _ = CloseServiceHandle(scm);
            }
            return Err(msg);
        }
    };

    let mut st = SERVICE_STATUS::default();
    if unsafe { QueryServiceStatus(svc, &mut st) }.is_ok() && st.dwCurrentState != SERVICE_STOPPED {
        let _ = unsafe { ControlService(svc, SERVICE_CONTROL_STOP, &mut st) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if unsafe { QueryServiceStatus(svc, &mut st) }.is_ok()
                && st.dwCurrentState == SERVICE_STOPPED
            {
                break;
            }
            thread::sleep(Duration::from_millis(120));
        }
    }

    let del_res = unsafe { DeleteService(svc) };
    let err_msg = if del_res.is_err() {
        Some(map_scm_error("卸载服务 (DeleteService)"))
    } else {
        None
    };

    unsafe {
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }

    match err_msg {
        None => Ok(format!("已停止并卸载后台服务 {WINDOWS_SERVICE_NAME}")),
        Some(e) => Err(e),
    }
}

fn report_scm_status(state: u32, controls: u32, win32_exit: u32, wait_hint_ms: u32) {
    let raw = SVC_STATUS_HANDLE.lock().map(|g| *g).unwrap_or(0);
    if raw == 0 {
        return;
    }
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE(state),
        dwControlsAccepted: controls,
        dwWin32ExitCode: win32_exit,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint_ms,
    };
    unsafe {
        let _ = SetServiceStatus(SERVICE_STATUS_HANDLE(raw as *mut _), &st);
    }
}

unsafe extern "system" fn scm_ctrl_handler(control: u32) {
    if control == SERVICE_CONTROL_STOP || control == SERVICE_CONTROL_SHUTDOWN {
        report_scm_status(SERVICE_STOP_PENDING.0, 0, 0, 3_000);
        SVC_STOP_FLAG.store(true, Ordering::Release);
    }
}

unsafe extern "system" fn scm_service_main(_argc: u32, _argv: *mut PWSTR) {
    let name_w = to_wide_null(WINDOWS_SERVICE_NAME);
    if let Ok(handle) = RegisterServiceCtrlHandlerW(PCWSTR(name_w.as_ptr()), Some(scm_ctrl_handler))
    {
        if let Ok(mut g) = SVC_STATUS_HANDLE.lock() {
            *g = handle.0 as usize;
        }
    }
    SVC_STOP_FLAG.store(false, Ordering::Release);
    report_scm_status(SERVICE_START_PENDING.0, 0, 0, 3_000);

    let extra_sid = SVC_PIPE_USER_SID.lock().ok().and_then(|g| g.clone());
    let cfg = AppConfig::load_default();
    let host = Arc::new(EngineHost::start(cfg));
    let pipe = NamedPipeServer::start(SERVICE_PIPE_NAME, Arc::clone(&host), extra_sid.as_deref());

    if pipe.is_ok() {
        report_scm_status(
            SERVICE_RUNNING.0,
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
            0,
            0,
        );
        while !SVC_STOP_FLAG.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(100));
        }
    }
    drop(pipe);
    drop(host);
    report_scm_status(SERVICE_STOPPED.0, 0, 0, 0);
}

/// Dispatches execution as a native Windows Service (`DualFusionNativeSvc`) under SCM,
/// forwarding `--pipe-user-sid <SID>` into the Named Pipe SDDL DACL.
pub fn run_as_windows_service(pipe_user_sid: Option<&str>) -> Result<(), String> {
    if let Ok(mut g) = SVC_PIPE_USER_SID.lock() {
        *g = pipe_user_sid
            .map(str::trim)
            .filter(|s| is_valid_windows_sid(s))
            .map(str::to_string);
    }
    let mut name_w = to_wide_null(WINDOWS_SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name_w.as_mut_ptr()),
            lpServiceProc: Some(scm_service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
        .map_err(|e| format!("StartServiceCtrlDispatcherW failed: {e}"))
}

// ==================== ENGINE HOST CORE LOOP ====================

struct HostInner {
    snapshot: Mutex<EngineSnapshot>,
    snapshot_gen: AtomicU64,
    commands: Mutex<Vec<ServiceCommand>>,
    cmd_cv: Condvar,
    persist_config: bool,
    stop: AtomicBool,
}

/// Decoupled native engine host managing hardware discovery, Bluetooth pacer,
/// USB/IP composite DualSense server, HidHide, and onboarding FSM.
pub struct EngineHost {
    inner: Arc<HostInner>,
    worker: Option<JoinHandle<()>>,
}

impl EngineHost {
    pub fn start(initial_config: AppConfig) -> Self {
        Self::start_with_options(initial_config, true)
    }

    /// Starts an isolated engine host that never persists to `%APPDATA%\DualFusionNative\config.ini`
    /// (ideal for unit tests and `--self-check` / `--smoke-gui-ms` runs).
    pub fn start_ephemeral(initial_config: AppConfig) -> Self {
        Self::start_with_options(initial_config, false)
    }

    fn start_with_options(initial_config: AppConfig, persist_config: bool) -> Self {
        if persist_config {
            let _ = recover_journal(None);
        }

        let initial_snap = EngineSnapshot {
            config: initial_config,
            ..Default::default()
        };
        let inner = Arc::new(HostInner {
            snapshot: Mutex::new(initial_snap),
            snapshot_gen: AtomicU64::new(1),
            commands: Mutex::new(vec![ServiceCommand::RefreshEnvironment]),
            cmd_cv: Condvar::new(),
            persist_config,
            stop: AtomicBool::new(false),
        });

        let thread_inner = Arc::clone(&inner);
        let worker = thread::Builder::new()
            .name("dualfusion-engine-host".into())
            .spawn(move || engine_worker_loop(thread_inner))
            .ok();

        Self { inner, worker }
    }

    pub fn send(&self, cmd: ServiceCommand) {
        if let Ok(mut q) = self.inner.commands.lock() {
            q.push(cmd);
            self.inner.cmd_cv.notify_one();
        }
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        self.inner
            .snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn snapshot_generation(&self) -> u64 {
        self.inner.snapshot_gen.load(Ordering::Acquire)
    }
}

impl Drop for EngineHost {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Release);
        self.inner.cmd_cv.notify_all();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn pacer_cfg_from(cfg: &AppConfig, hidhide_active: bool) -> PacerConfig {
    PacerConfig {
        rumble_pct: cfg.rumble_pct,
        speaker_vol: cfg.speaker_vol_pct as i32,
        audio_route: cfg.bt_audio_route,
        mic_muted: cfg.mic_muted,
        allow_bt_mic: cfg.allow_bt_mic,
        hidhide_active,
        use_report_39: cfg.use_report_39,
    }
}

fn engine_worker_loop(inner: Arc<HostInner>) {
    let mut cfg = inner
        .snapshot
        .lock()
        .map(|s| s.config.clone())
        .unwrap_or_default();
    let mut onboarding = BtOnboardingFsm::new();
    let mut takeover = HidHideTakeover::new();
    let mut audio_guard = AudioGuard::new();
    let mut pacer: Option<BluetoothPacer> = None;
    let mut usbip_srv: Option<UsbipCompositeServer> = None;
    let mut vhci_lease: Option<UsbipVhciLease> = None;
    let mut vhci_attempted = false;
    let mut vhci_status_msg = String::new();
    let mut active_dev: Option<ProbedController> = None;
    let mut hid_reader: Option<PhysicalHidReader> = None;
    let mut last_batt: Option<u8> = None;
    let mut last_charging = false;
    let mut last_polling_hz: u16 = 0;
    let mut last_hid_frames: u64 = 0;
    let mut bt_env = probe_bluetooth_environment();
    let mut drivers = inspect_driver_stack();
    let mut audio_snap = audio_guard.inspect_readonly();
    let mut last_env_probe = Instant::now();
    let mut last_audio_guard_check = Instant::now();
    let mut last_hid_probe = Instant::now() - Duration::from_secs(2);
    let mut status_banner = "等待 DualSense 手柄接入…".to_string();
    let mut hidhide_warning = String::new();

    while !inner.stop.load(Ordering::Acquire) {
        let mut config_dirty = false;
        let mut force_env_refresh = false;
        let mut reader_targets_dirty = false;

        // 1. Drain UI / Named Pipe IPC commands
        let pending_cmds: Vec<ServiceCommand> = inner
            .commands
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();

        let had_cmds = !pending_cmds.is_empty();
        for cmd in pending_cmds {
            match cmd {
                ServiceCommand::SetOutputMode(m) => {
                    cfg.output_mode = m;
                    config_dirty = true;
                }
                ServiceCommand::SetBtFullFeatures(b) => {
                    cfg.bt_full_features = b;
                    config_dirty = true;
                }
                ServiceCommand::SetHidHideEnabled(b) => {
                    cfg.hidhide_enabled = b;
                    if !b {
                        takeover.release();
                        hidhide_warning.clear();
                    }
                    config_dirty = true;
                }
                ServiceCommand::SetAudioRoute(r) => {
                    cfg.bt_audio_route = r;
                    config_dirty = true;
                }
                ServiceCommand::SetRumblePct(v) => {
                    cfg.rumble_pct = v.min(100);
                    config_dirty = true;
                }
                ServiceCommand::SetSpeakerVolPct(v) => {
                    cfg.speaker_vol_pct = v.min(100);
                    config_dirty = true;
                }
                ServiceCommand::SetAllowBtMic(b) => {
                    cfg.allow_bt_mic = b;
                    config_dirty = true;
                }
                ServiceCommand::SetMicMuted(b) => {
                    cfg.mic_muted = b;
                    config_dirty = true;
                }
                ServiceCommand::SetUseReport39(b) => {
                    cfg.use_report_39 = b;
                    config_dirty = true;
                }
                ServiceCommand::TriggerHapticsTest => {
                    if let Some(ref p) = pacer {
                        p.inject_haptics_test(750);
                        status_banner = "正在发送 0x32 高清声学触觉测试波形…".into();
                    } else {
                        status_banner = "需通过蓝牙连接 DualSense 并启用满血模式后触发测试".into();
                    }
                }
                ServiceCommand::TriggerSpeakerTest => {
                    if let Some(ref p) = pacer {
                        p.inject_speaker_test(750);
                        status_banner = if cfg.use_report_39 {
                            "正在发送 0x39 双帧 Opus 扬声器测试音…".into()
                        } else {
                            "正在发送 0x36 单帧 Opus 扬声器测试音…".into()
                        };
                    } else {
                        status_banner = "需通过蓝牙连接 DualSense 并启用满血模式后触发测试".into();
                    }
                }
                ServiceCommand::TriggerAdaptiveTest => {
                    if let Some(ref p) = pacer {
                        p.inject_trigger_test(2000);
                        status_banner = "正在发送 L2/R2 自适应扳机满阻力测试…".into();
                    } else {
                        status_banner = "需通过蓝牙连接 DualSense 并启用满血模式后触发测试".into();
                    }
                }
                ServiceCommand::AudioGuardPromoteQuad => {
                    audio_snap = audio_guard.trigger_quad_promotion_now();
                    if !audio_snap.last_action.is_empty() {
                        status_banner = audio_snap.last_action.clone();
                    }
                }
                ServiceCommand::AudioGuardRestoreDefaults => {
                    audio_snap = audio_guard.trigger_restore_defaults_now();
                    if !audio_snap.last_action.is_empty() {
                        status_banner = audio_snap.last_action.clone();
                    }
                }
                ServiceCommand::RefreshEnvironment => {
                    force_env_refresh = true;
                    vhci_attempted = false;
                }
            }
        }

        if config_dirty {
            if inner.persist_config {
                let _ = cfg.save_default();
            }
            if let Some(ref p) = pacer {
                p.update_config(&pacer_cfg_from(&cfg, takeover.is_active()));
            }
        }

        // 2. Periodically refresh Bluetooth adapter/devices, Windows driver stack & read-only AudioGuard status
        if force_env_refresh || last_env_probe.elapsed() >= Duration::from_secs(2) {
            bt_env = probe_bluetooth_environment();
            drivers = inspect_driver_stack();
            if vhci_lease.is_none() {
                audio_snap = audio_guard.inspect_readonly();
            }
            last_env_probe = Instant::now();
        }

        // 3. Periodically probe physical DualSense HID devices (or react immediately to HID reader I/O disconnect)
        let reader_errored = hid_reader.as_ref().is_some_and(|r| r.telemetry().io_error);
        if force_env_refresh || reader_errored || last_hid_probe.elapsed() >= Duration::from_millis(850)
        {
            let found = enumerate_physical_controllers().into_iter().next();
            let path_changed = reader_errored
                || match (&active_dev, &found) {
                    (Some(a), Some(b)) => !a.device_path.eq_ignore_ascii_case(&b.device_path),
                    (None, Some(_)) | (Some(_), None) => true,
                    (None, None) => false,
                };
            if path_changed {
                hid_reader = None;
                vhci_lease = None;
                usbip_srv = None;
                vhci_attempted = false;
                vhci_status_msg.clear();
                pacer = None;
                takeover.release();
                last_batt = None;
                last_charging = false;
                last_polling_hz = 0;
                last_hid_frames = 0;
                active_dev = found;
                if let Some(ref dev) = active_dev {
                    if let Ok(stream) = HidControllerStream::open(dev, true) {
                        if let Ok(reader) = PhysicalHidReader::start(Box::new(stream), None, None) {
                            hid_reader = Some(reader);
                            reader_targets_dirty = true;
                        }
                    }
                    status_banner = format!(
                        "已连接 {} ({})",
                        dev.model.display_name(),
                        if dev.transport == Transport::Bluetooth {
                            "蓝牙"
                        } else {
                            "USB 有线"
                        }
                    );
                } else {
                    status_banner = "等待 DualSense 手柄接入…".into();
                }
            }
            last_hid_probe = Instant::now();
        }

        // 4. Manage HidHide, Bluetooth Pacer, Local Loopback USB/IP Server & AudioGuard Anti-Hijack
        let hid_bt_connected = active_dev
            .as_ref()
            .is_some_and(|d| d.transport == Transport::Bluetooth);
        let bt_full_active = hid_bt_connected
            && cfg.bt_full_features
            && cfg.output_mode.supports_bt_composite();

        let transition = onboarding.evaluate(
            &bt_env,
            hid_bt_connected,
            bt_full_active,
            drivers.bt_full_ready(),
        );
        if transition.auto_engage_full_mode && cfg.auto_engage_bt_full {
            cfg.bt_full_features = true;
            if !cfg.output_mode.supports_bt_composite() {
                cfg.output_mode = OutputMode::Ds5;
            }
            if inner.persist_config {
                let _ = cfg.save_default();
            }
            status_banner = "检测到 DualSense 蓝牙连接，已自动衔接满血模式！".into();
        }

        if let Some(ref dev) = active_dev {
            if cfg.hidhide_enabled && cfg.output_mode.is_virtual() && !takeover.is_active() {
                match takeover.acquire(&dev.device_path) {
                    Ok(()) => {
                        hidhide_warning = if takeover.steam_allowlisted() {
                            "注意：Steam 在 HidHide 白名单中，可能导致双输入".into()
                        } else {
                            String::new()
                        };
                    }
                    Err(e) => {
                        hidhide_warning = e;
                    }
                }
            } else if (!cfg.hidhide_enabled || !cfg.output_mode.is_virtual()) && takeover.is_active()
            {
                takeover.release();
                hidhide_warning.clear();
            }

            let want_pacer = dev.transport == Transport::Bluetooth
                && cfg.bt_full_features
                && cfg.output_mode.supports_bt_composite();
            if want_pacer && pacer.is_none() {
                if let Ok(out_stream) = HidControllerStream::open(dev, true) {
                    let enc = Box::new(DynamicOpusEncoder::new(160_000, 5));
                    let dec = Box::new(DynamicOpusDecoder::new());
                    if let Ok(p) = BluetoothPacer::start(
                        Box::new(out_stream),
                        enc,
                        dec,
                        None,
                        pacer_cfg_from(&cfg, takeover.is_active()),
                    ) {
                        let handle = p.control_handle();
                        pacer = Some(p);
                        if usbip_srv.is_none() {
                            let target_model = match cfg.output_mode {
                                OutputMode::Dse => ControllerModel::DualSenseEdge,
                                _ => dev.model,
                            };
                            if let Ok(srv) =
                                UsbipCompositeServer::start(target_model, 0, Some(handle))
                            {
                                usbip_srv = Some(srv);
                                vhci_attempted = false;
                            }
                        }
                        reader_targets_dirty = true;
                    }
                }
            } else if !want_pacer && (pacer.is_some() || usbip_srv.is_some()) {
                vhci_lease = None;
                usbip_srv = None;
                vhci_attempted = false;
                vhci_status_msg.clear();
                pacer = None;
                reader_targets_dirty = true;
            }

            // Snapshot user's non-DualSense default audio endpoints BEFORE attaching usbip-win2 VHCI
            if let Some(ref srv) = usbip_srv {
                if vhci_lease.is_none() && !vhci_attempted {
                    vhci_attempted = true;
                    audio_guard.arm_before_vhci_attach();
                    match UsbipVhciLease::attach(
                        srv.port(),
                        srv.bus_id(),
                        srv.identity().serial,
                        true,
                    ) {
                        Ok(lease) => {
                            vhci_status_msg = format!(
                                "usbip-win2 VHCI 已挂载 (端口 {}, 127.0.0.1:{})",
                                lease.vhci_port(),
                                srv.port()
                            );
                            vhci_lease = Some(lease);
                            last_audio_guard_check = Instant::now() - Duration::from_secs(2);
                        }
                        Err(e) => {
                            vhci_status_msg = e.friendly_message_zh();
                        }
                    }
                }
            }
        }

        // Hot-swap downstream USB/IP & Pacer handles into the dedicated high-priority HID reader thread
        if reader_targets_dirty {
            if let Some(ref reader) = hid_reader {
                reader.set_targets(
                    usbip_srv.as_ref().map(UsbipCompositeServer::input_handle),
                    pacer.as_ref().map(BluetoothPacer::control_handle),
                );
            }
        }

        // 5. Enforce AudioGuard (Anti-Hijack + 4ch Quad 0x33 auto-promotion) while virtual VHCI is mounted
        if vhci_lease.is_some() {
            let cadence = if audio_guard.is_watch_window_active() {
                Duration::from_millis(450)
            } else {
                Duration::from_secs(2)
            };
            if last_audio_guard_check.elapsed() >= cadence {
                audio_snap = audio_guard.enforce_post_attach();
                last_audio_guard_check = Instant::now();
            }
        }

        // 6. Lock-free atomic read of high-priority physical HID reader telemetry (250–1000 Hz zero polling lag!)
        let mut telemetry_changed = false;
        if let Some(ref reader) = hid_reader {
            let tel = reader.telemetry();
            if tel.polling_hz != last_polling_hz
                || tel.battery_pct != last_batt
                || tel.charging != last_charging
            {
                telemetry_changed = true;
            }
            last_polling_hz = tel.polling_hz;
            last_hid_frames = tel.frames_total;
            if tel.battery_pct.is_some() {
                last_batt = tel.battery_pct;
                last_charging = tel.charging;
            }
        }

        // 7. Publish snapshot to UI / Tray / Named Pipe subscribers
        let mut usbip_stats = usbip_srv
            .as_ref()
            .map(UsbipCompositeServer::stats)
            .unwrap_or_default();
        usbip_stats.vhci_attached_port = vhci_lease.as_ref().map(UsbipVhciLease::vhci_port);
        usbip_stats.vhci_status_msg = vhci_status_msg.clone();

        if let Ok(mut snap) = inner.snapshot.lock() {
            snap.config = cfg.clone();
            snap.connected = active_dev.is_some();
            snap.model = active_dev.as_ref().map(|d| d.model);
            snap.transport = active_dev.as_ref().map(|d| d.transport);
            snap.polling_hz = last_polling_hz;
            snap.hid_frames_total = last_hid_frames;
            snap.battery_pct = last_batt;
            snap.charging = last_charging;
            snap.device_path = active_dev
                .as_ref()
                .map(|d| d.device_path.clone())
                .unwrap_or_default();
            snap.hidhide_active = takeover.is_active();
            snap.hidhide_warning = hidhide_warning.clone();
            snap.bt_env = bt_env.clone();
            snap.onboarding_step = transition.step;
            snap.drivers = drivers.clone();
            snap.pacer = pacer.as_ref().map(BluetoothPacer::snapshot).unwrap_or_default();
            snap.usbip = usbip_stats;
            snap.audio_guard = audio_snap.clone();
            snap.status_banner = status_banner.clone();
        }
        if had_cmds || config_dirty || force_env_refresh || telemetry_changed {
            inner.snapshot_gen.fetch_add(1, Ordering::Release);
        }

        if let Ok(guard) = inner.commands.lock() {
            if guard.is_empty() && !inner.stop.load(Ordering::Acquire) {
                let _ = inner.cmd_cv.wait_timeout(guard, Duration::from_millis(60));
            }
        }
    }

    drop(hid_reader);
    drop(vhci_lease);
    drop(usbip_srv);
    drop(pacer);
    takeover.release();
}
