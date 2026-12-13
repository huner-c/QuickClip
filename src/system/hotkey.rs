use crate::config::{canonicalize_hotkey, parse_hotkey};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_APP, WM_HOTKEY, WM_QUIT,
};

const WM_APPLY_HOTKEYS: u32 = WM_APP + 11;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    ToggleRecord = 1,
    SaveReplay = 2,
    Screenshot = 3,
}

#[derive(Debug, Clone)]
pub struct HotkeyBindings {
    pub record: String,
    pub replay: String,
    pub screenshot: String,
}

enum HotkeyCommand {
    Apply {
        bindings: HotkeyBindings,
        reply: Sender<Result<HotkeyBindings, String>>,
    },
}

pub struct GlobalHotkeyManager {
    thread_id: u32,
    cmd_tx: Sender<HotkeyCommand>,
    join: Option<JoinHandle<()>>,
}

impl GlobalHotkeyManager {
    pub fn start<F>(on_trigger: F) -> Result<(Self, HotkeyBindings, Vec<String>), String>
    where
        F: Fn(HotkeyAction) + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::channel::<HotkeyCommand>();
        let (tid_tx, tid_rx) = mpsc::channel::<u32>();

        let join = thread::Builder::new()
            .name("QuickClip-Hotkeys".into())
            .spawn(move || hotkey_thread_loop(tid_tx, cmd_rx, on_trigger))
            .map_err(|e| format!("Kısayol iş parçacığı başlatılamadı: {e}"))?;

        let thread_id = tid_rx
            .recv()
            .map_err(|_| "Kısayol iş parçacığı ID'si alınamadı.")?;

        Ok((
            Self {
                thread_id,
                cmd_tx,
                join: Some(join),
            },
            HotkeyBindings {
                record: String::new(),
                replay: String::new(),
                screenshot: String::new(),
            },
            Vec::new(),
        ))
    }

    pub fn apply_bindings(&self, bindings: HotkeyBindings) -> Result<HotkeyBindings, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.cmd_tx
            .send(HotkeyCommand::Apply {
                bindings,
                reply: reply_tx,
            })
            .map_err(|_| "Kısayol yöneticisi kapalı.")?;
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_APPLY_HOTKEYS, WPARAM(0), LPARAM(0));
        }
        reply_rx
            .recv()
            .map_err(|_| "Kısayol yanıtı alınamadı.".into())
            .and_then(|r| r)
    }
}

impl Drop for GlobalHotkeyManager {
    fn drop(&mut self) {
        unsafe {
            if self.thread_id != 0 {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn unregister_all(active: &mut Vec<i32>) {
    unsafe {
        for id in active.drain(..) {
            let _ = UnregisterHotKey(None, id);
        }
    }
}

fn try_register_one(id: i32, raw_spec: &str, active: &mut Vec<i32>) -> Result<String, String> {
    let canon = canonicalize_hotkey(raw_spec)?;
    let spec = parse_hotkey(&canon)?;
    unsafe {
        RegisterHotKey(None, id, spec.win32_modifiers(), spec.vk)
            .map_err(|e| format!("Could not register {canon} (may be in use by another app): {e}"))?;
    }
    active.push(id);
    Ok(canon)
}

fn apply_set(
    next: &HotkeyBindings,
    current: &Option<HotkeyBindings>,
    active: &mut Vec<i32>,
) -> Result<HotkeyBindings, String> {
    let r_canon = canonicalize_hotkey(&next.record)?;
    let p_canon = canonicalize_hotkey(&next.replay)?;
    let s_canon = canonicalize_hotkey(&next.screenshot)?;
    if r_canon == p_canon || r_canon == s_canon || p_canon == s_canon {
        return Err("Record, Instant Replay, and Screenshot hotkeys cannot use the same key.".into());
    }

    unregister_all(active);
    let applied = (|| -> Result<HotkeyBindings, String> {
        let rec = try_register_one(HotkeyAction::ToggleRecord as i32, &r_canon, active)?;
        let rep = try_register_one(HotkeyAction::SaveReplay as i32, &p_canon, active)?;
        let scr = try_register_one(HotkeyAction::Screenshot as i32, &s_canon, active)?;
        Ok(HotkeyBindings {
            record: rec,
            replay: rep,
            screenshot: scr,
        })
    })();

    match applied {
        Ok(ok_bindings) => Ok(ok_bindings),
        Err(err) => {
            unregister_all(active);
            if let Some(prev) = current {
                let _ = try_register_one(HotkeyAction::ToggleRecord as i32, &prev.record, active);
                let _ = try_register_one(HotkeyAction::SaveReplay as i32, &prev.replay, active);
                let _ = try_register_one(HotkeyAction::Screenshot as i32, &prev.screenshot, active);
            }
            Err(err)
        }
    }
}

fn hotkey_thread_loop<F>(
    tid_tx: Sender<u32>,
    cmd_rx: Receiver<HotkeyCommand>,
    on_trigger: F,
) where
    F: Fn(HotkeyAction) + Send + 'static,
{
    unsafe {
        let mut msg = MSG::default();
        // Ensure thread message queue exists before publishing tid
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let tid = GetCurrentThreadId();
        let _ = tid_tx.send(tid);

        let mut active_ids: Vec<i32> = Vec::new();
        let mut current_bindings: Option<HotkeyBindings> = None;

        loop {
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    HotkeyCommand::Apply { bindings, reply } => {
                        let res = apply_set(&bindings, &current_bindings, &mut active_ids);
                        if let Ok(ref ok) = res {
                            current_bindings = Some(ok.clone());
                        }
                        let _ = reply.send(res);
                    }
                }
            }

            let ret = GetMessageW(&mut msg, None, 0, 0);
            if !ret.as_bool() {
                break;
            }
            if msg.message == WM_HOTKEY {
                let id = msg.wParam.0 as i32;
                match id {
                    1 => on_trigger(HotkeyAction::ToggleRecord),
                    2 => on_trigger(HotkeyAction::SaveReplay),
                    3 => on_trigger(HotkeyAction::Screenshot),
                    _ => {}
                }
            }
        }

        unregister_all(&mut active_ids);
    }
}
