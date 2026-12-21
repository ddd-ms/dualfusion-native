//! DualSense / DualSense Edge USB (0x01/0x02) & Bluetooth (0x01/0x31) protocol codec.
//! Zero-heap-allocation hot paths with exact IEEE 802.3 CRC32 (0xA1 input / 0xA2 output).

pub const SONY_VID: u16 = 0x054C;
pub const DUALSENSE_PID: u16 = 0x0CE6;
pub const DUALSENSE_EDGE_PID: u16 = 0x0DF2;

pub const USB_INPUT_REPORT_LEN: usize = 64;
pub const USB_OUTPUT_REPORT_LEN: usize = 48;
pub const BT_FULL_REPORT_LEN: usize = 78;
pub const BT_SIMPLE_REPORT_MIN_LEN: usize = 10;

pub const CRC_SEED_BT_INPUT: u8 = 0xA1;
pub const CRC_SEED_BT_OUTPUT: u8 = 0xA2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerModel {
    DualSense,
    DualSenseEdge,
}

impl ControllerModel {
    pub const fn from_pid(pid: u16) -> Option<Self> {
        match pid {
            DUALSENSE_PID => Some(Self::DualSense),
            DUALSENSE_EDGE_PID => Some(Self::DualSenseEdge),
            _ => None,
        }
    }

    pub const fn pid(self) -> u16 {
        match self {
            Self::DualSense => DUALSENSE_PID,
            Self::DualSenseEdge => DUALSENSE_EDGE_PID,
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::DualSense => "DualSense",
            Self::DualSenseEdge => "DualSense Edge",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Usb,
    Bluetooth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OutputMode {
    Direct = 0,
    XInput = 1,
    Ds4 = 2,
    Ds5 = 3,
    Dse = 4,
    Keyboard = 5,
}

impl OutputMode {
    pub const ALL: [Self; 6] = [
        Self::Direct,
        Self::XInput,
        Self::Ds4,
        Self::Ds5,
        Self::Dse,
        Self::Keyboard,
    ];

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Direct),
            1 => Some(Self::XInput),
            2 => Some(Self::Ds4),
            3 => Some(Self::Ds5),
            4 => Some(Self::Dse),
            5 => Some(Self::Keyboard),
            _ => None,
        }
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Direct => "直连",
            Self::XInput => "XInput",
            Self::Ds4 => "DS4",
            Self::Ds5 => "DS5 满血",
            Self::Dse => "DSE 满血",
            Self::Keyboard => "键鼠",
        }
    }

    pub const fn is_virtual(self) -> bool {
        !matches!(self, Self::Direct | Self::Keyboard)
    }

    pub const fn supports_bt_composite(self) -> bool {
        matches!(self, Self::Ds5 | Self::Dse)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BtAudioRoute {
    Speaker = 0,
    Headphone = 1,
}

impl BtAudioRoute {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Headphone,
            _ => Self::Speaker,
        }
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Speaker => "手柄扬声器",
            Self::Headphone => "3.5mm 耳机",
        }
    }
}

/// Standard DualSense Bluetooth CRC32 with leading transport header byte (`0xA1` in / `0xA2` out).
pub fn crc32_with_prefix(prefix: u8, data: &[u8]) -> u32 {
    let mut c = u32::MAX;
    c = crc32_step(c, prefix);
    for &b in data {
        c = crc32_step(c, b);
    }
    !c
}

#[inline(always)]
fn crc32_step(mut c: u32, byte: u8) -> u32 {
    c ^= byte as u32;
    for _ in 0..8 {
        let mask = (c & 1).wrapping_neg();
        c = (c >> 1) ^ (0xEDB8_8320u32 & mask);
    }
    c
}

/// Button bit positions in `InputFrame::buttons`.
pub mod btn {
    pub const SQUARE: u32 = 1 << 0;
    pub const CROSS: u32 = 1 << 1;
    pub const CIRCLE: u32 = 1 << 2;
    pub const TRIANGLE: u32 = 1 << 3;
    pub const DPAD_UP: u32 = 1 << 4;
    pub const DPAD_DOWN: u32 = 1 << 5;
    pub const DPAD_LEFT: u32 = 1 << 6;
    pub const DPAD_RIGHT: u32 = 1 << 7;
    pub const CREATE: u32 = 1 << 8;
    pub const OPTIONS: u32 = 1 << 9;
    pub const L1: u32 = 1 << 10;
    pub const R1: u32 = 1 << 11;
    pub const L3: u32 = 1 << 12;
    pub const R3: u32 = 1 << 13;
    pub const L2: u32 = 1 << 14;
    pub const R2: u32 = 1 << 15;
    pub const PS: u32 = 1 << 16;
    pub const TOUCH_CLICK: u32 = 1 << 17;
    pub const MUTE: u32 = 1 << 18;
    pub const EDGE_FN_L: u32 = 1 << 19;
    pub const EDGE_FN_R: u32 = 1 << 20;
    pub const EDGE_PADDLE_L: u32 = 1 << 21;
    pub const EDGE_PADDLE_R: u32 = 1 << 22;
    pub const TOUCH_LEFT_CLICK: u32 = 1 << 23;
    pub const TOUCH_RIGHT_CLICK: u32 = 1 << 24;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchContact {
    pub id: u8,
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputFrame {
    pub lx: u8,
    pub ly: u8,
    pub rx: u8,
    pub ry: u8,
    pub lt: u8,
    pub rt: u8,
    pub buttons: u32,
    pub gyro_pitch: i16,
    pub gyro_yaw: i16,
    pub gyro_roll: i16,
    pub accel_x: i16,
    pub accel_y: i16,
    pub accel_z: i16,
    pub sensor_timestamp: u32,
    pub touch1: Option<TouchContact>,
    pub touch2: Option<TouchContact>,
    /// Battery percentage `0..=100`, or `None` if report does not carry battery telemetry.
    pub battery_pct: Option<u8>,
    pub charging: bool,
    pub full_report: bool,
    pub transport: Transport,
}

impl InputFrame {
    pub const fn held(&self, bit_index: u32) -> bool {
        (self.buttons & (1u32 << bit_index)) != 0
    }

    pub const fn contacts(&self) -> u8 {
        (self.touch1.is_some() as u8) + (self.touch2.is_some() as u8)
    }

    fn parse_contact(slot4: &[u8]) -> Option<TouchContact> {
        if slot4.len() < 4 || (slot4[0] & 0x80) != 0 {
            return None;
        }
        let x = (slot4[1] as u16) | (((slot4[2] & 0x0F) as u16) << 8);
        let y = ((slot4[2] >> 4) as u16) | ((slot4[3] as u16) << 4);
        if x > 1919 || y > 1079 {
            return None;
        }
        Some(TouchContact {
            id: slot4[0] & 0x7F,
            x,
            y,
        })
    }

    /// Parses DualSense / DualSense Edge USB 0x01 (64B), BT simple 0x01 (10B/78B), or BT full 0x31 (78B + CRC32).
    pub fn parse(raw: &[u8]) -> Option<Self> {
        if raw.len() < BT_SIMPLE_REPORT_MIN_LEN {
            return None;
        }
        let report_id = raw[0];
        if report_id != 0x01 && report_id != 0x31 {
            return None;
        }
        if report_id == 0x01
            && raw.len() != BT_SIMPLE_REPORT_MIN_LEN
            && raw.len() != USB_INPUT_REPORT_LEN
            && raw.len() != BT_FULL_REPORT_LEN
        {
            return None;
        }

        let is_bt = report_id == 0x31 || raw.len() != USB_INPUT_REPORT_LEN;
        let full = report_id == 0x31 || raw.len() == USB_INPUT_REPORT_LEN;

        if report_id == 0x31 {
            if raw.len() != BT_FULL_REPORT_LEN {
                return None;
            }
            // Standard BT 0x31 gamepad input has low nibble 0x01 (or 0x00 in synthetic frames).
            // Non-gamepad 0x31 sub-frames (e.g. 0xD4 wireless mic Opus uplink) MUST be rejected here.
            if (raw[1] & 0x0F) > 0x01 {
                return None;
            }
            let expected = u32::from_le_bytes([raw[74], raw[75], raw[76], raw[77]]);
            if expected != crc32_with_prefix(CRC_SEED_BT_INPUT, &raw[..74]) {
                return None;
            }
        }

        let body = if report_id == 0x31 { &raw[2..] } else { &raw[1..] };
        let f = body[if full { 7 } else { 4 }];
        let s = body[if full { 8 } else { 5 }];
        let t = body[if full { 9 } else { 6 }];

        let hat_bits: u32 = match f & 0x0F {
            0 => 16,
            1 => 144,
            2 => 128,
            3 => 160,
            4 => 32,
            5 => 96,
            6 => 64,
            7 => 80,
            _ => 0,
        };
        let mut buttons: u32 = ((f >> 4) as u32) | hat_bits;
        buttons |= (((s & 0x30) as u32) << 4)
            | (((s & 0x03) as u32) << 10)
            | (((s & 0xC0) as u32) << 6);

        // On BT simple report 0x01 (!full), byte t bits 2..7 are a 6-bit rolling packet counter —
        // never leak them into Mute (bit 18) or Edge paddles (bits 19..22)!
        if full {
            buttons |= (((t & 0x07) as u32) << 16) | (((t & 0xF0) as u32) << 15);
        } else {
            buttons |= ((t & 0x03) as u32) << 16;
        }

        let lt = body[if full { 4 } else { 7 }];
        let rt = body[if full { 5 } else { 8 }];
        if lt > 0 {
            buttons |= btn::L2;
        }
        if rt > 0 {
            buttons |= btn::R2;
        }

        let (touch1, touch2) = if full {
            (
                Self::parse_contact(&body[32..36]),
                Self::parse_contact(&body[36..40]),
            )
        } else {
            (None, None)
        };

        if (t & 0x02) != 0 {
            if let Some(c) = touch1 {
                buttons |= if c.x < 960 {
                    btn::TOUCH_LEFT_CLICK
                } else {
                    btn::TOUCH_RIGHT_CLICK
                };
            }
            if let Some(c) = touch2 {
                buttons |= if c.x < 960 {
                    btn::TOUCH_LEFT_CLICK
                } else {
                    btn::TOUCH_RIGHT_CLICK
                };
            }
        }

        let (gyro_pitch, gyro_yaw, gyro_roll, accel_x, accel_y, accel_z, sensor_timestamp, battery_pct, charging) =
            if full {
                let power = body[52];
                let status = power >> 4;
                let batt = match status {
                    0 | 1 => Some((((power & 0x0F) as u16) * 10 + 5).min(100) as u8),
                    2 => Some(100),
                    _ => None,
                };
                (
                    i16::from_le_bytes([body[15], body[16]]),
                    i16::from_le_bytes([body[17], body[18]]),
                    i16::from_le_bytes([body[19], body[20]]),
                    i16::from_le_bytes([body[21], body[22]]),
                    i16::from_le_bytes([body[23], body[24]]),
                    i16::from_le_bytes([body[25], body[26]]),
                    u32::from_le_bytes([body[27], body[28], body[29], body[30]]),
                    batt,
                    status == 1,
                )
            } else {
                (0, 0, 0, 0, 0, 0, 0, None, false)
            };

        Some(Self {
            lx: body[0],
            ly: body[1],
            rx: body[2],
            ry: body[3],
            lt,
            rt,
            buttons,
            gyro_pitch,
            gyro_yaw,
            gyro_roll,
            accel_x,
            accel_y,
            accel_z,
            sensor_timestamp,
            touch1,
            touch2,
            battery_pct,
            charging,
            full_report: full,
            transport: if is_bt { Transport::Bluetooth } else { Transport::Usb },
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerStyle {
    Off,
    Constant,
    Progressive,
    Pulse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerSetting {
    pub style: TriggerStyle,
    /// Starting zone percent `0..=90`.
    pub start: u8,
    /// Force strength `1..=100`.
    pub strength: u8,
    /// Vibration frequency `1..=40` Hz (used for `Pulse`).
    pub frequency: u8,
}

impl Default for TriggerSetting {
    fn default() -> Self {
        Self {
            style: TriggerStyle::Off,
            start: 20,
            strength: 35,
            frequency: 15,
        }
    }
}

impl TriggerSetting {
    pub const fn is_valid(&self) -> bool {
        self.start <= 90 && self.strength >= 1 && self.strength <= 100 && self.frequency >= 1 && self.frequency <= 40
    }

    pub fn encode(&self, effect: &mut [u8; 11]) {
        effect.fill(0);
        if !self.is_valid() || self.style == TriggerStyle::Off {
            effect[0] = 0x05;
            return;
        }
        let first = (self.start / 10) as usize;
        let mut mask: u16 = 0;
        let mut forces: u32 = 0;
        for zone in first..10 {
            mask |= 1u16 << zone;
            let strength = if self.style == TriggerStyle::Progressive {
                (self.strength as usize) * (zone - first + 1) / (10 - first)
            } else {
                self.strength as usize
            };
            let step = ((strength * 8 + 50) / 100).clamp(1, 8) as u32;
            forces |= (step - 1) << (zone * 3);
        }
        effect[0] = match self.style {
            TriggerStyle::Pulse => 0x26,
            _ => 0x21,
        };
        effect[1..3].copy_from_slice(&mask.to_le_bytes());
        effect[3..7].copy_from_slice(&forces.to_le_bytes());
        if self.style == TriggerStyle::Pulse {
            effect[9] = self.frequency;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerPair {
    pub enabled: bool,
    pub left: TriggerSetting,
    pub right: TriggerSetting,
}

impl Default for TriggerPair {
    fn default() -> Self {
        Self {
            enabled: false,
            left: TriggerSetting::default(),
            right: TriggerSetting::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputOptions {
    pub rumble_pct: u8,
    pub resistance: u8,
    pub light_preset: u8,
    pub adaptive: Option<TriggerPair>,
}

impl Default for OutputOptions {
    fn default() -> Self {
        Self {
            rumble_pct: 80,
            resistance: 0,
            light_preset: 1,
            adaptive: None,
        }
    }
}

/// Builds a 48-byte USB `0x02` or 78-byte Bluetooth `0x31` DualSense output report.
pub fn write_output_report(
    dst: &mut [u8],
    bt: bool,
    seq: u8,
    opts: &OutputOptions,
    motors: u16,
    set_light: bool,
    set_triggers: bool,
    set_vibration: bool,
    set_mic_led: bool,
    mic_muted: bool,
) -> usize {
    let len = if bt { BT_FULL_REPORT_LEN } else { USB_OUTPUT_REPORT_LEN };
    assert!(dst.len() >= len);
    dst[..len].fill(0);
    dst[0] = if bt { 0x31 } else { 0x02 };
    if bt {
        dst[1] = (seq & 0x0F) << 4;
        dst[2] = 0x10;
    }
    let body_offset = if bt { 3 } else { 1 };
    let b = &mut dst[body_offset..body_offset + 47];

    if set_vibration {
        b[0] |= 0x03;
        let scale = opts.rumble_pct.min(100) as u16;
        b[2] = (((motors & 0xFF) * scale) / 100) as u8;
        b[3] = ((((motors >> 8) & 0xFF) * scale) / 100) as u8;
    }
    if set_triggers {
        b[0] |= 0x0C;
        if let Some(pair) = opts.adaptive.filter(|p| p.enabled) {
            let mut r_enc = [0u8; 11];
            let mut l_enc = [0u8; 11];
            pair.right.encode(&mut r_enc);
            pair.left.encode(&mut l_enc);
            b[10..21].copy_from_slice(&r_enc);
            b[21..32].copy_from_slice(&l_enc);
        } else {
            let mode = if opts.resistance == 0 { 0x05 } else { 0x01 };
            b[10] = mode;
            b[21] = mode;
            b[11] = 48;
            b[22] = 48;
            let force = opts.resistance.saturating_mul(60);
            b[12] = force;
            b[23] = force;
        }
    }
    if set_mic_led {
        b[1] |= 0x01;
        b[8] = if mic_muted { 1 } else { 0 };
    }
    if set_light {
        if opts.light_preset == 0 {
            b[1] |= 0x08;
        } else {
            b[1] |= 0x04;
            let (r, g, bl) = match opts.light_preset {
                1 => (26, 110, 255),
                2 => (8, 190, 130),
                3 => (152, 55, 235),
                4 => (255, 65, 12),
                _ => (0, 0, 0),
            };
            b[44] = r;
            b[45] = g;
            b[46] = bl;
        }
    }

    if bt {
        let crc = crc32_with_prefix(CRC_SEED_BT_OUTPUT, &dst[..74]);
        dst[74..78].copy_from_slice(&crc.to_le_bytes());
    }
    len
}

pub fn make_mic_led_report(bt: bool, seq: u8, muted: bool) -> Vec<u8> {
    let len = if bt { BT_FULL_REPORT_LEN } else { USB_OUTPUT_REPORT_LEN };
    let mut out = vec![0u8; len];
    write_output_report(
        &mut out,
        bt,
        seq,
        &OutputOptions::default(),
        0,
        false,
        false,
        false,
        true,
        muted,
    );
    out
}

pub fn write_usb_state_02(dst48: &mut [u8; USB_OUTPUT_REPORT_LEN], body47: &[u8]) {
    dst48.fill(0);
    dst48[0] = 0x02;
    let n = body47.len().min(47);
    dst48[1..1 + n].copy_from_slice(&body47[..n]);
}

pub fn write_bt_state_31(dst78: &mut [u8; BT_FULL_REPORT_LEN], seq: u8, body47: &[u8]) {
    dst78.fill(0);
    dst78[0] = 0x31;
    dst78[1] = (seq & 0x0F) << 4;
    dst78[2] = 0x10;
    let n = body47.len().min(47);
    dst78[3..3 + n].copy_from_slice(&body47[..n]);
    let crc = crc32_with_prefix(CRC_SEED_BT_OUTPUT, &dst78[..74]);
    dst78[74..78].copy_from_slice(&crc.to_le_bytes());
}

/// Prepares a 47-byte common state body from a game's USB `0x02` output report for BT passthrough.
/// Preserves native adaptive triggers, RGB lightbar, and player LEDs while keeping BT audio/haptics/trigger power intact.
pub fn prepare_bt_passthrough_body47(
    dst47: &mut [u8; 47],
    usb_body47: &[u8],
    rumble_pct: u8,
    voice_coil_active: bool,
    preserve_mic: bool,
) {
    dst47.fill(0);
    let n = usb_body47.len().min(47);
    dst47[..n].copy_from_slice(&usb_body47[..n]);

    if (dst47[0] & 0x03) != 0 {
        let scale = rumble_pct.min(100) as u16;
        dst47[2] = ((dst47[2] as u16 * scale) / 100) as u8;
        dst47[3] = ((dst47[3] as u16 * scale) / 100) as u8;
        if voice_coil_active && dst47[2] == 0 && dst47[3] == 0 {
            dst47[0] &= !0x03;
        }
    }
    if voice_coil_active {
        dst47[0] &= !0xF0;
        dst47[1] |= 0x40;
        dst47[36] = 0x00;
    }
    if preserve_mic && (dst47[1] & 0x02) != 0 {
        dst47[9] &= !0x10;
    }
}

/// Prepares a 47-byte Bluetooth DSP voice-coil & audio routing activation body.
/// Keeps classic rumble OFF (`valid_flag0` bits 0..1 = 0) while setting audio volumes, routing,
/// speaker +6 dB preamp, internal haptics LPF, and 100% motor/trigger power (`motor_power_reduction = 0`).
pub fn fill_bt_voice_coil_init_body(
    b: &mut [u8; 47],
    route: BtAudioRoute,
    speaker_vol_pct: i32,
    mic_muted: bool,
    mic_vol_pct: u8,
) {
    b.fill(0);
    b[0] = 0x10 | 0x20 | 0x40 | 0x80;
    b[1] = 0x01 | 0x02 | 0x40 | 0x80;
    let vol = if speaker_vol_pct < 0 {
        85
    } else {
        speaker_vol_pct.clamp(0, 100) as u32
    };
    b[4] = if route == BtAudioRoute::Headphone {
        ((vol * 0x7F) / 100) as u8
    } else {
        0
    };
    b[5] = if route == BtAudioRoute::Speaker && vol > 0 {
        (0x3D + ((0x64 - 0x3D) * vol) / 100) as u8
    } else {
        0
    };
    let m_vol = if mic_muted { 0.0 } else { mic_vol_pct.min(100) as f64 };
    b[6] = if m_vol > 0.0 {
        ((m_vol * 64.0 / 100.0).round() as i32).clamp(1, 0x40) as u8
    } else {
        0
    };
    b[7] = match route {
        BtAudioRoute::Speaker => 0x39,
        BtAudioRoute::Headphone => 0x08,
    };
    b[8] = if mic_muted { 1 } else { 0 };
    b[9] = if mic_muted { 0x10 } else { 0x00 };
    b[36] = 0x00;
    b[37] = 0x02; // Speaker preamp +6 dB
    b[38] = 0x02; // Enable internal haptics low-pass filter
}

pub fn make_bt_passthrough_31(
    seq: u8,
    usb_body47: &[u8],
    rumble_pct: u8,
    voice_coil_active: bool,
    preserve_mic: bool,
) -> [u8; BT_FULL_REPORT_LEN] {
    let mut body47 = [0u8; 47];
    prepare_bt_passthrough_body47(
        &mut body47,
        usb_body47,
        rumble_pct,
        voice_coil_active,
        preserve_mic,
    );
    let mut out = [0u8; BT_FULL_REPORT_LEN];
    write_bt_state_31(&mut out, seq, &body47);
    out
}

pub fn make_bt_voice_coil_init_31(
    seq: u8,
    route: BtAudioRoute,
    speaker_vol_pct: i32,
    mic_muted: bool,
    mic_vol_pct: u8,
) -> [u8; BT_FULL_REPORT_LEN] {
    let mut body47 = [0u8; 47];
    fill_bt_voice_coil_init_body(&mut body47, route, speaker_vol_pct, mic_muted, mic_vol_pct);
    let mut out = [0u8; BT_FULL_REPORT_LEN];
    write_bt_state_31(&mut out, seq, &body47);
    out
}

/// Losslessly merges an incoming 47-byte common state body into an accumulated pending body
/// so back-to-back USB `0x02` packets (e.g., adaptive trigger followed by LED/rumble) never drop triggers.
pub fn merge_state_body47(target47: &mut [u8; 47], incoming: &[u8]) {
    if incoming.len() < 4 {
        return;
    }
    let f0 = incoming[0];
    let f1 = incoming[1];
    let f2 = if incoming.len() > 38 { incoming[38] } else { 0 };
    target47[0] |= f0;
    target47[1] |= f1;
    target47[38] |= f2;

    if (f0 & 0x03) != 0 {
        target47[2] = incoming[2];
        target47[3] = incoming[3];
    }
    if (f0 & 0x04) != 0 && incoming.len() >= 21 {
        target47[10..21].copy_from_slice(&incoming[10..21]);
    }
    if (f0 & 0x08) != 0 && incoming.len() >= 32 {
        target47[21..32].copy_from_slice(&incoming[21..32]);
    }
    if (f0 & 0x10) != 0 && incoming.len() > 4 {
        target47[4] = incoming[4];
    }
    if (f0 & 0x20) != 0 && incoming.len() > 5 {
        target47[5] = incoming[5];
    }
    if (f0 & 0x40) != 0 && incoming.len() > 6 {
        target47[6] = incoming[6];
    }
    if (f0 & 0x80) != 0 && incoming.len() > 7 {
        target47[7] = incoming[7];
    }
    if (f1 & 0x01) != 0 && incoming.len() > 8 {
        target47[8] = incoming[8];
    }
    if (f1 & 0x02) != 0 && incoming.len() > 9 {
        target47[9] = incoming[9];
    }
    if (f1 & 0x04) != 0 && incoming.len() >= 47 {
        target47[44..47].copy_from_slice(&incoming[44..47]);
    }
    if (f1 & 0x10) != 0 && incoming.len() > 43 {
        target47[43] = incoming[43];
    }
    if (f1 & 0x40) != 0 && incoming.len() > 36 {
        target47[36] = incoming[36];
    }
    if (f1 & 0x80) != 0 && incoming.len() > 37 {
        target47[37] = incoming[37];
    }
    if (f2 & 0x02) != 0 && incoming.len() > 42 {
        target47[41] = incoming[41];
        target47[42] = incoming[42];
    }
}

/// Converts a raw physical USB (64B) or BT full (78B) DualSense input report into a 63-byte
/// USB HID body suitable for forwarding through a virtual composite DualSense endpoint.
pub fn strip_to_usb_input_body63(raw: &[u8], sequence: u8, edge: bool) -> Option<[u8; 63]> {
    let mut dst = [0u8; 63];
    if raw.len() == USB_INPUT_REPORT_LEN && raw[0] == 0x01 {
        dst.copy_from_slice(&raw[1..64]);
    } else if raw.len() == BT_FULL_REPORT_LEN && raw[0] == 0x31 {
        dst.copy_from_slice(&raw[2..65]);
    } else {
        return None;
    }
    dst[6] = sequence;
    if !edge {
        dst[9] &= 0x07;
    }
    dst[10] = 0;
    Some(dst)
}
