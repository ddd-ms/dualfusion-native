//! Clean Engine-UI separation layer (`EngineHost` + `ServiceCommand` + `EngineSnapshot`)
//! with Named Pipe IPC wire codec (`\\.\pipe\DualFusionNative.Engine`) ready for future
//! UAC-free Windows Service deployment.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::bluetooth::{probe_bluetooth_environment, BluetoothEnvironment, BtOnboardingFsm, OnboardingStep};
use crate::config::AppConfig;
use crate::dsp::try_extract_bt_mic_packet;
use crate::hid::{enumerate_physical_controllers, HidControllerStream, ProbedController};
use crate::hidhide::{recover_journal, HidHideTakeover};
use crate::opus::{DynamicOpusDecoder, DynamicOpusEncoder};
use crate::pacer::{BluetoothPacer, PacerConfig, PacerSnapshot};
use crate::protocol::{BtAudioRoute, ControllerModel, InputFrame, OutputMode, Transport};
use crate::usbip::{inspect_driver_stack, DriverStackStatus};

pub const SERVICE_PIPE_NAME: &str = r"\\.\pipe\DualFusionNative.Engine";

/// Commands accepted by the engine core from either in-process Direct2D UI or future Service IPC pipe.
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
    TriggerHapticsTest,
    TriggerSpeakerTest,
    TriggerAdaptiveTest,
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
            Self::TriggerHapticsTest => "TEST_HAP".into(),
            Self::TriggerSpeakerTest => "TEST_SPK".into(),
            Self::TriggerAdaptiveTest => "TEST_TRIG".into(),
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
            "TEST_HAP" => Some(Self::TriggerHapticsTest),
            "TEST_SPK" => Some(Self::TriggerSpeakerTest),
            "TEST_TRIG" => Some(Self::TriggerAdaptiveTest),
            "REFRESH" => Some(Self::RefreshEnvironment),
            _ => None,
        }
    }
}

/// Immutable snapshot read by the Direct2D UI & system tray on every paint/refresh tick.
#[derive(Debug, Clone)]
pub struct EngineSnapshot {
    pub config: AppConfig,
    pub connected: bool,
    pub model: Option<ControllerModel>,
    pub transport: Option<Transport>,
    pub battery_pct: Option<u8>,
    pub charging: bool,
    pub device_path: String,
    pub hidhide_active: bool,
    pub hidhide_warning: String,
    pub bt_env: BluetoothEnvironment,
    pub onboarding_step: OnboardingStep,
    pub drivers: DriverStackStatus,
    pub pacer: PacerSnapshot,
    pub status_banner: String,
}

impl Default for EngineSnapshot {
    fn default() -> Self {
        Self {
            config: AppConfig::default(),
            connected: false,
            model: None,
            transport: None,
            battery_pct: None,
            charging: false,
            device_path: String::new(),
            hidhide_active: false,
            hidhide_warning: String::new(),
            bt_env: BluetoothEnvironment::default(),
            onboarding_step: OnboardingStep::PairGuideCreatePs,
            drivers: DriverStackStatus::default(),
            pacer: PacerSnapshot::default(),
            status_banner: "等待 DualSense 手柄接入…".into(),
        }
    }
}

struct HostInner {
    snapshot: Mutex<EngineSnapshot>,
    commands: Mutex<Vec<ServiceCommand>>,
    stop: AtomicBool,
}

/// Decoupled native engine host managing hardware discovery, Bluetooth pacer, HidHide, and onboarding FSM.
pub struct EngineHost {
    inner: Arc<HostInner>,
    worker: Option<JoinHandle<()>>,
}

impl EngineHost {
    pub fn start(initial_config: AppConfig) -> Self {
        // Recover any orphaned HidHide lease left by an unexpected crash before opening HID handles.
        let _ = recover_journal(None);

        let initial_snap = EngineSnapshot {
            config: initial_config,
            ..Default::default()
        };
        let inner = Arc::new(HostInner {
            snapshot: Mutex::new(initial_snap),
            commands: Mutex::new(vec![ServiceCommand::RefreshEnvironment]),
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
        }
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        self.inner
            .snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl Drop for EngineHost {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Release);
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
    let mut pacer: Option<BluetoothPacer> = None;
    let mut active_dev: Option<ProbedController> = None;
    let mut read_stream: Option<HidControllerStream> = None;
    let mut last_batt: Option<u8> = None;
    let mut last_charging = false;
    let mut bt_env = probe_bluetooth_environment();
    let mut drivers = inspect_driver_stack();
    let mut last_env_probe = Instant::now();
    let mut last_hid_probe = Instant::now() - Duration::from_secs(2);
    let mut status_banner = "等待 DualSense 手柄接入…".to_string();
    let mut hidhide_warning = String::new();
    let mut read_buf = [0u8; 128];

    while !inner.stop.load(Ordering::Acquire) {
        let mut config_dirty = false;
        let mut force_env_refresh = false;

        // 1. Drain UI / Service IPC commands
        let pending_cmds: Vec<ServiceCommand> = inner
            .commands
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();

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
                        status_banner = "正在发送 0x36 Opus 扬声器测试音…".into();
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
                ServiceCommand::RefreshEnvironment => {
                    force_env_refresh = true;
                }
            }
        }

        if config_dirty {
            let _ = cfg.save_default();
            if let Some(ref p) = pacer {
                p.update_config(&pacer_cfg_from(&cfg, takeover.is_active()));
            }
        }

        // 2. Periodically refresh Bluetooth adapter/devices & Windows driver stack
        if force_env_refresh || last_env_probe.elapsed() >= Duration::from_secs(2) {
            bt_env = probe_bluetooth_environment();
            drivers = inspect_driver_stack();
            last_env_probe = Instant::now();
        }

        // 3. Periodically probe physical DualSense HID devices
        if force_env_refresh || last_hid_probe.elapsed() >= Duration::from_millis(850) {
            let found = enumerate_physical_controllers().into_iter().next();
            let path_changed = match (&active_dev, &found) {
                (Some(a), Some(b)) => !a.device_path.eq_ignore_ascii_case(&b.device_path),
                (None, Some(_)) | (Some(_), None) => true,
                (None, None) => false,
            };
            if path_changed {
                pacer = None;
                read_stream = None;
                takeover.release();
                last_batt = None;
                last_charging = false;
                active_dev = found;
                if let Some(ref dev) = active_dev {
                    if let Ok(s) = HidControllerStream::open(dev, true) {
                        read_stream = Some(s);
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

        // 4. Manage HidHide & Bluetooth Pacer lifecycle based on active controller + config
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
            let _ = cfg.save_default();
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
            } else if (!cfg.hidhide_enabled || !cfg.output_mode.is_virtual()) && takeover.is_active() {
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
                        pacer = Some(p);
                    }
                }
            } else if !want_pacer && pacer.is_some() {
                pacer = None;
            }
        }

        // 5. Overlapped bounded-timeout poll for battery & 0xD4 mic telemetry when stream is open
        if let Some(ref mut s) = read_stream {
            if let Ok(n) = s.read_report_timeout(&mut read_buf, 25) {
                if n > 0 {
                    let raw = &read_buf[..n];
                    if let Some(mic_opus) = try_extract_bt_mic_packet(raw) {
                        if let Some(ref p) = pacer {
                            p.feed_mic_opus_packet(mic_opus);
                        }
                    } else if let Some(frame) = InputFrame::parse(raw) {
                        if frame.battery_pct.is_some() {
                            last_batt = frame.battery_pct;
                            last_charging = frame.charging;
                        }
                    }
                }
            }
        }

        // 6. Publish snapshot to UI / Tray
        if let Ok(mut snap) = inner.snapshot.lock() {
            snap.config = cfg.clone();
            snap.connected = active_dev.is_some();
            snap.model = active_dev.as_ref().map(|d| d.model);
            snap.transport = active_dev.as_ref().map(|d| d.transport);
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
            snap.status_banner = status_banner.clone();
        }

        thread::sleep(Duration::from_millis(60));
    }

    drop(pacer);
    takeover.release();
}
