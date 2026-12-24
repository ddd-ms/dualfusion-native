//! Zero-hard-dependency `libopus` (`opus.dll`) C ABI interface for DualSense BT 0x36 (speaker/headset)
//! and 0xD4 (wireless microphone) Opus framing, plus deterministic mock codec for unit testing.

use std::ffi::{c_char, c_int, c_void, CStr, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetProcAddress, LoadLibraryW};

use crate::dsp::{OPUS_INPUT_FRAMES, SAMPLE_RATE_HZ};

const OPUS_APPLICATION_AUDIO: c_int = 2049;
const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
const OPUS_SET_VBR_REQUEST: c_int = 4006;
const OPUS_SET_COMPLEXITY_REQUEST: c_int = 4010;
const OPUS_SET_FORCE_MODE_REQUEST: c_int = 11002;
const OPUS_MODE_CELT_ONLY: c_int = 1002;

pub trait OpusFrameEncoder: Send {
    fn is_available(&self) -> bool;
    fn version(&self) -> &str;
    /// Encodes 480 stereo 48 kHz PCM frames (10 ms) into a 200-byte CBR CELT packet for BT Report 0x36.
    fn encode_48k_stereo_10ms(&mut self, pcm480_stereo: &[i16], out200: &mut [u8; 200]) -> usize;
}

pub trait OpusFrameDecoder: Send {
    fn is_available(&self) -> bool;
    /// Decodes a BT `0xD4` wireless mic Opus packet into 480 mono 48 kHz PCM samples (10 ms).
    fn decode_48k_mono_10ms(&mut self, opus_packet: &[u8], out480_mono: &mut [i16; OPUS_INPUT_FRAMES]) -> usize;
}

type FnEncoderCreate = unsafe extern "C" fn(c_int, c_int, c_int, *mut c_int) -> *mut c_void;
type FnEncoderDestroy = unsafe extern "C" fn(*mut c_void);
type FnEncoderCtl = unsafe extern "C" fn(*mut c_void, c_int, ...) -> c_int;
type FnEncode = unsafe extern "C" fn(*mut c_void, *const i16, c_int, *mut u8, c_int) -> c_int;
type FnDecoderCreate = unsafe extern "C" fn(c_int, c_int, *mut c_int) -> *mut c_void;
type FnDecoderDestroy = unsafe extern "C" fn(*mut c_void);
type FnDecode = unsafe extern "C" fn(*mut c_void, *const u8, c_int, *mut i16, c_int, c_int) -> c_int;
type FnGetVersion = unsafe extern "C" fn() -> *const c_char;

struct OpusSymbols {
    _module: usize,
    version: String,
    loaded_path: String,
    encoder_create: FnEncoderCreate,
    encoder_destroy: FnEncoderDestroy,
    encoder_ctl: FnEncoderCtl,
    encode: FnEncode,
    decoder_create: FnDecoderCreate,
    decoder_destroy: FnDecoderDestroy,
    decode: FnDecode,
}

static OPUS_LIB: OnceLock<Option<OpusSymbols>> = OnceLock::new();

pub const ENV_DUALFUSION_OPUS_DLL: &str = "DUALFUSION_OPUS_DLL";

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn load_sym<T: Copy>(h: HMODULE, name: &[u8]) -> Option<T> {
    let p = GetProcAddress(h, PCSTR(name.as_ptr()))?;
    Some(std::mem::transmute_copy(&p))
}

fn push_unique_path(paths: &mut Vec<PathBuf>, p: PathBuf) {
    let key = p.to_string_lossy().to_ascii_lowercase();
    if !key.is_empty() && !paths.iter().any(|e| e.to_string_lossy().eq_ignore_ascii_case(&key)) {
        paths.push(p);
    }
}

/// Builds the deterministic `opus.dll` search order:
/// 1. `DUALFUSION_OPUS_DLL` environment override (exact file or directory)
/// 2. Executable directory (`<exe_dir>\opus.dll`, `libopus-0.dll`)
/// 3. Current working directory (`<cwd>\opus.dll`, `libopus-0.dll`)
/// 4. `%LOCALAPPDATA%\Programs\DualFusion\opus.dll` (zero-config compatibility discovery, read-only)
/// 5. Standard DLL search fallback (`opus.dll`, `libopus-0.dll`)
pub fn build_candidate_opus_paths(
    env_override: Option<&str>,
    exe_dir: Option<&Path>,
    cwd: Option<&Path>,
    local_appdata: Option<&str>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        let looks_like_dll = p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("dll"));
        if looks_like_dll {
            push_unique_path(&mut paths, p);
        } else {
            push_unique_path(&mut paths, p.join("opus.dll"));
            push_unique_path(&mut paths, p.join("libopus-0.dll"));
            push_unique_path(&mut paths, p);
        }
    }
    if let Some(dir) = exe_dir {
        push_unique_path(&mut paths, dir.join("opus.dll"));
        push_unique_path(&mut paths, dir.join("libopus-0.dll"));
    }
    if let Some(dir) = cwd {
        push_unique_path(&mut paths, dir.join("opus.dll"));
        push_unique_path(&mut paths, dir.join("libopus-0.dll"));
    }
    if let Some(local) = local_appdata.map(str::trim).filter(|s| !s.is_empty()) {
        let df_dir = PathBuf::from(local).join("Programs").join("DualFusion");
        push_unique_path(&mut paths, df_dir.join("opus.dll"));
        push_unique_path(&mut paths, df_dir.join("libopus-0.dll"));
    }
    push_unique_path(&mut paths, PathBuf::from("opus.dll"));
    push_unique_path(&mut paths, PathBuf::from("libopus-0.dll"));
    paths
}

fn candidate_opus_paths() -> Vec<PathBuf> {
    let env_override = std::env::var(ENV_DUALFUSION_OPUS_DLL).ok();
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let cwd = std::env::current_dir().ok();
    let local_appdata = std::env::var("LOCALAPPDATA").ok();
    build_candidate_opus_paths(
        env_override.as_deref(),
        exe_dir.as_deref(),
        cwd.as_deref(),
        local_appdata.as_deref(),
    )
}

fn resolve_module_path(h: HMODULE, fallback: &Path) -> String {
    let mut buf = [0u16; 1024];
    let len = unsafe { GetModuleFileNameW(h, &mut buf) } as usize;
    if len > 0 && len < buf.len() {
        OsString::from_wide(&buf[..len])
            .to_string_lossy()
            .into_owned()
    } else {
        fallback.to_string_lossy().into_owned()
    }
}

fn get_opus_symbols() -> Option<&'static OpusSymbols> {
    OPUS_LIB
        .get_or_init(|| {
            for candidate in candidate_opus_paths() {
                let wide = to_wide_null(&candidate.to_string_lossy());
                let module = unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) }.ok();
                if let Some(h) = module {
                    unsafe {
                        let Some(encoder_create) = load_sym::<FnEncoderCreate>(h, b"opus_encoder_create\0") else {
                            continue;
                        };
                        let Some(encoder_destroy) = load_sym::<FnEncoderDestroy>(h, b"opus_encoder_destroy\0") else {
                            continue;
                        };
                        let Some(encoder_ctl) = load_sym::<FnEncoderCtl>(h, b"opus_encoder_ctl\0") else {
                            continue;
                        };
                        let Some(encode) = load_sym::<FnEncode>(h, b"opus_encode\0") else {
                            continue;
                        };
                        let Some(decoder_create) = load_sym::<FnDecoderCreate>(h, b"opus_decoder_create\0") else {
                            continue;
                        };
                        let Some(decoder_destroy) = load_sym::<FnDecoderDestroy>(h, b"opus_decoder_destroy\0") else {
                            continue;
                        };
                        let Some(decode) = load_sym::<FnDecode>(h, b"opus_decode\0") else {
                            continue;
                        };
                        let version = load_sym::<FnGetVersion>(h, b"opus_get_version_string\0")
                            .and_then(|f| {
                                let ptr = f();
                                if ptr.is_null() {
                                    None
                                } else {
                                    Some(CStr::from_ptr(ptr).to_string_lossy().into_owned())
                                }
                            })
                            .unwrap_or_else(|| "libopus".to_string());
                        let loaded_path = resolve_module_path(h, &candidate);

                        return Some(OpusSymbols {
                            _module: h.0 as usize,
                            version,
                            loaded_path,
                            encoder_create,
                            encoder_destroy,
                            encoder_ctl,
                            encode,
                            decoder_create,
                            decoder_destroy,
                            decode,
                        });
                    }
                }
            }
            None
        })
        .as_ref()
}

pub fn probe_libopus_version() -> Option<&'static str> {
    get_opus_symbols().map(|s| s.version.as_str())
}

/// Returns `(version_string, resolved_dll_path)` if `opus.dll` was dynamically loaded.
pub fn probe_libopus_info() -> Option<(&'static str, &'static str)> {
    get_opus_symbols().map(|s| (s.version.as_str(), s.loaded_path.as_str()))
}

/// Runtime dynamic `libopus` 48 kHz 160 kbps CBR CELT stereo encoder (`opus.dll`).
pub struct DynamicOpusEncoder {
    syms: Option<&'static OpusSymbols>,
    handle: *mut c_void,
}

// SAFETY: Each encoder instance owns an exclusive `OpusEncoder*` state.
unsafe impl Send for DynamicOpusEncoder {}

impl DynamicOpusEncoder {
    pub fn new(bitrate_bps: i32, complexity: i32) -> Self {
        let Some(syms) = get_opus_symbols() else {
            return Self {
                syms: None,
                handle: std::ptr::null_mut(),
            };
        };
        let mut err: c_int = 0;
        let handle = unsafe {
            (syms.encoder_create)(
                SAMPLE_RATE_HZ as c_int,
                2,
                OPUS_APPLICATION_AUDIO,
                &mut err,
            )
        };
        if handle.is_null() || err != 0 {
            if !handle.is_null() {
                unsafe { (syms.encoder_destroy)(handle) };
            }
            return Self {
                syms: Some(syms),
                handle: std::ptr::null_mut(),
            };
        }
        unsafe {
            // DualSense BT DSP expects strict 200-byte CBR 160 kbps 48 kHz stereo CELT 10 ms frames.
            (syms.encoder_ctl)(handle, OPUS_SET_BITRATE_REQUEST, bitrate_bps as c_int);
            (syms.encoder_ctl)(handle, OPUS_SET_VBR_REQUEST, 0 as c_int);
            (syms.encoder_ctl)(
                handle,
                OPUS_SET_COMPLEXITY_REQUEST,
                complexity.clamp(0, 10) as c_int,
            );
            (syms.encoder_ctl)(handle, OPUS_SET_FORCE_MODE_REQUEST, OPUS_MODE_CELT_ONLY);
        }
        Self {
            syms: Some(syms),
            handle,
        }
    }
}

impl OpusFrameEncoder for DynamicOpusEncoder {
    fn is_available(&self) -> bool {
        !self.handle.is_null()
    }

    fn version(&self) -> &str {
        self.syms.map(|s| s.version.as_str()).unwrap_or("unavailable (opus.dll not found)")
    }

    fn encode_48k_stereo_10ms(&mut self, pcm480_stereo: &[i16], out200: &mut [u8; 200]) -> usize {
        let Some(syms) = self.syms else { return 0 };
        if self.handle.is_null() || pcm480_stereo.len() < OPUS_INPUT_FRAMES * 2 {
            return 0;
        }
        let n = unsafe {
            (syms.encode)(
                self.handle,
                pcm480_stereo.as_ptr(),
                OPUS_INPUT_FRAMES as c_int,
                out200.as_mut_ptr(),
                200,
            )
        };
        if n <= 0 {
            return 0;
        }
        let len = (n as usize).min(200);
        if len < 200 {
            out200[len..].fill(0);
        }
        len
    }
}

impl Drop for DynamicOpusEncoder {
    fn drop(&mut self) {
        if let Some(syms) = self.syms {
            if !self.handle.is_null() {
                unsafe { (syms.encoder_destroy)(self.handle) };
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

/// Runtime dynamic `libopus` 48 kHz mono decoder for BT `0xD4` wireless mic packets.
pub struct DynamicOpusDecoder {
    syms: Option<&'static OpusSymbols>,
    handle: *mut c_void,
}

unsafe impl Send for DynamicOpusDecoder {}

impl DynamicOpusDecoder {
    pub fn new() -> Self {
        let Some(syms) = get_opus_symbols() else {
            return Self {
                syms: None,
                handle: std::ptr::null_mut(),
            };
        };
        let mut err: c_int = 0;
        let handle = unsafe { (syms.decoder_create)(SAMPLE_RATE_HZ as c_int, 1, &mut err) };
        if handle.is_null() || err != 0 {
            if !handle.is_null() {
                unsafe { (syms.decoder_destroy)(handle) };
            }
            return Self {
                syms: Some(syms),
                handle: std::ptr::null_mut(),
            };
        }
        Self {
            syms: Some(syms),
            handle,
        }
    }
}

impl Default for DynamicOpusDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl OpusFrameDecoder for DynamicOpusDecoder {
    fn is_available(&self) -> bool {
        !self.handle.is_null()
    }

    fn decode_48k_mono_10ms(
        &mut self,
        opus_packet: &[u8],
        out480_mono: &mut [i16; OPUS_INPUT_FRAMES],
    ) -> usize {
        let Some(syms) = self.syms else { return 0 };
        if self.handle.is_null() || opus_packet.is_empty() {
            return 0;
        }
        let decoded = unsafe {
            (syms.decode)(
                self.handle,
                opus_packet.as_ptr(),
                opus_packet.len() as c_int,
                out480_mono.as_mut_ptr(),
                OPUS_INPUT_FRAMES as c_int,
                0,
            )
        };
        if decoded > 0 {
            (decoded as usize).min(OPUS_INPUT_FRAMES)
        } else {
            0
        }
    }
}

impl Drop for DynamicOpusDecoder {
    fn drop(&mut self) {
        if let Some(syms) = self.syms {
            if !self.handle.is_null() {
                unsafe { (syms.decoder_destroy)(self.handle) };
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

/// Deterministic zero-dependency mock Opus codec for unit tests and offline pipeline verification.
pub struct MockOpusCodec {
    pub encoded_frames: u64,
    pub decoded_frames: u64,
}

impl MockOpusCodec {
    pub const fn new() -> Self {
        Self {
            encoded_frames: 0,
            decoded_frames: 0,
        }
    }
}

impl Default for MockOpusCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl OpusFrameEncoder for MockOpusCodec {
    fn is_available(&self) -> bool {
        true
    }

    fn version(&self) -> &str {
        "mock-opus-cbr-160k"
    }

    fn encode_48k_stereo_10ms(&mut self, pcm480_stereo: &[i16], out200: &mut [u8; 200]) -> usize {
        if pcm480_stereo.len() < OPUS_INPUT_FRAMES * 2 {
            return 0;
        }
        out200.fill(0);
        // CELT 10 ms stereo TOC header (0xF8) + deterministic energy fingerprint
        out200[0] = 0xF8;
        let peak = pcm480_stereo
            .iter()
            .fold(0u16, |acc, &s| acc.max(s.unsigned_abs()));
        out200[1..3].copy_from_slice(&peak.to_le_bytes());
        out200[3..11].copy_from_slice(&self.encoded_frames.to_le_bytes());
        self.encoded_frames += 1;
        200
    }
}

impl OpusFrameDecoder for MockOpusCodec {
    fn is_available(&self) -> bool {
        true
    }

    fn decode_48k_mono_10ms(
        &mut self,
        opus_packet: &[u8],
        out480_mono: &mut [i16; OPUS_INPUT_FRAMES],
    ) -> usize {
        if opus_packet.is_empty() {
            return 0;
        }
        let seed = opus_packet[0] as i16;
        for (i, sample) in out480_mono.iter_mut().enumerate() {
            *sample = ((i as i16).wrapping_mul(17) ^ seed).wrapping_mul(32);
        }
        self.decoded_frames += 1;
        OPUS_INPUT_FRAMES
    }
}
