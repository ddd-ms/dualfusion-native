//! Native Win32 System Tray (`Shell_NotifyIconW`) with in-memory vector DualSense HICON
//! (zero external .ico assets) and quick context menu.

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    PostMessageW, SetForegroundWindow, TrackPopupMenuEx, HICON, ICONINFO, MF_CHECKED,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_APP, WM_NULL,
};

use dualfusion_core::protocol::{OutputMode, Transport};
use dualfusion_core::service::EngineSnapshot;

pub const WM_TRAY_ICON: u32 = WM_APP + 10;

pub const IDM_SHOW_WINDOW: usize = 1001;
pub const IDM_MODE_BASE: usize = 1100; // + 0..=5 OutputMode
pub const IDM_TOGGLE_BT_FULL: usize = 1201;
pub const IDM_TOGGLE_HIDHIDE: usize = 1202;
pub const IDM_OPEN_BT_SETTINGS: usize = 1203;
pub const IDM_EXIT: usize = 1999;

pub struct TrayController {
    hwnd: HWND,
    icon: HICON,
    added: bool,
    last_tip: String,
}

impl TrayController {
    pub fn new(hwnd: HWND) -> Self {
        let icon = create_dualsense_tray_icon();
        let mut tray = Self {
            hwnd,
            icon,
            added: false,
            last_tip: String::new(),
        };
        tray.add("DualFusion Native · 等待 DualSense 接入");
        tray
    }

    pub fn icon(&self) -> HICON {
        self.icon
    }

    fn make_nid(&self, tip: &str) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_ICON,
            hIcon: self.icon,
            ..Default::default()
        };
        for (dst, ch) in nid.szTip.iter_mut().take(127).zip(tip.encode_utf16()) {
            *dst = ch;
        }
        nid
    }

    fn add(&mut self, tip: &str) {
        let nid = self.make_nid(tip);
        if unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() } {
            self.added = true;
            self.last_tip = tip.to_string();
        }
    }

    pub fn update_tooltip(&mut self, snap: &EngineSnapshot) {
        if !self.added {
            return;
        }
        let tip = if snap.connected {
            let model = snap
                .model
                .map(|m| m.display_name())
                .unwrap_or("DualSense");
            let bus = match snap.transport {
                Some(Transport::Bluetooth) => "蓝牙",
                Some(Transport::Usb) => "USB",
                None => "",
            };
            let hz = if snap.polling_hz > 0 {
                format!(" · {} Hz", snap.polling_hz)
            } else {
                String::new()
            };
            let batt = match snap.battery_pct {
                Some(b) if snap.charging => format!(" {b}%⚡"),
                Some(b) => format!(" {b}%"),
                None => String::new(),
            };
            format!(
                "DualFusion Native · {model} {bus}{hz}{batt} · {}",
                snap.config.output_mode.label_zh()
            )
        } else {
            format!(
                "DualFusion Native · 等待手柄 · {}",
                snap.config.output_mode.label_zh()
            )
        };
        if tip != self.last_tip {
            let nid = self.make_nid(&tip);
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
            self.last_tip = tip;
        }
    }

    pub fn show_context_menu(&self, snap: &EngineSnapshot) {
        let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        append_item(menu, IDM_SHOW_WINDOW, "打开 DualFusion Native 主界面", false);
        let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };

        for mode in OutputMode::ALL {
            let checked = snap.config.output_mode == mode;
            append_item(
                menu,
                IDM_MODE_BASE + (mode as usize),
                &format!("输出模式：{}", mode.label_zh()),
                checked,
            );
        }

        let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
        append_item(
            menu,
            IDM_TOGGLE_BT_FULL,
            "蓝牙满血模式 (0x32 触觉 / 0x36 Opus)",
            snap.config.bt_full_features,
        );
        append_item(
            menu,
            IDM_TOGGLE_HIDHIDE,
            "HidHide 隐藏实体手柄 (防双输入)",
            snap.config.hidhide_enabled,
        );
        append_item(
            menu,
            IDM_OPEN_BT_SETTINGS,
            "首次配对：打开 Windows 蓝牙设置…",
            false,
        );
        let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
        append_item(menu, IDM_EXIT, "退出 DualFusion Native", false);

        let mut pt = POINT::default();
        let _ = unsafe { GetCursorPos(&mut pt) };
        let _ = unsafe { SetForegroundWindow(self.hwnd) };
        let _ = unsafe {
            TrackPopupMenuEx(
                menu,
                (TPM_LEFTALIGN | TPM_BOTTOMALIGN).0,
                pt.x,
                pt.y,
                self.hwnd,
                None,
            )
        };
        let _ = unsafe { PostMessageW(self.hwnd, WM_NULL, WPARAM(0), LPARAM(0)) };
        let _ = unsafe { DestroyMenu(menu) };
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        if self.added {
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: 1,
                ..Default::default()
            };
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
            self.added = false;
        }
        if !self.icon.is_invalid() {
            let _ = unsafe { DestroyIcon(self.icon) };
        }
    }
}

fn append_item(menu: windows::Win32::UI::WindowsAndMessaging::HMENU, id: usize, label: &str, checked: bool) {
    let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
    let flags = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
    let _ = unsafe { AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr())) };
}

/// Renders a crisp 32x32 ARGB DualSense badge icon directly in RAM (no embedded .ico overhead).
pub fn create_dualsense_tray_icon() -> HICON {
    const W: i32 = 32;
    const H: i32 = 32;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: W,
            biHeight: -H, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let hdc = unsafe { CreateCompatibleDC(None) };
    let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let Ok(color_bmp) = (unsafe {
        CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
    }) else {
        unsafe {
            let _ = DeleteDC(hdc);
        }
        return HICON::default();
    };

    if !bits_ptr.is_null() {
        let pixels = unsafe { std::slice::from_raw_parts_mut(bits_ptr as *mut u32, (W * H) as usize) };
        for y in 0..H {
            for x in 0..W {
                let fx = (x as f32) + 0.5 - 16.0;
                let fy = (y as f32) + 0.5 - 16.0;
                let r = (fx * fx + fy * fy).sqrt();
                let px = if r <= 14.5 {
                    // PlayStation DualSense blue-violet radial gradient background
                    let t = ((fx + 15.0) / 30.0).clamp(0.0, 1.0);
                    let red = (18.0 + 36.0 * t) as u8;
                    let green = (92.0 + 48.0 * (1.0 - t)) as u8;
                    let blue = (232.0 + 20.0 * t) as u8;
                    let alpha = if r > 13.5 {
                        ((14.5 - r).clamp(0.0, 1.0) * 255.0) as u8
                    } else {
                        255
                    };
                    // Stylized controller silhouette + lightbar glow
                    let in_body = fy >= -5.0 && fy <= 4.5 && fx.abs() <= 9.5;
                    let in_left_grip = fx <= -4.0 && fx >= -10.5 && fy >= 1.5 && fy <= 9.0;
                    let in_right_grip = fx >= 4.0 && fx <= 10.5 && fy >= 1.5 && fy <= 9.0;
                    let in_lightbar = fy >= -4.0 && fy <= -2.2 && fx.abs() <= 4.5;
                    if in_lightbar {
                        pack_bgra(110, 235, 255, 255)
                    } else if in_body || in_left_grip || in_right_grip {
                        pack_bgra(242, 246, 255, 255)
                    } else {
                        pack_bgra(red, green, blue, alpha)
                    }
                } else {
                    0
                };
                pixels[(y * W + x) as usize] = px;
            }
        }
    }

    let mask_bmp = unsafe { CreateBitmap(W, H, 1, 1, None) };
    let ii = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let icon = unsafe { CreateIconIndirect(&ii) }.unwrap_or_default();

    unsafe {
        let _ = DeleteObject(color_bmp);
        let _ = DeleteObject(mask_bmp);
        let _ = DeleteDC(hdc);
    }
    icon
}

#[inline(always)]
const fn pack_bgra(r: u8, g: u8, b: u8, a: u8) -> u32 {
    ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}
