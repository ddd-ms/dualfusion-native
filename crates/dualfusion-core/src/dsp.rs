//! Zero-GC Bluetooth audio/haptics DSP & DualSense 0x32 / 0x33 / 0x36 / 0xD4 framing.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::protocol::{crc32_with_prefix, CRC_SEED_BT_OUTPUT};

pub const SAMPLE_RATE_HZ: u32 = 48_000;
pub const TICK_INPUT_FRAMES: usize = 512; // 10.6667 ms @ 48 kHz
pub const OPUS_INPUT_FRAMES: usize = 480; // 10.0000 ms @ 48 kHz
pub const HAPTIC_OUT_FRAMES: usize = 32;  // 512 / 16 = 32 stereo frames @ 3 kHz (64 bytes)

pub const REPORT32_LOGICAL_LEN: usize = 142;
pub const REPORT33_LOGICAL_LEN: usize = 206;
pub const REPORT36_LOGICAL_LEN: usize = 398;
pub const REPORT39_LOGICAL_LEN: usize = 547;
pub const WINDOWS_BT_OUTPUT_PAD_LEN: usize = 547;

pub const DEFAULT_HAPTICS_BUFFER_DEPTH: u8 = 0x20; // ~50 ms controller DSP jitter buffer
pub const MIN_AUDIO_BUFFER_DEPTH: u8 = 0x50;       // 80 frames for smooth Opus 0x36 playback
pub const DEFAULT_AUDIO39_BUFFER_DEPTH: u8 = 0x40; // 64 frames for Sony 0x39 2-frame batched audio
pub const MIC_SUBPACKET_TAG: u8 = 0xD4;

/// 1st-order ~6.1 Hz DC blocker + 2nd-order Butterworth LPF (`fc = 1150 Hz @ 48 kHz`)
/// + leaky 1st-order error-diffusion quantizer state for Bluetooth voice-coil haptics.
#[derive(Debug, Clone, Copy, Default)]
pub struct BiquadState {
    pub hp_x: f64,
    pub hp_y: f64,
    pub x1: f64,
    pub x2: f64,
    pub y1: f64,
    pub y2: f64,
    pub err: f64,
}

impl BiquadState {
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// 1st-order ~6.1 Hz DC blocker + 2nd-order Butterworth LPF (`fc = 1150 Hz @ 48 kHz`, `Q = 0.7071`)
/// + 16:1 decimation with leaky 1st-order error diffusion -> 32 stereo signed 8-bit frames (`64` bytes @ 3 kHz).
/// Preserves subtle micro-haptics without 8-bit dead-zone clipping while DC bias and silence settle to bit-exact zero.
/// Returns `true` if any output sample is non-zero.
pub fn downsample_haptics_512_to_32(
    pcm512_stereo: &[i16],
    out64: &mut [u8; HAPTIC_OUT_FRAMES * 2],
    gain: f64,
    st_l: &mut BiquadState,
    st_r: &mut BiquadState,
) -> bool {
    debug_assert!(pcm512_stereo.len() >= TICK_INPUT_FRAMES * 2);
    const HP_R: f64 = 0.9992; // fc ~= 6.1 Hz @ 48 kHz (>60 dB DC rejection, >99.9% passband >=30 Hz)
    const B0: f64 = 0.00512927;
    const B1: f64 = 0.01025853;
    const B2: f64 = 0.00512927;
    const A1: f64 = -1.78731102;
    const A2: f64 = 0.80782809;
    const SUBTLE_FLOOR: f64 = 1e-4;

    let mut active = false;
    let mut out_idx = 0usize;
    for i in 0..TICK_INPUT_FRAMES {
        let raw_l = (pcm512_stereo[i * 2] as f64) / 32768.0;
        let in_l = raw_l - st_l.hp_x + HP_R * st_l.hp_y;
        st_l.hp_x = raw_l;
        st_l.hp_y = in_l;
        let y_l = B0 * in_l + B1 * st_l.x1 + B2 * st_l.x2 - A1 * st_l.y1 - A2 * st_l.y2;
        st_l.x2 = st_l.x1;
        st_l.x1 = in_l;
        st_l.y2 = st_l.y1;
        st_l.y1 = y_l;

        let raw_r = (pcm512_stereo[i * 2 + 1] as f64) / 32768.0;
        let in_r = raw_r - st_r.hp_x + HP_R * st_r.hp_y;
        st_r.hp_x = raw_r;
        st_r.hp_y = in_r;
        let y_r = B0 * in_r + B1 * st_r.x1 + B2 * st_r.x2 - A1 * st_r.y1 - A2 * st_r.y2;
        st_r.x2 = st_r.x1;
        st_r.x1 = in_r;
        st_r.y2 = st_r.y1;
        st_r.y1 = y_r;

        if (i & 15) == 15 {
            let s_l = (y_l * gain).clamp(-1.0, 1.0);
            let q_l: i8 = if s_l.abs() < SUBTLE_FLOOR {
                st_l.err *= 0.5;
                if st_l.err.abs() < 0.05 {
                    st_l.err = 0.0;
                }
                0
            } else {
                let target_l = s_l * 127.0 + st_l.err;
                let q = (target_l.round() as i32).clamp(-127, 127);
                st_l.err = ((target_l - q as f64) * 0.85).clamp(-1.0, 1.0);
                q as i8
            };

            let s_r = (y_r * gain).clamp(-1.0, 1.0);
            let q_r: i8 = if s_r.abs() < SUBTLE_FLOOR {
                st_r.err *= 0.5;
                if st_r.err.abs() < 0.05 {
                    st_r.err = 0.0;
                }
                0
            } else {
                let target_r = s_r * 127.0 + st_r.err;
                let q = (target_r.round() as i32).clamp(-127, 127);
                st_r.err = ((target_r - q as f64) * 0.85).clamp(-1.0, 1.0);
                q as i8
            };

            if q_l != 0 || q_r != 0 {
                active = true;
            }
            out64[out_idx] = q_l as u8;
            out64[out_idx + 1] = q_r as u8;
            out_idx += 2;
        }
    }
    active
}

/// Smooth `-3 dBFS` soft-knee `tanh` limiter preventing DualSense speaker clipping/crackle
/// on loud bursts while staying bit-exact transparent for normal audio `<= 23170` (`-3 dBFS`).
#[inline]
pub fn soft_limit_sample(sample: f64) -> i16 {
    const KNEE: f64 = 23_170.0;
    const CEIL: f64 = 32_767.0;
    const HEADROOM: f64 = CEIL - KNEE;
    let abs = sample.abs();
    if abs <= KNEE {
        return sample.round() as i16;
    }
    let excess = (abs - KNEE) / HEADROOM;
    let limited = KNEE + HEADROOM * excess.tanh();
    let signed = if sample >= 0.0 { limited } else { -limited };
    (signed.round() as i32).clamp(-32768, 32767) as i16
}

/// Clock-ratio linear resampler mapping 512 stereo frames (10.667 ms) -> 480 stereo frames (10.0 ms Opus frame)
/// with integrated `-3 dBFS` soft-knee limiting.
/// Returns `true` if audio exceeds silence threshold (`> 16`).
pub fn resample_512_to_480(
    in512_stereo: &[i16],
    out480_stereo: &mut [i16],
    gain: f64,
) -> bool {
    debug_assert!(in512_stereo.len() >= TICK_INPUT_FRAMES * 2);
    debug_assert!(out480_stereo.len() >= OPUS_INPUT_FRAMES * 2);

    const RATIO: f64 = (TICK_INPUT_FRAMES - 1) as f64 / (OPUS_INPUT_FRAMES - 1) as f64;
    let mut active = false;
    for i in 0..OPUS_INPUT_FRAMES {
        let src = (i as f64) * RATIO;
        let idx0 = src as usize;
        let idx1 = (idx0 + 1).min(TICK_INPUT_FRAMES - 1);
        let frac = src - (idx0 as f64);

        let l = (in512_stereo[idx0 * 2] as f64 * (1.0 - frac)
            + in512_stereo[idx1 * 2] as f64 * frac)
            * gain;
        let r = (in512_stereo[idx0 * 2 + 1] as f64 * (1.0 - frac)
            + in512_stereo[idx1 * 2 + 1] as f64 * frac)
            * gain;

        let s_l = soft_limit_sample(l);
        let s_r = soft_limit_sample(r);
        if s_l.unsigned_abs() > 16 || s_r.unsigned_abs() > 16 {
            active = true;
        }
        out480_stereo[i * 2] = s_l;
        out480_stereo[i * 2 + 1] = s_r;
    }
    active
}

/// Lock-free single-producer / single-consumer stereo i16 PCM ring buffer (N must be power of two).
pub struct StereoRingBuffer<const N: usize> {
    buf: Box<[UnsafeCell<[i16; 2]>]>,
    write: AtomicUsize,
    read: AtomicUsize,
}

// SAFETY: SPSC contract — only one producer calls `push_frame` and one consumer calls `pop_frames`.
unsafe impl<const N: usize> Sync for StereoRingBuffer<N> {}

impl<const N: usize> StereoRingBuffer<N> {
    pub fn new() -> Self {
        assert!(N.is_power_of_two(), "Ring buffer capacity must be power of two");
        let mut v = Vec::with_capacity(N);
        for _ in 0..N {
            v.push(UnsafeCell::new([0i16; 2]));
        }
        Self {
            buf: v.into_boxed_slice(),
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
        }
    }

    pub fn available(&self) -> usize {
        let w = self.write.load(Ordering::Acquire);
        let r = self.read.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    /// Producer: pushes a stereo pair; returns `false` if full.
    #[inline]
    pub fn push_frame(&self, left: i16, right: i16) -> bool {
        let w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        if w.wrapping_sub(r) >= N {
            return false;
        }
        let idx = w & (N - 1);
        // SAFETY: Producer exclusively owns slot `w` while `w - r < N`.
        unsafe {
            *self.buf[idx].get() = [left, right];
        }
        self.write.store(w.wrapping_add(1), Ordering::Release);
        true
    }

    /// Consumer: pops up to `needed` stereo frames into interleaved `dest` (`len >= needed * 2`).
    /// Drops stale latency backlog if `available > needed * 3`. Returns `true` if at least 1 frame was popped.
    pub fn pop_frames(&self, dest: &mut [i16], needed: usize) -> bool {
        debug_assert!(dest.len() >= needed * 2);
        let mut r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        let mut avail = w.wrapping_sub(r);
        if avail == 0 {
            return false;
        }
        if avail > needed * 3 {
            r = w.wrapping_sub(needed);
            avail = needed;
        }
        let take = avail.min(needed);
        for i in 0..take {
            let idx = r.wrapping_add(i) & (N - 1);
            // SAFETY: Consumer exclusively reads committed slots `< w`.
            let [l, rr] = unsafe { *self.buf[idx].get() };
            dest[i * 2] = l;
            dest[i * 2 + 1] = rr;
        }
        if take < needed {
            dest[take * 2..needed * 2].fill(0);
        }
        self.read.store(r.wrapping_add(take), Ordering::Release);
        true
    }
}

impl<const N: usize> Default for StereoRingBuffer<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct QuadDemuxMetrics {
    pub frames: usize,
    pub audio_peak_pct: u8,
    pub haptic_peak_pct: u8,
}

/// Demuxes interleaved 2ch or 4ch 16-bit LE 48 kHz PCM (`ch0/ch1` = Speaker/Headset, `ch2/ch3` = Voice-Coil Haptics)
/// into the lock-free audio and haptic rings.
pub fn demux_usb_pcm_into_rings<const N: usize>(
    pcm_bytes: &[u8],
    channels: usize,
    audio_ring: &StereoRingBuffer<N>,
    haptic_ring: &StereoRingBuffer<N>,
) -> QuadDemuxMetrics {
    let ch = channels.max(2);
    let frame_bytes = ch * 2;
    let frames = pcm_bytes.len() / frame_bytes;
    if frames == 0 {
        return QuadDemuxMetrics::default();
    }
    let has_haptics = ch >= 4;
    let mut peak_a: u32 = 0;
    let mut peak_h: u32 = 0;

    for i in 0..frames {
        let off = i * frame_bytes;
        let a_l = i16::from_le_bytes([pcm_bytes[off], pcm_bytes[off + 1]]);
        let a_r = i16::from_le_bytes([pcm_bytes[off + 2], pcm_bytes[off + 3]]);
        let aa = (a_l.unsigned_abs() as u32).max(a_r.unsigned_abs() as u32);
        if aa > peak_a {
            peak_a = aa;
        }
        let _ = audio_ring.push_frame(a_l, a_r);

        if has_haptics {
            let h_l = i16::from_le_bytes([pcm_bytes[off + 4], pcm_bytes[off + 5]]);
            let h_r = i16::from_le_bytes([pcm_bytes[off + 6], pcm_bytes[off + 7]]);
            let ah = (h_l.unsigned_abs() as u32).max(h_r.unsigned_abs() as u32);
            if ah > peak_h {
                peak_h = ah;
            }
            let _ = haptic_ring.push_frame(h_l, h_r);
        }
    }

    QuadDemuxMetrics {
        frames,
        audio_peak_pct: ((peak_a * 100) / 32767).min(100) as u8,
        haptic_peak_pct: ((peak_h * 100) / 32767).min(100) as u8,
    }
}

/// Builds Report `0x32` (142B logical, zero-padded to buffer length e.g. 547B for Windows BT HID).
pub fn build_report_32(
    buf: &mut [u8],
    seq: &mut u8,
    haptics64: &[u8; 64],
    duplex_mic: bool,
    buffer_depth: u8,
) {
    assert!(buf.len() >= REPORT32_LOGICAL_LEN);
    buf.fill(0);
    let s = *seq;
    *seq = seq.wrapping_add(1);
    buf[0] = 0x32;
    buf[1] = (s & 0x0F) << 4;
    buf[2] = 0x91;
    buf[3] = 0x07;
    buf[4] = if duplex_mic { 0xFF } else { 0xFE };
    buf[9] = buffer_depth;
    buf[10] = s;
    buf[11] = 0x92;
    buf[12] = 0x40;
    buf[13..77].copy_from_slice(haptics64);
    let crc = crc32_with_prefix(CRC_SEED_BT_OUTPUT, &buf[..REPORT32_LOGICAL_LEN - 4]);
    buf[REPORT32_LOGICAL_LEN - 4..REPORT32_LOGICAL_LEN].copy_from_slice(&crc.to_le_bytes());
}

/// Builds Report `0x33` (206B logical, padded to 547B): multiplexes `0x90 0x3F` (63B controller state)
/// + `0x92 0x40` (64B 3 kHz haptics) atomically in one Bluetooth packet.
pub fn build_report_33_with_state(
    buf: &mut [u8],
    seq: &mut u8,
    state47: &[u8; 47],
    haptics64: &[u8; 64],
    duplex_mic: bool,
    buffer_depth: u8,
) {
    assert!(buf.len() >= REPORT33_LOGICAL_LEN);
    buf.fill(0);
    let s = *seq;
    *seq = seq.wrapping_add(1);
    buf[0] = 0x33;
    buf[1] = (s & 0x0F) << 4;
    buf[2] = 0x91;
    buf[3] = 0x07;
    buf[4] = if duplex_mic { 0xFF } else { 0xFE };
    buf[9] = buffer_depth;
    buf[10] = s;
    buf[11] = 0x90;
    buf[12] = 0x3F;
    buf[13..60].copy_from_slice(state47);
    buf[76] = 0x92;
    buf[77] = 0x40;
    buf[78..142].copy_from_slice(haptics64);
    let crc = crc32_with_prefix(CRC_SEED_BT_OUTPUT, &buf[..REPORT33_LOGICAL_LEN - 4]);
    buf[REPORT33_LOGICAL_LEN - 4..REPORT33_LOGICAL_LEN].copy_from_slice(&crc.to_le_bytes());
}

/// Builds Report `0x36` (398B logical, padded to 547B): Opus 48 kHz 160 kbps CBR audio (`0x93`/`0x96 0xC8`)
/// + 3 kHz haptics (`0x92 0x40`) + optional inline `0x90 0x3F` controller state TLV.
pub fn build_report_36(
    buf: &mut [u8],
    seq: &mut u8,
    haptics64: &[u8; 64],
    opus200: &[u8; 200],
    headset: bool,
    duplex_mic: bool,
    buffer_depth: u8,
    state47: Option<&[u8; 47]>,
) {
    assert!(buf.len() >= REPORT36_LOGICAL_LEN);
    buf.fill(0);
    let s = *seq;
    *seq = seq.wrapping_add(1);
    buf[0] = 0x36;
    buf[1] = (s & 0x0F) << 4;
    buf[2] = 0x91;
    buf[3] = 0x07;
    buf[4] = if duplex_mic { 0xFF } else { 0xFE };
    let depth = buffer_depth.max(MIN_AUDIO_BUFFER_DEPTH);
    buf[5..10].fill(depth);
    buf[10] = s;

    let mut off = 11usize;
    if let Some(st) = state47 {
        buf[off] = 0x90;
        buf[off + 1] = 0x3F;
        off += 2;
        buf[off..off + 47].copy_from_slice(st);
        off += 63;
    }
    buf[off] = 0x92;
    buf[off + 1] = 0x40;
    off += 2;
    buf[off..off + 64].copy_from_slice(haptics64);
    off += 64;

    buf[off] = 0x80 | if headset { 0x16 } else { 0x13 };
    buf[off + 1] = 0xC8;
    off += 2;
    buf[off..off + 200].copy_from_slice(opus200);

    let crc = crc32_with_prefix(CRC_SEED_BT_OUTPUT, &buf[..REPORT36_LOGICAL_LEN - 4]);
    buf[REPORT36_LOGICAL_LEN - 4..REPORT36_LOGICAL_LEN].copy_from_slice(&crc.to_le_bytes());
}

/// Builds official Sony PS5 batched 2-frame Bluetooth audio+haptics Report `0x39` (547B native payload —
/// 0 wasted pad bytes on Windows `hidbth`, 21.333 ms / 46.875 pkt/s, halving BT radio packet rate vs `0x36`).
/// Wire layout:
/// `[0]=0x39`, `[1]=(seq<<4)`, `[2..10]=0x91 0x06 (0x7E/0x7F) <depth>x4 <audio_counter+=2>`,
/// `[10..12]=0xD2 0x40`, `[12..140]=2x64B haptics`, `[140..142]=(0xD3/0xD6) 0xC8`,
/// `[142..542]=2x200B Opus`, `[542]=0x00`, `[543..547]=CRC32(0xA2, buf[..543])`.
#[allow(clippy::too_many_arguments)]
pub fn build_report_39(
    buf: &mut [u8],
    seq: &mut u8,
    audio_counter: &mut u8,
    haptics0: &[u8; 64],
    haptics1: &[u8; 64],
    opus0: &[u8; 200],
    opus1: &[u8; 200],
    headset: bool,
    duplex_mic: bool,
    buffer_depth: u8,
) {
    assert!(buf.len() >= REPORT39_LOGICAL_LEN);
    buf.fill(0);
    let s = *seq;
    *seq = seq.wrapping_add(1);
    *audio_counter = audio_counter.wrapping_add(2);
    buf[0] = 0x39;
    buf[1] = (s & 0x0F) << 4;
    buf[2] = 0x91;
    buf[3] = 0x06;
    // Bit 7 MUST remain clear (7 audio sections = 0x7F); bit 0 enables mic duplex transport.
    buf[4] = if duplex_mic { 0x7F } else { 0x7E };
    let depth = buffer_depth.clamp(0x20, 0x80);
    buf[5..9].fill(depth);
    buf[9] = *audio_counter;
    buf[10] = 0xD2; // 0x12 | 0x40 (batch 2) | 0x80 (sized)
    buf[11] = 0x40; // 64 bytes per haptics frame -> 128 bytes total
    buf[12..76].copy_from_slice(haptics0);
    buf[76..140].copy_from_slice(haptics1);
    buf[140] = 0xC0 | if headset { 0x16 } else { 0x13 }; // 0xD6 headset / 0xD3 speaker
    buf[141] = 0xC8; // 200 bytes per Opus frame -> 400 bytes total
    buf[142..342].copy_from_slice(opus0);
    buf[342..542].copy_from_slice(opus1);
    let crc = crc32_with_prefix(CRC_SEED_BT_OUTPUT, &buf[..REPORT39_LOGICAL_LEN - 4]);
    buf[REPORT39_LOGICAL_LEN - 4..REPORT39_LOGICAL_LEN].copy_from_slice(&crc.to_le_bytes());
}

/// Pre-`InputFrame::parse` filter extracting `0xD4` wireless microphone Opus uplink packets from BT `0x31`.
/// Verifies 78-byte report size, non-gamepad low nibble, and IEEE CRC32(`0xA1`) so normal gamepad frames
/// (even when `LY == 0xD4`) and RF-corrupted frames never reach Opus decoding.
pub fn try_extract_bt_mic_packet(raw_bt_input: &[u8]) -> Option<&[u8]> {
    if raw_bt_input.len() != 78 || raw_bt_input[0] != 0x31 {
        return None;
    }
    if (raw_bt_input[1] & 0x0F) == 0x01 || raw_bt_input[3] != MIC_SUBPACKET_TAG {
        return None;
    }
    let expected = u32::from_le_bytes([
        raw_bt_input[74],
        raw_bt_input[75],
        raw_bt_input[76],
        raw_bt_input[77],
    ]);
    if expected != crc32_with_prefix(crate::protocol::CRC_SEED_BT_INPUT, &raw_bt_input[..74]) {
        return None;
    }
    Some(&raw_bt_input[3..74])
}

/// Perceptual mapping for Sony UAC speaker gain (`-100..0 dB`) -> `0..100%`.
pub fn map_host_speaker_db_to_pct(volume_db: f64) -> u8 {
    if volume_db.is_nan() || volume_db <= -96.0 {
        return 0;
    }
    if volume_db >= 0.0 {
        return 100;
    }
    ((10.0_f64.powf(volume_db / 40.0) * 100.0).round() as i32).clamp(1, 100) as u8
}

/// Linear mapping for Sony UAC microphone Feature Unit gain (`0..+48 dB`) -> `0..100%`.
pub fn map_host_mic_db_to_pct(volume_db: f64) -> u8 {
    if volume_db.is_nan() || volume_db <= 0.0 {
        return 0;
    }
    ((volume_db / 48.0 * 100.0).round() as i32).clamp(0, 100) as u8
}

/// Checks whether a WASAPI/UAC output mix format carries quadraphonic (4ch) DualSense haptic channels.
pub const fn is_quadraphonic_format(channels: u16, channel_mask: u32) -> bool {
    channels >= 4 && (channel_mask == 0 || (channel_mask & 0x33) == 0x33 || (channel_mask & 0x603) == 0x603)
}
