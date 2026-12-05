use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetMessageW,
    PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, TranslateMessage,
    UnregisterClassW, MSG, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WNDCLASSEXW, WS_OVERLAPPED,
};

const MUTEX_NAME: &str = "Local\\QuickClipV2SingleInstanceMutex";
const WINDOW_CLASS: &str = "QuickClipV2ActivateWindowClass";
const ACTIVATE_MSG_NAME: &str = "QuickClipV2ActivateExistingMessage";
const WM_STOP_LISTENER: u32 = WM_APP + 77;

static ACTIVATE_STATE: OnceLock<Mutex<Option<ActivateTargets>>> = OnceLock::new();

#[derive(Clone)]
struct ActivateTargets {
    flag: Arc<AtomicBool>,
    wake_cb: Arc<dyn Fn() + Send + Sync>,
    msg_id: u32,
}

unsafe extern "system" fn activate_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_STOP_LISTENER || msg == WM_CLOSE {
        let _ = DestroyWindow(hwnd);
        return LRESULT(0);
    }
    if msg == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    if let Some(lock) = ACTIVATE_STATE.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(ref targets) = *guard {
                if msg == targets.msg_id {
                    targets.flag.store(true, Ordering::SeqCst);
                    (targets.wake_cb)();
                    return LRESULT(0);
                }
            }
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub struct SingleInstanceGuard {
    mutex_handle: HANDLE,
    hwnd_raw: usize,
    thread: Option<JoinHandle<()>>,
}

impl SingleInstanceGuard {
    /// Acquire single-instance lock. Returns `Ok(None)` if an existing instance was signaled and activated.
    pub fn acquire(
        activate_flag: Arc<AtomicBool>,
        wake_cb: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Option<Self>, String> {
        unsafe {
            let mutex_str = HSTRING::from(MUTEX_NAME);
            let handle = CreateMutexW(None, false, &mutex_str)
                .map_err(|e| format!("CreateMutexW başarısız: {e}"))?;
            let already = GetLastError() == ERROR_ALREADY_EXISTS;

            let msg_name = HSTRING::from(ACTIVATE_MSG_NAME);
            let msg_id = RegisterWindowMessageW(&msg_name);

            if already {
                let class_str = HSTRING::from(WINDOW_CLASS);
                if let Ok(existing_hwnd) = FindWindowW(PCWSTR(class_str.as_ptr()), PCWSTR::null()) {
                    if !existing_hwnd.is_invalid() {
                        let _ = PostMessageW(existing_hwnd, msg_id, WPARAM(0), LPARAM(0));
                    }
                }
                let _ = CloseHandle(handle);
                return Ok(None);
            }

            let cell = ACTIVATE_STATE.get_or_init(|| Mutex::new(None));
            if let Ok(mut guard) = cell.lock() {
                *guard = Some(ActivateTargets {
                    flag: activate_flag,
                    wake_cb,
                    msg_id,
                });
            }

            let (tx, rx) = std::sync::mpsc::channel::<usize>();
            let join = thread::Builder::new()
                .name("QuickClip-SingleInstance".into())
                .spawn(move || {
                    let hinstance = GetModuleHandleW(None).unwrap_or_default();
                    let class_str = HSTRING::from(WINDOW_CLASS);
                    let wc = WNDCLASSEXW {
                        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                        lpfnWndProc: Some(activate_wnd_proc),
                        hInstance: hinstance.into(),
                        lpszClassName: PCWSTR(class_str.as_ptr()),
                        ..Default::default()
                    };
                    RegisterClassExW(&wc);

                    let title_str = HSTRING::from("QuickClipActivateListener");
                    let hwnd = CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        PCWSTR(class_str.as_ptr()),
                        PCWSTR(title_str.as_ptr()),
                        WS_OVERLAPPED,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        hinstance,
                        None,
                    )
                    .unwrap_or_default();

                    let _ = tx.send(hwnd.0 as usize);

                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = UnregisterClassW(PCWSTR(class_str.as_ptr()), hinstance);
                })
                .map_err(|e| format!("Tek örnek dinleyici başlatılamadı: {e}"))?;

            let hwnd_raw = rx.recv().unwrap_or(0);

            Ok(Some(Self {
                mutex_handle: handle,
                hwnd_raw,
                thread: Some(join),
            }))
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            if self.hwnd_raw != 0 {
                let hwnd = HWND(self.hwnd_raw as *mut _);
                let _ = PostMessageW(hwnd, WM_STOP_LISTENER, WPARAM(0), LPARAM(0));
            }
            if let Some(join) = self.thread.take() {
                let _ = join.join();
            }
            if let Some(lock) = ACTIVATE_STATE.get() {
                if let Ok(mut guard) = lock.lock() {
                    *guard = None;
                }
            }
            if !self.mutex_handle.is_invalid() {
                let _ = CloseHandle(self.mutex_handle);
            }
        }
    }
}
