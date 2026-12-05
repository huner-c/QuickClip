use crate::config::{CaptureRegion, MonitorInfo};
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use windows::core::Interface;
use windows::Win32::Foundation::{E_ACCESSDENIED, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_MAP_WRITE, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};

pub struct GpuPipeline {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub device_manager: IMFDXGIDeviceManager,
    video_context: ID3D11VideoContext,
    _video_device: ID3D11VideoDevice,
    _vp_enum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    pub bgra_tex: ID3D11Texture2D,
    bgra_in_view: ID3D11VideoProcessorInputView,
    nv12_pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    pool_cursor: usize,
    staging_nv12: Option<ID3D11Texture2D>,
    pub src_width: u32,
    pub src_height: u32,
    pub out_width: u32,
    pub out_height: u32,
}

impl GpuPipeline {
    pub fn new(
        monitor: &MonitorInfo,
        region: Option<CaptureRegion>,
        fps: u32,
    ) -> Result<Self, String> {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("DXGIFactory1 başarısız: {e}"))?;
            let adapter1 = factory
                .EnumAdapters1(monitor.adapter_index)
                .map_err(|e| format!("DXGI adaptör #{} açılamadı: {e}", monitor.adapter_index))?;
            let adapter: IDXGIAdapter = adapter1.cast().map_err(|e| format!("{e}"))?;

            let mut device_opt: Option<ID3D11Device> = None;
            let mut ctx_opt: Option<ID3D11DeviceContext> = None;
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut ctx_opt),
            )
            .map_err(|e| format!("D3D11 cihazı oluşturulamadı: {e}"))?;

            let device = device_opt.ok_or("ID3D11Device boş döndü.")?;
            let context = ctx_opt.ok_or("ID3D11DeviceContext boş döndü.")?;

            if let Ok(mt) = device.cast::<ID3D10Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let mut reset_token: u32 = 0;
            let mut dm_opt: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut dm_opt)
                .map_err(|e| format!("MFCreateDXGIDeviceManager başarısız: {e}"))?;
            let device_manager = dm_opt.ok_or("IMFDXGIDeviceManager boş döndü.")?;
            device_manager
                .ResetDevice(&device, reset_token)
                .map_err(|e| format!("DXGIDeviceManager ResetDevice başarısız: {e}"))?;

            let src_w = monitor.width.max(16);
            let src_h = monitor.height.max(16);
            let norm_region = region.and_then(|r| r.normalized(src_w, src_h));
            let (crop_l, crop_t, out_w, out_h) = match norm_region {
                Some(r) => (r.left, r.top, r.width, r.height),
                None => (0, 0, (src_w & !1).max(16), (src_h & !1).max(16)),
            };

            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| format!("ID3D11VideoDevice desteklenmiyor: {e}"))?;
            let video_context: ID3D11VideoContext = context
                .cast()
                .map_err(|e| format!("ID3D11VideoContext desteklenmiyor: {e}"))?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1),
                    Denominator: 1,
                },
                InputWidth: src_w,
                InputHeight: src_h,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1),
                    Denominator: 1,
                },
                OutputWidth: out_w,
                OutputHeight: out_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let vp_enum = video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| format!("VideoProcessorEnumerator oluşturulamadı: {e}"))?;
            let vp = video_device
                .CreateVideoProcessor(&vp_enum, 0)
                .map_err(|e| format!("VideoProcessor oluşturulamadı: {e}"))?;

            let src_rect = RECT {
                left: crop_l,
                top: crop_t,
                right: crop_l + out_w as i32,
                bottom: crop_t + out_h as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: out_w as i32,
                bottom: out_h as i32,
            };
            video_context.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst_rect));

            let bgra_desc = D3D11_TEXTURE2D_DESC {
                Width: src_w,
                Height: src_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut bgra_tex_opt: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&bgra_desc, None, Some(&mut bgra_tex_opt))
                .map_err(|e| format!("BGRA doku oluşturulamadı: {e}"))?;
            let bgra_tex = bgra_tex_opt.unwrap();

            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut bgra_in_opt: Option<ID3D11VideoProcessorInputView> = None;
            video_device
                .CreateVideoProcessorInputView(&bgra_tex, &vp_enum, &in_view_desc, Some(&mut bgra_in_opt))
                .map_err(|e| format!("VideoProcessorInputView oluşturulamadı: {e}"))?;
            let bgra_in_view = bgra_in_opt.unwrap();

            // Allocate a small ring of 4 NV12 textures so Async Hardware MFTs never race on an in-flight surface
            let mut nv12_pool = Vec::with_capacity(4);
            let nv12_desc = D3D11_TEXTURE2D_DESC {
                Width: out_w,
                Height: out_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            for _ in 0..4 {
                let mut nv12_opt: Option<ID3D11Texture2D> = None;
                device
                    .CreateTexture2D(&nv12_desc, None, Some(&mut nv12_opt))
                    .map_err(|e| format!("NV12 doku oluşturulamadı: {e}"))?;
                let nv12_tex = nv12_opt.unwrap();

                let mut out_view_opt: Option<ID3D11VideoProcessorOutputView> = None;
                video_device
                    .CreateVideoProcessorOutputView(
                        &nv12_tex,
                        &vp_enum,
                        &out_view_desc,
                        Some(&mut out_view_opt),
                    )
                    .map_err(|e| format!("VideoProcessorOutputView oluşturulamadı: {e}"))?;
                nv12_pool.push((nv12_tex, out_view_opt.unwrap()));
            }

            Ok(Self {
                device,
                context,
                device_manager,
                _video_device: video_device,
                video_context,
                _vp_enum: vp_enum,
                vp,
                bgra_tex,
                bgra_in_view,
                nv12_pool,
                pool_cursor: 0,
                staging_nv12: None,
                src_width: src_w,
                src_height: src_h,
                out_width: out_w,
                out_height: out_h,
            })
        }
    }

    pub fn convert_bgra_to_nv12(&mut self, frame_index: u32) -> Result<ID3D11Texture2D, String> {
        unsafe {
            let idx = self.pool_cursor % self.nv12_pool.len();
            self.pool_cursor = self.pool_cursor.wrapping_add(1);
            let (ref nv12_tex, ref out_view) = self.nv12_pool[idx];

            let stream = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(self.bgra_in_view.clone())),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            }];
            let res = self.video_context.VideoProcessorBlt(
                &self.vp,
                out_view,
                frame_index,
                &stream,
            );
            let _ = std::mem::ManuallyDrop::into_inner(std::ptr::read(&stream[0].pInputSurface));
            res.map_err(|e| format!("GPU BGRA->NV12 dönüşümü başarısız: {e}"))?;
            Ok(nv12_tex.clone())
        }
    }

    /// Staging CPU readback fallback if an encoder declined D3D11 surfaces.
    pub fn read_nv12_cpu_bytes(&mut self, nv12_tex: &ID3D11Texture2D) -> Result<Vec<u8>, String> {
        unsafe {
            if self.staging_nv12.is_none() {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: self.out_width,
                    Height: self.out_height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut stg_opt: Option<ID3D11Texture2D> = None;
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut stg_opt))
                    .map_err(|e| format!("{e}"))?;
                self.staging_nv12 = stg_opt;
            }
            let staging = self.staging_nv12.as_ref().unwrap();
            self.context.CopyResource(staging, nv12_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("NV12 staging Map başarısız: {e}"))?;

            let w = self.out_width as usize;
            let h = self.out_height as usize;
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData as *const u8;
            let mut out = vec![0u8; w * h * 3 / 2];
            for y in 0..h {
                std::ptr::copy_nonoverlapping(base.add(y * pitch), out.as_mut_ptr().add(y * w), w);
            }
            let uv_src = base.add(h * pitch);
            let uv_dst = out.as_mut_ptr().add(w * h);
            for y in 0..(h / 2) {
                std::ptr::copy_nonoverlapping(uv_src.add(y * pitch), uv_dst.add(y * w), w);
            }
            self.context.Unmap(staging, 0);
            Ok(out)
        }
    }
}

pub struct DesktopDuplicator {
    output1: IDXGIOutput1,
    device: ID3D11Device,
    dupl: Option<IDXGIOutputDuplication>,
    has_frame: bool,
    access_denied: bool,
}

impl DesktopDuplicator {
    pub fn new(device: &ID3D11Device, monitor: &MonitorInfo) -> Result<Self, String> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|e| format!("{e}"))?;
            let adapter = factory
                .EnumAdapters1(monitor.adapter_index)
                .map_err(|e| format!("{e}"))?;
            let output = adapter
                .EnumOutputs(monitor.output_index)
                .map_err(|e| format!("{e}"))?;
            let output1: IDXGIOutput1 = output.cast().map_err(|e| format!("{e}"))?;

            let mut inst = Self {
                output1,
                device: device.clone(),
                dupl: None,
                has_frame: false,
                access_denied: false,
            };
            let _ = inst.recreate();
            Ok(inst)
        }
    }

    pub fn is_access_denied(&self) -> bool {
        self.access_denied
    }

    fn recreate(&mut self) -> Result<(), String> {
        self.dupl = None;
        unsafe {
            match self.output1.DuplicateOutput(&self.device) {
                Ok(d) => {
                    self.dupl = Some(d);
                    self.access_denied = false;
                    Ok(())
                }
                Err(e) if e.code() == E_ACCESSDENIED => {
                    self.access_denied = true;
                    Err(format!("DXGI erişimi reddedildi: {e}"))
                }
                Err(e) => Err(format!("DuplicateOutput başarısız: {e}")),
            }
        }
    }

    /// Acquire the latest desktop frame into `dest_bgra`, returning `Ok(true)` if desktop is usable
    /// (reusing previous GPU texture on static-screen timeout), or `Err` on fatal access failure.
    pub fn acquire_into(
        &mut self,
        context: &ID3D11DeviceContext,
        dest_bgra: &ID3D11Texture2D,
        timeout_ms: u32,
    ) -> Result<bool, String> {
        if self.dupl.is_none() {
            if let Err(e) = self.recreate() {
                return Err(e);
            }
        }
        let Some(ref dupl) = self.dupl else {
            return Ok(false);
        };

        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource_opt = None;
            match dupl.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource_opt) {
                Ok(()) => {
                    if let Some(res) = resource_opt {
                        if let Ok(tex) = res.cast::<ID3D11Texture2D>() {
                            context.CopyResource(dest_bgra, &tex);
                            self.has_frame = true;
                        }
                    }
                    let _ = dupl.ReleaseFrame();
                    Ok(self.has_frame)
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(self.has_frame),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    self.dupl = None;
                    let _ = self.recreate();
                    Ok(self.has_frame)
                }
                Err(e) => {
                    if e.code() == E_ACCESSDENIED {
                        self.access_denied = true;
                    }
                    self.dupl = None;
                    Err(format!("AcquireNextFrame hatası: {e}"))
                }
            }
        }
    }
}

/// GPU synthetic animated frame generator used by `--smoke-test` and headless tests.
pub struct SyntheticGpuPattern {
    staging_bgra: ID3D11Texture2D,
    width: u32,
    height: u32,
    row_buf: Vec<u8>,
}

impl SyntheticGpuPattern {
    pub fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self, String> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
            };
            let mut tex_opt: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut tex_opt))
                .map_err(|e| format!("{e}"))?;
            Ok(Self {
                staging_bgra: tex_opt.unwrap(),
                width,
                height,
                row_buf: vec![0u8; width as usize * 4],
            })
        }
    }

    pub fn draw_into(
        &mut self,
        context: &ID3D11DeviceContext,
        dest_bgra: &ID3D11Texture2D,
        frame_idx: u32,
    ) -> Result<(), String> {
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&self.staging_bgra, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .map_err(|e| format!("{e}"))?;

            let b_base = ((frame_idx * 9) % 256) as u8;
            let g_base = ((frame_idx * 5) % 256) as u8;
            let r_base = ((frame_idx * 13) % 256) as u8;
            let bar_x = ((frame_idx * 16) % self.width.max(1)) as usize;

            for x in 0..self.width as usize {
                let off = x * 4;
                let in_bar = x >= bar_x && x < (bar_x + 48).min(self.width as usize);
                if in_bar {
                    self.row_buf[off] = 250;
                    self.row_buf[off + 1] = 220;
                    self.row_buf[off + 2] = 60;
                    self.row_buf[off + 3] = 255;
                } else {
                    self.row_buf[off] = b_base.wrapping_add((x % 64) as u8);
                    self.row_buf[off + 1] = g_base;
                    self.row_buf[off + 2] = r_base;
                    self.row_buf[off + 3] = 255;
                }
            }

            let pitch = mapped.RowPitch as usize;
            let dst = mapped.pData as *mut u8;
            let row_bytes = self.width as usize * 4;
            for y in 0..self.height as usize {
                std::ptr::copy_nonoverlapping(self.row_buf.as_ptr(), dst.add(y * pitch), row_bytes);
            }
            context.Unmap(&self.staging_bgra, 0);
            context.CopyResource(dest_bgra, &self.staging_bgra);
            Ok(())
        }
    }
}

/// Capture an instant PNG screenshot (DXGI primary with automatic GDI BitBlt / pattern fallback).
pub fn capture_screenshot_png(
    monitor: &MonitorInfo,
    region: Option<CaptureRegion>,
    out_path: &Path,
    allow_synthetic_fallback: bool,
) -> Result<(u32, u32), String> {
    let norm = region.and_then(|r| r.normalized(monitor.width, monitor.height));
    let (crop_l, crop_t, cap_w, cap_h) = match norm {
        Some(r) => (r.left, r.top, r.width, r.height),
        None => (0, 0, monitor.width.max(1), monitor.height.max(1)),
    };

    let rgba = if let Ok(px) = capture_bgra_dxgi_single(monitor, crop_l, crop_t, cap_w, cap_h) {
        bgra_to_rgba(&px)
    } else if let Ok(px) = capture_bgra_gdi(
        monitor.left + crop_l,
        monitor.top + crop_t,
        cap_w,
        cap_h,
    ) {
        bgra_to_rgba(&px)
    } else if allow_synthetic_fallback {
        let mut fallback = vec![0u8; cap_w as usize * cap_h as usize * 4];
        for (i, px) in fallback.chunks_exact_mut(4).enumerate() {
            px[0] = ((i % 255) as u8).saturating_add(20);
            px[1] = 110;
            px[2] = 200;
            px[3] = 255;
        }
        fallback
    } else {
        return Err("Ekran görüntüsü alınamadı (DXGI/GDI erişilemedi).".into());
    };

    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Klasör oluşturulamadı: {e}"))?;
    }
    let file = File::create(out_path).map_err(|e| format!("PNG dosyası oluşturulamadı: {e}"))?;
    let w = BufWriter::new(file);
    let mut enc = png::Encoder::new(w, cap_w, cap_h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc
        .write_header()
        .map_err(|e| format!("PNG başlığı yazılamadı: {e}"))?;
    writer
        .write_image_data(&rgba)
        .map_err(|e| format!("PNG verisi yazılamadı: {e}"))?;

    Ok((cap_w, cap_h))
}

fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(bgra.len());
    for px in bgra.chunks_exact(4) {
        rgba.push(px[2]);
        rgba.push(px[1]);
        rgba.push(px[0]);
        rgba.push(255);
    }
    rgba
}

fn capture_bgra_dxgi_single(
    monitor: &MonitorInfo,
    crop_l: i32,
    crop_t: i32,
    cap_w: u32,
    cap_h: u32,
) -> Result<Vec<u8>, String> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|e| format!("{e}"))?;
        let adapter1 = factory
            .EnumAdapters1(monitor.adapter_index)
            .map_err(|e| format!("{e}"))?;
        let adapter: IDXGIAdapter = adapter1.cast().map_err(|e| format!("{e}"))?;

        let mut dev_opt = None;
        let mut ctx_opt = None;
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev_opt),
            None,
            Some(&mut ctx_opt),
        )
        .map_err(|e| format!("{e}"))?;

        let device = dev_opt.unwrap();
        let context = ctx_opt.unwrap();
        let output = adapter
            .EnumOutputs(monitor.output_index)
            .map_err(|e| format!("{e}"))?;
        let output1: IDXGIOutput1 = output.cast().map_err(|e| format!("{e}"))?;
        let dupl = output1.DuplicateOutput(&device).map_err(|e| format!("{e}"))?;

        let stg_desc = D3D11_TEXTURE2D_DESC {
            Width: monitor.width,
            Height: monitor.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut stg_opt: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&stg_desc, None, Some(&mut stg_opt))
            .map_err(|e| format!("{e}"))?;
        let staging = stg_opt.unwrap();

        let mut got = false;
        for _ in 0..8 {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res_opt = None;
            match dupl.AcquireNextFrame(60, &mut info, &mut res_opt) {
                Ok(()) => {
                    if let Some(res) = res_opt {
                        if let Ok(tex) = res.cast::<ID3D11Texture2D>() {
                            context.CopyResource(&staging, &tex);
                            got = true;
                        }
                    }
                    let _ = dupl.ReleaseFrame();
                    if got {
                        break;
                    }
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
                Err(e) => return Err(format!("{e}")),
            }
        }
        if !got {
            return Err("DXGI kare yakalanamadı.".into());
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("{e}"))?;
        let pitch = mapped.RowPitch as usize;
        let base = mapped.pData as *const u8;
        let mut out = vec![0u8; cap_w as usize * cap_h as usize * 4];
        let row_bytes = cap_w as usize * 4;
        for y in 0..cap_h as usize {
            let src_y = crop_t as usize + y;
            let src_x_off = crop_l as usize * 4;
            std::ptr::copy_nonoverlapping(
                base.add(src_y * pitch + src_x_off),
                out.as_mut_ptr().add(y * row_bytes),
                row_bytes,
            );
        }
        context.Unmap(&staging, 0);
        Ok(out)
    }
}

fn capture_bgra_gdi(left: i32, top: i32, width: u32, height: u32) -> Result<Vec<u8>, String> {
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return Err("GetDC başarısız.".into());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bmp = CreateCompatibleBitmap(screen_dc, width as i32, height as i32);
        let old = SelectObject(mem_dc, bmp);

        let blit_ok = BitBlt(mem_dc, 0, 0, width as i32, height as i32, screen_dc, left, top, SRCCOPY);
        let mut out = vec![0u8; width as usize * height as usize * 4];
        let mut dib_ok = false;

        if blit_ok.is_ok() {
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let lines = GetDIBits(
                mem_dc,
                bmp,
                0,
                height,
                Some(out.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            dib_ok = lines > 0;
        }

        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);

        if dib_ok {
            Ok(out)
        } else {
            Err("GDI BitBlt başarısız.".into())
        }
    }
}
