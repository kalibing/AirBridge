//! GPU presentation of D3D11VA-decoded video.
//!
//! The decoder and this presenter share one D3D11 device, so a decoded picture
//! never leaves the GPU: it is copied out of the decoder's surface pool,
//! converted from YUV to RGB and scaled by shaders, and presented through a
//! flip-model swap chain on the display worker thread. The UI thread no longer
//! touches video pixels, so controls stay responsive while video plays.
//!
//! Any failure here is reported to the caller, which falls back to the CPU
//! (swscale + GDI) path for the rest of the session.
use crate::media::{Model, lock};
use ffmpeg_next as ff;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
    D3D_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::{Interface, PCSTR, s};

/// Layout of `AVD3D11VADeviceContext` (libavutil/hwcontext_d3d11va.h), unchanged
/// since it was introduced; declared here because the generated bindings may
/// not include that header.
#[repr(C)]
struct D3d11vaDeviceContext {
    device: *mut c_void,
    device_context: *mut c_void,
    video_device: *mut c_void,
    video_context: *mut c_void,
    lock: Option<unsafe extern "C" fn(*mut c_void)>,
    unlock: Option<unsafe extern "C" fn(*mut c_void)>,
    lock_ctx: *mut c_void,
}

/// The process-wide device shared by the decoder and the presenter.
pub struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// FFmpeg's `AVBufferRef` wrapping `device`; each decoder takes a new reference.
    ffmpeg: *mut ff::ffi::AVBufferRef,
}
// The D3D11 device is free-threaded; the immediate context is only used while
// holding FFmpeg's device lock (see `Gpu::locked`).
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

static GPU: OnceLock<Option<Gpu>> = OnceLock::new();

/// The shared device, created on first use. `None` when D3D11 is unavailable.
pub fn shared() -> Option<&'static Gpu> {
    GPU.get_or_init(|| match Gpu::create() {
        Ok(gpu) => {
            log::info!("GPU video presentation available");
            Some(gpu)
        }
        Err(error) => {
            log::warn!("GPU video presentation unavailable: {error}");
            None
        }
    })
    .as_ref()
}

impl Gpu {
    fn create() -> Result<Self, String> {
        unsafe {
            let mut device = None;
            let mut context = None;
            let levels = [
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ];
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                // VIDEO_SUPPORT for the decoder, BGRA_SUPPORT for GDI-compatible
                // back buffers (statistics overlay).
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
            let device: ID3D11Device = device.ok_or("no device")?;
            let context: ID3D11DeviceContext = context.ok_or("no context")?;
            // Hand FFmpeg its own reference to the device; it fills in the
            // video interfaces, enables multithread protection and installs
            // its default lock in av_hwdevice_ctx_init.
            let buffer =
                ff::ffi::av_hwdevice_ctx_alloc(ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA);
            if buffer.is_null() {
                return Err("av_hwdevice_ctx_alloc failed".into());
            }
            let hw = (*buffer).data as *mut ff::ffi::AVHWDeviceContext;
            let hwctx = (*hw).hwctx as *mut D3d11vaDeviceContext;
            (*hwctx).device = device.clone().into_raw();
            let result = ff::ffi::av_hwdevice_ctx_init(buffer);
            if result < 0 {
                let mut buffer = buffer;
                ff::ffi::av_buffer_unref(&mut buffer);
                return Err(format!("av_hwdevice_ctx_init: {}", ff::Error::from(result)));
            }
            if let Ok(dxgi) = device.cast::<IDXGIDevice1>() {
                // Queue at most one frame ahead of the display.
                let _ = dxgi.SetMaximumFrameLatency(1);
            }
            Ok(Self {
                device,
                context,
                ffmpeg: buffer,
            })
        }
    }

    /// A new reference to the shared device for `AVCodecContext::hw_device_ctx`.
    pub fn ffmpeg_device(&self) -> *mut ff::ffi::AVBufferRef {
        unsafe { ff::ffi::av_buffer_ref(self.ffmpeg) }
    }

    fn hwctx(&self) -> *mut D3d11vaDeviceContext {
        unsafe {
            let hw = (*self.ffmpeg).data as *mut ff::ffi::AVHWDeviceContext;
            (*hw).hwctx as *mut D3d11vaDeviceContext
        }
    }

    /// Run `f` while holding the lock FFmpeg uses for the immediate context.
    fn locked<T>(&self, f: impl FnOnce() -> T) -> T {
        let hwctx = self.hwctx();
        unsafe {
            if let Some(lock) = (*hwctx).lock {
                lock((*hwctx).lock_ctx);
            }
        }
        let result = f();
        unsafe {
            if let Some(unlock) = (*hwctx).unlock {
                unlock((*hwctx).lock_ctx);
            }
        }
        result
    }

    /// Whether `frame` was decoded on this device (and can be presented here).
    pub fn owns(&self, frame: &ff::frame::Video) -> bool {
        unsafe {
            let raw = frame.as_ptr();
            if (*raw).format != ff::ffi::AVPixelFormat::AV_PIX_FMT_D3D11 as i32
                || (*raw).hw_frames_ctx.is_null()
            {
                return false;
            }
            let frames = (*(*raw).hw_frames_ctx).data as *const ff::ffi::AVHWFramesContext;
            let device = (*frames).device_ctx;
            !device.is_null()
                && (*((*device).hwctx as *const D3d11vaDeviceContext)).device
                    == (*self.hwctx()).device
        }
    }
}

const SHADERS: &str = r#"
cbuffer Constants : register(b0) {
    float4 row0;
    float4 row1;
    float4 row2;
    float rotation;
    float bias;
    float2 padding;
};
struct Vertex { float4 position : SV_POSITION; float2 uv : TEXCOORD0; };
Vertex vs_main(uint id : SV_VertexID) {
    float2 t = float2(id & 1, id >> 1);
    Vertex o;
    o.position = float4(t.x * 2 - 1, 1 - t.y * 2, 0, 1);
    float2 uv = t;
    // Clockwise rotation of the picture, matching the CPU path.
    if (rotation > 2.5) uv = float2(1 - t.y, t.x);
    else if (rotation > 1.5) uv = 1 - t;
    else if (rotation > 0.5) uv = float2(t.y, 1 - t.x);
    o.uv = uv;
    return o;
}
Texture2D<float> luma : register(t0);
Texture2D<float2> chroma : register(t1);
SamplerState sampler0 : register(s0);
float4 ps_yuv(Vertex i) : SV_Target {
    float3 yuv = float3(luma.Sample(sampler0, i.uv), chroma.Sample(sampler0, i.uv));
    float3 rgb = float3(dot(row0.xyz, yuv) + row0.w,
                        dot(row1.xyz, yuv) + row1.w,
                        dot(row2.xyz, yuv) + row2.w);
    return float4(saturate(rgb), 1);
}
Texture2D picture : register(t0);
float4 ps_present(Vertex i) : SV_Target {
    return picture.SampleBias(sampler0, i.uv, bias);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Constants {
    rows: [[f32; 4]; 3],
    rotation: f32,
    bias: f32,
    padding: [f32; 2],
}

/// YUV → RGB matrix rows (with offsets in `w`) for a colour space and range.
/// `space` is the swscale coefficient id produced by `video_display::color_details`.
fn yuv_matrix(space: i32, full: bool) -> [[f32; 4]; 3] {
    let (kr, kb) = if space == ff::ffi::SWS_CS_ITU709 as i32 {
        (0.2126, 0.0722)
    } else if space == ff::ffi::SWS_CS_BT2020 as i32 {
        (0.2627, 0.0593)
    } else {
        (0.299, 0.114)
    };
    let kg = 1.0 - kr - kb;
    // Scale and offset that bring the stored range to Y in [0, 1], C in [-0.5, 0.5].
    let (ys, yo, cs) = if full {
        (1.0, 0.0, 1.0)
    } else {
        (255.0 / 219.0, 16.0 / 255.0, 255.0 / 224.0)
    };
    let co = 128.0 / 255.0;
    // RGB = M * (ys*(Y-yo), cs*(Cb-co), cs*(Cr-co))
    let m = [
        [1.0, 0.0, 2.0 * (1.0 - kr)],
        [
            1.0,
            -2.0 * kb * (1.0 - kb) / kg,
            -2.0 * kr * (1.0 - kr) / kg,
        ],
        [1.0, 2.0 * (1.0 - kb), 0.0],
    ];
    m.map(|r: [f64; 3]| {
        let a = r[0] * ys;
        let b = r[1] * cs;
        let c = r[2] * cs;
        [
            a as f32,
            b as f32,
            c as f32,
            (-(a * yo) - (b + c) * co) as f32,
        ]
    })
}

/// Per-picture options read from the model by the display worker.
pub struct Options {
    pub color: (i32, bool),
    pub rotation: u32,
    pub smooth: bool,
    pub unfiltered: bool,
    pub stats: bool,
}

struct Source {
    texture: ID3D11Texture2D,
    luma: ID3D11ShaderResourceView,
    chroma: ID3D11ShaderResourceView,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
}
struct Rgb {
    target: ID3D11RenderTargetView,
    view: ID3D11ShaderResourceView,
    width: u32,
    height: u32,
}
struct Chain {
    swap: IDXGISwapChain1,
    target: ID3D11RenderTargetView,
    width: u32,
    height: u32,
    gdi: bool,
}

/// Owned by one display worker thread; presents into the video child window.
pub struct Presenter {
    gpu: &'static Gpu,
    hwnd: HWND,
    vs: ID3D11VertexShader,
    ps_yuv: ID3D11PixelShader,
    ps_present: ID3D11PixelShader,
    linear: ID3D11SamplerState,
    point: ID3D11SamplerState,
    constants: ID3D11Buffer,
    source: Option<Source>,
    rgb: Option<Rgb>,
    chain: Option<Chain>,
    last: Option<Options>,
    model: Arc<Mutex<Model>>,
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>, String> {
    unsafe {
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        let result = D3DCompile(
            SHADERS.as_ptr().cast(),
            SHADERS.len(),
            s!("airbridge-video"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        );
        if let Err(error) = result {
            let detail = errors
                .map(|b| {
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        b.GetBufferPointer() as *const u8,
                        b.GetBufferSize(),
                    ))
                    .into_owned()
                })
                .unwrap_or_default();
            return Err(format!("shader compile: {error} {detail}"));
        }
        let code = code.ok_or("shader compile produced no code")?;
        Ok(std::slice::from_raw_parts(code.GetBufferPointer() as *const u8, code.GetBufferSize())
            .to_vec())
    }
}

fn sampler(device: &ID3D11Device, filter: D3D11_FILTER) -> Result<ID3D11SamplerState, String> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: filter,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let mut state = None;
    unsafe { device.CreateSamplerState(&desc, Some(&mut state)) }
        .map_err(|e| format!("CreateSamplerState: {e}"))?;
    state.ok_or_else(|| "no sampler".into())
}

impl Presenter {
    pub fn new(gpu: &'static Gpu, hwnd: *mut c_void, model: Arc<Mutex<Model>>) -> Result<Self, String> {
        let device = &gpu.device;
        let vs_code = compile(s!("vs_main"), s!("vs_4_0"))?;
        let yuv_code = compile(s!("ps_yuv"), s!("ps_4_0"))?;
        let present_code = compile(s!("ps_present"), s!("ps_4_0"))?;
        unsafe {
            let mut vs = None;
            device
                .CreateVertexShader(&vs_code, None, Some(&mut vs))
                .map_err(|e| format!("CreateVertexShader: {e}"))?;
            let mut ps_yuv = None;
            device
                .CreatePixelShader(&yuv_code, None, Some(&mut ps_yuv))
                .map_err(|e| format!("CreatePixelShader: {e}"))?;
            let mut ps_present = None;
            device
                .CreatePixelShader(&present_code, None, Some(&mut ps_present))
                .map_err(|e| format!("CreatePixelShader: {e}"))?;
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Constants>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut constants = None;
            device
                .CreateBuffer(&desc, None, Some(&mut constants))
                .map_err(|e| format!("CreateBuffer: {e}"))?;
            Ok(Self {
                gpu,
                hwnd: HWND(hwnd),
                vs: vs.ok_or("no vertex shader")?,
                ps_yuv: ps_yuv.ok_or("no pixel shader")?,
                ps_present: ps_present.ok_or("no pixel shader")?,
                linear: sampler(device, D3D11_FILTER_MIN_MAG_MIP_LINEAR)?,
                point: sampler(device, D3D11_FILTER_MIN_MAG_MIP_POINT)?,
                constants: constants.ok_or("no constant buffer")?,
                source: None,
                rgb: None,
                chain: None,
                last: None,
                model,
            })
        }
    }

    /// Convert and present a D3D11 frame decoded on the shared device.
    pub fn render(&mut self, frame: &ff::frame::Video, options: Options) -> Result<(), String> {
        let gpu = self.gpu;
        gpu.locked(|| unsafe {
            let raw = frame.as_ptr();
            let texture = (*raw).data[0] as *mut c_void;
            let index = (*raw).data[1] as usize as u32;
            let texture = ID3D11Texture2D::from_raw_borrowed(&texture)
                .ok_or("frame without texture")?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            // Copy whole chroma pairs only; NV12/P010 sizes must be even.
            let width = frame.width() & !1;
            let height = frame.height() & !1;
            self.prepare_source(desc.Format, width, height)?;
            let source = self.source.as_ref().unwrap();
            let region = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: width,
                bottom: height,
                back: 1,
            };
            gpu.context.CopySubresourceRegion(
                &source.texture,
                0,
                0,
                0,
                0,
                texture,
                index,
                Some(&region),
            );
            self.convert(&options)?;
            self.present(&options)
        })?;
        self.last = Some(options);
        Ok(())
    }

    /// Present the last picture again, e.g. after the window was resized.
    pub fn redraw(&mut self) -> Result<(), String> {
        let Some(options) = self.last.take() else {
            return Ok(());
        };
        let options = {
            let m = lock(&self.model);
            Options {
                rotation: m.rotation,
                smooth: m.smooth_scaling,
                unfiltered: m.unfiltered_scaling,
                stats: m.show_stats,
                ..options
            }
        };
        let gpu = self.gpu;
        let result = gpu.locked(|| self.present(&options));
        self.last = Some(options);
        result
    }

    fn prepare_source(&mut self, format: DXGI_FORMAT, width: u32, height: u32) -> Result<(), String> {
        if self
            .source
            .as_ref()
            .is_some_and(|s| s.format == format && s.width == width && s.height == height)
        {
            return Ok(());
        }
        self.source = None;
        let (luma_format, chroma_format) = match format {
            DXGI_FORMAT_NV12 => (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM),
            DXGI_FORMAT_P010 | DXGI_FORMAT_P016 => (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM),
            other => return Err(format!("unsupported decoder surface format {}", other.0)),
        };
        let device = &self.gpu.device;
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let mut texture = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(|e| format!("CreateTexture2D source: {e}"))?;
            let texture: ID3D11Texture2D = texture.ok_or("no source texture")?;
            let view = |format: DXGI_FORMAT| -> Result<ID3D11ShaderResourceView, String> {
                let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_SRV {
                            MostDetailedMip: 0,
                            MipLevels: 1,
                        },
                    },
                };
                let mut view = None;
                device
                    .CreateShaderResourceView(&texture, Some(&desc), Some(&mut view))
                    .map_err(|e| format!("CreateShaderResourceView: {e}"))?;
                view.ok_or_else(|| "no view".into())
            };
            let luma = view(luma_format)?;
            let chroma = view(chroma_format)?;
            log::info!(
                "GPU video source {width}x{height} format={}",
                if format == DXGI_FORMAT_NV12 { "NV12" } else { "P010" }
            );
            self.source = Some(Source {
                texture,
                luma,
                chroma,
                format,
                width,
                height,
            });
        }
        Ok(())
    }

    /// YUV → RGB at the picture's own size into a mipmapped texture, so the
    /// final scale can sample a suitably filtered level without aliasing.
    fn convert(&mut self, options: &Options) -> Result<(), String> {
        let source = self.source.as_ref().unwrap();
        let (width, height) = (source.width, source.height);
        if self
            .rgb
            .as_ref()
            .is_none_or(|r| r.width != width || r.height != height)
        {
            self.rgb = None;
            let device = &self.gpu.device;
            unsafe {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 0,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                    MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
                    ..Default::default()
                };
                let mut texture = None;
                device
                    .CreateTexture2D(&desc, None, Some(&mut texture))
                    .map_err(|e| format!("CreateTexture2D rgb: {e}"))?;
                let texture: ID3D11Texture2D = texture.ok_or("no rgb texture")?;
                let mut target = None;
                device
                    .CreateRenderTargetView(&texture, None, Some(&mut target))
                    .map_err(|e| format!("CreateRenderTargetView rgb: {e}"))?;
                let mut view = None;
                device
                    .CreateShaderResourceView(&texture, None, Some(&mut view))
                    .map_err(|e| format!("CreateShaderResourceView rgb: {e}"))?;
                self.rgb = Some(Rgb {
                    target: target.ok_or("no rgb target")?,
                    view: view.ok_or("no rgb view")?,
                    width,
                    height,
                });
            }
        }
        let rgb = self.rgb.as_ref().unwrap();
        let context = &self.gpu.context;
        let constants = Constants {
            rows: yuv_matrix(options.color.0, options.color.1),
            ..Default::default()
        };
        unsafe {
            context.UpdateSubresource(
                &self.constants,
                0,
                None,
                (&constants as *const Constants).cast(),
                0,
                0,
            );
            context.OMSetRenderTargets(Some(&[Some(rgb.target.clone())]), None);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: width as f32,
                Height: height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            context.IASetInputLayout(None);
            context.VSSetShader(&self.vs, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetShader(&self.ps_yuv, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.linear.clone())]));
            context.PSSetShaderResources(
                0,
                Some(&[Some(source.luma.clone()), Some(source.chroma.clone())]),
            );
            context.Draw(4, 0);
            // Unbind before the texture is read back as a shader resource.
            context.PSSetShaderResources(0, Some(&[None, None]));
            context.OMSetRenderTargets(None, None);
            context.GenerateMips(&rgb.view);
        }
        Ok(())
    }

    fn prepare_chain(&mut self) -> Result<(), String> {
        let mut client = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut client);
        }
        let width = client.right.max(1) as u32;
        let height = client.bottom.max(1) as u32;
        if let Some(chain) = &self.chain {
            if chain.width == width && chain.height == height {
                return Ok(());
            }
        }
        let device = &self.gpu.device;
        unsafe {
            if let Some(chain) = self.chain.take() {
                let Chain { swap, target, gdi, .. } = chain;
                drop(target);
                self.gpu.context.OMSetRenderTargets(None, None);
                self.gpu.context.Flush();
                let flags = if gdi {
                    DXGI_SWAP_CHAIN_FLAG_GDI_COMPATIBLE
                } else {
                    DXGI_SWAP_CHAIN_FLAG(0)
                };
                swap.ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, flags)
                    .map_err(|e| format!("ResizeBuffers: {e}"))?;
                let target = Self::back_buffer_target(device, &swap)?;
                self.chain = Some(Chain {
                    swap,
                    target,
                    width,
                    height,
                    gdi,
                });
                return Ok(());
            }
            let factory: IDXGIFactory2 = device
                .cast::<IDXGIDevice>()
                .and_then(|d| d.GetAdapter())
                .and_then(|a| a.GetParent())
                .map_err(|e| format!("DXGI factory: {e}"))?;
            let mut desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: DXGI_SWAP_CHAIN_FLAG_GDI_COMPATIBLE.0 as u32,
                ..Default::default()
            };
            // GDI compatibility lets the statistics overlay reuse the GDI drawing
            // code; retry without it on drivers that refuse the combination.
            let (swap, gdi) = match factory.CreateSwapChainForHwnd(device, self.hwnd, &desc, None, None) {
                Ok(swap) => (swap, true),
                Err(error) => {
                    log::warn!("GDI-compatible swap chain unavailable ({error}); statistics overlay disabled");
                    desc.Flags = 0;
                    let swap = factory
                        .CreateSwapChainForHwnd(device, self.hwnd, &desc, None, None)
                        .map_err(|e| format!("CreateSwapChainForHwnd: {e}"))?;
                    (swap, false)
                }
            };
            // The parent window handles fullscreen itself; keep DXGI out of Alt+Enter.
            let _ = factory.MakeWindowAssociation(self.hwnd, DXGI_MWA_NO_ALT_ENTER);
            let target = Self::back_buffer_target(device, &swap)?;
            self.chain = Some(Chain {
                swap,
                target,
                width,
                height,
                gdi,
            });
        }
        Ok(())
    }

    fn back_buffer_target(
        device: &ID3D11Device,
        swap: &IDXGISwapChain1,
    ) -> Result<ID3D11RenderTargetView, String> {
        unsafe {
            let buffer: ID3D11Texture2D = swap.GetBuffer(0).map_err(|e| format!("GetBuffer: {e}"))?;
            let mut target = None;
            device
                .CreateRenderTargetView(&buffer, None, Some(&mut target))
                .map_err(|e| format!("CreateRenderTargetView: {e}"))?;
            target.ok_or_else(|| "no back buffer target".into())
        }
    }

    /// Scale the converted picture into the window, letterboxed, and present.
    fn present(&mut self, options: &Options) -> Result<(), String> {
        self.prepare_chain()?;
        let Some(rgb) = self.rgb.as_ref() else {
            return Ok(());
        };
        let chain = self.chain.as_ref().unwrap();
        let rotated = options.rotation == 90 || options.rotation == 270;
        let (pw, ph) = if rotated {
            (rgb.height as f32, rgb.width as f32)
        } else {
            (rgb.width as f32, rgb.height as f32)
        };
        let (cw, ch) = (chain.width as f32, chain.height as f32);
        let scale = (cw / pw).min(ch / ph);
        let (dw, dh) = ((pw * scale).round(), (ph * scale).round());
        let constants = Constants {
            rotation: (options.rotation / 90 % 4) as f32,
            // Mip bias: nearest keeps the full-size level; the sharp filter leans
            // towards the more detailed level, the smooth one blends normally.
            bias: if options.unfiltered {
                -16.0
            } else if options.smooth {
                0.0
            } else {
                -0.5
            },
            ..Default::default()
        };
        let context = &self.gpu.context;
        unsafe {
            context.UpdateSubresource(
                &self.constants,
                0,
                None,
                (&constants as *const Constants).cast(),
                0,
                0,
            );
            context.OMSetRenderTargets(Some(&[Some(chain.target.clone())]), None);
            context.ClearRenderTargetView(&chain.target, &[12.0 / 255.0, 12.0 / 255.0, 14.0 / 255.0, 1.0]);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: ((cw - dw) / 2.0).floor(),
                TopLeftY: ((ch - dh) / 2.0).floor(),
                Width: dw,
                Height: dh,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            context.IASetInputLayout(None);
            context.VSSetShader(&self.vs, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetShader(&self.ps_present, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetSamplers(
                0,
                Some(&[Some(if options.unfiltered {
                    self.point.clone()
                } else {
                    self.linear.clone()
                })]),
            );
            context.PSSetShaderResources(0, Some(&[Some(rgb.view.clone())]));
            context.Draw(4, 0);
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);
            if options.stats && chain.gdi {
                if let Ok(surface) = chain.swap.GetBuffer::<IDXGISurface1>(0) {
                    if let Ok(dc) = surface.GetDC(false) {
                        crate::ui::draw_stats(dc.0 as _, 0, &self.model);
                        let _ = surface.ReleaseDC(None);
                    }
                }
            }
            chain
                .swap
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .map_err(|e| format!("Present: {e}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limited_bt709_maps_black_and_white() {
        let m = yuv_matrix(ff::ffi::SWS_CS_ITU709 as i32, false);
        let apply = |y: f32, c: f32| -> [f32; 3] {
            [0, 1, 2].map(|i| m[i][0] * y + m[i][1] * c + m[i][2] * c + m[i][3])
        };
        let black = apply(16.0 / 255.0, 128.0 / 255.0);
        let white = apply(235.0 / 255.0, 128.0 / 255.0);
        for v in black {
            assert!(v.abs() < 1e-4, "black {black:?}");
        }
        for v in white {
            assert!((v - 1.0).abs() < 1e-4, "white {white:?}");
        }
    }
}
