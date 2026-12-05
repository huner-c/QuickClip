use crate::capture::ring_buffer::EncodedAudioPacket;
use crate::capture::wasapi_audio::{TARGET_AUDIO_CHANNELS, TARGET_AUDIO_SAMPLE_RATE};
use std::ptr;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MFAudioFormat_AAC,
    MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio,
    MFTEnumEx, MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG_ALL, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_INFO,
    MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA,
};
use windows::Win32::System::Com::CoTaskMemFree;

pub struct MfAacEncoder {
    mft: IMFTransform,
    asc: Vec<u8>,
    out_buf_size: u32,
}

impl MfAacEncoder {
    pub fn new(bitrate_bps: u32) -> Result<Self, String> {
        unsafe {
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_PCM,
            };
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_AAC,
            };

            let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
            let mut count: u32 = 0;
            MFTEnumEx(
                MFT_CATEGORY_AUDIO_ENCODER,
                MFT_ENUM_FLAG_ALL,
                Some(&in_info),
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
            .map_err(|e| format!("AAC MFT araması başarısız: {e}"))?;

            if count == 0 || activates_ptr.is_null() {
                return Err("Sistemde AAC ses kodlayıcı MFT bulunamadı.".into());
            }

            let activates = std::slice::from_raw_parts(activates_ptr, count as usize);
            let mut chosen_mft: Option<IMFTransform> = None;
            for act_opt in activates {
                if let Some(ref act) = act_opt {
                    if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                        chosen_mft = Some(mft);
                        break;
                    }
                }
            }
            for act_opt in activates {
                ptr::drop_in_place(act_opt as *const Option<IMFActivate> as *mut Option<IMFActivate>);
            }
            CoTaskMemFree(Some(activates_ptr as *const _));

            let mft = chosen_mft.ok_or_else(|| "AAC MFT örneği oluşturulamadı.".to_string())?;

            // Configure PCM 48kHz stereo 16-bit input
            let in_type: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(|e| format!("{e}"))?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).map_err(|e| format!("{e}"))?;
            in_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(|e| format!("{e}"))?;
            in_type
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_AUDIO_SAMPLE_RATE)
                .map_err(|e| format!("{e}"))?;
            in_type
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_AUDIO_CHANNELS as u32)
                .map_err(|e| format!("{e}"))?;
            let block_align = TARGET_AUDIO_CHANNELS as u32 * 2;
            in_type
                .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)
                .map_err(|e| format!("{e}"))?;
            in_type
                .SetUINT32(
                    &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                    TARGET_AUDIO_SAMPLE_RATE * block_align,
                )
                .map_err(|e| format!("{e}"))?;
            in_type
                .SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)
                .map_err(|e| format!("{e}"))?;

            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| format!("AAC giriş tipi ayarlanamadı: {e}"))?;

            // Configure AAC raw payload output
            let avg_bytes_per_sec = match bitrate_bps {
                0..=112_000 => 12_000,
                112_001..=144_000 => 16_000,
                144_001..=176_000 => 20_000,
                _ => 24_000, // 192 kbps
            };
            let out_type: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(|e| format!("{e}"))?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_AUDIO_SAMPLE_RATE)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_AUDIO_CHANNELS as u32)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_per_sec)
                .map_err(|e| format!("{e}"))?;
            out_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
                .map_err(|e| format!("{e}"))?;

            mft.SetOutputType(0, &out_type, 0)
                .map_err(|e| format!("AAC çıkış tipi ayarlanamadı: {e}"))?;

            // Read AudioSpecificConfig from finalized output type (typically last 2 bytes of HEAACWAVEINFO or raw blob)
            let actual_out = mft.GetOutputCurrentType(0).map_err(|e| format!("{e}"))?;
            let asc = extract_aac_user_data(&actual_out);

            let out_stream_info: MFT_OUTPUT_STREAM_INFO = mft
                .GetOutputStreamInfo(0)
                .map_err(|e| format!("AAC OutputStreamInfo alınamadı: {e}"))?;
            let out_buf_size = out_stream_info.cbSize.max(4096);

            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

            Ok(Self {
                mft,
                asc,
                out_buf_size,
            })
        }
    }

    pub fn audio_specific_config(&self) -> &[u8] {
        &self.asc
    }

    pub fn encode_pcm(
        &mut self,
        pcm: &[u8],
        pts_100ns: i64,
        dur_100ns: i64,
    ) -> Result<Vec<EncodedAudioPacket>, String> {
        unsafe {
            let sample: IMFSample = MFCreateSample().map_err(|e| format!("{e}"))?;
            let buf: IMFMediaBuffer =
                MFCreateMemoryBuffer(pcm.len() as u32).map_err(|e| format!("{e}"))?;
            let mut ptr_dst: *mut u8 = ptr::null_mut();
            buf.Lock(&mut ptr_dst, None, None)
                .map_err(|e| format!("{e}"))?;
            ptr::copy_nonoverlapping(pcm.as_ptr(), ptr_dst, pcm.len());
            buf.Unlock().map_err(|e| format!("{e}"))?;
            buf.SetCurrentLength(pcm.len() as u32)
                .map_err(|e| format!("{e}"))?;
            sample.AddBuffer(&buf).map_err(|e| format!("{e}"))?;
            sample.SetSampleTime(pts_100ns).map_err(|e| format!("{e}"))?;
            sample
                .SetSampleDuration(dur_100ns)
                .map_err(|e| format!("{e}"))?;

            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| format!("AAC ProcessInput başarısız: {e}"))?;

            self.pull_outputs()
        }
    }

    pub fn drain(&mut self) -> Vec<EncodedAudioPacket> {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            self.pull_outputs().unwrap_or_default()
        }
    }

    unsafe fn pull_outputs(&mut self) -> Result<Vec<EncodedAudioPacket>, String> {
        let mut out_pkts = Vec::new();
        loop {
            let out_sample: IMFSample = MFCreateSample().map_err(|e| format!("{e}"))?;
            let out_buf: IMFMediaBuffer =
                MFCreateMemoryBuffer(self.out_buf_size).map_err(|e| format!("{e}"))?;
            out_sample.AddBuffer(&out_buf).map_err(|e| format!("{e}"))?;

            let mut out_data = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(Some(out_sample.clone())),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status: u32 = 0;
            let res = self.mft.ProcessOutput(0, &mut out_data, &mut status);
            let _ = std::mem::ManuallyDrop::into_inner(out_data[0].pSample.clone());
            let _ = std::mem::ManuallyDrop::into_inner(out_data[0].pEvents.clone());

            match res {
                Ok(()) => {
                    let pkt_pts = out_sample.GetSampleTime().unwrap_or(0);
                    let pkt_dur = out_sample.GetSampleDuration().unwrap_or(213_333);
                    if let Ok(joined) = out_sample.ConvertToContiguousBuffer() {
                        let mut p: *mut u8 = ptr::null_mut();
                        let mut cur_len: u32 = 0;
                        if joined.Lock(&mut p, None, Some(&mut cur_len)).is_ok() {
                            let data = if cur_len > 0 && !p.is_null() {
                                std::slice::from_raw_parts(p, cur_len as usize).to_vec()
                            } else {
                                Vec::new()
                            };
                            let _ = joined.Unlock();
                            if !data.is_empty() {
                                out_pkts.push(EncodedAudioPacket {
                                    data,
                                    pts_100ns: pkt_pts,
                                    duration_100ns: pkt_dur,
                                });
                            }
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) => return Err(format!("AAC ProcessOutput hatası: {e}")),
            }
        }
        Ok(out_pkts)
    }
}

unsafe fn extract_aac_user_data(mt: &IMFMediaType) -> Vec<u8> {
    if let Ok(len) = mt.GetBlobSize(&MF_MT_USER_DATA) {
        if len > 0 {
            let mut buf = vec![0u8; len as usize];
            if mt.GetBlob(&MF_MT_USER_DATA, &mut buf, None).is_ok() {
                return buf;
            }
        }
    }
    // 12-byte HEAACWAVEINFO header + 2-byte AudioSpecificConfig (48kHz stereo AAC-LC = 0x11, 0x90)
    vec![0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90]
}
