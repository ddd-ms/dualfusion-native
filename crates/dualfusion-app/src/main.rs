#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod tray;
mod ui;

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetMessageW, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SendMessageW, SetCursor, SetForegroundWindow, SetTimer, ShowWindow,
    TranslateMessage, CS_HREDRAW, CS_VREDRAW, HWND_BROADCAST, ICON_BIG, ICON_SMALL, IDC_ARROW,
    IDC_HAND, MSG, SW_HIDE, SW_RESTORE, SW_SHOW, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_DPICHANGED,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP,
    WM_SETICON, WM_SIZE, WM_TIMER, WNDCLASSW, WS_CAPTION, WS_MINIMIZEBOX, WS_OVERLAPPED,
    WS_SYSMENU,
};

use dualfusion_core::audio_guard::AudioGuard;
use dualfusion_core::bluetooth::open_windows_bluetooth_settings;
use dualfusion_core::config::AppConfig;
use dualfusion_core::hidhide::run_filter_guard_process;
use dualfusion_core::pacer::HighResTimer;
use dualfusion_core::protocol::{ControllerModel, OutputMode};
use dualfusion_core::service::{
    current_user_sid_string, install_windows_service, is_pipe_engine_online, is_process_elevated,
    query_windows_service_state, run_as_windows_service, run_headless_engine_daemon,
    run_self_elevated_action, start_windows_service, stop_windows_service,
    uninstall_windows_service, EngineController, EngineHost, NamedPipeServer, PipeEngineClient,
    ServiceCommand, SERVICE_PIPE_NAME, WINDOWS_SERVICE_NAME,
};
use dualfusion_core::usbip::{enumerate_vhci_device_paths, UsbipCompositeServer};

use crate::tray::{
    TrayController, IDM_EXIT, IDM_MODE_BASE, IDM_OPEN_BT_SETTINGS, IDM_SHOW_WINDOW,
    IDM_TOGGLE_BT_FULL, IDM_TOGGLE_HIDHIDE, WM_TRAY_ICON,
};
use crate::ui::Direct2dUi;

const TIMER_REFRESH_ID: usize = 1;
const TIMER_SMOKE_EXIT_ID: usize = 2;
const WINDOW_LOGICAL_W: i32 = 760;
const WINDOW_LOGICAL_H: i32 = 648;

struct AppState {
    host: EngineController,
    ui: Direct2dUi,
    tray: TrayController,
    wake_msg: u32,
    quitting: bool,
    tracking_mouse: bool,
}

thread_local! {
    static APP_STATE: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // 1. Out-of-process HidHide crash recovery watcher (`--filter-guard <pid>`)
    if let Some(pos) = args.iter().position(|a| a == "--filter-guard") {
        if let Some(pid) = args.get(pos + 1).and_then(|s| s.parse::<u32>().ok()) {
            run_filter_guard_process(pid);
        }
        return;
    }

    // 2. Native Windows Service SCM mode (`--service [--pipe-user-sid <SID>]`)
    if args.iter().any(|a| a == "--service") {
        let extra_sid = args
            .iter()
            .position(|a| a == "--pipe-user-sid")
            .and_then(|i| args.get(i + 1))
            .map(|s| s.as_str());
        if let Err(e) = run_as_windows_service(extra_sid) {
            attach_parent_console();
            eprintln!("DualFusion Native Windows Service error: {e}");
            std::process::exit(1);
        }
        return;
    }

    // 2b. Windows Service SCM lifecycle CLI (`--install-service`, `--uninstall-service`, `--start-service`, `--stop-service`)
    if let Some(svc_flag) = args.iter().find(|a| {
        matches!(
            a.as_str(),
            "--install-service" | "--uninstall-service" | "--start-service" | "--stop-service"
        )
    }) {
        attach_parent_console();
        let no_elevate = args.iter().any(|a| a == "--no-elevate");
        let explicit_sid = args
            .iter()
            .position(|a| a == "--pipe-user-sid")
            .and_then(|i| args.get(i + 1))
            .cloned();
        let code = handle_service_cli_action(svc_flag, explicit_sid.as_deref(), no_elevate);
        std::process::exit(code);
    }

    // 3. Headless background engine daemon (`--engine-daemon`, zero GUI / zero GPU RAM)
    if args.iter().any(|a| a == "--engine-daemon") {
        attach_parent_console();
        let extra_sid = args
            .iter()
            .position(|a| a == "--pipe-user-sid")
            .and_then(|i| args.get(i + 1))
            .map(|s| s.as_str());
        let smoke_ms = args
            .iter()
            .position(|a| a == "--daemon-smoke-ms")
            .and_then(|i| args.get(i + 1))
            .and_then(|s| s.parse::<u64>().ok());
        run_engine_daemon_cli(extra_sid, smoke_ms);
        return;
    }

    // 4. CLI version & headless verification (`--version`, `--self-check`)
    if args.iter().any(|a| a == "--version") {
        attach_parent_console();
        println!("DualFusion Native v{} (Rust + Direct2D/Win32, x86_64)", dualfusion_core::version());
        return;
    }
    if args.iter().any(|a| a == "--self-check") {
        attach_parent_console();
        run_self_check();
        return;
    }

    let smoke_gui_ms = args
        .iter()
        .position(|a| a == "--smoke-gui-ms")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u32>().ok());
    if smoke_gui_ms.is_some() {
        attach_parent_console();
    }

    let start_minimized = args.iter().any(|a| a == "--minimized");
    let ui_only = args.iter().any(|a| a == "--ui-only");

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    // Single-instance guard (bypassed during short automated `--smoke-gui-ms` test runs)
    let wake_msg = register_wide_msg("DualFusionNative.WakeWindow");
    let single_mutex = if smoke_gui_ms.is_none() {
        let mutex_name = to_wide("Local\\DualFusionNative.SingleInstance");
        let m = unsafe { CreateMutexW(None, false, PCWSTR(mutex_name.as_ptr())) }.ok();
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = PostMessageW(HWND_BROADCAST, wake_msg, WPARAM(0), LPARAM(0));
                if let Some(h) = m {
                    let _ = CloseHandle(h);
                }
                CoUninitialize();
            }
            return;
        }
        m
    } else {
        None
    };

    let exit_code = run_gui(start_minimized, ui_only, wake_msg, smoke_gui_ms);

    if let Some(m) = single_mutex {
        unsafe {
            let _ = CloseHandle(m);
        }
    }
    unsafe { CoUninitialize() };
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

fn handle_service_cli_action(flag: &str, explicit_sid: Option<&str>, no_elevate: bool) -> i32 {
    let resolved_sid = explicit_sid
        .map(str::to_string)
        .or_else(|| current_user_sid_string().ok());

    if !is_process_elevated() {
        if no_elevate {
            eprintln!("需要管理员权限以执行 {flag}。");
            return 1;
        }
        let mut child_args = format!("{flag} --no-elevate");
        if flag == "--install-service" {
            if let Some(ref sid) = resolved_sid {
                child_args.push_str(&format!(" --pipe-user-sid {sid}"));
            }
        }
        match run_self_elevated_action(&child_args) {
            Ok(0) => {
                println!(
                    "已通过管理员提权完成 {flag}（当前服务状态：{}）。",
                    query_windows_service_state().label_zh()
                );
                return 0;
            }
            Ok(code) => {
                eprintln!("提权执行 {flag} 返回错误码 {code}。");
                return code as i32;
            }
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
    }

    let result = match flag {
        "--install-service" => match std::env::current_exe() {
            Ok(exe) => install_windows_service(&exe, resolved_sid.as_deref()),
            Err(e) => Err(format!("无法获取可执行文件路径：{e}")),
        },
        "--start-service" => start_windows_service(),
        "--stop-service" => stop_windows_service(),
        "--uninstall-service" => uninstall_windows_service(),
        _ => Err(format!("未知服务参数：{flag}")),
    };

    match result {
        Ok(msg) => {
            println!("{msg}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn run_engine_daemon_cli(extra_sid: Option<&str>, smoke_ms: Option<u64>) {
    let mutex_name = to_wide("Local\\DualFusionNative.EngineDaemon");
    let daemon_mutex = unsafe { CreateMutexW(None, false, PCWSTR(mutex_name.as_ptr())) }.ok();
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        println!("DualFusion Native Engine Daemon is already running on {SERVICE_PIPE_NAME}");
        if let Some(h) = daemon_mutex {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        return;
    }

    let stop = Arc::new(AtomicBool::new(false));
    if let Some(ms) = smoke_ms {
        let t_stop = Arc::clone(&stop);
        let _ = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(ms.max(80)));
            t_stop.store(true, Ordering::Release);
        });
    }

    let cfg = if smoke_ms.is_some() {
        AppConfig {
            bt_full_features: false,
            hidhide_enabled: false,
            auto_engage_bt_full: false,
            ..AppConfig::default()
        }
    } else {
        AppConfig::load_default()
    };

    println!(
        "DualFusion Native v{} headless engine daemon listening on {}",
        dualfusion_core::version(),
        SERVICE_PIPE_NAME
    );
    if let Err(e) = run_headless_engine_daemon(cfg, SERVICE_PIPE_NAME, extra_sid, stop) {
        eprintln!("Engine daemon failed: {e}");
        if let Some(h) = daemon_mutex {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        std::process::exit(1);
    }
    if let Some(h) = daemon_mutex {
        unsafe {
            let _ = CloseHandle(h);
        }
    }
}

fn run_gui(start_minimized: bool, ui_only: bool, wake_msg: u32, smoke_gui_ms: Option<u32>) -> i32 {
    let t_gui_start = Instant::now();
    let hinstance = unsafe { GetModuleHandleW(PCWSTR::null()) }.unwrap_or_default();
    let class_name = to_wide("DualFusionNativeMainWnd");
    let title = to_wide("DualFusion Native · DualSense 蓝牙满血引擎");

    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&wc);
    }

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let mut rc = windows::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: WINDOW_LOGICAL_W,
        bottom: WINDOW_LOGICAL_H,
    };
    let _ = unsafe { AdjustWindowRectEx(&mut rc, style, false, Default::default()) };

    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            style,
            140,
            100,
            rc.right - rc.left,
            rc.bottom - rc.top,
            None,
            None,
            hinstance,
            None,
        )
    }) else {
        return 1;
    };

    // Enable Windows 10/11 dark titlebar & Windows 11 rounded corners
    let dark_mode: i32 = 1;
    let corner_pref: u32 = DWMWCP_ROUND.0 as u32;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_mode as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner_pref as *const _ as *const _,
            std::mem::size_of::<u32>() as u32,
        );
    }

    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
    let dpi_scale = dpi / 96.0;
    if (dpi_scale - 1.0).abs() > 0.01 {
        let mut scaled = windows::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: (WINDOW_LOGICAL_W as f32 * dpi_scale).round() as i32,
            bottom: (WINDOW_LOGICAL_H as f32 * dpi_scale).round() as i32,
        };
        let _ = unsafe { AdjustWindowRectEx(&mut scaled, style, false, Default::default()) };
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
                hwnd,
                None,
                0,
                0,
                scaled.right - scaled.left,
                scaled.bottom - scaled.top,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
            )
        };
    }

    let cfg = if smoke_gui_ms.is_some() {
        AppConfig {
            bt_full_features: false,
            hidhide_enabled: false,
            auto_engage_bt_full: false,
            ..AppConfig::default()
        }
    } else {
        AppConfig::load_default()
    };
    let minimize = start_minimized || cfg.start_minimized;
    let host = if smoke_gui_ms.is_some() {
        EngineController::InProcess(Arc::new(EngineHost::start_ephemeral(cfg)))
    } else {
        EngineController::auto_connect_or_start(cfg, ui_only)
    };
    let Ok(ui) = Direct2dUi::new(dpi_scale) else {
        let _ = unsafe { DestroyWindow(hwnd) };
        return 2;
    };
    let tray = TrayController::new(hwnd);
    unsafe {
        let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(tray.icon().0 as isize));
        let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(tray.icon().0 as isize));
    }

    APP_STATE.with(|slot| {
        *slot.borrow_mut() = Some(AppState {
            host,
            ui,
            tray,
            wake_msg,
            quitting: false,
            tracking_mouse: false,
        });
    });

    unsafe {
        let _ = SetTimer(hwnd, TIMER_REFRESH_ID, 250, None);
        if let Some(ms) = smoke_gui_ms {
            let _ = SetTimer(hwnd, TIMER_SMOKE_EXIT_ID, ms.max(150), None);
        }
        let _ = ShowWindow(hwnd, if minimize { SW_HIDE } else { SW_SHOW });
    }
    let gui_ready_ms = t_gui_start.elapsed().as_secs_f64() * 1000.0;

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0).as_bool() } {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if smoke_gui_ms.is_some() {
        if let Some((ws, priv_b)) = query_process_memory_bytes() {
            println!("=== DualFusion Native Live Direct2D GUI + Tray Smoke ===");
            println!("gui_first_show_ms  : {:.2} ms", gui_ready_ms);
            println!("gui_working_set_mb : {:.2} MB ({} bytes)", ws as f64 / (1024.0 * 1024.0), ws);
            println!("gui_private_mb     : {:.2} MB ({} bytes)", priv_b as f64 / (1024.0 * 1024.0), priv_b);
        }
    }

    APP_STATE.with(|slot| {
        *slot.borrow_mut() = None;
    });
    0
}

extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let wake_handled = APP_STATE.with(|slot| {
        let borrow = slot.borrow();
        if let Some(ref st) = *borrow {
            if msg == st.wake_msg && st.wake_msg != 0 {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                }
                return true;
            }
        }
        false
    });
    if wake_handled {
        return LRESULT(0);
    }

    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
            }
            APP_STATE.with(|slot| {
                if let Some(ref mut st) = *slot.borrow_mut() {
                    let snap = st.host.snapshot();
                    st.ui.paint(hwnd, &snap);
                }
            });
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            APP_STATE.with(|slot| {
                if let Some(ref mut st) = *slot.borrow_mut() {
                    st.ui.resize(w, h);
                }
            });
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as f32;
            APP_STATE.with(|slot| {
                if let Some(ref mut st) = *slot.borrow_mut() {
                    st.ui.set_dpi_scale(new_dpi / 96.0);
                }
            });
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut need_repaint = false;
            let mut pointer_hand = false;
            APP_STATE.with(|slot| {
                if let Some(ref mut st) = *slot.borrow_mut() {
                    if !st.tracking_mouse {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        let _ = unsafe { TrackMouseEvent(&mut tme) };
                        st.tracking_mouse = true;
                    }
                    need_repaint = st.ui.set_hover_px(x, y);
                    pointer_hand = st.ui.hover_action().is_some();
                }
            });
            unsafe {
                let cursor_id = if pointer_hand { IDC_HAND } else { IDC_ARROW };
                if let Ok(cur) = LoadCursorW(None, cursor_id) {
                    let _ = SetCursor(cur);
                }
                if need_repaint {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let mut need_repaint = false;
            APP_STATE.with(|slot| {
                if let Some(ref mut st) = *slot.borrow_mut() {
                    st.tracking_mouse = false;
                    need_repaint = st.ui.clear_hover();
                }
            });
            if need_repaint {
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut handled = false;
            APP_STATE.with(|slot| {
                if let Some(ref mut st) = *slot.borrow_mut() {
                    let snap = st.host.snapshot();
                    handled = st.ui.on_click_px(x, y, &st.host, &snap);
                }
            });
            if handled {
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SMOKE_EXIT_ID => {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_SMOKE_EXIT_ID);
            }
            APP_STATE.with(|slot| {
                if let Some(ref mut st) = *slot.borrow_mut() {
                    st.quitting = true;
                }
            });
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_REFRESH_ID => {
            APP_STATE.with(|slot| {
                if let Some(ref mut st) = *slot.borrow_mut() {
                    let snap = st.host.snapshot();
                    st.tray.update_tooltip(&snap);
                }
            });
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_TRAY_ICON => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_LBUTTONDBLCLK || ev == WM_LBUTTONUP {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                }
            } else if ev == WM_RBUTTONUP {
                APP_STATE.with(|slot| {
                    if let Some(ref st) = *slot.borrow() {
                        let snap = st.host.snapshot();
                        st.tray.show_context_menu(&snap);
                    }
                });
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            match id {
                IDM_SHOW_WINDOW => unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                },
                IDM_TOGGLE_BT_FULL => APP_STATE.with(|slot| {
                    if let Some(ref st) = *slot.borrow() {
                        let cur = st.host.snapshot().config.bt_full_features;
                        st.host.send(ServiceCommand::SetBtFullFeatures(!cur));
                    }
                }),
                IDM_TOGGLE_HIDHIDE => APP_STATE.with(|slot| {
                    if let Some(ref st) = *slot.borrow() {
                        let cur = st.host.snapshot().config.hidhide_enabled;
                        st.host.send(ServiceCommand::SetHidHideEnabled(!cur));
                    }
                }),
                IDM_OPEN_BT_SETTINGS => {
                    let _ = open_windows_bluetooth_settings();
                }
                IDM_EXIT => {
                    APP_STATE.with(|slot| {
                        if let Some(ref mut st) = *slot.borrow_mut() {
                            st.quitting = true;
                        }
                    });
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
                x if (IDM_MODE_BASE..IDM_MODE_BASE + OutputMode::ALL.len()).contains(&x) => {
                    if let Some(mode) = OutputMode::from_u8((x - IDM_MODE_BASE) as u8) {
                        APP_STATE.with(|slot| {
                            if let Some(ref st) = *slot.borrow() {
                                st.host.send(ServiceCommand::SetOutputMode(mode));
                            }
                        });
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let quitting = APP_STATE.with(|slot| slot.borrow().as_ref().is_some_and(|s| s.quitting));
            if quitting {
                let _ = unsafe { DestroyWindow(hwnd) };
            } else {
                // Close button minimizes to system tray and releases GPU render target to stay ultra-lean in RAM.
                APP_STATE.with(|slot| {
                    if let Some(ref mut st) = *slot.borrow_mut() {
                        st.ui.release_render_target();
                    }
                });
                let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_REFRESH_ID);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn query_process_memory_bytes() -> Option<(usize, usize)> {
    let mut mem = PROCESS_MEMORY_COUNTERS_EX::default();
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut mem as *mut _ as *mut _,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        )
        .is_ok()
    };
    if ok {
        Some((mem.WorkingSetSize, mem.PrivateUsage))
    } else {
        None
    }
}

fn run_self_check() {
    let t0 = Instant::now();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let d2d_ok = ui::verify_direct2d_stack();
    let timer_ok = HighResTimer::new().map(|t| t.is_high_resolution()).unwrap_or(false);
    let icon = tray::create_dualsense_tray_icon();
    let icon_ok = !icon.is_invalid();
    if icon_ok {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyIcon(icon);
        }
    }

    let host = Arc::new(EngineHost::start_ephemeral(AppConfig {
        bt_full_features: false,
        hidhide_enabled: false,
        auto_engage_bt_full: false,
        ..AppConfig::default()
    }));
    let cold_init_ms = t0.elapsed().as_secs_f64() * 1000.0;
    std::thread::sleep(std::time::Duration::from_millis(120));
    let snap = host.snapshot();

    // Live self-check of local loopback USB/IP v1.1.1 server & SDDL-protected Win32 Named Pipe IPC
    let usbip_probe = UsbipCompositeServer::start(ControllerModel::DualSense, 0, None);
    let usbip_ok = usbip_probe.as_ref().map(|s| s.port()).ok();
    drop(usbip_probe);

    let test_pipe = format!(r"\\.\pipe\DualFusionNative.SelfCheck.{}", std::process::id());
    let pipe_ok = NamedPipeServer::start(&test_pipe, Arc::clone(&host), None)
        .and_then(|_srv| {
            let mut cli = PipeEngineClient::connect(&test_pipe, 500)?;
            cli.ping()?;
            let _ = cli.query_snapshot()?;
            Ok(())
        })
        .is_ok();
    let sid_ok = current_user_sid_string().is_ok();
    let daemon_online = is_pipe_engine_online(SERVICE_PIPE_NAME, 50);
    let vhci_count = enumerate_vhci_device_paths().len();
    let svc_state = query_windows_service_state();
    let audio_readonly = AudioGuard::new().inspect_readonly();

    println!("=== DualFusion Native Self-Check ===");
    println!("version            : {}", dualfusion_core::version());
    println!("direct2d_dwrite    : {}", if d2d_ok.is_ok() { "OK" } else { "FAIL" });
    println!("tray_vector_hicon  : {}", if icon_ok { "OK" } else { "FAIL" });
    println!("high_res_timer     : {}", if timer_ok { "HIGH_RES (~0.3ms)" } else { "STANDARD" });
    println!("usbip_loopback_srv : {}", match usbip_ok { Some(p) => format!("OK (127.0.0.1:{p})"), None => "FAIL".into() });
    println!("usbip_win2_vhci    : {} interface(s)", vhci_count);
    println!("named_pipe_sddl    : {} (sid_ok={}, daemon_online={})", if pipe_ok { "OK" } else { "FAIL" }, sid_ok, daemon_online);
    println!("windows_service    : {} ({:?})", WINDOWS_SERVICE_NAME, svc_state);
    println!(
        "audio_guard_ro     : policy_cfg={}, ds_ch={}, def_render=\"{}\", def_capture=\"{}\"",
        audio_readonly.policy_config_available,
        audio_readonly.channel_state.label_zh(),
        audio_readonly.default_render_name,
        audio_readonly.default_capture_name
    );
    println!("bt_adapter         : {} (radio_on={}, paired_ds={})", snap.bt_env.has_adapter, snap.bt_env.radio_enabled, snap.bt_env.paired_controllers.len());
    println!("onboarding_step    : {:?}", snap.onboarding_step);
    println!(
        "drivers            : usbip={:?}, hidhide={:?}, vigem={:?}, opus={} ({}, path=\"{}\")",
        snap.drivers.usbip_win2,
        snap.drivers.hidhide,
        snap.drivers.vigembus,
        snap.drivers.opus_available,
        snap.drivers.opus_version,
        snap.drivers.opus_path
    );
    println!("cold_init_ms       : {:.2} ms", cold_init_ms);
    if let Some((ws, priv_b)) = query_process_memory_bytes() {
        println!("working_set_mb     : {:.2} MB ({} bytes)", ws as f64 / (1024.0 * 1024.0), ws);
        println!("private_bytes_mb   : {:.2} MB ({} bytes)", priv_b as f64 / (1024.0 * 1024.0), priv_b);
    }

    drop(host);
    unsafe { CoUninitialize() };
    if d2d_ok.is_err() || !icon_ok || usbip_ok.is_none() || !pipe_ok {
        std::process::exit(1);
    }
}

fn attach_parent_console() {
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    unsafe {
        let _ = AttachConsole(0xFFFF_FFFF); // ATTACH_PARENT_PROCESS
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn register_wide_msg(name: &str) -> u32 {
    let w = to_wide(name);
    unsafe { RegisterWindowMessageW(PCWSTR(w.as_ptr())) }
}
