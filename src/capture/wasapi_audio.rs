use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

pub const TARGET_AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const TARGET_AUDIO_CHANNELS: u16 = 2;
pub const CHUNK_MS: usize = 20;
pub const CHUNK_SAMPLES_PER_CH: usize = (TARGET_AUDIO_SAMPLE_RATE as usize * CHUNK_MS) / 1000; // 960
pub const CHUNK_BYTES: usize = CHUNK_SAMPLES_PER_CH * TARGET_AUDIO_CHANNELS as usize * 2; // 3840 bytes

#[derive(Debug, Clone)]
pub struct AudioChunk {
    pub pcm_i16_stereo: Vec<u8>,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceFormat {
    Float32,
    Pcm16,
    Pcm32,
}

pub struct WasapiLoopbackRunner {
    stop_flag: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl WasapiLoopbackRunner {
    /// Start wall-clock paced 48kHz stereo i16 WASAPI loopback capture tied to `anchor`.
    pub fn start(
        anchor: Instant,
        tx: mpsc::SyncSender<AudioChunk>,
    ) -> Result<Self, String> {
        // Verify on a quick probe whether a default render endpoint is reachable
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();

        let join = thread::Builder::new()
            .name("QuickClip-WASAPI".into())
            .spawn(move || wasapi_loop(anchor, stop_clone, tx, init_tx))
            .map_err(|e| format!("WASAPI ses iş parçacığı başlatılamadı: {e}"))?;

        match init_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                stop_flag,
                join: Some(join),
            }),
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::SeqCst);
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::SeqCst);
                let _ = join.join();
                Err("WASAPI loopback başlatma zaman aşımına uğradı.".into())
            }
        }
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for WasapiLoopbackRunner {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

pub fn probe_wasapi_loopback_available() -> bool {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let did_init = hr.is_ok();
        let ok = (|| -> Result<(), String> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("{e}"))?;
            let _device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| format!("{e}"))?;
            Ok(())
        })()
        .is_ok();
        if did_init {
            CoUninitialize();
        }
        ok
    }
}

unsafe fn parse_mix_format(pwfx: *const WAVEFORMATEX) -> Result<(u32, u16, SourceFormat), String> {
    if pwfx.is_null() {
        return Err("Boş WAVEFORMATEX işaretçisi.".into());
    }
    let wf = &*pwfx;
    let rate = wf.nSamplesPerSec.max(8000);
    let ch = wf.nChannels.max(1);
    let tag = wf.wFormatTag as u32;
    let bits = wf.wBitsPerSample;

    let fmt = if tag == WAVE_FORMAT_IEEE_FLOAT {
        SourceFormat::Float32
    } else if tag == WAVE_FORMAT_PCM {
        match bits {
            16 => SourceFormat::Pcm16,
            32 => SourceFormat::Pcm32,
            _ => return Err(format!("Desteklenmeyen PCM bit derinliği: {bits}")),
        }
    } else if tag == WAVE_FORMAT_EXTENSIBLE {
        let ext = &*(pwfx as *const WAVEFORMATEXTENSIBLE);
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            SourceFormat::Float32
        } else {
            match bits {
                16 => SourceFormat::Pcm16,
                32 => SourceFormat::Pcm32,
                _ => SourceFormat::Float32,
            }
        }
    } else {
        return Err(format!("Desteklenmeyen ses formatı etiketi: {tag}"));
    };

    Ok((rate, ch, fmt))
}

fn convert_to_48k_stereo_i16(
    raw: &[u8],
    src_rate: u32,
    src_channels: u16,
    fmt: SourceFormat,
    silent: bool,
    frames: u32,
    out_bytes: &mut VecDeque<u8>,
) {
    let ch = src_channels as usize;
    let frame_count = frames as usize;
    if frame_count == 0 {
        return;
    }

    if silent {
        let target_frames = if src_rate == TARGET_AUDIO_SAMPLE_RATE {
            frame_count
        } else {
            ((frame_count as u64 * TARGET_AUDIO_SAMPLE_RATE as u64) / src_rate as u64).max(1) as usize
        };
        out_bytes.extend(std::iter::repeat_n(0u8, target_frames * 4));
        return;
    }

    // Decode into stereo f32 frames
    let mut stereo_frames: Vec<[f32; 2]> = Vec::with_capacity(frame_count);
    match fmt {
        SourceFormat::Float32 => {
            let need = frame_count * ch * 4;
            if raw.len() < need {
                return;
            }
            for f in 0..frame_count {
                let base = f * ch * 4;
                let s0 = f32::from_le_bytes(raw[base..base + 4].try_into().unwrap());
                let s1 = if ch > 1 {
                    f32::from_le_bytes(raw[base + 4..base + 8].try_into().unwrap())
                } else {
                    s0
                };
                stereo_frames.push([s0, s1]);
            }
        }
        SourceFormat::Pcm16 => {
            let need = frame_count * ch * 2;
            if raw.len() < need {
                return;
            }
            for f in 0..frame_count {
                let base = f * ch * 2;
                let s0 = i16::from_le_bytes(raw[base..base + 2].try_into().unwrap()) as f32 / 32768.0;
                let s1 = if ch > 1 {
                    i16::from_le_bytes(raw[base + 2..base + 4].try_into().unwrap()) as f32 / 32768.0
                } else {
                    s0
                };
                stereo_frames.push([s0, s1]);
            }
        }
        SourceFormat::Pcm32 => {
            let need = frame_count * ch * 4;
            if raw.len() < need {
                return;
            }
            for f in 0..frame_count {
                let base = f * ch * 4;
                let s0 = i32::from_le_bytes(raw[base..base + 4].try_into().unwrap()) as f32
                    / 2147483648.0;
                let s1 = if ch > 1 {
                    i32::from_le_bytes(raw[base + 4..base + 8].try_into().unwrap()) as f32
                        / 2147483648.0
                } else {
                    s0
                };
                stereo_frames.push([s0, s1]);
            }
        }
    }

    if src_rate == TARGET_AUDIO_SAMPLE_RATE {
        for [l, r] in stereo_frames {
            let il = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            let ir = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            out_bytes.extend(il.to_le_bytes());
            out_bytes.extend(ir.to_le_bytes());
        }
    } else {
        // Linear resample to 48000 Hz
        let ratio = src_rate as f64 / TARGET_AUDIO_SAMPLE_RATE as f64;
        let out_count = ((stereo_frames.len() as f64) / ratio).round().max(1.0) as usize;
        for i in 0..out_count {
            let pos = i as f64 * ratio;
            let idx0 = (pos.floor() as usize).min(stereo_frames.len() - 1);
            let idx1 = (idx0 + 1).min(stereo_frames.len() - 1);
            let frac = (pos - idx0 as f64) as f32;
            let l = stereo_frames[idx0][0] * (1.0 - frac) + stereo_frames[idx1][0] * frac;
            let r = stereo_frames[idx0][1] * (1.0 - frac) + stereo_frames[idx1][1] * frac;
            let il = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            let ir = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            out_bytes.extend(il.to_le_bytes());
            out_bytes.extend(ir.to_le_bytes());
        }
    }

    // Cap buffer at ~280ms to avoid drift under burst scheduling
    let max_buf = CHUNK_BYTES * 14;
    if out_bytes.len() > max_buf {
        let drop_n = (out_bytes.len() - max_buf) & !3;
        out_bytes.drain(..drop_n);
    }
}

fn wasapi_loop(
    anchor: Instant,
    stop_flag: Arc<AtomicBool>,
    tx: mpsc::SyncSender<AudioChunk>,
    init_tx: mpsc::Sender<Result<(), String>>,
) {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let did_init = hr.is_ok();

        let setup = (|| -> Result<(IAudioClient, IAudioCaptureClient, u32, u16, SourceFormat), String> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("MMDeviceEnumerator oluşturulamadı: {e}"))?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| format!("Varsayılan ses çıkışı bulunamadı: {e}"))?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("IAudioClient etkinleştirilemedi: {e}"))?;

            let pwfx = client
                .GetMixFormat()
                .map_err(|e| format!("GetMixFormat başarısız: {e}"))?;
            let parsed = parse_mix_format(pwfx);
            let hns_buffer: i64 = 1_000_000; // 100ms
            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                hns_buffer,
                0,
                pwfx,
                None,
            );
            CoTaskMemFree(Some(pwfx as *const _));
            let (rate, ch, fmt) = parsed?;
            init_res.map_err(|e| format!("WASAPI Initialize başarısız: {e}"))?;

            let cap_client: IAudioCaptureClient = client
                .GetService()
                .map_err(|e| format!("IAudioCaptureClient alınamadı: {e}"))?;
            client
                .Start()
                .map_err(|e| format!("WASAPI Start başarısız: {e}"))?;

            Ok((client, cap_client, rate, ch, fmt))
        })();

        let (client, cap_client, src_rate, src_ch, src_fmt) = match setup {
            Ok(v) => {
                let _ = init_tx.send(Ok(()));
                v
            }
            Err(e) => {
                let _ = init_tx.send(Err(e));
                if did_init {
                    CoUninitialize();
                }
                return;
            }
        };

        let mut pcm_buf: VecDeque<u8> = VecDeque::with_capacity(CHUNK_BYTES * 8);
        let chunk_dur_ns: i64 = (CHUNK_MS as i64) * 10_000;
        let chunk_dur = Duration::from_millis(CHUNK_MS as u64);
        let mut chunk_index: i64 = 0;

        while !stop_flag.load(Ordering::Relaxed) {
            // Drain all ready WASAPI packets
            loop {
                let Ok(pkt_frames) = cap_client.GetNextPacketSize() else {
                    break;
                };
                if pkt_frames == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;
                if cap_client
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                    .is_err()
                {
                    break;
                }
                let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
                if num_frames > 0 {
                    let bytes_per_frame = src_ch as usize
                        * match src_fmt {
                            SourceFormat::Pcm16 => 2,
                            SourceFormat::Float32 | SourceFormat::Pcm32 => 4,
                        };
                    let slice = if is_silent {
                        &[][..]
                    } else {
                        std::slice::from_raw_parts(data_ptr, num_frames as usize * bytes_per_frame)
                    };
                    convert_to_48k_stereo_i16(
                        slice,
                        src_rate,
                        src_ch,
                        src_fmt,
                        is_silent,
                        num_frames,
                        &mut pcm_buf,
                    );
                }
                let _ = cap_client.ReleaseBuffer(num_frames);
            }

            let target = anchor + chunk_dur * (chunk_index as u32 + 1);
            let now = Instant::now();
            if now < target {
                let sleep_for = (target - now).min(Duration::from_millis(10));
                thread::sleep(sleep_for);
                continue;
            }

            // Catch up at most 4 chunks to preserve continuous wall-clock timeline
            let mut emitted = 0;
            while Instant::now() >= anchor + chunk_dur * (chunk_index as u32 + 1) && emitted < 4 {
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let mut out = vec![0u8; CHUNK_BYTES];
                let take = pcm_buf.len().min(CHUNK_BYTES);
                for (i, b) in pcm_buf.drain(..take).enumerate() {
                    out[i] = b;
                }
                let pts = chunk_index * chunk_dur_ns;
                let _ = tx.try_send(AudioChunk {
                    pcm_i16_stereo: out,
                    pts_100ns: pts,
                    duration_100ns: chunk_dur_ns,
                });
                chunk_index += 1;
                emitted += 1;
            }
        }

        let _ = client.Stop();
        if did_init {
            CoUninitialize();
        }
    }
}
