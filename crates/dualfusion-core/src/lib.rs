//! DualFusion Native Core Library
//!
//! Zero-GC, zero-.NET native Rust core for DualSense / DualSense Edge USB & Bluetooth
//! full-featured connectivity on Windows 10/11 x64.

pub mod audio_guard;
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
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::audio_guard::{
        classify_audio_endpoint, match_dualsense_vid_pid, parse_wave_format,
        plan_anti_hijack_restores, AudioChannelState, AudioGuard, AudioRole, DefaultAudioSnapshot,
        WaveFormatExtensible, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, KSDATAFORMAT_SUBTYPE_PCM,
        SPEAKER_MASK_QUAD, SPEAKER_MASK_STEREO, WAVE_FORMAT_EXTENSIBLE, WAVE_FORMAT_PCM,
    };
    use crate::bluetooth::{
        is_dualsense_bt_name, BluetoothEnvironment, BtOnboardingFsm, OnboardingStep,
        PairedDualSenseInfo,
    };
    use crate::config::AppConfig;
    use crate::dsp::{
        build_report_32, build_report_33_with_state, build_report_36, build_report_39,
        demux_usb_pcm_into_rings, downsample_haptics_512_to_32, is_quadraphonic_format,
        map_host_mic_db_to_pct, map_host_speaker_db_to_pct, resample_512_to_480,
        soft_limit_sample, try_extract_bt_mic_packet, BiquadState, StereoRingBuffer,
        DEFAULT_AUDIO39_BUFFER_DEPTH, DEFAULT_HAPTICS_BUFFER_DEPTH, MIC_SUBPACKET_TAG,
        MIN_AUDIO_BUFFER_DEPTH, OPUS_INPUT_FRAMES, REPORT32_LOGICAL_LEN, REPORT33_LOGICAL_LEN,
        REPORT36_LOGICAL_LEN, REPORT39_LOGICAL_LEN, TICK_INPUT_FRAMES, WINDOWS_BT_OUTPUT_PAD_LEN,
    };
    use crate::hid::{
        instance_id_from_hid_path, is_virtual_bus_id, normalize_device_path, HidInputSource,
        PhysicalHidReader, PollingRateMeter,
    };
    use crate::hidhide::{decode_multi_sz, encode_multi_sz, HideChange};
    use crate::opus::{build_candidate_opus_paths, MockOpusCodec, OpusFrameEncoder};
    use crate::pacer::{BluetoothPacer, BtOutputSink, HighResTimer, MicUplinkSink, PacerConfig};
    use crate::protocol::{
        btn, crc32_with_prefix, fill_bt_voice_coil_init_body, make_bt_passthrough_31,
        make_bt_voice_coil_init_31, make_mic_led_report, merge_state_body47,
        prepare_bt_passthrough_body47, strip_to_usb_input_body63, write_output_report,
        BtAudioRoute, ControllerModel, InputFrame, OutputMode, OutputOptions, Transport,
        TriggerPair, TriggerSetting, TriggerStyle, BT_FULL_REPORT_LEN, CRC_SEED_BT_INPUT,
        CRC_SEED_BT_OUTPUT, USB_INPUT_REPORT_LEN, USB_OUTPUT_REPORT_LEN,
    };
    use crate::service::{
        build_pipe_sddl_for_sid, build_service_binary_path, current_user_sid_string,
        decode_snapshot_ipc, encode_snapshot_ipc, is_valid_windows_sid,
        query_windows_service_state, EngineHost, EngineRunMode, EngineSnapshot, NamedPipeServer,
        PipeEngineClient, ServiceCommand,
    };
    use crate::usbip::{
        CompositeDeviceIdentity, PluginHardwareIoctl, PlugoutHardwareIoctl, UsbipCmdSubmit,
        UsbipCompositeServer, UsbipHeaderBasic, UsbipIsoPacketDescriptor, UsbipOpHeader,
        UsbipRetSubmit, DUALSENSE_USB_CONFIG_DESCRIPTOR, DUALSENSE_USB_HID_REPORT_DESCRIPTOR,
        EP_AUDIO_ISO_OUT, EP_HID_INT_IN, EP_HID_INT_OUT, EP_MIC_ISO_IN,
        IOCTL_USBIP_VHCI_PLUGIN_HARDWARE, IOCTL_USBIP_VHCI_PLUGIN_HARDWARE_ONCE,
        IOCTL_USBIP_VHCI_PLUGOUT_HARDWARE, OP_REP_DEVLIST, OP_REP_IMPORT, OP_REQ_DEVLIST,
        OP_REQ_IMPORT, USBIP_CMD_SUBMIT, USBIP_CMD_UNLINK, USBIP_DIR_IN, USBIP_DIR_OUT,
        USBIP_HEADER_LEN, USBIP_ISO_DESC_LEN, USBIP_PROTOCOL_VERSION, USBIP_RET_SUBMIT,
        USBIP_RET_UNLINK, USBIP_ST_NODEV, USBIP_ST_OK, USBIP_USB_DEVICE_WIRE_LEN,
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

        // 0xD4 mic extraction (with valid CRC32) & false-positive guard when gamepad LY == 0xD4
        let mut mic_raw = [0u8; 78];
        mic_raw[0] = 0x31;
        mic_raw[1] = 0x10;
        mic_raw[2] = 0x47;
        mic_raw[3] = MIC_SUBPACKET_TAG;
        mic_raw[4] = 0xFF;
        mic_raw[5] = 0xFE;
        let mic_crc = crc32_with_prefix(CRC_SEED_BT_INPUT, &mic_raw[..74]);
        mic_raw[74..78].copy_from_slice(&mic_crc.to_le_bytes());
        let extracted = try_extract_bt_mic_packet(&mic_raw).expect("0xD4 packet must extract");
        assert_eq!(extracted.len(), 71);
        assert_eq!(extracted[0], MIC_SUBPACKET_TAG);

        // Corrupt CRC on 0xD4 packet must be rejected
        let mut mic_corrupt = mic_raw;
        mic_corrupt[10] ^= 0xFF;
        assert!(try_extract_bt_mic_packet(&mic_corrupt).is_none());

        let mut gp_with_ly_d4 = [0u8; 78];
        gp_with_ly_d4[0] = 0x31;
        gp_with_ly_d4[1] = 0x01;
        gp_with_ly_d4[3] = MIC_SUBPACKET_TAG;
        gp_with_ly_d4[4] = 0x80;
        gp_with_ly_d4[5] = 0x80;
        let gp_crc = crc32_with_prefix(CRC_SEED_BT_INPUT, &gp_with_ly_d4[..74]);
        gp_with_ly_d4[74..78].copy_from_slice(&gp_crc.to_le_bytes());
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
    fn dsp_dc_blocker_error_diffusion_soft_knee_and_0x39_dual_frame() {
        // 1. 1st-order ~6.1 Hz DC blocker rejects constant PCM DC offset over time
        let dc_pcm = vec![8000i16; TICK_INPUT_FRAMES * 2];
        let mut out64 = [0u8; 64];
        let (mut st_l, mut st_r) = (BiquadState::default(), BiquadState::default());
        for _ in 0..30 {
            let _ = downsample_haptics_512_to_32(&dc_pcm, &mut out64, 1.0, &mut st_l, &mut st_r);
        }
        let residual = out64.iter().map(|&b| (b as i8).unsigned_abs()).max().unwrap();
        assert!(
            residual <= 1,
            "6 Hz DC blocker must suppress constant PCM bias near zero (residual={residual})"
        );

        // 2. Leaky error diffusion preserves subtle micro-haptics below standard 0.5 LSB rounding floor
        let (mut md_l, mut md_r) = (BiquadState::default(), BiquadState::default());
        let mut subtle_nonzero = 0usize;
        for blk in 0..6 {
            let mut subtle = vec![0i16; TICK_INPUT_FRAMES * 2];
            for i in 0..TICK_INPUT_FRAMES {
                let t = (blk * TICK_INPUT_FRAMES + i) as f64;
                // Amplitude ~95 => 95/32768 * 127 = 0.368 LSB (<0.5 LSB, would quantize to 0 without error diffusion)
                let v = ((2.0 * std::f64::consts::PI * 95.0 * t / 48_000.0).sin() * 95.0) as i16;
                subtle[i * 2] = v;
                subtle[i * 2 + 1] = v;
            }
            let _ = downsample_haptics_512_to_32(&subtle, &mut out64, 1.0, &mut md_l, &mut md_r);
            subtle_nonzero += out64.iter().filter(|&&b| b != 0).count();
        }
        assert!(
            subtle_nonzero > 4,
            "Error diffusion must retain subtle sub-LSB micro-haptic textures (nonzero={subtle_nonzero})"
        );

        // True silence decays error diffusion back to bit-exact zero
        let zero_pcm = vec![0i16; TICK_INPUT_FRAMES * 2];
        for _ in 0..8 {
            let _ = downsample_haptics_512_to_32(&zero_pcm, &mut out64, 1.0, &mut md_l, &mut md_r);
        }
        assert!(out64.iter().all(|&b| b == 0), "Silence must settle to bit-exact zero");

        // 3. -3 dBFS (23170) soft-knee limiter is bit-exact transparent below knee & smoothly compresses bursts
        assert_eq!(soft_limit_sample(0.0), 0);
        assert_eq!(soft_limit_sample(12_345.0), 12_345);
        assert_eq!(soft_limit_sample(-23_170.0), -23_170);
        assert_eq!(soft_limit_sample(23_170.0), 23_170);
        let lim_mid = soft_limit_sample(32_000.0);
        let lim_hot = soft_limit_sample(65_000.0);
        let lim_neg = soft_limit_sample(-65_000.0);
        assert!(lim_mid > 23_170 && lim_mid < 32_000, "soft-knee should gently compress above -3dBFS ({lim_mid})");
        assert!(lim_hot > lim_mid && lim_hot < 32_767, "hot peak must stay monotonic and below full-scale ({lim_hot})");
        assert_eq!(lim_neg, -lim_hot);

        // 4. Official Sony 547-byte 2-frame Report 0x39 builder
        let mut pkt39 = [0u8; REPORT39_LOGICAL_LEN];
        let mut seq = 5u8;
        let mut acnt = 10u8;
        let hap0 = [0x11u8; 64];
        let hap1 = [0x22u8; 64];
        let opus0 = [0xA5u8; 200];
        let opus1 = [0x5Au8; 200];
        build_report_39(
            &mut pkt39,
            &mut seq,
            &mut acnt,
            &hap0,
            &hap1,
            &opus0,
            &opus1,
            false,
            true,
            DEFAULT_AUDIO39_BUFFER_DEPTH,
        );
        assert_eq!(pkt39[0], 0x39);
        assert_eq!(pkt39[1], 0x50);
        assert_eq!(pkt39[2], 0x91);
        assert_eq!(pkt39[3], 0x06);
        assert_eq!(pkt39[4], 0x7F); // bit 7 clear, duplex mic bit 0 set
        assert_eq!(&pkt39[5..9], &[DEFAULT_AUDIO39_BUFFER_DEPTH; 4]);
        assert_eq!(pkt39[9], 12); // audio_counter incremented by +2
        assert_eq!(pkt39[10], 0xD2);
        assert_eq!(pkt39[11], 0x40);
        assert_eq!(&pkt39[12..76], &hap0);
        assert_eq!(&pkt39[76..140], &hap1);
        assert_eq!(pkt39[140], 0xD3); // speaker 0xC0 | 0x13
        assert_eq!(pkt39[141], 0xC8);
        assert_eq!(&pkt39[142..342], &opus0);
        assert_eq!(&pkt39[342..542], &opus1);
        assert_eq!(pkt39[542], 0x00);
        assert_eq!(
            u32::from_le_bytes(pkt39[543..547].try_into().unwrap()),
            crc32_with_prefix(CRC_SEED_BT_OUTPUT, &pkt39[..543])
        );
    }

    #[test]
    fn high_res_pacer_emits_real_0x31_0x32_0x36_0x39_and_decodes_0xd4_mic() {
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

        // Part A: 0x36 single-frame mode + 0xD4 mic decode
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
                use_report_39: false,
            },
        )
        .expect("BluetoothPacer must start");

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
        assert!(snap.packets_36 > 0, "speaker test with use_report_39=false must emit 0x36 packets");
        assert_eq!(snap.mic_packets, 1);
        assert_eq!(snap.mic_decoded, 1);
        assert_eq!(*mic_samples.lock().unwrap(), OPUS_INPUT_FRAMES);

        let pkts = captured.lock().unwrap();
        let pkt36 = pkts.iter().find(|p| p[0] == 0x36).expect("expected 0x36 packet");
        assert_eq!(pkt36.len(), WINDOWS_BT_OUTPUT_PAD_LEN);
        assert_eq!(
            u32::from_le_bytes(pkt36[REPORT36_LOGICAL_LEN - 4..REPORT36_LOGICAL_LEN].try_into().unwrap()),
            crc32_with_prefix(CRC_SEED_BT_OUTPUT, &pkt36[..REPORT36_LOGICAL_LEN - 4])
        );
        drop(pkts);
        drop(pacer);

        // Part B: 0x39 2-frame batched mode
        let cap39 = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let pacer39 = BluetoothPacer::start(
            Box::new(VecSink(Arc::clone(&cap39))),
            Box::new(MockOpusCodec::new()),
            Box::new(MockOpusCodec::new()),
            None,
            PacerConfig {
                rumble_pct: 85,
                speaker_vol: 80,
                audio_route: BtAudioRoute::Headphone,
                mic_muted: false,
                allow_bt_mic: false,
                hidhide_active: false,
                use_report_39: true,
            },
        )
        .expect("BluetoothPacer 0x39 must start");
        pacer39.inject_speaker_test(120);
        std::thread::sleep(Duration::from_millis(160));
        let snap39 = pacer39.snapshot();
        assert!(snap39.packets_39 > 0, "speaker test with use_report_39=true must emit 0x39 packets");
        let pkts39 = cap39.lock().unwrap();
        let pkt39 = pkts39.iter().find(|p| p[0] == 0x39).expect("expected 0x39 packet");
        assert_eq!(pkt39.len(), REPORT39_LOGICAL_LEN);
        assert_eq!(pkt39[140], 0xD6); // headset route
        assert_eq!(
            u32::from_le_bytes(pkt39[543..547].try_into().unwrap()),
            crc32_with_prefix(CRC_SEED_BT_OUTPUT, &pkt39[..543])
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
    fn usbip_headers_descriptors_and_vhci_ioctl_abi() {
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

        // DualSense (054C:0CE6) & DualSense Edge (054C:0DF2) 4-interface composite descriptors
        let ds5 = CompositeDeviceIdentity::for_model(ControllerModel::DualSense);
        let desc5 = ds5.usb_device_descriptor();
        assert_eq!(desc5[0], 18);
        assert_eq!(u16::from_le_bytes([desc5[8], desc5[9]]), 0x054C);
        assert_eq!(u16::from_le_bytes([desc5[10], desc5[11]]), 0x0CE6);
        assert_eq!(ds5.num_interfaces, 4);
        assert_eq!(ds5.usb_configuration_descriptor().len(), 227);
        assert_eq!(u16::from_le_bytes([DUALSENSE_USB_CONFIG_DESCRIPTOR[2], DUALSENSE_USB_CONFIG_DESCRIPTOR[3]]), 227);
        assert_eq!(DUALSENSE_USB_CONFIG_DESCRIPTOR[4], 4);
        assert_eq!(DUALSENSE_USB_HID_REPORT_DESCRIPTOR.len(), 273);

        let dse = CompositeDeviceIdentity::for_model(ControllerModel::DualSenseEdge);
        let desce = dse.usb_device_descriptor();
        assert_eq!(u16::from_le_bytes([desce[10], desce[11]]), 0x0DF2);
        assert_eq!(dse.bus_id, "1-2");
        assert_eq!(dse.product_string(), "DualSense Edge Wireless Controller");

        // Verify usbip-win2 0.9.8.1 IOCTL codes and exact C struct sizes
        assert_eq!(IOCTL_USBIP_VHCI_PLUGIN_HARDWARE, 0x0022_E000);
        assert_eq!(IOCTL_USBIP_VHCI_PLUGOUT_HARDWARE, 0x0022_E004);
        assert_eq!(IOCTL_USBIP_VHCI_PLUGIN_HARDWARE_ONCE, 0x0022_E018);
        let plug = PluginHardwareIoctl::new("127.0.0.1", 3240, "1-1", "DFNATIVE0001", true);
        assert_eq!(plug.size, 1120);
        assert_eq!(plug.wsk_events, 1);
        let unplug = PlugoutHardwareIoctl::new(1);
        assert_eq!(unplug.size, 8);
    }

    #[test]
    fn usbip_loopback_tcp_end_to_end_devlist_import_descriptors_hid_and_uac1_iso() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        struct CaptureSink(Arc<Mutex<Vec<Vec<u8>>>>);
        impl BtOutputSink for CaptureSink {
            fn write_report(&mut self, data: &[u8]) -> Result<(), String> {
                self.0.lock().unwrap().push(data.to_vec());
                Ok(())
            }
        }

        let bt_captured = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let pacer = BluetoothPacer::start(
            Box::new(CaptureSink(Arc::clone(&bt_captured))),
            Box::new(MockOpusCodec::new()),
            Box::new(MockOpusCodec::new()),
            None,
            PacerConfig {
                rumble_pct: 90,
                speaker_vol: -1, // follow host UAC volume!
                audio_route: BtAudioRoute::Speaker,
                mic_muted: false,
                allow_bt_mic: true,
                hidhide_active: true,
                use_report_39: true,
            },
        )
        .expect("pacer must start");
        let pacer_handle = pacer.control_handle();

        let srv = UsbipCompositeServer::start(
            ControllerModel::DualSense,
            0,
            Some(pacer_handle.clone()),
        )
        .expect("USB/IP loopback server must bind");
        let addr = format!("127.0.0.1:{}", srv.port());

        // Helper for submitting an EP0/HID/ISO URB and reading back RET_SUBMIT
        fn submit_urb(
            s: &mut TcpStream,
            cmd: &UsbipCmdSubmit,
            out_data: &[u8],
            iso_descs: &[UsbipIsoPacketDescriptor],
        ) -> (UsbipRetSubmit, Vec<u8>, Vec<UsbipIsoPacketDescriptor>) {
            s.write_all(&cmd.encode()).unwrap();
            if cmd.basic.direction == USBIP_DIR_OUT && !out_data.is_empty() {
                s.write_all(out_data).unwrap();
            }
            for d in iso_descs {
                s.write_all(&d.encode()).unwrap();
            }
            s.flush().unwrap();

            let mut hdr = [0u8; USBIP_HEADER_LEN];
            s.read_exact(&mut hdr).unwrap();
            let ret = UsbipRetSubmit::decode(&hdr);
            assert_eq!(ret.basic.command, USBIP_RET_SUBMIT);
            assert_eq!(ret.basic.seqnum, cmd.basic.seqnum);

            let mut in_data = Vec::new();
            if cmd.basic.direction == USBIP_DIR_IN && ret.actual_length > 0 {
                in_data.resize(ret.actual_length as usize, 0);
                s.read_exact(&mut in_data).unwrap();
            }
            let mut ret_iso = Vec::new();
            if cmd.number_of_packets > 0 {
                let mut raw = vec![0u8; (cmd.number_of_packets as usize) * USBIP_ISO_DESC_LEN];
                s.read_exact(&mut raw).unwrap();
                for chunk in raw.chunks_exact(USBIP_ISO_DESC_LEN) {
                    ret_iso.push(UsbipIsoPacketDescriptor::decode(chunk).unwrap());
                }
            }
            (ret, in_data, ret_iso)
        }

        // 1. OP_REQ_DEVLIST -> OP_REP_DEVLIST
        {
            let mut c = TcpStream::connect(&addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            c.write_all(&UsbipOpHeader::new(OP_REQ_DEVLIST, 0).encode()).unwrap();
            let mut rep_hdr = [0u8; 8];
            c.read_exact(&mut rep_hdr).unwrap();
            let op = UsbipOpHeader::decode(&rep_hdr).unwrap();
            assert_eq!(op.code, OP_REP_DEVLIST);
            assert_eq!(op.status, USBIP_ST_OK);

            let mut ndev = [0u8; 4];
            c.read_exact(&mut ndev).unwrap();
            assert_eq!(u32::from_be_bytes(ndev), 1);

            let mut udev = [0u8; USBIP_USB_DEVICE_WIRE_LEN];
            c.read_exact(&mut udev).unwrap();
            assert_eq!(u16::from_be_bytes([udev[300], udev[301]]), 0x054C);
            assert_eq!(u16::from_be_bytes([udev[302], udev[303]]), 0x0CE6);
            assert_eq!(udev[311], 4); // 4 interfaces

            let mut uif = [0u8; 16];
            c.read_exact(&mut uif).unwrap();
            assert_eq!(&uif[0..4], &[0x01, 0x01, 0x00, 0x00]); // MI_00 UAC1 Control
            assert_eq!(&uif[4..8], &[0x01, 0x02, 0x00, 0x00]); // MI_01 UAC1 Out
            assert_eq!(&uif[8..12], &[0x01, 0x02, 0x00, 0x00]); // MI_02 UAC1 In
            assert_eq!(&uif[12..16], &[0x03, 0x00, 0x00, 0x00]); // MI_03 HID
        }

        // 2. OP_REQ_IMPORT with nonexistent busid -> ST_NODEV
        {
            let mut c = TcpStream::connect(&addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            c.write_all(&UsbipOpHeader::new(OP_REQ_IMPORT, 0).encode()).unwrap();
            let mut bad_busid = [0u8; 32];
            bad_busid[..3].copy_from_slice(b"9-9");
            c.write_all(&bad_busid).unwrap();
            let mut rep_hdr = [0u8; 8];
            c.read_exact(&mut rep_hdr).unwrap();
            let op = UsbipOpHeader::decode(&rep_hdr).unwrap();
            assert_eq!(op.code, OP_REP_IMPORT);
            assert_eq!(op.status, USBIP_ST_NODEV);
        }

        // 3. OP_REQ_IMPORT ("1-1") + full USB enumeration + HID IN/OUT + UAC1 EP0 & 4ch ISO OUT/IN + UNLINK
        let mut c = TcpStream::connect(&addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        c.write_all(&UsbipOpHeader::new(OP_REQ_IMPORT, 0).encode()).unwrap();
        let mut busid = [0u8; 32];
        busid[..3].copy_from_slice(b"1-1");
        c.write_all(&busid).unwrap();

        let mut rep_hdr = [0u8; 8];
        c.read_exact(&mut rep_hdr).unwrap();
        let op = UsbipOpHeader::decode(&rep_hdr).unwrap();
        assert_eq!(op.code, OP_REP_IMPORT);
        assert_eq!(op.status, USBIP_ST_OK);
        let mut udev = [0u8; USBIP_USB_DEVICE_WIRE_LEN];
        c.read_exact(&mut udev).unwrap();

        let devid = srv.identity().devid();
        let mut seq = 1u32;
        let mut next_ep0 = |dir: u32, len: i32, setup: [u8; 8]| -> UsbipCmdSubmit {
            let s = seq;
            seq += 1;
            UsbipCmdSubmit {
                basic: UsbipHeaderBasic {
                    command: USBIP_CMD_SUBMIT,
                    seqnum: s,
                    devid,
                    direction: dir,
                    ep: 0,
                },
                transfer_flags: 0,
                transfer_buffer_length: len,
                start_frame: 0,
                number_of_packets: -1,
                interval: 0,
                setup,
            }
        };

        // 3a. GET_DESCRIPTOR (Device, Config, String 2, HID Report 273B)
        let (ret, dev_d, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_IN, 18, [0x80, 0x06, 0x00, 0x01, 0, 0, 18, 0]), &[], &[]);
        assert_eq!(ret.status, 0);
        assert_eq!(dev_d.len(), 18);
        assert_eq!(u16::from_le_bytes([dev_d[8], dev_d[9]]), 0x054C);
        assert_eq!(u16::from_le_bytes([dev_d[10], dev_d[11]]), 0x0CE6);

        let (ret, cfg_d, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_IN, 227, [0x80, 0x06, 0x00, 0x02, 0, 0, 227, 0]), &[], &[]);
        assert_eq!(ret.status, 0);
        assert_eq!(cfg_d.as_slice(), &DUALSENSE_USB_CONFIG_DESCRIPTOR);

        let (ret, str2, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_IN, 128, [0x80, 0x06, 0x02, 0x03, 0x09, 0x04, 128, 0]), &[], &[]);
        assert_eq!(ret.status, 0);
        let prod_u16: Vec<u16> = str2[2..].chunks_exact(2).map(|ch| u16::from_le_bytes([ch[0], ch[1]])).collect();
        assert_eq!(String::from_utf16_lossy(&prod_u16), "DualSense Wireless Controller");

        let (ret, hid_rd, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_IN, 273, [0x81, 0x06, 0x00, 0x22, 0x03, 0x00, 0x11, 0x01]), &[], &[]);
        assert_eq!(ret.status, 0);
        assert_eq!(hid_rd.as_slice(), &DUALSENSE_USB_HID_REPORT_DESCRIPTOR);

        // 3b. SET_CONFIGURATION(1), SET_INTERFACE(MI_01=1, MI_02=1)
        let (ret, _, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_OUT, 0, [0x00, 0x09, 0x01, 0x00, 0, 0, 0, 0]), &[], &[]);
        assert_eq!(ret.status, 0);
        let (ret, _, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_OUT, 0, [0x01, 0x0B, 0x01, 0x00, 0x01, 0x00, 0, 0]), &[], &[]);
        assert_eq!(ret.status, 0);
        let (ret, _, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_OUT, 0, [0x01, 0x0B, 0x01, 0x00, 0x02, 0x00, 0, 0]), &[], &[]);
        assert_eq!(ret.status, 0);
        assert!(pacer.snapshot().audio_streaming);
        assert!(pacer.snapshot().mic_duplex_active);

        // 3c. HID GET_REPORT Feature 0x05 (41B), 0x20 (64B), 0x09 (20B)
        let (ret, f05, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_IN, 41, [0xA1, 0x01, 0x05, 0x03, 0x03, 0x00, 41, 0]), &[], &[]);
        assert_eq!(ret.status, 0);
        assert_eq!(f05.len(), 41);
        assert_eq!(f05[0], 0x05);
        assert_eq!(i16::from_le_bytes([f05[7], f05[8]]), 8192);

        let (ret, f20, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_IN, 64, [0xA1, 0x01, 0x20, 0x03, 0x03, 0x00, 64, 0]), &[], &[]);
        assert_eq!(ret.status, 0);
        assert_eq!(f20.len(), 64);
        assert_eq!(f20[0], 0x20);
        assert_eq!(u16::from_le_bytes([f20[44], f20[45]]), 0x0403);

        let (ret, f09, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_IN, 20, [0xA1, 0x01, 0x09, 0x03, 0x03, 0x00, 20, 0]), &[], &[]);
        assert_eq!(ret.status, 0);
        assert_eq!(f09.len(), 20);
        assert_eq!(f09[0], 0x09);

        // 3d. UAC1 SET_CUR / GET_CUR / GET_MIN / GET_MAX / GET_RES synced live to BluetoothPacer
        let vol_m12db = (-3072i16).to_le_bytes(); // -12.0 dB => ~50%
        let (ret, _, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_OUT, 2, [0x21, 0x01, 0x00, 0x02, 0x00, 0x02, 2, 0]), &vol_m12db, &[]);
        assert_eq!(ret.status, 0);
        let (ret, cur_spk, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_IN, 2, [0xA1, 0x81, 0x00, 0x02, 0x00, 0x02, 2, 0]), &[], &[]);
        assert_eq!(ret.status, 0);
        assert_eq!(i16::from_le_bytes([cur_spk[0], cur_spk[1]]), -3072);
        let (spk_pct, spk_muted) = pacer_handle.host_speaker_control();
        assert!((45..=55).contains(&spk_pct) && !spk_muted);

        let (ret, min_spk, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_IN, 2, [0xA1, 0x82, 0x00, 0x02, 0x00, 0x02, 2, 0]), &[], &[]);
        assert_eq!(ret.status, 0);
        assert_eq!(i16::from_le_bytes([min_spk[0], min_spk[1]]), -25_600);

        let mic_24db = (6144i16).to_le_bytes(); // +24 dB => 50%
        let (ret, _, _) = submit_urb(&mut c, &next_ep0(USBIP_DIR_OUT, 2, [0x21, 0x01, 0x00, 0x02, 0x00, 0x05, 2, 0]), &mic_24db, &[]);
        assert_eq!(ret.status, 0);
        assert_eq!(pacer_handle.host_mic_control(), (50, false));

        // 3e. HID Interrupt IN (EP 0x84): physical BT 0x31 report -> virtual 64B USB 0x01 report
        let mut bt31 = [0u8; BT_FULL_REPORT_LEN];
        bt31[0] = 0x31;
        bt31[1] = 0x11;
        bt31[2] = 0x40; // LX
        bt31[6] = 0xFE; // LT
        bt31[9] = 0x28; // Cross + neutral hat
        bt31[54] = 0x17; // Battery 75% charging
        let crc = crc32_with_prefix(CRC_SEED_BT_INPUT, &bt31[..74]);
        bt31[74..78].copy_from_slice(&crc.to_le_bytes());
        assert!(srv.update_physical_input(&bt31));

        let hid_in_cmd = UsbipCmdSubmit {
            basic: UsbipHeaderBasic {
                command: USBIP_CMD_SUBMIT,
                seqnum: { let s = seq; seq += 1; s },
                devid,
                direction: USBIP_DIR_IN,
                ep: EP_HID_INT_IN,
            },
            transfer_flags: 0,
            transfer_buffer_length: 64,
            start_frame: 0,
            number_of_packets: -1,
            interval: 6,
            setup: [0; 8],
        };
        let (ret, usb_in64, _) = submit_urb(&mut c, &hid_in_cmd, &[], &[]);
        assert_eq!(ret.status, 0);
        assert_eq!(usb_in64.len(), 64);
        assert_eq!(usb_in64[0], 0x01);
        assert_eq!(usb_in64[1], 0x40);
        assert_eq!(usb_in64[5], 0xFE);
        assert_eq!(usb_in64[8], 0x28);

        // 3f. HID Interrupt OUT (EP 0x03): game 0x02 adaptive trigger report -> BluetoothPacer
        let mut game_out48 = [0u8; 48];
        game_out48[0] = 0x02;
        game_out48[1] = 0x0C; // R2 + L2 triggers
        game_out48[11] = 0x26; // R2 pulse
        game_out48[22] = 0x21; // L2 continuous
        let hid_out_cmd = UsbipCmdSubmit {
            basic: UsbipHeaderBasic {
                command: USBIP_CMD_SUBMIT,
                seqnum: { let s = seq; seq += 1; s },
                devid,
                direction: USBIP_DIR_OUT,
                ep: EP_HID_INT_OUT,
            },
            transfer_flags: 0,
            transfer_buffer_length: 48,
            start_frame: 0,
            number_of_packets: -1,
            interval: 6,
            setup: [0; 8],
        };
        let (ret, _, _) = submit_urb(&mut c, &hid_out_cmd, &game_out48, &[]);
        assert_eq!(ret.status, 0);

        // 3g. UAC1 ISO OUT (EP 0x01): 4ch 48kHz PCM (2x 512-frame chunks) -> BluetoothPacer -> BT 0x39 packets!
        let mut iso_pcm = vec![0u8; TICK_INPUT_FRAMES * 2 * 8];
        for i in 0..(TICK_INPUT_FRAMES * 2) {
            let aud = ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / 48_000.0).sin() * 20000.0) as i16;
            let hap = ((2.0 * std::f64::consts::PI * 160.0 * i as f64 / 48_000.0).sin() * 24000.0) as i16;
            let off = i * 8;
            iso_pcm[off..off + 2].copy_from_slice(&aud.to_le_bytes());
            iso_pcm[off + 2..off + 4].copy_from_slice(&aud.to_le_bytes());
            iso_pcm[off + 4..off + 6].copy_from_slice(&hap.to_le_bytes());
            iso_pcm[off + 6..off + 8].copy_from_slice(&hap.to_le_bytes());
        }
        let half = iso_pcm.len() / 2;
        let iso_out_descs = [
            UsbipIsoPacketDescriptor { offset: 0, length: half as u32, actual_length: 0, status: 0 },
            UsbipIsoPacketDescriptor { offset: half as u32, length: half as u32, actual_length: 0, status: 0 },
        ];
        let iso_out_cmd = UsbipCmdSubmit {
            basic: UsbipHeaderBasic {
                command: USBIP_CMD_SUBMIT,
                seqnum: { let s = seq; seq += 1; s },
                devid,
                direction: USBIP_DIR_OUT,
                ep: EP_AUDIO_ISO_OUT,
            },
            transfer_flags: 0,
            transfer_buffer_length: iso_pcm.len() as i32,
            start_frame: 0,
            number_of_packets: 2,
            interval: 4,
            setup: [0; 8],
        };
        let (ret, _, ret_descs) = submit_urb(&mut c, &iso_out_cmd, &iso_pcm, &iso_out_descs);
        assert_eq!(ret.status, 0);
        assert_eq!(ret_descs.len(), 2);
        assert_eq!(ret_descs[0].actual_length, half as u32);
        assert_eq!(ret_descs[1].actual_length, half as u32);

        // 3h. UAC1 ISO IN (EP 0x82): 0xD4 mic Opus -> decoded PCM -> virtual USB microphone!
        pacer.feed_mic_opus_packet(&[MIC_SUBPACKET_TAG, 0xFF, 0xFE, 0x33, 0x44]);
        let iso_in_descs = [
            UsbipIsoPacketDescriptor { offset: 0, length: 192, actual_length: 0, status: 0 },
            UsbipIsoPacketDescriptor { offset: 192, length: 192, actual_length: 0, status: 0 },
        ];
        let iso_in_cmd = UsbipCmdSubmit {
            basic: UsbipHeaderBasic {
                command: USBIP_CMD_SUBMIT,
                seqnum: { let s = seq; seq += 1; s },
                devid,
                direction: USBIP_DIR_IN,
                ep: EP_MIC_ISO_IN,
            },
            transfer_flags: 0,
            transfer_buffer_length: 384,
            start_frame: 0,
            number_of_packets: 2,
            interval: 4,
            setup: [0; 8],
        };
        let (ret, mic_pcm, ret_in_descs) = submit_urb(&mut c, &iso_in_cmd, &[], &iso_in_descs);
        assert_eq!(ret.status, 0);
        assert_eq!(mic_pcm.len(), 384);
        assert_eq!(ret_in_descs[0].actual_length, 192);
        assert!(mic_pcm.iter().any(|&b| b != 0), "decoded 0xD4 mic PCM must stream over UAC1 ISO IN");

        // 3i. USBIP_CMD_UNLINK -> USBIP_RET_UNLINK
        let mut unlink_hdr = [0u8; USBIP_HEADER_LEN];
        unlink_hdr[0..20].copy_from_slice(
            &UsbipHeaderBasic {
                command: USBIP_CMD_UNLINK,
                seqnum: seq,
                devid,
                direction: 0,
                ep: 0,
            }
            .encode(),
        );
        unlink_hdr[20..24].copy_from_slice(&(seq - 1).to_be_bytes());
        c.write_all(&unlink_hdr).unwrap();
        let mut ret_unlink = [0u8; USBIP_HEADER_LEN];
        c.read_exact(&mut ret_unlink).unwrap();
        let rb = UsbipHeaderBasic::decode(&ret_unlink).unwrap();
        assert_eq!(rb.command, USBIP_RET_UNLINK);
        assert_eq!(rb.seqnum, seq);

        // Give pacer a brief window to flush the 0x02 adaptive trigger + 4ch ISO audio into BT reports
        std::thread::sleep(Duration::from_millis(80));
        let st = srv.stats();
        assert!(st.urbs_total >= 14);
        assert_eq!(st.hid_in_reports, 1);
        assert_eq!(st.hid_out_reports, 1);
        assert_eq!(st.iso_out_packets, 2);
        assert_eq!(st.iso_in_packets, 2);
        assert_eq!(st.unlinks_handled, 1);
        let pacer_snap = pacer.snapshot();
        assert!(
            pacer_snap.packets_39 > 0 || pacer_snap.packets_31 > 0 || pacer_snap.packets_32 > 0,
            "USB/IP HID OUT + 4ch ISO OUT must drive real BluetoothPacer output packets"
        );
        let captured_pkts = bt_captured.lock().unwrap();
        assert!(
            captured_pkts.iter().any(|p| p[0] == 0x39 || p[0] == 0x32 || p[0] == 0x31),
            "expected captured BT packets driven from USB/IP endpoints"
        );
    }

    #[test]
    fn win32_named_pipe_sddl_commands_snapshot_and_push_end_to_end() {
        let user_sid = current_user_sid_string().expect("current user SID must resolve");
        assert!(user_sid.starts_with("S-1-"), "unexpected SID: {user_sid}");
        let sddl = build_pipe_sddl_for_sid(&user_sid, None);
        assert!(sddl.contains("(A;;GA;;;SY)") && sddl.contains("(A;;GA;;;BA)"));
        if !user_sid.eq_ignore_ascii_case("S-1-5-18") {
            assert!(sddl.contains(&user_sid));
        }

        // Start ephemeral EngineHost + real Win32 NamedPipeServer on isolated test pipe
        let pipe_name = format!(r"\\.\pipe\DualFusionNative.UnitTest.{}", std::process::id());
        let host = Arc::new(EngineHost::start_ephemeral(AppConfig {
            output_mode: OutputMode::Ds5,
            bt_full_features: false,
            hidhide_enabled: false,
            auto_engage_bt_full: false,
            rumble_pct: 85,
            speaker_vol_pct: 80,
            use_report_39: true,
            ..AppConfig::default()
        }));
        let srv = NamedPipeServer::start(&pipe_name, Arc::clone(&host), None)
            .expect("Win32 NamedPipeServer must start with current-user SDDL");
        assert!(!srv.sddl().is_empty());

        // Client 1: PING + initial snapshot
        let mut cli = PipeEngineClient::connect(&pipe_name, 1000).expect("pipe client must connect");
        cli.ping().expect("PING -> PONG must succeed");
        let snap0 = cli.query_snapshot().expect("initial GET_SNAPSHOT must decode");
        assert_eq!(snap0.engine_mode, EngineRunMode::DaemonPipe);
        assert!(snap0.pipe_connected);
        assert_eq!(snap0.config.output_mode, OutputMode::Ds5);
        assert_eq!(snap0.config.rumble_pct, 85);

        // Client 2: concurrent real-time SUBSCRIBE push stream
        let mut sub = PipeEngineClient::connect(&pipe_name, 1000)
            .expect("second pipe client must connect")
            .into_subscription()
            .expect("SUBSCRIBE must succeed");
        let pushed0 = sub.next_snapshot().expect("initial pushed snapshot");
        assert_eq!(pushed0.config.output_mode, OutputMode::Ds5);

        // Client 1 sends bidirectional commands -> EngineHost applies & pushes to subscriber!
        cli.send_command(&ServiceCommand::SetOutputMode(OutputMode::Dse)).unwrap();
        cli.send_command(&ServiceCommand::SetRumblePct(63)).unwrap();
        cli.send_command(&ServiceCommand::SetSpeakerVolPct(44)).unwrap();
        cli.send_command(&ServiceCommand::SetAudioRoute(BtAudioRoute::Headphone)).unwrap();
        cli.send_command(&ServiceCommand::SetUseReport39(false)).unwrap();
        cli.send_command(&ServiceCommand::SetMicMuted(true)).unwrap();

        // Wait briefly for instant Condvar engine wake & verify via GET_SNAPSHOT
        let mut snap1 = cli.query_snapshot().unwrap();
        for _ in 0..20 {
            if snap1.config.output_mode == OutputMode::Dse
                && snap1.config.rumble_pct == 63
                && snap1.config.speaker_vol_pct == 44
                && snap1.config.bt_audio_route == BtAudioRoute::Headphone
                && !snap1.config.use_report_39
                && snap1.config.mic_muted
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
            snap1 = cli.query_snapshot().unwrap();
        }
        assert_eq!(snap1.config.output_mode, OutputMode::Dse);
        assert_eq!(snap1.config.rumble_pct, 63);
        assert_eq!(snap1.config.speaker_vol_pct, 44);
        assert_eq!(snap1.config.bt_audio_route, BtAudioRoute::Headphone);
        assert!(!snap1.config.use_report_39);
        assert!(snap1.config.mic_muted);

        // Verify pushed snapshot from SUBSCRIBE also reflects the new state
        let mut got_pushed_update = false;
        for _ in 0..8 {
            let p = sub.next_snapshot().expect("pushed snapshot must arrive");
            if p.config.output_mode == OutputMode::Dse && p.config.rumble_pct == 63 && !p.config.use_report_39 {
                got_pushed_update = true;
                break;
            }
        }
        assert!(got_pushed_update, "SUBSCRIBE stream must push updated EngineSnapshot");

        // Snapshot wire codec escaping roundtrip with special characters
        let mut special = snap1.clone();
        special.status_banner = "测试;特殊=字符%100\n换行".into();
        let decoded = decode_snapshot_ipc(&encode_snapshot_ipc(&special)).expect("snapshot codec roundtrip");
        assert_eq!(decoded.status_banner, special.status_banner);

        drop(sub);
        drop(cli);
        drop(srv);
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
            use_report_39: false,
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
            ServiceCommand::SetUseReport39(true),
            ServiceCommand::TriggerHapticsTest,
            ServiceCommand::TriggerSpeakerTest,
            ServiceCommand::TriggerAdaptiveTest,
            ServiceCommand::AudioGuardPromoteQuad,
            ServiceCommand::AudioGuardRestoreDefaults,
            ServiceCommand::RefreshEnvironment,
        ];
        for c in cmds {
            assert_eq!(ServiceCommand::decode_ipc_line(&c.encode_ipc_line()), Some(c));
        }

        // Verify v0.3.0 snapshot IPC roundtrip (polling_hz, hid_frames, opus_path, AudioGuard, service state)
        let mut snap = EngineSnapshot::default();
        snap.polling_hz = 1000;
        snap.hid_frames_total = 42_000;
        snap.drivers.opus_available = true;
        snap.drivers.opus_version = "libopus 1.5.2".into();
        snap.drivers.opus_path = r"C:\Users\Test\AppData\Local\Programs\DualFusion\opus.dll".into();
        snap.drivers.windows_service_installed = true;
        snap.drivers.windows_service_running = true;
        snap.audio_guard.channel_state = AudioChannelState::Quad4ChReady;
        snap.audio_guard.endpoint_name = "Speakers (Wireless Controller)".into();
        snap.audio_guard.channels = 4;
        snap.audio_guard.sample_rate = 48_000;
        snap.audio_guard.channel_mask = SPEAKER_MASK_QUAD;
        snap.audio_guard.volume_pct = 100;
        snap.audio_guard.is_virtual_bus = true;
        snap.audio_guard.default_render_name = "Realtek Speakers".into();
        snap.audio_guard.default_capture_name = "USB Microphone".into();
        snap.audio_guard.anti_hijack_armed = true;
        snap.audio_guard.restore_count = 3;
        snap.audio_guard.quad_promotions = 2;
        snap.audio_guard.policy_config_available = true;
        snap.audio_guard.last_action = "已升格 4ch Quad;无劫持=OK".into();

        let dec = decode_snapshot_ipc(&encode_snapshot_ipc(&snap)).expect("v0.3.0 snapshot IPC roundtrip");
        assert_eq!(dec.polling_hz, 1000);
        assert_eq!(dec.hid_frames_total, 42_000);
        assert_eq!(dec.drivers.opus_path, snap.drivers.opus_path);
        assert!(dec.drivers.windows_service_running);
        assert_eq!(dec.audio_guard.channel_state, AudioChannelState::Quad4ChReady);
        assert_eq!(dec.audio_guard.channels, 4);
        assert_eq!(dec.audio_guard.channel_mask, SPEAKER_MASK_QUAD);
        assert_eq!(dec.audio_guard.volume_pct, 100);
        assert!(dec.audio_guard.is_virtual_bus);
        assert_eq!(dec.audio_guard.restore_count, 3);
        assert_eq!(dec.audio_guard.quad_promotions, 2);
        assert_eq!(dec.audio_guard.last_action, snap.audio_guard.last_action);
    }

    #[test]
    fn polling_rate_meter_measures_250_500_1000hz_and_decays_to_zero() {
        for (target_hz, step_us) in [(250u16, 4_000u64), (500u16, 2_000u64), (1000u16, 1_000u64)] {
            let mut meter = PollingRateMeter::with_default_window();
            let mut hz = 0u16;
            let mut t = 1_000_000u64;
            for _ in 0..250 {
                hz = meter.record_at(t);
                t += step_us;
            }
            assert!(
                (hz as i32 - target_hz as i32).abs() <= 2,
                "expected ~{target_hz} Hz, got {hz} Hz"
            );
            // After 600 ms of idle silence, sliding window evicts stale samples -> 0 Hz
            assert_eq!(meter.rate_hz_at(t + 600_000), 0);
        }
    }

    #[test]
    fn high_priority_hid_reader_forwards_usbip_in_instantly_and_feeds_0xd4_mic() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        struct NullBtSink;
        impl BtOutputSink for NullBtSink {
            fn write_report(&mut self, _data: &[u8]) -> Result<(), String> {
                Ok(())
            }
        }

        // Mock physical DualSense stream emitting 500 Hz BT 0x31 gamepad frames + 0xD4 mic frames
        struct MockBtHidSource {
            tick: u64,
        }
        impl HidInputSource for MockBtHidSource {
            fn read_report_timeout(&mut self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize, String> {
                std::thread::sleep(Duration::from_millis(2));
                self.tick += 1;
                if self.tick % 5 == 0 {
                    // Emit authentic 78B BT 0x31 with 0xD4 wireless mic Opus uplink sub-packet
                    let mut pkt = [0u8; BT_FULL_REPORT_LEN];
                    pkt[0] = 0x31;
                    pkt[1] = 0x20; // low nibble != 0x01
                    pkt[3] = MIC_SUBPACKET_TAG;
                    pkt[4] = 0xF8;
                    pkt[5] = (self.tick & 0xFF) as u8;
                    let crc = crc32_with_prefix(CRC_SEED_BT_INPUT, &pkt[..74]);
                    pkt[74..78].copy_from_slice(&crc.to_le_bytes());
                    buf[..BT_FULL_REPORT_LEN].copy_from_slice(&pkt);
                    Ok(BT_FULL_REPORT_LEN)
                } else {
                    // Emit authentic 78B BT 0x31 gamepad report with dynamic LX and 85% charging battery
                    let mut pkt = [0u8; BT_FULL_REPORT_LEN];
                    pkt[0] = 0x31;
                    pkt[1] = (((self.tick & 0x0F) as u8) << 4) | 0x01;
                    pkt[2] = ((self.tick * 7) & 0xFF) as u8; // dynamic LX
                    pkt[6] = 0xAA; // LT
                    pkt[9] = 0x28; // Cross + neutral hat
                    pkt[54] = 0x18; // charging (status=1), level=8 => 85%
                    let crc = crc32_with_prefix(CRC_SEED_BT_INPUT, &pkt[..74]);
                    pkt[74..78].copy_from_slice(&crc.to_le_bytes());
                    buf[..BT_FULL_REPORT_LEN].copy_from_slice(&pkt);
                    Ok(BT_FULL_REPORT_LEN)
                }
            }
        }

        let pacer = BluetoothPacer::start(
            Box::new(NullBtSink),
            Box::new(MockOpusCodec::new()),
            Box::new(MockOpusCodec::new()),
            None,
            PacerConfig {
                allow_bt_mic: true,
                hidhide_active: true,
                ..PacerConfig::default()
            },
        )
        .expect("pacer start");
        pacer.set_mic_streaming(true);

        let srv = UsbipCompositeServer::start(
            ControllerModel::DualSense,
            0,
            Some(pacer.control_handle()),
        )
        .expect("usbip server start");
        let addr = format!("127.0.0.1:{}", srv.port());

        // Start dedicated high-priority physical HID reader wired directly to USB/IP & Pacer
        let reader = PhysicalHidReader::start(
            Box::new(MockBtHidSource { tick: 0 }),
            Some(srv.input_handle()),
            Some(pacer.control_handle()),
        )
        .expect("PhysicalHidReader start");

        // Import virtual DualSense over real loopback TCP & pull multiple live HID Interrupt IN frames
        let mut c = TcpStream::connect(&addr).unwrap();
        c.set_nodelay(true).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        c.write_all(&UsbipOpHeader::new(OP_REQ_IMPORT, 0).encode()).unwrap();
        let mut busid = [0u8; 32];
        busid[..3].copy_from_slice(b"1-1");
        c.write_all(&busid).unwrap();
        let mut rep = [0u8; 8 + USBIP_USB_DEVICE_WIRE_LEN];
        c.read_exact(&mut rep).unwrap();

        let devid = srv.identity().devid();
        let mut received_valid_frames = 0u32;
        let t_start = Instant::now();
        for seq in 1u32..=12 {
            let cmd = UsbipCmdSubmit {
                basic: UsbipHeaderBasic {
                    command: USBIP_CMD_SUBMIT,
                    seqnum: seq,
                    devid,
                    direction: USBIP_DIR_IN,
                    ep: EP_HID_INT_IN,
                },
                transfer_flags: 0,
                transfer_buffer_length: 64,
                start_frame: 0,
                number_of_packets: -1,
                interval: 1,
                setup: [0; 8],
            };
            c.write_all(&cmd.encode()).unwrap();
            let mut ret_raw = [0u8; USBIP_HEADER_LEN];
            c.read_exact(&mut ret_raw).unwrap();
            let ret = UsbipRetSubmit::decode(&ret_raw);
            assert_eq!(ret.status, 0);
            assert_eq!(ret.actual_length, 64);
            let mut payload = [0u8; 64];
            c.read_exact(&mut payload).unwrap();
            assert_eq!(payload[0], 0x01);
            if payload[5] == 0xAA && payload[8] == 0x28 {
                received_valid_frames += 1;
            }
        }
        let elapsed_ms = t_start.elapsed().as_millis();
        assert!(received_valid_frames >= 6, "expected live forwarded gamepad frames, got {received_valid_frames}");
        assert!(elapsed_ms < 500, "instant wakeup forwarding must be fast, took {elapsed_ms} ms");

        // Let sliding-window polling meter accumulate enough span and verify telemetry + 0xD4 mic direct feed
        std::thread::sleep(Duration::from_millis(60));
        let tel = reader.telemetry();
        assert!(tel.frames_total >= 15, "frames_total={}", tel.frames_total);
        assert!(tel.mic_frames_total >= 3, "mic_frames_total={}", tel.mic_frames_total);
        assert!(tel.polling_hz > 50, "expected real-time polling_hz > 50, got {}", tel.polling_hz);
        assert_eq!(tel.battery_pct, Some(85));
        assert!(tel.charging);
        assert!(!tel.io_error);

        let psnap = pacer.snapshot();
        assert!(psnap.mic_packets >= 3, "0xD4 mic packets must feed BluetoothPacer directly");
        assert!(psnap.mic_decoded >= 3, "0xD4 mic packets must decode immediately");

        reader.set_targets(None, None);
        drop(reader);
    }

    #[test]
    fn audio_guard_waveformat_vid_pid_and_anti_hijack_logic() {
        // 1. Exact 40-byte WAVEFORMATEXTENSIBLE construction (Quad 48kHz 16-bit PCM & 32-bit Float)
        let pcm_quad = WaveFormatExtensible::quad_48khz_16bit_pcm();
        let pcm_bytes = pcm_quad.to_bytes();
        assert_eq!(pcm_bytes.len(), 40);
        let parsed_pcm = parse_wave_format(&pcm_bytes).expect("parse 40B PCM Quad");
        assert_eq!(parsed_pcm.format_tag, WAVE_FORMAT_EXTENSIBLE);
        assert_eq!(parsed_pcm.channels, 4);
        assert_eq!(parsed_pcm.sample_rate, 48_000);
        assert_eq!(parsed_pcm.bits_per_sample, 16);
        assert_eq!(parsed_pcm.cb_size, 22);
        assert_eq!(parsed_pcm.valid_bits, 16);
        assert_eq!(parsed_pcm.channel_mask, SPEAKER_MASK_QUAD);
        assert_eq!(parsed_pcm.sub_format, KSDATAFORMAT_SUBTYPE_PCM);
        assert!(parsed_pcm.is_quad_48k_ready());
        assert_eq!(parsed_pcm.channel_state(), AudioChannelState::Quad4ChReady);

        let flt_quad = WaveFormatExtensible::quad_48khz_32bit_float();
        let parsed_flt = parse_wave_format(&flt_quad.to_bytes()).expect("parse 40B Float Quad");
        assert_eq!(parsed_flt.channels, 4);
        assert_eq!(parsed_flt.bits_per_sample, 32);
        assert_eq!(parsed_flt.channel_mask, SPEAKER_MASK_QUAD);
        assert_eq!(parsed_flt.sub_format, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
        assert!(parsed_flt.is_quad_48k_ready());

        // 18-byte 2ch Stereo PCM must report Stereo2Ch (needs promotion)
        let mut stereo18 = [0u8; 18];
        stereo18[0..2].copy_from_slice(&WAVE_FORMAT_PCM.to_le_bytes());
        stereo18[2..4].copy_from_slice(&2u16.to_le_bytes());
        stereo18[4..8].copy_from_slice(&48_000u32.to_le_bytes());
        stereo18[14..16].copy_from_slice(&16u16.to_le_bytes());
        let parsed_st = parse_wave_format(&stereo18).expect("parse 18B Stereo");
        assert_eq!(parsed_st.channels, 2);
        assert_eq!(parsed_st.channel_mask, SPEAKER_MASK_STEREO);
        assert!(!parsed_st.is_quad_48k_ready());
        assert_eq!(parsed_st.channel_state(), AudioChannelState::Stereo2Ch);
        assert!(parse_wave_format(&stereo18[..10]).is_none());

        // 2. VID_054C & PID_0CE6/0DF2 + virtual usbip-win2 bus matching
        assert_eq!(
            match_dualsense_vid_pid(r"USB\VID_054C&PID_0CE6&MI_00\6&1A2B3C&0&0000"),
            Some(ControllerModel::DualSense)
        );
        assert_eq!(
            match_dualsense_vid_pid(r"usb\vid_054c&pid_0df2&mi_00\7&99"),
            Some(ControllerModel::DualSenseEdge)
        );
        assert_eq!(match_dualsense_vid_pid(r"HDAUDIO\FUNC_01&VEN_10EC&DEV_0897"), None);

        let virt_match = classify_audio_endpoint(
            "Speakers (2- Wireless Controller)",
            &[
                r"USB\VID_054C&PID_0DF2&MI_00\7&12345&0&0000".into(),
                r"USB\VID_054C&PID_0DF2\DFNATIVE0002".into(),
                r"ROOT\USBIP_WIN2\0000".into(),
            ],
        );
        assert!(virt_match.is_dualsense);
        assert_eq!(virt_match.model, Some(ControllerModel::DualSenseEdge));
        assert!(virt_match.is_virtual_bus);

        let phys_match = classify_audio_endpoint(
            "Speakers (Wireless Controller)",
            &[
                r"USB\VID_054C&PID_0CE6&MI_00\6&12345&0&0000".into(),
                r"PCI\VEN_8086&DEV_A36D\3&11583659&0&A0".into(),
            ],
        );
        assert!(phys_match.is_dualsense);
        assert_eq!(phys_match.model, Some(ControllerModel::DualSense));
        assert!(!phys_match.is_virtual_bus);

        let realtek = classify_audio_endpoint(
            "Speakers (Realtek(R) Audio)",
            &[r"HDAUDIO\FUNC_01&VEN_10EC&DEV_1220".into()],
        );
        assert!(!realtek.is_dualsense);
        assert!(!realtek.is_virtual_bus);

        // 3. Anti-Hijack default endpoint snapshot & selective restore planning
        let mut saved = DefaultAudioSnapshot::default();
        saved.render.console = "{0.0.0.00000000}.{realtek-spk}".into();
        saved.render.multimedia = "{0.0.0.00000000}.{realtek-spk}".into();
        saved.render.communications = "{0.0.0.00000000}.{headset-comm}".into();
        saved.capture.console = "{0.0.1.00000000}.{yeti-mic}".into();
        saved.capture.multimedia = "{0.0.1.00000000}.{yeti-mic}".into();
        saved.capture.communications = "{0.0.1.00000000}.{yeti-mic}".into();

        let mut hijacked = saved.clone();
        hijacked.render.console = "{0.0.0.00000000}.{dualsense-virt-spk}".into();
        hijacked.render.multimedia = "{0.0.0.00000000}.{dualsense-virt-spk}".into();
        hijacked.capture.communications = "{0.0.1.00000000}.{dualsense-virt-mic}".into();

        let is_ds = |id: &str| id.contains("dualsense");
        let plan = plan_anti_hijack_restores(&saved, &hijacked, is_ds);
        assert_eq!(plan.total(), 3);
        assert_eq!(
            plan.render_restores,
            vec![
                (AudioRole::Console, "{0.0.0.00000000}.{realtek-spk}".into()),
                (AudioRole::Multimedia, "{0.0.0.00000000}.{realtek-spk}".into()),
            ]
        );
        assert_eq!(
            plan.capture_restores,
            vec![(
                AudioRole::Communications,
                "{0.0.1.00000000}.{yeti-mic}".into()
            )]
        );

        // When user switches to another non-DualSense device manually, Anti-Hijack MUST NOT interfere!
        let mut user_switched = saved.clone();
        user_switched.render.console = "{0.0.0.00000000}.{hdmi-monitor}".into();
        assert!(plan_anti_hijack_restores(&saved, &user_switched, is_ds).is_empty());

        // 4. Safe 100% read-only live COM inspection smoke (never mutates OS audio endpoints!)
        let _ro = AudioGuard::new().inspect_readonly();
    }

    #[test]
    fn windows_service_scm_cmdline_and_sid_sddl_builder() {
        let exe = Path::new(r"C:\Program Files\DualFusion Native\dualfusion-native.exe");
        let sid = "S-1-5-21-1234567890-2345678901-3456789012-1001";
        assert!(is_valid_windows_sid(sid));
        assert!(!is_valid_windows_sid("S-1-5-21-1001; rm -rf /"));
        assert!(!is_valid_windows_sid("invalid-sid"));

        assert_eq!(
            build_service_binary_path(exe, Some(sid)),
            format!(r#""C:\Program Files\DualFusion Native\dualfusion-native.exe" --service --pipe-user-sid {sid}"#)
        );
        assert_eq!(
            build_service_binary_path(exe, None),
            r#""C:\Program Files\DualFusion Native\dualfusion-native.exe" --service"#
        );
        assert_eq!(
            build_service_binary_path(exe, Some("bad sid")),
            r#""C:\Program Files\DualFusion Native\dualfusion-native.exe" --service"#
        );

        // LocalSystem service SDDL grants SY + BA Full Access and interactive user SID R/W
        let svc_sddl = build_pipe_sddl_for_sid("S-1-5-18", Some(sid));
        assert_eq!(
            svc_sddl,
            format!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;{sid})")
        );

        // Read-only SCM query never modifies registered Windows services
        let _state = query_windows_service_state();
    }

    #[test]
    fn opus_dll_multipath_discovery_order_and_dedup() {
        let paths = build_candidate_opus_paths(
            Some(r"D:\custom\my_opus.dll"),
            Some(Path::new(r"D:\app")),
            Some(Path::new(r"D:\work")),
            Some(r"C:\Users\Demo\AppData\Local"),
        );
        let strs: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        assert_eq!(strs[0], r"D:\custom\my_opus.dll");
        assert_eq!(strs[1], r"D:\app\opus.dll");
        assert_eq!(strs[2], r"D:\app\libopus-0.dll");
        assert_eq!(strs[3], r"D:\work\opus.dll");
        assert_eq!(strs[4], r"D:\work\libopus-0.dll");
        assert_eq!(
            strs[5],
            r"C:\Users\Demo\AppData\Local\Programs\DualFusion\opus.dll"
        );
        assert_eq!(
            strs[6],
            r"C:\Users\Demo\AppData\Local\Programs\DualFusion\libopus-0.dll"
        );
        assert_eq!(strs[7], "opus.dll");
        assert_eq!(strs[8], "libopus-0.dll");

        // Directory override expands to opus.dll & libopus-0.dll, and duplicate exe_dir == cwd deduplicates
        let dir_paths = build_candidate_opus_paths(
            Some(r"D:\opus_dir"),
            Some(Path::new(r"D:\same")),
            Some(Path::new(r"D:\same")),
            None,
        );
        let dstrs: Vec<String> = dir_paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        assert_eq!(dstrs[0], r"D:\opus_dir\opus.dll");
        assert_eq!(dstrs[1], r"D:\opus_dir\libopus-0.dll");
        assert_eq!(
            dstrs.iter().filter(|s| s.eq_ignore_ascii_case(r"D:\same\opus.dll")).count(),
            1
        );
    }
}
