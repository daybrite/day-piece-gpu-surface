<!--
Copyright © The Daybrite Project
SPDX-License-Identifier: MPL-2.0
-->

# day-piece-gpu-surface

A Day piece that gives your code a native GPU surface inside a Day layout. You draw into it with
wgpu (or Metal, Vulkan, or D3D through raw handles). The piece paces your frames with the
display, hands you raw keyboard, pointer, and gesture input, and tells you when the surface
appears, resizes, and goes away.

Use it for a game, a 3D model viewer, a map engine, a particle system, or a video effect: work
that needs the GPU every frame, next to ordinary native buttons, lists, and pickers.

The piece runs on these toolkits. On the mock backend it builds as a plain leaf, so app tests
still run.

| Toolkit | Feature | The surface | wgpu backend |
|---|---|---|---|
| macOS AppKit | `appkit` | An `NSView` with a `CAMetalLayer` | Metal |
| iOS and iPadOS UIKit | `uikit` | A `UIView` with a `CAMetalLayer` | Metal |
| Android | `material` | A `SurfaceView` and its `ANativeWindow` | Vulkan, or GLES |
| Windows WinUI 3 | `winui` | A `SwapChainPanel` | D3D12 |
| HarmonyOS ArkUI | `arkui` | An `XComponent` and its `OHNativeWindow` | Vulkan, or GLES |
| Qt on Linux and macOS | `qt` | A native `QWindow` in a widget container | Vulkan or Metal |
| GTK on Linux and macOS | `gtk` | Frames copied into a `GtkDrawingArea` | Vulkan or Metal |
| Web | `dom` | A `<canvas>` element | WebGPU |

On the web the piece needs a browser with WebGPU. wgpu reaches WebGPU through `wasm-bindgen`,
so the companion crate asks Day's web build for it: `day build -t web-dom` runs the matching
`wasm-bindgen` CLI over the app, and installs it into Day's cache the first time.

## The crates

- `day-piece-gpu-surface` is the piece: the surface, frame pacing, input, and lifecycle. It does
  not depend on any GPU library.
- `day-piece-gpu-surface-wgpu` (in `crates/wgpu/`) adds a shared wgpu device (`Gpu`) and a swap chain
  per surface (`WgpuSurface`) that handles lost and outdated surfaces for you.
  Enable its optional `galaxy` feature to mount `day_piece_gpu_surface_wgpu::galaxy_page()`,
  the interactive page shared by the [Galaxy demo](demo/) and Day-Showcase.

```toml
[dependencies]
day-piece-gpu-surface = "0.*"
day-piece-gpu-surface-wgpu = "0.*"
```

## Use

Implement `SurfaceHandler`, wrap it in a `GpuSurface`, and show it with `gpu_surface`:

```rust
use day::prelude::*;
use day_piece_gpu_surface::{
    gpu_surface, Frame, GpuSurface, Redraw, SurfaceHandler, SurfaceSize, SurfaceTarget,
};
use day_piece_gpu_surface_wgpu::{Gpu, WgpuSurface};

#[derive(Default)]
struct Viewer {
    gpu: Option<Gpu>,
    swap: Option<WgpuSurface>,
}

impl SurfaceHandler for Viewer {
    fn attach(&mut self, target: &SurfaceTarget, size: SurfaceSize) {
        if self.gpu.is_none() {
            self.gpu = Gpu::new().ok();
        }
        if let Some(gpu) = &self.gpu {
            self.swap = WgpuSurface::new(gpu, target, size).ok();
        }
    }

    fn resize(&mut self, size: SurfaceSize) {
        if let (Some(gpu), Some(swap)) = (&self.gpu, &mut self.swap) {
            swap.resize(gpu, size);
        }
    }

    fn frame(&mut self, _frame: &mut Frame<'_>) -> Redraw {
        let (Some(gpu), Some(swap)) = (&self.gpu, &mut self.swap) else {
            return Redraw::Wait;
        };
        let Some(target) = swap.acquire(gpu) else {
            return Redraw::Continue;
        };
        let view = target.view();
        // Encode and submit render passes that draw into `view` here.
        swap.present(gpu, target);
        Redraw::Wait
    }

    fn detach(&mut self) {
        self.swap = None;
    }
}

fn page() -> impl Piece {
    let viewer = GpuSurface::new(Viewer::default());
    column((
        button("Redraw").action({
            let viewer = viewer.clone();
            move || viewer.request_redraw()
        }),
        gpu_surface(&viewer).grow(Dimension::Both),
    ))
}
```

In a browser a device only arrives asynchronously, so `Gpu::new` is not available there. Request
it with `Gpu::request(GpuOptions::default())` from `day::task`, and build the swap chain when it
arrives, keeping the target that `attach` gave you until then. The demo does this on every
platform, which keeps one code path.

The surface fills the space its container gives it. Size it with Day's decorators, and label it
for VoiceOver with `.a11y(|a| a.label(...))`.

## Frames

`frame` runs on the display's refresh through `day::frame`, which uses each toolkit's own
display clock (`CADisplayLink` on Apple platforms, `Choreographer` on Android, the GTK and Qt
frame clocks, and so on). It runs on the UI thread, inside one reactive batch. What it returns
decides what happens next:

- `Redraw::Continue` asks for the next frame. Return it while something moves.
- `Redraw::Wait` stops asking. The surface draws nothing and costs nothing until
  `GpuSurface::request_redraw` is called, or input arrives (turn that off with
  `wake_on_input(false)`).

`Frame` carries the timing (`delta`, the display's target timestamp, a frame index), the
surface size in pixels and points, the input events since the last frame, and the input state
after them. Code outside the handler reaches it through `GpuSurface::with`.

`GpuSurface::redraw_now` draws a frame at once, in the current turn of the UI loop, rather
than at the next display frame. Use it when the surface's picture must move in step with Day
content drawn over it: a canvas recorded in the same turn reaches the screen with the next
display frame, and so does a frame drawn this way, where `request_redraw` would show it one
display frame later. It falls back to `request_redraw` until a surface is attached, and while
the handler is already drawing.

`attach` is called on the next turn of the UI loop once the native surface exists and has a
size, because toolkits report that from inside their layout passes. On Android and HarmonyOS
the surface goes away when the app moves to the background, and on a foldable when the app
moves between screens, and comes back later: expect `detach` and `attach` to repeat. `detach`
runs at once, even during layout, so release GPU objects there and leave Day state alone.

## Input

The piece reports input two ways, and a game usually wants both:

- `frame.events()` lists what happened since the last frame, in order: `PointerPressed` with a
  click count, `Scroll` with line or precise point deltas and the gesture phase, `Zoom` and
  `Rotate` from the trackpad, `Touch` with a finger's id and phase, `Key` with a `KeyCode` and
  the typed text, and `Focus`.
- `frame.input()` is an `InputState` to poll: `is_pressed(KeyCode::KeyW)`,
  `axis(&[KeyCode::KeyA], &[KeyCode::KeyD])`, `is_button_down`, `pointer`, `touches`, and
  `modifiers`.

Touch screens report fingers as `Touch` events, not as a pointer, so a game can tell a tap from
a click and follow several fingers at once.

`KeyCode` names physical keys after the W3C `KeyboardEvent.code` values, so WASD stays WASD on
an AZERTY keyboard. The surface takes keyboard focus when clicked. Losing focus, or the window
losing key status, releases every held key, so a game never sees a key stuck down.

## A base for a game engine

The piece covers what a game engine needs from the platform, and nothing above that:

| The piece provides | An engine built on it adds |
|---|---|
| A native surface and its pixel size and scale | A renderer, materials, and a scene graph |
| Display-paced frames that stop when idle | The game loop, using `FixedStep` |
| Raw input as events and pollable state | Action maps and controller bindings |
| Attach, resize, and detach | Asset loading and GPU resource lifetimes |

`FixedStep` runs a simulation at a fixed rate whatever the display does: on a 120 Hz display
and on a 60 Hz one, `FixedStep::new(120.0).advance(frame.delta())` returns the number of steps
to run and the fraction left over for interpolation. A cap on steps per frame keeps a long
stall from turning into a burst of catch-up work.

The handler owns its GPU objects, so one `Gpu` can serve several surfaces, and an engine can
keep its device across a surface's detach and attach. The demo's renderer has no Day code in
it, which is the split an engine would keep.

## Other GPU APIs

`SurfaceTarget` carries the native handles: the view and its `CAMetalLayer` on Apple platforms,
the `ANativeWindow` on Android, the `ISwapChainPanelNative` on WinUI, the `OHNativeWindow` on
HarmonyOS, the native window (an X11 window or an `NSView`) on Qt, and on the web the value of
the canvas's `data-raw-handle` attribute.
`raw_window_handle()` and `raw_display_handle()` return `raw-window-handle` 0.6 values for any
library that takes them, and `metal_layer()` returns the layer for Metal code. A WinUI panel
takes a composition swap chain (`IDXGIFactory2::CreateSwapChainForComposition`), set with
`ISwapChainPanelNative::SetSwapChain`.

GTK has no native surface to give: its target is `SurfaceTarget::Frames`, and you hand each
finished frame to its `FrameSink` as BGRA pixels in memory. `WgpuSurface` does this for you.

## Limits

- One view shows a surface at a time. A second `gpu_surface` of the same surface stays blank.
- Day draws nothing over the surface's pixels from inside the piece. Put Day pieces over it with
  `overlay_aligned`, as the demo does with its hint.
- On GTK each frame is copied from the GPU to memory and back, which costs more than drawing
  into a native surface, and more the larger the surface. Sharing GPU buffers with GTK through
  dmabuf textures is the planned faster path.
- On Qt the surface is a native window inside a widget container. It draws over any widget
  layered on top of it, so the demo's hint does not show there, and Day's screenshots, which use
  `QWidget::grab`, show the surface as an empty area. Qt on Wayland is not supported; run Qt
  apps on X11 (`QT_QPA_PLATFORM=xcb`).
- `Gpu::request` fails in the iOS Simulator with `Error::Simulator`. wgpu 31.0.1 aborts the app
  when it opens a Metal device there; the fix is merged upstream and waits for a wgpu release.
  Run on a device meanwhile.
- On the web, the browser paces frames. Safari ran the demo at 60 fps on a 120 Hz display where
  the native app runs at 120. A browser without WebGPU gets no surface.

## Demo

`demo/` is Galaxy, a spiral galaxy of up to 4,194,304 stars simulated and drawn on the GPU every
frame, next to native Day controls. On an M1 Max, in a release build, it holds 120 fps at 1M
stars using 185 MB of memory, and 120 fps at 4M stars using about 300 MB. On a Galaxy Z Fold5
it holds 120 fps at 1M stars, and in Safari 60 fps at 1M stars. See
[demo/README.md](demo/README.md).

## Tests

```sh
cargo test --features appkit            # unit tests, the mock backend, and the AppKit host
cargo clippy --workspace --all-targets --features appkit -- -D warnings
```

Run Clippy once for each toolkit feature on a target that builds it: `uikit` for
`aarch64-apple-ios`, `material` for `aarch64-linux-android`, `winui` on Windows, `arkui` for
the OpenHarmony targets, `qt` and `gtk` on Linux and macOS, and `dom` for
`wasm32-unknown-unknown` (with `RUSTFLAGS='--cfg getrandom_backend="custom"'`, as Day's web
build sets). The Qt and WinUI features
compile a small C++ shim in `build.rs`.

`tests/appkit-host.rs` drives the AppKit view with real `NSEvent`s in a window that is never
shown. The demo's walkthrough (`demo/dayscript/demo.yaml`) runs the app on screen.
