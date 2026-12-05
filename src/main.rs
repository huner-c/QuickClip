#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

mod capture;
mod config;
mod system;
mod ui;

use crate::capture::engine::{probe_capabilities, run_smoke_test};
use crate::config::{default_settings_path, load_settings};
use crate::system::monitors::enumerate_monitors;
use crate::system::single_instance::SingleInstanceGuard;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--headless-check") {
        let settings = load_settings(&default_settings_path());
        let monitors = enumerate_monitors();
        let mon = monitors.first().expect("En az bir ekran bekleniyordu");
        let (enc, hw, aud) = probe_capabilities(mon).expect("GPU/MFT yetenek kontrolü başarısız");
        println!(
            "QuickClip v2 headless OK: monitors={}, encoder={}, hardware={}, wasapi_audio={}, replay_enabled={}, replay_sec={}",
            monitors.len(),
            enc,
            hw,
            aud,
            settings.replay_enabled,
            settings.replay_duration_sec
        );
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--smoke-test") {
        let dir = args
            .get(pos + 1)
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("quickclip_v2_smoke"));
        match run_smoke_test(&dir) {
            Ok((mp4, png, enc, hw)) => {
                println!(
                    "SMOKE_OK|encoder={}|hw={}|mp4={}|png={}",
                    enc,
                    hw,
                    mp4.display(),
                    png.display()
                );
                return;
            }
            Err(err) => {
                eprintln!("SMOKE_ERR: {err}");
                std::process::exit(1);
            }
        }
    }

    let activate_flag = Arc::new(AtomicBool::new(false));
    let wake_slot: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> = Arc::new(Mutex::new(None));
    let wake_slot_cb = Arc::clone(&wake_slot);
    let wake_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if let Ok(guard) = wake_slot_cb.lock() {
            if let Some(ref f) = *guard {
                f();
            }
        }
    });

    let _single_guard = match SingleInstanceGuard::acquire(Arc::clone(&activate_flag), wake_cb) {
        Ok(Some(g)) => g,
        Ok(None) => {
            // Signaled existing running QuickClip instance; exit immediately.
            return;
        }
        Err(e) => {
            eprintln!("Single-instance uyarısı: {e}");
            return;
        }
    };

    if let Err(err) = ui::app::run_gui(activate_flag, wake_slot) {
        eprintln!("QuickClip hata: {err}");
        std::process::exit(1);
    }
}
