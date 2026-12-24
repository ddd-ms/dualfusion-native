//! Native Win32 CoreAudio COM escort module (`MMDeviceEnumerator` + `IPolicyConfig` vtable):
//! 1. Anti-Hijack: snapshots non-DualSense system default Render/Capture endpoints (Console /
//!    Multimedia / Communications) before `usbip-win2` attaches a virtual DualSense audio card,
//!    and silently restores them if Windows switches default playback/mic to DualSense.
//! 2. Quadraphonic `0x33` & 100% volume readiness: identifies virtual DualSense playback endpoints
//!    (`VID_054C` & `PID_0CE6`/`0DF2` + virtual bus check), promotes 2ch Stereo -> 48 kHz 4ch
//!    Quadraphonic (`dwChannelMask = 0x33`) via `IPolicyConfig::SetDeviceFormat`, and ensures
//!    unmuted 100% volume via `IAudioEndpointVolume` so game 3/4ch HD haptics work immediately.
//!
//! All pure format/matching/decision functions are completely deterministic and side-effect free.

use std::ffi::{c_void, OsString};
use std::os::windows::ffi::OsStringExt;
use std::time::{Duration, Instant};

use windows::core::{GUID, HRESULT, Interface, IUnknown, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Parent, CM_Locate_DevNodeW, CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, EDataFlow, ERole, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

use crate::dsp::{is_quadraphonic_format, SAMPLE_RATE_HZ};
use crate::hid::is_virtual_bus_id;
use crate::protocol::ControllerModel;

pub const WAVE_FORMAT_PCM: u16 = 0x0001;
pub const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
pub const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

pub const SPEAKER_MASK_STEREO: u32 = 0x0000_0003; // FL | FR
pub const SPEAKER_MASK_QUAD: u32 = 0x0000_0033;   // FL | FR | BL | BR

/// `{00000001-0000-0010-8000-00aa00389b71}` (`KSDATAFORMAT_SUBTYPE_PCM`) in Windows GUID byte order.
pub const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// `{00000003-0000-0010-8000-00aa00389b71}` (`KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`) in Windows GUID byte order.
pub const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// Undocumented Windows `CPolicyConfigClient` CLSID (`{870af99c-171d-4f9e-af0d-e63df40c2bc9}`).
const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870a_f99c_171d_4f9e_af0d_e63d_f40c_2bc9);
/// Undocumented Windows `IPolicyConfig` IID (`{f8679f50-850a-41cf-9c72-430f290290c8}`).
const IID_POLICY_CONFIG: GUID = GUID::from_u128(0xf867_9f50_850a_41cf_9c72_430f_2902_90c8);

/// `PKEY_Device_FriendlyName` (`{A45C254E-DF1C-4EFD-8020-67D146A850E0}`, pid 14).
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xA45C_254E_DF1C_4EFD_8020_67D146A8_50E0),
    pid: 14,
};

// ==================== PURE 40-BYTE WAVEFORMATEXTENSIBLE CODEC ====================

/// Exact 18-byte Win32 `WAVEFORMATEX` header layout.
#[repr(C, packed(1))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaveFormatEx {
    pub w_format_tag: u16,
    pub n_channels: u16,
    pub n_samples_per_sec: u32,
    pub n_avg_bytes_per_sec: u32,
    pub n_block_align: u16,
    pub w_bits_per_sample: u16,
    pub cb_size: u16,
}

const _: () = assert!(std::mem::size_of::<WaveFormatEx>() == 18);

/// Exact 40-byte Win32 `WAVEFORMATEXTENSIBLE` layout for `IPolicyConfig::SetDeviceFormat`.
#[repr(C, packed(1))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaveFormatExtensible {
    pub format: WaveFormatEx,
    pub w_valid_bits_per_sample: u16,
    pub dw_channel_mask: u32,
    pub sub_format: [u8; 16],
}

const _: () = assert!(std::mem::size_of::<WaveFormatExtensible>() == 40);

impl WaveFormatExtensible {
    /// Builds a 48 kHz 4-channel Quadraphonic (`0x33`) 16-bit integer PCM `WAVEFORMATEXTENSIBLE`
    /// for DualSense UAC1 shared-mode device format (`pEndpointFormat`).
    pub const fn quad_48khz_16bit_pcm() -> Self {
        let channels = 4u16;
        let bits = 16u16;
        let block_align = channels * (bits / 8); // 8
        let avg_bytes = SAMPLE_RATE_HZ * (block_align as u32); // 384_000
        Self {
            format: WaveFormatEx {
                w_format_tag: WAVE_FORMAT_EXTENSIBLE,
                n_channels: channels,
                n_samples_per_sec: SAMPLE_RATE_HZ,
                n_avg_bytes_per_sec: avg_bytes,
                n_block_align: block_align,
                w_bits_per_sample: bits,
                cb_size: 22,
            },
            w_valid_bits_per_sample: bits,
            dw_channel_mask: SPEAKER_MASK_QUAD,
            sub_format: KSDATAFORMAT_SUBTYPE_PCM,
        }
    }

    /// Builds a 48 kHz 4-channel Quadraphonic (`0x33`) 32-bit IEEE float `WAVEFORMATEXTENSIBLE`
    /// for Windows audio engine mix format (`pMixFormat`).
    pub const fn quad_48khz_32bit_float() -> Self {
        let channels = 4u16;
        let bits = 32u16;
        let block_align = channels * (bits / 8); // 16
        let avg_bytes = SAMPLE_RATE_HZ * (block_align as u32); // 768_000
        Self {
            format: WaveFormatEx {
                w_format_tag: WAVE_FORMAT_EXTENSIBLE,
                n_channels: channels,
                n_samples_per_sec: SAMPLE_RATE_HZ,
                n_avg_bytes_per_sec: avg_bytes,
                n_block_align: block_align,
                w_bits_per_sample: bits,
                cb_size: 22,
            },
            w_valid_bits_per_sample: bits,
            dw_channel_mask: SPEAKER_MASK_QUAD,
            sub_format: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        }
    }

    /// Serializes this 40-byte `WAVEFORMATEXTENSIBLE` into an exact little-endian byte array.
    pub fn to_bytes(&self) -> [u8; 40] {
        let mut out = [0u8; 40];
        let tag = self.format.w_format_tag;
        let ch = self.format.n_channels;
        let rate = self.format.n_samples_per_sec;
        let avg = self.format.n_avg_bytes_per_sec;
        let align = self.format.n_block_align;
        let bits = self.format.w_bits_per_sample;
        let cb = self.format.cb_size;
        let valid = self.w_valid_bits_per_sample;
        let mask = self.dw_channel_mask;

        out[0..2].copy_from_slice(&tag.to_le_bytes());
        out[2..4].copy_from_slice(&ch.to_le_bytes());
        out[4..8].copy_from_slice(&rate.to_le_bytes());
        out[8..12].copy_from_slice(&avg.to_le_bytes());
        out[12..14].copy_from_slice(&align.to_le_bytes());
        out[14..16].copy_from_slice(&bits.to_le_bytes());
        out[16..18].copy_from_slice(&cb.to_le_bytes());
        out[18..20].copy_from_slice(&valid.to_le_bytes());
        out[20..24].copy_from_slice(&mask.to_le_bytes());
        out[24..40].copy_from_slice(&self.sub_format);
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedWaveFormat {
    pub format_tag: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub cb_size: u16,
    pub valid_bits: u16,
    pub channel_mask: u32,
    pub sub_format: [u8; 16],
}

impl ParsedWaveFormat {
    pub const fn is_quad_48k_ready(&self) -> bool {
        self.sample_rate == SAMPLE_RATE_HZ && is_quadraphonic_format(self.channels, self.channel_mask)
    }

    pub const fn channel_state(&self) -> AudioChannelState {
        if is_quadraphonic_format(self.channels, self.channel_mask) {
            AudioChannelState::Quad4ChReady
        } else if self.channels > 0 {
            AudioChannelState::Stereo2Ch
        } else {
            AudioChannelState::NotMounted
        }
    }
}

/// Safely parses a raw Win32 `WAVEFORMATEX` (18+ bytes) or `WAVEFORMATEXTENSIBLE` (40+ bytes) buffer.
pub fn parse_wave_format(raw: &[u8]) -> Option<ParsedWaveFormat> {
    if raw.len() < 18 {
        return None;
    }
    let format_tag = u16::from_le_bytes([raw[0], raw[1]]);
    let channels = u16::from_le_bytes([raw[2], raw[3]]);
    let sample_rate = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let bits_per_sample = u16::from_le_bytes([raw[14], raw[15]]);
    let cb_size = u16::from_le_bytes([raw[16], raw[17]]);

    let mut valid_bits = bits_per_sample;
    let mut channel_mask = if channels == 2 {
        SPEAKER_MASK_STEREO
    } else if channels == 4 {
        SPEAKER_MASK_QUAD
    } else {
        0
    };
    let mut sub_format = [0u8; 16];

    if format_tag == WAVE_FORMAT_EXTENSIBLE && cb_size >= 22 && raw.len() >= 40 {
        valid_bits = u16::from_le_bytes([raw[18], raw[19]]);
        channel_mask = u32::from_le_bytes([raw[20], raw[21], raw[22], raw[23]]);
        sub_format.copy_from_slice(&raw[24..40]);
    }

    Some(ParsedWaveFormat {
        format_tag,
        channels,
        sample_rate,
        bits_per_sample,
        cb_size,
        valid_bits,
        channel_mask,
        sub_format,
    })
}

// ==================== PURE HARDWARE MATCHING & ANTI-HIJACK LOGIC ====================

/// Matches Sony DualSense (`VID_054C&PID_0CE6`) or DualSense Edge (`VID_054C&PID_0DF2`) hardware IDs.
pub fn match_dualsense_vid_pid(text: &str) -> Option<ControllerModel> {
    let up = text.to_ascii_uppercase();
    if !up.contains("VID_054C") {
        return None;
    }
    if up.contains("PID_0DF2") {
        Some(ControllerModel::DualSenseEdge)
    } else if up.contains("PID_0CE6") {
        Some(ControllerModel::DualSense)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointMatch {
    pub is_dualsense: bool,
    pub model: Option<ControllerModel>,
    pub is_virtual_bus: bool,
}

/// Classifies an audio endpoint using its PnP ancestor chain (`VID_054C&PID_0CE6/0DF2` + virtual bus)
/// and friendly name fallback.
pub fn classify_audio_endpoint(friendly_name: &str, pnp_ancestors: &[String]) -> EndpointMatch {
    let mut model = None;
    let mut is_virtual_bus = false;
    for anc in pnp_ancestors {
        if model.is_none() {
            model = match_dualsense_vid_pid(anc);
        }
        if is_virtual_bus_id(anc) {
            is_virtual_bus = true;
        }
    }
    if let Some(m) = model {
        return EndpointMatch {
            is_dualsense: true,
            model: Some(m),
            is_virtual_bus,
        };
    }

    let lower = friendly_name.to_ascii_lowercase();
    let name_hit = lower.contains("dualsense")
        || (lower.contains("wireless controller")
            && (lower.contains("speaker")
                || lower.contains("扬声器")
                || lower.contains("headset")
                || lower.contains("耳机")
                || lower.contains("microphone")
                || lower.contains("麦克风")));
    if name_hit {
        let inferred = if lower.contains("edge") {
            Some(ControllerModel::DualSenseEdge)
        } else {
            Some(ControllerModel::DualSense)
        };
        EndpointMatch {
            is_dualsense: true,
            model: inferred,
            is_virtual_bus,
        }
    } else {
        EndpointMatch {
            is_dualsense: false,
            model: None,
            is_virtual_bus,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum AudioRole {
    Console = 0,
    Multimedia = 1,
    Communications = 2,
}

impl AudioRole {
    pub const ALL: [Self; 3] = [Self::Console, Self::Multimedia, Self::Communications];

    fn to_win32(self) -> ERole {
        match self {
            Self::Console => eConsole,
            Self::Multimedia => eMultimedia,
            Self::Communications => eCommunications,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleEndpoints {
    pub console: String,
    pub multimedia: String,
    pub communications: String,
}

impl RoleEndpoints {
    pub fn get(&self, role: AudioRole) -> &str {
        match role {
            AudioRole::Console => &self.console,
            AudioRole::Multimedia => &self.multimedia,
            AudioRole::Communications => &self.communications,
        }
    }

    pub fn set(&mut self, role: AudioRole, id: String) {
        match role {
            AudioRole::Console => self.console = id,
            AudioRole::Multimedia => self.multimedia = id,
            AudioRole::Communications => self.communications = id,
        }
    }

    pub fn has_any(&self) -> bool {
        !self.console.is_empty() || !self.multimedia.is_empty() || !self.communications.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultAudioSnapshot {
    pub render: RoleEndpoints,
    pub capture: RoleEndpoints,
}

impl DefaultAudioSnapshot {
    pub fn has_any(&self) -> bool {
        self.render.has_any() || self.capture.has_any()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HijackRestorePlan {
    pub render_restores: Vec<(AudioRole, String)>,
    pub capture_restores: Vec<(AudioRole, String)>,
}

impl HijackRestorePlan {
    pub fn is_empty(&self) -> bool {
        self.render_restores.is_empty() && self.capture_restores.is_empty()
    }

    pub fn total(&self) -> usize {
        self.render_restores.len() + self.capture_restores.len()
    }
}

/// Pure Anti-Hijack decision function: for each role (Console / Multimedia / Communications),
/// if a non-DualSense default endpoint was saved prior to VHCI attach and Windows switched
/// the current default endpoint to a DualSense endpoint, schedules an exact silent restore.
pub fn plan_anti_hijack_restores<F>(
    saved: &DefaultAudioSnapshot,
    current: &DefaultAudioSnapshot,
    is_dualsense_endpoint_id: F,
) -> HijackRestorePlan
where
    F: Fn(&str) -> bool,
{
    let mut plan = HijackRestorePlan::default();
    for role in AudioRole::ALL {
        let s_r = saved.render.get(role);
        let c_r = current.render.get(role);
        if !s_r.is_empty()
            && !is_dualsense_endpoint_id(s_r)
            && !c_r.is_empty()
            && !c_r.eq_ignore_ascii_case(s_r)
            && is_dualsense_endpoint_id(c_r)
        {
            plan.render_restores.push((role, s_r.to_string()));
        }

        let s_c = saved.capture.get(role);
        let c_c = current.capture.get(role);
        if !s_c.is_empty()
            && !is_dualsense_endpoint_id(s_c)
            && !c_c.is_empty()
            && !c_c.eq_ignore_ascii_case(s_c)
            && is_dualsense_endpoint_id(c_c)
        {
            plan.capture_restores.push((role, s_c.to_string()));
        }
    }
    plan
}

// ==================== STATUS SNAPSHOT FOR UI & IPC ====================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum AudioChannelState {
    #[default]
    NotMounted = 0,
    Stereo2Ch = 1,
    Quad4ChReady = 2,
}

impl AudioChannelState {
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Stereo2Ch,
            2 => Self::Quad4ChReady,
            _ => Self::NotMounted,
        }
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::NotMounted => "未挂载",
            Self::Stereo2Ch => "2ch",
            Self::Quad4ChReady => "4ch Quad 就绪",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AudioGuardSnapshot {
    pub channel_state: AudioChannelState,
    pub endpoint_name: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub channel_mask: u32,
    pub volume_pct: u8,
    pub is_virtual_bus: bool,
    pub default_render_name: String,
    pub default_capture_name: String,
    pub anti_hijack_armed: bool,
    pub restore_count: u32,
    pub quad_promotions: u32,
    pub policy_config_available: bool,
    pub last_action: String,
}

// ==================== NATIVE WIN32 COM + IPolicyConfig VTABLE ====================

struct ComApartmentGuard {
    should_uninit: bool,
}

impl ComApartmentGuard {
    fn enter() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_OK (0) or S_FALSE (1) require matching CoUninitialize; RPC_E_CHANGED_MODE means STA already active.
        Self {
            should_uninit: hr.0 == 0 || hr.0 == 1,
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

#[repr(C)]
struct IPolicyConfigVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_mix_format: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut *mut u8) -> HRESULT,
    get_device_format:
        unsafe extern "system" fn(*mut c_void, PCWSTR, i32, *mut *mut u8) -> HRESULT,
    reset_device_format: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
    set_device_format:
        unsafe extern "system" fn(*mut c_void, PCWSTR, *const u8, *const u8) -> HRESULT,
    get_processing_period:
        unsafe extern "system" fn(*mut c_void, PCWSTR, i32, *mut i64, *mut i64) -> HRESULT,
    set_processing_period: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut i64) -> HRESULT,
    get_share_mode: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut c_void) -> HRESULT,
    set_share_mode: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut c_void) -> HRESULT,
    get_property_value: unsafe extern "system" fn(
        *mut c_void,
        PCWSTR,
        i32,
        *const PROPERTYKEY,
        *mut c_void,
    ) -> HRESULT,
    set_property_value: unsafe extern "system" fn(
        *mut c_void,
        PCWSTR,
        i32,
        *const PROPERTYKEY,
        *mut c_void,
    ) -> HRESULT,
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, u32) -> HRESULT,
    set_endpoint_visibility: unsafe extern "system" fn(*mut c_void, PCWSTR, i32) -> HRESULT,
}

#[repr(C)]
struct IPolicyConfigRaw {
    vtbl: *const IPolicyConfigVtbl,
}

struct PolicyConfigClient {
    ptr: *mut IPolicyConfigRaw,
}

impl PolicyConfigClient {
    fn create() -> Result<Self, String> {
        let unk: IUnknown =
            unsafe { CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL) }
                .map_err(|e| format!("CoCreateInstance(CPolicyConfigClient) failed: {e}"))?;
        let mut raw: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { unk.query(&IID_POLICY_CONFIG, &mut raw) };
        if hr.is_err() || raw.is_null() {
            return Err(format!(
                "QueryInterface(IPolicyConfig) failed: 0x{:08X}",
                hr.0 as u32
            ));
        }
        Ok(Self {
            ptr: raw as *mut IPolicyConfigRaw,
        })
    }

    fn vtbl(&self) -> &IPolicyConfigVtbl {
        unsafe { &*(*self.ptr).vtbl }
    }

    /// Read-only query of an endpoint's shared-mode `WAVEFORMATEX`/`WAVEFORMATEXTENSIBLE`.
    fn get_device_format(&self, device_id: &str, default_fmt: bool) -> Result<ParsedWaveFormat, String> {
        let wide = to_wide_null(device_id);
        let mut fmt_ptr: *mut u8 = std::ptr::null_mut();
        let hr = unsafe {
            (self.vtbl().get_device_format)(
                self.ptr as *mut c_void,
                PCWSTR(wide.as_ptr()),
                i32::from(default_fmt),
                &mut fmt_ptr,
            )
        };
        if hr.is_err() || fmt_ptr.is_null() {
            return Err(format!(
                "IPolicyConfig::GetDeviceFormat failed: 0x{:08X}",
                hr.0 as u32
            ));
        }
        let parsed = unsafe {
            let hdr = std::slice::from_raw_parts(fmt_ptr, 18);
            let cb_size = u16::from_le_bytes([hdr[16], hdr[17]]) as usize;
            let total = (18 + cb_size).min(128);
            let full = std::slice::from_raw_parts(fmt_ptr, total);
            let res = parse_wave_format(full);
            CoTaskMemFree(Some(fmt_ptr as *const c_void));
            res
        };
        parsed.ok_or_else(|| "Failed to parse WAVEFORMATEX from GetDeviceFormat".into())
    }

    /// Promotes an audio playback endpoint to 48 kHz 4-channel Quadraphonic (`dwChannelMask = 0x33`).
    fn set_device_format_quad_48k(&self, device_id: &str) -> Result<(), String> {
        let wide = to_wide_null(device_id);
        let ep_bytes = WaveFormatExtensible::quad_48khz_16bit_pcm().to_bytes();
        let mix_bytes = WaveFormatExtensible::quad_48khz_32bit_float().to_bytes();
        let hr = unsafe {
            (self.vtbl().set_device_format)(
                self.ptr as *mut c_void,
                PCWSTR(wide.as_ptr()),
                ep_bytes.as_ptr(),
                mix_bytes.as_ptr(),
            )
        };
        if hr.is_ok() {
            Ok(())
        } else {
            Err(format!(
                "IPolicyConfig::SetDeviceFormat(Quad 0x33) failed: 0x{:08X}",
                hr.0 as u32
            ))
        }
    }

    /// Sets the Windows default audio endpoint for `role` (Console / Multimedia / Communications).
    fn set_default_endpoint(&self, device_id: &str, role: AudioRole) -> Result<(), String> {
        let wide = to_wide_null(device_id);
        let hr = unsafe {
            (self.vtbl().set_default_endpoint)(
                self.ptr as *mut c_void,
                PCWSTR(wide.as_ptr()),
                role as u32,
            )
        };
        if hr.is_ok() {
            Ok(())
        } else {
            Err(format!(
                "IPolicyConfig::SetDefaultEndpoint({role:?}) failed: 0x{:08X}",
                hr.0 as u32
            ))
        }
    }
}

impl Drop for PolicyConfigClient {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.vtbl().release)(self.ptr as *mut c_void);
            }
            self.ptr = std::ptr::null_mut();
        }
    }
}

// ==================== MMDeviceEnumerator HELPERS ====================

#[derive(Debug, Clone)]
struct ProbedEndpoint {
    id: String,
    friendly_name: String,
    matched: EndpointMatch,
    volume_pct: u8,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pwstr_to_string_and_free(pwstr: windows::core::PWSTR) -> String {
    if pwstr.is_null() {
        return String::new();
    }
    unsafe {
        let mut len = 0usize;
        while *pwstr.0.add(len) != 0 {
            len += 1;
        }
        let s = OsString::from_wide(std::slice::from_raw_parts(pwstr.0, len))
            .to_string_lossy()
            .into_owned();
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
        s
    }
}

fn get_device_id(dev: &IMMDevice) -> String {
    match unsafe { dev.GetId() } {
        Ok(pw) => pwstr_to_string_and_free(pw),
        Err(_) => String::new(),
    }
}

fn get_device_friendly_name(dev: &IMMDevice) -> String {
    let Ok(store) = (unsafe { dev.OpenPropertyStore(STGM_READ) }) else {
        return String::new();
    };
    let Ok(mut pv) = (unsafe { store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) }) else {
        return String::new();
    };
    let name = pv.to_string();
    let _ = unsafe { PropVariantClear(&mut pv) };
    name
}

fn get_device_volume_pct(dev: &IMMDevice) -> u8 {
    let Ok(vol) = (unsafe { dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) }) else {
        return 0;
    };
    let scalar = unsafe { vol.GetMasterVolumeLevelScalar() }.unwrap_or(0.0);
    ((scalar.clamp(0.0, 1.0) * 100.0).round() as u8).min(100)
}

fn set_device_volume_100_unmuted(dev: &IMMDevice) -> Result<(), String> {
    let vol: IAudioEndpointVolume = unsafe { dev.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("Activate(IAudioEndpointVolume) failed: {e}"))?;
    unsafe {
        let _ = vol.SetMute(false, std::ptr::null());
        vol.SetMasterVolumeLevelScalar(1.0, std::ptr::null())
            .map_err(|e| format!("SetMasterVolumeLevelScalar(100%) failed: {e}"))?;
    }
    Ok(())
}

/// Walks the Windows PnP devnode parent chain for an MMDevice endpoint ID (`SWD\MMDEVAPI\<id>`).
fn collect_endpoint_pnp_ancestors(endpoint_id: &str) -> Vec<String> {
    let mut ancestors = Vec::new();
    if endpoint_id.is_empty() {
        return ancestors;
    }
    let inst = format!("SWD\\MMDEVAPI\\{endpoint_id}");
    let wide = to_wide_null(&inst);
    let mut node = 0u32;
    if unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(wide.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) }
        != CR_SUCCESS
    {
        return ancestors;
    }
    let mut buf = [0u16; 512];
    for _ in 0..12 {
        let mut parent = 0u32;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS {
            break;
        }
        node = parent;
        if unsafe { CM_Get_Device_IDW(node, &mut buf, 0) } != CR_SUCCESS {
            break;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let id = OsString::from_wide(&buf[..end])
            .to_string_lossy()
            .into_owned();
        if !id.is_empty() {
            ancestors.push(id);
        }
    }
    ancestors
}

fn create_enumerator() -> Result<IMMDeviceEnumerator, String> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))
}

fn query_default_endpoints(
    enm: &IMMDeviceEnumerator,
) -> (DefaultAudioSnapshot, String, String) {
    let mut snap = DefaultAudioSnapshot::default();
    let mut render_name = String::new();
    let mut capture_name = String::new();

    for role in AudioRole::ALL {
        if let Ok(dev) = unsafe { enm.GetDefaultAudioEndpoint(eRender, role.to_win32()) } {
            let id = get_device_id(&dev);
            if role == AudioRole::Console {
                render_name = get_device_friendly_name(&dev);
            }
            snap.render.set(role, id);
        }
        if let Ok(dev) = unsafe { enm.GetDefaultAudioEndpoint(eCapture, role.to_win32()) } {
            let id = get_device_id(&dev);
            if role == AudioRole::Console {
                capture_name = get_device_friendly_name(&dev);
            }
            snap.capture.set(role, id);
        }
    }

    (snap, render_name, capture_name)
}

fn enumerate_active_endpoints(
    enm: &IMMDeviceEnumerator,
    flow: EDataFlow,
) -> Vec<(IMMDevice, ProbedEndpoint)> {
    let mut out = Vec::new();
    let Ok(coll) = (unsafe { enm.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }) else {
        return out;
    };
    let count = unsafe { coll.GetCount() }.unwrap_or(0);
    for i in 0..count {
        let Ok(dev) = (unsafe { coll.Item(i) }) else {
            continue;
        };
        let id = get_device_id(&dev);
        if id.is_empty() {
            continue;
        }
        let friendly_name = get_device_friendly_name(&dev);
        let ancestors = collect_endpoint_pnp_ancestors(&id);
        let matched = classify_audio_endpoint(&friendly_name, &ancestors);
        let volume_pct = if matched.is_dualsense && flow == eRender {
            get_device_volume_pct(&dev)
        } else {
            0
        };
        out.push((
            dev,
            ProbedEndpoint {
                id,
                friendly_name,
                matched,
                volume_pct,
            },
        ));
    }
    out
}

fn pick_best_dualsense_render<'a>(
    items: &'a [(IMMDevice, ProbedEndpoint)],
    require_virtual_bus: bool,
) -> Option<&'a (IMMDevice, ProbedEndpoint)> {
    // Prefer virtual usbip-win2 DualSense playback endpoints first
    if let Some(virt) = items
        .iter()
        .find(|(_, p)| p.matched.is_dualsense && p.matched.is_virtual_bus)
    {
        return Some(virt);
    }
    if require_virtual_bus {
        return None;
    }
    items.iter().find(|(_, p)| p.matched.is_dualsense)
}

// ==================== AUDIO GUARD COORDINATOR ====================

/// Stateful CoreAudio escort protecting default Windows playback/capture devices from DualSense
/// hijacking and auto-promoting virtual DualSense playback endpoints to 48 kHz 4ch Quad (`0x33`).
pub struct AudioGuard {
    saved_defaults: Option<DefaultAudioSnapshot>,
    watch_until: Option<Instant>,
    restore_count: u32,
    quad_promotions: u32,
    last_action: String,
}

impl Default for AudioGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioGuard {
    pub fn new() -> Self {
        Self {
            saved_defaults: None,
            watch_until: None,
            restore_count: 0,
            quad_promotions: 0,
            last_action: String::new(),
        }
    }

    pub fn is_watch_window_active(&self) -> bool {
        self.watch_until.is_some_and(|t| Instant::now() < t)
    }

    /// 100% read-only diagnostic inspection of Windows default audio endpoints, `IPolicyConfig`
    /// availability, and any mounted DualSense playback endpoint's channel mask & volume.
    /// Never modifies system audio state — safe for `--self-check` and automated tests.
    pub fn inspect_readonly(&self) -> AudioGuardSnapshot {
        let _com = ComApartmentGuard::enter();
        let mut snap = AudioGuardSnapshot {
            anti_hijack_armed: self.saved_defaults.is_some(),
            restore_count: self.restore_count,
            quad_promotions: self.quad_promotions,
            last_action: self.last_action.clone(),
            ..Default::default()
        };

        let policy = PolicyConfigClient::create().ok();
        snap.policy_config_available = policy.is_some();

        let Ok(enm) = create_enumerator() else {
            return snap;
        };

        let (def_snap, def_r_name, def_c_name) = query_default_endpoints(&enm);
        snap.default_render_name = def_r_name;
        snap.default_capture_name = def_c_name;
        if let Some(ref pc) = policy {
            let def_r_id = def_snap.render.get(AudioRole::Console);
            if !def_r_id.is_empty() {
                snap.policy_config_available = pc.get_device_format(def_r_id, false).is_ok();
            }
        }

        let renders = enumerate_active_endpoints(&enm, eRender);
        if let Some((_, ep)) = pick_best_dualsense_render(&renders, false) {
            snap.endpoint_name = ep.friendly_name.clone();
            snap.volume_pct = ep.volume_pct;
            snap.is_virtual_bus = ep.matched.is_virtual_bus;
            if let Some(ref pc) = policy {
                if let Ok(fmt) = pc.get_device_format(&ep.id, false) {
                    snap.channels = fmt.channels;
                    snap.sample_rate = fmt.sample_rate;
                    snap.channel_mask = fmt.channel_mask;
                    snap.channel_state = fmt.channel_state();
                } else {
                    snap.channel_state = AudioChannelState::Stereo2Ch;
                }
            } else {
                snap.channel_state = AudioChannelState::Stereo2Ch;
            }
        }
        snap
    }

    /// Captures the user's current non-DualSense default playback & recording endpoints right
    /// before `usbip-win2` mounts a virtual DualSense composite audio device, and arms a 12 s
    /// anti-hijack enforcement window.
    pub fn arm_before_vhci_attach(&mut self) {
        let _com = ComApartmentGuard::enter();
        let Ok(enm) = create_enumerator() else {
            return;
        };
        let (cur, def_r_name, _) = query_default_endpoints(&enm);
        let renders = enumerate_active_endpoints(&enm, eRender);
        let captures = enumerate_active_endpoints(&enm, eCapture);

        let is_ds_id = |id: &str| -> bool {
            renders
                .iter()
                .chain(captures.iter())
                .any(|(_, p)| p.id.eq_ignore_ascii_case(id) && p.matched.is_dualsense)
        };

        let mut filtered = DefaultAudioSnapshot::default();
        for role in AudioRole::ALL {
            let r = cur.render.get(role);
            if !r.is_empty() && !is_ds_id(r) {
                filtered.render.set(role, r.to_string());
            }
            let c = cur.capture.get(role);
            if !c.is_empty() && !is_ds_id(c) {
                filtered.capture.set(role, c.to_string());
            }
        }

        if filtered.has_any() {
            self.saved_defaults = Some(filtered);
            self.watch_until = Some(Instant::now() + Duration::from_secs(12));
            self.last_action = if def_r_name.is_empty() {
                "已快照原默认声卡，防劫持护航就绪".into()
            } else {
                format!("已锁定默认声卡「{def_r_name}」，防劫持窗口已开启")
            };
        }
    }

    /// Runs inside the post-attach window while virtual DualSense VHCI is mounted:
    /// 1. Silently restores any default playback/recording role hijacked by DualSense.
    /// 2. Automatically promotes a virtual DualSense playback endpoint from 2ch -> 48 kHz 4ch Quad (`0x33`)
    ///    and sets unmuted 100% volume for full HD haptic dynamic range.
    pub fn enforce_post_attach(&mut self) -> AudioGuardSnapshot {
        let _com = ComApartmentGuard::enter();
        let Ok(enm) = create_enumerator() else {
            return self.inspect_readonly();
        };
        let Ok(policy) = PolicyConfigClient::create() else {
            return self.inspect_readonly();
        };

        let renders = enumerate_active_endpoints(&enm, eRender);
        let captures = enumerate_active_endpoints(&enm, eCapture);

        // 1. Anti-Hijack restoration
        if let Some(ref saved) = self.saved_defaults {
            let (current, _, _) = query_default_endpoints(&enm);
            let is_ds_id = |id: &str| -> bool {
                renders
                    .iter()
                    .chain(captures.iter())
                    .any(|(_, p)| p.id.eq_ignore_ascii_case(id) && p.matched.is_dualsense)
            };
            let plan = plan_anti_hijack_restores(saved, &current, is_ds_id);
            if !plan.is_empty() {
                let mut restored = 0u32;
                for (role, id) in &plan.render_restores {
                    if policy.set_default_endpoint(id, *role).is_ok() {
                        restored += 1;
                    }
                }
                for (role, id) in &plan.capture_restores {
                    if policy.set_default_endpoint(id, *role).is_ok() {
                        restored += 1;
                    }
                }
                if restored > 0 {
                    self.restore_count = self.restore_count.saturating_add(restored);
                    self.last_action =
                        format!("已拦截默认声卡劫持并静默还原 {restored} 个系统音频角色");
                }
            }
        }

        // 2. Auto-promote virtual DualSense playback endpoint to 48 kHz 4ch Quad (0x33) + 100% volume
        if let Some((dev, ep)) = pick_best_dualsense_render(&renders, true) {
            let need_quad = policy
                .get_device_format(&ep.id, false)
                .map(|f| !f.is_quad_48k_ready())
                .unwrap_or(true);
            if need_quad {
                match policy.set_device_format_quad_48k(&ep.id) {
                    Ok(()) => {
                        let _ = set_device_volume_100_unmuted(dev);
                        self.quad_promotions = self.quad_promotions.saturating_add(1);
                        self.last_action = format!(
                            "已将虚拟声卡「{}」自动升为 48kHz 4ch Quad (0x33) & 100% 音量",
                            ep.friendly_name
                        );
                    }
                    Err(e) => {
                        self.last_action = format!("4ch Quad 升格失败：{e}");
                    }
                }
            } else if ep.volume_pct < 99 {
                let _ = set_device_volume_100_unmuted(dev);
            }
        }

        self.inspect_readonly()
    }

    /// Explicit user-triggered button: forces 48 kHz 4ch Quadraphonic (`0x33`) + 100% unmuted volume
    /// on the mounted virtual (or physical) DualSense playback endpoint.
    pub fn trigger_quad_promotion_now(&mut self) -> AudioGuardSnapshot {
        let _com = ComApartmentGuard::enter();
        let Ok(enm) = create_enumerator() else {
            self.last_action = "CoreAudio MMDeviceEnumerator 初始化失败".into();
            return self.inspect_readonly();
        };
        let Ok(policy) = PolicyConfigClient::create() else {
            self.last_action = "无法获取 IPolicyConfig COM 接口".into();
            return self.inspect_readonly();
        };
        let renders = enumerate_active_endpoints(&enm, eRender);
        let Some((dev, ep)) = pick_best_dualsense_render(&renders, false) else {
            self.last_action = "未检测到已挂载的 DualSense 播放端点".into();
            return self.inspect_readonly();
        };
        match policy.set_device_format_quad_48k(&ep.id) {
            Ok(()) => {
                let _ = set_device_volume_100_unmuted(dev);
                self.quad_promotions = self.quad_promotions.saturating_add(1);
                self.last_action = format!(
                    "已强制就绪「{}」48kHz 4ch Quad (0x33) + 100% 音量",
                    ep.friendly_name
                );
            }
            Err(e) => {
                self.last_action = format!("4ch Quad 触发失败：{e}");
            }
        }
        self.inspect_readonly()
    }

    /// Explicit user-triggered button: restores the saved non-DualSense default playback/capture
    /// endpoints (or captures current non-DualSense endpoints if no snapshot existed yet).
    pub fn trigger_restore_defaults_now(&mut self) -> AudioGuardSnapshot {
        if self.saved_defaults.is_none() {
            self.arm_before_vhci_attach();
            if self.saved_defaults.is_none() {
                self.last_action = "当前未发现可锁定的非 DualSense 默认声卡".into();
            }
            return self.inspect_readonly();
        }
        let _com = ComApartmentGuard::enter();
        let Ok(policy) = PolicyConfigClient::create() else {
            self.last_action = "无法获取 IPolicyConfig COM 接口".into();
            return self.inspect_readonly();
        };
        let saved = self.saved_defaults.clone().unwrap();
        let mut restored = 0u32;
        for role in AudioRole::ALL {
            let r = saved.render.get(role);
            if !r.is_empty() && policy.set_default_endpoint(r, role).is_ok() {
                restored += 1;
            }
            let c = saved.capture.get(role);
            if !c.is_empty() && policy.set_default_endpoint(c, role).is_ok() {
                restored += 1;
            }
        }
        if restored > 0 {
            self.restore_count = self.restore_count.saturating_add(restored);
            self.last_action = format!("已手动还原原默认声卡 ({restored} 个音频角色)");
        } else {
            self.last_action = "原默认声卡当前已处于生效状态".into();
        }
        self.inspect_readonly()
    }
}
