//! DualFusion Native Core Library
//!
//! Zero-GC, zero-.NET native Rust core for DualSense / DualSense Edge USB & Bluetooth
//! full-featured connectivity on Windows 10/11 x64.

pub mod bluetooth;
pub mod config;
pub mod dsp;
pub mod hid;
pub mod hidhide;
pub mod opus;
pub mod pacer;
pub mod protocol;
pub mod service;
pub mod usbip;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::bluetooth::{
        is_dualsense_bt_name, BluetoothEnvironment, BtOnboardingFsm, OnboardingStep,
        PairedDualSenseInfo,
    };
    use crate::config::AppConfig;
    use crate::dsp::{
        build_report_32, build_report_33_with_state, build_report_36, demux_usb_pcm_into_rings,
        downsample_haptics_512_to_32, is_quadraphonic_format, map_host_mic_db_to_pct,
        map_host_speaker_db_to_pct, resample_512_to_480, try_extract_bt_mic_packet, BiquadState,
        StereoRingBuffer, DEFAULT_HAPTICS_BUFFER_DEPTH, MIC_SUBPACKET_TAG, MIN_AUDIO_BUFFER_DEPTH,
        OPUS_INPUT_FRAMES, REPORT32_LOGICAL_LEN, REPORT33_LOGICAL_LEN, REPORT36_LOGICAL_LEN,
        TICK_INPUT_FRAMES, WINDOWS_BT_OUTPUT_PAD_LEN,
    };
    use crate::hid::{instance_id_from_hid_path, is_virtual_bus_id, normalize_device_path};
    use crate::hidhide::{decode_multi_sz, encode_multi_sz, HideChange};
    use crate::opus::{MockOpusCodec, OpusFrameEncoder};
    use crate::pacer::{BluetoothPacer, BtOutputSink, HighResTimer, MicUplinkSink, PacerConfig};
    use crate::protocol::{
        btn, crc32_with_prefix, fill_bt_voice_coil_init_body, make_bt_passthrough_31,
        make_bt_voice_coil_init_31, make_mic_led_report, merge_state_body47,
        prepare_bt_passthrough_body47, strip_to_usb_input_body63, write_output_report,
        BtAudioRoute, ControllerModel, InputFrame, OutputMode, OutputOptions, Transport,
        TriggerPair, TriggerSetting, TriggerStyle, BT_FULL_REPORT_LEN, CRC_SEED_BT_INPUT,
        CRC_SEED_BT_OUTPUT, USB_INPUT_REPORT_LEN, USB_OUTPUT_REPORT_LEN,
    };
    use crate::service::ServiceCommand;
    use crate::usbip::{
        CompositeDeviceIdentity, UsbipHeaderBasic, UsbipOpHeader, OP_REQ_IMPORT, USBIP_CMD_SUBMIT,
        USBIP_DIR_OUT, USBIP_PROTOCOL_VERSION,
    };

    #[test]
    fn crc32_matches_ieee_standard_vector() {
        assert_eq!(crc32_with_prefix(b'1', b"23456789"), 0xCBF4_3926);
    }

    #[test]
    fn parse_usb_and_bt_full_0x31_input_reports() {
        let mut usb = [0u8; USB_INPUT_REPORT_LEN];
        usb[0] = 0x01;
        usb[1] = 128;
        usb[2] = 128;
        usb[3] = 128;
        usb[4] = 128;
        usb[5] = 255; // LT
        usb[6] = 120; // RT
        usb[8] = 0x21; // Cross + Dpad NE
        usb[9] = 0x11; // L1 + Create
        usb[10] = 0xC3; // PS + TouchClick + Edge paddles L/R
        // Touch 1: id=3, x=411, y=941
        usb[33] = 3;
        usb[34] = (411 & 0xFF) as u8;
        usb[35] = (((411 >> 8) & 0x0F) | ((941 & 0x0F) << 4)) as u8;
        usb[36] = (941 >> 4) as u8;
        // Touch 2: id=127, x=1901, y=1033
        usb[37] = 127;
        usb[38] = (1901 & 0xFF) as u8;
        usb[39] = (((1901 >> 8) & 0x0F) | ((1033 & 0x0F) << 4)) as u8;
        usb[40] = (1033 >> 4) as u8;
        // IMU + 3MHz SensorTimestamp
        usb[16..18].copy_from_slice(&(-123i16).to_le_bytes()); // pitch
        usb[20..22].copy_from_slice(&(-321i16).to_le_bytes()); // roll
        usb[26..28].copy_from_slice(&(8192i16).to_le_bytes()); // accel_z
        usb[28..32].copy_from_slice(&3_000_000u32.to_le_bytes());
        // Battery: charging (status=1), level=7 => 75%
        usb[53] = 0x17;

        let f_usb = InputFrame::parse(&usb).expect("USB 64B parse must succeed");
        assert_eq!(f_usb.transport, Transport::Usb);
        assert!(f_usb.full_report);
        assert_eq!(f_usb.lt, 255);
        assert_eq!(f_usb.rt, 120);
        assert_ne!(f_usb.buttons & btn::CROSS, 0);
        assert_ne!(f_usb.buttons & btn::L1, 0);
        assert_ne!(f_usb.buttons & btn::CREATE, 0);
        assert_ne!(f_usb.buttons & btn::PS, 0);
        assert_ne!(f_usb.buttons & btn::TOUCH_CLICK, 0);
        assert_ne!(f_usb.buttons & btn::EDGE_PADDLE_L, 0);
        assert_ne!(f_usb.buttons & btn::EDGE_PADDLE_R, 0);
        assert_ne!(f_usb.buttons & btn::TOUCH_LEFT_CLICK, 0);
        assert_ne!(f_usb.buttons & btn::TOUCH_RIGHT_CLICK, 0);
        assert_eq!(f_usb.contacts(), 2);
        assert_eq!(f_usb.touch1.unwrap().x, 411);
        assert_eq!(f_usb.touch2.unwrap().y, 1033);
        assert_eq!(f_usb.gyro_pitch, -123);
        assert_eq!(f_usb.gyro_roll, -321);
        assert_eq!(f_usb.accel_z, 8192);
        assert_eq!(f_usb.sensor_timestamp, 3_000_000);
        assert_eq!(f_usb.battery_pct, Some(75));
        assert!(f_usb.charging);

        // Mirror into BT 0x31 report with valid CRC32(0xA1)
        let mut bt = [0u8; BT_FULL_REPORT_LEN];
        bt[0] = 0x31;
        bt[1] = 0x31; // high nibble rolling seq, low nibble 0x01 gamepad
        bt[2..65].copy_from_slice(&usb[1..64]);
        let crc = crc32_with_prefix(CRC_SEED_BT_INPUT, &bt[..74]);
        bt[74..78].copy_from_slice(&crc.to_le_bytes());

        let f_bt = InputFrame::parse(&bt).expect("BT 0x31 parse must succeed");
        assert_eq!(f_bt.transport, Transport::Bluetooth);
        assert!(f_bt.full_report);
        assert_eq!(f_bt.buttons, f_usb.buttons);
        assert_eq!(f_bt.touch1, f_usb.touch1);
        assert_eq!(f_bt.battery_pct, Some(75));

        // Corrupt CRC must be rejected
        bt[20] ^= 0x01;
        assert!(InputFrame::parse(&bt).is_none());

        // Short packet rejected
        assert!(InputFrame::parse(&usb[..5]).is_none());

        // Strip BT 0x31 -> USB 63B body drops Edge bits when edge=false
        let mut bt_good = bt;
        bt_good[20] ^= 0x01;
        let usb_body_ds5 = strip_to_usb_input_body63(&bt_good, 42, false).unwrap();
        assert_eq!(usb_body_ds5[6], 42);
        assert_eq!(usb_body_ds5[9] & 0xF0, 0);
        let usb_body_dse = strip_to_usb_input_body63(&bt_good, 42, true).unwrap();
        assert_eq!(usb_body_dse[9] & 0xC0, 0xC0);
    }

    #[test]
    fn bt_simple_0x01_rolling_counter_never_leaks_mute_or_edge() {
        let mut bt = [0u8; BT_FULL_REPORT_LEN];
        bt[0] = 0x01;
        bt[5] = 0x28; // Cross + neutral hat
        bt[8] = 187;  // LT
        for step in 0u8..64 {
            bt[7] = (step << 2) | if step == 32 { 0x03 } else { 0x00 };
            let f = InputFrame::parse(&bt).expect("BT simple 0x01 must parse");
            assert_eq!(f.transport, Transport::Bluetooth);
            assert!(!f.full_report);
            assert_eq!(f.lt, 187);
            assert_eq!(f.buttons & btn::MUTE, 0, "rolling counter must not leak Mute");
            assert_eq!(f.buttons & btn::EDGE_PADDLE_L, 0);
            assert_eq!(f.buttons & btn::EDGE_PADDLE_R, 0);
            if step == 32 {
                assert_ne!(f.buttons & btn::PS, 0);
                assert_ne!(f.buttons & btn::TOUCH_CLICK, 0);
            } else {
                assert_eq!(f.buttons & (btn::PS | btn::TOUCH_CLICK), 0);
            }
        }
        // 10-byte minimal BT simple report also accepted
        assert!(InputFrame::parse(&bt[..10]).is_some());
    }

    #[test]
    fn output_reports_triggers_mic_led_passthrough_and_voice_coil_init() {
        let pair = TriggerPair {
            enabled: true,
            left: TriggerSetting {
                style: TriggerStyle::Progressive,
                start: 20,
                strength: 100,
                frequency: 15,
            },
            right: TriggerSetting {
                style: TriggerStyle::Pulse,
                start: 50,
                strength: 60,
                frequency: 17,
            },
        };
        let opts = OutputOptions {
            rumble_pct: 100,
            resistance: 2,
            light_preset: 1,
            adaptive: Some(pair),
        };
        let mut usb_out = [0u8; USB_OUTPUT_REPORT_LEN];
        let mut bt_out = [0u8; BT_FULL_REPORT_LEN];
        assert_eq!(
            write_output_report(&mut usb_out, false, 0, &opts, 0x7500, false, true, true, false, false),
            48
        );
        assert_eq!(usb_out[11], 0x26); // Right pulse
        assert_eq!(usb_out[12], 224);
        assert_eq!(usb_out[13], 3);
        assert_eq!(usb_out[20], 17);
        assert_eq!(usb_out[22], 0x21); // Left progressive
        assert_eq!(usb_out[23], 252);
        assert_eq!(usb_out[24], 3);
        assert_eq!(usb_out[3], 0);
        assert_eq!(usb_out[4], 117);

        assert_eq!(
            write_output_report(&mut bt_out, true, 2, &opts, 0x7500, false, true, true, false, false),
            78
        );
        assert_eq!(&bt_out[3..50], &usb_out[1..48]);
        assert_eq!(
            u32::from_le_bytes(bt_out[74..78].try_into().unwrap()),
            crc32_with_prefix(CRC_SEED_BT_OUTPUT, &bt_out[..74])
        );

        let mic_bt = make_mic_led_report(true, 3, true);
        assert_eq!(mic_bt[0], 0x31);
        assert_eq!(mic_bt[1], 0x30);
        assert_eq!(mic_bt[4] & 1, 1);
        assert_eq!(mic_bt[11], 1);

        // 0x02 passthrough -> 0x31 with scaled rumble, preserved triggers/RGB, and valid CRC32
        let mut usb47 = [0u8; 47];
        usb47[0] = 0x0F;
        usb47[2] = 200;
        usb47[3] = 100;
        usb47[10] = 0x26;
        usb47[21] = 0x21;
        usb47[44] = 0x11;
        usb47[45] = 0x22;
        usb47[46] = 0x33;
        let pt = make_bt_passthrough_31(5, &usb47, 50, false, false);
        assert_eq!(pt[0], 0x31);
        assert_eq!(pt[1], 0x50);
        assert_eq!(pt[5], 100);
        assert_eq!(pt[6], 50);
        assert_eq!(pt[13], 0x26);
        assert_eq!(pt[24], 0x21);
        assert_eq!(pt[47..50], [0x11, 0x22, 0x33]);
        assert_eq!(
            u32::from_le_bytes(pt[74..78].try_into().unwrap()),
            crc32_with_prefix(CRC_SEED_BT_OUTPUT, &pt[..74])
        );

        // Voice-coil init keeps classic rumble OFF and sets audio/mic/preamp flags
        let vc = make_bt_voice_coil_init_31(3, BtAudioRoute::Speaker, 80, false, 100);
        assert_eq!(vc[3] & 0x03, 0);
        assert_eq!(vc[3] & 0xF0, 0xF0);
        assert_eq!(vc[4] & 0xC3, 0xC3);
        assert!(vc[8] >= 0x3D);
        assert_eq!(vc[9], 0x40);
        assert_eq!(vc[10], 0x39);
        assert_eq!(vc[12], 0x00);

        // Lossless merge preserves both adaptive triggers and subsequent LED update in same tick
        let mut trig = [0u8; 47];
        trig[0] = 0x0D;
        trig[10] = 0x26;
        trig[21] = 0x21;
        let mut prep = [0u8; 47];
        prepare_bt_passthrough_body47(&mut prep, &trig, 80, true, true);
        assert_eq!(prep[0] & 0x03, 0);
        assert_eq!(prep[0] & 0x0C, 0x0C);
        assert_ne!(prep[1] & 0x40, 0);
        assert_eq!(prep[36], 0);

        let mut led = [0u8; 47];
        led[1] = 0x04;
        led[44] = 0x10;
        led[45] = 0x20;
        led[46] = 0x30;
        let mut merged = [0u8; 47];
        merge_state_body47(&mut merged, &prep);
        merge_state_body47(&mut merged, &led);
        assert_eq!(merged[0] & 0x0C, 0x0C);
        assert_eq!(merged[10], 0x26);
        assert_eq!(merged[21], 0x21);
        assert_eq!(merged[44..47], [0x10, 0x20, 0x30]);

        let mut vc_body = [0u8; 47];
        fill_bt_voice_coil_init_body(&mut vc_body, BtAudioRoute::Headphone, 50, true, 80);
        assert_eq!(vc_body[7], 0x08);
        assert_eq!(vc_body[8], 1);
        assert_eq!(vc_body[9], 0x10);
    }

    #[test]
    fn dsp_lpf_decimation_resampler_quad_demux_and_0x32_0x33_0x36_0xd4() {
        // 4ch 48 kHz 16-bit LE PCM: ch0/ch1 = 440 Hz speaker, ch2/ch3 = 180 Hz haptics
        let mut quad_bytes = vec![0u8; TICK_INPUT_FRAMES * 8];
        for i in 0..TICK_INPUT_FRAMES {
            let aud = ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / 48_000.0).sin() * 20000.0) as i16;
            let hap = ((2.0 * std::f64::consts::PI * 180.0 * i as f64 / 48_000.0).sin() * 24000.0) as i16;
            let off = i * 8;
            quad_bytes[off..off + 2].copy_from_slice(&aud.to_le_bytes());
            quad_bytes[off + 2..off + 4].copy_from_slice(&aud.to_le_bytes());
            quad_bytes[off + 4..off + 6].copy_from_slice(&hap.to_le_bytes());
            quad_bytes[off + 6..off + 8].copy_from_slice(&(-hap).to_le_bytes());
        }

        let aud_ring = StereoRingBuffer::<2048>::new();
        let hap_ring = StereoRingBuffer::<2048>::new();
        let m = demux_usb_pcm_into_rings(&quad_bytes, 4, &aud_ring, &hap_ring);
        assert_eq!(m.frames, TICK_INPUT_FRAMES);
        assert!(m.audio_peak_pct >= 55);
        assert!(m.haptic_peak_pct >= 70);

        let mut hap512 = vec![0i16; TICK_INPUT_FRAMES * 2];
        let mut aud512 = vec![0i16; TICK_INPUT_FRAMES * 2];
        assert!(hap_ring.pop_frames(&mut hap512, TICK_INPUT_FRAMES));
        assert!(aud_ring.pop_frames(&mut aud512, TICK_INPUT_FRAMES));

        // Butterworth LPF passes 180 Hz haptics cleanly while strongly attenuating 12 kHz aliasing noise
        let mut hap64 = [0u8; 64];
        let mut st_l = BiquadState::default();
        let mut st_r = BiquadState::default();
        assert!(downsample_haptics_512_to_32(&hap512, &mut hap64, 1.0, &mut st_l, &mut st_r));
        let max_low_freq = hap64.iter().map(|&b| (b as i8).unsigned_abs()).max().unwrap();
        assert!(max_low_freq > 50, "180 Hz signal should pass LPF cleanly (max={max_low_freq})");

        let mut hf_noise = vec![0i16; TICK_INPUT_FRAMES * 2];
        for i in 0..TICK_INPUT_FRAMES {
            let v = ((2.0 * std::f64::consts::PI * 12_000.0 * i as f64 / 48_000.0).sin() * 24000.0) as i16;
            hf_noise[i * 2] = v;
            hf_noise[i * 2 + 1] = v;
        }
        let mut hf_out = [0u8; 64];
        let (mut hf_l, mut hf_r) = (BiquadState::default(), BiquadState::default());
        let _ = downsample_haptics_512_to_32(&hf_noise, &mut hf_out, 1.0, &mut hf_l, &mut hf_r);
        let max_hf = hf_out.iter().map(|&b| (b as i8).unsigned_abs()).max().unwrap();
        assert!(max_hf < 5, "12 kHz signal must be strongly attenuated by 1150 Hz LPF (max={max_hf})");

        // 512 -> 480 clock-ratio resampler + MockOpusCodec 200B frame
        let mut aud480 = vec![0i16; OPUS_INPUT_FRAMES * 2];
        assert!(resample_512_to_480(&aud512, &mut aud480, 0.85));
        let mut enc = MockOpusCodec::new();
        let mut opus200 = [0u8; 200];
        assert_eq!(enc.encode_48k_stereo_10ms(&aud480, &mut opus200), 200);

        // Report 0x32, 0x33, 0x36 packet builders with valid CRC32
        let mut seq = 7u8;
        let mut pkt = vec![0u8; WINDOWS_BT_OUTPUT_PAD_LEN];
        build_report_32(&mut pkt, &mut seq, &hap64, false, DEFAULT_HAPTICS_BUFFER_DEPTH);
        assert_eq!(pkt[0], 0x32);
        assert_eq!(pkt[1], 0x70);
        assert_eq!(pkt[4], 0xFE);
        assert_eq!(pkt[9], DEFAULT_HAPTICS_BUFFER_DEPTH);
        assert_eq!(pkt[11], 0x92);
        assert_eq!(
            u32::from_le_bytes(pkt[REPORT32_LOGICAL_LEN - 4..REPORT32_LOGICAL_LEN].try_into().unwrap()),
            crc32_with_prefix(CRC_SEED_BT_OUTPUT, &pkt[..REPORT32_LOGICAL_LEN - 4])
        );

        let mut st47 = [0u8; 47];
        st47[0] = 0x0C;
        st47[10] = 0x26;
        build_report_33_with_state(&mut pkt, &mut seq, &st47, &hap64, false, DEFAULT_HAPTICS_BUFFER_DEPTH);
        assert_eq!(pkt[0], 0x33);
        assert_eq!(pkt[11], 0x90);
        assert_eq!(pkt[12], 0x3F);
        assert_eq!(pkt[23], 0x26);
        assert_eq!(pkt[76], 0x92);
        assert_eq!(
            u32::from_le_bytes(pkt[REPORT33_LOGICAL_LEN - 4..REPORT33_LOGICAL_LEN].try_into().unwrap()),
            crc32_with_prefix(CRC_SEED_BT_OUTPUT, &pkt[..REPORT33_LOGICAL_LEN - 4])
        );

        build_report_36(
            &mut pkt,
            &mut seq,
            &hap64,
            &opus200,
            true,
            true,
            MIN_AUDIO_BUFFER_DEPTH,
            Some(&st47),
        );
        assert_eq!(pkt[0], 0x36);
        assert_eq!(pkt[4], 0xFF);
        assert_eq!(pkt[11], 0x90);
        assert_eq!(pkt[76], 0x92);
        assert_eq!(pkt[142], 0x96); // headset route 0x80 | 0x16
        assert_eq!(pkt[143], 0xC8);
        assert_eq!(
            u32::from_le_bytes(pkt[REPORT36_LOGICAL_LEN - 4..REPORT36_LOGICAL_LEN].try_into().unwrap()),
            crc32_with_prefix(CRC_SEED_BT_OUTPUT, &pkt[..REPORT36_LOGICAL_LEN - 4])
        );

        // 0xD4 mic extraction & false-positive guard when gamepad LY == 0xD4
        let mut mic_raw = [0u8; 78];
        mic_raw[0] = 0x31;
        mic_raw[1] = 0x10;
        mic_raw[2] = 0x47;
        mic_raw[3] = MIC_SUBPACKET_TAG;
        mic_raw[4] = 0xFF;
        mic_raw[5] = 0xFE;
        let extracted = try_extract_bt_mic_packet(&mic_raw).expect("0xD4 packet must extract");
        assert_eq!(extracted.len(), 71);
        assert_eq!(extracted[0], MIC_SUBPACKET_TAG);

        let mut gp_with_ly_d4 = [0u8; 78];
        gp_with_ly_d4[0] = 0x31;
        gp_with_ly_d4[1] = 0x01;
        gp_with_ly_d4[3] = MIC_SUBPACKET_TAG;
        gp_with_ly_d4[4] = 0x80;
        gp_with_ly_d4[5] = 0x80;
        assert!(try_extract_bt_mic_packet(&gp_with_ly_d4).is_none());

        assert_eq!(map_host_speaker_db_to_pct(0.0), 100);
        assert_eq!(map_host_speaker_db_to_pct(-100.0), 0);
        assert!((45..=55).contains(&map_host_speaker_db_to_pct(-12.0)));
        assert_eq!(map_host_mic_db_to_pct(24.0), 50);
        assert_eq!(map_host_mic_db_to_pct(48.0), 100);
        assert!(is_quadraphonic_format(4, 0x33));
        assert!(!is_quadraphonic_format(2, 0x03));
    }

    #[test]
    fn high_res_pacer_emits_real_0x31_0x32_0x36_and_decodes_0xd4_mic() {
        let timer = HighResTimer::new().expect("Win32 CreateWaitableTimerExW must succeed");
        assert!(timer.arm_relative_ms(1.0));

        struct VecSink(Arc<Mutex<Vec<Vec<u8>>>>);
        impl BtOutputSink for VecSink {
            fn write_report(&mut self, data: &[u8]) -> Result<(), String> {
                self.0.lock().unwrap().push(data.to_vec());
                Ok(())
            }
        }

        struct VecMicSink(Arc<Mutex<usize>>);
        impl MicUplinkSink for VecMicSink {
            fn submit_mono_48k(&mut self, pcm_mono: &[i16]) {
                *self.0.lock().unwrap() += pcm_mono.len();
            }
        }

        let captured = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let mic_samples = Arc::new(Mutex::new(0usize));
        let pacer = BluetoothPacer::start(
            Box::new(VecSink(Arc::clone(&captured))),
            Box::new(MockOpusCodec::new()),
            Box::new(MockOpusCodec::new()),
            Some(Box::new(VecMicSink(Arc::clone(&mic_samples)))),
            PacerConfig {
                rumble_pct: 90,
                speaker_vol: 80,
                audio_route: BtAudioRoute::Speaker,
                mic_muted: false,
                allow_bt_mic: true,
                hidhide_active: true,
            },
        )
        .expect("BluetoothPacer must start");

        // Trigger game 0x02 adaptive trigger + haptics + speaker test + 0xD4 mic packet
        let mut game02 = [0u8; 47];
        game02[0] = 0x0C;
        game02[10] = 0x26;
        pacer.enqueue_game_state_02(&game02);
        pacer.inject_speaker_test(120);
        pacer.set_mic_streaming(true);
        pacer.feed_mic_opus_packet(&[MIC_SUBPACKET_TAG, 0xFF, 0xFE, 0x11, 0x22]);

        std::thread::sleep(Duration::from_millis(160));
        let snap = pacer.snapshot();
        assert!(snap.active);
        assert!(snap.packets_36 > 0, "speaker test must emit 0x36 Opus+haptics packets");
        assert_eq!(snap.mic_packets, 1);
        assert_eq!(snap.mic_decoded, 1);
        assert_eq!(*mic_samples.lock().unwrap(), OPUS_INPUT_FRAMES);

        // Verify emitted 0x36 packets have valid CRC32
        let pkts = captured.lock().unwrap();
        let pkt36 = pkts.iter().find(|p| p[0] == 0x36).expect("expected 0x36 packet");
        assert_eq!(pkt36.len(), WINDOWS_BT_OUTPUT_PAD_LEN);
        assert_eq!(
            u32::from_le_bytes(pkt36[REPORT36_LOGICAL_LEN - 4..REPORT36_LOGICAL_LEN].try_into().unwrap()),
            crc32_with_prefix(CRC_SEED_BT_OUTPUT, &pkt36[..REPORT36_LOGICAL_LEN - 4])
        );
    }

    #[test]
    fn hidhide_rule_planning_multisz_journal_and_virtual_bus_guard() {
        let id = r"HID\VID_054C&PID_0DF2&MI_03\9&AB&0&0000";
        assert_eq!(
            instance_id_from_hid_path(r"\\?\hid#vid_054c&pid_0df2&mi_03#9&ab&0&0000#{4d1e55b2}").as_deref(),
            Some(id)
        );
        assert_eq!(normalize_device_path(r"\??\hid#foo"), r"\\?\hid#foo");

        assert!(is_virtual_bus_id(r"ROOT\USB\0001"));
        assert!(is_virtual_bus_id(r"ROOT\USBIP_WIN2\0000"));
        assert!(is_virtual_bus_id(r"ROOT\HIDMAESTRO\0000"));
        assert!(is_virtual_bus_id(r"VIGEM\XUSB\0000"));
        assert!(!is_virtual_bus_id(r"USB\VID_054C&PID_0CE6\6&1A2B3C&0&0"));
        assert!(!is_virtual_bus_id(r"BTHENUM\{00001124}_VID&0002054C_PID&0CE6"));

        let owned = HideChange::plan(id, r"\Device\App.exe", &["other".into()], &[], false, false, 42).unwrap();
        assert!(owned.add_app && owned.activate);
        assert_eq!(
            HideChange::remove_entry(&["other".into(), id.into(), "new".into()], id),
            vec!["other".to_string(), "new".to_string()]
        );

        let shared = HideChange::plan(
            id,
            r"\Device\App.exe",
            &[r"\DEVICE\APP.EXE".into()],
            &["other".into()],
            true,
            false,
            42,
        )
        .unwrap();
        assert!(!shared.add_app && !shared.activate);

        // Safety rejections
        assert!(HideChange::plan(id, "app", &[], &["other".into()], false, false, 1).is_err());
        assert!(HideChange::plan(id, "app", &[], &[], true, true, 1).is_err());
        assert!(HideChange::plan(id, "app", &[], &[format!("{id}!1")], true, false, 1).is_err());

        // Multi-sz UTF-16LE roundtrip
        let entries = vec![r"\Device\HarddiskVolume3\dualfusion-native.exe".to_string(), "second".to_string()];
        let raw = encode_multi_sz(&entries);
        assert_eq!(decode_multi_sz(&raw).unwrap(), entries);
        assert_eq!(decode_multi_sz(&encode_multi_sz(&[])).unwrap(), Vec::<String>::new());

        // Journal serialization roundtrip
        let j = owned.serialize_journal();
        assert_eq!(HideChange::deserialize_journal(&j).unwrap(), owned);
    }

    #[test]
    fn usbip_headers_and_composite_descriptors() {
        let op = UsbipOpHeader::new(OP_REQ_IMPORT, 0);
        let raw = op.encode();
        assert_eq!(UsbipOpHeader::decode(&raw), Some(op));
        assert_eq!(op.version, USBIP_PROTOCOL_VERSION);

        let urb = UsbipHeaderBasic {
            command: USBIP_CMD_SUBMIT,
            seqnum: 99,
            devid: 0x0001_0001,
            direction: USBIP_DIR_OUT,
            ep: 3,
        };
        assert_eq!(UsbipHeaderBasic::decode(&urb.encode()), Some(urb));

        let ds5 = CompositeDeviceIdentity::for_model(ControllerModel::DualSense);
        let desc = ds5.usb_device_descriptor();
        assert_eq!(desc[0], 18);
        assert_eq!(u16::from_le_bytes([desc[8], desc[9]]), 0x054C);
        assert_eq!(u16::from_le_bytes([desc[10], desc[11]]), 0x0CE6);
        assert_eq!(ds5.num_interfaces, 4);
    }

    #[test]
    fn bluetooth_onboarding_fsm_transitions_and_auto_handoff() {
        assert!(is_dualsense_bt_name("DualSense Wireless Controller"));
        assert!(is_dualsense_bt_name("DualSense Edge Wireless Controller"));
        assert!(!is_dualsense_bt_name("WH-1000XM5"));

        let mut fsm = BtOnboardingFsm::new();

        // 1. No adapter
        let env_none = BluetoothEnvironment::default();
        let t1 = fsm.evaluate(&env_none, false, false, false);
        assert_eq!(t1.step, OnboardingStep::NoAdapter);
        assert!(!t1.auto_engage_full_mode);

        // 2. Adapter present, radio off
        let env_off = BluetoothEnvironment {
            has_adapter: true,
            radio_enabled: false,
            radio_name: "Intel Wireless Bluetooth".into(),
            paired_controllers: vec![],
        };
        let t2 = fsm.evaluate(&env_off, false, false, false);
        assert_eq!(t2.step, OnboardingStep::RadioOff);

        // 3. Radio enabled, nothing paired -> 3-step Create+PS guide
        let env_ready = BluetoothEnvironment {
            radio_enabled: true,
            ..env_off.clone()
        };
        let t3 = fsm.evaluate(&env_ready, false, false, false);
        assert_eq!(t3.step, OnboardingStep::PairGuideCreatePs);
        assert_eq!(t3.step.step_number(), 1);

        // 4. DualSense paired but asleep -> prompt user to press PS
        let env_paired = BluetoothEnvironment {
            paired_controllers: vec![PairedDualSenseInfo {
                name: "DualSense Wireless Controller".into(),
                address: 0x112233445566,
                connected: false,
                remembered: true,
                is_edge: false,
            }],
            ..env_ready.clone()
        };
        let t4 = fsm.evaluate(&env_paired, false, false, true);
        assert_eq!(t4.step, OnboardingStep::PairedWaitingConnect);
        assert_eq!(t4.step.step_number(), 2);

        // 5. DualSense connects over BT -> fires one-shot auto_engage_full_mode!
        let t5 = fsm.evaluate(&env_paired, true, false, true);
        assert_eq!(t5.step, OnboardingStep::ConnectedEngagingFull);
        assert!(t5.auto_engage_full_mode);

        // Second tick before mode finishes engaging must NOT re-trigger auto_engage
        let t5b = fsm.evaluate(&env_paired, true, false, true);
        assert!(!t5b.auto_engage_full_mode);

        // 6. Full mode engaged -> FullFeatureReady
        let t6 = fsm.evaluate(&env_paired, true, true, true);
        assert_eq!(t6.step, OnboardingStep::FullFeatureReady);
        assert_eq!(t6.step.step_number(), 3);
    }

    #[test]
    fn config_and_service_ipc_roundtrip() {
        let cfg = AppConfig {
            output_mode: OutputMode::Dse,
            bt_full_features: true,
            hidhide_enabled: true,
            auto_engage_bt_full: false,
            bt_audio_route: BtAudioRoute::Headphone,
            rumble_pct: 72,
            speaker_vol_pct: 64,
            allow_bt_mic: true,
            mic_muted: true,
            start_minimized: true,
        };
        assert_eq!(AppConfig::deserialize(&cfg.serialize()), cfg);

        let cmds = [
            ServiceCommand::SetOutputMode(OutputMode::Ds5),
            ServiceCommand::SetBtFullFeatures(true),
            ServiceCommand::SetHidHideEnabled(false),
            ServiceCommand::SetAudioRoute(BtAudioRoute::Headphone),
            ServiceCommand::SetRumblePct(88),
            ServiceCommand::SetSpeakerVolPct(55),
            ServiceCommand::SetAllowBtMic(true),
            ServiceCommand::SetMicMuted(false),
            ServiceCommand::TriggerHapticsTest,
            ServiceCommand::TriggerSpeakerTest,
            ServiceCommand::TriggerAdaptiveTest,
            ServiceCommand::RefreshEnvironment,
        ];
        for c in cmds {
            assert_eq!(ServiceCommand::decode_ipc_line(&c.encode_ipc_line()), Some(c));
        }
    }
}
