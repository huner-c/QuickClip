use crate::capture::ring_buffer::{EncodedAudioPacket, EncodedVideoPacket};
use crate::capture::wasapi_audio::{TARGET_AUDIO_CHANNELS, TARGET_AUDIO_SAMPLE_RATE};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use windows::core::HSTRING;
use windows::Win32::Media::MediaFoundation::{
    eAVEncH264VProfile_Main, IMFAttributes, IMFMediaBuffer, IMFMediaType, IMFSample, IMFSinkWriter,
    MFAudioFormat_AAC, MFCreateAttributes, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFMediaType_Audio, MFMediaType_Video,
    MFTranscodeContainerType_MPEG4, MFVideoFormat_H264, MFVideoInterlace_Progressive,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_USER_DATA, MFSampleExtension_CleanPoint,
    MF_SINK_WRITER_DISABLE_THROTTLING, MF_TRANSCODE_CONTAINERTYPE,
};

static TMP_MP4_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct NativeMp4Writer {
    writer: IMFSinkWriter,
    video_stream_index: u32,
    audio_stream_index: Option<u32>,
    finalized: bool,
}

impl NativeMp4Writer {
    pub fn create(
        path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        sps_pps: &[u8],
        audio_asc: Option<&[u8]>,
    ) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("Klasör oluşturulamadı: {e}"))?;
        }

        unsafe {
            let mut attrs_opt: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs_opt, 2).map_err(|e| format!("{e}"))?;
            let attrs = attrs_opt.unwrap();
            attrs
                .SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)
                .map_err(|e| format!("{e}"))?;
            let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);

            let url = HSTRING::from(path.to_string_lossy().as_ref());
            let writer = MFCreateSinkWriterFromURL(&url, None, &attrs)
                .map_err(|e| format!("MP4 SinkWriter oluşturulamadı: {e}"))?;

            // H.264 stream (compressed pass-through: output type == input type)
            let vtype: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
            vtype.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| format!("{e}"))?;
            vtype.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(|e| format!("{e}"))?;
            vtype.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps).map_err(|e| format!("{e}"))?;
            vtype
                .SetUINT64(&MF_MT_FRAME_RATE, ((fps.max(1) as u64) << 32) | 1u64)
                .map_err(|e| format!("{e}"))?;
            vtype
                .SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | (height as u64))
                .map_err(|e| format!("{e}"))?;
            vtype
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1u64)
                .map_err(|e| format!("{e}"))?;
            vtype
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("{e}"))?;
            vtype
                .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)
                .map_err(|e| format!("{e}"))?;
            if !sps_pps.is_empty() {
                vtype
                    .SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, sps_pps)
                    .map_err(|e| format!("SPS/PPS blob ayarlanamadı: {e}"))?;
            }

            let video_stream_index = writer
                .AddStream(&vtype)
                .map_err(|e| format!("MP4 video akışı eklenemedi: {e}"))?;
            writer
                .SetInputMediaType(video_stream_index, &vtype, None)
                .map_err(|e| format!("MP4 video giriş tipi ayarlanamadı: {e}"))?;

            // Optional AAC stream (compressed pass-through)
            let audio_stream_index = if let Some(asc) = audio_asc {
                let atype: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
                atype.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(|e| format!("{e}"))?;
                atype.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(|e| format!("{e}"))?;
                atype.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(|e| format!("{e}"))?;
                atype
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_AUDIO_SAMPLE_RATE)
                    .map_err(|e| format!("{e}"))?;
                atype
                    .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_AUDIO_CHANNELS as u32)
                    .map_err(|e| format!("{e}"))?;
                atype
                    .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)
                    .map_err(|e| format!("{e}"))?;
                atype.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).map_err(|e| format!("{e}"))?;
                atype
                    .SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
                    .map_err(|e| format!("{e}"))?;
                if !asc.is_empty() {
                    atype
                        .SetBlob(&MF_MT_USER_DATA, asc)
                        .map_err(|e| format!("AAC AudioSpecificConfig ayarlanamadı: {e}"))?;
                }

                let idx = writer
                    .AddStream(&atype)
                    .map_err(|e| format!("MP4 ses akışı eklenemedi: {e}"))?;
                writer
                    .SetInputMediaType(idx, &atype, None)
                    .map_err(|e| format!("MP4 ses giriş tipi ayarlanamadı: {e}"))?;
                Some(idx)
            } else {
                None
            };

            writer
                .BeginWriting()
                .map_err(|e| format!("MP4 yazımı başlatılamadı: {e}"))?;

            Ok(Self {
                writer,
                video_stream_index,
                audio_stream_index,
                finalized: false,
            })
        }
    }

    pub fn write_video_packet(&self, pkt: &EncodedVideoPacket) -> Result<(), String> {
        self.write_video_raw(&pkt.data, pkt.pts_100ns, pkt.duration_100ns, pkt.is_keyframe)
    }

    pub fn write_video_raw(
        &self,
        data: &[u8],
        pts_100ns: i64,
        duration_100ns: i64,
        is_keyframe: bool,
    ) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        unsafe {
            let sample: IMFSample = MFCreateSample().map_err(|e| format!("{e}"))?;
            let buf: IMFMediaBuffer =
                MFCreateMemoryBuffer(data.len() as u32).map_err(|e| format!("{e}"))?;
            let mut dst: *mut u8 = ptr::null_mut();
            buf.Lock(&mut dst, None, None).map_err(|e| format!("{e}"))?;
            ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
            buf.Unlock().map_err(|e| format!("{e}"))?;
            buf.SetCurrentLength(data.len() as u32)
                .map_err(|e| format!("{e}"))?;
            sample.AddBuffer(&buf).map_err(|e| format!("{e}"))?;
            sample.SetSampleTime(pts_100ns).map_err(|e| format!("{e}"))?;
            sample
                .SetSampleDuration(duration_100ns)
                .map_err(|e| format!("{e}"))?;
            if is_keyframe {
                sample
                    .SetUINT32(&MFSampleExtension_CleanPoint, 1)
                    .map_err(|e| format!("{e}"))?;
            }
            self.writer
                .WriteSample(self.video_stream_index, &sample)
                .map_err(|e| format!("MP4 video örneği yazılamadı: {e}"))
        }
    }

    pub fn write_audio_packet(&self, pkt: &EncodedAudioPacket) -> Result<(), String> {
        self.write_audio_raw(&pkt.data, pkt.pts_100ns, pkt.duration_100ns)
    }

    pub fn write_audio_raw(
        &self,
        data: &[u8],
        pts_100ns: i64,
        duration_100ns: i64,
    ) -> Result<(), String> {
        let Some(stream_idx) = self.audio_stream_index else {
            return Ok(());
        };
        if data.is_empty() {
            return Ok(());
        }
        unsafe {
            let sample: IMFSample = MFCreateSample().map_err(|e| format!("{e}"))?;
            let buf: IMFMediaBuffer =
                MFCreateMemoryBuffer(data.len() as u32).map_err(|e| format!("{e}"))?;
            let mut dst: *mut u8 = ptr::null_mut();
            buf.Lock(&mut dst, None, None).map_err(|e| format!("{e}"))?;
            ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
            buf.Unlock().map_err(|e| format!("{e}"))?;
            buf.SetCurrentLength(data.len() as u32)
                .map_err(|e| format!("{e}"))?;
            sample.AddBuffer(&buf).map_err(|e| format!("{e}"))?;
            sample.SetSampleTime(pts_100ns).map_err(|e| format!("{e}"))?;
            sample
                .SetSampleDuration(duration_100ns)
                .map_err(|e| format!("{e}"))?;
            self.writer
                .WriteSample(stream_idx, &sample)
                .map_err(|e| format!("MP4 ses örneği yazılamadı: {e}"))
        }
    }

    pub fn finalize(mut self) -> Result<(), String> {
        self.finalized = true;
        unsafe {
            self.writer
                .Finalize()
                .map_err(|e| format!("MP4 dosyası tamamlanamadı: {e}"))
        }
    }
}

fn has_sps_nal(data: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                if (data[i + 3] & 0x1F) == 7 {
                    return true;
                }
                i += 3;
                continue;
            } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                if (data[i + 4] & 0x1F) == 7 {
                    return true;
                }
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    false
}

pub fn write_snapshot_mp4(
    path: &Path,
    snap: &crate::capture::ring_buffer::ReplaySnapshot,
) -> Result<(), String> {
    if snap.video_packets.is_empty() {
        return Err("Anlık tekrar görüntüsü boş.".into());
    }

    let _mf = crate::capture::engine::ComMfGuard::enter()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Klasör oluşturulamadı: {e}"))?;
    }

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("QuickClip_Replay");
    let seq = TMP_MP4_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("{stem}._tmp_{}_{}.mp4", std::process::id(), seq);
    let tmp_path = match path.parent() {
        Some(parent) => parent.join(tmp_name),
        None => Path::new(&tmp_name).to_path_buf(),
    };

    let has_audio = snap.audio_asc.is_some() && !snap.audio_packets.is_empty();
    let audio_asc = if has_audio {
        snap.audio_asc.as_deref()
    } else {
        None
    };

    let write_res: Result<(), String> = (|| {
        let writer = NativeMp4Writer::create(
            &tmp_path,
            snap.width,
            snap.height,
            snap.fps,
            snap.bitrate_bps,
            &snap.sps_pps,
            audio_asc,
        )?;

        let default_v_dur = (10_000_000i64 / snap.fps.max(1) as i64).max(1);
        let default_a_dur = 213_333i64;
        let mut vi = 0usize;
        let mut ai = 0usize;
        let a_len = if has_audio { snap.audio_packets.len() } else { 0 };
        let mut last_v_pts: Option<i64> = None;
        let mut last_a_pts: Option<i64> = None;

        while vi < snap.video_packets.len() || ai < a_len {
            let pick_video = match (
                snap.video_packets.get(vi),
                (ai < a_len).then(|| &snap.audio_packets[ai]),
            ) {
                (Some(v), Some(a)) => v.pts_100ns <= a.pts_100ns,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };

            if pick_video {
                let src = &snap.video_packets[vi];
                let mut pts = src.pts_100ns.max(0);
                if let Some(prev) = last_v_pts {
                    if pts <= prev {
                        pts = prev + 1;
                    }
                }
                last_v_pts = Some(pts);
                let dur = if src.duration_100ns > 0 {
                    src.duration_100ns
                } else {
                    default_v_dur
                };

                if vi == 0 && !has_sps_nal(&src.data) && !snap.sps_pps.is_empty() {
                    let mut combined = Vec::with_capacity(snap.sps_pps.len() + src.data.len());
                    combined.extend_from_slice(&snap.sps_pps);
                    combined.extend_from_slice(&src.data);
                    writer.write_video_raw(&combined, pts, dur, true)?;
                } else {
                    let keyframe = if vi == 0 { true } else { src.is_keyframe };
                    writer.write_video_raw(&src.data, pts, dur, keyframe)?;
                }
                vi += 1;
            } else {
                let src = &snap.audio_packets[ai];
                let mut pts = src.pts_100ns.max(0);
                if let Some(prev) = last_a_pts {
                    if pts <= prev {
                        pts = prev + 1;
                    }
                }
                last_a_pts = Some(pts);
                let dur = if src.duration_100ns > 0 {
                    src.duration_100ns
                } else {
                    default_a_dur
                };
                writer.write_audio_raw(&src.data, pts, dur)?;
                ai += 1;
            }
        }

        writer.finalize()
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    let tmp_size = std::fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0);
    if tmp_size <= 1024 {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "Oluşturulan MP4 dosyası geçersiz boyutta ({tmp_size} bayt)."
        ));
    }

    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&tmp_path, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        format!("Geçici MP4 hedefe taşınamadı: {e}")
    })?;
    Ok(())
}
