//! Direct3D 11 painter: one device, one flip-model swap chain per window with a
//! frame-latency waitable, so waiting for the display sleeps instead of spinning.
//!
//! Colours match egui_glow: textures and vertex colours are premultiplied sRGB,
//! blended in gamma space into a non-sRGB target, with the same kind of dithering
//! so gradients do not band.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::epaint::{ImageDelta, Primitive, Vertex};
use egui::{ClippedPrimitive, TextureFilter, TextureId};
use windows::Win32::Foundation::{
    CloseHandle, DXGI_STATUS_OCCLUDED, HANDLE, HMODULE, HWND, RECT, WAIT_OBJECT_0,
};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::WaitForSingleObjectEx;
use windows::core::{Interface, PCSTR, s};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::animate::{BUFFERS, PartialSwitch};
use crate::batch;
use crate::geometry::{AtlasCopy, disjoint, image_from_rows, scissor, upload};
use crate::mode::{Losses, PresentMode, frame_latency};
use crate::painter::{Painted, Painter, Partial};
use crate::recovery::{Driver, FrameLatency, HardwareRetry, Recovery};
use crate::schedule::MAX_SYNC_INTERVAL;

const SHADER: &str = include_str!("shader.hlsl");

// The input layout below depends on this.
const _: () = assert!(size_of::<Vertex>() == 20);

const SWAP_FLAGS: DXGI_SWAP_CHAIN_FLAG = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
/// Longest wait for the display, so a stalled compositor cannot hang the UI.
const WAIT_MS: u32 = 100;

thread_local! {
    /// The adapter of this thread's device and the bytes of its swap chains,
    /// for [`memory`]. Both are used from the UI thread only.
    static ADAPTER: RefCell<Option<IDXGIAdapter3>> = const { RefCell::new(None) };
    static SWAPCHAINS: Cell<u64> = const { Cell::new(0) };
}

fn buffer_bytes([width, height]: [u32; 2]) -> u64 {
    u64::from(BUFFERS) * u64::from(width) * u64::from(height) * 4
}

pub fn memory() -> Option<crate::GpuMemory> {
    ADAPTER.with_borrow(|adapter| {
        let adapter = adapter.as_ref()?;
        let usage = |group| {
            let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            // SAFETY: a live adapter and a writable out-parameter.
            unsafe { adapter.QueryVideoMemoryInfo(0, group, &mut info) }
                .map_or(0, |()| info.CurrentUsage)
        };
        Some(crate::GpuMemory {
            local: usage(DXGI_MEMORY_SEGMENT_GROUP_LOCAL),
            non_local: usage(DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL),
            swapchain: SWAPCHAINS.get(),
        })
    })
}

fn err(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

fn create_device(driver: Driver) -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let driver_type = match driver {
        Driver::Hardware => D3D_DRIVER_TYPE_HARDWARE,
        Driver::Warp => D3D_DRIVER_TYPE_WARP,
    };
    let (mut device, mut context) = (None, None);
    // SAFETY: null adapter and module with a hardware or WARP driver type is the
    // documented form; the out-parameters are valid Options.
    unsafe {
        D3D11CreateDevice(
            None,
            driver_type,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(err("create device"))?;
    Ok((device.ok_or("no device")?, context.ok_or("no context")?))
}

/// Whether any device can be created.
pub fn probe() -> Result<(), String> {
    create_device(Driver::Hardware).or_else(|_| create_device(Driver::Warp)).map(drop)
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>, String> {
    let mut code = None;
    // SAFETY: pointer and length describe SHADER; entry and target are
    // NUL-terminated literals.
    unsafe {
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            None,
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            None,
        )
    }
    .map_err(err("shader compile"))?;
    let code = code.ok_or("shader compile returned nothing")?;
    // SAFETY: the blob owns `GetBufferSize` bytes at `GetBufferPointer`, and it
    // outlives the slice, which is copied before the blob is dropped.
    let bytes = unsafe {
        std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
    };
    Ok(bytes.to_vec())
}

/// The font atlas shader. `YTM_BREAK_TEXT_SHADER=1` asks for an entry point
/// that does not exist, to try the fallback on a real machine.
fn text_shader(device: &ID3D11Device) -> Result<ID3D11PixelShader, String> {
    let entry = if std::env::var_os("YTM_BREAK_TEXT_SHADER").is_some() {
        s!("ps_missing")
    } else {
        s!("ps_text")
    };
    let code = compile(entry, s!("ps_4_0"))?;
    let mut shader = None;
    // SAFETY: bytecode valid for the call, out-parameter a valid Option.
    unsafe { device.CreatePixelShader(&code, None, Some(&mut shader)) }.map_err(err("ps_text"))?;
    shader.ok_or_else(|| "ps_text".to_string())
}

/// Whether [`text_shader`] can be made here, before the fonts are installed.
pub fn probe_text_shader() -> Result<(), String> {
    let (device, _) = create_device(Driver::Hardware).or_else(|_| create_device(Driver::Warp))?;
    text_shader(&device).map(drop)
}

struct Texture {
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    size: [u32; 2],
    nearest: bool,
}

/// Everything that dies with the device.
struct Device {
    driver: Driver,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    /// For the font atlas, when text correction is on. `None` if it could not
    /// be made: the atlas is then drawn with `ps`.
    ps_text: Option<ID3D11PixelShader>,
    layout: ID3D11InputLayout,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    linear: ID3D11SamplerState,
    nearest: ID3D11SamplerState,
    constants: ID3D11Buffer,
    vertices: Option<(ID3D11Buffer, usize)>,
    indices: Option<(ID3D11Buffer, usize)>,
    textures: HashMap<TextureId, Texture>,
}

impl Device {
    fn new(driver: Driver) -> Result<Self, String> {
        let (device, context) = create_device(driver)?;
        // SAFETY: COM queries on a live device.
        let adapter = unsafe {
            device
                .cast::<IDXGIDevice>()
                .and_then(|dxgi| dxgi.GetAdapter())
                .and_then(|adapter| adapter.cast::<IDXGIAdapter3>())
        };
        ADAPTER.set(adapter.ok());
        let vs_code = compile(s!("vs"), s!("vs_4_0"))?;
        let ps_code = compile(s!("ps"), s!("ps_4_0"))?;
        let element = |name, format, offset| D3D11_INPUT_ELEMENT_DESC {
            SemanticName: name,
            SemanticIndex: 0,
            Format: format,
            InputSlot: 0,
            AlignedByteOffset: offset,
            InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        };
        // egui's Vertex is repr(C): pos [f32; 2], uv [f32; 2], color [u8; 4].
        let elements = [
            element(s!("POSITION"), DXGI_FORMAT_R32G32_FLOAT, 0),
            element(s!("TEXCOORD"), DXGI_FORMAT_R32G32_FLOAT, 8),
            element(s!("COLOR"), DXGI_FORMAT_R8G8B8A8_UNORM, 16),
        ];
        let mut blend_desc = D3D11_BLEND_DESC::default();
        blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let sampler = |filter| -> Result<ID3D11SamplerState, String> {
            let desc = D3D11_SAMPLER_DESC {
                Filter: filter,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: D3D11_FLOAT32_MAX,
                ..Default::default()
            };
            let mut out = None;
            // SAFETY: complete description and a valid out-parameter.
            unsafe { device.CreateSamplerState(&desc, Some(&mut out)) }.map_err(err("sampler"))?;
            out.ok_or_else(|| "sampler".to_string())
        };
        let linear = sampler(D3D11_FILTER_MIN_MAG_MIP_LINEAR)?;
        let nearest = sampler(D3D11_FILTER_MIN_MAG_MIP_POINT)?;
        let (mut vs, mut ps, mut layout, mut blend, mut raster, mut constants) =
            (None, None, None, None, None, None);
        // SAFETY: descriptions and bytecode are valid for the duration of each
        // call and every out-parameter is a valid Option.
        unsafe {
            device.CreateVertexShader(&vs_code, None, Some(&mut vs)).map_err(err("vs"))?;
            device.CreatePixelShader(&ps_code, None, Some(&mut ps)).map_err(err("ps"))?;
            device
                .CreateInputLayout(&elements, &vs_code, Some(&mut layout))
                .map_err(err("layout"))?;
            device.CreateBlendState(&blend_desc, Some(&mut blend)).map_err(err("blend"))?;
            device
                .CreateRasterizerState(
                    &D3D11_RASTERIZER_DESC {
                        FillMode: D3D11_FILL_SOLID,
                        CullMode: D3D11_CULL_NONE,
                        ScissorEnable: true.into(),
                        DepthClipEnable: true.into(),
                        ..Default::default()
                    },
                    Some(&mut raster),
                )
                .map_err(err("raster"))?;
            device
                .CreateBuffer(
                    &D3D11_BUFFER_DESC {
                        ByteWidth: 16,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut constants),
                )
                .map_err(err("constants"))?;
        }
        // Not worth losing the renderer over.
        let ps_text = crate::text_curve::or_plain(text_shader(&device));
        if ps_text.is_none() {
            crate::set_text_correction(false);
        }
        Ok(Self {
            driver,
            vs: vs.ok_or("vs")?,
            ps: ps.ok_or("ps")?,
            ps_text,
            layout: layout.ok_or("layout")?,
            blend: blend.ok_or("blend")?,
            raster: raster.ok_or("raster")?,
            linear,
            nearest,
            constants: constants.ok_or("constants")?,
            device,
            context,
            vertices: None,
            indices: None,
            textures: HashMap::new(),
        })
    }

    fn set_texture(&mut self, id: TextureId, delta: &ImageDelta) -> Result<(), String> {
        let Some(up) = upload(delta, self.textures.get(&id).map(|t| t.size)) else {
            return Ok(());
        };
        if up.create {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: up.size[0],
                Height: up.size[1],
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let (mut texture, mut view) = (None, None);
            // SAFETY: complete description without initial data.
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
                .map_err(err("texture"))?;
            let texture: ID3D11Texture2D = texture.ok_or("texture")?;
            // SAFETY: the texture was just created as a shader resource.
            unsafe { self.device.CreateShaderResourceView(&texture, None, Some(&mut view)) }
                .map_err(err("view"))?;
            let nearest = delta.options.magnification == TextureFilter::Nearest;
            let view = view.ok_or("view")?;
            self.textures.insert(id, Texture { texture, view, size: up.size, nearest });
        }
        if let Some(t) = self.textures.get(&id) {
            let [x, y] = up.origin;
            let [w, h] = up.size;
            let region =
                D3D11_BOX { left: x, top: y, front: 0, right: x + w, bottom: y + h, back: 1 };
            // SAFETY: `upload` checked that `pixels` holds exactly w*h RGBA
            // pixels and that the box lies inside the texture.
            unsafe {
                self.context.UpdateSubresource(
                    &t.texture,
                    0,
                    Some(&region),
                    up.pixels.as_ptr().cast(),
                    w * 4,
                    0,
                );
            }
        }
        Ok(())
    }

    /// Copies `data` into a dynamic buffer, growing it when needed.
    fn fill<T: Copy>(
        &self,
        slot: &mut Option<(ID3D11Buffer, usize)>,
        data: &[T],
        bind: D3D11_BIND_FLAG,
    ) -> Result<ID3D11Buffer, String> {
        let bytes = size_of_val(data);
        if slot.as_ref().is_none_or(|(_, capacity)| *capacity < bytes) {
            let capacity = bytes.next_power_of_two().max(4096);
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: u32::try_from(capacity).map_err(|_| "mesh too large")?,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: bind.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut buffer = None;
            // SAFETY: complete description without initial data.
            unsafe { self.device.CreateBuffer(&desc, None, Some(&mut buffer)) }
                .map_err(err("buffer"))?;
            *slot = Some((buffer.ok_or("buffer")?, capacity));
        }
        let buffer = slot.as_ref().ok_or("buffer")?.0.clone();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: the buffer is dynamic and at least `bytes` long, so the copy
        // into the discarded mapping stays inside it; it is unmapped at once.
        unsafe {
            self.context
                .Map(&buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .map_err(err("map"))?;
            std::ptr::copy_nonoverlapping(data.as_ptr().cast::<u8>(), mapped.pData.cast(), bytes);
            self.context.Unmap(&buffer, 0);
        }
        Ok(buffer)
    }
}

// `--present=composition`: Windows does not give a premultiplied composition
// swap chain the screen directly (independent flip), which is what NVIDIA's
// overlay is reported to look for. The picture is the same; the desktop
// compositor always blends it.

/// What keeps a composition swap chain on its window; released with it.
struct Composition {
    _device: IDCompositionDevice,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
}

/// A swap chain like `desc` shown by a visual beneath the window's children.
fn composed(
    factory: &IDXGIFactory2,
    device: &ID3D11Device,
    hwnd: HWND,
    desc: &DXGI_SWAP_CHAIN_DESC1,
) -> windows::core::Result<(IDXGISwapChain1, Composition)> {
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        // The only scaling composition chains take.
        Scaling: DXGI_SCALING_STRETCH,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        ..*desc
    };
    // SAFETY: a live device and window, complete descriptions, and every object
    // is kept for as long as the swap chain.
    unsafe {
        let chain = factory.CreateSwapChainForComposition(device, &desc, None)?;
        let composition: IDCompositionDevice =
            DCompositionCreateDevice(&device.cast::<IDXGIDevice>()?)?;
        let target = composition.CreateTargetForHwnd(hwnd, false)?;
        let visual = composition.CreateVisual()?;
        visual.SetContent(&chain)?;
        target.SetRoot(&visual)?;
        composition.Commit()?;
        let kept = Composition { _device: composition, _target: target, _visual: visual };
        Ok((chain, kept))
    }
}

pub struct Surface {
    /// `None` when presenting onto the window itself.
    _composition: Option<Composition>,
    hwnd: HWND,
    swapchain: IDXGISwapChain2,
    waitable: HANDLE,
    latency: FrameLatency,
    target: Option<ID3D11RenderTargetView>,
    size: [u32; 2],
    /// What the drawn frame changed, when not all of it.
    dirty: Vec<RECT>,
    /// The chain keeps its buffers (flip sequential).
    keeps: bool,
    /// Combined static vertex buffer, cached across partial ticks.
    batch_vertices: Option<(ID3D11Buffer, usize)>,
    /// Combined static index buffer, cached across partial ticks.
    batch_indices: Option<(ID3D11Buffer, usize)>,
    /// Cooked items of the cached static batch; `None` after a full frame.
    /// Partial ticks of one animation reuse it, so `changed` must stay the
    /// same list until a full frame invalidates it.
    batch_items: Option<Vec<batch::Item>>,
}

impl Drop for Surface {
    fn drop(&mut self) {
        SWAPCHAINS.set(SWAPCHAINS.get().saturating_sub(buffer_bytes(self.size)));
        if !self.waitable.is_invalid() {
            // SAFETY: the handle came from GetFrameLatencyWaitableObject and is
            // owned by this surface alone.
            let _ = unsafe { CloseHandle(self.waitable) };
        }
    }
}

pub struct D3d11 {
    device: Option<Device>,
    atlas: AtlasCopy,
    recovery: Recovery,
    partial: PartialSwitch,
    mode: PresentMode,
    latency: u32,
    losses: Losses,
    /// The next recovery is a return to the GPU, not a loss.
    returning: bool,
    hardware: HardwareRetry,
}

impl D3d11 {
    pub fn new(graphics: Option<&str>) -> Result<Self, String> {
        let (mode, from) = PresentMode::choose(
            std::env::args_os().map(|a| a.to_string_lossy().into_owned()),
            graphics,
        );
        let device = match mode {
            PresentMode::Warp => Device::new(Driver::Warp),
            _ => Device::new(Driver::Hardware).or_else(|_| Device::new(Driver::Warp)),
        }?;
        let latency = frame_latency(std::env::args_os().map(|a| a.to_string_lossy().into_owned()));
        ytm_os::diag::info(&format!(
            "d3d11: present mode={} ({from}) frame_latency={latency}",
            mode.name()
        ));
        Ok(Self {
            mode,
            latency,
            losses: Losses::default(),
            returning: false,
            hardware: HardwareRetry::default(),
            device: Some(device),
            atlas: AtlasCopy::default(),
            recovery: Recovery::default(),
            partial: PartialSwitch::default(),
        })
    }

    fn no_partial(&mut self, why: &str) {
        if self.partial.fail() {
            ytm_os::diag::info(&format!(
                "d3d11: {why}; drawing whole frames for the rest of the session"
            ));
        }
    }

    /// On WARP without having been asked to be, and the GPU answers again.
    fn gpu_is_back(&mut self) -> bool {
        let on_warp = self.device.as_ref().is_some_and(|d| d.driver == Driver::Warp);
        on_warp
            && self.mode != PresentMode::Warp
            && self.hardware.due(Instant::now())
            && create_device(Driver::Hardware).is_ok()
    }
}

impl Painter for D3d11 {
    type Surface = Surface;

    fn removed(&self) -> bool {
        // SAFETY: plain query on a live device.
        self.device.as_ref().is_none_or(|d| unsafe { d.device.GetDeviceRemovedReason() }.is_err())
    }

    fn can_draw_partly(&self) -> bool {
        self.partial.on()
    }

    fn describe(&self) -> String {
        let Some(d) = &self.device else { return "renderer=d3d11 gpu=none".into() };
        // SAFETY: COM queries on a live device.
        let adapter = unsafe {
            d.device
                .cast::<IDXGIDevice>()
                .and_then(|dxgi| dxgi.GetAdapter())
                .and_then(|a| a.cast::<IDXGIAdapter1>())
                .and_then(|a| {
                    let version = a.CheckInterfaceSupport(&IDXGIDevice::IID).unwrap_or(0);
                    a.GetDesc1().map(|desc| (desc, version))
                })
        };
        let Ok((desc, v)) = adapter else { return "renderer=d3d11 gpu=unknown".into() };
        let len = desc.Description.iter().position(|c| *c == 0).unwrap_or(desc.Description.len());
        format!(
            "renderer=d3d11{} present={} gpu_vendor=0x{:04x} gpu=\"{}\" driver={}.{}.{}.{}",
            if d.driver == Driver::Warp { "-warp" } else { "" },
            self.mode.name(),
            desc.VendorId,
            String::from_utf16_lossy(&desc.Description[..len]),
            v >> 48,
            (v >> 32) & 0xffff,
            (v >> 16) & 0xffff,
            v & 0xffff,
        )
    }

    fn surface(&mut self, window: &Arc<Window>) -> Result<Surface, String> {
        let d = self.device.as_ref().ok_or("no device")?;
        let RawWindowHandle::Win32(handle) =
            window.window_handle().map_err(|e| e.to_string())?.as_raw()
        else {
            return Err("not a Win32 window".into());
        };
        let hwnd = HWND(handle.hwnd.get() as *mut _);
        let size = window.inner_size();
        let size = [size.width.max(1), size.height.max(1)];
        // Falls back to redrawing everything, every time.
        let keeps = std::env::var_os("YTM_FULL_PRESENT").is_none();
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: size[0],
            Height: size[1],
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: BUFFERS,
            Scaling: DXGI_SCALING_NONE,
            SwapEffect: if keeps {
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL
            } else {
                DXGI_SWAP_EFFECT_FLIP_DISCARD
            },
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: SWAP_FLAGS.0 as u32,
            ..Default::default()
        };
        // SAFETY: the window outlives the surface (both live in the same view and
        // the surface is dropped first or with it); descriptions are complete.
        // winit windows clip children, so a child window (the sign-in view) is
        // composed above the swap chain.
        let (swapchain, waitable, composition) = unsafe {
            let factory: IDXGIFactory2 = d
                .device
                .cast::<IDXGIDevice>()
                .and_then(|dxgi| dxgi.GetAdapter())
                .and_then(|adapter| adapter.GetParent())
                .map_err(err("factory"))?;
            let wanted = self.mode == PresentMode::Composition;
            let visual =
                wanted.then(|| composed(&factory, &d.device, hwnd, &desc)).and_then(|made| {
                    made.inspect(|_| {
                        ytm_os::diag::info("d3d11: presenting through DirectComposition")
                    })
                    .inspect_err(|error| {
                        ytm_os::diag::info(&format!("d3d11: composition: {error}"))
                    })
                    .ok()
                });
            if wanted && visual.is_none() {
                // Not asked again: the log and `describe` name what is in use.
                self.mode = PresentMode::Window;
                ytm_os::diag::info("d3d11: present mode=window (composition failed)");
            }
            let (chain, composition) = match visual {
                Some((chain, composition)) => (Ok(chain), Some(composition)),
                None => {
                    let chain = factory.CreateSwapChainForHwnd(&d.device, hwnd, &desc, None, None);
                    (chain, None)
                }
            };
            let swapchain: IDXGISwapChain2 =
                chain.and_then(|chain| chain.cast()).map_err(err("swap chain"))?;
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            swapchain.SetMaximumFrameLatency(self.latency).map_err(err("frame latency"))?;
            let waitable = swapchain.GetFrameLatencyWaitableObject();
            (swapchain, waitable, composition)
        };
        SWAPCHAINS.set(SWAPCHAINS.get() + buffer_bytes(size));
        Ok(Surface {
            _composition: composition,
            hwnd,
            swapchain,
            waitable,
            latency: FrameLatency::default(),
            target: None,
            size,
            dirty: Vec::new(),
            keeps,
            batch_vertices: None,
            batch_indices: None,
            batch_items: None,
        })
    }

    fn set_texture(&mut self, id: TextureId, delta: &ImageDelta) {
        self.atlas.apply(id, delta);
        if let Some(d) = &mut self.device
            && let Err(error) = d.set_texture(id, delta)
        {
            ytm_os::diag::info(&format!("d3d11: {error}"));
        }
    }

    fn free_texture(&mut self, id: TextureId) {
        if let Some(d) = &mut self.device {
            d.textures.remove(&id);
        }
    }

    fn wait(&mut self, surface: &mut Surface) {
        if surface.latency.must_wait() && !surface.waitable.is_invalid() {
            // SAFETY: a live waitable handle owned by the surface.
            let waited = unsafe { WaitForSingleObjectEx(surface.waitable, WAIT_MS, false) };
            // A wait that timed out took no signal: counting it would leave one
            // over for good, and later `Present`s would block instead.
            if waited == WAIT_OBJECT_0 {
                surface.latency.waited();
            }
        }
    }

    /// Draws a whole frame, or on a partial tick only the damaged parts of the
    /// cached static batch and the few changed callback meshes.
    ///
    /// The first partial tick packs the static meshes into one vertex/index
    /// batch and uploads it once; later ticks keep those GPU buffers and map
    /// only the meshes listed in `partial.changed`. Static items whose bounds
    /// miss every damage rectangle are culled.
    fn draw(
        &mut self,
        surface: &mut Surface,
        [width, height]: [u32; 2],
        ppp: f32,
        primitives: &[ClippedPrimitive],
        partial: Option<Partial<'_>>,
    ) -> Painted {
        // Ends in `recover`, which starts with the GPU again.
        let back = self.gpu_is_back();
        self.returning |= back;
        let lost = back || self.removed();
        let enabled = self.partial.on();
        let Some(d) = &mut self.device else { return Painted::DeviceLost };
        if lost {
            return Painted::DeviceLost;
        }
        if width == 0 || height == 0 {
            return Painted::Yes;
        }
        let context = d.context.clone();
        // ClearView is what clears a part of a target; without it, draw all.
        let context1 = context.cast::<ID3D11DeviceContext1>().ok();
        let partial = partial.filter(|_| enabled);
        let requested = partial.map(|p| p.damage);
        if context1.is_none() && requested.is_some() && self.partial.fail() {
            ytm_os::diag::info("d3d11: ClearView is missing; drawing whole frames");
        }
        let part = context1.zip(requested).filter(|(_, rects)| {
            surface.keeps && surface.size == [width, height] && !rects.is_empty()
        });
        surface.dirty = part.as_ref().map_or_else(Vec::new, |(_, rects)| {
            let rects: Vec<RECT> = rects
                .iter()
                .map(|&[left, top, right, bottom]| RECT {
                    left: left as i32,
                    top: top as i32,
                    right: right as i32,
                    bottom: bottom as i32,
                })
                .collect();
            // Cleared, drawn and presented as the same rectangles, none
            // overlapping another.
            disjoint(&rects)
        });
        // ClearView and Present1 use `surface.dirty`; drawing must use the
        // exact same disjoint rectangles, not the raw overlapping damage, or a
        // merged bounding-box gap would be cleared but never redrawn.
        let damage_pixels: Vec<[u32; 4]> = surface
            .dirty
            .iter()
            .map(|r| {
                [
                    r.left.max(0) as u32,
                    r.top.max(0) as u32,
                    r.right.max(0) as u32,
                    r.bottom.max(0) as u32,
                ]
            })
            .collect();
        // SAFETY: the old target view is dropped and unbound before the buffers
        // are resized; every bound object belongs to this device and is alive.
        let prepared: windows::core::Result<()> = unsafe {
            (|| {
                if surface.size != [width, height] {
                    surface.target = None;
                    context.ClearState();
                    surface.swapchain.ResizeBuffers(
                        0,
                        width,
                        height,
                        DXGI_FORMAT_UNKNOWN,
                        SWAP_FLAGS,
                    )?;
                    let others = SWAPCHAINS.get().saturating_sub(buffer_bytes(surface.size));
                    SWAPCHAINS.set(others + buffer_bytes([width, height]));
                    surface.size = [width, height];
                }
                if surface.target.is_none() {
                    let back: ID3D11Texture2D = surface.swapchain.GetBuffer(0)?;
                    d.device.CreateRenderTargetView(&back, None, Some(&mut surface.target))?;
                }
                let screen = [width as f32 / ppp, height as f32 / ppp, 0.0, 0.0];
                context.UpdateSubresource(&d.constants, 0, None, screen.as_ptr().cast(), 0, 0);
                context.OMSetRenderTargets(Some(std::slice::from_ref(&surface.target)), None);
                if let Some(target) = &surface.target {
                    let black = [0.0, 0.0, 0.0, 1.0];
                    match &part {
                        Some((context1, _)) => {
                            context1.ClearView(target, &black, Some(&surface.dirty));
                        }
                        None => context.ClearRenderTargetView(target, &black),
                    }
                }
                context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    Width: width as f32,
                    Height: height as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]));
                context.RSSetState(&d.raster);
                context.OMSetBlendState(&d.blend, None, u32::MAX);
                context.IASetInputLayout(&d.layout);
                context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                context.VSSetShader(&d.vs, None);
                context.PSSetShader(&d.ps, None);
                context.VSSetConstantBuffers(0, Some(&[Some(d.constants.clone())]));
                Ok(())
            })()
        };
        if let Err(error) = prepared {
            ytm_os::diag::info(&format!("d3d11: draw: {error}"));
            return Painted::DeviceLost;
        }
        let stride = size_of::<Vertex>() as u32;
        if part.is_some() {
            let damage = damage_pixels.as_slice();
            let changed = partial.map_or(&[][..], |p| p.changed);
            if surface.batch_items.is_none() {
                let cooked = batch::Batch::cook(primitives, ppp, [width, height], changed);
                let upload = d
                    .fill(&mut surface.batch_vertices, &cooked.vertices, D3D11_BIND_VERTEX_BUFFER)
                    .and_then(|_| {
                        d.fill(&mut surface.batch_indices, &cooked.indices, D3D11_BIND_INDEX_BUFFER)
                            .map(drop)
                    });
                if let Err(error) = upload {
                    ytm_os::diag::info(&format!("d3d11: partial batch: {error}"));
                    surface.batch_items = None;
                    return Painted::DeviceLost;
                }
                surface.batch_items = Some(cooked.items);
            }
            let (Some(items), Some((batch_vb, _)), Some((batch_ib, _))) = (
                surface.batch_items.as_ref(),
                surface.batch_vertices.as_ref(),
                surface.batch_indices.as_ref(),
            ) else {
                unreachable!()
            };
            let (batch_vb, batch_ib) = (batch_vb.clone(), batch_ib.clone());
            let (mut vertices, mut indices) = (d.vertices.take(), d.indices.take());
            let mut batch_bound = false;
            for item in items {
                if changed.contains(&item.primitive) {
                    let Some(ClippedPrimitive { primitive: Primitive::Mesh(mesh), .. }) =
                        primitives.get(item.primitive)
                    else {
                        continue;
                    };
                    if mesh.indices.is_empty() || !mesh.is_valid() {
                        continue;
                    }
                    let Some(texture) = d.textures.get(&mesh.texture_id) else { continue };
                    let areas = batch::scissored(item.scissor, damage);
                    if areas.is_empty() {
                        continue;
                    }
                    let buffers = d
                        .fill(&mut vertices, &mesh.vertices, D3D11_BIND_VERTEX_BUFFER)
                        .and_then(|vb| {
                            Ok((vb, d.fill(&mut indices, &mesh.indices, D3D11_BIND_INDEX_BUFFER)?))
                        });
                    let Ok((vb, ib)) = buffers else { continue };
                    batch_bound = false;
                    let sampler = if texture.nearest { &d.nearest } else { &d.linear };
                    let text = mesh.texture_id == TextureId::default() && crate::text_correction();
                    let shader = d.ps_text.as_ref().filter(|_| text).unwrap_or(&d.ps);
                    // SAFETY: the scratch buffers hold this mesh, `is_valid`
                    // checked every index, and the pointers outlive the calls.
                    unsafe {
                        context.IASetVertexBuffers(0, 1, Some(&Some(vb)), Some(&stride), Some(&0));
                        context.IASetIndexBuffer(&ib, DXGI_FORMAT_R32_UINT, 0);
                        context.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
                        context.PSSetShader(shader, None);
                        context.PSSetShaderResources(0, Some(&[Some(texture.view.clone())]));
                        for area in areas {
                            let rect = RECT {
                                left: area[0],
                                top: area[1],
                                right: area[2],
                                bottom: area[3],
                            };
                            context.RSSetScissorRects(Some(std::slice::from_ref(&rect)));
                            context.DrawIndexed(mesh.indices.len() as u32, 0, 0);
                        }
                    }
                } else {
                    if !batch::visible(item.bounds, damage) {
                        continue;
                    }
                    let areas = batch::scissored(item.scissor, damage);
                    if areas.is_empty() {
                        continue;
                    }
                    let Some(texture) = d.textures.get(&item.texture) else { continue };
                    let sampler = if texture.nearest { &d.nearest } else { &d.linear };
                    let text = item.texture == TextureId::default() && crate::text_correction();
                    let shader = d.ps_text.as_ref().filter(|_| text).unwrap_or(&d.ps);
                    // SAFETY: the cached batch holds this item at
                    // `base_vertex`/`start_index`, every index was checked
                    // when it was cooked, and the buffers outlive the calls.
                    unsafe {
                        if !batch_bound {
                            context.IASetVertexBuffers(
                                0,
                                1,
                                Some(&Some(batch_vb.clone())),
                                Some(&stride),
                                Some(&0),
                            );
                            context.IASetIndexBuffer(&batch_ib, DXGI_FORMAT_R32_UINT, 0);
                            batch_bound = true;
                        }
                        context.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
                        context.PSSetShader(shader, None);
                        context.PSSetShaderResources(0, Some(&[Some(texture.view.clone())]));
                        for area in areas {
                            let rect = RECT {
                                left: area[0],
                                top: area[1],
                                right: area[2],
                                bottom: area[3],
                            };
                            context.RSSetScissorRects(Some(std::slice::from_ref(&rect)));
                            context.DrawIndexed(
                                item.index_count,
                                item.start_index,
                                item.base_vertex as i32,
                            );
                        }
                    }
                }
            }
            (d.vertices, d.indices) = (vertices, indices);
        } else {
            // A whole frame starts a new static batch for later ticks.
            surface.batch_items = None;
            let (mut vertices, mut indices) = (d.vertices.take(), d.indices.take());
            for clipped in primitives {
                // The app uses no paint callbacks.
                let Primitive::Mesh(mesh) = &clipped.primitive else { continue };
                let Some([left, top, right, bottom]) =
                    scissor(clipped.clip_rect, ppp, [width, height])
                else {
                    continue;
                };
                // The whole of it, or what lies in each changed rectangle.
                let areas: Vec<RECT> = if surface.dirty.is_empty() {
                    vec![RECT {
                        left: left as i32,
                        top: top as i32,
                        right: right as i32,
                        bottom: bottom as i32,
                    }]
                } else {
                    surface
                        .dirty
                        .iter()
                        .filter_map(|r| {
                            let (left, top) = (r.left.max(left as i32), r.top.max(top as i32));
                            let (right, bottom) =
                                (r.right.min(right as i32), r.bottom.min(bottom as i32));
                            (left < right && top < bottom).then_some(RECT {
                                left,
                                top,
                                right,
                                bottom,
                            })
                        })
                        .collect()
                };
                if areas.is_empty() {
                    continue;
                }
                let Some(texture) = d.textures.get(&mesh.texture_id) else { continue };
                if mesh.indices.is_empty() || !mesh.is_valid() {
                    continue;
                }
                let buffers = d
                    .fill(&mut vertices, &mesh.vertices, D3D11_BIND_VERTEX_BUFFER)
                    .and_then(|vb| {
                        Ok((vb, d.fill(&mut indices, &mesh.indices, D3D11_BIND_INDEX_BUFFER)?))
                    });
                let Ok((vb, ib)) = buffers else { continue };
                let sampler = if texture.nearest { &d.nearest } else { &d.linear };
                // SAFETY: the buffers hold this mesh, `is_valid` checked that
                // every index addresses a vertex, and the pointers outlive the
                // calls.
                unsafe {
                    context.IASetVertexBuffers(0, 1, Some(&Some(vb)), Some(&stride), Some(&0));
                    context.IASetIndexBuffer(&ib, DXGI_FORMAT_R32_UINT, 0);
                    context.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
                    let text = mesh.texture_id == TextureId::default() && crate::text_correction();
                    let shader = d.ps_text.as_ref().filter(|_| text).unwrap_or(&d.ps);
                    context.PSSetShader(shader, None);
                    context.PSSetShaderResources(0, Some(&[Some(texture.view.clone())]));
                    for area in &areas {
                        context.RSSetScissorRects(Some(std::slice::from_ref(area)));
                        context.DrawIndexed(mesh.indices.len() as u32, 0, 0);
                    }
                }
            }
            (d.vertices, d.indices) = (vertices, indices);
        }
        Painted::Yes
    }

    fn present(&mut self, surface: &mut Surface, interval: u32) -> Painted {
        // DXGI rejects a sync interval above 4, which would otherwise be reported
        // as a lost device and flash the window through recovery.
        let interval = interval.clamp(1, MAX_SYNC_INTERVAL);
        // SAFETY: presenting a live swap chain.
        let result = unsafe {
            if surface.dirty.is_empty() {
                surface.swapchain.Present(interval, DXGI_PRESENT(0))
            } else {
                let parameters = DXGI_PRESENT_PARAMETERS {
                    DirtyRectsCount: surface.dirty.len() as u32,
                    pDirtyRects: surface.dirty.as_mut_ptr(),
                    pScrollRect: std::ptr::null_mut(),
                    pScrollOffset: std::ptr::null_mut(),
                };
                surface.swapchain.Present1(interval, DXGI_PRESENT(0), &parameters)
            }
        };
        surface.latency.presented();
        if result.is_err() {
            if !surface.dirty.is_empty() {
                self.no_partial("partial present failed");
            }
            ytm_os::diag::info(&format!("d3d11: present on {:?} failed: {result:?}", surface.hwnd));
            return Painted::DeviceLost;
        }
        // Only a presented frame ends the back-off after a loss.
        self.recovery = Recovery::default();
        // A success code, so not caught above.
        if result == DXGI_STATUS_OCCLUDED {
            return Painted::Covered;
        }
        Painted::Yes
    }

    fn partial(&self, surface: &Surface) -> bool {
        !surface.dirty.is_empty()
    }

    fn test(&mut self, surface: &mut Surface) -> Painted {
        // SAFETY: a test present of a live swap chain shows nothing.
        let result = unsafe { surface.swapchain.Present(0, DXGI_PRESENT_TEST) };
        // Errors count as visible: drawing is what finds a lost device.
        if result == DXGI_STATUS_OCCLUDED { Painted::Covered } else { Painted::Yes }
    }

    fn backbuffer(&self, surface: &Surface) -> Option<[u32; 2]> {
        // SAFETY: plain query on a live swap chain.
        let desc = unsafe { surface.swapchain.GetDesc1() }.ok()?;
        Some([desc.Width, desc.Height])
    }

    fn capture(&mut self, surface: &mut Surface) -> Option<egui::ColorImage> {
        let d = self.device.as_ref()?;
        // SAFETY: the staging copy has the back buffer's description apart from
        // usage and CPU access; the mapping is `RowPitch * Height` bytes long,
        // is only read while mapped and is unmapped once.
        unsafe {
            let back: ID3D11Texture2D = surface.swapchain.GetBuffer(0).ok()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            back.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            let mut staging = None;
            d.device.CreateTexture2D(&desc, None, Some(&mut staging)).ok()?;
            let staging = staging?;
            d.context.CopyResource(&staging, &back);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            d.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).ok()?;
            let pitch = mapped.RowPitch as usize;
            let data =
                std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * desc.Height as usize);
            let image = image_from_rows(data, pitch, [desc.Width as usize, desc.Height as usize]);
            d.context.Unmap(&staging, 0);
            Some(image)
        }
    }

    fn paced(&self) -> bool {
        true
    }

    fn trim(&mut self) {
        let Some(d) = &self.device else { return };
        // SAFETY: unbinding and flushing let the dropped swap chains be freed;
        // Trim has no preconditions.
        unsafe {
            d.context.ClearState();
            d.context.Flush();
            if let Ok(dxgi) = d.device.cast::<IDXGIDevice3>() {
                dxgi.Trim();
            }
        }
    }

    fn backoff(&self) -> Option<Duration> {
        self.recovery.remaining(Instant::now())
    }

    fn recover(&mut self) -> Result<(), Duration> {
        self.no_partial("the graphics device was lost");
        let now = Instant::now();
        // Counted once per loss, not once per attempt to recover from it.
        if self.device.take().is_some()
            && !std::mem::take(&mut self.returning)
            && self.mode == PresentMode::Composition
            && self.losses.too_many(now)
        {
            self.mode = PresentMode::Window;
            ytm_os::diag::info("d3d11: present mode=window (device lost repeatedly)");
        }
        let next = self.recovery.next(now).map(|driver| match self.mode {
            PresentMode::Warp => Driver::Warp,
            _ => driver,
        });
        let Some(driver) = next else {
            return Err(self.recovery.remaining(now).unwrap_or_default());
        };
        match Device::new(driver) {
            Ok(mut device) => {
                for (id, delta) in self.atlas.restore() {
                    if let Err(error) = device.set_texture(id, &delta) {
                        ytm_os::diag::info(&format!("d3d11: restoring fonts: {error}"));
                    }
                }
                self.device = Some(device);
                // Counts as an attempt until a frame is presented, so a device
                // that fails at once backs off and ends on WARP.
                self.recovery.failed(now);
                Ok(())
            }
            Err(error) => {
                ytm_os::diag::info(&format!("d3d11: recovery: {error}"));
                Err(self.recovery.failed(now))
            }
        }
    }
}
