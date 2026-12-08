use crate::capture::d3d_capture::{
    capture_screenshot_png, DesktopDuplicator, GpuPipeline, SyntheticGpuPattern,
};
use crate::capture::mf_audio_encoder::MfAacEncoder;
use crate::capture::mf_video_encoder::MfH264Encoder;
use crate::capture::mp4_muxer::{write_snapshot_mp4, NativeMp4Writer};
use crate::capture::ring_buffer::{EncodedAudioPacket, EncodedVideoPacket, ReplayRingBuffer, ReplayStats};
use crate::capture::wasapi_audio::{
    probe_wasapi_loopback_available, AudioChunk, WasapiLoopbackRunner,
};
use crate::config::{CaptureRegion, MonitorInfo, UserSettings};
use chrono::Local;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineMode {
    Idle,
    ReplayActive,
    Recording,
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    Status(String),
    Error(String),
    EncoderActive { name: String, is_hardware: bool, has_audio: bool },
    ReplaySaved { path: PathBuf, duration_sec: f64, size_bytes: u64 },
    RecordingSaved { path: PathBuf, duration_sec: f64, size_bytes: u64 },
    ScreenshotSaved { path: PathBuf, width: u32, height: u32 },
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct EngineSnapshotStatus {
    pub mode: EngineMode,
    pub encoder_name: String,
    pub is_hardware: bool,
    pub has_audio: bool,
    pub replay_stats: ReplayStats,
    pub recording_elapsed_sec: f64,
}

pub struct CaptureEngine {
    shared: Arc<Mutex<SharedState>>,
    stop_flag: Option<Arc<AtomicBool>>,
    worker: Option<JoinHandle<()>>,
    resume_replay_after_rec: bool,
    event_tx: mpsc::Sender<EngineEvent>,
    use_synthetic: bool,
    capture_cursor: Arc<AtomicBool>,
}

struct SharedState {
    mode: EngineMode,
    encoder_name: String,
    is_hardware: bool,
    has_audio: bool,
    recording_started: Option<Instant>,
    ring: ReplayRingBuffer,
}

impl CaptureEngine {
    pub fn new(settings: &UserSettings, event_tx: mpsc::Sender<EngineEvent>) -> Self {
        Self::new_inner(settings, event_tx, false)
    }

    pub fn new_synthetic(settings: &UserSettings, event_tx: mpsc::Sender<EngineEvent>) -> Self {
        Self::new_inner(settings, event_tx, true)
    }

    fn new_inner(
        settings: &UserSettings,
        event_tx: mpsc::Sender<EngineEvent>,
        use_synthetic: bool,
    ) -> Self {
        Self {
            shared: Arc::new(Mutex::new(SharedState {
                mode: EngineMode::Idle,
                encoder_name: String::new(),
                is_hardware: false,
                has_audio: false,
                recording_started: None,
                ring: ReplayRingBuffer::new(settings.replay_duration_sec),
            })),
            stop_flag: None,
            worker: None,
            resume_replay_after_rec: false,
            event_tx,
            use_synthetic,
            capture_cursor: Arc::new(AtomicBool::new(settings.capture_cursor)),
        }
    }

    pub fn snapshot_status(&self) -> EngineSnapshotStatus {
        let st = self.shared.lock().unwrap();
        let rec_elapsed = match (st.mode, st.recording_started) {
            (EngineMode::Recording, Some(t0)) => t0.elapsed().as_secs_f64(),
            _ => 0.0,
        };
        EngineSnapshotStatus {
            mode: st.mode,
            encoder_name: st.encoder_name.clone(),
            is_hardware: st.is_hardware,
            has_audio: st.has_audio,
            replay_stats: st.ring.stats(),
            recording_elapsed_sec: rec_elapsed,
        }
    }

    pub fn set_replay_duration_sec(&self, sec: u32) {
        if let Ok(mut st) = self.shared.lock() {
            st.ring.set_duration_sec(sec);
        }
    }

    pub fn set_capture_cursor(&self, enabled: bool) {
        self.capture_cursor.store(enabled, Ordering::Relaxed);
    }

    pub fn start_replay(&mut self, settings: &UserSettings, monitor: MonitorInfo) {
        self.stop_active_worker();

        {
            let mut st = self.shared.lock().unwrap();
            st.ring = ReplayRingBuffer::new(settings.replay_duration_sec);
            st.mode = EngineMode::ReplayActive;
            st.recording_started = None;
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let shared = Arc::clone(&self.shared);
        let ev_tx = self.event_tx.clone();
        let cfg = settings.clone();
        let synthetic = self.use_synthetic;
        let capture_cursor = Arc::clone(&self.capture_cursor);

        match thread::Builder::new()
            .name("QuickClip-ReplayLoop".into())
            .spawn(move || {
                run_capture_worker(
                    WorkerTarget::ReplayBuffer,
                    monitor,
                    None,
                    cfg,
                    synthetic,
                    shared,
                    stop_clone,
                    capture_cursor,
                    ev_tx,
                );
            }) {
            Ok(join) => {
                self.stop_flag = Some(stop);
                self.worker = Some(join);
            }
            Err(e) => {
                if let Ok(mut st) = self.shared.lock() {
                    st.mode = EngineMode::Idle;
                }
                let _ = self
                    .event_tx
                    .send(EngineEvent::Error(format!("Anlık Tekrar başlatılamadı: {e}")));
            }
        }
    }

    pub fn stop_replay(&mut self) {
        self.stop_active_worker();
        if let Ok(mut st) = self.shared.lock() {
            st.ring.clear();
            st.mode = EngineMode::Idle;
            st.encoder_name.clear();
        }
    }

    pub fn save_replay(&self, settings: &UserSettings) {
        let snap_opt = {
            let st = self.shared.lock().unwrap();
            if st.mode != EngineMode::ReplayActive {
                None
            } else {
                st.ring.snapshot()
            }
        };

        let Some(snap) = snap_opt else {
            let _ = self.event_tx.send(EngineEvent::Status(
                "Anlık Tekrar arabelleğinde henüz kaydedilecek görüntü yok.".into(),
            ));
            return;
        };

        let out_dir = settings.output_path();
        let ev_tx = self.event_tx.clone();
        let _ = thread::Builder::new()
            .name("QuickClip-SaveReplay".into())
            .spawn(move || {
                let ts = Local::now().format("%Y-%m-%d_%H-%M-%S");
                let path = unique_file_path(&out_dir, &format!("QuickClip_Replay_{ts}"), "mp4");
                let dur = snap.duration_sec;
                match write_snapshot_mp4(&path, &snap) {
                    Ok(()) => {
                        let size_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        let _ = ev_tx.send(EngineEvent::ReplaySaved {
                            path,
                            duration_sec: dur,
                            size_bytes,
                        });
                    }
                    Err(e) => {
                        let _ = ev_tx.send(EngineEvent::Error(format!(
                            "Anlık tekrar MP4 kaydedilemedi: {e}"
                        )));
                    }
                }
            });
    }

    pub fn start_recording(
        &mut self,
        settings: &UserSettings,
        monitor: MonitorInfo,
        region: Option<CaptureRegion>,
    ) {
        let was_replay = self.snapshot_status().mode == EngineMode::ReplayActive;
        if was_replay {
            self.stop_replay();
        }
        self.stop_active_worker();
        self.resume_replay_after_rec = was_replay || settings.replay_enabled;

        let ts = Local::now().format("%Y-%m-%d_%H-%M-%S");
        let out_path = unique_file_path(&settings.output_path(), &format!("QuickClip_{ts}"), "mp4");

        {
            let mut st = self.shared.lock().unwrap();
            st.mode = EngineMode::Recording;
            st.recording_started = Some(Instant::now());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let shared = Arc::clone(&self.shared);
        let ev_tx = self.event_tx.clone();
        let cfg = settings.clone();
        let synthetic = self.use_synthetic;
        let capture_cursor = Arc::clone(&self.capture_cursor);

        match thread::Builder::new()
            .name("QuickClip-DirectRecord".into())
            .spawn(move || {
                run_capture_worker(
                    WorkerTarget::DirectFile(out_path),
                    monitor,
                    region,
                    cfg,
                    synthetic,
                    shared,
                    stop_clone,
                    capture_cursor,
                    ev_tx,
                );
            }) {
            Ok(join) => {
                self.stop_flag = Some(stop);
                self.worker = Some(join);
            }
            Err(e) => {
                if let Ok(mut st) = self.shared.lock() {
                    st.mode = EngineMode::Idle;
                    st.recording_started = None;
                }
                let _ = self
                    .event_tx
                    .send(EngineEvent::Error(format!("Kayıt başlatılamadı: {e}")));
            }
        }
    }

    pub fn stop_recording(&mut self, settings: &UserSettings, monitor: MonitorInfo) {
        self.stop_active_worker();
        if self.resume_replay_after_rec && settings.replay_enabled {
            self.resume_replay_after_rec = false;
            self.start_replay(settings, monitor);
        } else {
            self.resume_replay_after_rec = false;
        }
    }

    pub fn take_screenshot(
        &self,
        settings: &UserSettings,
        monitor: MonitorInfo,
        region: Option<CaptureRegion>,
    ) {
        let out_dir = settings.output_path();
        let ev_tx = self.event_tx.clone();
        let synth = self.use_synthetic;
        let _ = thread::Builder::new()
            .name("QuickClip-Screenshot".into())
            .spawn(move || {
                let ts = Local::now().format("%Y-%m-%d_%H-%M-%S");
                let path = unique_file_path(&out_dir, &format!("QuickClip_Shot_{ts}"), "png");
                match capture_screenshot_png(&monitor, region, &path, synth) {
                    Ok((w, h)) => {
                        let _ = ev_tx.send(EngineEvent::ScreenshotSaved {
                            path,
                            width: w,
                            height: h,
                        });
                    }
                    Err(e) => {
                        let _ = ev_tx.send(EngineEvent::Error(e));
                    }
                }
            });
    }

    pub fn shutdown(&mut self) {
        self.stop_active_worker();
        if let Ok(mut st) = self.shared.lock() {
            st.ring.clear();
            st.mode = EngineMode::Idle;
        }
    }

    fn stop_active_worker(&mut self) {
        if let Some(flag) = self.stop_flag.take() {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(join) = self.worker.take() {
            let _ = join.join();
        }
        if let Ok(mut st) = self.shared.lock() {
            st.recording_started = None;
            if st.mode == EngineMode::Recording {
                st.mode = EngineMode::Idle;
            }
        }
    }
}

impl Drop for CaptureEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum WorkerTarget {
    ReplayBuffer,
    DirectFile(PathBuf),
}

pub(crate) struct ComMfGuard {
    com_ok: bool,
    mf_ok: bool,
}

impl ComMfGuard {
    pub(crate) fn enter() -> Result<Self, String> {
        unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let mf_ok = MFStartup(MF_VERSION, MFSTARTUP_FULL).is_ok();
            if !mf_ok {
                if com_ok {
                    CoUninitialize();
                }
                return Err("Media Foundation (MFStartup) başlatılamadı.".into());
            }
            Ok(Self { com_ok, mf_ok })
        }
    }
}

impl Drop for ComMfGuard {
    fn drop(&mut self) {
        unsafe {
            if self.mf_ok {
                let _ = MFShutdown();
            }
            if self.com_ok {
                CoUninitialize();
            }
        }
    }
}

struct HighResTimerGuard(bool);

impl HighResTimerGuard {
    fn enter() -> Self {
        let ok = unsafe { timeBeginPeriod(1) == 0 };
        Self(ok)
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_capture_worker(
    target: WorkerTarget,
    monitor: MonitorInfo,
    region: Option<CaptureRegion>,
    settings: UserSettings,
    force_synthetic: bool,
    shared: Arc<Mutex<SharedState>>,
    stop_flag: Arc<AtomicBool>,
    capture_cursor: Arc<AtomicBool>,
    ev_tx: mpsc::Sender<EngineEvent>,
) {
    let _guard = match ComMfGuard::enter() {
        Ok(g) => g,
        Err(e) => {
            if let Ok(mut st) = shared.lock() {
                st.mode = EngineMode::Idle;
            }
            let _ = ev_tx.send(EngineEvent::Error(e));
            return;
        }
    };
    let _timer_guard = HighResTimerGuard::enter();

    let fps = settings.fps.max(15);
    let bitrate_bps = settings.bitrate_mbps * 1_000_000;

    let mut pipeline = match GpuPipeline::new(&monitor, region, fps) {
        Ok(p) => p,
        Err(e) => {
            if let Ok(mut st) = shared.lock() {
                st.mode = EngineMode::Idle;
            }
            let _ = ev_tx.send(EngineEvent::Error(e));
            return;
        }
    };

    let mut video_enc = match MfH264Encoder::new(&pipeline, fps, bitrate_bps) {
        Ok(enc) => enc,
        Err(e) => {
            if let Ok(mut st) = shared.lock() {
                st.mode = EngineMode::Idle;
            }
            let _ = ev_tx.send(EngineEvent::Error(e));
            return;
        }
    };

    // Audio setup (WASAPI Loopback -> AAC 192 kbps MFT)
    let anchor = Instant::now();
    let (audio_tx, audio_rx) = mpsc::sync_channel::<AudioChunk>(64);
    let mut audio_enc_opt: Option<MfAacEncoder> = None;
    let mut wasapi_runner: Option<WasapiLoopbackRunner> = None;

    if settings.capture_audio && probe_wasapi_loopback_available() {
        match MfAacEncoder::new(192_000) {
            Ok(aac) => match WasapiLoopbackRunner::start(anchor, audio_tx) {
                Ok(runner) => {
                    audio_enc_opt = Some(aac);
                    wasapi_runner = Some(runner);
                }
                Err(e) => log::warn!("WASAPI başlatılamadı (sessiz devam ediliyor): {e}"),
            },
            Err(e) => log::warn!("AAC kodlayıcı başlatılamadı (sessiz devam ediliyor): {e}"),
        }
    }

    let has_audio = audio_enc_opt.is_some();
    let audio_asc = audio_enc_opt
        .as_ref()
        .map(|a| a.audio_specific_config().to_vec());

    {
        let mut st = shared.lock().unwrap();
        st.encoder_name = video_enc.encoder_name.clone();
        st.is_hardware = video_enc.is_hardware;
        st.has_audio = has_audio;
        st.ring.configure_stream(
            pipeline.out_width,
            pipeline.out_height,
            fps,
            bitrate_bps,
            video_enc.sps_pps.clone(),
            audio_asc.clone(),
        );
    }

    let _ = ev_tx.send(EngineEvent::EncoderActive {
        name: video_enc.encoder_name.clone(),
        is_hardware: video_enc.is_hardware,
        has_audio,
    });

    // Screen source (Desktop Duplication primary, synthetic fallback only if requested or denied)
    let mut duplicator = if !force_synthetic {
        DesktopDuplicator::new(&pipeline.device, &monitor).ok()
    } else {
        None
    };
    let mut synthetic_pat = if force_synthetic
        || duplicator
            .as_ref()
            .is_none_or(|d| d.is_access_denied())
    {
        SyntheticGpuPattern::new(&pipeline.device, pipeline.src_width, pipeline.src_height).ok()
    } else {
        None
    };

    // For DirectFile mode, defer NativeMp4Writer creation until the first packet/SPS+PPS arrives
    let mut direct_path: Option<PathBuf> = match &target {
        WorkerTarget::DirectFile(p) => Some(p.clone()),
        WorkerTarget::ReplayBuffer => None,
    };
    let mut mp4_writer: Option<NativeMp4Writer> = None;
    let mut direct_start_pts: Option<i64> = None;
    let mut pending_direct_audio: Vec<EncodedAudioPacket> = Vec::new();

    let frame_dur_100ns = 10_000_000i64 / fps as i64;
    let mut slot_index: u64 = 0;
    let mut vp_frame_index: u32 = 0;
    let mut synth_bgra_gen: u64 = 0;
    let mut prev_pts_100ns: Option<i64> = None;

    while !stop_flag.load(Ordering::Relaxed) {
        let slot_target = anchor + Duration::from_secs_f64((slot_index as f64) / (fps as f64));
        let now = Instant::now();
        if now < slot_target {
            let wait = (slot_target - now).min(Duration::from_millis(4));
            thread::sleep(wait);
            // Process ready audio chunks while pacing video
            drain_audio_chunks(
                &audio_rx,
                &mut audio_enc_opt,
                &target,
                &shared,
                &mut mp4_writer,
                direct_start_pts,
                &mut pending_direct_audio,
            );
            continue;
        }

        let elapsed_slots = ((now - anchor).as_secs_f64() * (fps as f64)).floor() as u64;
        if elapsed_slots > slot_index {
            slot_index = elapsed_slots;
        }
        let mut pts_100ns = ((slot_index as i128 * 10_000_000i128) / (fps as i128)) as i64;
        if let Some(prev) = prev_pts_100ns {
            if pts_100ns <= prev {
                pts_100ns = prev + frame_dur_100ns;
            }
        }
        prev_pts_100ns = Some(pts_100ns);

        // Acquire latest frame into VRAM BGRA texture
        let mut frame_ok = false;
        if let Some(ref mut dupl) = duplicator {
            match dupl.acquire_into(&pipeline.context, &pipeline.bgra_tex, 4) {
                Ok(true) => frame_ok = true,
                Ok(false) => {}
                Err(_) if force_synthetic => {
                    duplicator = None;
                    if synthetic_pat.is_none() {
                        synthetic_pat = SyntheticGpuPattern::new(
                            &pipeline.device,
                            pipeline.src_width,
                            pipeline.src_height,
                        )
                        .ok();
                    }
                }
                Err(_) => {}
            }
        }
        if !frame_ok {
            if let Some(ref mut pat) = synthetic_pat {
                let _ = pat.draw_into(&pipeline.context, &pipeline.bgra_tex, vp_frame_index);
                synth_bgra_gen = synth_bgra_gen.wrapping_add(1);
            }
        }

        let cursor_opt = if capture_cursor.load(Ordering::Relaxed) {
            duplicator.as_ref().map(|d| d.cursor_state())
        } else {
            None
        };
        let bgra_gen = if frame_ok {
            duplicator
                .as_ref()
                .map(|d| d.present_gen())
                .unwrap_or(synth_bgra_gen)
        } else {
            synth_bgra_gen
        };
        let nv12_tex = match pipeline.convert_bgra_to_nv12(vp_frame_index, bgra_gen, cursor_opt) {
            Ok(t) => t,
            Err(e) => {
                let _ = ev_tx.send(EngineEvent::Error(e));
                break;
            }
        };

        match video_enc.encode_nv12_texture(&mut pipeline, &nv12_tex, pts_100ns, frame_dur_100ns) {
            Ok(pkts) => {
                for pkt in pkts {
                    handle_video_packet(
                        pkt,
                        &target,
                        &shared,
                        &video_enc.sps_pps,
                        pipeline.out_width,
                        pipeline.out_height,
                        fps,
                        bitrate_bps,
                        audio_asc.as_deref(),
                        direct_path.as_deref(),
                        &mut mp4_writer,
                        &mut direct_start_pts,
                        &mut pending_direct_audio,
                    );
                }
            }
            Err(e) => {
                let _ = ev_tx.send(EngineEvent::Error(e));
                break;
            }
        }

        drain_audio_chunks(
            &audio_rx,
            &mut audio_enc_opt,
            &target,
            &shared,
            &mut mp4_writer,
            direct_start_pts,
            &mut pending_direct_audio,
        );

        slot_index = slot_index.saturating_add(1);
        vp_frame_index = vp_frame_index.wrapping_add(1);
    }

    // Clean shutdown of audio first
    if let Some(runner) = wasapi_runner.take() {
        runner.stop();
    }
    drain_audio_chunks(
        &audio_rx,
        &mut audio_enc_opt,
        &target,
        &shared,
        &mut mp4_writer,
        direct_start_pts,
        &mut pending_direct_audio,
    );
    if let Some(ref mut aac) = audio_enc_opt {
        for apkt in aac.drain() {
            handle_audio_packet(
                apkt,
                &target,
                &shared,
                &mut mp4_writer,
                direct_start_pts,
                &mut pending_direct_audio,
            );
        }
    }

    // Drain remaining frames from H.264 encoder
    for vpkt in video_enc.drain() {
        handle_video_packet(
            vpkt,
            &target,
            &shared,
            &video_enc.sps_pps,
            pipeline.out_width,
            pipeline.out_height,
            fps,
            bitrate_bps,
            audio_asc.as_deref(),
            direct_path.as_deref(),
            &mut mp4_writer,
            &mut direct_start_pts,
            &mut pending_direct_audio,
        );
    }

    if let (Some(writer), Some(path)) = (mp4_writer.take(), direct_path.take()) {
        let total_dur = anchor.elapsed().as_secs_f64().max(0.0);
        match writer.finalize() {
            Ok(()) => {
                let size_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let _ = ev_tx.send(EngineEvent::RecordingSaved {
                    path,
                    duration_sec: total_dur,
                    size_bytes,
                });
            }
            Err(e) => {
                let _ = ev_tx.send(EngineEvent::Error(e));
            }
        }
    }

    if let Ok(mut st) = shared.lock() {
        st.mode = EngineMode::Idle;
        st.recording_started = None;
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_video_packet(
    mut pkt: EncodedVideoPacket,
    target: &WorkerTarget,
    shared: &Arc<Mutex<SharedState>>,
    sps_pps: &[u8],
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    audio_asc: Option<&[u8]>,
    direct_path: Option<&Path>,
    mp4_writer: &mut Option<NativeMp4Writer>,
    direct_start_pts: &mut Option<i64>,
    pending_direct_audio: &mut Vec<EncodedAudioPacket>,
) {
    match target {
        WorkerTarget::ReplayBuffer => {
            if let Ok(mut st) = shared.lock() {
                if !sps_pps.is_empty() {
                    st.ring.update_sps_pps(sps_pps.to_vec());
                }
                st.ring.push_video(pkt);
            }
        }
        WorkerTarget::DirectFile(_) => {
            if direct_start_pts.is_none() {
                if !pkt.is_keyframe {
                    return;
                }
                *direct_start_pts = Some(pkt.pts_100ns);
                if mp4_writer.is_none() {
                    if let Some(path) = direct_path {
                        match NativeMp4Writer::create(
                            path,
                            width,
                            height,
                            fps,
                            bitrate_bps,
                            sps_pps,
                            audio_asc,
                        ) {
                            Ok(w) => {
                                *mp4_writer = Some(w);
                                if let Some(ref writer) = mp4_writer {
                                    let base = direct_start_pts.unwrap_or(0);
                                    for mut a in pending_direct_audio.drain(..) {
                                        if a.pts_100ns >= base {
                                            a.pts_100ns -= base;
                                            let _ = writer.write_audio_packet(&a);
                                        }
                                    }
                                }
                            }
                            Err(e) => log::error!("Direct MP4 açılamadı: {e}"),
                        }
                    }
                }
            }
            if let (Some(base), Some(ref writer)) = (*direct_start_pts, mp4_writer.as_ref()) {
                pkt.pts_100ns = (pkt.pts_100ns - base).max(0);
                let _ = writer.write_video_packet(&pkt);
            }
        }
    }
}

fn drain_audio_chunks(
    audio_rx: &mpsc::Receiver<AudioChunk>,
    audio_enc_opt: &mut Option<MfAacEncoder>,
    target: &WorkerTarget,
    shared: &Arc<Mutex<SharedState>>,
    mp4_writer: &mut Option<NativeMp4Writer>,
    direct_start_pts: Option<i64>,
    pending_direct_audio: &mut Vec<EncodedAudioPacket>,
) {
    let Some(ref mut aac) = audio_enc_opt else {
        while audio_rx.try_recv().is_ok() {}
        return;
    };
    while let Ok(chunk) = audio_rx.try_recv() {
        if let Ok(pkts) = aac.encode_pcm(&chunk.pcm_i16_stereo, chunk.pts_100ns, chunk.duration_100ns)
        {
            for apkt in pkts {
                handle_audio_packet(
                    apkt,
                    target,
                    shared,
                    mp4_writer,
                    direct_start_pts,
                    pending_direct_audio,
                );
            }
        }
    }
}

fn handle_audio_packet(
    mut pkt: EncodedAudioPacket,
    target: &WorkerTarget,
    shared: &Arc<Mutex<SharedState>>,
    mp4_writer: &mut Option<NativeMp4Writer>,
    direct_start_pts: Option<i64>,
    pending_direct_audio: &mut Vec<EncodedAudioPacket>,
) {
    match target {
        WorkerTarget::ReplayBuffer => {
            if let Ok(mut st) = shared.lock() {
                st.ring.push_audio(pkt);
            }
        }
        WorkerTarget::DirectFile(_) => match (direct_start_pts, mp4_writer.as_ref()) {
            (Some(base), Some(writer)) => {
                if pkt.pts_100ns >= base {
                    pkt.pts_100ns -= base;
                    let _ = writer.write_audio_packet(&pkt);
                }
            }
            _ => {
                if pending_direct_audio.len() < 128 {
                    pending_direct_audio.push(pkt);
                }
            }
        },
    }
}

fn unique_file_path(dir: &std::path::Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    for idx in 1..1000 {
        let cand = dir.join(format!("{stem}_{idx:02}.{ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    first
}

/// Probe what H.264 encoder + WASAPI loopback capabilities are available on this PC.
pub fn probe_capabilities(monitor: &MonitorInfo) -> Result<(String, bool, bool), String> {
    let _guard = ComMfGuard::enter()?;
    let pipeline = GpuPipeline::new(monitor, None, 60)?;
    let enc = MfH264Encoder::new(&pipeline, 60, 12_000_000)?;
    let has_audio = probe_wasapi_loopback_available();
    Ok((enc.encoder_name, enc.is_hardware, has_audio))
}

/// End-to-end GPU Zero-Copy replay buffer + WASAPI audio -> MP4 + PNG self-test.
pub fn run_smoke_test(out_dir: &std::path::Path) -> Result<(PathBuf, PathBuf, String, bool), String> {
    use crate::system::monitors::enumerate_monitors;

    let mons = enumerate_monitors();
    let monitor = mons.into_iter().next().ok_or("Ekran bulunamadı.")?;
    let mut cfg = UserSettings::default();
    cfg.output_dir = out_dir.to_string_lossy().into_owned();
    cfg.replay_enabled = true;
    cfg.replay_duration_sec = 10;
    cfg.fps = 30;
    cfg.bitrate_mbps = 8;

    let (ev_tx, ev_rx) = mpsc::channel();
    let mut eng = CaptureEngine::new_synthetic(&cfg, ev_tx);
    eng.start_replay(&cfg, monitor.clone());

    let mut enc_name = String::new();
    let mut is_hw = false;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                EngineEvent::EncoderActive { name, is_hardware, .. } => {
                    enc_name = name;
                    is_hw = is_hardware;
                }
                EngineEvent::Error(e) => return Err(format!("Smoke encoder hatası: {e}")),
                _ => {}
            }
        }
        let st = eng.snapshot_status();
        if st.replay_stats.span_sec >= 1.2 {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    eng.save_replay(&cfg);
    let mut mp4_path: Option<PathBuf> = None;
    let deadline_save = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline_save {
        if let Ok(ev) = ev_rx.recv_timeout(Duration::from_millis(100)) {
            match ev {
                EngineEvent::ReplaySaved { path, .. } => {
                    mp4_path = Some(path);
                    break;
                }
                EngineEvent::Error(e) => return Err(format!("Replay save hatası: {e}")),
                _ => {}
            }
        }
    }

    // Verify Replay loop continues uninterrupted after saving snapshot, and clearing stops & frees RAM
    assert_eq!(eng.snapshot_status().mode, EngineMode::ReplayActive);

    eng.take_screenshot(&cfg, monitor, None);
    let mut png_path: Option<PathBuf> = None;
    let deadline_shot = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline_shot {
        if let Ok(ev) = ev_rx.recv_timeout(Duration::from_millis(100)) {
            match ev {
                EngineEvent::ScreenshotSaved { path, .. } => {
                    png_path = Some(path);
                    break;
                }
                EngineEvent::Error(e) => return Err(format!("Screenshot hatası: {e}")),
                _ => {}
            }
        }
    }

    eng.stop_replay();
    let cleared = eng.snapshot_status();
    assert_eq!(cleared.mode, EngineMode::Idle);
    assert_eq!(cleared.replay_stats.total_bytes, 0);
    eng.shutdown();

    let mp4 = mp4_path.ok_or("Smoke test MP4 kaydedilemedi.")?;
    let png = png_path.ok_or("Smoke test PNG kaydedilemedi.")?;
    Ok((mp4, png, enc_name, is_hw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_encoder_replay_and_region_direct_recording_work_end_to_end() {
        let dir = std::env::temp_dir().join(format!("qc_e2e_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let (mp4, png, enc_name, is_hw) = run_smoke_test(&dir).expect("Smoke test failed");
        println!("GPU E2E Encoder: {enc_name} (hw={is_hw})");
        assert!(mp4.is_file());
        assert!(std::fs::metadata(&mp4).unwrap().len() > 2048);
        assert!(png.is_file());
        assert!(std::fs::metadata(&png).unwrap().len() > 512);

        if let Ok(out) = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,width,height",
                "-show_entries",
                "format=duration",
                "-of",
                "json",
                &mp4.to_string_lossy(),
            ])
            .output()
        {
            assert!(out.status.success(), "ffprobe failed on replay mp4");
            let s = String::from_utf8_lossy(&out.stdout);
            println!("ffprobe replay MP4: {s}");
            assert!(s.contains("\"codec_name\": \"h264\""));
            assert!(s.contains("\"codec_name\": \"aac\""));
        }

        // Decode every frame of the Replay MP4 to verify ZERO H.264/AAC bitstream errors!
        if let Ok(dec) = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i", &mp4.to_string_lossy(), "-f", "null", "-"])
            .output()
        {
            let err_txt = String::from_utf8_lossy(&dec.stderr);
            assert!(
                dec.status.success() && err_txt.trim().is_empty(),
                "Replay MP4 decode failed with errors: {err_txt}"
            );
        }

        // Also test DirectFile cropped region recording (synthetic pattern -> GPU VP crop -> H.264 + AAC -> MP4)
        let mons = crate::system::monitors::enumerate_monitors();
        let mon = mons.into_iter().next().unwrap();
        let mut cfg = UserSettings::default();
        cfg.output_dir = dir.to_string_lossy().into_owned();
        cfg.fps = 30;
        cfg.bitrate_mbps = 8;
        let region = CaptureRegion {
            left: 16,
            top: 16,
            width: 320,
            height: 180,
            monitor_index: mon.index,
        };

        let (tx, rx) = mpsc::channel();
        let mut eng = CaptureEngine::new_synthetic(&cfg, tx);
        eng.start_recording(&cfg, mon.clone(), Some(region));
        thread::sleep(Duration::from_millis(1200));
        eng.stop_recording(&cfg, mon);

        let mut rec_mp4: Option<PathBuf> = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(100)) {
                match ev {
                    EngineEvent::RecordingSaved { path, .. } => {
                        rec_mp4 = Some(path);
                        break;
                    }
                    EngineEvent::Error(e) => panic!("Direct recording error: {e}"),
                    _ => {}
                }
            }
        }
        let rec_mp4 = rec_mp4.expect("Direct region MP4 not saved");
        assert!(std::fs::metadata(&rec_mp4).unwrap().len() > 1024);

        // Verify with system ffprobe if present so we prove real container compliance!
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,width,height",
                "-show_entries",
                "format=duration",
                "-of",
                "json",
                &rec_mp4.to_string_lossy(),
            ])
            .output();
        if let Ok(out) = probe {
            assert!(out.status.success(), "ffprobe failed: {:?}", String::from_utf8_lossy(&out.stderr));
            let s = String::from_utf8_lossy(&out.stdout);
            println!("ffprobe region MP4: {s}");
            assert!(s.contains("\"codec_name\": \"h264\""));
            assert!(s.contains("\"width\": 320"));
            assert!(s.contains("\"height\": 180"));
        }

        if let Ok(dec) = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i", &rec_mp4.to_string_lossy(), "-f", "null", "-"])
            .output()
        {
            let err = String::from_utf8_lossy(&dec.stderr);
            assert!(dec.status.success(), "ffmpeg decode check failed: {err}");
            assert!(err.trim().is_empty(), "ffmpeg reported decode errors on region MP4: {err}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn strip_sps_pps_nals(data: &[u8]) -> Vec<u8> {
        let mut nals = Vec::new();
        let mut i = 0usize;
        let mut cur_start: Option<usize> = None;
        while i + 2 < data.len() {
            let sc_len = if i + 3 < data.len()
                && data[i] == 0
                && data[i + 1] == 0
                && data[i + 2] == 0
                && data[i + 3] == 1
            {
                4
            } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                3
            } else {
                i += 1;
                continue;
            };
            if let Some(prev) = cur_start {
                nals.push((prev, i));
            }
            cur_start = Some(i);
            i += sc_len;
        }
        if let Some(prev) = cur_start {
            nals.push((prev, data.len()));
        }

        let mut stripped = Vec::with_capacity(data.len());
        for (s, e) in nals {
            let hdr_off = if s + 3 < e && data[s + 2] == 0 && data[s + 3] == 1 {
                s + 4
            } else {
                s + 3
            };
            if hdr_off < e {
                let nal_type = data[hdr_off] & 0x1F;
                if nal_type != 7 && nal_type != 8 {
                    stripped.extend_from_slice(&data[s..e]);
                }
            }
        }
        stripped
    }

    #[test]
    fn replay_30s_60fps_interleaved_mp4_and_video_only_decode_cleanly() {
        use crate::capture::ring_buffer::ReplaySnapshot;

        let dir = std::env::temp_dir().join(format!("qc_30s_replay_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let _guard = ComMfGuard::enter().expect("COM/MF init");
        let mon = crate::system::monitors::enumerate_monitors()
            .into_iter()
            .next()
            .expect("En az bir monitör bulunmalı");

        let fps = 60u32;
        let bitrate_bps = 12_000_000u32;
        let frame_dur_100ns = 10_000_000i64 / fps as i64;

        let mut pipeline = GpuPipeline::new(&mon, None, fps).expect("GpuPipeline");
        let mut video_enc = MfH264Encoder::new(&pipeline, fps, bitrate_bps).expect("MfH264Encoder");
        let mut audio_enc = MfAacEncoder::new(192_000).expect("MfAacEncoder");
        let mut pat = SyntheticGpuPattern::new(&pipeline.device, pipeline.src_width, pipeline.src_height)
            .expect("SyntheticGpuPattern");

        let mut raw_video: Vec<EncodedVideoPacket> = Vec::new();
        for idx in 0..130u32 {
            pat.draw_into(&pipeline.context, &pipeline.bgra_tex, idx).unwrap();
            let nv12 = pipeline.convert_bgra_to_nv12(idx, idx as u64, None).unwrap();
            let pts = (idx as i64) * frame_dur_100ns;
            let pkts = video_enc
                .encode_nv12_texture(&mut pipeline, &nv12, pts, frame_dur_100ns)
                .unwrap();
            raw_video.extend(pkts);
        }
        raw_video.extend(video_enc.drain());

        let mut raw_audio: Vec<EncodedAudioPacket> = Vec::new();
        let pcm_silence = vec![0u8; 3840];
        for ci in 0..110i64 {
            let pts = ci * 200_000;
            let apkts = audio_enc.encode_pcm(&pcm_silence, pts, 200_000).unwrap();
            raw_audio.extend(apkts);
        }
        raw_audio.extend(audio_enc.drain());
        assert!(!raw_audio.is_empty(), "AAC ses paketleri üretilemedi");
        assert!(!video_enc.sps_pps.is_empty(), "SPS/PPS çıkarılamadı");

        let kf_indices: Vec<usize> = raw_video
            .iter()
            .enumerate()
            .filter_map(|(i, p)| if p.is_keyframe { Some(i) } else { None })
            .collect();
        assert!(
            kf_indices.len() >= 2,
            "130 kare içinde en az 2 keyframe bekleniyordu, bulunan: {}",
            kf_indices.len()
        );

        let gop_start = kf_indices[1];
        let gop_end = kf_indices.get(2).copied().unwrap_or(raw_video.len());
        let gop = &raw_video[gop_start..gop_end];
        assert!(!gop.is_empty() && gop[0].is_keyframe);

        let mut video_30s: Vec<EncodedVideoPacket> = Vec::with_capacity(1800);
        for i in 0..1800usize {
            let src = &gop[i % gop.len()];
            video_30s.push(EncodedVideoPacket {
                data: src.data.clone(),
                pts_100ns: (i as i64) * frame_dur_100ns,
                duration_100ns: frame_dur_100ns,
                is_keyframe: src.is_keyframe,
            });
        }
        let stripped = strip_sps_pps_nals(&video_30s[0].data);
        assert!(!stripped.is_empty(), "İlk IDR karede slice NAL bulunamadı");
        video_30s[0].data = stripped;

        let mut audio_30s: Vec<EncodedAudioPacket> = Vec::new();
        let mut a_pts: i64 = 0;
        let mut ai = 0usize;
        while a_pts < 300_000_000 {
            let src = &raw_audio[ai % raw_audio.len()];
            let dur = src.duration_100ns.max(213_333);
            audio_30s.push(EncodedAudioPacket {
                data: src.data.clone(),
                pts_100ns: a_pts,
                duration_100ns: dur,
            });
            a_pts += dur;
            ai += 1;
        }

        let snap_30s = ReplaySnapshot {
            width: pipeline.out_width,
            height: pipeline.out_height,
            fps,
            bitrate_bps,
            sps_pps: video_enc.sps_pps.clone(),
            audio_asc: Some(audio_enc.audio_specific_config().to_vec()),
            video_packets: video_30s,
            audio_packets: audio_30s,
            duration_sec: 30.0,
        };

        let mp4_30s = dir.join("replay_30s_60fps.mp4");
        write_snapshot_mp4(&mp4_30s, &snap_30s).expect("30s 60fps replay MP4 yazılamadı");
        let len_30s = std::fs::metadata(&mp4_30s).unwrap().len();
        assert!(len_30s > 100_000, "30s MP4 beklenenden küçük: {len_30s} bayt");

        for entry in std::fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.contains("._tmp_"), "Temizlenmemiş geçici dosya kaldı: {name}");
        }

        if let Ok(out) = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,width,height",
                "-show_entries",
                "format=duration",
                "-of",
                "json",
                &mp4_30s.to_string_lossy(),
            ])
            .output()
        {
            assert!(out.status.success(), "ffprobe 30s MP4 başarısız");
            let s = String::from_utf8_lossy(&out.stdout);
            println!("ffprobe 30s 60fps MP4 ({len_30s} bytes): {s}");
            assert!(s.contains("\"codec_name\": \"h264\""));
            assert!(s.contains("\"codec_name\": \"aac\""));
            let dur_val: f64 = s
                .lines()
                .find_map(|l| {
                    let t = l.trim();
                    t.strip_prefix("\"duration\": \"")
                        .and_then(|rest| rest.trim_end_matches('"').parse::<f64>().ok())
                })
                .expect("ffprobe duration alanı okunamadı");
            assert!(dur_val >= 28.0, "30s MP4 süresi kısa: {dur_val}");
        }

        if let Ok(dec) = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i", &mp4_30s.to_string_lossy(), "-f", "null", "-"])
            .output()
        {
            let err = String::from_utf8_lossy(&dec.stderr);
            assert!(dec.status.success(), "ffmpeg 30s MP4 decode başarısız: {err}");
            assert!(err.trim().is_empty(), "ffmpeg 30s MP4 decode hatası: {err}");
        }

        let snap_video_only = ReplaySnapshot {
            width: snap_30s.width,
            height: snap_30s.height,
            fps: snap_30s.fps,
            bitrate_bps: snap_30s.bitrate_bps,
            sps_pps: snap_30s.sps_pps.clone(),
            audio_asc: snap_30s.audio_asc.clone(),
            video_packets: snap_30s.video_packets[..120].to_vec(),
            audio_packets: Vec::new(),
            duration_sec: 2.0,
        };
        let mp4_vo = dir.join("replay_video_only.mp4");
        write_snapshot_mp4(&mp4_vo, &snap_video_only).expect("Video-only replay MP4 yazılamadı");
        assert!(std::fs::metadata(&mp4_vo).unwrap().len() > 10_000);

        if let Ok(dec) = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i", &mp4_vo.to_string_lossy(), "-f", "null", "-"])
            .output()
        {
            let err = String::from_utf8_lossy(&dec.stderr);
            assert!(dec.status.success(), "ffmpeg video-only decode başarısız: {err}");
            assert!(err.trim().is_empty(), "ffmpeg video-only decode hatası: {err}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slow_capture_on_60fps_encoder_preserves_realtime_1x_duration() {
        let dir = std::env::temp_dir().join(format!("qc_1x_pts_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let _guard = ComMfGuard::enter().expect("COM/MF init");
        let mon = crate::system::monitors::enumerate_monitors()
            .into_iter()
            .next()
            .expect("En az bir monitör bulunmalı");

        let fps = 60u32;
        let bitrate_bps = 20_000_000u32;
        let frame_dur_100ns = 10_000_000i64 / fps as i64;

        let mut pipeline = GpuPipeline::new(&mon, None, fps).expect("GpuPipeline");
        let mut video_enc = MfH264Encoder::new(&pipeline, fps, bitrate_bps).expect("MfH264Encoder");
        let mut pat =
            SyntheticGpuPattern::new(&pipeline.device, pipeline.src_width, pipeline.src_height)
                .expect("SyntheticGpuPattern");

        let mut pkts: Vec<EncodedVideoPacket> = Vec::new();
        for i in 0..30u64 {
            let slot = i * 2; // 30 real FPS simulated over 1.0s on 60 FPS encoder
            let pts_100ns = ((slot as i128 * 10_000_000i128) / (fps as i128)) as i64;
            pat.draw_into(&pipeline.context, &pipeline.bgra_tex, i as u32)
                .unwrap();
            let nv12 = pipeline
                .convert_bgra_to_nv12(i as u32, i + 1, None)
                .unwrap();
            let produced = video_enc
                .encode_nv12_texture(&mut pipeline, &nv12, pts_100ns, frame_dur_100ns)
                .unwrap();
            pkts.extend(produced);
        }
        pkts.extend(video_enc.drain());
        assert!(!pkts.is_empty(), "Kodlayıcı paket üretmedi");

        let mp4_path = dir.join("realtime_1x.mp4");
        let writer = NativeMp4Writer::create(
            &mp4_path,
            pipeline.out_width,
            pipeline.out_height,
            fps,
            bitrate_bps,
            &video_enc.sps_pps,
            None,
        )
        .expect("NativeMp4Writer");
        for p in &pkts {
            writer.write_video_packet(p).unwrap();
        }
        writer.finalize().unwrap();

        if let Ok(out) = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=nw=1:nk=1",
                &mp4_path.to_string_lossy(),
            ])
            .output()
        {
            assert!(out.status.success(), "ffprobe failed");
            let s = String::from_utf8_lossy(&out.stdout);
            let dur: f64 = s.trim().parse().expect("duration float");
            println!("Slow-capture 60fps MP4 duration={dur:.4}s (expected ~1.0s, NOT 0.5s)");
            assert!(
                (0.90..=1.20).contains(&dur),
                "Beklenen gerçek zamanlı ~1.0s süre yerine {dur:.4}s yazıldı (hızlanma hatası!)"
            );
        }

        if let Ok(dec) = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i", &mp4_path.to_string_lossy(), "-f", "null", "-"])
            .output()
        {
            let err = String::from_utf8_lossy(&dec.stderr);
            assert!(dec.status.success(), "ffmpeg decode başarısız: {err}");
            assert!(err.trim().is_empty(), "ffmpeg decode hatası: {err}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
