//! Physical DualSense / DualSense Edge HID enumeration (SetupAPI + HID + CfgMgr32)
//! with strict ROOT\/USBIP/ViGEm/HIDMaestro loopback rejection and Win32 I/O stream.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;

use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, CM_Get_Device_IDW, CM_Get_Parent, CM_Locate_DevNodeW,
    CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid,
    HidD_GetPreparsedData, HidP_GetCaps, HIDD_ATTRIBUTES, HIDP_CAPS, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Devices::Properties::{DEVPROPKEY, DEVPROPTYPE};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

use crate::pacer::BtOutputSink;
use crate::protocol::{ControllerModel, Transport, SONY_VID, USB_INPUT_REPORT_LEN};

#[derive(Debug, Clone)]
pub struct ProbedController {
    pub model: ControllerModel,
    pub transport: Transport,
    pub device_path: String,
    pub instance_id: String,
    pub max_input_len: usize,
    pub max_output_len: usize,
    pub hidhide_filter_attached: bool,
}

/// Returns `true` if `device_id` belongs to a virtual controller bus (ViGEm / HIDMaestro / usbip-win2 / ROOT\).
pub fn is_virtual_bus_id(device_id: &str) -> bool {
    if device_id.is_empty() {
        return false;
    }
    let key = device_id.to_ascii_uppercase();
    key.starts_with("ROOT\\")
        || key.contains("HIDMAESTRO")
        || key.contains("VIGEM")
        || key.contains("VIRTUALPAD")
        || key.contains("USBIP")
        || key.contains("ALKAID")
}

/// Extracts the Windows PnP device instance ID (`HID\VID_054C&PID_0CE6\...`) from a device interface path.
pub fn instance_id_from_hid_path(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('#').collect();
    if parts.len() < 4 || !parts[0].to_ascii_lowercase().ends_with("\\hid") {
        return None;
    }
    Some(format!("HID\\{}\\{}", parts[1], parts[2]).to_ascii_uppercase())
}

pub fn normalize_device_path(path: &str) -> String {
    let trimmed = path.trim();
    if let Some(rest) = trimmed.strip_prefix("\\??\\") {
        format!("\\\\?\\{rest}")
    } else {
        trimmed.to_string()
    }
}

/// Walks the PnP parent chain via CfgMgr32, rejecting any `ROOT\` / virtual bus ancestor and requiring
/// a real `PCI\` or `ACPI\` hardware root plus `USB\` / `BTHENUM\` / `BTHLEDEVICE\` transport bus.
pub fn is_physical_instance_id(instance_id: &str) -> bool {
    let trimmed = instance_id.trim();
    if trimmed.is_empty() || is_virtual_bus_id(trimmed) {
        return false;
    }
    let wide: Vec<u16> = trimmed.encode_utf16().chain(std::iter::once(0)).collect();
    let mut node: u32 = 0;
    if unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(wide.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) }
        != CR_SUCCESS
    {
        return false;
    }

    let upper_self = trimmed.to_ascii_uppercase();
    let mut saw_bus = upper_self.starts_with("USB\\")
        || upper_self.starts_with("BTHENUM\\")
        || upper_self.starts_with("BTHLEDEVICE\\");
    let mut saw_hw_root = false;
    let mut buf = [0u16; 512];

    for _ in 0..16 {
        let mut parent: u32 = 0;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS {
            break;
        }
        node = parent;
        if unsafe { CM_Get_Device_IDW(node, &mut buf, 0) } != CR_SUCCESS {
            return false;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let key = OsString::from_wide(&buf[..end])
            .to_string_lossy()
            .to_ascii_uppercase();
        if is_virtual_bus_id(&key) {
            return false;
        }
        if key.starts_with("USB\\")
            || key.starts_with("BTHENUM\\")
            || key.starts_with("BTHLEDEVICE\\")
        {
            saw_bus = true;
        }
        if key.starts_with("PCI\\") || key.starts_with("ACPI\\") {
            saw_hw_root = true;
            break;
        }
    }
    saw_bus && saw_hw_root
}

/// Checks if `\Driver\HidHide` is attached as an upper filter on `instance_id`.
pub fn is_hidhide_filter_attached(instance_id: &str) -> bool {
    let wide: Vec<u16> = instance_id.encode_utf16().chain(std::iter::once(0)).collect();
    let mut node: u32 = 0;
    if unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(wide.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) }
        != CR_SUCCESS
    {
        return false;
    }
    let key = DEVPROPKEY {
        fmtid: GUID::from_u128(0x540B947E_8B40_45BC_A8A2_6A0B894CBDA2),
        pid: 14,
    };
    let mut prop_type = DEVPROPTYPE(0);
    let mut buf = vec![0u8; 4096];
    let mut size = buf.len() as u32;
    let cr = unsafe {
        CM_Get_DevNode_PropertyW(
            node,
            &key,
            &mut prop_type,
            Some(buf.as_mut_ptr()),
            &mut size,
            0,
        )
    };
    if cr != CR_SUCCESS || size < 2 {
        return false;
    }
    let u16s: Vec<u16> = buf[..(size as usize) & !1]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let joined = String::from_utf16_lossy(&u16s);
    joined
        .split('\0')
        .any(|s| s.eq_ignore_ascii_case("\\Driver\\HidHide"))
}

/// Enumerates all currently connected physical DualSense / DualSense Edge controllers.
/// Wired USB devices are sorted ahead of Bluetooth so plugging in USB seamlessly preempts BT.
pub fn enumerate_physical_controllers() -> Vec<ProbedController> {
    let mut results = Vec::new();
    let hid_guid = unsafe { HidD_GetHidGuid() };
    let dev_info = match unsafe {
        SetupDiGetClassDevsW(
            Some(&hid_guid),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    } {
        Ok(h) => h,
        Err(_) => return results,
    };

    let mut index = 0u32;
    loop {
        let mut iface_data = SP_DEVICE_INTERFACE_DATA {
            cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        if unsafe { SetupDiEnumDeviceInterfaces(dev_info, None, &hid_guid, index, &mut iface_data) }
            .is_err()
        {
            break;
        }
        index += 1;

        let mut required_bytes = 0u32;
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &iface_data,
                None,
                0,
                Some(&mut required_bytes),
                None,
            )
        };
        if required_bytes == 0 || required_bytes > 16384 {
            continue;
        }
        let mut detail_buf = vec![0u8; required_bytes as usize];
        let detail_ptr = detail_buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        unsafe {
            (*detail_ptr).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        }
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &iface_data,
                Some(detail_ptr),
                required_bytes,
                None,
                None,
            )
        }
        .is_err()
        {
            continue;
        }

        let path_ptr = unsafe { std::ptr::addr_of!((*detail_ptr).DevicePath) as *const u16 };
        let path = unsafe { read_wide_cstr(path_ptr, (required_bytes as usize) / 2) };
        let norm_path = normalize_device_path(&path);
        let lower = norm_path.to_ascii_lowercase();
        if !lower.contains("vid_054c") || (!lower.contains("pid_0ce6") && !lower.contains("pid_0df2")) {
            continue;
        }
        let Some(inst_id) = instance_id_from_hid_path(&norm_path) else {
            continue;
        };
        if !is_physical_instance_id(&inst_id) {
            continue;
        }

        if let Some((model, in_len, out_len)) = probe_hid_caps(&norm_path) {
            if in_len < USB_INPUT_REPORT_LEN {
                continue;
            }
            let transport = if in_len == USB_INPUT_REPORT_LEN {
                Transport::Usb
            } else {
                Transport::Bluetooth
            };
            results.push(ProbedController {
                model,
                transport,
                device_path: norm_path,
                instance_id: inst_id.clone(),
                max_input_len: in_len,
                max_output_len: out_len,
                hidhide_filter_attached: is_hidhide_filter_attached(&inst_id),
            });
        }
    }

    unsafe {
        let _ = SetupDiDestroyDeviceInfoList(dev_info);
    }

    results.sort_by_key(|c| (c.transport != Transport::Usb, c.max_input_len));
    results
}

unsafe fn read_wide_cstr(ptr: *const u16, max_units: usize) -> String {
    let mut len = 0usize;
    while len < max_units && *ptr.add(len) != 0 {
        len += 1;
    }
    let slice = std::slice::from_raw_parts(ptr, len);
    OsString::from_wide(slice).to_string_lossy().into_owned()
}

fn probe_hid_caps(device_path: &str) -> Option<(ControllerModel, usize, usize)> {
    let wide: Vec<u16> = device_path.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .ok()?;
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }

    let mut attrs = HIDD_ATTRIBUTES {
        Size: std::mem::size_of::<HIDD_ATTRIBUTES>() as u32,
        ..Default::default()
    };
    let ok_attr = unsafe { HidD_GetAttributes(handle, &mut attrs).as_bool() };
    let model = if ok_attr && attrs.VendorID == SONY_VID {
        ControllerModel::from_pid(attrs.ProductID)
    } else {
        None
    };

    let mut caps = HIDP_CAPS::default();
    let mut preparsed = PHIDP_PREPARSED_DATA::default();
    let got_caps = if model.is_some() && unsafe { HidD_GetPreparsedData(handle, &mut preparsed).as_bool() } {
        let ok = unsafe { HidP_GetCaps(preparsed, &mut caps) }.is_ok();
        let _ = unsafe { HidD_FreePreparsedData(preparsed) };
        ok
    } else {
        false
    };

    unsafe {
        let _ = CloseHandle(handle);
    }

    if got_caps {
        model.map(|m| {
            (
                m,
                caps.InputReportByteLength as usize,
                caps.OutputReportByteLength as usize,
            )
        })
    } else {
        None
    }
}

/// Live Win32 HID device handle with overlapped bounded-timeout I/O and BT `0x31` enhanced activation.
pub struct HidControllerStream {
    handle: HANDLE,
    read_ev: HANDLE,
    write_ev: HANDLE,
    max_input_len: usize,
    max_output_len: usize,
}

unsafe impl Send for HidControllerStream {}

impl HidControllerStream {
    pub fn open(info: &ProbedController, activate_bt_enhanced: bool) -> Result<Self, String> {
        let wide: Vec<u16> = info
            .device_path
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                None,
            )
        }
        .map_err(|e| format!("CreateFileW({}) failed: {e}", info.device_path))?;

        let read_ev = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW(read) failed: {e}"))?;
        let write_ev = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(ev) => ev,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(read_ev);
                    let _ = CloseHandle(handle);
                }
                return Err(format!("CreateEventW(write) failed: {e}"));
            }
        };

        let stream = Self {
            handle,
            read_ev,
            write_ev,
            max_input_len: info.max_input_len.max(USB_INPUT_REPORT_LEN),
            max_output_len: info.max_output_len,
        };
        if activate_bt_enhanced && info.transport == Transport::Bluetooth {
            stream.enable_bt_enhanced_reports();
        }
        Ok(stream)
    }

    /// Requests Feature Report `0x05` (41 bytes calibration), switching DualSense BT from 0x01 simple to 0x31 full!
    pub fn enable_bt_enhanced_reports(&self) -> bool {
        let mut cal = [0u8; 41];
        cal[0] = 0x05;
        unsafe { HidD_GetFeature(self.handle, cal.as_mut_ptr() as *mut _, cal.len() as u32).as_bool() }
    }

    pub fn read_report_timeout(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize, String> {
        let want = buf.len().min(self.max_input_len);
        let mut ov = OVERLAPPED {
            hEvent: self.read_ev,
            ..Default::default()
        };
        unsafe {
            let _ = ResetEvent(self.read_ev);
        }
        let mut read = 0u32;
        let res = unsafe { ReadFile(self.handle, Some(&mut buf[..want]), Some(&mut read), Some(&mut ov)) };
        if res.is_ok() {
            return Ok(read as usize);
        }
        if unsafe { GetLastError() } != ERROR_IO_PENDING {
            return Err("HID ReadFile failed".into());
        }
        if unsafe { WaitForSingleObject(self.read_ev, timeout_ms) } != WAIT_OBJECT_0 {
            unsafe {
                let _ = CancelIoEx(self.handle, Some(&ov));
            }
            return Ok(0);
        }
        let mut transferred = 0u32;
        unsafe { GetOverlappedResult(self.handle, &ov, &mut transferred, false) }
            .map_err(|e| format!("HID ReadFile overlapped failed: {e}"))?;
        Ok(transferred as usize)
    }
}

impl BtOutputSink for HidControllerStream {
    fn max_output_report_len(&self) -> usize {
        self.max_output_len
    }

    fn write_report(&mut self, data: &[u8]) -> Result<(), String> {
        let mut ov = OVERLAPPED {
            hEvent: self.write_ev,
            ..Default::default()
        };
        unsafe {
            let _ = ResetEvent(self.write_ev);
        }
        let mut written = 0u32;
        let res = unsafe { WriteFile(self.handle, Some(data), Some(&mut written), Some(&mut ov)) };
        if res.is_ok() {
            return Ok(());
        }
        if unsafe { GetLastError() } != ERROR_IO_PENDING {
            return Err(format!(
                "HID WriteFile(id=0x{:02X}, len={}) failed",
                data.first().copied().unwrap_or(0),
                data.len()
            ));
        }
        if unsafe { WaitForSingleObject(self.write_ev, 150) } != WAIT_OBJECT_0 {
            unsafe {
                let _ = CancelIoEx(self.handle, Some(&ov));
            }
            return Err("HID WriteFile timed out".into());
        }
        let mut transferred = 0u32;
        unsafe { GetOverlappedResult(self.handle, &ov, &mut transferred, false) }
            .map_err(|e| format!("HID WriteFile overlapped failed: {e}"))?;
        Ok(())
    }
}

impl Drop for HidControllerStream {
    fn drop(&mut self) {
        unsafe {
            if !self.read_ev.is_invalid() {
                let _ = CloseHandle(self.read_ev);
            }
            if !self.write_ev.is_invalid() {
                let _ = CloseHandle(self.write_ev);
            }
            if !self.handle.is_invalid() {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}
