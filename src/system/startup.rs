use windows::core::{HSTRING, PCWSTR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};

const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const APP_VALUE_NAME: &str = "QuickClip";

pub fn is_run_at_startup_enabled() -> bool {
    is_run_at_startup_enabled_at(RUN_SUBKEY, APP_VALUE_NAME)
}

pub fn set_run_at_startup(enabled: bool) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("Could not resolve executable path: {e}"))?;
    let cmd = format!("\"{}\"", exe.display());
    set_run_at_startup_at(RUN_SUBKEY, APP_VALUE_NAME, enabled, &cmd)
}

pub fn is_run_at_startup_enabled_at(subkey: &str, value_name: &str) -> bool {
    unsafe {
        let sub = HSTRING::from(subkey);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &sub, 0, KEY_READ, &mut hkey).is_err() {
            return false;
        }
        let val = HSTRING::from(value_name);
        let mut val_type = REG_VALUE_TYPE(0);
        let mut buf_bytes: u32 = 0;
        let ok = RegQueryValueExW(
            hkey,
            &val,
            None,
            Some(&mut val_type),
            None,
            Some(&mut buf_bytes),
        )
        .is_ok()
            && buf_bytes > 2;
        let _ = RegCloseKey(hkey);
        ok
    }
}

pub fn set_run_at_startup_at(
    subkey: &str,
    value_name: &str,
    enabled: bool,
    command: &str,
) -> Result<(), String> {
    unsafe {
        let sub = HSTRING::from(subkey);
        let val = HSTRING::from(value_name);
        let mut hkey = HKEY::default();

        if enabled {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &sub,
                0,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
            .ok()
            .map_err(|e| format!("Could not open startup registry key: {e}"))?;

            let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_slice =
                std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            let res = RegSetValueExW(hkey, &val, 0, REG_SZ, Some(byte_slice))
                .ok()
                .map_err(|e| format!("Could not write startup registry value: {e}"));
            let _ = RegCloseKey(hkey);
            res
        } else {
            if RegOpenKeyExW(HKEY_CURRENT_USER, &sub, 0, KEY_WRITE, &mut hkey).is_err() {
                return Ok(());
            }
            let _ = RegDeleteValueW(hkey, &val);
            let _ = RegCloseKey(hkey);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_registry_roundtrip_on_isolated_test_key() {
        let subkey = format!("Software\\QuickClipTestRun_{}", std::process::id());
        let val = "QuickClipUnit";
        assert!(!is_run_at_startup_enabled_at(&subkey, val));
        set_run_at_startup_at(&subkey, val, true, r#""C:\Example\QuickClip.exe""#).unwrap();
        assert!(is_run_at_startup_enabled_at(&subkey, val));
        set_run_at_startup_at(&subkey, val, false, "").unwrap();
        assert!(!is_run_at_startup_enabled_at(&subkey, val));
        unsafe {
            let sub = HSTRING::from(subkey);
            let _ = windows::Win32::System::Registry::RegDeleteKeyW(HKEY_CURRENT_USER, &sub);
        }
    }
}
