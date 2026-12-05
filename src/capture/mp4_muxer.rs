use crate::capture::ring_buffer::{EncodedAudioPacket, EncodedVideoPacket};
use crate::capture::wasapi_audio::{TARGET_AUDIO_CHANNELS, TARGET_AUDIO_SAMPLE_RATE};
use std::path::Path;
use std::ptr;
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
    MF_TRANSCODE_CONTAINERTYPE,
};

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
            MFCreateAttributes(&mut attrs_opt, 1).map_err(|e| format!("{e}"))?;
            let attrs = attrs_opt.unwrap();
            attrs
                .SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)
                .map_err(|e| format!("{e}"))?;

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
        if pkt.data.is_empty() {
            return Ok(());
        }
        unsafe {
            let sample: IMFSample = MFCreateSample().map_err(|e| format!("{e}"))?;
            let buf: IMFMediaBuffer =
                MFCreateMemoryBuffer(pkt.data.len() as u32).map_err(|e| format!("{e}"))?;
            let mut dst: *mut u8 = ptr::null_mut();
            buf.Lock(&mut dst, None, None).map_err(|e| format!("{e}"))?;
            ptr::copy_nonoverlapping(pkt.data.as_ptr(), dst, pkt.data.len());
            buf.Unlock().map_err(|e| format!("{e}"))?;
            buf.SetCurrentLength(pkt.data.len() as u32)
                .map_err(|e| format!("{e}"))?;
            sample.AddBuffer(&buf).map_err(|e| format!("{e}"))?;
            sample.SetSampleTime(pkt.pts_100ns).map_err(|e| format!("{e}"))?;
            sample
                .SetSampleDuration(pkt.duration_100ns)
                .map_err(|e| format!("{e}"))?;
            if pkt.is_keyframe {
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
        let Some(stream_idx) = self.audio_stream_index else {
            return Ok(());
        };
        if pkt.data.is_empty() {
            return Ok(());
        }
        unsafe {
            let sample: IMFSample = MFCreateSample().map_err(|e| format!("{e}"))?;
            let buf: IMFMediaBuffer =
                MFCreateMemoryBuffer(pkt.data.len() as u32).map_err(|e| format!("{e}"))?;
            let mut dst: *mut u8 = ptr::null_mut();
            buf.Lock(&mut dst, None, None).map_err(|e| format!("{e}"))?;
            ptr::copy_nonoverlapping(pkt.data.as_ptr(), dst, pkt.data.len());
            buf.Unlock().map_err(|e| format!("{e}"))?;
            buf.SetCurrentLength(pkt.data.len() as u32)
                .map_err(|e| format!("{e}"))?;
            sample.AddBuffer(&buf).map_err(|e| format!("{e}"))?;
            sample.SetSampleTime(pkt.pts_100ns).map_err(|e| format!("{e}"))?;
            sample
                .SetSampleDuration(pkt.duration_100ns)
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

pub fn write_snapshot_mp4(
    path: &Path,
    snap: &crate::capture::ring_buffer::ReplaySnapshot,
) -> Result<(), String> {
    let _mf = crate::capture::engine::ComMfGuard::enter()?;
    let writer = NativeMp4Writer::create(
        path,
        snap.width,
        snap.height,
        snap.fps,
        snap.bitrate_bps,
        &snap.sps_pps,
        snap.audio_asc.as_deref(),
    )?;
    for v in &snap.video_packets {
        writer.write_video_packet(v)?;
    }
    for a in &snap.audio_packets {
        writer.write_audio_packet(a)?;
    }
    writer.finalize()
}
