//! High-resolution 10.6667 ms (`512 / 48000 s`) Bluetooth output pacer using Win32
//! `CreateWaitableTimerExW(CREATE_WAITABLE_TIMER_HIGH_RESOLUTION)` — zero busy-spin, zero GC.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, GetCurrentThread, SetEvent, SetThreadPriority,
    SetWaitableTimer, WaitForMultipleObjects, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
    THREAD_PRIORITY_ABOVE_NORMAL, TIMER_ALL_ACCESS,
};

use crate::dsp::{
    build_report_32, build_report_33_with_state, build_report_36, build_report_39,
    demux_usb_pcm_into_rings, downsample_haptics_512_to_32, resample_512_to_480, BiquadState,
    StereoRingBuffer, DEFAULT_AUDIO39_BUFFER_DEPTH, DEFAULT_HAPTICS_BUFFER_DEPTH,
    HAPTIC_OUT_FRAMES, MIN_AUDIO_BUFFER_DEPTH, OPUS_INPUT_FRAMES, TICK_INPUT_FRAMES,
    WINDOWS_BT_OUTPUT_PAD_LEN,
};
use crate::opus::{OpusFrameDecoder, OpusFrameEncoder};
use crate::protocol::{
    fill_bt_voice_coil_init_body, merge_state_body47, prepare_bt_passthrough_body47,
    write_bt_state_31, BtAudioRoute, TriggerSetting, TriggerStyle, BT_FULL_REPORT_LEN,
};

const RING_CAPACITY: usize = 8192; // ~170 ms @ 48 kHz

/// Abstract Bluetooth HID output transport (physical HID stream or test mock sink).
pub trait BtOutputSink: Send {
    fn max_output_report_len(&self) -> usize {
        WINDOWS_BT_OUTPUT_PAD_LEN
    }
    fn write_report(&mut self, data: &[u8]) -> Result<(), String>;
}

/// Optional callback invoked when a decoded `0xD4` wireless mic PCM frame (480 mono i16 @ 48 kHz) is ready.
pub trait MicUplinkSink: Send {
    fn submit_mono_48k(&mut self, pcm_mono: &[i16]);
}

#[derive(Debug, Clone)]
pub struct PacerConfig {
    pub rumble_pct: u8,
    /// `-1` = follow host UAC volume, `0` = Haptics-only (0x32), `1..=100` = Audio+Haptics (0x36/0x39).
    pub speaker_vol: i32,
    pub audio_route: BtAudioRoute,
    pub mic_muted: bool,
    pub allow_bt_mic: bool,
    pub hidhide_active: bool,
    /// When `true`, batches 2x 10.667 ms audio+haptics frames into Sony's 547B Report `0x39`
    /// (46.875 pkt/s, halving BT radio packet rate). When `false`, emits single-frame Report `0x36`.
    pub use_report_39: bool,
}

impl Default for PacerConfig {
    fn default() -> Self {
        Self {
            rumble_pct: 85,
            speaker_vol: 80,
            audio_route: BtAudioRoute::Speaker,
            mic_muted: false,
            allow_bt_mic: false,
            hidhide_active: false,
            use_report_39: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PacerSnapshot {
    pub active: bool,
    pub high_res_timer: bool,
    pub opus_available: bool,
    pub opus_version: String,
    pub voice_coil_active: bool,
    pub audio_streaming: bool,
    pub mic_duplex_active: bool,
    pub packets_31: u64,
    pub packets_32: u64,
    pub packets_36: u64,
    pub packets_39: u64,
    pub mic_packets: u64,
    pub mic_decoded: u64,
    pub write_errors: u64,
    pub haptic_peak_pct: u8,
    pub audio_peak_pct: u8,
    pub mic_peak_pct: u8,
    pub last_error: String,
}

struct WinHandle(HANDLE);
// SAFETY: Win32 event/timer kernel handles are safely signaled/waited across threads.
unsafe impl Send for WinHandle {}
unsafe impl Sync for WinHandle {}

impl WinHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for WinHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Win10 1803+ high-resolution waitable timer (~0.3 ms precision without global `timeBeginPeriod`).
pub struct HighResTimer {
    handle: WinHandle,
    high_res: bool,
}

impl HighResTimer {
    pub fn new() -> Option<Self> {
        unsafe {
            if let Ok(h) = CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            ) {
                if !h.is_invalid() {
                    return Some(Self {
                        handle: WinHandle(h),
                        high_res: true,
                    });
                }
            }
            if let Ok(h) = CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0) {
                if !h.is_invalid() {
                    return Some(Self {
                        handle: WinHandle(h),
                        high_res: false,
                    });
                }
            }
        }
        None
    }

    pub const fn is_high_resolution(&self) -> bool {
        self.high_res
    }

    pub fn arm_relative_ms(&self, delay_ms: f64) -> bool {
        let due_100ns = -((delay_ms * 10_000.0) as i64).max(1_000);
        unsafe { SetWaitableTimer(self.handle.raw(), &due_100ns, 0, None, None, false).is_ok() }
    }

    pub fn raw(&self) -> HANDLE {
        self.handle.raw()
    }
}

struct SharedState {
    stop_flag: AtomicBool,
    stop_event: WinHandle,
    wake_event: WinHandle,
    high_res_timer: AtomicBool,
    opus_available: AtomicBool,
    opus_version: Mutex<String>,

    haptic_ring: StereoRingBuffer<RING_CAPACITY>,
    audio_ring: StereoRingBuffer<RING_CAPACITY>,
    mic_pcm_ring: StereoRingBuffer<RING_CAPACITY>,
    decoder: Mutex<Box<dyn OpusFrameDecoder>>,
    mic_sink: Mutex<Option<Box<dyn MicUplinkSink>>>,

    pending_state: Mutex<(bool, [u8; 47])>,
    need_voice_coil_init: AtomicBool,
    voice_coil_active: AtomicBool,

    cfg_rumble_pct: AtomicU8,
    cfg_speaker_vol: AtomicI32,
    cfg_audio_route: AtomicU8,
    cfg_mic_muted: AtomicBool,
    cfg_allow_bt_mic: AtomicBool,
    cfg_hidhide_active: AtomicBool,
    cfg_use_report_39: AtomicBool,

    audio_streaming: AtomicBool,
    mic_streaming: AtomicBool,
    host_speaker_pct: AtomicU8,
    host_speaker_muted: AtomicBool,
    host_mic_pct: AtomicU8,
    host_mic_muted: AtomicBool,

    test_haptics_ticks: AtomicU32,
    test_speaker_ticks: AtomicU32,
    test_trigger_ticks: AtomicU32,

    packets_31: AtomicU64,
    packets_32: AtomicU64,
    packets_36: AtomicU64,
    packets_39: AtomicU64,
    mic_packets: AtomicU64,
    mic_decoded: AtomicU64,
    write_errors: AtomicU64,
    haptic_peak_pct: AtomicU8,
    audio_peak_pct: AtomicU8,
    mic_peak_pct: AtomicU8,
    last_error: Mutex<String>,
}

impl SharedState {
    fn wake(&self) {
        if !self.stop_flag.load(Ordering::Acquire) {
            unsafe {
                let _ = SetEvent(self.wake_event.raw());
            }
        }
    }

    fn is_mic_duplex_active(&self) -> bool {
        self.cfg_allow_bt_mic.load(Ordering::Relaxed)
            && self.cfg_hidhide_active.load(Ordering::Relaxed)
            && self.mic_streaming.load(Ordering::Relaxed)
    }

    fn push_usb_audio_pcm(&self, pcm_bytes: &[u8], channels: usize) {
        let m = demux_usb_pcm_into_rings(
            pcm_bytes,
            channels,
            &self.audio_ring,
            &self.haptic_ring,
        );
        if m.frames == 0 {
            return;
        }
        self.audio_peak_pct.store(m.audio_peak_pct, Ordering::Relaxed);
        if channels >= 4 {
            self.haptic_peak_pct.store(m.haptic_peak_pct, Ordering::Relaxed);
        }
        if m.audio_peak_pct > 0 || m.haptic_peak_pct > 0 {
            self.wake();
        }
    }

    fn enqueue_game_state_02(&self, usb_body47: &[u8]) {
        if usb_body47.len() < 4 {
            return;
        }
        if (usb_body47[0] & 0x03) != 0 && (usb_body47[2] != 0 || usb_body47[3] != 0) {
            self.voice_coil_active.store(false, Ordering::Relaxed);
        }
        let mut prepared = [0u8; 47];
        prepare_bt_passthrough_body47(
            &mut prepared,
            usb_body47,
            self.cfg_rumble_pct.load(Ordering::Relaxed),
            self.voice_coil_active.load(Ordering::Relaxed),
            self.is_mic_duplex_active()
                && !(self.cfg_mic_muted.load(Ordering::Relaxed)
                    || self.host_mic_muted.load(Ordering::Relaxed)),
        );
        if let Ok(mut guard) = self.pending_state.lock() {
            if !guard.0 {
                guard.1.fill(0);
            }
            merge_state_body47(&mut guard.1, &prepared);
            guard.0 = true;
        }
        self.wake();
    }

    fn set_audio_streaming(&self, streaming: bool) {
        self.audio_streaming.store(streaming, Ordering::Release);
        if streaming {
            self.need_voice_coil_init.store(true, Ordering::Release);
            self.wake();
        }
    }

    fn set_mic_streaming(&self, streaming: bool) {
        self.mic_streaming.store(streaming, Ordering::Release);
        if streaming {
            self.need_voice_coil_init.store(true, Ordering::Release);
            self.wake();
        } else {
            self.mic_peak_pct.store(0, Ordering::Relaxed);
        }
    }

    fn set_host_speaker_control(&self, pct: u8, muted: bool) {
        let clamped = pct.min(100);
        let prev_pct = self.host_speaker_pct.swap(clamped, Ordering::Relaxed);
        let prev_mute = self.host_speaker_muted.swap(muted, Ordering::Relaxed);
        if (prev_pct != clamped || prev_mute != muted)
            && (self.voice_coil_active.load(Ordering::Relaxed)
                || self.audio_streaming.load(Ordering::Relaxed))
        {
            self.need_voice_coil_init.store(true, Ordering::Release);
            self.wake();
        }
    }

    fn set_host_mic_control(&self, pct: u8, muted: bool) {
        let clamped = pct.min(100);
        let prev_pct = self.host_mic_pct.swap(clamped, Ordering::Relaxed);
        let prev_mute = self.host_mic_muted.swap(muted, Ordering::Relaxed);
        if (prev_pct != clamped || prev_mute != muted) && self.is_mic_duplex_active() {
            self.need_voice_coil_init.store(true, Ordering::Release);
            self.wake();
        }
    }

    fn drain_mic_stereo_pcm(&self, dst_bytes: &mut [u8]) -> usize {
        let frames = dst_bytes.len() / 4;
        if frames == 0 {
            return 0;
        }
        let mut stereo = vec![0i16; frames * 2];
        let got = self.mic_pcm_ring.pop_frames(&mut stereo, frames);
        if !got {
            dst_bytes[..frames * 4].fill(0);
            return frames * 4;
        }
        for i in 0..frames {
            let off = i * 4;
            dst_bytes[off..off + 2].copy_from_slice(&stereo[i * 2].to_le_bytes());
            dst_bytes[off + 2..off + 4].copy_from_slice(&stereo[i * 2 + 1].to_le_bytes());
        }
        frames * 4
    }

    /// Feeds a `0xD4` wireless mic Opus uplink frame extracted from BT `0x31` directly on the HID reader thread.
    fn feed_mic_opus_packet(&self, opus_packet: &[u8]) {
        self.mic_packets.fetch_add(1, Ordering::Relaxed);
        if !self.is_mic_duplex_active() || opus_packet.is_empty() {
            return;
        }
        let mut mono = [0i16; OPUS_INPUT_FRAMES];
        let decoded = {
            let Ok(mut dec) = self.decoder.lock() else {
                return;
            };
            if !dec.is_available() {
                return;
            }
            dec.decode_48k_mono_10ms(opus_packet, &mut mono)
        };
        if decoded == 0 {
            return;
        }
        self.mic_decoded.fetch_add(1, Ordering::Relaxed);

        let eff_muted = self.cfg_mic_muted.load(Ordering::Relaxed)
            || self.host_mic_muted.load(Ordering::Relaxed);
        let gain = if eff_muted {
            0.0
        } else {
            (self.host_mic_pct.load(Ordering::Relaxed) as f64) * 0.02
        };
        let mut peak: u32 = 0;
        for sample in &mut mono[..decoded] {
            let scaled = if eff_muted {
                0
            } else {
                ((*sample as f64 * gain).round() as i32).clamp(-32768, 32767) as i16
            };
            peak = peak.max(scaled.unsigned_abs() as u32);
            *sample = scaled;
            let _ = self.mic_pcm_ring.push_frame(scaled, scaled);
        }
        self.mic_peak_pct
            .store(((peak * 100) / 32767).min(100) as u8, Ordering::Relaxed);
        if let Ok(mut guard) = self.mic_sink.lock() {
            if let Some(sink) = guard.as_mut() {
                sink.submit_mono_48k(&mono[..decoded]);
            }
        }
    }

    fn snapshot(&self) -> PacerSnapshot {
        PacerSnapshot {
            active: !self.stop_flag.load(Ordering::Acquire),
            high_res_timer: self.high_res_timer.load(Ordering::Relaxed),
            opus_available: self.opus_available.load(Ordering::Relaxed),
            opus_version: self
                .opus_version
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default(),
            voice_coil_active: self.voice_coil_active.load(Ordering::Relaxed),
            audio_streaming: self.audio_streaming.load(Ordering::Relaxed),
            mic_duplex_active: self.is_mic_duplex_active(),
            packets_31: self.packets_31.load(Ordering::Relaxed),
            packets_32: self.packets_32.load(Ordering::Relaxed),
            packets_36: self.packets_36.load(Ordering::Relaxed),
            packets_39: self.packets_39.load(Ordering::Relaxed),
            mic_packets: self.mic_packets.load(Ordering::Relaxed),
            mic_decoded: self.mic_decoded.load(Ordering::Relaxed),
            write_errors: self.write_errors.load(Ordering::Relaxed),
            haptic_peak_pct: self.haptic_peak_pct.load(Ordering::Relaxed),
            audio_peak_pct: self.audio_peak_pct.load(Ordering::Relaxed),
            mic_peak_pct: self.mic_peak_pct.load(Ordering::Relaxed),
            last_error: self
                .last_error
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default(),
        }
    }
}

/// Thread-safe cloneable bridge handle connecting the USB/IP virtual composite DualSense server
/// directly into `BluetoothPacer` rings, game `0x02` state queue, UAC1 volume/mute sync, and `0xD4` mic PCM.
#[derive(Clone)]
pub struct PacerHandle {
    shared: Arc<SharedState>,
}

impl PacerHandle {
    pub fn push_usb_audio_pcm(&self, pcm_bytes: &[u8], channels: usize) {
        self.shared.push_usb_audio_pcm(pcm_bytes, channels);
    }

    pub fn enqueue_game_state_02(&self, usb_body47: &[u8]) {
        self.shared.enqueue_game_state_02(usb_body47);
    }

    pub fn set_audio_streaming(&self, streaming: bool) {
        self.shared.set_audio_streaming(streaming);
    }

    pub fn set_mic_streaming(&self, streaming: bool) {
        self.shared.set_mic_streaming(streaming);
    }

    pub fn set_host_speaker_control(&self, pct: u8, muted: bool) {
        self.shared.set_host_speaker_control(pct, muted);
    }

    pub fn set_host_mic_control(&self, pct: u8, muted: bool) {
        self.shared.set_host_mic_control(pct, muted);
    }

    pub fn host_speaker_control(&self) -> (u8, bool) {
        (
            self.shared.host_speaker_pct.load(Ordering::Relaxed),
            self.shared.host_speaker_muted.load(Ordering::Relaxed),
        )
    }

    pub fn host_mic_control(&self) -> (u8, bool) {
        (
            self.shared.host_mic_pct.load(Ordering::Relaxed),
            self.shared.host_mic_muted.load(Ordering::Relaxed),
        )
    }

    pub fn drain_mic_stereo_pcm(&self, dst_bytes: &mut [u8]) -> usize {
        self.shared.drain_mic_stereo_pcm(dst_bytes)
    }

    pub fn mic_pcm_available_frames(&self) -> usize {
        self.shared.mic_pcm_ring.available()
    }

    /// Feeds a `0xD4` wireless mic Opus uplink packet directly from the physical HID reader thread.
    pub fn feed_mic_opus_packet(&self, opus_packet: &[u8]) {
        self.shared.feed_mic_opus_packet(opus_packet);
    }

    pub fn snapshot(&self) -> PacerSnapshot {
        self.shared.snapshot()
    }
}

pub struct BluetoothPacer {
    shared: Arc<SharedState>,
    thread: Option<JoinHandle<()>>,
}

impl BluetoothPacer {
    pub fn start(
        mut sink: Box<dyn BtOutputSink>,
        mut encoder: Box<dyn OpusFrameEncoder>,
        decoder: Box<dyn OpusFrameDecoder>,
        mic_sink: Option<Box<dyn MicUplinkSink>>,
        initial_cfg: PacerConfig,
    ) -> Result<Self, String> {
        let stop_ev = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW(stop) failed: {e}"))?;
        let wake_ev = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW(wake) failed: {e}"))?;

        let shared = Arc::new(SharedState {
            stop_flag: AtomicBool::new(false),
            stop_event: WinHandle(stop_ev),
            wake_event: WinHandle(wake_ev),
            high_res_timer: AtomicBool::new(false),
            opus_available: AtomicBool::new(encoder.is_available()),
            opus_version: Mutex::new(encoder.version().to_string()),
            haptic_ring: StereoRingBuffer::new(),
            audio_ring: StereoRingBuffer::new(),
            mic_pcm_ring: StereoRingBuffer::new(),
            decoder: Mutex::new(decoder),
            mic_sink: Mutex::new(mic_sink),
            pending_state: Mutex::new((false, [0u8; 47])),
            need_voice_coil_init: AtomicBool::new(false),
            voice_coil_active: AtomicBool::new(false),
            cfg_rumble_pct: AtomicU8::new(initial_cfg.rumble_pct.min(100)),
            cfg_speaker_vol: AtomicI32::new(initial_cfg.speaker_vol),
            cfg_audio_route: AtomicU8::new(initial_cfg.audio_route as u8),
            cfg_mic_muted: AtomicBool::new(initial_cfg.mic_muted),
            cfg_allow_bt_mic: AtomicBool::new(initial_cfg.allow_bt_mic),
            cfg_hidhide_active: AtomicBool::new(initial_cfg.hidhide_active),
            cfg_use_report_39: AtomicBool::new(initial_cfg.use_report_39),
            audio_streaming: AtomicBool::new(false),
            mic_streaming: AtomicBool::new(false),
            host_speaker_pct: AtomicU8::new(85),
            host_speaker_muted: AtomicBool::new(false),
            host_mic_pct: AtomicU8::new(80),
            host_mic_muted: AtomicBool::new(false),
            test_haptics_ticks: AtomicU32::new(0),
            test_speaker_ticks: AtomicU32::new(0),
            test_trigger_ticks: AtomicU32::new(0),
            packets_31: AtomicU64::new(0),
            packets_32: AtomicU64::new(0),
            packets_36: AtomicU64::new(0),
            packets_39: AtomicU64::new(0),
            mic_packets: AtomicU64::new(0),
            mic_decoded: AtomicU64::new(0),
            write_errors: AtomicU64::new(0),
            haptic_peak_pct: AtomicU8::new(0),
            audio_peak_pct: AtomicU8::new(0),
            mic_peak_pct: AtomicU8::new(0),
            last_error: Mutex::new(String::new()),
        });

        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("dualfusion-bt-pacer".to_string())
            .spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                }
                run_pacer_loop(thread_shared, &mut *sink, &mut *encoder);
            })
            .map_err(|e| format!("Failed to spawn pacer thread: {e}"))?;

        Ok(Self {
            shared,
            thread: Some(handle),
        })
    }

    pub fn update_config(&self, cfg: &PacerConfig) {
        let prev_route = self
            .shared
            .cfg_audio_route
            .swap(cfg.audio_route as u8, Ordering::Relaxed);
        let prev_vol = self
            .shared
            .cfg_speaker_vol
            .swap(cfg.speaker_vol, Ordering::Relaxed);
        let prev_mute = self
            .shared
            .cfg_mic_muted
            .swap(cfg.mic_muted, Ordering::Relaxed);
        let prev_mic = self
            .shared
            .cfg_allow_bt_mic
            .swap(cfg.allow_bt_mic, Ordering::Relaxed);
        self.shared
            .cfg_rumble_pct
            .store(cfg.rumble_pct.min(100), Ordering::Relaxed);
        self.shared
            .cfg_hidhide_active
            .store(cfg.hidhide_active, Ordering::Relaxed);
        self.shared
            .cfg_use_report_39
            .store(cfg.use_report_39, Ordering::Relaxed);

        let changed = prev_route != cfg.audio_route as u8
            || prev_vol != cfg.speaker_vol
            || prev_mute != cfg.mic_muted
            || prev_mic != cfg.allow_bt_mic;
        if changed
            && (self.shared.voice_coil_active.load(Ordering::Relaxed)
                || self.shared.is_mic_duplex_active())
        {
            self.shared.need_voice_coil_init.store(true, Ordering::Release);
            self.shared.wake();
        }
    }

    pub fn control_handle(&self) -> PacerHandle {
        PacerHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn set_audio_streaming(&self, streaming: bool) {
        self.shared.set_audio_streaming(streaming);
    }

    pub fn set_mic_streaming(&self, streaming: bool) {
        self.shared.set_mic_streaming(streaming);
    }

    pub fn set_host_speaker_control(&self, pct: u8, muted: bool) {
        self.shared.set_host_speaker_control(pct, muted);
    }

    pub fn set_host_mic_control(&self, pct: u8, muted: bool) {
        self.shared.set_host_mic_control(pct, muted);
    }

    /// Enqueues a 4-channel (or 2-channel) 48 kHz 16-bit LE PCM block from the virtual UAC endpoint.
    pub fn push_usb_audio_pcm(&self, pcm_bytes: &[u8], channels: usize) {
        self.shared.push_usb_audio_pcm(pcm_bytes, channels);
    }

    /// Losslessly coalesces an incoming game USB `0x02` 47-byte output body (adaptive triggers, RGB, rumble).
    pub fn enqueue_game_state_02(&self, usb_body47: &[u8]) {
        self.shared.enqueue_game_state_02(usb_body47);
    }

    /// Feeds a `0xD4` wireless mic Opus uplink frame extracted from BT `0x31`.
    pub fn feed_mic_opus_packet(&self, opus_packet: &[u8]) {
        self.shared.feed_mic_opus_packet(opus_packet);
    }

    pub fn inject_haptics_test(&self, duration_ms: u32) {
        let ticks = (duration_ms / 10).clamp(10, 300);
        self.shared.test_haptics_ticks.store(ticks, Ordering::Release);
        self.shared.wake();
    }

    pub fn inject_speaker_test(&self, duration_ms: u32) {
        let ticks = (duration_ms / 10).clamp(10, 300);
        self.shared.test_speaker_ticks.store(ticks, Ordering::Release);
        self.shared.wake();
    }

    pub fn inject_trigger_test(&self, duration_ms: u32) {
        let ticks = (duration_ms / 10).clamp(40, 400);
        self.shared.test_trigger_ticks.store(ticks, Ordering::Release);
        self.shared.wake();
    }

    pub fn snapshot(&self) -> PacerSnapshot {
        self.shared.snapshot()
    }
}

impl Drop for BluetoothPacer {
    fn drop(&mut self) {
        self.shared.stop_flag.store(true, Ordering::Release);
        unsafe {
            let _ = SetEvent(self.shared.stop_event.raw());
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn qpc_freq() -> f64 {
    let mut f = 0i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut f);
    }
    (f.max(1)) as f64
}

fn qpc_now() -> i64 {
    let mut t = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut t);
    }
    t
}

fn run_pacer_loop(
    shared: Arc<SharedState>,
    sink: &mut dyn BtOutputSink,
    encoder: &mut dyn OpusFrameEncoder,
) {
    let timer = HighResTimer::new();
    shared.high_res_timer.store(
        timer.as_ref().is_some_and(HighResTimer::is_high_resolution),
        Ordering::Relaxed,
    );

    let freq = qpc_freq();
    let tick_ticks = freq * (TICK_INPUT_FRAMES as f64 / 48_000.0);
    let mut next_tick = qpc_now();

    let bt_write_len = sink.max_output_report_len().max(WINDOWS_BT_OUTPUT_PAD_LEN);
    let mut tx_buf = vec![0u8; bt_write_len];
    let mut hap512 = vec![0i16; TICK_INPUT_FRAMES * 2];
    let mut aud512 = vec![0i16; TICK_INPUT_FRAMES * 2];
    let mut aud480 = vec![0i16; OPUS_INPUT_FRAMES * 2];
    let mut hap64 = [0u8; HAPTIC_OUT_FRAMES * 2];
    let mut opus200 = [0u8; 200];
    let mut batch_hap0 = [0u8; HAPTIC_OUT_FRAMES * 2];
    let mut batch_opus0 = [0u8; 200];
    let mut has_batch_frame0 = false;
    let mut audio_cnt_39: u8 = 0;
    let mut tick_state47 = [0u8; 47];
    let mut scratch47 = [0u8; 47];

    let mut lpf_l = BiquadState::default();
    let mut lpf_r = BiquadState::default();
    let mut seq_bt: u8 = 0;
    let mut silent_ticks: u32 = 0;
    let mut idle_sleep = false;
    let mut test_trigger_active = false;
    let mut test_phase_hap: f64 = 0.0;
    let mut test_phase_aud: f64 = 0.0;

    let idle_handles = [shared.stop_event.raw(), shared.wake_event.raw()];

    while !shared.stop_flag.load(Ordering::Acquire) {
        if idle_sleep {
            let res = unsafe { WaitForMultipleObjects(&idle_handles, false, 5_000) };
            if res == WAIT_OBJECT_0 || shared.stop_flag.load(Ordering::Acquire) {
                break;
            }
            idle_sleep = false;
            next_tick = qpc_now();
        } else {
            let now = qpc_now();
            let remain_ms = (next_tick - now) as f64 * 1000.0 / freq;
            if remain_ms > 0.2 {
                if let Some(ref t) = timer {
                    if t.arm_relative_ms(remain_ms) {
                        let wait_handles = [shared.stop_event.raw(), t.raw()];
                        let res = unsafe { WaitForMultipleObjects(&wait_handles, false, 200) };
                        if res == WAIT_OBJECT_0 {
                            break;
                        }
                        continue;
                    }
                }
                thread::sleep(std::time::Duration::from_millis(remain_ms.floor().max(1.0) as u64));
                continue;
            }
            next_tick += tick_ticks.round() as i64;
            if (now - next_tick) as f64 > tick_ticks * 4.0 {
                next_tick = now + tick_ticks.round() as i64;
            }
        }

        // 1. Drain losslessly coalesced game 0x02 state
        let mut has_state = false;
        if let Ok(mut guard) = shared.pending_state.lock() {
            if guard.0 {
                tick_state47.copy_from_slice(&guard.1);
                guard.0 = false;
                has_state = true;
            }
        }

        // Built-in adaptive trigger self-test (full resistance then clean 0x05 release)
        let trig_rem = shared.test_trigger_ticks.load(Ordering::Acquire);
        if trig_rem > 0 {
            shared.test_trigger_ticks.store(trig_rem - 1, Ordering::Release);
            if !test_trigger_active {
                test_trigger_active = true;
                scratch47.fill(0);
                scratch47[0] = 0x04 | 0x08;
                scratch47[1] = 0x40;
                scratch47[36] = 0x00;
                let strong = TriggerSetting {
                    style: TriggerStyle::Constant,
                    start: 10,
                    strength: 100,
                    frequency: 15,
                };
                let mut enc = [0u8; 11];
                strong.encode(&mut enc);
                scratch47[10..21].copy_from_slice(&enc);
                scratch47[21..32].copy_from_slice(&enc);
                if !has_state {
                    tick_state47.fill(0);
                }
                merge_state_body47(&mut tick_state47, &scratch47);
                has_state = true;
            } else if trig_rem == 1 {
                test_trigger_active = false;
                scratch47.fill(0);
                scratch47[0] = 0x04 | 0x08;
                scratch47[10] = 0x05;
                scratch47[21] = 0x05;
                if !has_state {
                    tick_state47.fill(0);
                }
                merge_state_body47(&mut tick_state47, &scratch47);
                has_state = true;
            }
        }

        // 2. Drain 512 stereo frames of haptics & audio
        let mut got_hap = shared.haptic_ring.pop_frames(&mut hap512, TICK_INPUT_FRAMES);
        let mut got_aud = shared.audio_ring.pop_frames(&mut aud512, TICK_INPUT_FRAMES);
        if !got_hap {
            hap512.fill(0);
        }
        if !got_aud {
            aud512.fill(0);
        }

        let hap_test_rem = shared.test_haptics_ticks.load(Ordering::Acquire);
        let testing_haptics = hap_test_rem > 0;
        if testing_haptics {
            shared.test_haptics_ticks.store(hap_test_rem - 1, Ordering::Release);
            let left_half = hap_test_rem > 38;
            for i in 0..TICK_INPUT_FRAMES {
                let sample = (test_phase_hap.sin() * 28000.0) as i16;
                test_phase_hap += 2.0 * std::f64::consts::PI * 190.0 / 48_000.0;
                hap512[i * 2] = if left_half { sample } else { 0 };
                hap512[i * 2 + 1] = if left_half { 0 } else { sample };
            }
            got_hap = true;
            shared.haptic_peak_pct.store(85, Ordering::Relaxed);
        }

        let spk_test_rem = shared.test_speaker_ticks.load(Ordering::Acquire);
        let testing_speaker = spk_test_rem > 0;
        if testing_speaker {
            shared.test_speaker_ticks.store(spk_test_rem - 1, Ordering::Release);
            for i in 0..TICK_INPUT_FRAMES {
                let sample = (test_phase_aud.sin() * 20000.0) as i16;
                test_phase_aud += 2.0 * std::f64::consts::PI * 440.0 / 48_000.0;
                aud512[i * 2] = sample;
                aud512[i * 2 + 1] = sample;
            }
            got_aud = true;
            shared.audio_peak_pct.store(60, Ordering::Relaxed);
        }

        let cfg_rumble = shared.cfg_rumble_pct.load(Ordering::Relaxed);
        let rumble_scale = if testing_haptics {
            cfg_rumble.max(80)
        } else {
            cfg_rumble
        };
        let hap_non_silent = got_hap
            && rumble_scale > 0
            && downsample_haptics_512_to_32(
                &hap512,
                &mut hap64,
                rumble_scale as f64 * 0.01,
                &mut lpf_l,
                &mut lpf_r,
            );
        if !hap_non_silent {
            hap64.fill(0);
        }

        let cfg_vol = shared.cfg_speaker_vol.load(Ordering::Relaxed);
        let eff_speaker_vol: i32 = if cfg_vol >= 0 {
            cfg_vol.clamp(0, 100)
        } else if shared.host_speaker_muted.load(Ordering::Relaxed) {
            0
        } else {
            shared.host_speaker_pct.load(Ordering::Relaxed) as i32
        };
        let eff_mic_muted = shared.cfg_mic_muted.load(Ordering::Relaxed)
            || shared.host_mic_muted.load(Ordering::Relaxed);
        let audio_streaming = shared.audio_streaming.load(Ordering::Relaxed);
        let want_audio = (testing_speaker || eff_speaker_vol > 0)
            && encoder.is_available()
            && (got_aud || audio_streaming);

        let aud_non_silent = if want_audio && got_aud {
            let vol = if testing_speaker && eff_speaker_vol == 0 {
                85
            } else {
                eff_speaker_vol
            };
            resample_512_to_480(&aud512, &mut aud480, vol as f64 * 0.01)
        } else {
            aud480.fill(0);
            false
        };
        let duplex_mic = shared.is_mic_duplex_active();
        let route = BtAudioRoute::from_u8(shared.cfg_audio_route.load(Ordering::Relaxed));

        // 3. Atomic voice-coil & audio routing init when HD haptics/audio activates
        let need_init = shared.need_voice_coil_init.load(Ordering::Acquire);
        let vc_active = shared.voice_coil_active.load(Ordering::Relaxed);
        if (hap_non_silent || aud_non_silent || duplex_mic || need_init) && (!vc_active || need_init)
        {
            shared.voice_coil_active.store(true, Ordering::Relaxed);
            shared.need_voice_coil_init.store(false, Ordering::Release);
            let init_vol = if testing_speaker && eff_speaker_vol == 0 {
                85
            } else {
                eff_speaker_vol
            };
            fill_bt_voice_coil_init_body(
                &mut scratch47,
                route,
                init_vol,
                eff_mic_muted,
                shared.host_mic_pct.load(Ordering::Relaxed),
            );
            if !has_state {
                tick_state47.fill(0);
            }
            merge_state_body47(&mut tick_state47, &scratch47);
            has_state = true;
        }

        // 4. Emit ONE unified BT report per tick with single monotonic seq
        let use_39 = shared.cfg_use_report_39.load(Ordering::Relaxed);
        let audio_active = want_audio
            && (aud_non_silent || testing_speaker || (hap_non_silent && audio_streaming) || duplex_mic);

        if audio_active {
            silent_ticks = 0;
            let encoded = encoder.encode_48k_stereo_10ms(&aud480, &mut opus200);
            if encoded > 0 {
                if use_39 {
                    if !has_batch_frame0 {
                        // Odd/first half of 21.333 ms 0x39 carrier: buffer frame 0 and send any pending 0x31 state in this quiet slot.
                        batch_hap0.copy_from_slice(&hap64);
                        batch_opus0.copy_from_slice(&opus200);
                        has_batch_frame0 = true;
                        if has_state {
                            let mut pkt31 = [0u8; BT_FULL_REPORT_LEN];
                            let s = seq_bt;
                            seq_bt = seq_bt.wrapping_add(1);
                            write_bt_state_31(&mut pkt31, s, &tick_state47);
                            let r = sink.write_report(&pkt31);
                            if r.is_ok() {
                                shared.packets_31.fetch_add(1, Ordering::Relaxed);
                            }
                            record_write_error(&shared, r);
                        }
                        continue;
                    } else {
                        has_batch_frame0 = false;
                        if has_state {
                            let mut pkt31 = [0u8; BT_FULL_REPORT_LEN];
                            let s = seq_bt;
                            seq_bt = seq_bt.wrapping_add(1);
                            write_bt_state_31(&mut pkt31, s, &tick_state47);
                            let r = sink.write_report(&pkt31);
                            if r.is_ok() {
                                shared.packets_31.fetch_add(1, Ordering::Relaxed);
                            }
                            record_write_error(&shared, r);
                        }
                        build_report_39(
                            &mut tx_buf,
                            &mut seq_bt,
                            &mut audio_cnt_39,
                            &batch_hap0,
                            &hap64,
                            &batch_opus0,
                            &opus200,
                            route == BtAudioRoute::Headphone,
                            duplex_mic,
                            DEFAULT_AUDIO39_BUFFER_DEPTH,
                        );
                        let r = sink.write_report(&tx_buf[..bt_write_len]);
                        if r.is_ok() {
                            shared.packets_39.fetch_add(1, Ordering::Relaxed);
                        }
                        record_write_error(&shared, r);
                        continue;
                    }
                } else {
                    has_batch_frame0 = false;
                    build_report_36(
                        &mut tx_buf,
                        &mut seq_bt,
                        &hap64,
                        &opus200,
                        route == BtAudioRoute::Headphone,
                        duplex_mic,
                        MIN_AUDIO_BUFFER_DEPTH,
                        if has_state { Some(&tick_state47) } else { None },
                    );
                    let r = sink.write_report(&tx_buf[..bt_write_len]);
                    if r.is_ok() {
                        shared.packets_36.fetch_add(1, Ordering::Relaxed);
                    }
                    record_write_error(&shared, r);
                    continue;
                }
            }
        }
        has_batch_frame0 = false;

        if hap_non_silent || duplex_mic {
            silent_ticks = 0;
            if has_state {
                build_report_33_with_state(
                    &mut tx_buf,
                    &mut seq_bt,
                    &tick_state47,
                    &hap64,
                    duplex_mic,
                    DEFAULT_HAPTICS_BUFFER_DEPTH,
                );
            } else {
                build_report_32(
                    &mut tx_buf,
                    &mut seq_bt,
                    &hap64,
                    duplex_mic,
                    DEFAULT_HAPTICS_BUFFER_DEPTH,
                );
            }
            let r = sink.write_report(&tx_buf[..bt_write_len]);
            if r.is_ok() {
                shared.packets_32.fetch_add(1, Ordering::Relaxed);
            }
            record_write_error(&shared, r);
        } else if has_state {
            let mut pkt31 = [0u8; BT_FULL_REPORT_LEN];
            let s = seq_bt;
            seq_bt = seq_bt.wrapping_add(1);
            write_bt_state_31(&mut pkt31, s, &tick_state47);
            let r = sink.write_report(&pkt31);
            if r.is_ok() {
                shared.packets_31.fetch_add(1, Ordering::Relaxed);
            }
            record_write_error(&shared, r);
        } else if silent_ticks < 12
            && (shared.packets_32.load(Ordering::Relaxed) > 0
                || shared.packets_36.load(Ordering::Relaxed) > 0
                || shared.packets_39.load(Ordering::Relaxed) > 0)
        {
            silent_ticks += 1;
            hap64.fill(0);
            build_report_32(
                &mut tx_buf,
                &mut seq_bt,
                &hap64,
                false,
                DEFAULT_HAPTICS_BUFFER_DEPTH,
            );
            let r = sink.write_report(&tx_buf[..bt_write_len]);
            if r.is_ok() {
                shared.packets_32.fetch_add(1, Ordering::Relaxed);
            }
            record_write_error(&shared, r);
        } else {
            if !got_hap {
                shared.haptic_peak_pct.store(0, Ordering::Relaxed);
                shared.audio_peak_pct.store(0, Ordering::Relaxed);
            }
            let pending_now = shared
                .pending_state
                .lock()
                .map(|g| g.0)
                .unwrap_or(false);
            if !audio_streaming
                && !duplex_mic
                && !shared.need_voice_coil_init.load(Ordering::Acquire)
                && shared.test_haptics_ticks.load(Ordering::Acquire) == 0
                && shared.test_speaker_ticks.load(Ordering::Acquire) == 0
                && shared.test_trigger_ticks.load(Ordering::Acquire) == 0
                && shared.haptic_ring.available() == 0
                && shared.audio_ring.available() == 0
                && !pending_now
            {
                idle_sleep = true;
            }
        }
    }
}

fn record_write_error(shared: &SharedState, res: Result<(), String>) {
    if let Err(err) = res {
        shared.write_errors.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = shared.last_error.lock() {
            *guard = err;
        }
        thread::sleep(std::time::Duration::from_millis(15));
    }
}
