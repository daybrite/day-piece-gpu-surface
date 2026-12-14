// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! day-piece-gpu-surface-wgpu: wgpu swap chains for `day-piece-gpu-surface`.
//!
//! [`Gpu`] is one wgpu device, shared by every surface that draws with it. [`WgpuSurface`] is
//! one surface's swap chain: make it in [`SurfaceHandler::attach`], resize it in
//! [`SurfaceHandler::resize`], take a texture from it each frame with [`WgpuSurface::acquire`],
//! and drop it in [`SurfaceHandler::detach`].
//!
//! ```ignore
//! impl SurfaceHandler for Viewer {
//!     fn attach(&mut self, target: &SurfaceTarget, size: SurfaceSize) {
//!         self.swap = WgpuSurface::new(&self.gpu, target, size).ok();
//!     }
//!     fn resize(&mut self, size: SurfaceSize) {
//!         if let Some(swap) = &mut self.swap { swap.resize(&self.gpu, size); }
//!     }
//!     fn frame(&mut self, frame: &mut Frame<'_>) -> Redraw {
//!         let Some(swap) = &mut self.swap else { return Redraw::Wait };
//!         let Some(target) = swap.acquire(&self.gpu) else { return Redraw::Continue };
//!         // ... encode and submit passes that draw into `target.view()` ...
//!         swap.present(&self.gpu, target);
//!         Redraw::Wait
//!     }
//!     fn detach(&mut self) { self.swap = None; }
//! }
//! ```
//!
//! This crate follows one wgpu major version at a time. An app on another version, or on Metal,
//! Vulkan or D3D directly, uses the raw handles in [`SurfaceTarget`] instead.
//!
//! [`SurfaceHandler::attach`]: day_piece_gpu_surface::SurfaceHandler::attach
//! [`SurfaceHandler::resize`]: day_piece_gpu_surface::SurfaceHandler::resize
//! [`SurfaceHandler::detach`]: day_piece_gpu_surface::SurfaceHandler::detach

use day_piece_gpu_surface::{FrameSink, SurfaceSize, SurfaceTarget};
use std::fmt;

pub use wgpu;

#[cfg(feature = "galaxy")]
mod galaxy;
#[cfg(feature = "galaxy")]
pub use galaxy::galaxy_page;

/// Why a device or a swap chain could not be made.
#[derive(Debug)]
pub enum Error {
    /// No adapter matched the options.
    Adapter(wgpu::RequestAdapterError),
    /// The adapter refused the device the options asked for.
    Device(wgpu::RequestDeviceError),
    /// wgpu could not make a surface from the target.
    Surface(wgpu::CreateSurfaceError),
    /// The target is of a kind wgpu cannot draw into on this platform (a headless target, for
    /// one).
    UnsupportedTarget,
    /// wgpu 31.0.1 cannot open a Metal device in the iOS Simulator: it makes an indirect command
    /// buffer, which the Simulator refuses by aborting the process. Fixed upstream
    /// (gfx-rs/wgpu#11209), and refused here until a release carries the fix.
    Simulator,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Adapter(e) => write!(f, "no GPU adapter: {e}"),
            Error::Device(e) => write!(f, "no GPU device: {e}"),
            Error::Surface(e) => write!(f, "no surface: {e}"),
            Error::UnsupportedTarget => f.write_str("wgpu cannot draw into this surface target"),
            Error::Simulator => {
                f.write_str("wgpu 31.0.1 cannot open a device in the iOS Simulator")
            }
        }
    }
}

impl std::error::Error for Error {}

/// What device [`Gpu::with_options`] asks for.
#[derive(Clone, Debug)]
pub struct GpuOptions {
    /// Which adapter to prefer where there is more than one. High performance by default.
    pub power: wgpu::PowerPreference,
    /// Optional features the device must have.
    pub features: wgpu::Features,
    /// Limits the device must meet. `None`, the default, takes the adapter's own limits, so the
    /// device works on GPUs below WebGPU's defaults (the A8X in an iPad Air 2, for one). An app
    /// that must behave the same everywhere names its limits here.
    pub limits: Option<wgpu::Limits>,
}

impl Default for GpuOptions {
    fn default() -> Self {
        GpuOptions {
            power: wgpu::PowerPreference::HighPerformance,
            features: wgpu::Features::empty(),
            limits: None,
        }
    }
}

/// One wgpu device and its queue. Make one per app and share it between surfaces; resources
/// made on it can be used in any of them.
#[derive(Clone, Debug)]
pub struct Gpu {
    /// The instance surfaces are made from.
    pub instance: wgpu::Instance,
    /// The adapter the device came from.
    pub adapter: wgpu::Adapter,
    /// The device.
    pub device: wgpu::Device,
    /// The device's queue.
    pub queue: wgpu::Queue,
}

impl Gpu {
    /// A device with the default options. Not on the web, where a device only arrives
    /// asynchronously: use [`Gpu::request`] there.
    ///
    /// # Errors
    ///
    /// Fails when the system has no usable GPU adapter.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new() -> Result<Self, Error> {
        Self::with_options(&GpuOptions::default())
    }

    /// A device as `options` describe, made at once. Not on the web: use [`Gpu::request`].
    ///
    /// # Errors
    ///
    /// Fails when no adapter matches, or the adapter cannot meet the features and limits.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_options(options: &GpuOptions) -> Result<Self, Error> {
        block_on(Self::request(options.clone()))
    }

    /// A device as `options` describe, on every platform. Natively the future is ready at
    /// once; on the web it waits for the browser's WebGPU adapter and device, so drive it with
    /// an executor that the browser wakes (`day::task`, for one).
    ///
    /// The backend follows wgpu's defaults for the platform (Metal on Apple platforms, WebGPU
    /// in a browser), and the `WGPU_BACKEND` environment variable overrides it natively.
    ///
    /// # Errors
    ///
    /// Fails when no adapter matches, or the adapter cannot meet the features and limits. In
    /// the iOS Simulator it fails with [`Error::Simulator`], where opening the device would
    /// abort the app.
    pub async fn request(options: GpuOptions) -> Result<Self, Error> {
        // TODO: remove once a wgpu release carries gfx-rs/wgpu#11209 (backport: #11365).
        if cfg!(all(target_os = "ios", target_abi = "sim")) {
            return Err(Error::Simulator);
        }
        let adapter_options = wgpu::RequestAdapterOptions {
            power_preference: options.power,
            compatible_surface: None,
            ..Default::default()
        };
        let descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env;
        let enabled = descriptor().backends;
        let mut instance = wgpu::Instance::new(descriptor());
        let mut adapter = instance
            .request_adapter(&adapter_options)
            .await
            .map_err(Error::Adapter)?;
        // An instance makes a surface on every backend it enabled, and on Android the first one
        // to connect to the window keeps it: a Vulkan surface left the emulator's OpenGL ES
        // adapter unable to make its own (EGL `BadAlloc`). An instance with only the chosen
        // adapter's backend makes only the surface that adapter draws into.
        let backend = wgpu::Backends::from(adapter.get_info().backend);
        if enabled != backend {
            instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: backend,
                ..descriptor()
            });
            adapter = instance
                .request_adapter(&adapter_options)
                .await
                .map_err(Error::Adapter)?;
        }
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("day-piece-gpu-surface"),
                required_features: options.features,
                required_limits: options.limits.unwrap_or_else(|| adapter.limits()),
                ..Default::default()
            })
            .await
            .map_err(Error::Device)?;
        Ok(Gpu {
            instance,
            adapter,
            device,
            queue,
        })
    }
}

/// One surface's swap chain, or, for a [`SurfaceTarget::Frames`] target, an offscreen texture
/// whose frames are read back and handed to the target's sink.
#[derive(Debug)]
pub struct WgpuSurface {
    backing: Backing,
    target: SurfaceTarget,
    config: wgpu::SurfaceConfiguration,
    /// The target's pixels per view unit.
    scale: f64,
}

#[derive(Debug)]
enum Backing {
    Swap(wgpu::Surface<'static>),
    Offscreen {
        sink: FrameSink,
        texture: Option<wgpu::Texture>,
        readback: Option<wgpu::Buffer>,
    },
}

/// One frame to draw into, from [`WgpuSurface::acquire`]; hand it back to
/// [`WgpuSurface::present`] when the passes are encoded and submitted.
#[derive(Debug)]
pub struct SurfaceFrame {
    texture: wgpu::Texture,
    swap: Option<wgpu::SurfaceTexture>,
}

impl SurfaceFrame {
    /// The texture to draw into.
    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    /// A view of the whole texture.
    pub fn view(&self) -> wgpu::TextureView {
        self.texture
            .create_view(&wgpu::TextureViewDescriptor::default())
    }
}

/// Offscreen frames are BGRA, the order a [`FrameSink`] takes, so a frame needs no conversion.
const OFFSCREEN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;

impl WgpuSurface {
    /// A swap chain on `target`, configured for `size` with vsync and the adapter's preferred
    /// sRGB format.
    ///
    /// # Errors
    ///
    /// Fails when the target is not one wgpu can draw into here, or wgpu refuses it.
    pub fn new(gpu: &Gpu, target: &SurfaceTarget, size: SurfaceSize) -> Result<Self, Error> {
        let (width, height) = (size.width.max(1), size.height.max(1));
        if let SurfaceTarget::Frames(sink) = target {
            return Ok(WgpuSurface {
                backing: Backing::Offscreen {
                    sink: *sink,
                    texture: None,
                    readback: None,
                },
                target: *target,
                config: wgpu::SurfaceConfiguration {
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    format: OFFSCREEN_FORMAT,
                    width,
                    height,
                    present_mode: wgpu::PresentMode::Fifo,
                    desired_maximum_frame_latency: 1,
                    alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                    view_formats: Vec::new(),
                    color_space: wgpu::SurfaceColorSpace::Auto,
                },
                scale: size.scale,
            });
        }
        let surface = create_surface(gpu, target)?;
        let caps = surface.get_capabilities(&gpu.adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.remove_srgb_suffix() != *f)
            .or_else(|| caps.formats.first().copied())
            .ok_or(Error::UnsupportedTarget)?;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width,
            height,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: Vec::new(),
            ..surface
                .get_default_config(&gpu.adapter, width, height)
                .ok_or(Error::UnsupportedTarget)?
        };
        let mut surface = WgpuSurface {
            backing: Backing::Swap(surface),
            target: *target,
            config,
            scale: size.scale,
        };
        if !size.is_empty() {
            surface.configure(gpu);
        }
        Ok(surface)
    }

    /// Apply the configuration, then fit the swap chain to its panel where the target needs it.
    /// Offscreen textures are remade at the next frame instead.
    fn configure(&mut self, gpu: &Gpu) {
        match &mut self.backing {
            Backing::Swap(surface) => {
                surface.configure(&gpu.device, &self.config);
                #[cfg(windows)]
                self.fit_panel();
            }
            Backing::Offscreen {
                texture, readback, ..
            } => {
                *texture = None;
                *readback = None;
            }
        }
    }

    /// A `SwapChainPanel` shows one swap-chain pixel per view unit unless the swap chain says
    /// otherwise, so a chain sized in pixels carries the inverse of the panel's scale.
    #[cfg(windows)]
    fn fit_panel(&self) {
        let Backing::Swap(surface) = &self.backing else {
            return;
        };
        if !matches!(self.target, SurfaceTarget::SwapChainPanel { .. }) {
            return;
        }
        // SAFETY: the hal surface is only read, on this thread, while `surface` lives.
        let Some(hal) = (unsafe { surface.as_hal::<wgpu::hal::api::Dx12>() }) else {
            return;
        };
        let Some(chain) = hal.swap_chain() else {
            return;
        };
        let inverse = (1.0 / self.scale.max(0.1)) as f32;
        let matrix = windows::Win32::Graphics::Dxgi::DXGI_MATRIX_3X2_F {
            _11: inverse,
            _22: inverse,
            ..Default::default()
        };
        // SAFETY: a live composition swap chain made for this panel, on the UI thread that owns
        // it; a failure leaves the previous transform, which only affects the picture's scale.
        let _ = unsafe { chain.SetMatrixTransform(&raw const matrix) };
    }

    /// The texture format frames come in.
    pub fn format(&self) -> wgpu::TextureFormat {
        self.config.format
    }

    /// The current configuration.
    pub fn config(&self) -> &wgpu::SurfaceConfiguration {
        &self.config
    }

    /// Change the configuration (the present mode, for example) and apply it.
    pub fn configure_with(&mut self, gpu: &Gpu, f: impl FnOnce(&mut wgpu::SurfaceConfiguration)) {
        f(&mut self.config);
        self.configure(gpu);
    }

    /// Match a new surface size. An empty size is remembered and applied when it is not.
    pub fn resize(&mut self, gpu: &Gpu, size: SurfaceSize) {
        if size.is_empty() {
            return;
        }
        #[expect(clippy::float_cmp, reason = "a changed scale is any change at all")]
        let rescaled = self.scale != size.scale;
        if self.config.width != size.width || self.config.height != size.height || rescaled {
            self.config.width = size.width;
            self.config.height = size.height;
            self.scale = size.scale;
            self.configure(gpu);
        }
    }

    /// The next frame to draw into, or `None` when this frame should be skipped (the window
    /// is hidden, or the system timed out). An outdated or lost swap chain is rebuilt here.
    pub fn acquire(&mut self, gpu: &Gpu) -> Option<SurfaceFrame> {
        if let Backing::Offscreen { texture, .. } = &mut self.backing {
            let texture = texture.get_or_insert_with(|| {
                gpu.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("day-piece-gpu-surface frame"),
                    size: wgpu::Extent3d {
                        width: self.config.width,
                        height: self.config.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: OFFSCREEN_FORMAT,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                })
            });
            return Some(SurfaceFrame {
                texture: texture.clone(),
                swap: None,
            });
        }
        for _ in 0..2 {
            let Backing::Swap(surface) = &self.backing else {
                return None;
            };
            match surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(t)
                | wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
                    return Some(SurfaceFrame {
                        texture: t.texture.clone(),
                        swap: Some(t),
                    });
                }
                wgpu::CurrentSurfaceTexture::Outdated => self.configure(gpu),
                wgpu::CurrentSurfaceTexture::Lost => {
                    self.backing = Backing::Swap(create_surface(gpu, &self.target).ok()?);
                    self.configure(gpu);
                }
                wgpu::CurrentSurfaceTexture::Timeout
                | wgpu::CurrentSurfaceTexture::Occluded
                | wgpu::CurrentSurfaceTexture::Validation => return None,
            }
        }
        None
    }

    /// Show a frame whose passes have been submitted. An offscreen frame is copied back to
    /// memory, which waits for the GPU, and handed to the target's sink.
    pub fn present(&mut self, gpu: &Gpu, frame: SurfaceFrame) {
        if let Some(swap) = frame.swap {
            gpu.queue.present(swap);
            return;
        }
        let Backing::Offscreen { sink, readback, .. } = &mut self.backing else {
            return;
        };
        let (width, height) = (frame.texture.width(), frame.texture.height());
        let stride = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = readback.get_or_insert_with(|| {
            gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("day-piece-gpu-surface readback"),
                size: u64::from(stride) * u64::from(height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            })
        });
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("day-piece-gpu-surface readback"),
            });
        encoder.copy_texture_to_buffer(
            frame.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        if gpu
            .device
            .poll(wgpu::PollType::wait_indefinitely())
            .is_err()
        {
            return;
        }
        if let Ok(pixels) = slice.get_mapped_range() {
            sink.present(&pixels, width, height, stride as usize);
        }
        buffer.unmap();
    }
}

fn create_surface(gpu: &Gpu, target: &SurfaceTarget) -> Result<wgpu::Surface<'static>, Error> {
    let unsafe_target = match target {
        #[cfg(target_vendor = "apple")]
        SurfaceTarget::AppKit { layer, .. } | SurfaceTarget::UiKit { layer, .. } => {
            wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(layer.as_ptr())
        }
        #[cfg(windows)]
        SurfaceTarget::SwapChainPanel { panel } => {
            wgpu::SurfaceTargetUnsafe::SwapChainPanel(panel.as_ptr())
        }
        other => wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: other.raw_display_handle(),
            raw_window_handle: other.raw_window_handle().ok_or(Error::UnsupportedTarget)?,
        },
    };
    // SAFETY: the target's native objects stay alive from `SurfaceHandler::attach` until
    // `SurfaceHandler::detach`, and the handler drops this swap chain before `detach` returns
    // (the contract `SurfaceTarget` documents).
    unsafe { gpu.instance.create_surface_unsafe(unsafe_target) }.map_err(Error::Surface)
}

/// Run a future to completion on this thread. wgpu's native futures are ready at once, so this
/// only polls; it is not an executor for futures that wait on other threads. Not on the web,
/// where wgpu's futures wait for the browser and polling would never let it run.
#[cfg(not(target_arch = "wasm32"))]
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let mut future = std::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
        std::thread::yield_now();
    }
}
