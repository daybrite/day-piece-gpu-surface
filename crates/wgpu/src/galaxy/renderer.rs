// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! The galaxy renderer and its camera controls. Nothing here knows about Day: [`Galaxy`] draws
//! with wgpu into any texture view, and [`Controls`] turns the surface's raw input into a camera,
//! a gravity well and shockwaves, the way a game's input layer would.

use crate::{Gpu, wgpu};
use day_piece_gpu_surface::{
    InputEvent, InputState, KeyCode, Modifiers, MouseButton, Point, ScrollDelta, SurfaceSize,
    TouchPhase,
};
use std::time::Duration;

/// The star counts the demo offers.
pub const COUNTS: [u32; 3] = [262_144, 1_048_576, 4_194_304];

/// One simulation step: 120 per second of galaxy time, whatever the display's refresh rate.
pub const STEP_HZ: f64 = 120.0;

const PARAMS_FLOATS: usize = 64;

/// The galaxy's colors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Palette {
    /// Warm core, pink arms, blue rim.
    #[default]
    Nebula,
    /// Fire: white, orange and deep red.
    Ember,
    /// Green and violet.
    Aurora,
}

impl Palette {
    /// Core, arm, rim, and the color fast stars shift toward.
    fn colors(self) -> [[f32; 3]; 4] {
        match self {
            Palette::Nebula => [
                [1.0, 0.82, 0.55],
                [0.95, 0.32, 0.62],
                [0.22, 0.42, 1.0],
                [0.55, 0.95, 1.0],
            ],
            Palette::Ember => [
                [1.0, 0.93, 0.75],
                [1.0, 0.45, 0.1],
                [0.6, 0.06, 0.04],
                [1.0, 0.85, 0.35],
            ],
            Palette::Aurora => [
                [0.85, 1.0, 0.92],
                [0.15, 0.9, 0.55],
                [0.42, 0.22, 1.0],
                [0.95, 0.5, 1.0],
            ],
        }
    }
}

/// What one frame draws, beyond the stars themselves.
#[derive(Clone, Copy, Debug)]
pub struct Scene {
    /// The camera's view-projection matrix, column-major.
    pub view_proj: [f32; 16],
    /// The pointer's gravity well: where, and how strong.
    pub well: Option<([f32; 3], f32)>,
    /// The last shockwave: where, and its age in seconds.
    pub shock: Option<([f32; 3], f32)>,
    /// Simulation steps to run this frame.
    pub steps: u32,
    /// Seconds of galaxy time per step.
    pub step_dt: f32,
    /// How much of the trail buffer this frame replaces, from 0 (none) to 1 (all).
    pub blend: f32,
    /// Physical pixels per point.
    pub scale: f32,
}

/// Everything sized to the screen: this frame's light, the trail buffer, and the bind groups that
/// name them.
struct Accum {
    size: (u32, u32),
    light: wgpu::Buffer,
    view: wgpu::TextureView,
    /// Params, stars and light, for the compute passes.
    compute_group: wgpu::BindGroup,
    /// The light, for the pass that folds it into the trails.
    light_group: wgpu::BindGroup,
    /// The trails, for the final pass.
    trails_group: wgpu::BindGroup,
    fresh: bool,
}

/// The galaxy: a star buffer simulated on the GPU, and the passes that draw it.
pub struct Galaxy {
    count: u32,
    salt: u32,
    time: f32,
    needs_init: bool,
    palette: Palette,
    params: wgpu::Buffer,
    stars: wgpu::Buffer,
    compute_layout: wgpu::BindGroupLayout,
    light_layout: wgpu::BindGroupLayout,
    trails_layout: wgpu::BindGroupLayout,
    uniform_group: wgpu::BindGroup,
    init: wgpu::ComputePipeline,
    simulate: wgpu::ComputePipeline,
    splat: wgpu::ComputePipeline,
    resolve: wgpu::RenderPipeline,
    composite: wgpu::RenderPipeline,
    accum: Option<Accum>,
    /// The size of the texture the galaxy draws into, in pixels.
    target: (u32, u32),
    /// The share of the target's width and height the light and trail buffers have.
    render_scale: f32,
}

const ACCUM_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

fn layout_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::BindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty,
        count: None,
    }
}

fn storage(read_only: bool) -> wgpu::BindingType {
    wgpu::BindingType::Buffer {
        ty: wgpu::BufferBindingType::Storage { read_only },
        has_dynamic_offset: false,
        min_binding_size: None,
    }
}

const UNIFORM: wgpu::BindingType = wgpu::BindingType::Buffer {
    ty: wgpu::BufferBindingType::Uniform,
    has_dynamic_offset: false,
    min_binding_size: None,
};

fn star_buffer(gpu: &Gpu, count: u32) -> wgpu::Buffer {
    gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("galaxy stars"),
        // Two vec4s per star.
        size: u64::from(count) * 32,
        usage: wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    })
}

impl Galaxy {
    /// Whether `gpu` can run the galaxy: its compute passes, and the two storage buffers (stars
    /// and light) they bind. An OpenGL ES 3.0 device, the Android emulator's on a runner without a
    /// GPU, has no compute shaders.
    pub fn supported(gpu: &Gpu) -> bool {
        gpu.adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
            && gpu.device.limits().max_storage_buffers_per_shader_stage >= 2
    }

    /// A galaxy of `count` stars that draws into textures of `format`.
    pub fn new(gpu: &Gpu, format: wgpu::TextureFormat, count: u32) -> Self {
        let device = &gpu.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("galaxy"),
            source: wgpu::ShaderSource::Wgsl(include_str!("galaxy.wgsl").into()),
        });
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("galaxy compute"),
            entries: &[
                layout_entry(0, wgpu::ShaderStages::COMPUTE, UNIFORM),
                layout_entry(1, wgpu::ShaderStages::COMPUTE, storage(false)),
                layout_entry(2, wgpu::ShaderStages::COMPUTE, storage(false)),
            ],
        });
        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("galaxy params"),
            entries: &[layout_entry(
                0,
                wgpu::ShaderStages::VERTEX_FRAGMENT,
                UNIFORM,
            )],
        });
        let light_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("galaxy light"),
            entries: &[layout_entry(0, wgpu::ShaderStages::FRAGMENT, storage(true))],
        });
        let trails_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("galaxy trails"),
            entries: &[layout_entry(
                1,
                wgpu::ShaderStages::FRAGMENT,
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
            )],
        });
        let pipeline_layout = |groups: &[&wgpu::BindGroupLayout]| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &groups.iter().map(|g| Some(*g)).collect::<Vec<_>>(),
                immediate_size: 0,
            })
        };
        let compute_pl = pipeline_layout(&[&compute_layout]);
        let compute = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&compute_pl),
                module: &module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };
        let init = compute("init");
        let simulate = compute("simulate");
        let splat = compute("splat");

        let render = |label: &str,
                      layout: &wgpu::PipelineLayout,
                      fs: &str,
                      target: wgpu::TextureFormat,
                      blend: Option<wgpu::BlendState>| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("screen_vs"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(fs),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: target,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        // trails = light + trails * (1 - constant), where the constant is this frame's blend.
        let fold = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusConstant,
            operation: wgpu::BlendOperation::Add,
        };
        let resolve = render(
            "resolve",
            &pipeline_layout(&[&uniform_layout, &light_layout]),
            "resolve_fs",
            ACCUM_FORMAT,
            Some(wgpu::BlendState {
                color: fold,
                alpha: fold,
            }),
        );
        let composite = render(
            "composite",
            &pipeline_layout(&[&uniform_layout, &trails_layout]),
            "composite_fs",
            format,
            None,
        );

        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("galaxy params"),
            size: (PARAMS_FLOATS * 4) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("galaxy params"),
            layout: &uniform_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: params.as_entire_binding(),
            }],
        });
        Galaxy {
            count,
            salt: 1,
            time: 0.0,
            needs_init: true,
            palette: Palette::default(),
            params,
            stars: star_buffer(gpu, count),
            compute_layout,
            light_layout,
            trails_layout,
            uniform_group,
            init,
            simulate,
            splat,
            resolve,
            composite,
            accum: None,
            target: (1, 1),
            render_scale: 1.0,
        }
    }

    fn compute_group(&self, gpu: &Gpu, light: &wgpu::Buffer) -> wgpu::BindGroup {
        gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("galaxy compute"),
            layout: &self.compute_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.stars.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: light.as_entire_binding(),
                },
            ],
        })
    }

    /// Change the number of stars, which starts a new galaxy.
    pub fn set_count(&mut self, gpu: &Gpu, count: u32) {
        if count == self.count {
            return;
        }
        self.stars = star_buffer(gpu, count);
        if let Some(accum) = self.accum.take() {
            // The old group holds the old stars; replacing it lets them go.
            let compute_group = self.compute_group(gpu, &accum.light);
            self.accum = Some(Accum {
                compute_group,
                ..accum
            });
        }
        self.count = count;
        self.reset();
    }

    /// Change the colors.
    pub fn set_palette(&mut self, palette: Palette) {
        self.palette = palette;
    }

    /// Start a new galaxy, with fresh random stars.
    pub fn reset(&mut self) {
        self.salt = self.salt.wrapping_add(1);
        self.time = 0.0;
        self.needs_init = true;
        if let Some(accum) = &mut self.accum {
            accum.fresh = true;
        }
    }

    /// Draw the stars into buffers this share of the target's width and height, and scale them
    /// up onto it. The light buffer, the trail blend and the glow cost per pixel, so a large
    /// screen on a small GPU runs faster at 0.5 or 0.75 and still looks soft rather than blocky.
    pub fn set_render_scale(&mut self, gpu: &Gpu, scale: f32) {
        self.render_scale = scale.clamp(0.25, 1.0);
        if self.accum.is_some() {
            let (width, height) = self.target;
            self.resize(gpu, width, height);
        }
    }

    /// Match the size of the texture the galaxy draws into.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a texture side is far below f32's exact integer range"
    )]
    pub fn resize(&mut self, gpu: &Gpu, width: u32, height: u32) {
        self.target = (width.max(1), height.max(1));
        let scaled = |side: u32| ((side.max(1) as f32 * self.render_scale).ceil() as u32).max(1);
        let (width, height) = (scaled(width), scaled(height));
        if self
            .accum
            .as_ref()
            .is_some_and(|a| a.size == (width, height))
        {
            return;
        }
        self.accum = None;
        let light = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("galaxy light"),
            // Three fixed-point channels per pixel, padded to four (galaxy.wgsl's `Light`).
            size: u64::from(width) * u64::from(height) * 16,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("galaxy trails"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: ACCUM_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let light_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("galaxy light"),
            layout: &self.light_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: light.as_entire_binding(),
            }],
        });
        let trails_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("galaxy trails"),
            layout: &self.trails_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&view),
            }],
        });
        self.accum = Some(Accum {
            size: (width, height),
            compute_group: self.compute_group(gpu, &light),
            light,
            view,
            light_group,
            trails_group,
            fresh: true,
        });
    }

    /// The three masses: a heavy core, and two satellites on tilted orbits that raise tides in
    /// the disc.
    fn attractors(&self) -> [[f32; 4]; 3] {
        let t = self.time;
        let (a1, a2) = (t * 0.11 + 0.6, -t * 0.07 + 2.4);
        [
            [0.0, 0.0, 0.0, 10.0],
            [a1.cos() * 9.5, a1.sin() * 1.6, a1.sin() * 9.5, 1.1],
            [
                a2.cos() * 14.0,
                (a2 * 0.7).sin() * 2.5,
                a2.sin() * 14.0,
                0.8,
            ],
        ]
    }

    /// Run `scene.steps` simulation steps and draw a frame into `target`.
    pub fn render(&mut self, gpu: &Gpu, target: &wgpu::TextureView, scene: &Scene) {
        self.time += scene.steps as f32 * scene.step_dt;
        let attract = self.attractors();
        let Some(accum) = self.accum.as_mut() else {
            return;
        };
        let (width, height) = accum.size;

        let mut p = [0.0f32; PARAMS_FLOATS];
        p[0..16].copy_from_slice(&scene.view_proj);
        for (k, a) in attract.iter().enumerate() {
            p[16 + k * 4..20 + k * 4].copy_from_slice(a);
        }
        if let Some((at, strength)) = scene.well {
            p[28..31].copy_from_slice(&at);
            p[31] = strength;
        }
        match scene.shock {
            Some((at, age)) => {
                p[32..35].copy_from_slice(&at);
                p[35] = age;
            }
            None => p[35] = -1.0,
        }
        for (k, c) in self.palette.colors().iter().enumerate() {
            p[36 + k * 4..39 + k * 4].copy_from_slice(c);
        }
        let blend = if accum.fresh { 1.0 } else { scene.blend };
        let density = (1_048_576.0 / self.count as f32).sqrt();
        p[52] = scene.step_dt;
        p[53] = self.time;
        p[54] = self.count as f32;
        p[55] = self.salt as f32;
        p[56] = width as f32;
        p[57] = height as f32;
        p[58] = 1.25 * scene.scale * self.render_scale;
        // A smaller buffer gathers more stars per pixel; keep the same brightness per area.
        p[59] = 0.1 * density * blend * self.render_scale * self.render_scale;
        // The resolve pass keeps (1 - blend) of the trails and the stars add the same share of
        // their light: the trail buffer is a moving average, equally bright at any frame rate.
        p[60] = blend;
        p[61] = 1.8;
        p[62] = if self.count > 2_000_000 { 1.0 } else { 0.0 };
        let bytes: Vec<u8> = p.iter().flat_map(|f| f.to_ne_bytes()).collect();
        gpu.queue.write_buffer(&self.params, 0, &bytes);

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("galaxy"),
            });
        let groups = self.count.div_ceil(256);
        encoder.clear_buffer(&accum.light, 0, None);
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("galaxy simulation"),
                timestamp_writes: None,
            });
            pass.set_bind_group(0, &accum.compute_group, &[]);
            if self.needs_init {
                pass.set_pipeline(&self.init);
                pass.dispatch_workgroups(groups, 1, 1);
                self.needs_init = false;
            }
            if scene.steps > 0 {
                pass.set_pipeline(&self.simulate);
                for _ in 0..scene.steps {
                    pass.dispatch_workgroups(groups, 1, 1);
                }
            }
            pass.set_pipeline(&self.splat);
            pass.dispatch_workgroups(groups, 1, 1);
        }
        {
            let load = if accum.fresh {
                wgpu::LoadOp::Clear(wgpu::Color::BLACK)
            } else {
                wgpu::LoadOp::Load
            };
            accum.fresh = false;
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("galaxy trails"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &accum.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            let b = f64::from(blend);
            pass.set_blend_constant(wgpu::Color {
                r: b,
                g: b,
                b,
                a: b,
            });
            pass.set_bind_group(0, &self.uniform_group, &[]);
            pass.set_bind_group(1, &accum.light_group, &[]);
            pass.set_pipeline(&self.resolve);
            pass.draw(0..3, 0..1);
        }
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("galaxy composite"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_bind_group(0, &self.uniform_group, &[]);
            pass.set_bind_group(1, &accum.trails_group, &[]);
            pass.set_pipeline(&self.composite);
            pass.draw(0..3, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
    }
}

// ---------------------------------------------------------------------------------------------
// Camera and controls
// ---------------------------------------------------------------------------------------------

type Vec3 = [f32; 3];

fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn scale(a: Vec3, s: f32) -> Vec3 {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn dot(a: Vec3, b: Vec3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn normalize(a: Vec3) -> Vec3 {
    scale(a, 1.0 / dot(a, a).sqrt().max(1e-9))
}

/// An orbit camera around the galaxy's center.
#[derive(Clone, Copy, Debug)]
pub struct Camera {
    /// Angle around the vertical axis, in radians.
    pub yaw: f32,
    /// Angle above the disc, in radians.
    pub pitch: f32,
    /// Distance from the center.
    pub distance: f32,
}

const FOV_Y: f32 = 0.85;

impl Default for Camera {
    fn default() -> Self {
        Camera {
            yaw: 0.7,
            pitch: 0.62,
            distance: 17.0,
        }
    }
}

impl Camera {
    fn eye(&self) -> Vec3 {
        let (sy, cy) = self.yaw.sin_cos();
        let (sp, cp) = self.pitch.sin_cos();
        scale([cp * sy, sp, cp * cy], self.distance)
    }

    /// The camera's basis: forward, right and up.
    fn basis(&self) -> (Vec3, Vec3, Vec3) {
        let f = normalize(sub([0.0; 3], self.eye()));
        let r = normalize(cross(f, [0.0, 1.0, 0.0]));
        let u = cross(r, f);
        (f, r, u)
    }

    /// The view-projection matrix, column-major, for wgpu's 0-to-1 depth range.
    pub fn view_proj(&self, aspect: f32) -> [f32; 16] {
        let eye = self.eye();
        let (f, r, u) = self.basis();
        let view = [
            r[0],
            u[0],
            -f[0],
            0.0, //
            r[1],
            u[1],
            -f[1],
            0.0, //
            r[2],
            u[2],
            -f[2],
            0.0, //
            -dot(r, eye),
            -dot(u, eye),
            dot(f, eye),
            1.0,
        ];
        let (near, far) = (0.05, 400.0);
        let t = 1.0 / (FOV_Y / 2.0).tan();
        let proj = [
            t / aspect,
            0.0,
            0.0,
            0.0, //
            0.0,
            t,
            0.0,
            0.0, //
            0.0,
            0.0,
            far / (near - far),
            -1.0, //
            0.0,
            0.0,
            near * far / (near - far),
            0.0,
        ];
        let mut out = [0.0; 16];
        for c in 0..4 {
            for row in 0..4 {
                out[c * 4 + row] = (0..4).map(|k| proj[k * 4 + row] * view[c * 4 + k]).sum();
            }
        }
        out
    }

    /// Where a point on the surface (in points) looks onto the galaxy's plane, if it does.
    pub fn pick(&self, at: Point, size: SurfaceSize) -> Option<Vec3> {
        let (w, h) = size.logical();
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let nx = (2.0 * at.x / w - 1.0) as f32;
        let ny = (1.0 - 2.0 * at.y / h) as f32;
        let (f, r, u) = self.basis();
        let t = (FOV_Y / 2.0).tan();
        let dir = normalize(add(
            f,
            add(scale(r, nx * t * size.aspect()), scale(u, ny * t)),
        ));
        let eye = self.eye();
        if dir[1].abs() < 1e-4 {
            return None;
        }
        let hit = -eye[1] / dir[1];
        (hit > 0.0).then(|| add(eye, scale(dir, hit)))
    }
}

/// What the keyboard asked for this frame, beyond moving the camera.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Commands {
    /// Space: pause or resume the simulation.
    pub toggle_pause: bool,
    /// R: start a new galaxy.
    pub reset: bool,
}

/// The demo's input layer: drag to orbit, scroll or pinch to zoom, click for a shockwave, hold
/// the right button (or Shift while dragging) for a gravity well, and the keyboard to fly.
#[derive(Debug, Default)]
pub struct Controls {
    /// The camera.
    pub camera: Camera,
    last: Option<Point>,
    press: Option<Point>,
    dragged: bool,
    well: Option<Point>,
    shock: Option<(Vec3, f32)>,
    /// Seconds since the last input, which starts the slow automatic turn after a while.
    idle: f32,
    /// The fingers down, by id, in the order they touched.
    fingers: Vec<(u64, Point)>,
    /// A lone finger that may still turn out to be a tap or a hold.
    tap: Option<Tap>,
    /// The distance between two fingers at the last event, while pinching.
    pinch: Option<f64>,
}

/// A finger that has not moved far since it touched down.
#[derive(Clone, Copy, Debug)]
struct Tap {
    /// Seconds it has been down.
    held: f32,
    /// It moved past the slop, so it orbits and is neither a tap nor a hold.
    moved: bool,
    /// It was held still long enough to become a gravity well.
    holding: bool,
}

/// How far a press may move before it counts as a drag rather than a click, in points.
const CLICK_SLOP: f64 = 4.0;

/// A touch slop: fingers wobble more than a mouse.
const TOUCH_SLOP: f64 = 10.0;

/// How long a still finger takes to become a gravity well, in seconds.
const HOLD: f32 = 0.45;

fn distance(a: Point, b: Point) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

impl Controls {
    /// Fold one frame's events and held keys into the camera and effects.
    pub fn update(
        &mut self,
        events: &[InputEvent],
        input: &InputState,
        size: SurfaceSize,
        delta: Duration,
        running: bool,
    ) -> Commands {
        let dt = delta.as_secs_f32().min(0.1);
        let mut commands = Commands::default();
        for event in events {
            self.idle = 0.0;
            match event {
                InputEvent::PointerPressed {
                    button, position, ..
                } => {
                    self.last = Some(*position);
                    match button {
                        MouseButton::Right => self.well = Some(*position),
                        MouseButton::Left if input.modifiers().shift => {
                            self.well = Some(*position);
                        }
                        MouseButton::Left => {
                            self.press = Some(*position);
                            self.dragged = false;
                        }
                        _ => {}
                    }
                }
                InputEvent::PointerMoved { position } => {
                    if self.well.is_some() {
                        self.well = Some(*position);
                    } else if let (Some(last), Some(start)) = (self.last, self.press) {
                        let (dx, dy) = (position.x - last.x, position.y - last.y);
                        self.camera.yaw -= dx as f32 * 0.006;
                        self.camera.pitch =
                            (self.camera.pitch + dy as f32 * 0.006).clamp(-1.45, 1.45);
                        if (position.x - start.x).hypot(position.y - start.y) > CLICK_SLOP {
                            self.dragged = true;
                        }
                    }
                    self.last = Some(*position);
                }
                InputEvent::PointerReleased { button, position } => {
                    if *button == MouseButton::Left
                        && self.press.take().is_some()
                        && !self.dragged
                        && let Some(at) = self.camera.pick(*position, size)
                    {
                        self.shock = Some((at, 0.0));
                    }
                    if matches!(button, MouseButton::Right | MouseButton::Left) {
                        self.well = None;
                    }
                    self.last = None;
                }
                InputEvent::Scroll { delta, .. } => {
                    let y = match delta {
                        ScrollDelta::Lines { y, .. } => y * 24.0,
                        ScrollDelta::Points { y, .. } => *y,
                    };
                    self.camera.distance =
                        (self.camera.distance * (-(y as f32) * 0.004).exp()).clamp(3.0, 90.0);
                }
                InputEvent::Zoom { delta, .. } => {
                    self.camera.distance =
                        (self.camera.distance / (1.0 + *delta as f32)).clamp(3.0, 90.0);
                }
                InputEvent::Key(k)
                    if k.pressed && !k.repeat && k.modifiers == Modifiers::default() =>
                {
                    match k.code {
                        KeyCode::Space => commands.toggle_pause = true,
                        KeyCode::KeyR => commands.reset = true,
                        _ => {}
                    }
                }
                InputEvent::Touch {
                    id,
                    phase,
                    position,
                } => {
                    self.touch(*id, *phase, *position, size);
                }
                InputEvent::Focus(false) => {
                    self.well = None;
                    self.press = None;
                    self.last = None;
                }
                _ => {}
            }
        }

        let cam = &mut self.camera;
        // Held keys fly the camera, polled once per frame the way a game reads its controller.
        let turn = input.axis(
            &[KeyCode::KeyA, KeyCode::ArrowLeft],
            &[KeyCode::KeyD, KeyCode::ArrowRight],
        );
        let tilt = input.axis(
            &[KeyCode::KeyS, KeyCode::ArrowDown],
            &[KeyCode::KeyW, KeyCode::ArrowUp],
        );
        let zoom = input.axis(
            &[KeyCode::KeyE, KeyCode::Equal],
            &[KeyCode::KeyQ, KeyCode::Minus],
        );
        if turn != 0.0 || tilt != 0.0 || zoom != 0.0 {
            self.idle = 0.0;
        }
        cam.yaw += turn * 1.4 * dt;
        cam.pitch = (cam.pitch + tilt * 1.0 * dt).clamp(-1.45, 1.45);
        cam.distance = (cam.distance * (zoom * 1.2 * dt).exp()).clamp(3.0, 90.0);

        // A lone finger held still becomes a gravity well under it.
        if let (Some(tap), [(_, at)]) = (&mut self.tap, self.fingers.as_slice()) {
            tap.held += dt;
            if !tap.moved && !tap.holding && tap.held >= HOLD {
                tap.holding = true;
                self.well = Some(*at);
            }
        }
        if !self.fingers.is_empty() {
            self.idle = 0.0;
        }

        self.idle += dt;
        if running && self.idle > 4.0 {
            cam.yaw += 0.05 * dt;
        }
        if let Some((_, age)) = &mut self.shock {
            *age += dt;
            if *age > 3.0 {
                self.shock = None;
            }
        }
        commands
    }

    /// One finger on a touch screen: one finger orbits, a tap sends a shockwave, a held finger
    /// pulls stars, and two fingers pinch to zoom.
    fn touch(&mut self, id: u64, phase: TouchPhase, at: Point, size: SurfaceSize) {
        let cam = &mut self.camera;
        match phase {
            TouchPhase::Began => {
                self.fingers.retain(|(f, _)| *f != id);
                self.fingers.push((id, at));
                match self.fingers.as_slice() {
                    [_] => {
                        self.last = Some(at);
                        self.tap = Some(Tap {
                            held: 0.0,
                            moved: false,
                            holding: false,
                        });
                    }
                    [(_, a), (_, b), ..] => {
                        // A second finger turns whatever the first was doing into a pinch.
                        self.tap = None;
                        self.well = None;
                        self.pinch = Some(distance(*a, *b));
                    }
                    [] => {}
                }
            }
            TouchPhase::Moved => {
                if let Some(f) = self.fingers.iter_mut().find(|(f, _)| *f == id) {
                    f.1 = at;
                }
                match self.fingers.as_slice() {
                    [_] => {
                        let holding = self.tap.is_some_and(|t| t.holding);
                        if holding {
                            self.well = Some(at);
                        } else if let Some(last) = self.last {
                            cam.yaw -= (at.x - last.x) as f32 * 0.008;
                            cam.pitch =
                                (cam.pitch + (at.y - last.y) as f32 * 0.008).clamp(-1.45, 1.45);
                        }
                        if let (Some(tap), Some(press)) = (&mut self.tap, self.press) {
                            tap.moved |= distance(press, at) > TOUCH_SLOP;
                        }
                        self.last = Some(at);
                    }
                    [(_, a), (_, b), ..] => {
                        let d = distance(*a, *b);
                        if let Some(before) = self.pinch
                            && d > 1.0
                        {
                            cam.distance = (cam.distance * (before / d) as f32).clamp(3.0, 90.0);
                        }
                        self.pinch = Some(d);
                    }
                    [] => {}
                }
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                self.fingers.retain(|(f, _)| *f != id);
                match self.fingers.as_slice() {
                    [] => {
                        if let Some(tap) = self.tap.take()
                            && phase == TouchPhase::Ended
                            && !tap.moved
                            && !tap.holding
                            && let Some(hit) = cam.pick(at, size)
                        {
                            self.shock = Some((hit, 0.0));
                        }
                        self.well = None;
                        self.pinch = None;
                        self.last = None;
                    }
                    [(_, rest)] => {
                        // Back to one finger: it orbits from here, and is no tap.
                        self.pinch = None;
                        self.last = Some(*rest);
                    }
                    _ => {}
                }
            }
        }
        if phase == TouchPhase::Began && self.fingers.len() == 1 {
            self.press = Some(at);
        }
    }

    /// Whether the controls need more frames even with the simulation paused: a key held, a
    /// finger down, a shockwave or gravity well in progress.
    pub fn animating(&self, input: &InputState) -> bool {
        self.shock.is_some()
            || self.well.is_some()
            || !self.fingers.is_empty()
            || input.any_pressed(&[
                KeyCode::KeyA,
                KeyCode::KeyD,
                KeyCode::KeyW,
                KeyCode::KeyS,
                KeyCode::KeyQ,
                KeyCode::KeyE,
                KeyCode::ArrowLeft,
                KeyCode::ArrowRight,
                KeyCode::ArrowUp,
                KeyCode::ArrowDown,
                KeyCode::Equal,
                KeyCode::Minus,
            ])
    }

    /// The scene for this frame.
    pub fn scene(&self, size: SurfaceSize, steps: u32, step_dt: f32, delta: Duration) -> Scene {
        let well = self
            .well
            .and_then(|p| self.camera.pick(p, size))
            .map(|at| (at, 26.0));
        // Each frame replaces part of the trail buffer, so trails last the same time at any
        // refresh rate. A frame after a pause (zero delta) starts a clean picture.
        let secs = delta.as_secs_f32();
        let blend = if secs <= 0.0 {
            1.0
        } else {
            1.0 - (-secs * 28.0).exp()
        };
        Scene {
            view_proj: self.camera.view_proj(size.aspect()),
            well,
            shock: self.shock,
            steps,
            step_dt,
            blend,
            scale: size.scale as f32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_on_the_disc_starts_a_shockwave_and_a_drag_does_not() {
        let size = SurfaceSize {
            width: 1600,
            height: 1000,
            scale: 2.0,
        };
        let mut c = Controls::default();
        let input = InputState::default();
        let center = Point { x: 400.0, y: 250.0 };
        let click = [
            InputEvent::PointerPressed {
                button: MouseButton::Left,
                position: center,
                clicks: 1,
            },
            InputEvent::PointerReleased {
                button: MouseButton::Left,
                position: center,
            },
        ];
        c.update(&click, &input, size, Duration::from_millis(16), true);
        let (at, _) = c.shock.expect("a click looks at the disc");
        assert!(at[1].abs() < 1e-3, "the hit is on the plane");
        assert!(
            dot(at, at).sqrt() < 1.0,
            "the screen's center looks at the galaxy's"
        );

        let mut c = Controls::default();
        let yaw = c.camera.yaw;
        let drag = [
            InputEvent::PointerPressed {
                button: MouseButton::Left,
                position: center,
                clicks: 1,
            },
            InputEvent::PointerMoved {
                position: Point { x: 460.0, y: 250.0 },
            },
            InputEvent::PointerReleased {
                button: MouseButton::Left,
                position: Point { x: 460.0, y: 250.0 },
            },
        ];
        c.update(&drag, &input, size, Duration::from_millis(16), true);
        assert!(c.shock.is_none());
        assert!(c.camera.yaw < yaw, "dragging right turns the camera");
    }

    #[test]
    fn fingers_tap_for_a_shockwave_hold_for_a_well_and_pinch_to_zoom() {
        let size = SurfaceSize {
            width: 1600,
            height: 1000,
            scale: 2.0,
        };
        let input = InputState::default();
        let frame = Duration::from_millis(16);
        let center = Point { x: 400.0, y: 250.0 };
        let touch = |id, phase, x, y| InputEvent::Touch {
            id,
            phase,
            position: Point { x, y },
        };

        // A quick tap with a little wobble is a tap.
        let mut c = Controls::default();
        let tap = [
            touch(1, TouchPhase::Began, 400.0, 250.0),
            touch(1, TouchPhase::Moved, 403.0, 251.0),
            touch(1, TouchPhase::Ended, 403.0, 251.0),
        ];
        c.update(&tap, &input, size, frame, true);
        assert!(c.shock.is_some(), "a tap on the disc starts a shockwave");
        assert!(c.well.is_none());

        // A finger held still becomes a well that follows it, and lifting it ends both.
        let mut c = Controls::default();
        c.update(
            &[touch(1, TouchPhase::Began, 400.0, 250.0)],
            &input,
            size,
            frame,
            true,
        );
        assert!(c.well.is_none(), "not yet held long enough");
        assert!(c.animating(&input), "a finger down keeps frames coming");
        for _ in 0..40 {
            c.update(&[], &input, size, frame, true);
        }
        assert_eq!(c.well, Some(center));
        c.update(
            &[touch(1, TouchPhase::Moved, 480.0, 300.0)],
            &input,
            size,
            frame,
            true,
        );
        assert_eq!(c.well, Some(Point { x: 480.0, y: 300.0 }));
        c.update(
            &[touch(1, TouchPhase::Ended, 480.0, 300.0)],
            &input,
            size,
            frame,
            true,
        );
        assert!(c.well.is_none());
        assert!(c.shock.is_none(), "a hold is no tap");

        // One finger dragged orbits.
        let mut c = Controls::default();
        let yaw = c.camera.yaw;
        let drag = [
            touch(1, TouchPhase::Began, 400.0, 250.0),
            touch(1, TouchPhase::Moved, 470.0, 250.0),
            touch(1, TouchPhase::Ended, 470.0, 250.0),
        ];
        c.update(&drag, &input, size, frame, true);
        assert!(c.camera.yaw < yaw, "dragging right turns the camera");
        assert!(c.shock.is_none(), "a drag is no tap");

        // Two fingers spreading apart zoom in, and neither counts as a tap.
        let mut c = Controls::default();
        let distance = c.camera.distance;
        let pinch = [
            touch(1, TouchPhase::Began, 350.0, 250.0),
            touch(2, TouchPhase::Began, 450.0, 250.0),
            touch(1, TouchPhase::Moved, 300.0, 250.0),
            touch(2, TouchPhase::Moved, 500.0, 250.0),
            touch(2, TouchPhase::Ended, 500.0, 250.0),
            touch(1, TouchPhase::Ended, 300.0, 250.0),
        ];
        c.update(&pinch, &input, size, frame, true);
        assert!(
            (c.camera.distance - distance / 2.0).abs() < 0.01,
            "doubling the spread halves the distance"
        );
        assert!(c.shock.is_none() && c.well.is_none());
        assert!(!c.animating(&input), "no fingers left");
    }

    /// Draws a small galaxy offscreen and reads it back: the shaders compile on this machine's
    /// GPU, the simulation runs, and stars land in the middle of the picture.
    #[test]
    fn the_galaxy_renders_offscreen() {
        let Ok(gpu) = Gpu::new() else {
            eprintln!("no GPU adapter; skipping");
            return;
        };
        let (w, h) = (256u32, 160u32);
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let mut galaxy = Galaxy::new(&gpu, format, 65_536);
        galaxy.resize(&gpu, w, h);
        let target = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let size = SurfaceSize {
            width: w,
            height: h,
            scale: 1.0,
        };
        let controls = Controls::default();
        for _ in 0..4 {
            let scene = controls.scene(size, 4, (1.0 / STEP_HZ) as f32, Duration::from_millis(16));
            galaxy.render(&gpu, &view, &scene);
        }
        let row = (w * 4).next_multiple_of(256);
        let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(row * h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: None,
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit([encoder.finish()]);
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, |r| r.expect("map"));
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("poll");
        let data = readback.slice(..).get_mapped_range().expect("mapped");
        let luma = |x: u32, y: u32| {
            let i = (y * row + x * 4) as usize;
            u32::from(data[i]) + u32::from(data[i + 1]) + u32::from(data[i + 2])
        };
        let center: u32 = (0..9).map(|k| luma(w / 2 - 4 + k, h / 2)).sum();
        let corner: u32 = (0..9).map(|k| luma(k, 0)).sum();
        assert!(
            center > corner + 300,
            "the core is bright ({center}) against the sky ({corner})"
        );
    }
}
