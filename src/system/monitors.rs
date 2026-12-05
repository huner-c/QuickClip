use crate::config::MonitorInfo;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW, ENUM_CURRENT_SETTINGS, MONITORINFOEXW,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut raw_list: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return raw_list;
        };

        let mut adapter_idx: u32 = 0;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
            let mut output_idx: u32 = 0;
            while let Ok(output) = adapter.EnumOutputs(output_idx) {
                if let Ok(desc) = output.GetDesc() {
                    if desc.AttachedToDesktop.as_bool() {
                    let coords = desc.DesktopCoordinates;
                    let width = (coords.right - coords.left).max(0) as u32;
                    let height = (coords.bottom - coords.top).max(0) as u32;
                    if width > 0 && height > 0 {
                        let raw_dev = utf16_slice_to_string(&desc.DeviceName);
                        let clean_name = raw_dev.strip_prefix("\\\\.\\").unwrap_or(&raw_dev).to_string();

                        let mut is_primary = false;
                        let mut mi = MONITORINFOEXW::default();
                        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
                        if GetMonitorInfoW(desc.Monitor, &mut mi.monitorInfo).as_bool() {
                            is_primary = (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
                        }

                        let mut dm = DEVMODEW::default();
                        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
                        let refresh_hz = if EnumDisplaySettingsW(
                            PCWSTR(desc.DeviceName.as_ptr()),
                            ENUM_CURRENT_SETTINGS,
                            &mut dm,
                        )
                        .as_bool()
                        {
                            dm.dmDisplayFrequency
                        } else {
                            60
                        };

                        raw_list.push(MonitorInfo {
                            index: 0,
                            name: clean_name,
                            width,
                            height,
                            left: coords.left,
                            top: coords.top,
                            refresh_hz,
                            is_primary,
                            adapter_index: adapter_idx,
                            output_index: output_idx,
                        });
                        }
                    }
                }
                output_idx += 1;
            }
            adapter_idx += 1;
        }
    }

    // Sort primary display first, then left-to-right / top-to-bottom.
    raw_list.sort_by_key(|m| (!m.is_primary, m.left, m.top));
    for (idx, m) in raw_list.iter_mut().enumerate() {
        m.index = idx + 1;
    }
    raw_list
}

pub fn resolve_monitor(monitors: &[MonitorInfo], index: usize) -> Option<MonitorInfo> {
    monitors
        .iter()
        .find(|m| m.index == index)
        .cloned()
        .or_else(|| monitors.first().cloned())
}

fn utf16_slice_to_string(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerates_at_least_one_monitor_cleanly() {
        let mons = enumerate_monitors();
        assert!(!mons.is_empty(), "Expected at least one display");
        assert_eq!(mons[0].index, 1);
        assert!(mons[0].width > 0 && mons[0].height > 0);
    }
}
