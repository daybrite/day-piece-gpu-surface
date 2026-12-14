// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! The demo for `day-piece-gpu-surface`: a spiral galaxy of up to four million stars, simulated
//! and drawn on the GPU at the display's refresh rate, inside an ordinary Day page. The controls
//! above it are native, and so is the hint drawn over it.
//!
//! The page and the surface talk in both directions. The segmented controls, the slider and
//! the buttons change what the handler draws; Space and R on the surface's keyboard pause and
//! reset the galaxy, and the native Pause button follows.

mod renderer;

use crate::{Error, Gpu, GpuOptions, WgpuSurface};
use day::prelude::*;
use day::reactive::bind;
use day_piece_gpu_surface::{
    FixedStep, Frame, GpuSurface, Redraw, SurfaceHandler, SurfaceSize, SurfaceTarget, gpu_surface,
};
use renderer::{COUNTS, Controls, Galaxy, Palette, STEP_HZ};
use std::time::Duration;

day_localization_ui::locales!();

/// What the native page shows about the surface.
#[derive(Clone, Copy)]
struct Hud {
    fps: Signal<i64>,
    idle: Signal<bool>,
    paused: Signal<bool>,
    failed: Signal<Option<Failure>>,
}

/// Why the galaxy cannot draw, for the message over the surface.
#[derive(Clone, Copy, PartialEq)]
enum Failure {
    /// No adapter, no device, or no surface.
    NoGpu,
    /// A device that cannot run the galaxy's compute passes.
    NoCompute,
}

/// The surface's handler: the galaxy, its swap chain, and the input layer.
struct GalaxyView {
    gpu: Option<Gpu>,
    /// The surface that attached before the device arrived, built once it does.
    pending: Option<(SurfaceTarget, SurfaceSize)>,
    swap: Option<WgpuSurface>,
    galaxy: Option<Galaxy>,
    controls: Controls,
    fixed: FixedStep,
    count: u32,
    palette: Palette,
    speed: f64,
    reset: bool,
    hud: Hud,
    meter: Meter,
}

/// Frames per second, measured over half-second windows.
#[derive(Default)]
struct Meter {
    frames: u32,
    since: Option<Duration>,
}

impl Meter {
    fn tick(&mut self, now: Duration) -> Option<i64> {
        self.frames += 1;
        let since = *self.since.get_or_insert(now);
        let elapsed = now.saturating_sub(since).as_secs_f64();
        if elapsed < 0.5 {
            return None;
        }
        let fps = (f64::from(self.frames - 1) / elapsed).round() as i64;
        self.frames = 1;
        self.since = Some(now);
        Some(fps)
    }
}

impl GalaxyView {
    fn new(hud: Hud) -> Self {
        GalaxyView {
            gpu: None,
            pending: None,
            swap: None,
            galaxy: None,
            controls: Controls::default(),
            fixed: FixedStep::new(STEP_HZ).max_steps(6),
            count: FIRST_COUNT,
            palette: Palette::default(),
            speed: 1.0,
            reset: false,
            hud,
            meter: Meter::default(),
        }
    }
}

impl GalaxyView {
    /// The device the page asked for arrived, or could not be made. A surface that attached
    /// while it was on its way gets its swap chain now.
    fn gpu_ready(&mut self, gpu: Result<Gpu, Error>) {
        match gpu {
            Ok(gpu) if !Galaxy::supported(&gpu) => {
                eprintln!(
                    "galaxy: {} cannot run compute shaders",
                    gpu.adapter.get_info().name
                );
                self.hud.failed.set(Some(Failure::NoCompute));
            }
            Ok(gpu) => {
                self.gpu = Some(gpu);
                if let Some((target, size)) = self.pending.take() {
                    self.build(&target, size);
                }
            }
            Err(e) => {
                eprintln!("galaxy: {e}");
                self.hud.failed.set(Some(Failure::NoGpu));
            }
        }
    }

    fn build(&mut self, target: &SurfaceTarget, size: SurfaceSize) {
        let Some(gpu) = &self.gpu else { return };
        match WgpuSurface::new(gpu, target, size) {
            Ok(swap) => {
                let count = self.count;
                let galaxy = self
                    .galaxy
                    .get_or_insert_with(|| Galaxy::new(gpu, swap.format(), count));
                galaxy.set_render_scale(gpu, RENDER_SCALE);
                galaxy.resize(gpu, size.width, size.height);
                self.swap = Some(swap);
            }
            Err(e) => {
                eprintln!("galaxy: {e}");
                self.hud.failed.set(Some(Failure::NoGpu));
            }
        }
    }
}

impl SurfaceHandler for GalaxyView {
    fn attach(&mut self, target: &SurfaceTarget, size: SurfaceSize) {
        if self.gpu.is_some() {
            self.build(target, size);
        } else {
            self.pending = Some((*target, size));
        }
    }

    fn resize(&mut self, size: SurfaceSize) {
        if let Some((_, pending)) = &mut self.pending {
            *pending = size;
        }
        let (Some(gpu), Some(swap), Some(galaxy)) = (&self.gpu, &mut self.swap, &mut self.galaxy)
        else {
            return;
        };
        swap.resize(gpu, size);
        galaxy.resize(gpu, size.width, size.height);
    }

    fn frame(&mut self, frame: &mut Frame<'_>) -> Redraw {
        let (Some(gpu), Some(swap), Some(galaxy)) = (&self.gpu, &mut self.swap, &mut self.galaxy)
        else {
            return Redraw::Wait;
        };
        galaxy.set_count(gpu, self.count);
        galaxy.set_palette(self.palette);
        if std::mem::take(&mut self.reset) {
            galaxy.reset();
        }

        let mut paused = self.hud.paused.get_untracked();
        let commands = self.controls.update(
            frame.events(),
            frame.input(),
            frame.size(),
            frame.delta(),
            !paused,
        );
        if commands.toggle_pause {
            paused = !paused;
            self.hud.paused.set(paused);
        }
        if commands.reset {
            galaxy.reset();
        }
        let steps = if paused {
            self.fixed.reset();
            0
        } else {
            self.fixed.advance(frame.delta().mul_f64(self.speed)).count
        };
        let scene = self
            .controls
            .scene(frame.size(), steps, (1.0 / STEP_HZ) as f32, frame.delta());
        if let Some(target) = swap.acquire(gpu) {
            galaxy.render(gpu, &target.view(), &scene);
            swap.present(gpu, target);
        }

        if let Some(fps) = self.meter.tick(frame.timing().timestamp) {
            self.hud.fps.set(fps);
        }
        if self.hud.idle.get_untracked() {
            self.hud.idle.set(false);
        }
        if !paused || self.controls.animating(frame.input()) {
            Redraw::Continue
        } else {
            // Nothing moves: no more frames until input, a resize or a control asks for one.
            self.hud.idle.set(true);
            self.meter = Meter::default();
            Redraw::Wait
        }
    }

    fn detach(&mut self) {
        // The galaxy and the device outlive the swap chain, so the stars carry on when the
        // surface comes back.
        self.swap = None;
        self.pending = None;
    }
}

/// The page. Each control has an id, so `dayscript/demo.yaml` can find it.
/// Phones and tablets start with fewer stars and draw the light at half resolution: their
/// screens are dense enough that it looks the same, and a 2014 iPad runs at 20 fps instead of 5.
const MOBILE: bool = cfg!(any(
    target_os = "ios",
    target_os = "android",
    target_env = "ohos"
));

/// The star count the demo opens with.
const FIRST_COUNT: u32 = if MOBILE { COUNTS[0] } else { COUNTS[1] };

/// The share of the screen's width and height the light buffers have.
const RENDER_SCALE: f32 = if MOBILE { 0.5 } else { 1.0 };

/// The interactive Galaxy simulation with its native controls and frame statistics.
pub fn galaxy_page() -> impl Piece {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(res::locales::register);
    let hud = Hud {
        fps: Signal::new(0),
        idle: Signal::new(false),
        paused: Signal::new(false),
        failed: Signal::new(None),
    };
    let count = Signal::new(FIRST_COUNT);
    let palette = Signal::new(Palette::default());
    let speed = Signal::new(1.0);
    let galaxy = GpuSurface::new(GalaxyView::new(hud));
    // The device arrives asynchronously in a browser and at once everywhere else; one path
    // serves both.
    let g = galaxy.clone();
    let request = day::task(async move {
        let gpu = Gpu::request(GpuOptions::default()).await;
        g.with(|v| v.gpu_ready(gpu));
        g.request_redraw();
    });

    Scope::current().on_cleanup(move || request.abort());

    // The native controls write the handler's settings and ask for a frame, which matters
    // while the galaxy is paused and the surface is waiting.
    let g = galaxy.clone();
    bind(
        move || count.get(),
        move |n: &u32| {
            g.with(|v| v.count = *n);
            g.request_redraw();
        },
    );
    let g = galaxy.clone();
    bind(
        move || palette.get(),
        move |p: &Palette| {
            g.with(|v| v.palette = *p);
            g.request_redraw();
        },
    );
    let g = galaxy.clone();
    bind(
        move || speed.get(),
        move |s: &f64| {
            g.with(|v| v.speed = *s);
        },
    );

    // The process's memory footprint (what Xcode's memory gauge shows), sampled twice a second
    // on a timer rather than per frame, so it keeps reporting while the galaxy waits.
    let memory = Signal::new(0i64);
    let sample = day::task(async move {
        loop {
            if let Some(bytes) = day_core::lifecycle::resident_memory() {
                memory.set((bytes / (1024 * 1024)) as i64);
            }
            day::sleep(500).await;
        }
    });

    Scope::current().on_cleanup(move || sample.abort());

    let stats = move || {
        let stars = i64::from(count.get());
        if hud.idle.get() {
            res::str::demo_idle(stars).format()
        } else {
            res::str::demo_stats(res::str::DemoStats {
                fps: hud.fps.get(),
                stars,
            })
            .format()
        }
    };
    let g = galaxy.clone();
    let toggle = move || {
        let paused = !hud.paused.get_untracked();
        hud.paused.set(paused);
        // Paused means no frames from here, which is also true of a surface that never drew
        // (no GPU). A frame that still runs while something animates clears it again.
        hud.idle.set(paused);
        g.request_redraw();
    };
    let g = galaxy.clone();
    let reset = move || {
        g.with(|v| v.reset = true);
        g.request_redraw();
    };

    column((
        row((
            label(res::str::app_title())
                .font(Font::Title2)
                .id(id!(demo_title)),
            label(stats).tabular().secondary().id(id!(demo_stats)),
            label(move || res::str::demo_memory(memory.get()).format())
                .tabular()
                .secondary()
                .id(id!(demo_memory)),
        ))
        .align(VAlign::Center)
        .spacing(Space::L)
        .fit(RowFit::Wrap { run_spacing: 4.0 }),
        row((
            picker(
                count,
                [
                    (COUNTS[0], res::str::demo_stars_quarter()),
                    (COUNTS[1], res::str::demo_stars_one()),
                    (COUNTS[2], res::str::demo_stars_four()),
                ],
            )
            .segmented()
            .id(id!(demo_count)),
            picker(
                palette,
                [
                    (Palette::Nebula, res::str::demo_nebula()),
                    (Palette::Ember, res::str::demo_ember()),
                    (Palette::Aurora, res::str::demo_aurora()),
                ],
            )
            .segmented()
            .id(id!(demo_palette)),
            row((
                label(res::str::demo_speed()),
                slider(speed)
                    .range(0.1..=4.0)
                    .width(140.0)
                    .id(id!(demo_speed)),
            ))
            .spacing(Space::M),
            row((
                button(move || {
                    if hud.paused.get() {
                        res::str::demo_resume()
                    } else {
                        res::str::demo_pause()
                    }
                })
                .action(toggle)
                .id(id!(demo_pause)),
                button(res::str::demo_reset())
                    .action(reset)
                    .id(id!(demo_reset)),
            ))
            .spacing(Space::M),
        ))
        .spacing(Space::M)
        // A phone or a folded Fold has no room for every control on one line.
        .fit(RowFit::Wrap { run_spacing: 8.0 }),
        gpu_surface(&galaxy)
            .id(id!(demo_piece))
            .a11y(|a| a.label(res::str::demo_surface_label()))
            // Behind the surface: what shows where nothing drew, as on a browser's transparent
            // canvas without WebGPU, and what keeps the no-GPU message legible.
            .background(Color::BLACK)
            .overlay_aligned(
                Alignment::BottomLeading,
                label(if MOBILE {
                    res::str::demo_hint_touch()
                } else {
                    res::str::demo_hint()
                })
                .font(Font::Footnote)
                .color(Color::rgba(1.0, 1.0, 1.0, 0.85))
                .padding(Insets::symmetric(10.0, 5.0))
                .background(Color::rgba(0.0, 0.0, 0.0, 0.45))
                .corner_radius(8.0)
                .padding(Space::M)
                .id(id!(demo_hint)),
            )
            .overlay_aligned(
                Alignment::Center,
                when(
                    move || hud.failed.get().is_some(),
                    move || {
                        label(move || match hud.failed.get() {
                            Some(Failure::NoCompute) => res::str::demo_no_compute(),
                            _ => res::str::demo_no_gpu(),
                        })
                        .color(Color::WHITE)
                        .id(id!(demo_no_gpu))
                    },
                ),
            )
            // Outermost, so the overlays' wrapper takes the room too.
            .grow(Dimension::Both),
    ))
    .spacing(Space::M)
    .padding(Space::L)
}
