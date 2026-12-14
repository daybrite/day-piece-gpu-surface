<!--
Copyright © The Daybrite Project
SPDX-License-Identifier: MPL-2.0
-->

# Galaxy

The demo app for [`day-piece-gpu-surface`](..): a spiral galaxy of up to 4,194,304 stars,
simulated and drawn on the GPU every frame, inside a Day window with native controls around it.
The app mounts the same [Galaxy page](../crates/wgpu/src/galaxy/mod.rs) as Day-Showcase.

## Run it

```sh
day launch -t macos-appkit --profile release
day launch -t macos-appkit --script dayscript/demo.yaml
```

The same commands run the other targets in `Day.toml`: `ios-uikit`, `android-material`,
`windows-winui`, `harmony-arkui`, `macos-qt`, `linux-qt`, `macos-gtk`, `linux-gtk`, and
`web-dom`, which opens the demo in your default browser.

Use the release profile when you look at frame rates. The walkthrough switches the star count,
palette, and speed, pauses and resumes, and saves screenshots under `build/day/screenshots/`.

## Controls

- Drag to orbit the camera, and scroll or pinch to zoom.
- Click the disc to send a shockwave through it.
- Right-drag, or Shift-drag, to pull stars into a gravity well that follows the pointer.
- W, A, S, and D (or the arrow keys) fly the camera, Q and E zoom, Space pauses, and R starts a
  new galaxy.

On a touch screen:

- Drag one finger to orbit, and pinch with two to zoom.
- Tap the disc to send a shockwave through it.
- Touch and hold to make a gravity well that follows your finger.

Phones and tablets open at 262,144 stars and draw the star light at half the screen's
resolution, which keeps older devices smooth. Desktops open at 1,048,576 stars at full
resolution. The toolbar changes the count everywhere.

The toolbar picks 256K, 1M, or 4M stars and one of three palettes, sets the simulation speed,
and shows the frame rate, the star count, and the app's memory footprint, sampled twice a
second. On Apple platforms that is the figure Xcode's memory gauge shows. On Android it leaves
out most graphics memory, so it barely changes with the star count. In a browser it is only the
app's WebAssembly memory, about 1 MB, because the stars live in GPU memory the page cannot see. Paused, the app draws no frames at all, and the
label says so.

## How it draws

Each frame runs on the GPU in four steps:

1. A compute pass moves every star under the gravity of the core, two orbiting satellites, the
   pointer's well, and any shockwave, at a fixed 120 steps per second of galaxy time.
2. A second compute pass adds each star's light into a per-pixel buffer with atomic adds. It
   spreads each star over its four nearest pixels, or puts it in one pixel at 4M stars, where
   the neighbors fill the gaps and a quarter of the atomic adds keeps the frame under 8.3 ms.
3. A full-screen pass folds that light into a half-float trail buffer, which keeps a short
   motion trail behind each star at any frame rate.
4. A last pass adds a soft glow and tone-maps the result onto the screen.

Stars are not drawn as triangles. On Apple GPUs, millions of tiny triangles make the tiler store
every vertex's outputs for the frame, which took 1.3 GB at 4M stars; the splat needs one buffer
the size of the screen.

Spiral arms stay put because stars are born on them. Disc stars live a few seconds of galaxy
time, start bright and blue on an arm that turns as one pattern, and dim and redden as they
drift away; then they are born again. With plain orbits the faster inner stars wind the arms
into rings within seconds.

[The renderer and camera controls](../crates/wgpu/src/galaxy/renderer.rs) run the [GPU shader](../crates/wgpu/src/galaxy/galaxy.wgsl).
[The shared Day page](../crates/wgpu/src/galaxy/mod.rs) connects them to the native surface and controls through `SurfaceHandler`.

## Numbers

On an M1 Max with the release profile, at the default window size (2144 × 1144 pixels):

| Stars | Frame rate | Memory |
|---|---|---|
| 262,144 | 120 fps | 162 MB |
| 1,048,576 | 120 fps | 185 MB |
| 4,194,304 | 120 fps | 297 MB |

On other devices, with the release profile, at the device's full screen:

| Device | Stars | Frame rate | Memory |
|---|---|---|---|
| Galaxy Z Fold5, inner screen (Vulkan) | 262,144 | 120 fps | 195 MB |
| Galaxy Z Fold5, inner screen | 1,048,576 | 116–120 fps | |
| Galaxy Z Fold5, inner screen | 4,194,304 | 19 fps | |
| Galaxy Z Fold5, cover screen | 262,144 | 60 fps (the screen's rate) | |
| iPad Air 2 (A8X, iOS 15), half resolution | 262,144 | 20 fps | 73 MB |
| iPad Air 2, full resolution | 262,144 | 15 fps | 111 MB |
| Safari on the M1 Max (WebGPU) | 1,048,576 | 60 fps | |

The iPad Air 2 spends most of each frame moving stars, so fewer stars help it more than a
smaller light buffer.
