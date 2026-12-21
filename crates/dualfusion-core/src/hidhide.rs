//! Native `\\.\HidHide` IOCTL driver control (`0x80016000 + offset*4`),
//! safety-validated rule planner, atomic recovery journal, and crash-watcher guard.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenEventW, OpenProcess, QueryFullProcessImageNameW,
    SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, PROCESS_NAME_NATIVE,
    PROCESS_SYNCHRONIZE,
};

use crate::config::app_data_dir;
use crate::hid::instance_id_from_hid_path;

const IOCTL_BASE: u32 = 0x8001_6000;
const IOCTL_GET_WHITELIST: u32 = 0;
const IOCTL_SET_WHITELIST: u32 = 1;
const IOCTL_GET_BLACKLIST: u32 = 2;
const IOCTL_SET_BLACKLIST: u32 = 3;
const IOCTL_GET_ACTIVE: u32 = 4;
const IOCTL_SET_ACTIVE: u32 = 5;
const IOCTL_GET_INVERSE: u32 = 6;

pub fn encode_multi_sz(entries: &[String]) -> Vec<u8> {
    let mut wide: Vec<u16> = Vec::new();
    for entry in entries {
        if entry.is_empty() {
            continue;
        }
        wide.extend(entry.encode_utf16());
        wide.push(0);
    }
    if wide.is_empty() {
        wide.push(0);
    }
    wide.push(0);
    let mut bytes = Vec::with_capacity(wide.len() * 2);
    for w in wide {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes
}

pub fn decode_multi_sz(bytes: &[u8]) -> Result<Vec<String>, String> {
    if bytes.len() > 4_000_000 || (bytes.len() % 2) != 0 {
        return Err(format!("Invalid HidHide list size: {}", bytes.len()));
    }
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let words: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let full = String::from_utf16_lossy(&words);
    Ok(full
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

/// Pure, unit-tested HidHide rule delta plan ensuring DualFusion NEVER clobbers pre-existing user rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HideChange {
    pub device: String,
    pub image: String,
    pub add_app: bool,
    pub activate: bool,
    pub owner_pid: u32,
}

impl HideChange {
    pub fn plan(
        device_id: &str,
        image: &str,
        apps: &[String],
        devices: &[String],
        active: bool,
        inverse: bool,
        owner_pid: u32,
    ) -> Result<Self, String> {
        if inverse {
            return Err("HidHide 正在使用反向白名单模式，请先在 HidHide Client 中关闭反向模式。".into());
        }
        if !active && !devices.is_empty() {
            return Err("HidHide 存在已停用的设备隐藏规则，为保护现有配置已拒绝自动接管。".into());
        }
        if devices.iter().any(|existing| {
            let base = existing.split('!').next().unwrap_or(existing);
            base.eq_ignore_ascii_case(device_id)
        }) {
            return Err("此手柄已存在 HidHide 隐藏规则，请先在 HidHide Client 检查。".into());
        }
        let add_app = !apps.iter().any(|a| a.eq_ignore_ascii_case(image));
        Ok(Self {
            device: device_id.to_string(),
            image: image.to_string(),
            add_app,
            activate: !active,
            owner_pid,
        })
    }

    pub fn remove_entry(list: &[String], entry: &str) -> Vec<String> {
        list.iter()
            .filter(|x| !x.eq_ignore_ascii_case(entry))
            .cloned()
            .collect()
    }

    pub fn is_ready(&self, apps: &[String], devices: &[String], active: bool, inverse: bool) -> bool {
        active
            && !inverse
            && devices.iter().any(|d| d.eq_ignore_ascii_case(&self.device))
            && apps.iter().any(|a| a.eq_ignore_ascii_case(&self.image))
    }

    pub fn serialize_journal(&self) -> String {
        format!(
            "device={}\nimage={}\nadd_app={}\nactivate={}\nowner_pid={}\n",
            self.device,
            self.image,
            self.add_app as u8,
            self.activate as u8,
            self.owner_pid
        )
    }

    pub fn deserialize_journal(text: &str) -> Result<Self, String> {
        let mut device = String::new();
        let mut image = String::new();
        let mut add_app = false;
        let mut activate = false;
        let mut owner_pid = 0u32;
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "device" => device = v.trim().to_string(),
                    "image" => image = v.trim().to_string(),
                    "add_app" => add_app = v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"),
                    "activate" => activate = v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"),
                    "owner_pid" => owner_pid = v.trim().parse().unwrap_or(0),
                    _ => {}
                }
            }
        }
        if device.is_empty() || image.is_empty() {
            return Err("Incomplete HidHide journal".into());
        }
        Ok(Self {
            device,
            image,
            add_app,
            activate,
            owner_pid,
        })
    }
}

pub struct HidHideDriver {
    handle: HANDLE,
}

impl HidHideDriver {
    pub fn open() -> Result<Self, String> {
        let path: Vec<u16> = "\\\\.\\HidHide\0".encode_utf16().collect();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|e| format!("无法打开 \\\\.\\HidHide 控制句柄: {e}"))?;
        Ok(Self { handle })
    }

    pub fn is_available() -> bool {
        Self::open()
            .and_then(|d| d.inverse().map(|inv| !inv))
            .unwrap_or(false)
    }

    pub fn current_native_image_path() -> Result<String, String> {
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                GetCurrentProcess(),
                PROCESS_NAME_NATIVE,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        }
        .map_err(|e| format!("QueryFullProcessImageNameW failed: {e}"))?;
        Ok(String::from_utf16_lossy(&buf[..len as usize]))
    }

    fn ioctl(&self, offset: u32, input: Option<&[u8]>, output: Option<&mut [u8]>) -> Result<usize, String> {
        let code = IOCTL_BASE + offset * 4;
        let mut written = 0u32;
        let (in_ptr, in_len) = match input {
            Some(s) => (Some(s.as_ptr() as *const _), s.len() as u32),
            None => (None, 0),
        };
        let (out_ptr, out_len) = match output {
            Some(s) => (Some(s.as_mut_ptr() as *mut _), s.len() as u32),
            None => (None, 0),
        };
        unsafe {
            DeviceIoControl(
                self.handle,
                code,
                in_ptr,
                in_len,
                out_ptr,
                out_len,
                Some(&mut written),
                None,
            )
        }
        .map_err(|e| format!("HidHide DeviceIoControl(offset={offset}) failed: {e}"))?;
        Ok(written as usize)
    }

    fn get_list(&self, offset: u32) -> Result<Vec<String>, String> {
        let size = self.ioctl(offset, None, None)?;
        if size == 0 {
            return Ok(Vec::new());
        }
        if size > 4_000_000 || (size % 2) != 0 {
            return Err(format!("HidHide list size invalid: {size}"));
        }
        let mut buf = vec![0u8; size];
        let actual = self.ioctl(offset, None, Some(&mut buf))?;
        decode_multi_sz(&buf[..actual])
    }

    fn get_flag(&self, offset: u32) -> Result<bool, String> {
        let mut one = [0u8; 1];
        let n = self.ioctl(offset, None, Some(&mut one))?;
        if n != 1 {
            return Err("无法读取 HidHide 标志位".into());
        }
        Ok(one[0] != 0)
    }

    pub fn apps(&self) -> Result<Vec<String>, String> {
        self.get_list(IOCTL_GET_WHITELIST)
    }

    pub fn set_apps(&self, list: &[String]) -> Result<(), String> {
        let data = encode_multi_sz(list);
        self.ioctl(IOCTL_SET_WHITELIST, Some(&data), None)?;
        Ok(())
    }

    pub fn devices(&self) -> Result<Vec<String>, String> {
        self.get_list(IOCTL_GET_BLACKLIST)
    }

    pub fn set_devices(&self, list: &[String]) -> Result<(), String> {
        let data = encode_multi_sz(list);
        self.ioctl(IOCTL_SET_BLACKLIST, Some(&data), None)?;
        Ok(())
    }

    pub fn active(&self) -> Result<bool, String> {
        self.get_flag(IOCTL_GET_ACTIVE)
    }

    pub fn set_active(&self, active: bool) -> Result<(), String> {
        let one = [u8::from(active)];
        self.ioctl(IOCTL_SET_ACTIVE, Some(&one), None)?;
        Ok(())
    }

    pub fn inverse(&self) -> Result<bool, String> {
        self.get_flag(IOCTL_GET_INVERSE)
    }

    pub fn restore(&self, plan: &HideChange) -> Result<(), String> {
        let devices = self.devices()?;
        let remaining = HideChange::remove_entry(&devices, &plan.device);
        if remaining.len() != devices.len() {
            self.set_devices(&remaining)?;
        }
        if plan.activate && remaining.is_empty() && self.active()? {
            self.set_active(false)?;
        }
        if plan.add_app && !self.inverse()? {
            let apps = self.apps()?;
            let keep = HideChange::remove_entry(&apps, &plan.image);
            if keep.len() != apps.len() {
                self.set_apps(&keep)?;
            }
        }
        Ok(())
    }
}

impl Drop for HidHideDriver {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

fn journal_path() -> PathBuf {
    app_data_dir().join("hidhide-session.journal")
}

fn guard_signal_name(pid: u32) -> Vec<u16> {
    format!("Local\\DualFusionNative.FilterReady.{pid}\0")
        .encode_utf16()
        .collect()
}

/// Out-of-process crash guard entry point (`dualfusion-native.exe --filter-guard <pid>`).
/// Waits for parent exit and guarantees HidHide restoration even after abnormal termination.
pub fn run_filter_guard_process(parent_pid: u32) {
    let parent = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, parent_pid) } {
        Ok(h) => h,
        Err(_) => {
            let _ = recover_journal(Some(parent_pid));
            return;
        }
    };
    let ev_name = guard_signal_name(parent_pid);
    if let Ok(ready) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(ev_name.as_ptr())) } {
        unsafe {
            let _ = SetEvent(ready);
            let _ = CloseHandle(ready);
        }
    }
    unsafe {
        let _ = WaitForSingleObject(parent, u32::MAX);
        let _ = CloseHandle(parent);
    }
    let _ = recover_journal(Some(parent_pid));
}

pub fn recover_journal(owner_filter: Option<u32>) -> bool {
    let path = journal_path();
    if !path.exists() {
        return true;
    }
    for _ in 0..12 {
        let Ok(content) = fs::read_to_string(&path) else {
            return true;
        };
        let Ok(plan) = HideChange::deserialize_journal(&content) else {
            let _ = fs::remove_file(&path);
            return true;
        };
        if let Some(pid) = owner_filter {
            if plan.owner_pid != pid {
                return true;
            }
        }
        if let Ok(drv) = HidHideDriver::open() {
            if drv.restore(&plan).is_ok() {
                let _ = fs::remove_file(&path);
                return true;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
    false
}

/// Active HidHide takeover lease with RAII automatic restoration on drop.
pub struct HidHideTakeover {
    lease: Option<HideChange>,
    steam_allowlisted: bool,
}

impl HidHideTakeover {
    pub fn new() -> Self {
        Self {
            lease: None,
            steam_allowlisted: false,
        }
    }

    pub fn is_active(&self) -> bool {
        self.lease.is_some()
    }

    pub fn steam_allowlisted(&self) -> bool {
        self.steam_allowlisted
    }

    pub fn active_device_id(&self) -> &str {
        self.lease.as_ref().map(|l| l.device.as_str()).unwrap_or("")
    }

    fn spawn_crash_guard() -> Result<(), String> {
        let pid = std::process::id();
        let ev_name = guard_signal_name(pid);
        let ready = unsafe { CreateEventW(None, true, false, PCWSTR(ev_name.as_ptr())) }
            .map_err(|e| format!("CreateEventW(guard) failed: {e}"))?;
        let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let spawn_res = Command::new(exe)
            .arg("--filter-guard")
            .arg(pid.to_string())
            .spawn();
        let ok = match spawn_res {
            Ok(_) => unsafe { WaitForSingleObject(ready, 4_000) == WAIT_OBJECT_0 },
            Err(_) => false,
        };
        unsafe {
            let _ = CloseHandle(ready);
        }
        if !ok {
            return Err("无法启动 HidHide 退出恢复守护进程".into());
        }
        Ok(())
    }

    pub fn acquire(&mut self, hid_device_path: &str) -> Result<(), String> {
        if self.lease.is_some() {
            return Ok(());
        }
        let dev_id = instance_id_from_hid_path(hid_device_path)
            .ok_or_else(|| "无效的 DualSense HID 路径".to_string())?;
        Self::spawn_crash_guard()?;
        if !recover_journal(None) {
            return Err("上次 HidHide 规则未能恢复，请先关闭 HidHide Client 后重试".into());
        }

        let drv = HidHideDriver::open()?;
        let apps = drv.apps()?;
        let devices = drv.devices()?;
        let active = drv.active()?;
        let inverse = drv.inverse()?;
        self.steam_allowlisted = !inverse
            && apps
                .iter()
                .any(|a| a.to_ascii_lowercase().ends_with("\\steam.exe"));

        let image = HidHideDriver::current_native_image_path()?;
        let plan = HideChange::plan(
            &dev_id,
            &image,
            &apps,
            &devices,
            active,
            inverse,
            std::process::id(),
        )?;

        let dir = app_data_dir();
        let _ = fs::create_dir_all(&dir);
        let jpath = journal_path();
        fs::write(&jpath, plan.serialize_journal())
            .map_err(|e| format!("无法写入 HidHide 恢复日志: {e}"))?;

        let apply = (|| -> Result<(), String> {
            if plan.add_app {
                let mut next_apps = apps.clone();
                next_apps.push(plan.image.clone());
                drv.set_apps(&next_apps)?;
            }
            let mut next_devs = devices.clone();
            next_devs.push(plan.device.clone());
            drv.set_devices(&next_devs)?;
            if plan.activate {
                drv.set_active(true)?;
            }
            let ok = plan.is_ready(&drv.apps()?, &drv.devices()?, drv.active()?, drv.inverse()?);
            if !ok {
                return Err("HidHide 规则回读校验失败".into());
            }
            Ok(())
        })();

        match apply {
            Ok(()) => {
                self.lease = Some(plan);
                Ok(())
            }
            Err(e) => {
                let _ = drv.restore(&plan);
                let _ = fs::remove_file(&jpath);
                Err(e)
            }
        }
    }

    pub fn release(&mut self) {
        if self.lease.is_some() {
            let _ = recover_journal(Some(std::process::id()));
            self.lease = None;
            self.steam_allowlisted = false;
        }
    }
}

impl Default for HidHideTakeover {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HidHideTakeover {
    fn drop(&mut self) {
        self.release();
    }
}
