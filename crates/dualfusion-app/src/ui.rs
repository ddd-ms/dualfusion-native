//! Hardware-accelerated Direct2D + DirectWrite modern dark UI for DualFusion Native.
//! Supports Per-Monitor HiDPI, hover states, mode switching, BT full-feature controls,
//! 3-step First-Time Bluetooth Onboarding Wizard, and driver stack diagnostics.

use std::sync::{Arc, Mutex};

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F,
    D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget, ID2D1SolidColorBrush,
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

use dualfusion_core::audio_guard::AudioChannelState;
use dualfusion_core::bluetooth::{open_windows_bluetooth_settings, OnboardingStep};
use dualfusion_core::protocol::{BtAudioRoute, OutputMode, Transport};
use dualfusion_core::service::{
    current_user_sid_string, install_windows_service, is_process_elevated,
    query_windows_service_state, run_self_elevated_action, start_windows_service,
    stop_windows_service, uninstall_windows_service, EngineController, EngineRunMode,
    EngineSnapshot, ServiceCommand, SERVICE_PIPE_NAME, WINDOWS_SERVICE_NAME,
};
use dualfusion_core::usbip::{
    open_hidhide_install_guide, open_usbip_install_guide, open_vigem_install_guide, DriverState,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiTab {
    Dashboard,
    BluetoothGuide,
    Drivers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAction {
    SelectTab(UiTab),
    SetMode(OutputMode),
    ToggleBtFull,
    ToggleHidHide,
    ToggleAudioRoute,
    ToggleBtMic,
    AdjustRumble(i8),
    AdjustSpeakerVol(i8),
    TestHaptics,
    TestSpeaker,
    TestTriggers,
    OpenBtSettings,
    RefreshEnv,
    InstallUsbip,
    InstallHidHide,
    InstallVigem,
    AudioGuardPromoteQuad,
    AudioGuardRestoreDefaults,
    ServiceInstall,
    ServiceStart,
    ServiceStop,
    ServiceUninstall,
}

#[derive(Debug, Clone, Copy)]
struct HitRegion {
    rect: D2D_RECT_F,
    action: UiAction,
}

struct Palette {
    bg: D2D1_COLOR_F,
    card: D2D1_COLOR_F,
    card_elevated: D2D1_COLOR_F,
    border: D2D1_COLOR_F,
    accent: D2D1_COLOR_F,
    accent_hover: D2D1_COLOR_F,
    cyan: D2D1_COLOR_F,
    emerald: D2D1_COLOR_F,
    amber: D2D1_COLOR_F,
    rose: D2D1_COLOR_F,
    text: D2D1_COLOR_F,
    text_muted: D2D1_COLOR_F,
    pill_bg: D2D1_COLOR_F,
    pill_hover: D2D1_COLOR_F,
}

const PALETTE: Palette = Palette {
    bg: rgba(0x0B, 0x0F, 0x1A, 1.0),
    card: rgba(0x13, 0x1A, 0x2B, 1.0),
    card_elevated: rgba(0x19, 0x23, 0x38, 1.0),
    border: rgba(0x2A, 0x38, 0x56, 1.0),
    accent: rgba(0x2F, 0x7A, 0xFF, 1.0),
    accent_hover: rgba(0x4B, 0x8F, 0xFF, 1.0),
    cyan: rgba(0x22, 0xD3, 0xEE, 1.0),
    emerald: rgba(0x10, 0xB9, 0x81, 1.0),
    amber: rgba(0xF5, 0x9E, 0x0B, 1.0),
    rose: rgba(0xF4, 0x3F, 0x5E, 1.0),
    text: rgba(0xF1, 0xF5, 0xF9, 1.0),
    text_muted: rgba(0x94, 0xA3, 0xB8, 1.0),
    pill_bg: rgba(0x1B, 0x25, 0x3B, 1.0),
    pill_hover: rgba(0x24, 0x33, 0x50, 1.0),
};

const fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: (r as f32) / 255.0,
        g: (g as f32) / 255.0,
        b: (b as f32) / 255.0,
        a,
    }
}

pub struct Direct2dUi {
    d2d_factory: ID2D1Factory,
    dwrite_factory: IDWriteFactory,
    rt: Option<ID2D1HwndRenderTarget>,
    fmt_title: IDWriteTextFormat,
    fmt_section: IDWriteTextFormat,
    fmt_body: IDWriteTextFormat,
    fmt_small: IDWriteTextFormat,
    fmt_center: IDWriteTextFormat,
    fmt_center_bold: IDWriteTextFormat,
    active_tab: UiTab,
    hover_pos: Option<(f32, f32)>,
    hit_regions: Vec<HitRegion>,
    dpi_scale: f32,
    service_feedback: Arc<Mutex<String>>,
}

impl Direct2dUi {
    pub fn new(dpi_scale: f32) -> Result<Self, String> {
        let d2d_factory: ID2D1Factory = unsafe {
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
        }
        .map_err(|e| format!("D2D1CreateFactory failed: {e}"))?;

        let dwrite_factory: IDWriteFactory = unsafe {
            DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
        }
        .map_err(|e| format!("DWriteCreateFactory failed: {e}"))?;

        let fmt_title = make_format(&dwrite_factory, 19.0, DWRITE_FONT_WEIGHT_BOLD, false)?;
        let fmt_section = make_format(&dwrite_factory, 13.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, false)?;
        let fmt_body = make_format(&dwrite_factory, 12.5, DWRITE_FONT_WEIGHT_NORMAL, false)?;
        let fmt_small = make_format(&dwrite_factory, 11.0, DWRITE_FONT_WEIGHT_NORMAL, false)?;
        let fmt_center = make_format(&dwrite_factory, 12.0, DWRITE_FONT_WEIGHT_NORMAL, true)?;
        let fmt_center_bold = make_format(&dwrite_factory, 12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, true)?;

        Ok(Self {
            d2d_factory,
            dwrite_factory,
            rt: None,
            fmt_title,
            fmt_section,
            fmt_body,
            fmt_small,
            fmt_center,
            fmt_center_bold,
            active_tab: UiTab::Dashboard,
            hover_pos: None,
            hit_regions: Vec::with_capacity(48),
            dpi_scale: dpi_scale.max(1.0),
            service_feedback: Arc::new(Mutex::new(String::new())),
        })
    }

    pub fn set_dpi_scale(&mut self, scale: f32) {
        self.dpi_scale = scale.max(1.0);
        if let Some(ref rt) = self.rt {
            let dpi = 96.0 * self.dpi_scale;
            unsafe { rt.SetDpi(dpi, dpi) };
        }
    }

    pub fn set_hover_px(&mut self, x_px: i32, y_px: i32) -> bool {
        let x = (x_px as f32) / self.dpi_scale;
        let y = (y_px as f32) / self.dpi_scale;
        let prev = self.hover_action();
        self.hover_pos = Some((x, y));
        prev != self.hover_action()
    }

    pub fn clear_hover(&mut self) -> bool {
        let had = self.hover_pos.is_some();
        self.hover_pos = None;
        had
    }

    pub fn hover_action(&self) -> Option<UiAction> {
        let (x, y) = self.hover_pos?;
        self.hit_at(x, y)
    }

    fn hit_at(&self, x: f32, y: f32) -> Option<UiAction> {
        for r in self.hit_regions.iter().rev() {
            if x >= r.rect.left && x <= r.rect.right && y >= r.rect.top && y <= r.rect.bottom {
                return Some(r.action);
            }
        }
        None
    }

    pub fn on_click_px(&mut self, x_px: i32, y_px: i32, host: &EngineController, snap: &EngineSnapshot) -> bool {
        let x = (x_px as f32) / self.dpi_scale;
        let y = (y_px as f32) / self.dpi_scale;
        let Some(action) = self.hit_at(x, y) else {
            return false;
        };
        match action {
            UiAction::SelectTab(tab) => {
                self.active_tab = tab;
            }
            UiAction::SetMode(m) => host.send(ServiceCommand::SetOutputMode(m)),
            UiAction::ToggleBtFull => {
                host.send(ServiceCommand::SetBtFullFeatures(!snap.config.bt_full_features));
            }
            UiAction::ToggleHidHide => {
                host.send(ServiceCommand::SetHidHideEnabled(!snap.config.hidhide_enabled));
            }
            UiAction::ToggleAudioRoute => {
                let next = match snap.config.bt_audio_route {
                    BtAudioRoute::Speaker => BtAudioRoute::Headphone,
                    BtAudioRoute::Headphone => BtAudioRoute::Speaker,
                };
                host.send(ServiceCommand::SetAudioRoute(next));
            }
            UiAction::ToggleBtMic => {
                host.send(ServiceCommand::SetAllowBtMic(!snap.config.allow_bt_mic));
            }
            UiAction::AdjustRumble(delta) => {
                let v = (snap.config.rumble_pct as i32 + delta as i32).clamp(0, 100) as u8;
                host.send(ServiceCommand::SetRumblePct(v));
            }
            UiAction::AdjustSpeakerVol(delta) => {
                let v = (snap.config.speaker_vol_pct as i32 + delta as i32).clamp(0, 100) as u8;
                host.send(ServiceCommand::SetSpeakerVolPct(v));
            }
            UiAction::TestHaptics => host.send(ServiceCommand::TriggerHapticsTest),
            UiAction::TestSpeaker => host.send(ServiceCommand::TriggerSpeakerTest),
            UiAction::TestTriggers => host.send(ServiceCommand::TriggerAdaptiveTest),
            UiAction::OpenBtSettings => {
                let _ = open_windows_bluetooth_settings();
            }
            UiAction::RefreshEnv => host.send(ServiceCommand::RefreshEnvironment),
            UiAction::InstallUsbip => {
                let _ = open_usbip_install_guide();
            }
            UiAction::InstallHidHide => {
                let _ = open_hidhide_install_guide();
            }
            UiAction::InstallVigem => {
                let _ = open_vigem_install_guide();
            }
            UiAction::AudioGuardPromoteQuad => {
                host.send(ServiceCommand::AudioGuardPromoteQuad);
            }
            UiAction::AudioGuardRestoreDefaults => {
                host.send(ServiceCommand::AudioGuardRestoreDefaults);
            }
            UiAction::ServiceInstall
            | UiAction::ServiceStart
            | UiAction::ServiceStop
            | UiAction::ServiceUninstall => {
                self.dispatch_service_lifecycle_action(action);
                host.send(ServiceCommand::RefreshEnvironment);
            }
        }
        true
    }

    fn dispatch_service_lifecycle_action(&self, action: UiAction) {
        let feedback = Arc::clone(&self.service_feedback);
        let (flag, label) = match action {
            UiAction::ServiceInstall => ("--install-service", "安装免 UAC 后台服务"),
            UiAction::ServiceStart => ("--start-service", "启动后台服务"),
            UiAction::ServiceStop => ("--stop-service", "停止后台服务"),
            UiAction::ServiceUninstall => ("--uninstall-service", "卸载后台服务"),
            _ => return,
        };
        if let Ok(mut g) = feedback.lock() {
            *g = format!("正在执行：{label}…");
        }
        let user_sid = current_user_sid_string().ok();
        let _ = std::thread::Builder::new()
            .name("dualfusion-scm-ui".into())
            .spawn(move || {
                let outcome = if is_process_elevated() {
                    match action {
                        UiAction::ServiceInstall => std::env::current_exe()
                            .map_err(|e| format!("获取路径失败：{e}"))
                            .and_then(|exe| install_windows_service(&exe, user_sid.as_deref())),
                        UiAction::ServiceStart => start_windows_service(),
                        UiAction::ServiceStop => stop_windows_service(),
                        UiAction::ServiceUninstall => uninstall_windows_service(),
                        _ => Err("未知服务操作".into()),
                    }
                } else {
                    let mut params = format!("{flag} --no-elevate");
                    if action == UiAction::ServiceInstall {
                        if let Some(ref sid) = user_sid {
                            params.push_str(&format!(" --pipe-user-sid {sid}"));
                        }
                    }
                    match run_self_elevated_action(&params) {
                        Ok(0) => Ok(format!(
                            "已完成{label}（当前：{}）",
                            query_windows_service_state().label_zh()
                        )),
                        Ok(code) => Err(format!("{label}失败（退出码 {code}）")),
                        Err(e) => Err(e),
                    }
                };
                if let Ok(mut g) = feedback.lock() {
                    *g = match outcome {
                        Ok(msg) => msg,
                        Err(err) => err,
                    };
                }
            });
    }

    pub fn resize(&mut self, width_px: u32, height_px: u32) {
        if let Some(ref rt) = self.rt {
            let size = D2D_SIZE_U {
                width: width_px.max(1),
                height: height_px.max(1),
            };
            let _ = unsafe { rt.Resize(&size) };
        }
    }

    /// Releases the GPU swapchain render target while hidden in the system tray to minimize background RAM.
    pub fn release_render_target(&mut self) {
        self.rt = None;
    }

    fn ensure_target(&mut self, hwnd: HWND) -> Result<(), String> {
        if self.rt.is_some() {
            return Ok(());
        }
        let mut rc = RECT::default();
        let _ = unsafe { GetClientRect(hwnd, &mut rc) };
        let w = (rc.right - rc.left).max(1) as u32;
        let h = (rc.bottom - rc.top).max(1) as u32;

        let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0 * self.dpi_scale,
            dpiY: 96.0 * self.dpi_scale,
            ..Default::default()
        };
        let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: D2D_SIZE_U { width: w, height: h },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        let rt = unsafe { self.d2d_factory.CreateHwndRenderTarget(&rt_props, &hwnd_props) }
            .map_err(|e| format!("CreateHwndRenderTarget failed: {e}"))?;
        self.rt = Some(rt);
        Ok(())
    }

    pub fn paint(&mut self, hwnd: HWND, snap: &EngineSnapshot) {
        if self.ensure_target(hwnd).is_err() {
            return;
        }
        let Some(rt) = self.rt.clone() else {
            return;
        };

        let size = unsafe { rt.GetSize() };
        let w = size.width.max(480.0);
        let h = size.height.max(420.0);
        let hover = self.hover_pos;
        self.hit_regions.clear();

        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&PALETTE.bg));
        }

        let Some(brush) = (unsafe { rt.CreateSolidColorBrush(&PALETTE.text, None) }).ok() else {
            unsafe {
                let _ = rt.EndDraw(None, None);
            }
            return;
        };

        let pad = 20.0f32;
        let content_w = w - pad * 2.0;

        // ==================== 1. HEADER & TABS ====================
        draw_dualsense_glyph(&rt, &brush, pad + 18.0, 32.0);
        draw_text(
            &rt,
            &brush,
            &self.fmt_title,
            "DualFusion Native",
            rect(pad + 44.0, 14.0, 260.0, 40.0),
            PALETTE.text,
        );
        draw_text(
            &rt,
            &brush,
            &self.fmt_small,
            "原生零运行时 · Direct2D · 蓝牙满血引擎",
            rect(pad + 44.0, 38.0, 310.0, 56.0),
            PALETTE.text_muted,
        );

        let tabs = [
            (UiTab::Dashboard, "主控台", 84.0f32),
            (UiTab::BluetoothGuide, "首次蓝牙引导", 112.0f32),
            (UiTab::Drivers, "驱动与诊断", 98.0f32),
        ];
        let mut tx = w - pad - (84.0 + 112.0 + 98.0 + 16.0);
        for (tab, label, tw) in tabs {
            let r = rect(tx, 18.0, tx + tw, 50.0);
            let active = self.active_tab == tab;
            let hovered = point_in(hover, r);
            let bg = if active {
                PALETTE.accent
            } else if hovered {
                PALETTE.pill_hover
            } else {
                PALETTE.pill_bg
            };
            fill_round(&rt, &brush, r, 10.0, bg);
            if !active {
                stroke_round(&rt, &brush, r, 10.0, PALETTE.border, 1.0);
            }
            draw_text(
                &rt,
                &brush,
                &self.fmt_center_bold,
                label,
                r,
                if active { PALETTE.text } else { PALETTE.text_muted },
            );
            self.hit_regions.push(HitRegion {
                rect: r,
                action: UiAction::SelectTab(tab),
            });
            tx += tw + 8.0;
        }

        // ==================== 2. HERO STATUS CARD ====================
        let hero = rect(pad, 68.0, pad + content_w, 160.0);
        fill_round(&rt, &brush, hero, 14.0, PALETTE.card);
        stroke_round(&rt, &brush, hero, 14.0, PALETTE.border, 1.0);

        let dot_color = if snap.connected && snap.pacer.active {
            PALETTE.cyan
        } else if snap.connected {
            PALETTE.emerald
        } else {
            PALETTE.amber
        };
        fill_circle(&rt, &brush, pad + 26.0, 96.0, 6.5, dot_color);

        let hero_title = if snap.connected {
            let m = snap
                .model
                .map(|m| m.display_name())
                .unwrap_or("DualSense");
            let bus = match snap.transport {
                Some(Transport::Bluetooth) => {
                    if snap.polling_hz > 0 {
                        format!("蓝牙 · {} Hz", snap.polling_hz)
                    } else {
                        "蓝牙 0x31 扩展模式".to_string()
                    }
                }
                Some(Transport::Usb) => {
                    if snap.polling_hz > 0 {
                        format!("USB · {} Hz", snap.polling_hz)
                    } else {
                        "USB 有线高速模式".to_string()
                    }
                }
                None => "已连接".to_string(),
            };
            format!("{m}  ·  {bus}")
        } else {
            "等待 DualSense / DualSense Edge 接入".to_string()
        };
        draw_text(
            &rt,
            &brush,
            &self.fmt_section,
            &hero_title,
            rect(pad + 42.0, 82.0, pad + content_w - 190.0, 108.0),
            PALETTE.text,
        );

        let sub_text = format!(
            "模式：{}  |  {}  |  声卡：{}  |  起搏器：{}（31:{} · 32:{} · 36:{} · 39:{}）",
            snap.config.output_mode.label_zh(),
            if snap.hidhide_active {
                "HidHide 隐藏中"
            } else {
                "HidHide 未接管"
            },
            snap.audio_guard.channel_state.label_zh(),
            if snap.pacer.active {
                if snap.pacer.high_res_timer {
                    "高分辨率"
                } else {
                    "运行中"
                }
            } else {
                "待机"
            },
            snap.pacer.packets_31,
            snap.pacer.packets_32,
            snap.pacer.packets_36,
            snap.pacer.packets_39,
        );
        draw_text(
            &rt,
            &brush,
            &self.fmt_small,
            &sub_text,
            rect(pad + 20.0, 112.0, pad + content_w - 180.0, 134.0),
            PALETTE.text_muted,
        );

        draw_text(
            &rt,
            &brush,
            &self.fmt_small,
            &snap.status_banner,
            rect(pad + 20.0, 134.0, pad + content_w - 20.0, 154.0),
            PALETTE.cyan,
        );

        // Battery meter box on right of hero card
        let batt_box = rect(pad + content_w - 166.0, 82.0, pad + content_w - 16.0, 130.0);
        fill_round(&rt, &brush, batt_box, 10.0, PALETTE.card_elevated);
        let batt_pct = snap.battery_pct.unwrap_or(0);
        let batt_label = match snap.battery_pct {
            Some(p) if snap.charging => format!("电量 {p}% ⚡"),
            Some(p) => format!("电量 {p}%"),
            None => "电量 --%".to_string(),
        };
        draw_text(
            &rt,
            &brush,
            &self.fmt_small,
            &batt_label,
            rect(batt_box.left + 10.0, batt_box.top + 6.0, batt_box.right - 10.0, batt_box.top + 24.0),
            PALETTE.text,
        );
        let bar_bg = rect(batt_box.left + 10.0, batt_box.top + 29.0, batt_box.right - 10.0, batt_box.top + 38.0);
        fill_round(&rt, &brush, bar_bg, 4.0, PALETTE.bg);
        if batt_pct > 0 {
            let bar_w = (bar_bg.right - bar_bg.left) * (batt_pct as f32 / 100.0);
            let bar_col = if batt_pct >= 50 {
                PALETTE.emerald
            } else if batt_pct >= 20 {
                PALETTE.amber
            } else {
                PALETTE.rose
            };
            fill_round(
                &rt,
                &brush,
                rect(bar_bg.left, bar_bg.top, bar_bg.left + bar_w.max(6.0), bar_bg.bottom),
                4.0,
                bar_col,
            );
        }

        // ==================== 3. TAB CONTENT ====================
        let body_top = 176.0f32;
        match self.active_tab {
            UiTab::Dashboard => self.paint_dashboard(&rt, &brush, pad, body_top, content_w, h, hover, snap),
            UiTab::BluetoothGuide => self.paint_bt_guide(&rt, &brush, pad, body_top, content_w, h, hover, snap),
            UiTab::Drivers => self.paint_drivers(&rt, &brush, pad, body_top, content_w, h, hover, snap),
        }

        let end_res = unsafe { rt.EndDraw(None, None) };
        if end_res.is_err() {
            // Re-create render target cleanly on device lost (D2DERR_RECREATE_TARGET)
            self.rt = None;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_dashboard(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        brush: &ID2D1SolidColorBrush,
        pad: f32,
        top: f32,
        content_w: f32,
        _h: f32,
        hover: Option<(f32, f32)>,
        snap: &EngineSnapshot,
    ) {
        // Mode switcher card
        let mode_card = rect(pad, top, pad + content_w, top + 92.0);
        fill_round(rt, brush, mode_card, 14.0, PALETTE.card);
        stroke_round(rt, brush, mode_card, 14.0, PALETTE.border, 1.0);
        draw_text(
            rt,
            brush,
            &self.fmt_section,
            "输出模式切换",
            rect(pad + 18.0, top + 12.0, pad + 260.0, top + 34.0),
            PALETTE.text,
        );
        draw_text(
            rt,
            brush,
            &self.fmt_small,
            "蓝牙下选 DS5 / DSE 满血即自动启用 0x32 声学触觉与 0x36 Opus 音频通道",
            rect(pad + 150.0, top + 14.0, pad + content_w - 16.0, top + 34.0),
            PALETTE.text_muted,
        );

        let gap = 8.0f32;
        let btn_w = (content_w - 36.0 - gap * 5.0) / 6.0;
        let mut bx = pad + 18.0;
        for mode in OutputMode::ALL {
            let r = rect(bx, top + 42.0, bx + btn_w, top + 78.0);
            let active = snap.config.output_mode == mode;
            let hovered = point_in(hover, r);
            let bg = if active {
                PALETTE.accent
            } else if hovered {
                PALETTE.pill_hover
            } else {
                PALETTE.pill_bg
            };
            fill_round(rt, brush, r, 9.0, bg);
            if !active {
                stroke_round(rt, brush, r, 9.0, PALETTE.border, 1.0);
            }
            draw_text(
                rt,
                brush,
                &self.fmt_center_bold,
                mode.label_zh(),
                r,
                if active { PALETTE.text } else { PALETTE.text_muted },
            );
            self.hit_regions.push(HitRegion {
                rect: r,
                action: UiAction::SetMode(mode),
            });
            bx += btn_w + gap;
        }

        // Two-column feature toggles & controls
        let row2_top = top + 106.0;
        let col_gap = 14.0;
        let left_w = content_w * 0.54;
        let right_x = pad + left_w + col_gap;
        let right_w = content_w - left_w - col_gap;

        // Left card: Switches
        let sw_card = rect(pad, row2_top, pad + left_w, row2_top + 216.0);
        fill_round(rt, brush, sw_card, 14.0, PALETTE.card);
        stroke_round(rt, brush, sw_card, 14.0, PALETTE.border, 1.0);
        draw_text(
            rt,
            brush,
            &self.fmt_section,
            "核心引擎与保护开关",
            rect(pad + 18.0, row2_top + 12.0, pad + left_w - 16.0, row2_top + 34.0),
            PALETTE.text,
        );

        let toggles = [
            (
                "蓝牙满血引擎 (0x32 / 0x36)",
                "高清声学触觉、Opus 音频与自适应扳机透传",
                snap.config.bt_full_features,
                UiAction::ToggleBtFull,
            ),
            (
                "HidHide 防双输入接管",
                "隐藏实体手柄，程序退出/崩溃自动恢复规则",
                snap.config.hidhide_enabled,
                UiAction::ToggleHidHide,
            ),
            (
                "蓝牙无线麦克风 (0xD4 上行)",
                "全双工 48kHz Opus 语音解码（需 HidHide）",
                snap.config.allow_bt_mic,
                UiAction::ToggleBtMic,
            ),
        ];

        let mut ty = row2_top + 44.0;
        for (title, desc, on, action) in toggles {
            let row_rect = rect(pad + 14.0, ty, pad + left_w - 14.0, ty + 50.0);
            let hovered = point_in(hover, row_rect);
            fill_round(
                rt,
                brush,
                row_rect,
                10.0,
                if hovered { PALETTE.card_elevated } else { PALETTE.bg },
            );
            draw_text(
                rt,
                brush,
                &self.fmt_body,
                title,
                rect(row_rect.left + 12.0, ty + 6.0, row_rect.right - 68.0, ty + 26.0),
                PALETTE.text,
            );
            draw_text(
                rt,
                brush,
                &self.fmt_small,
                desc,
                rect(row_rect.left + 12.0, ty + 26.0, row_rect.right - 68.0, ty + 46.0),
                PALETTE.text_muted,
            );
            draw_toggle_pill(rt, brush, row_rect.right - 56.0, ty + 13.0, on);
            self.hit_regions.push(HitRegion {
                rect: row_rect,
                action,
            });
            ty += 56.0;
        }

        // Right card: Audio route, levels & self-tests
        let ctrl_card = rect(right_x, row2_top, right_x + right_w, row2_top + 216.0);
        fill_round(rt, brush, ctrl_card, 14.0, PALETTE.card);
        stroke_round(rt, brush, ctrl_card, 14.0, PALETTE.border, 1.0);
        draw_text(
            rt,
            brush,
            &self.fmt_section,
            "触觉 / 音频调节与硬件自检",
            rect(right_x + 16.0, row2_top + 12.0, right_x + right_w - 16.0, row2_top + 34.0),
            PALETTE.text,
        );

        // Route button
        let route_r = rect(right_x + 16.0, row2_top + 42.0, right_x + right_w - 16.0, row2_top + 74.0);
        fill_round(
            rt,
            brush,
            route_r,
            9.0,
            if point_in(hover, route_r) { PALETTE.pill_hover } else { PALETTE.pill_bg },
        );
        stroke_round(rt, brush, route_r, 9.0, PALETTE.border, 1.0);
        draw_text(
            rt,
            brush,
            &self.fmt_center_bold,
            &format!("蓝牙音频出口：{}（点击切换）", snap.config.bt_audio_route.label_zh()),
            route_r,
            PALETTE.cyan,
        );
        self.hit_regions.push(HitRegion {
            rect: route_r,
            action: UiAction::ToggleAudioRoute,
        });

        // Stepper rows
        self.draw_stepper(
            rt,
            brush,
            right_x + 16.0,
            row2_top + 84.0,
            right_w - 32.0,
            &format!("触觉/震动强度：{}%", snap.config.rumble_pct),
            hover,
            UiAction::AdjustRumble(-10),
            UiAction::AdjustRumble(10),
        );
        self.draw_stepper(
            rt,
            brush,
            right_x + 16.0,
            row2_top + 124.0,
            right_w - 32.0,
            &format!("蓝牙扬声器音量：{}%", snap.config.speaker_vol_pct),
            hover,
            UiAction::AdjustSpeakerVol(-10),
            UiAction::AdjustSpeakerVol(10),
        );

        // 3 self-test buttons
        let test_y = row2_top + 168.0;
        let tw = (right_w - 32.0 - 12.0) / 3.0;
        let tests = [
            ("测触觉", UiAction::TestHaptics),
            ("测扬声", UiAction::TestSpeaker),
            ("测扳机", UiAction::TestTriggers),
        ];
        for (i, (label, act)) in tests.iter().enumerate() {
            let x0 = right_x + 16.0 + (i as f32) * (tw + 6.0);
            let r = rect(x0, test_y, x0 + tw, test_y + 34.0);
            fill_round(
                rt,
                brush,
                r,
                8.0,
                if point_in(hover, r) { PALETTE.accent_hover } else { PALETTE.pill_bg },
            );
            stroke_round(rt, brush, r, 8.0, PALETTE.border, 1.0);
            draw_text(rt, brush, &self.fmt_center, label, r, PALETTE.text);
            self.hit_regions.push(HitRegion { rect: r, action: *act });
        }

        // Bottom onboarding quick callout banner
        let callout = rect(pad, row2_top + 230.0, pad + content_w, row2_top + 292.0);
        fill_round(rt, brush, callout, 14.0, PALETTE.card_elevated);
        let accent_border = match snap.onboarding_step {
            OnboardingStep::FullFeatureReady => PALETTE.emerald,
            OnboardingStep::NoAdapter | OnboardingStep::RadioOff => PALETTE.amber,
            _ => PALETTE.accent,
        };
        stroke_round(rt, brush, callout, 14.0, accent_border, 1.2);
        draw_text(
            rt,
            brush,
            &self.fmt_section,
            &format!("蓝牙状态向导：{}", snap.onboarding_step.title_zh()),
            rect(callout.left + 18.0, callout.top + 10.0, callout.right - 190.0, callout.top + 32.0),
            PALETTE.text,
        );
        draw_text(
            rt,
            brush,
            &self.fmt_small,
            snap.onboarding_step.detail_zh(),
            rect(callout.left + 18.0, callout.top + 33.0, callout.right - 190.0, callout.bottom - 6.0),
            PALETTE.text_muted,
        );

        let cta = rect(callout.right - 172.0, callout.top + 14.0, callout.right - 16.0, callout.bottom - 14.0);
        fill_round(
            rt,
            brush,
            cta,
            10.0,
            if point_in(hover, cta) { PALETTE.accent_hover } else { PALETTE.accent },
        );
        draw_text(rt, brush, &self.fmt_center_bold, "首次蓝牙引导 →", cta, PALETTE.text);
        self.hit_regions.push(HitRegion {
            rect: cta,
            action: UiAction::SelectTab(UiTab::BluetoothGuide),
        });

        // Live telemetry footer strip (polling Hz, AudioGuard, Opus & Engine Mode)
        let foot = rect(pad, row2_top + 304.0, pad + content_w, row2_top + 350.0);
        fill_round(rt, brush, foot, 12.0, PALETTE.card);
        stroke_round(rt, brush, foot, 12.0, PALETTE.border, 1.0);
        let rate_str = if snap.polling_hz > 0 {
            format!("{} Hz ({} 帧)", snap.polling_hz, snap.hid_frames_total)
        } else {
            "待机 0 Hz".to_string()
        };
        let opus_str = if snap.drivers.opus_available {
            snap.drivers.opus_version.as_str()
        } else {
            "未加载 (0x32 触觉)"
        };
        draw_text(
            rt,
            brush,
            &self.fmt_small,
            &format!(
                "实时回报率：{rate_str}   |   音频护航：{}（防劫持还原 {} 次）   |   Opus：{opus_str}",
                snap.audio_guard.channel_state.label_zh(),
                snap.audio_guard.restore_count,
            ),
            rect(foot.left + 16.0, foot.top + 8.0, foot.right - 16.0, foot.top + 25.0),
            PALETTE.cyan,
        );
        draw_text(
            rt,
            brush,
            &self.fmt_small,
            &format!(
                "引擎模式：{}   |   后台服务：{}   |   USB/IP：{}",
                snap.engine_mode.label_zh(),
                if snap.drivers.windows_service_running {
                    "DualFusionNativeSvc 运行中"
                } else if snap.drivers.windows_service_installed {
                    "已安装(已停止)"
                } else {
                    "未安装"
                },
                if snap.usbip.running {
                    format!("127.0.0.1:{} (HID IN {})", snap.usbip.port, snap.usbip.hid_in_reports)
                } else {
                    "待机".to_string()
                }
            ),
            rect(foot.left + 16.0, foot.top + 25.0, foot.right - 16.0, foot.bottom - 4.0),
            PALETTE.text_muted,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_bt_guide(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        brush: &ID2D1SolidColorBrush,
        pad: f32,
        top: f32,
        content_w: f32,
        _h: f32,
        hover: Option<(f32, f32)>,
        snap: &EngineSnapshot,
    ) {
        // Adapter status strip
        let env_card = rect(pad, top, pad + content_w, top + 86.0);
        fill_round(rt, brush, env_card, 14.0, PALETTE.card);
        stroke_round(rt, brush, env_card, 14.0, PALETTE.border, 1.0);
        draw_text(
            rt,
            brush,
            &self.fmt_section,
            "Windows 蓝牙环境实时检测",
            rect(pad + 18.0, top + 12.0, pad + 320.0, top + 34.0),
            PALETTE.text,
        );

        let adapter_txt = if !snap.bt_env.has_adapter {
            "蓝牙适配器：未检测到硬件".to_string()
        } else {
            let name = if snap.bt_env.radio_name.is_empty() {
                "Windows 蓝牙适配器"
            } else {
                &snap.bt_env.radio_name
            };
            format!(
                "适配器：{}  |  开关：{}  |  已配对 DualSense：{} 台",
                name,
                if snap.bt_env.radio_enabled { "已开启" } else { "未开启" },
                snap.bt_env.paired_controllers.len()
            )
        };
        draw_text(
            rt,
            brush,
            &self.fmt_body,
            &adapter_txt,
            rect(pad + 18.0, top + 40.0, pad + content_w - 140.0, top + 68.0),
            if snap.bt_env.radio_enabled { PALETTE.emerald } else { PALETTE.amber },
        );

        let ref_btn = rect(pad + content_w - 120.0, top + 24.0, pad + content_w - 16.0, top + 60.0);
        fill_round(
            rt,
            brush,
            ref_btn,
            9.0,
            if point_in(hover, ref_btn) { PALETTE.pill_hover } else { PALETTE.pill_bg },
        );
        stroke_round(rt, brush, ref_btn, 9.0, PALETTE.border, 1.0);
        draw_text(rt, brush, &self.fmt_center, "重新检测", ref_btn, PALETTE.text);
        self.hit_regions.push(HitRegion {
            rect: ref_btn,
            action: UiAction::RefreshEnv,
        });

        // 3-step visual Create + PS pairing guide
        let steps_top = top + 102.0;
        let step_h = 84.0;
        let active_step = snap.onboarding_step.step_number();
        let steps = [
            (
                1u8,
                "步骤 1 · 准备手柄（Create + PS 进入配对模式）",
                "先拔掉 USB 数据线；长按手柄左上角 Create 键 + 中央 PS 键 约 3 秒，直到触控板两侧灯条开始快速蓝色双闪。",
            ),
            (
                2u8,
                "步骤 2 · 在 Windows 蓝牙设置中添加设备",
                "点击下方按钮打开「ms-settings:bluetooth」→ 添加设备 → 蓝牙 → 选择 DualSense Wireless Controller 完成配对。",
            ),
            (
                3u8,
                "步骤 3 · 自动识别并无缝衔接蓝牙满血模式",
                "配对连上后 DualFusion 自动激活 0x31 扩展报告、0x32 高清声学触觉起搏器、0x36 Opus 音频与游戏自适应扳机透传。",
            ),
        ];

        for (idx, (num, title, desc)) in steps.iter().enumerate() {
            let y = steps_top + (idx as f32) * (step_h + 10.0);
            let card = rect(pad, y, pad + content_w, y + step_h);
            let is_cur = active_step == *num;
            let is_done = active_step > *num || snap.onboarding_step == OnboardingStep::FullFeatureReady;
            fill_round(
                rt,
                brush,
                card,
                12.0,
                if is_cur { PALETTE.card_elevated } else { PALETTE.card },
            );
            stroke_round(
                rt,
                brush,
                card,
                12.0,
                if is_done {
                    PALETTE.emerald
                } else if is_cur {
                    PALETTE.accent
                } else {
                    PALETTE.border
                },
                if is_cur || is_done { 1.5 } else { 1.0 },
            );

            let badge_col = if is_done {
                PALETTE.emerald
            } else if is_cur {
                PALETTE.accent
            } else {
                PALETTE.pill_bg
            };
            fill_circle(rt, brush, pad + 32.0, y + 42.0, 16.0, badge_col);
            let num_s = num.to_string();
            let badge_txt = if is_done { "✓" } else { num_s.as_str() };
            draw_text(
                rt,
                brush,
                &self.fmt_center_bold,
                badge_txt,
                rect(pad + 16.0, y + 26.0, pad + 48.0, y + 58.0),
                PALETTE.text,
            );

            draw_text(
                rt,
                brush,
                &self.fmt_section,
                title,
                rect(pad + 62.0, y + 12.0, pad + content_w - 18.0, y + 36.0),
                PALETTE.text,
            );
            draw_text(
                rt,
                brush,
                &self.fmt_small,
                desc,
                rect(pad + 62.0, y + 38.0, pad + content_w - 18.0, y + step_h - 8.0),
                PALETTE.text_muted,
            );
        }

        // Primary CTA: Open Windows Bluetooth settings
        let btn_y = steps_top + 3.0 * (step_h + 10.0) + 6.0;
        let open_bt = rect(pad, btn_y, pad + 320.0, btn_y + 44.0);
        fill_round(
            rt,
            brush,
            open_bt,
            11.0,
            if point_in(hover, open_bt) { PALETTE.accent_hover } else { PALETTE.accent },
        );
        draw_text(
            rt,
            brush,
            &self.fmt_center_bold,
            "一键打开 Windows 蓝牙设置 (ms-settings:bluetooth)",
            open_bt,
            PALETTE.text,
        );
        self.hit_regions.push(HitRegion {
            rect: open_bt,
            action: UiAction::OpenBtSettings,
        });

        let back_dash = rect(pad + 336.0, btn_y, pad + 470.0, btn_y + 44.0);
        fill_round(
            rt,
            brush,
            back_dash,
            11.0,
            if point_in(hover, back_dash) { PALETTE.pill_hover } else { PALETTE.pill_bg },
        );
        stroke_round(rt, brush, back_dash, 11.0, PALETTE.border, 1.0);
        draw_text(rt, brush, &self.fmt_center, "返回主控台", back_dash, PALETTE.text);
        self.hit_regions.push(HitRegion {
            rect: back_dash,
            action: UiAction::SelectTab(UiTab::Dashboard),
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_drivers(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        brush: &ID2D1SolidColorBrush,
        pad: f32,
        top: f32,
        content_w: f32,
        _h: f32,
        hover: Option<(f32, f32)>,
        snap: &EngineSnapshot,
    ) {
        let opus_desc = if snap.drivers.opus_available {
            let short_path = shorten_path(&snap.drivers.opus_path, 54);
            format!(
                "已加载 {} · 路径：{short_path}",
                snap.drivers.opus_version
            )
        } else {
            "自动探测同目录 / 工作目录 / %LOCALAPPDATA%\\Programs\\DualFusion\\opus.dll / DUALFUSION_OPUS_DLL".to_string()
        };

        let rows: [(&str, String, DriverState, Option<(&str, UiAction)>); 4] = [
            (
                "usbip-win2 复合虚拟 USB 驱动",
                "蓝牙 4ch 声学触觉 (0x32) 与 Opus 扬声器/无线麦 (0x36/0x39/0xD4) 复合设备通道".into(),
                snap.drivers.usbip_win2,
                Some(("安装引导", UiAction::InstallUsbip)),
            ),
            (
                "HidHide 内核过滤驱动 (\\\\.\\HidHide)",
                "虚拟模式下隐藏实体手柄防双输入，独立崩溃守护自动恢复".into(),
                snap.drivers.hidhide,
                Some(("安装引导", UiAction::InstallHidHide)),
            ),
            (
                "ViGEmBus 虚拟手柄总线驱动",
                "提供兼容层虚拟 Xbox 360 (XInput) 与 DualShock 4 扩展输出".into(),
                snap.drivers.vigembus,
                Some(("安装引导", UiAction::InstallVigem)),
            ),
            (
                "libopus 动态音频编解码库 (opus.dll)",
                opus_desc,
                if snap.drivers.opus_available {
                    DriverState::Running
                } else {
                    DriverState::NotInstalled
                },
                None,
            ),
        ];

        let mut y = top;
        for (title, desc, state, btn_opt) in rows {
            let card = rect(pad, y, pad + content_w, y + 52.0);
            fill_round(rt, brush, card, 10.0, PALETTE.card);
            stroke_round(rt, brush, card, 10.0, PALETTE.border, 1.0);

            draw_text(
                rt,
                brush,
                &self.fmt_body,
                title,
                rect(pad + 14.0, y + 6.0, pad + content_w - 220.0, y + 25.0),
                PALETTE.text,
            );
            draw_text(
                rt,
                brush,
                &self.fmt_small,
                &desc,
                rect(pad + 14.0, y + 26.0, pad + content_w - 220.0, y + 48.0),
                PALETTE.text_muted,
            );

            let pill = rect(pad + content_w - 208.0, y + 11.0, pad + content_w - 110.0, y + 41.0);
            let col = match state {
                DriverState::Running => PALETTE.emerald,
                DriverState::InstalledStopped => PALETTE.cyan,
                DriverState::NotInstalled => PALETTE.amber,
            };
            fill_round(rt, brush, pill, 7.0, PALETTE.bg);
            stroke_round(rt, brush, pill, 7.0, col, 1.1);
            draw_text(rt, brush, &self.fmt_center, state.label_zh(), pill, col);

            if let Some((btn_label, act)) = btn_opt {
                let b = rect(pad + content_w - 100.0, y + 11.0, pad + content_w - 14.0, y + 41.0);
                fill_round(
                    rt,
                    brush,
                    b,
                    7.0,
                    if point_in(hover, b) { PALETTE.accent_hover } else { PALETTE.pill_bg },
                );
                stroke_round(rt, brush, b, 7.0, PALETTE.border, 1.0);
                draw_text(rt, brush, &self.fmt_center, btn_label, b, PALETTE.text);
                self.hit_regions.push(HitRegion { rect: b, action: act });
            }

            y += 58.0;
        }

        // ==================== AudioGuard Native CoreAudio COM Card ====================
        let ag_card = rect(pad, y + 4.0, pad + content_w, y + 96.0);
        fill_round(rt, brush, ag_card, 12.0, PALETTE.card);
        stroke_round(rt, brush, ag_card, 12.0, PALETTE.border, 1.0);

        draw_text(
            rt,
            brush,
            &self.fmt_section,
            "AudioGuard 原生 Win32 COM 音频护航（防默认声卡劫持 + 4ch Quad 0x33）",
            rect(pad + 14.0, ag_card.top + 8.0, pad + content_w - 140.0, ag_card.top + 28.0),
            PALETTE.cyan,
        );

        let ch_col = match snap.audio_guard.channel_state {
            AudioChannelState::Quad4ChReady => PALETTE.emerald,
            AudioChannelState::Stereo2Ch => PALETTE.amber,
            AudioChannelState::NotMounted => PALETTE.text_muted,
        };
        let ch_pill = rect(pad + content_w - 126.0, ag_card.top + 7.0, pad + content_w - 14.0, ag_card.top + 31.0);
        fill_round(rt, brush, ch_pill, 7.0, PALETTE.bg);
        stroke_round(rt, brush, ch_pill, 7.0, ch_col, 1.1);
        draw_text(
            rt,
            brush,
            &self.fmt_center,
            snap.audio_guard.channel_state.label_zh(),
            ch_pill,
            ch_col,
        );

        let def_render = if snap.audio_guard.default_render_name.is_empty() {
            "未知".to_string()
        } else {
            shorten_path(&snap.audio_guard.default_render_name, 26)
        };
        let ag_line1 = format!(
            "默认播放：{def_render}  |  DualSense 音量：{}%  |  防劫持还原：{} 次  |  4ch 升格：{} 次",
            snap.audio_guard.volume_pct,
            snap.audio_guard.restore_count,
            snap.audio_guard.quad_promotions,
        );
        draw_text(
            rt,
            brush,
            &self.fmt_small,
            &ag_line1,
            rect(pad + 14.0, ag_card.top + 34.0, pad + content_w - 252.0, ag_card.top + 54.0),
            PALETTE.text,
        );

        let ag_line2 = if !snap.audio_guard.last_action.is_empty() {
            snap.audio_guard.last_action.clone()
        } else if snap.audio_guard.policy_config_available {
            "IPolicyConfig COM 就绪：挂载虚拟 DualSense 时自动锁定原默认声卡并升格 48kHz 4ch Quad (0x33)".into()
        } else {
            "CoreAudio 只读检测完成（挂载虚拟 DualSense 后可点击右侧触发 4ch Quad 或恢复默认声卡）".into()
        };
        draw_text(
            rt,
            brush,
            &self.fmt_small,
            &ag_line2,
            rect(pad + 14.0, ag_card.top + 56.0, pad + content_w - 252.0, ag_card.bottom - 6.0),
            PALETTE.text_muted,
        );

        let btn_quad = rect(pad + content_w - 244.0, ag_card.top + 44.0, pad + content_w - 130.0, ag_card.bottom - 12.0);
        let btn_rest = rect(pad + content_w - 122.0, ag_card.top + 44.0, pad + content_w - 14.0, ag_card.bottom - 12.0);
        for (r, label, act) in [
            (btn_quad, "触发 4ch Quad", UiAction::AudioGuardPromoteQuad),
            (btn_rest, "恢复默认声卡", UiAction::AudioGuardRestoreDefaults),
        ] {
            fill_round(
                rt,
                brush,
                r,
                8.0,
                if point_in(hover, r) { PALETTE.accent_hover } else { PALETTE.pill_bg },
            );
            stroke_round(rt, brush, r, 8.0, PALETTE.border, 1.0);
            draw_text(rt, brush, &self.fmt_center, label, r, PALETTE.text);
            self.hit_regions.push(HitRegion { rect: r, action: act });
        }

        // ==================== Windows Service SCM Lifecycle Card ====================
        let svc_card = rect(pad, ag_card.bottom + 8.0, pad + content_w, ag_card.bottom + 122.0);
        fill_round(rt, brush, svc_card, 12.0, PALETTE.card_elevated);
        stroke_round(rt, brush, svc_card, 12.0, PALETTE.border, 1.0);

        let svc_badge = if snap.drivers.windows_service_running {
            ("运行中(免 UAC)", PALETTE.emerald)
        } else if snap.drivers.windows_service_installed {
            ("已安装(已停止)", PALETTE.cyan)
        } else {
            ("未安装", PALETTE.amber)
        };
        draw_text(
            rt,
            brush,
            &self.fmt_section,
            &format!("免 UAC 开机常驻后台服务 ({WINDOWS_SERVICE_NAME})"),
            rect(pad + 14.0, svc_card.top + 8.0, pad + content_w - 150.0, svc_card.top + 28.0),
            PALETTE.text,
        );
        let svc_pill = rect(pad + content_w - 134.0, svc_card.top + 7.0, pad + content_w - 14.0, svc_card.top + 31.0);
        fill_round(rt, brush, svc_pill, 7.0, PALETTE.bg);
        stroke_round(rt, brush, svc_pill, 7.0, svc_badge.1, 1.1);
        draw_text(rt, brush, &self.fmt_center, svc_badge.0, svc_pill, svc_badge.1);

        let feedback_msg = self
            .service_feedback
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let svc_info = if !feedback_msg.is_empty() {
            feedback_msg
        } else {
            format!(
                "IPC：{SERVICE_PIPE_NAME}  |  模式：{}{}  |  USB/IP：{}",
                snap.engine_mode.label_zh(),
                if snap.engine_mode == EngineRunMode::DaemonPipe {
                    if snap.pipe_connected { " (在线)" } else { " (重连中)" }
                } else {
                    ""
                },
                if snap.usbip.running {
                    format!("127.0.0.1:{} (URB {})", snap.usbip.port, snap.usbip.urbs_total)
                } else {
                    "待机".to_string()
                }
            )
        };
        draw_text(
            rt,
            brush,
            &self.fmt_small,
            &svc_info,
            rect(pad + 14.0, svc_card.top + 34.0, pad + content_w - 14.0, svc_card.top + 56.0),
            PALETTE.text_muted,
        );

        let btn_y0 = svc_card.top + 64.0;
        let btn_y1 = svc_card.bottom - 12.0;
        let gap = 8.0f32;
        let svc_buttons = [
            ("安装免 UAC 服务", UiAction::ServiceInstall, true),
            ("启动服务", UiAction::ServiceStart, false),
            ("停止服务", UiAction::ServiceStop, false),
            ("卸载服务", UiAction::ServiceUninstall, false),
            ("刷新状态", UiAction::RefreshEnv, false),
        ];
        let bw = (content_w - 28.0 - gap * 4.0) / 5.0;
        for (i, (label, act, primary)) in svc_buttons.iter().enumerate() {
            let x0 = pad + 14.0 + (i as f32) * (bw + gap);
            let r = rect(x0, btn_y0, x0 + bw, btn_y1);
            let hovered = point_in(hover, r);
            let bg = if *primary {
                if hovered { PALETTE.accent_hover } else { PALETTE.accent }
            } else if hovered {
                PALETTE.pill_hover
            } else {
                PALETTE.pill_bg
            };
            fill_round(rt, brush, r, 8.0, bg);
            if !*primary {
                stroke_round(rt, brush, r, 8.0, PALETTE.border, 1.0);
            }
            draw_text(
                rt,
                brush,
                if *primary { &self.fmt_center_bold } else { &self.fmt_center },
                label,
                r,
                PALETTE.text,
            );
            self.hit_regions.push(HitRegion { rect: r, action: *act });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_stepper(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        brush: &ID2D1SolidColorBrush,
        x: f32,
        y: f32,
        w: f32,
        label: &str,
        hover: Option<(f32, f32)>,
        dec: UiAction,
        inc: UiAction,
    ) {
        let row = rect(x, y, x + w, y + 32.0);
        fill_round(rt, brush, row, 8.0, PALETTE.bg);
        draw_text(
            rt,
            brush,
            &self.fmt_body,
            label,
            rect(x + 10.0, y + 4.0, x + w - 74.0, y + 28.0),
            PALETTE.text,
        );
        let minus = rect(x + w - 68.0, y + 3.0, x + w - 38.0, y + 29.0);
        let plus = rect(x + w - 34.0, y + 3.0, x + w - 4.0, y + 29.0);
        for (r, sym, act) in [(minus, "-", dec), (plus, "+", inc)] {
            fill_round(
                rt,
                brush,
                r,
                6.0,
                if point_in(hover, r) { PALETTE.accent } else { PALETTE.pill_bg },
            );
            draw_text(rt, brush, &self.fmt_center_bold, sym, r, PALETTE.text);
            self.hit_regions.push(HitRegion { rect: r, action: act });
        }
    }
}

fn shorten_path(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars || max_chars < 8 {
        return text.to_string();
    }
    let keep_tail = max_chars.saturating_sub(4);
    let tail: String = chars[chars.len() - keep_tail..].iter().collect();
    format!("…{tail}")
}

fn make_format(
    factory: &IDWriteFactory,
    size: f32,
    weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
    center: bool,
) -> Result<IDWriteTextFormat, String> {
    let font: Vec<u16> = "Microsoft YaHei UI\0".encode_utf16().collect();
    let locale: Vec<u16> = "zh-CN\0".encode_utf16().collect();
    let fmt = unsafe {
        factory.CreateTextFormat(
            PCWSTR(font.as_ptr()),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            PCWSTR(locale.as_ptr()),
        )
    }
    .map_err(|e| format!("CreateTextFormat failed: {e}"))?;
    unsafe {
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
        if center {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        } else {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
        }
    }
    Ok(fmt)
}

#[inline]
const fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}

#[inline]
fn point_in(pt: Option<(f32, f32)>, r: D2D_RECT_F) -> bool {
    let Some((x, y)) = pt else { return false };
    x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
}

fn fill_round(rt: &ID2D1HwndRenderTarget, brush: &ID2D1SolidColorBrush, r: D2D_RECT_F, rad: f32, color: D2D1_COLOR_F) {
    let rr = D2D1_ROUNDED_RECT {
        rect: r,
        radiusX: rad,
        radiusY: rad,
    };
    unsafe {
        brush.SetColor(&color);
        rt.FillRoundedRectangle(&rr, brush);
    }
}

fn stroke_round(
    rt: &ID2D1HwndRenderTarget,
    brush: &ID2D1SolidColorBrush,
    r: D2D_RECT_F,
    rad: f32,
    color: D2D1_COLOR_F,
    stroke_w: f32,
) {
    let rr = D2D1_ROUNDED_RECT {
        rect: r,
        radiusX: rad,
        radiusY: rad,
    };
    unsafe {
        brush.SetColor(&color);
        rt.DrawRoundedRectangle(&rr, brush, stroke_w, None);
    }
}

fn fill_circle(rt: &ID2D1HwndRenderTarget, brush: &ID2D1SolidColorBrush, cx: f32, cy: f32, rad: f32, color: D2D1_COLOR_F) {
    let e = D2D1_ELLIPSE {
        point: D2D_POINT_2F { x: cx, y: cy },
        radiusX: rad,
        radiusY: rad,
    };
    unsafe {
        brush.SetColor(&color);
        rt.FillEllipse(&e, brush);
    }
}

fn draw_toggle_pill(rt: &ID2D1HwndRenderTarget, brush: &ID2D1SolidColorBrush, x: f32, y: f32, on: bool) {
    let track = rect(x, y, x + 44.0, y + 24.0);
    fill_round(
        rt,
        brush,
        track,
        12.0,
        if on { PALETTE.accent } else { PALETTE.pill_bg },
    );
    stroke_round(
        rt,
        brush,
        track,
        12.0,
        if on { PALETTE.cyan } else { PALETTE.border },
        1.0,
    );
    let knob_x = if on { x + 32.0 } else { x + 12.0 };
    fill_circle(rt, brush, knob_x, y + 12.0, 8.5, PALETTE.text);
}

fn draw_dualsense_glyph(rt: &ID2D1HwndRenderTarget, brush: &ID2D1SolidColorBrush, cx: f32, cy: f32) {
    fill_circle(rt, brush, cx, cy, 17.0, PALETTE.accent);
    fill_round(rt, brush, rect(cx - 10.0, cy - 5.0, cx + 10.0, cy + 4.5), 4.0, PALETTE.text);
    fill_round(rt, brush, rect(cx - 10.5, cy + 1.0, cx - 5.0, cy + 9.0), 2.5, PALETTE.text);
    fill_round(rt, brush, rect(cx + 5.0, cy + 1.0, cx + 10.5, cy + 9.0), 2.5, PALETTE.text);
    fill_round(rt, brush, rect(cx - 5.0, cy - 4.0, cx + 5.0, cy - 2.0), 1.0, PALETTE.cyan);
}

fn draw_text(
    rt: &ID2D1HwndRenderTarget,
    brush: &ID2D1SolidColorBrush,
    fmt: &IDWriteTextFormat,
    text: &str,
    r: D2D_RECT_F,
    color: D2D1_COLOR_F,
) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        brush.SetColor(&color);
        rt.DrawText(
            &wide,
            fmt,
            &r,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

/// Verifies Direct2D & DirectWrite factory initialization without creating a visible window (used by `--self-check`).
pub fn verify_direct2d_stack() -> Result<(), String> {
    let ui = Direct2dUi::new(1.0)?;
    let _ = ui.d2d_factory.as_raw();
    let _ = ui.dwrite_factory.as_raw();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::create_dualsense_tray_icon;
    use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;

    #[test]
    fn direct2d_dwrite_and_hit_testing_initialize_cleanly() {
        let mut ui = Direct2dUi::new(1.25).expect("Direct2D + DirectWrite init must succeed");
        ui.hit_regions.push(HitRegion {
            rect: rect(100.0, 200.0, 220.0, 240.0),
            action: UiAction::SelectTab(UiTab::BluetoothGuide),
        });
        // 150px / 1.25 = 120 DIP, 275px / 1.25 = 220 DIP -> inside rect
        assert!(ui.set_hover_px(150, 275));
        assert_eq!(ui.hover_action(), Some(UiAction::SelectTab(UiTab::BluetoothGuide)));
        // Outside rect clears hover action
        assert!(ui.set_hover_px(10, 10));
        assert_eq!(ui.hover_action(), None);
        assert!(ui.clear_hover());
    }

    #[test]
    fn tray_vector_icon_renders_in_memory() {
        let icon = create_dualsense_tray_icon();
        assert!(!icon.is_invalid(), "in-memory 32x32 ARGB tray icon must be valid");
        unsafe {
            let _ = DestroyIcon(icon);
        }
    }
}
