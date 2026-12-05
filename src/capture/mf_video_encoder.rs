use crate::capture::d3d_capture::GpuPipeline;
use crate::capture::ring_buffer::EncodedVideoPacket;
use std::ptr;
use windows::core::{Interface, GUID, PWSTR, VARIANT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_UnconstrainedVBR, eAVEncH264VProfile_Main, ICodecAPI,
    IMF2DBuffer, IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator,
    IMFMediaType, IMFSample, IMFTransform, METransformDrainComplete, METransformHaveOutput,
    METransformNeedInput, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVLowLatencyMode, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_INFO, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
    MF_E_NO_MORE_TYPES, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_EVENT_FLAG_NONE, MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MFSampleExtension_CleanPoint, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::CoTaskMemFree;

pub struct MfH264Encoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    is_async: bool,
    uses_d3d: bool,
    mft_provides_samples: bool,
    out_buf_size: u32,
    pending_need_input: usize,
    frames_since_keyframe: u32,
    pub encoder_name: String,
    pub is_hardware: bool,
    pub sps_pps: Vec<u8>,
    pub fps: u32,
}

impl MfH264Encoder {
    pub fn new(
        pipeline: &GpuPipeline,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self, String> {
        let hw_flags = MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_SORTANDFILTER;
        let sw_flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;

        if let Ok(enc) = Self::try_create_with_flags(
            pipeline,
            fps,
            bitrate_bps,
            hw_flags,
            true,
        ) {
            return Ok(enc);
        }

        Self::try_create_with_flags(pipeline, fps, bitrate_bps, sw_flags, false)
    }

    fn try_create_with_flags(
        pipeline: &GpuPipeline,
        fps: u32,
        bitrate_bps: u32,
        flags: windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG,
        prefer_hardware: bool,
    ) -> Result<Self, String> {
        unsafe {
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };

            let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
            let mut count: u32 = 0;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&in_info),
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
            .map_err(|e| format!("H.264 MFT araması başarısız: {e}"))?;

            if count == 0 || activates_ptr.is_null() {
                return Err("Uygun H.264 video kodlayıcı MFT bulunamadı.".into());
            }

            let activates = std::slice::from_raw_parts(activates_ptr, count as usize);
            let mut result: Result<Self, String> = Err("MFT başlatılamadı.".into());

            for act_opt in activates {
                let Some(ref act) = act_opt else {
                    continue;
                };
                let friendly = get_friendly_name(act);
                let Ok(mft) = act.ActivateObject::<IMFTransform>() else {
                    continue;
                };
                match Self::init_mft(
                    mft,
                    &pipeline.device_manager,
                    pipeline.out_width,
                    pipeline.out_height,
                    fps,
                    bitrate_bps,
                    friendly,
                    prefer_hardware,
                ) {
                    Ok(enc) => {
                        result = Ok(enc);
                        break;
                    }
                    Err(e) => {
                        log::warn!("H.264 MFT adayı başarısız oldu: {e}");
                        result = Err(e);
                    }
                }
            }

            for act_opt in activates {
                ptr::drop_in_place(act_opt as *const Option<IMFActivate> as *mut Option<IMFActivate>);
            }
            CoTaskMemFree(Some(activates_ptr as *const _));

            result
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn init_mft(
        mft: IMFTransform,
        device_manager: &IMFDXGIDeviceManager,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        friendly_name: String,
        is_hardware: bool,
    ) -> Result<Self, String> {
        let mut is_async = false;
        if let Ok(attrs) = mft.GetAttributes() {
            let async_val = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0);
            if async_val != 0 {
                let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                is_async = true;
            }
        }

        let raw_dm = device_manager.as_raw() as usize;
        let uses_d3d = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_dm).is_ok();

        // Configure ICodecAPI low-latency VBR with fixed 1s GOP and 0 B-frames
        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
            let _ = codec_api.SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &VARIANT::from(eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32),
            );
            let _ = codec_api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(fps.max(1)));
            let _ = codec_api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
            let _ = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
        }

        let frame_size = ((width as u64) << 32) | (height as u64);
        let frame_rate = ((fps.max(1) as u64) << 32) | 1u64;
        let par = (1u64 << 32) | 1u64;

        let out_type: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
        out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| format!("{e}"))?;
        out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(|e| format!("{e}"))?;
        out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps).map_err(|e| format!("{e}"))?;
        out_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate).map_err(|e| format!("{e}"))?;
        out_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size).map_err(|e| format!("{e}"))?;
        out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par).map_err(|e| format!("{e}"))?;
        out_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("{e}"))?;
        out_type
            .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)
            .map_err(|e| format!("{e}"))?;

        mft.SetOutputType(0, &out_type, 0)
            .map_err(|e| format!("{friendly_name} çıkış tipi ayarlanamadı: {e}"))?;

        // Select matching NV12 input media type from MFT or construct cleanly
        let mut chosen_in_type: Option<IMFMediaType> = None;
        let mut idx = 0u32;
        loop {
            match mft.GetInputAvailableType(0, idx) {
                Ok(cand) => {
                    if let Ok(sub) = cand.GetGUID(&MF_MT_SUBTYPE) {
                        if sub == MFVideoFormat_NV12 {
                            let _ = cand.SetUINT64(&MF_MT_FRAME_SIZE, frame_size);
                            let _ = cand.SetUINT64(&MF_MT_FRAME_RATE, frame_rate);
                            let _ = cand.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par);
                            let _ = cand.SetUINT32(
                                &MF_MT_INTERLACE_MODE,
                                MFVideoInterlace_Progressive.0 as u32,
                            );
                            chosen_in_type = Some(cand);
                            break;
                        }
                    }
                    idx += 1;
                }
                Err(e) if e.code() == MF_E_NO_MORE_TYPES => break,
                Err(_) => break,
            }
        }
        let in_type = match chosen_in_type {
            Some(mt) => mt,
            None => {
                let mt: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| format!("{e}"))?;
                mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(|e| format!("{e}"))?;
                mt.SetUINT64(&MF_MT_FRAME_SIZE, frame_size).map_err(|e| format!("{e}"))?;
                mt.SetUINT64(&MF_MT_FRAME_RATE, frame_rate).map_err(|e| format!("{e}"))?;
                mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par).map_err(|e| format!("{e}"))?;
                mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                    .map_err(|e| format!("{e}"))?;
                mt
            }
        };

        mft.SetInputType(0, &in_type, 0)
            .map_err(|e| format!("{friendly_name} NV12 giriş tipi ayarlanamadı: {e}"))?;

        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
            let _ = codec_api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(fps.max(1)));
            let _ = codec_api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
        }

        let sps_pps = read_sequence_header(&mft).unwrap_or_default();

        let out_info: MFT_OUTPUT_STREAM_INFO = mft
            .GetOutputStreamInfo(0)
            .map_err(|e| format!("OutputStreamInfo hatası: {e}"))?;
        let mft_provides_samples =
            (out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
        let out_buf_size = out_info.cbSize.max(512 * 1024);

        let event_gen = if is_async {
            Some(
                mft.cast::<IMFMediaEventGenerator>()
                    .map_err(|e| format!("IMFMediaEventGenerator alınamadı: {e}"))?,
            )
        } else {
            None
        };

        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| format!("BEGIN_STREAMING başarısız: {e}"))?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| format!("START_OF_STREAM başarısız: {e}"))?;

        Ok(Self {
            mft,
            event_gen,
            is_async,
            uses_d3d,
            mft_provides_samples,
            out_buf_size,
            pending_need_input: 0,
            frames_since_keyframe: 0,
            encoder_name: friendly_name,
            is_hardware,
            sps_pps,
            fps,
        })
    }

    pub fn encode_nv12_texture(
        &mut self,
        pipeline: &mut GpuPipeline,
        nv12_tex: &ID3D11Texture2D,
        pts_100ns: i64,
        dur_100ns: i64,
    ) -> Result<Vec<EncodedVideoPacket>, String> {
        unsafe {
            let sample = if self.uses_d3d {
                let s: IMFSample = MFCreateSample().map_err(|e| format!("{e}"))?;
                let surface: IDXGISurface = nv12_tex.cast().map_err(|e| format!("{e}"))?;
                let iid_tex: GUID = ID3D11Texture2D::IID;
                let buf: IMFMediaBuffer =
                    MFCreateDXGISurfaceBuffer(&iid_tex, &surface, 0, false)
                        .map_err(|e| format!("MFCreateDXGISurfaceBuffer hatası: {e}"))?;
                if let Ok(b2d) = buf.cast::<IMF2DBuffer>() {
                    if let Ok(len) = b2d.GetContiguousLength() {
                        let _ = buf.SetCurrentLength(len);
                    }
                }
                s.AddBuffer(&buf).map_err(|e| format!("{e}"))?;
                s
            } else {
                let bytes = pipeline.read_nv12_cpu_bytes(nv12_tex)?;
                let s: IMFSample = MFCreateSample().map_err(|e| format!("{e}"))?;
                let buf: IMFMediaBuffer =
                    MFCreateMemoryBuffer(bytes.len() as u32).map_err(|e| format!("{e}"))?;
                let mut dst: *mut u8 = ptr::null_mut();
                buf.Lock(&mut dst, None, None).map_err(|e| format!("{e}"))?;
                ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                buf.Unlock().map_err(|e| format!("{e}"))?;
                buf.SetCurrentLength(bytes.len() as u32).map_err(|e| format!("{e}"))?;
                s.AddBuffer(&buf).map_err(|e| format!("{e}"))?;
                s
            };

            sample.SetSampleTime(pts_100ns).map_err(|e| format!("{e}"))?;
            sample.SetSampleDuration(dur_100ns).map_err(|e| format!("{e}"))?;

            if self.frames_since_keyframe >= self.fps.max(1) * 2 {
                if let Ok(codec_api) = self.mft.cast::<ICodecAPI>() {
                    let _ = codec_api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
                }
            }

            let pkts = if self.is_async {
                self.feed_and_drain_async(&sample)?
            } else {
                self.feed_and_drain_sync(&sample)?
            };
            self.frames_since_keyframe = self.frames_since_keyframe.saturating_add(1);
            if pkts.iter().any(|p| p.is_keyframe) {
                self.frames_since_keyframe = 0;
            }
            Ok(pkts)
        }
    }

    pub fn drain(&mut self) -> Vec<EncodedVideoPacket> {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);

            let mut out = Vec::new();
            if self.is_async {
                let Some(ref eg) = self.event_gen.clone() else {
                    return out;
                };
                for _ in 0..256 {
                    let Ok(ev) = eg.GetEvent(MF_EVENT_FLAG_NONE) else {
                        break;
                    };
                    let ev_type = ev.GetType().unwrap_or(0);
                    if ev_type == METransformHaveOutput.0 as u32 {
                        if let Ok(Some(pkt)) = self.pull_single_output() {
                            out.push(pkt);
                        }
                    } else if ev_type == METransformDrainComplete.0 as u32 {
                        break;
                    }
                }
            } else {
                while let Ok(Some(pkt)) = self.pull_single_output() {
                    out.push(pkt);
                }
            }
            out
        }
    }

    unsafe fn feed_and_drain_async(
        &mut self,
        sample: &IMFSample,
    ) -> Result<Vec<EncodedVideoPacket>, String> {
        let eg = self
            .event_gen
            .clone()
            .ok_or_else(|| "Async MFT event generator yok.".to_string())?;
        let mut out = Vec::new();

        // Pull non-blocking events first
        while let Ok(ev) = eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
            let ev_type = ev.GetType().unwrap_or(0);
            if ev_type == METransformNeedInput.0 as u32 {
                self.pending_need_input += 1;
            } else if ev_type == METransformHaveOutput.0 as u32 {
                if let Some(pkt) = self.pull_single_output()? {
                    out.push(pkt);
                }
            }
        }

        // Wait until the hardware MFT signals METransformNeedInput
        while self.pending_need_input == 0 {
            let ev = eg
                .GetEvent(MF_EVENT_FLAG_NONE)
                .map_err(|e| format!("Async MFT GetEvent hatası: {e}"))?;
            let ev_type = ev.GetType().unwrap_or(0);
            if ev_type == METransformNeedInput.0 as u32 {
                self.pending_need_input += 1;
            } else if ev_type == METransformHaveOutput.0 as u32 {
                if let Some(pkt) = self.pull_single_output()? {
                    out.push(pkt);
                }
            }
        }

        self.mft
            .ProcessInput(0, sample, 0)
            .map_err(|e| format!("Async ProcessInput başarısız: {e}"))?;
        self.pending_need_input -= 1;

        while let Ok(ev) = eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
            let ev_type = ev.GetType().unwrap_or(0);
            if ev_type == METransformNeedInput.0 as u32 {
                self.pending_need_input += 1;
            } else if ev_type == METransformHaveOutput.0 as u32 {
                if let Some(pkt) = self.pull_single_output()? {
                    out.push(pkt);
                }
            }
        }

        Ok(out)
    }

    unsafe fn feed_and_drain_sync(
        &mut self,
        sample: &IMFSample,
    ) -> Result<Vec<EncodedVideoPacket>, String> {
        let mut out = Vec::new();
        while self.mft.ProcessInput(0, sample, 0).is_err() {
            match self.pull_single_output()? {
                Some(pkt) => out.push(pkt),
                None => return Err("Sync MFT ProcessInput reddedildi.".into()),
            }
        }
        while let Some(pkt) = self.pull_single_output()? {
            out.push(pkt);
        }
        Ok(out)
    }

    unsafe fn pull_single_output(&mut self) -> Result<Option<EncodedVideoPacket>, String> {
        let sample_opt = if self.mft_provides_samples {
            None
        } else {
            let s: IMFSample = MFCreateSample().map_err(|e| format!("{e}"))?;
            let buf: IMFMediaBuffer =
                MFCreateMemoryBuffer(self.out_buf_size).map_err(|e| format!("{e}"))?;
            s.AddBuffer(&buf).map_err(|e| format!("{e}"))?;
            Some(s)
        };

        let mut out_data = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(sample_opt),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status: u32 = 0;
        let res = self.mft.ProcessOutput(0, &mut out_data, &mut status);
        let produced_sample = std::mem::ManuallyDrop::take(&mut out_data[0].pSample);
        let _ = std::mem::ManuallyDrop::take(&mut out_data[0].pEvents);

        match res {
            Ok(()) => {
                let Some(s) = produced_sample else {
                    return Ok(None);
                };
                if self.sps_pps.is_empty() {
                    if let Some(hdr) = read_sequence_header(&self.mft) {
                        self.sps_pps = hdr;
                    }
                }
                let pts = s.GetSampleTime().unwrap_or(0);
                let dur = s.GetSampleDuration().unwrap_or(10_000_000 / self.fps.max(1) as i64);
                let clean_point = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;

                let joined = s
                    .ConvertToContiguousBuffer()
                    .map_err(|e| format!("Çıkış arabelleği okunamadı: {e}"))?;
                let mut ptr_data: *mut u8 = ptr::null_mut();
                let mut cur_len: u32 = 0;
                joined
                    .Lock(&mut ptr_data, None, Some(&mut cur_len))
                    .map_err(|e| format!("{e}"))?;
                let data = if cur_len > 0 && !ptr_data.is_null() {
                    std::slice::from_raw_parts(ptr_data, cur_len as usize).to_vec()
                } else {
                    Vec::new()
                };
                let _ = joined.Unlock();

                let has_idr = scan_annexb_for_sps_pps_and_idr(&data, &mut self.sps_pps);
                let is_keyframe = clean_point || has_idr;

                if data.is_empty() {
                    return Ok(None);
                }
                Ok(Some(EncodedVideoPacket {
                    data,
                    pts_100ns: pts,
                    duration_100ns: dur,
                    is_keyframe,
                }))
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                if let Ok(avail) = self.mft.GetOutputAvailableType(0, 0) {
                    let _ = self.mft.SetOutputType(0, &avail, 0);
                    if let Some(hdr) = read_sequence_header(&self.mft) {
                        self.sps_pps = hdr;
                    }
                }
                Ok(None)
            }
            Err(e) => Err(format!("H.264 ProcessOutput hatası: {e}")),
        }
    }
}

unsafe fn get_friendly_name(act: &IMFActivate) -> String {
    let mut wide_ptr = PWSTR::null();
    let mut len: u32 = 0;
    if act
        .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut wide_ptr, &mut len)
        .is_ok()
        && !wide_ptr.is_null()
    {
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(wide_ptr.0, len as usize));
        CoTaskMemFree(Some(wide_ptr.0 as *const _));
        return s;
    }
    "H.264 Encoder".into()
}

unsafe fn read_sequence_header(mft: &IMFTransform) -> Option<Vec<u8>> {
    let mt = mft.GetOutputCurrentType(0).ok()?;
    let len = mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
    if len > 0 {
        let mut buf = vec![0u8; len as usize];
        if mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None).is_ok() {
            return Some(buf);
        }
    }
    None
}

/// Inspect Annex-B NAL units for IDR keyframes (type 5) and extract SPS(7)+PPS(8) if not cached yet.
fn scan_annexb_for_sps_pps_and_idr(data: &[u8], sps_pps_out: &mut Vec<u8>) -> bool {
    let mut i = 0usize;
    let mut nals: Vec<(usize, usize)> = Vec::new();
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

    let mut is_idr = false;
    let mut collected_sps_pps: Vec<u8> = Vec::new();
    for (s, e) in nals {
        let hdr_off = if s + 3 < e && data[s + 2] == 0 && data[s + 3] == 1 {
            s + 4
        } else {
            s + 3
        };
        if hdr_off >= e {
            continue;
        }
        let nal_type = data[hdr_off] & 0x1F;
        if nal_type == 5 {
            is_idr = true;
        } else if (nal_type == 7 || nal_type == 8) && sps_pps_out.is_empty() {
            collected_sps_pps.extend_from_slice(&data[s..e]);
        }
    }

    if sps_pps_out.is_empty() && !collected_sps_pps.is_empty() {
        *sps_pps_out = collected_sps_pps;
    }
    is_idr
}
