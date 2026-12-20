// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! day-piece-gpu-surface: a Day leaf that hands app code a native GPU drawing surface.
//!
//! Day lays the surface out like any other piece. Native controls stay native around it, and the
//! app draws the content with the GPU API of its choice: wgpu through the companion crate
//! `day-piece-gpu-surface-wgpu`, or Metal, Vulkan or D3D directly through the raw handles in
//! [`SurfaceTarget`].
//!
//! The app implements [`SurfaceHandler`]. The piece calls it when a native surface exists
//! ([`SurfaceHandler::attach`]), before a frame after the size changed
//! ([`SurfaceHandler::resize`]), once per display frame ([`SurfaceHandler::frame`]), and when the
//! surface goes away ([`SurfaceHandler::detach`]).
//!
//! ```ignore
//! let galaxy = GpuSurface::new(Galaxy::default());
//! column((
//!     button("Reset").action({ let g = galaxy.clone(); move || { g.with(Galaxy::reset); } }),
//!     gpu_surface(&galaxy).grow(Dimension::Both),
//! ))
//! ```
//!
//! # Frames
//!
//! Frames come from the window's [`day_core::frame::FrameClock`], so they follow the display's
//! refresh, pause when the app goes to the background, and stop when nothing needs them. Each
//! call to [`SurfaceHandler::frame`] returns [`Redraw::Continue`] to get another frame, or
//! [`Redraw::Wait`] to stop until something asks for one: input on the surface (unless
//! [`GpuSurface::wake_on_input`] turned that off), a resize, or [`GpuSurface::request_redraw`].
//! A game returns `Continue`; a viewer returns `Wait` once its picture settles.
//!
//! # Input, for engines
//!
//! The surface collects raw input itself: pointer buttons and motion, wheel and trackpad
//! scrolling, pinch and rotate, fingers on a touch screen, and physical key presses with their
//! text. A frame carries the events that arrived since the previous frame ([`Frame::events`])
//! and the state they leave behind ([`Frame::input`]: keys, buttons and fingers held, the
//! pointer, modifiers), so a game loop can poll it the way it would poll a window system.
//! [`FixedStep`] turns the frame's elapsed time into fixed simulation steps. Everything here is
//! free of Day's reactive types, so an engine can sit on top of it and keep its own update model.

use day_core::frame::{FrameClock, FrameHandle};
use day_core::{BuildCx, Flex, Piece, RNode};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ops::ControlFlow;
use std::ptr::NonNull;
use std::rc::{Rc, Weak};
use std::time::Duration;

pub use day_spec::Point;
pub use raw_window_handle;
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};

/// The piece kind key every backend renderer registers under.
pub const KIND: &str = "dev.daybrite.gpusurface";

// ---------------------------------------------------------------------------------------------
// Surface description
// ---------------------------------------------------------------------------------------------

/// The drawable size of a surface: physical pixels, and the scale from points to pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceSize {
    /// Width in physical pixels.
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
    /// Physical pixels per point (2.0 on a Retina display).
    pub scale: f64,
}

impl SurfaceSize {
    /// The size in points, the unit of Day's layout and of input positions.
    pub fn logical(&self) -> (f64, f64) {
        (
            f64::from(self.width) / self.scale,
            f64::from(self.height) / self.scale,
        )
    }

    /// Width over height, or 1.0 for an empty surface.
    pub fn aspect(&self) -> f32 {
        if self.height == 0 {
            1.0
        } else {
            self.width as f32 / self.height as f32
        }
    }

    /// Whether either side is zero pixels. Nothing can be drawn into an empty surface, and the
    /// piece sends no frames while the surface is empty.
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// The native object a renderer draws into. It is valid from [`SurfaceHandler::attach`] until
/// [`SurfaceHandler::detach`]; drop everything made from it before `detach` returns.
#[non_exhaustive]
#[derive(Clone, Copy, Debug)]
pub enum SurfaceTarget {
    /// An AppKit `NSView` whose backing layer is a `CAMetalLayer`. The piece keeps the layer's
    /// `contentsScale` in step with the display; the renderer sets its drawable size, which wgpu
    /// does when it configures the surface.
    AppKit {
        /// The `NSView`.
        view: NonNull<c_void>,
        /// The view's `CAMetalLayer`.
        layer: NonNull<c_void>,
    },
    /// A UIKit `UIView` whose layer class is `CAMetalLayer`. As on AppKit, the piece keeps the
    /// layer's `contentsScale` in step with the screen and the renderer sets its drawable size.
    UiKit {
        /// The `UIView`.
        view: NonNull<c_void>,
        /// The view's `CAMetalLayer`.
        layer: NonNull<c_void>,
    },
    /// An Android `ANativeWindow` from a `SurfaceView`'s `Surface`, for Vulkan (or EGL). The
    /// piece holds a reference to it from attach until detach returns.
    Android {
        /// The `ANativeWindow`.
        window: NonNull<c_void>,
    },
    /// A WinUI `SwapChainPanel`, as its `ISwapChainPanelNative` interface pointer. Make the swap
    /// chain for composition at the panel's size in pixels, and give it the inverse of the
    /// panel's scale as its matrix transform so it draws one pixel per pixel; the wgpu companion
    /// does both.
    SwapChainPanel {
        /// The `ISwapChainPanelNative` pointer, borrowed.
        panel: NonNull<c_void>,
    },
    /// A HarmonyOS `OHNativeWindow` from an `XComponent`'s surface, for Vulkan through
    /// `VK_OHOS_surface`. The piece holds it from attach until detach returns.
    Ohos {
        /// The `OHNativeWindow`.
        window: NonNull<c_void>,
    },
    /// A native window of its own, such as the `QWindow` inside a Qt window container.
    Window {
        /// The window.
        window: RawWindowHandle,
        /// The display it is on.
        display: RawDisplayHandle,
    },
    /// A `<canvas>` element on the web, carrying `data-raw-handle="<canvas>"` so WebGPU code
    /// finds it from a raw `Web` window handle.
    Web {
        /// The value of the canvas's `data-raw-handle` attribute.
        canvas: u32,
    },
    /// No surface to draw into: render offscreen and hand each finished frame to the sink, which
    /// shows it. GTK uses this, at the cost of a copy through memory per frame.
    Frames(FrameSink),
    /// No native surface: the mock backend and tests. A renderer can draw offscreen instead.
    Headless,
}

/// Where a renderer without a native surface hands its frames ([`SurfaceTarget::Frames`]).
/// Valid while the target is; frames presented after `detach` are dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSink {
    surface: u64,
}

/// A presenter, as a toolkit's glue registers it for one surface.
type Presenter = Box<dyn Fn(&[u8], u32, u32, usize)>;

impl FrameSink {
    /// The sink of one surface, for a toolkit's glue.
    #[doc(hidden)]
    pub fn new(surface: u64) -> Self {
        FrameSink { surface }
    }

    /// Show a frame: `height` rows of `width` pixels, `stride` bytes from the start of one row
    /// to the next. Each pixel is four bytes in the order blue, green, red, alpha, sRGB encoded,
    /// with the color premultiplied by alpha.
    pub fn present(&self, pixels: &[u8], width: u32, height: u32, stride: usize) {
        let presenter = PRESENTERS.with(|p| p.borrow().get(&self.surface).cloned());
        if let Some(present) = presenter {
            present(pixels, width, height, stride);
        }
    }
}

impl SurfaceTarget {
    /// The window handle for APIs that take a `raw-window-handle` (wgpu, ash-window, and so on).
    pub fn raw_window_handle(&self) -> Option<RawWindowHandle> {
        match self {
            SurfaceTarget::AppKit { view, .. } => Some(RawWindowHandle::AppKit(
                raw_window_handle::AppKitWindowHandle::new(*view),
            )),
            SurfaceTarget::UiKit { view, .. } => Some(RawWindowHandle::UiKit(
                raw_window_handle::UiKitWindowHandle::new(*view),
            )),
            SurfaceTarget::Android { window } => Some(RawWindowHandle::AndroidNdk(
                raw_window_handle::AndroidNdkWindowHandle::new(*window),
            )),
            SurfaceTarget::Ohos { window } => Some(RawWindowHandle::OhosNdk(
                raw_window_handle::OhosNdkWindowHandle::new(*window),
            )),
            SurfaceTarget::Window { window, .. } => Some(*window),
            SurfaceTarget::Web { canvas } => Some(RawWindowHandle::Web(
                raw_window_handle::WebWindowHandle::new(*canvas),
            )),
            SurfaceTarget::SwapChainPanel { .. }
            | SurfaceTarget::Frames(_)
            | SurfaceTarget::Headless => None,
        }
    }

    /// The display handle that goes with [`SurfaceTarget::raw_window_handle`].
    pub fn raw_display_handle(&self) -> Option<RawDisplayHandle> {
        match self {
            SurfaceTarget::AppKit { .. } => Some(RawDisplayHandle::AppKit(
                raw_window_handle::AppKitDisplayHandle::new(),
            )),
            SurfaceTarget::UiKit { .. } => Some(RawDisplayHandle::UiKit(
                raw_window_handle::UiKitDisplayHandle::new(),
            )),
            SurfaceTarget::Android { .. } => Some(RawDisplayHandle::Android(
                raw_window_handle::AndroidDisplayHandle::new(),
            )),
            SurfaceTarget::Ohos { .. } => Some(RawDisplayHandle::Ohos(
                raw_window_handle::OhosDisplayHandle::new(),
            )),
            SurfaceTarget::Window { display, .. } => Some(*display),
            SurfaceTarget::Web { .. } => Some(RawDisplayHandle::Web(
                raw_window_handle::WebDisplayHandle::new(),
            )),
            SurfaceTarget::SwapChainPanel { .. }
            | SurfaceTarget::Frames(_)
            | SurfaceTarget::Headless => None,
        }
    }

    /// The `CAMetalLayer` to render into, on Apple platforms.
    pub fn metal_layer(&self) -> Option<NonNull<c_void>> {
        match self {
            SurfaceTarget::AppKit { layer, .. } | SurfaceTarget::UiKit { layer, .. } => {
                Some(*layer)
            }
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------------------------

/// A pointer button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    /// The primary button.
    Left,
    /// The secondary button.
    Right,
    /// The middle button or wheel press.
    Middle,
    /// Any other button, by the platform's number for it.
    Other(u8),
}

/// The modifier keys held during an event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    /// Shift.
    pub shift: bool,
    /// Control.
    pub control: bool,
    /// Option on Apple keyboards, Alt elsewhere.
    pub alt: bool,
    /// Command on Apple keyboards, the Windows or Super key elsewhere.
    pub meta: bool,
}

/// Where a continuous gesture is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GesturePhase {
    /// Fingers went down, or the gesture was recognized.
    Began,
    /// The gesture moved. A mouse wheel tick, which has no session, is a lone `Changed`.
    Changed,
    /// The fingers lifted.
    Ended,
    /// Inertial movement the system adds after the fingers lifted.
    Momentum,
}

/// Where one finger is in its life on a touch screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TouchPhase {
    /// The finger touched down.
    Began,
    /// The finger moved.
    Moved,
    /// The finger lifted.
    Ended,
    /// The system took the touch away (an incoming call, a system gesture). Treat it as lifted
    /// without acting on it.
    Cancelled,
}

/// How far a scroll moved.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollDelta {
    /// A mouse wheel: whole lines (or notches). Positive `y` scrolls content down, toward the
    /// user, which is the direction a finger moves on a touch screen.
    Lines {
        /// Horizontal lines.
        x: f64,
        /// Vertical lines.
        y: f64,
    },
    /// A trackpad or another precise device: points, with the same sign as `Lines`.
    Points {
        /// Horizontal points.
        x: f64,
        /// Vertical points.
        y: f64,
    },
}

/// A physical key, named after its position on a US keyboard (the W3C `KeyboardEvent.code`
/// names). Games bind movement to these, so WASD stays in the same place on every layout; read
/// [`KeyEvent::text`] for the character a key typed.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyCode {
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Minus,
    Equal,
    BracketLeft,
    BracketRight,
    Backslash,
    Semicolon,
    Quote,
    Backquote,
    Comma,
    Period,
    Slash,
    Space,
    Enter,
    Tab,
    Backspace,
    Delete,
    Escape,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Home,
    End,
    PageUp,
    PageDown,
    ShiftLeft,
    ShiftRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    MetaLeft,
    MetaRight,
    CapsLock,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    /// A key without a name here, by the platform's own key code.
    Unidentified(u32),
}

impl KeyCode {
    /// Whether this is a modifier key (Shift, Control, Option or Alt, Command or Meta, Caps
    /// Lock).
    pub fn is_modifier(self) -> bool {
        matches!(
            self,
            KeyCode::ShiftLeft
                | KeyCode::ShiftRight
                | KeyCode::ControlLeft
                | KeyCode::ControlRight
                | KeyCode::AltLeft
                | KeyCode::AltRight
                | KeyCode::MetaLeft
                | KeyCode::MetaRight
                | KeyCode::CapsLock
        )
    }
}

/// A key going down or up.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyEvent {
    /// The physical key.
    pub code: KeyCode,
    /// `true` for a press, `false` for a release.
    pub pressed: bool,
    /// Whether this press is the keyboard's auto-repeat for a key already held.
    pub repeat: bool,
    /// The text the press typed on the current layout, if any. Releases carry none, and
    /// neither do keys that type nothing (arrows, function keys, modifiers).
    pub text: Option<String>,
    /// The modifiers held at the time.
    pub modifiers: Modifiers,
}

/// One raw input event on a surface. Positions are in points from the surface's top-left
/// corner.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    /// The pointer moved over the surface, with or without buttons held.
    PointerMoved {
        /// Where it is now.
        position: Point,
    },
    /// A button went down over the surface.
    PointerPressed {
        /// Which button.
        button: MouseButton,
        /// Where.
        position: Point,
        /// 1 for a single click, 2 for the press of a double click, and so on.
        clicks: u32,
    },
    /// A button went up. The surface reports the release of every press it saw, even when the
    /// pointer has left it by then.
    PointerReleased {
        /// Which button.
        button: MouseButton,
        /// Where.
        position: Point,
    },
    /// The pointer entered the surface.
    PointerEntered,
    /// The pointer left the surface.
    PointerLeft,
    /// A wheel or trackpad scroll.
    Scroll {
        /// How far.
        delta: ScrollDelta,
        /// Where the pointer was.
        position: Point,
        /// Where the gesture is in its life.
        phase: GesturePhase,
    },
    /// A pinch: `delta` is the change in scale since the previous event (0.1 is 10% larger).
    Zoom {
        /// The change in scale.
        delta: f64,
        /// The gesture's center.
        position: Point,
        /// Where the gesture is in its life.
        phase: GesturePhase,
    },
    /// A two-finger rotation: `radians` since the previous event, positive clockwise.
    Rotate {
        /// The change in angle.
        radians: f64,
        /// The gesture's center.
        position: Point,
        /// Where the gesture is in its life.
        phase: GesturePhase,
    },
    /// A key went down or up while the surface had keyboard focus.
    Key(KeyEvent),
    /// One finger on a touch screen. Each finger keeps its `id` from `Began` to `Ended` or
    /// `Cancelled`; ids are reused afterwards. Touch screens send these and no pointer events.
    Touch {
        /// The finger's id, unique among the fingers down at once.
        id: u64,
        /// What the finger did.
        phase: TouchPhase,
        /// Where, in points from the surface's top left.
        position: Point,
    },
    /// The set of modifiers held changed.
    ModifiersChanged(Modifiers),
    /// The surface gained (`true`) or lost (`false`) keyboard focus. Losing focus releases every
    /// key, button and finger in [`InputState`].
    Focus(bool),
}

/// The input state the events so far leave behind: what is held, and where the pointer is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InputState {
    keys: HashSet<KeyCode>,
    buttons: HashSet<MouseButton>,
    pointer: Option<Point>,
    touches: Vec<(u64, Point)>,
    modifiers: Modifiers,
    focused: bool,
}

impl InputState {
    /// Whether `code` is held.
    pub fn is_pressed(&self, code: KeyCode) -> bool {
        self.keys.contains(&code)
    }

    /// Whether any of `codes` is held.
    pub fn any_pressed(&self, codes: &[KeyCode]) -> bool {
        codes.iter().any(|c| self.keys.contains(c))
    }

    /// The keys held, in no particular order.
    pub fn pressed_keys(&self) -> impl Iterator<Item = KeyCode> + '_ {
        self.keys.iter().copied()
    }

    /// Whether `button` is held.
    pub fn is_button_down(&self, button: MouseButton) -> bool {
        self.buttons.contains(&button)
    }

    /// The pointer's position over the surface, or `None` when it is outside.
    pub fn pointer(&self) -> Option<Point> {
        self.pointer
    }

    /// The modifiers held.
    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// The fingers on the surface, by id and position, oldest first.
    pub fn touches(&self) -> impl ExactSizeIterator<Item = (u64, Point)> + '_ {
        self.touches.iter().copied()
    }

    /// Whether the surface has keyboard focus.
    pub fn focused(&self) -> bool {
        self.focused
    }

    /// A movement axis from two sets of keys: -1.0 while only a `negative` key is held, 1.0
    /// while only a `positive` key is held, and 0.0 otherwise.
    ///
    /// ```ignore
    /// let turn = input.axis(&[KeyCode::KeyA, KeyCode::ArrowLeft], &[KeyCode::KeyD, KeyCode::ArrowRight]);
    /// ```
    pub fn axis(&self, negative: &[KeyCode], positive: &[KeyCode]) -> f32 {
        let n = self.any_pressed(negative);
        let p = self.any_pressed(positive);
        match (n, p) {
            (true, false) => -1.0,
            (false, true) => 1.0,
            _ => 0.0,
        }
    }

    /// Fold one event into the state. The piece does this before each frame; an engine that
    /// replays recorded input can use it too.
    pub fn apply(&mut self, event: &InputEvent) {
        match event {
            InputEvent::PointerMoved { position } => self.pointer = Some(*position),
            InputEvent::PointerPressed {
                button, position, ..
            } => {
                self.buttons.insert(*button);
                self.pointer = Some(*position);
            }
            InputEvent::PointerReleased { button, .. } => {
                self.buttons.remove(button);
            }
            InputEvent::PointerLeft => self.pointer = None,
            InputEvent::Key(k) => {
                self.modifiers = k.modifiers;
                if k.pressed {
                    self.keys.insert(k.code);
                } else {
                    self.keys.remove(&k.code);
                }
            }
            InputEvent::Touch {
                id,
                phase,
                position,
            } => {
                let at = self.touches.iter().position(|(t, _)| t == id);
                match (phase, at) {
                    (TouchPhase::Began | TouchPhase::Moved, Some(i)) => {
                        self.touches[i].1 = *position;
                    }
                    (TouchPhase::Began | TouchPhase::Moved, None) => {
                        self.touches.push((*id, *position));
                    }
                    (TouchPhase::Ended | TouchPhase::Cancelled, Some(i)) => {
                        self.touches.remove(i);
                    }
                    (TouchPhase::Ended | TouchPhase::Cancelled, None) => {}
                }
            }
            InputEvent::ModifiersChanged(m) => self.modifiers = *m,
            InputEvent::Focus(focused) => {
                self.focused = *focused;
                if !focused {
                    self.keys.clear();
                    self.buttons.clear();
                    self.touches.clear();
                    self.modifiers = Modifiers::default();
                }
            }
            InputEvent::PointerEntered
            | InputEvent::Scroll { .. }
            | InputEvent::Zoom { .. }
            | InputEvent::Rotate { .. } => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Frames
// ---------------------------------------------------------------------------------------------

/// What a frame asks for next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redraw {
    /// Send another frame at the next display refresh.
    Continue,
    /// Send no more frames until input arrives, the surface resizes, or the app calls
    /// [`GpuSurface::request_redraw`].
    Wait,
}

/// The timing of one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameTiming {
    /// When the frame started, on a monotonic clock whose epoch depends on the platform.
    pub timestamp: Duration,
    /// Time since the previous frame. Zero on the first frame, and on the first frame after the
    /// surface waited or the app returned from the background, so a simulation does not jump.
    pub delta: Duration,
    /// When the display is expected to show this frame, where the platform predicts it.
    pub target_timestamp: Option<Duration>,
    /// Frames delivered to this surface so far, starting at 0.
    pub index: u64,
}

/// One display frame, as [`SurfaceHandler::frame`] receives it.
#[derive(Debug)]
pub struct Frame<'a> {
    timing: FrameTiming,
    size: SurfaceSize,
    events: &'a [InputEvent],
    input: &'a InputState,
}

impl<'a> Frame<'a> {
    /// A frame for driving a handler outside the piece, in an engine's own tests for example.
    pub fn new(
        timing: FrameTiming,
        size: SurfaceSize,
        events: &'a [InputEvent],
        input: &'a InputState,
    ) -> Self {
        Frame {
            timing,
            size,
            events,
            input,
        }
    }

    /// The frame's timing.
    pub fn timing(&self) -> FrameTiming {
        self.timing
    }

    /// Time since the previous frame; see [`FrameTiming::delta`].
    pub fn delta(&self) -> Duration {
        self.timing.delta
    }

    /// The surface's size for this frame.
    pub fn size(&self) -> SurfaceSize {
        self.size
    }

    /// The input events since the previous frame, oldest first.
    pub fn events(&self) -> &'a [InputEvent] {
        self.events
    }

    /// The input state after [`Frame::events`].
    pub fn input(&self) -> &'a InputState {
        self.input
    }
}

/// Turns variable frame times into a fixed number of simulation steps, the usual way to keep
/// physics deterministic whatever the display's refresh rate.
///
/// ```ignore
/// let steps = self.fixed.advance(frame.delta());
/// for _ in 0..steps.count { self.world.step(self.fixed.step()); }
/// self.render(steps.alpha); // blend the last two states by alpha
/// ```
#[derive(Clone, Debug)]
pub struct FixedStep {
    step: Duration,
    max_steps: u32,
    carry: Duration,
}

/// What [`FixedStep::advance`] decided for one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Steps {
    /// How many fixed steps to run now.
    pub count: u32,
    /// How far time has moved into the next step, from 0.0 to 1.0, for interpolating what is
    /// drawn between the last two simulated states.
    pub alpha: f64,
}

impl FixedStep {
    /// Steps of `1 / hz` seconds, at most 8 per frame.
    ///
    /// # Panics
    ///
    /// Panics if `hz` is not a positive, finite number.
    pub fn new(hz: f64) -> Self {
        assert!(
            hz.is_finite() && hz > 0.0,
            "FixedStep needs a positive rate"
        );
        FixedStep {
            step: Duration::from_secs_f64(1.0 / hz),
            max_steps: 8,
            carry: Duration::ZERO,
        }
    }

    /// The most steps one frame may run. Time beyond that is dropped, so a stall (a breakpoint,
    /// a slow frame) slows the simulation down instead of making every later frame catch up.
    #[must_use]
    pub fn max_steps(mut self, max: u32) -> Self {
        self.max_steps = max.max(1);
        self
    }

    /// The length of one step.
    pub fn step(&self) -> Duration {
        self.step
    }

    /// Add one frame's elapsed time and say how many steps to run.
    pub fn advance(&mut self, delta: Duration) -> Steps {
        self.carry += delta;
        let mut count = 0;
        while self.carry >= self.step && count < self.max_steps {
            self.carry -= self.step;
            count += 1;
        }
        if count == self.max_steps && self.carry >= self.step {
            self.carry = Duration::ZERO;
        }
        Steps {
            count,
            alpha: self.carry.as_secs_f64() / self.step.as_secs_f64(),
        }
    }

    /// Forget the carried time, after a pause for example.
    pub fn reset(&mut self) {
        self.carry = Duration::ZERO;
    }
}

// ---------------------------------------------------------------------------------------------
// The handler and its surface
// ---------------------------------------------------------------------------------------------

/// The app's side of a surface. Every method runs on the UI thread.
pub trait SurfaceHandler: 'static {
    /// A native surface exists and has a non-empty size: create the swap chain here. The target
    /// stays valid until [`SurfaceHandler::detach`].
    fn attach(&mut self, target: &SurfaceTarget, size: SurfaceSize);

    /// The size or scale changed. Called before the next frame, once however many times the
    /// size changed in between. The size can be empty while a layout collapses the surface; no
    /// frames arrive until it is not.
    fn resize(&mut self, size: SurfaceSize) {
        let _ = size;
    }

    /// Draw one frame, and say whether another should follow.
    fn frame(&mut self, frame: &mut Frame<'_>) -> Redraw;

    /// The surface is going away: the piece left the tree or its window closed. Drop everything
    /// made from the target before returning. This can run in the middle of Day's layout, so
    /// release GPU objects here and leave Day state alone. [`SurfaceHandler::attach`] follows if
    /// the piece is shown again.
    fn detach(&mut self) {}
}

/// A GPU surface and the handler that draws it. Clone it freely; every clone is the same
/// surface. Show it with [`gpu_surface`].
pub struct GpuSurface<H: SurfaceHandler> {
    handler: Rc<RefCell<H>>,
    shared: Rc<Shared>,
}

impl<H: SurfaceHandler> Clone for GpuSurface<H> {
    fn clone(&self) -> Self {
        GpuSurface {
            handler: self.handler.clone(),
            shared: self.shared.clone(),
        }
    }
}

impl<H: SurfaceHandler> GpuSurface<H> {
    /// A surface drawn by `handler`.
    pub fn new(handler: H) -> Self {
        let handler = Rc::new(RefCell::new(handler));
        let dyn_handler: Rc<RefCell<dyn SurfaceHandler>> = handler.clone();
        let id = NEXT_ID.with(|n| {
            let id = n.get() + 1;
            n.set(id);
            id
        });
        let shared = Rc::new(Shared {
            id,
            handler: dyn_handler,
            state: RefCell::new(State {
                wake_on_input: true,
                ..State::default()
            }),
            frames: RefCell::new(None),
        });
        REGISTRY.with(|r| r.borrow_mut().insert(id, Rc::downgrade(&shared)));
        GpuSurface { handler, shared }
    }

    /// Run `f` on the handler, from a button's action for example. Returns `None` when the
    /// handler is busy, which only happens when the handler's own callback is what calls this.
    pub fn with<R>(&self, f: impl FnOnce(&mut H) -> R) -> Option<R> {
        self.handler.try_borrow_mut().ok().map(|mut h| f(&mut h))
    }

    /// Ask for a frame, after changing what the handler draws for example. Cheap to call more
    /// than once; one frame follows.
    pub fn request_redraw(&self) {
        self.shared.settle();
    }

    /// Draw a frame now, in this turn of the UI loop, rather than at the next display frame. For
    /// a surface whose picture must move in step with Day content over it: a canvas recorded in
    /// this same turn reaches the screen with the next display frame, and so does a frame drawn
    /// here, where [`GpuSurface::request_redraw`] would show it one display frame later.
    ///
    /// Falls back to [`GpuSurface::request_redraw`] when no native surface is attached yet, or
    /// when the handler is already drawing. The frame's [`FrameTiming::target_timestamp`] is
    /// `None`, and its delta is measured on [`day_core::frame::now_secs`], so it can differ a
    /// little from what display frames report.
    pub fn redraw_now(&self) {
        self.shared.redraw_now();
    }

    /// Whether input on the surface asks for a frame (the default). Turn it off for a surface
    /// that redraws on its own schedule.
    pub fn wake_on_input(&self, wake: bool) {
        self.shared.state.borrow_mut().wake_on_input = wake;
    }

    /// The current size, while a native surface is attached.
    pub fn size(&self) -> Option<SurfaceSize> {
        let s = self.shared.state.borrow();
        if s.attached { s.size } else { None }
    }

    /// Whether the handler is attached to a native surface.
    pub fn is_attached(&self) -> bool {
        self.shared.state.borrow().attached
    }

    /// The input state as of the last event, between frames.
    pub fn input(&self) -> InputState {
        self.shared.state.borrow().input.clone()
    }
}

day_reactive::tls_group! {
    /// What shows each surface's frames, for [`FrameSink`].
    static PRESENTERS: RefCell<HashMap<u64, Rc<Presenter>>> = RefCell::new(HashMap::new());
    static NEXT_ID: Cell<u64> = Cell::new(0);
    /// Every live surface by id, for the native renderers, which only carry the id in their props.
    static REGISTRY: RefCell<HashMap<u64, Weak<Shared>>> = RefCell::new(HashMap::new());
}

struct Shared {
    id: u64,
    handler: Rc<RefCell<dyn SurfaceHandler>>,
    state: RefCell<State>,
    frames: RefCell<Option<FrameHandle>>,
}

#[derive(Default)]
struct State {
    /// The native surface and the view that owns it, while the view has one.
    target: Option<SurfaceTarget>,
    /// The view reported a surface the handler has not heard about yet.
    pending_attach: bool,
    /// The handler has attached to `target`.
    attached: bool,
    /// A `settle` is waiting for the next turn of the UI loop.
    settle_posted: bool,
    owner: usize,
    size: Option<SurfaceSize>,
    resized: bool,
    clock: Option<FrameClock>,
    /// Events since the last frame, and the buffer the last frame used (kept to reuse its
    /// allocation).
    events: Vec<InputEvent>,
    spare: Vec<InputEvent>,
    input: InputState,
    wake_on_input: bool,
    /// A frame callback is running.
    in_frame: bool,
    /// Something asked for a frame while one was running.
    again: bool,
    /// The frame subscription is running (not paused).
    running: bool,
    index: u64,
    /// When the last frame drawn through [`GpuSurface::redraw_now`] started.
    last_now: Option<Duration>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        let id = self.id;
        // A thread-local can already be gone at thread exit; then there is nothing to unregister.
        let _ = REGISTRY.try_with(|r| r.borrow_mut().remove(&id));
    }
}

impl Shared {
    fn lookup(id: u64) -> Option<Rc<Shared>> {
        REGISTRY.with(|r| r.borrow().get(&id).and_then(Weak::upgrade))
    }

    /// Have the handler catch up on the next turn of the UI loop: attach if the view reported a
    /// new surface, then ask the frame clock for a frame. Native views call in from inside Day's
    /// layout pass and from event dispatch, where neither the handler (which may touch Day state)
    /// nor the frame clock (which arms through Day's tree) may run, so this always posts. Day
    /// holds a post back until its tree is free. Requests made before the post runs share it.
    fn settle(self: &Rc<Self>) {
        {
            let mut s = self.state.borrow_mut();
            if s.in_frame {
                s.again = true;
                return;
            }
            // A frame is coming anyway, or a post is already on its way.
            if (s.running && !s.pending_attach) || s.settle_posted {
                return;
            }
            // Before launch nothing can draw; the view reports again once it is on screen.
            if !day_reactive::has_main_poster() {
                return;
            }
            s.settle_posted = true;
        }
        let id = self.id;
        day_reactive::on_main(move || {
            if let Some(shared) = Shared::lookup(id) {
                shared.catch_up();
            }
        });
    }

    fn catch_up(self: &Rc<Self>) {
        let attach = {
            let mut s = self.state.borrow_mut();
            s.settle_posted = false;
            match (std::mem::take(&mut s.pending_attach), s.target, s.size) {
                (true, Some(target), Some(size)) => Some((target, size)),
                _ => None,
            }
        };
        if let Some((target, size)) = attach
            && let Ok(mut h) = self.handler.try_borrow_mut()
        {
            h.attach(&target, size);
            drop(h);
            let mut s = self.state.borrow_mut();
            s.attached = true;
            // The handler just sized its swap chain for this size.
            s.resized = s.size != Some(size);
        }
        self.request_frame();
    }

    /// Ask the frame clock for frames. Runs only from [`Shared::catch_up`], outside Day's tree.
    fn request_frame(self: &Rc<Self>) {
        let mut s = self.state.borrow_mut();
        if !s.attached || s.running {
            return;
        }
        let Some(clock) = s.clock else {
            return;
        };
        s.running = true;
        drop(s);
        let mut frames = self.frames.borrow_mut();
        if let Some(handle) = frames.as_ref() {
            handle.resume();
        } else {
            let weak = Rc::downgrade(self);
            *frames = Some(clock.subscribe(move |f| match weak.upgrade() {
                Some(shared) => shared.frame(f),
                None => ControlFlow::Break(()),
            }));
        }
    }

    fn frame(self: &Rc<Self>, f: day_core::frame::Frame) -> ControlFlow<()> {
        let mut s = self.state.borrow_mut();
        let size = match (s.attached, s.size) {
            (true, Some(size)) if !size.is_empty() => size,
            _ => {
                s.running = false;
                return ControlFlow::Break(());
            }
        };
        let Ok(mut handler) = self.handler.try_borrow_mut() else {
            // The app is inside `GpuSurface::with` on this thread; try again next frame.
            return ControlFlow::Continue(());
        };
        let resized = std::mem::take(&mut s.resized);
        let mut events = std::mem::take(&mut s.spare);
        std::mem::swap(&mut events, &mut s.events);
        let input = s.input.clone();
        let timing = FrameTiming {
            timestamp: f.timestamp,
            delta: f.delta,
            target_timestamp: f.target_timestamp,
            index: s.index,
        };
        s.index += 1;
        s.in_frame = true;
        drop(s);

        if resized {
            handler.resize(size);
        }
        let redraw = handler.frame(&mut Frame::new(timing, size, &events, &input));
        drop(handler);

        let mut s = self.state.borrow_mut();
        s.in_frame = false;
        events.clear();
        s.spare = events;
        let again = std::mem::take(&mut s.again) || (s.wake_on_input && !s.events.is_empty());
        if redraw == Redraw::Continue || again {
            ControlFlow::Continue(())
        } else {
            s.running = false;
            ControlFlow::Break(())
        }
    }

    /// Draw a frame at once, outside the frame clock; see [`GpuSurface::redraw_now`].
    fn redraw_now(self: &Rc<Self>) {
        let mut s = self.state.borrow_mut();
        let size = match (s.attached, s.pending_attach, s.in_frame, s.size) {
            (true, false, false, Some(size)) if !size.is_empty() => size,
            _ => {
                drop(s);
                self.settle();
                return;
            }
        };
        let Ok(mut handler) = self.handler.try_borrow_mut() else {
            drop(s);
            self.settle();
            return;
        };
        let now = Duration::from_secs_f64(day_core::frame::now_secs().max(0.0));
        let delta = s
            .last_now
            .map_or(Duration::ZERO, |last| now.saturating_sub(last))
            .min(Duration::from_millis(250));
        s.last_now = Some(now);
        let resized = std::mem::take(&mut s.resized);
        let mut events = std::mem::take(&mut s.spare);
        std::mem::swap(&mut events, &mut s.events);
        let input = s.input.clone();
        let timing = FrameTiming {
            timestamp: now,
            delta,
            target_timestamp: None,
            index: s.index,
        };
        s.index += 1;
        s.in_frame = true;
        drop(s);

        if resized {
            handler.resize(size);
        }
        let redraw = handler.frame(&mut Frame::new(timing, size, &events, &input));
        drop(handler);

        let mut s = self.state.borrow_mut();
        s.in_frame = false;
        events.clear();
        s.spare = events;
        let again = std::mem::take(&mut s.again) || (s.wake_on_input && !s.events.is_empty());
        drop(s);
        if redraw == Redraw::Continue || again {
            self.settle();
        }
    }

    fn attach(self: &Rc<Self>, owner: usize, target: SurfaceTarget, size: SurfaceSize) {
        {
            let mut s = self.state.borrow_mut();
            if s.target.is_some() {
                // One view at a time: a second copy of the piece on screen stays blank.
                return;
            }
            s.target = Some(target);
            s.owner = owner;
            s.size = Some(size);
            s.resized = false;
            s.pending_attach = true;
            s.index = 0;
        }
        self.settle();
    }

    fn resize(self: &Rc<Self>, owner: usize, size: SurfaceSize) {
        {
            let mut s = self.state.borrow_mut();
            if s.target.is_none() || s.owner != owner || s.size == Some(size) {
                return;
            }
            s.size = Some(size);
            s.resized = true;
        }
        self.settle();
    }

    /// Runs at once, even inside Day's layout: the native objects are about to go, so the
    /// handler must let go of them first. The frame subscription is left paused rather than
    /// cancelled, since cancelling reaches the native scheduler.
    fn detach(self: &Rc<Self>, owner: usize) {
        let was_attached = {
            let mut s = self.state.borrow_mut();
            if s.target.is_none() || s.owner != owner {
                return;
            }
            s.target = None;
            s.pending_attach = false;
            s.running = false;
            s.events.clear();
            s.input = InputState::default();
            std::mem::take(&mut s.attached)
        };
        if was_attached && let Ok(mut h) = self.handler.try_borrow_mut() {
            h.detach();
        }
    }

    fn input(self: &Rc<Self>, event: InputEvent) {
        let wake = {
            let mut s = self.state.borrow_mut();
            if !s.attached {
                return;
            }
            s.input.apply(&event);
            s.events.push(event);
            s.wake_on_input
        };
        if wake {
            self.settle();
        }
    }
}

/// The calls a native renderer makes into the surface it shows. Each takes the surface id from
/// the piece's props and an `owner` token unique to the native view, so a stale view cannot
/// detach a surface that another view now shows. Not part of the app-facing API.
#[doc(hidden)]
pub mod host {
    use super::{InputEvent, PRESENTERS, Presenter, Rc, Shared, SurfaceSize, SurfaceTarget};

    /// Show the frames a [`super::FrameSink`] for `surface` is given, or stop with `None`.
    pub fn presenter(surface: u64, present: Option<Presenter>) {
        PRESENTERS.with(|p| match present {
            Some(f) => {
                p.borrow_mut().insert(surface, Rc::new(f));
            }
            None => {
                p.borrow_mut().remove(&surface);
            }
        });
    }

    /// A native surface exists with a non-empty size.
    pub fn attach(surface: u64, owner: usize, target: SurfaceTarget, size: SurfaceSize) {
        if let Some(s) = Shared::lookup(surface) {
            s.attach(owner, target, size);
        }
    }

    /// The surface's size or scale changed.
    pub fn resize(surface: u64, owner: usize, size: SurfaceSize) {
        if let Some(s) = Shared::lookup(surface) {
            s.resize(owner, size);
        }
    }

    /// The native surface is going away.
    pub fn detach(surface: u64, owner: usize) {
        if let Some(s) = Shared::lookup(surface) {
            s.detach(owner);
        }
    }

    /// Raw input arrived on the surface.
    pub fn input(surface: u64, event: InputEvent) {
        if let Some(s) = Shared::lookup(surface) {
            s.input(event);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The piece
// ---------------------------------------------------------------------------------------------

/// The props a renderer realizes the surface with: which [`GpuSurface`] to show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuSurfaceProps {
    /// The surface's id.
    pub surface: u64,
}

/// A surface takes no updates after build: its content comes from the handler, not from props.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuSurfacePatch {}

/// The piece that shows a [`GpuSurface`]. Build it with [`gpu_surface`].
pub struct GpuSurfaceView {
    shared: Rc<Shared>,
}

/// Show `surface`. It fills the space its container offers in both directions; limit it with
/// Day's sizing decorators. Show a surface in one place at a time: a second copy stays blank.
#[must_use]
pub fn gpu_surface<H: SurfaceHandler>(surface: &GpuSurface<H>) -> GpuSurfaceView {
    // web-dom fills its renderer table at runtime, and a constructor always runs before the
    // node it returns is realized.
    #[cfg(all(feature = "dom", target_arch = "wasm32"))]
    dom_impl::register();
    GpuSurfaceView {
        shared: surface.shared.clone(),
    }
}

impl Piece for GpuSurfaceView {
    fn build(self, cx: &mut BuildCx) -> RNode {
        let shared = self.shared;
        let node = cx.leaf(
            KIND,
            &GpuSurfaceProps { surface: shared.id },
            Flex {
                grow_w: true,
                grow_h: true,
                ..Default::default()
            },
        );
        shared.state.borrow_mut().clock = Some(FrameClock::current());
        // The node's event handler owns a strong reference, so the surface lives as long as the
        // piece does even if the app drops every `GpuSurface` clone.
        cx.on(node, move |ev| {
            // HarmonyOS reports its surface and input through the node, from ArkTS.
            #[cfg(all(feature = "arkui", target_env = "ohos"))]
            if let day_spec::Event::Custom { num, text, .. } = ev {
                arkui_impl::report(shared.id, day_core::rnode_to_id(node), *num, text);
            }
            // So does the web canvas, from the crate's browser half.
            #[cfg(all(feature = "dom", target_arch = "wasm32"))]
            if let day_spec::Event::Custom { num, text, .. } = ev {
                dom_impl::report(shared.id, day_core::rnode_to_id(node), *num, text);
            }
            let _ = (&shared, ev);
        });
        node
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records what the surface asked of it.
    struct Recorder(Rc<RefCell<Vec<String>>>);

    impl SurfaceHandler for Recorder {
        fn attach(&mut self, _: &SurfaceTarget, size: SurfaceSize) {
            self.0
                .borrow_mut()
                .push(format!("attach {}x{}", size.width, size.height));
        }
        fn resize(&mut self, size: SurfaceSize) {
            self.0
                .borrow_mut()
                .push(format!("resize {}x{}", size.width, size.height));
        }
        fn frame(&mut self, frame: &mut Frame) -> Redraw {
            self.0
                .borrow_mut()
                .push(format!("frame {}", frame.events().len()));
            Redraw::Wait
        }
        fn detach(&mut self) {
            self.0.borrow_mut().push("detach".into());
        }
    }

    fn size(width: u32, height: u32) -> SurfaceSize {
        SurfaceSize {
            width,
            height,
            scale: 2.0,
        }
    }

    /// A native view reports its surface from inside Day's layout pass, with the tree borrowed.
    /// The handler hears about it only once the tree is free, then draws on the next display
    /// frame, and a handler that answers `Wait` gets no more frames until something asks.
    #[test]
    fn a_surface_attached_during_layout_waits_for_the_tree_then_draws_on_demand() {
        let (mock, probe) = day_mock::MockToolkit::new_with_manual_clock();
        let log = Rc::new(RefCell::new(Vec::new()));
        let surface = GpuSurface::new(Recorder(log.clone()));
        let shown = surface.clone();
        day_core::launch_with(
            mock,
            day_spec::WindowOptions::default().size(400.0, 300.0),
            move || day_core::AnyPiece::new(gpu_surface(&shown)),
        );
        let id = surface.shared.id;

        day_core::with_tree(|_| {
            host::attach(id, 1, SurfaceTarget::Headless, size(800, 600));
            assert!(
                log.borrow().is_empty(),
                "nothing runs while the tree is borrowed"
            );
        });
        assert_eq!(*log.borrow(), ["attach 800x600"]);
        assert!(surface.is_attached());

        probe.advance(17);
        assert_eq!(*log.borrow(), ["attach 800x600", "frame 0"]);
        probe.advance(100);
        assert_eq!(log.borrow().len(), 2, "a handler that waits gets no frames");

        // Input wakes the surface, and the frame sees it.
        host::input(id, InputEvent::Focus(true));
        probe.advance(17);
        assert_eq!(log.borrow().last().map(String::as_str), Some("frame 1"));
        assert!(surface.input().focused());

        // A resize reaches the handler before the frame that follows it.
        day_core::with_tree(|_| host::resize(id, 1, size(1000, 600)));
        probe.advance(17);
        assert_eq!(log.borrow()[3..], ["resize 1000x600", "frame 0"]);

        // A stale view cannot detach the surface; its own view can, and then frames stop.
        host::detach(id, 2);
        assert!(surface.is_attached());
        host::detach(id, 1);
        assert_eq!(log.borrow().last().map(String::as_str), Some("detach"));
        surface.request_redraw();
        probe.advance(100);
        assert_eq!(log.borrow().last().map(String::as_str), Some("detach"));
        assert!(!surface.is_attached());
    }

    /// `redraw_now` draws at once once a surface is attached, with the input gathered since the
    /// last frame, and asks for a display frame instead while there is nothing to draw into.
    #[test]
    fn redraw_now_draws_in_this_turn_once_attached() {
        let (mock, probe) = day_mock::MockToolkit::new_with_manual_clock();
        let log = Rc::new(RefCell::new(Vec::new()));
        let surface = GpuSurface::new(Recorder(log.clone()));
        surface.wake_on_input(false);
        let shown = surface.clone();
        day_core::launch_with(
            mock,
            day_spec::WindowOptions::default().size(400.0, 300.0),
            move || day_core::AnyPiece::new(gpu_surface(&shown)),
        );
        let id = surface.shared.id;

        // Nothing attached: nothing draws now, and nothing is lost either.
        surface.redraw_now();
        assert!(log.borrow().is_empty());

        host::attach(id, 1, SurfaceTarget::Headless, size(800, 600));
        probe.advance(17);
        assert_eq!(*log.borrow(), ["attach 800x600", "frame 0"]);

        // Attached: the frame runs before `redraw_now` returns, with the events so far.
        host::input(id, InputEvent::Focus(true));
        surface.redraw_now();
        assert_eq!(log.borrow().last().map(String::as_str), Some("frame 1"));
        let frames = log.borrow().len();
        probe.advance(100);
        assert_eq!(
            log.borrow().len(),
            frames,
            "a waiting handler gets no display frames"
        );

        // A resize still reaches the handler before the frame.
        day_core::with_tree(|_| host::resize(id, 1, size(1000, 600)));
        surface.redraw_now();
        assert_eq!(
            log.borrow()[frames..],
            ["resize 1000x600", "frame 0"],
            "the resize, then the frame"
        );
    }

    #[test]
    fn fixed_step_runs_whole_steps_and_carries_the_rest() {
        let mut f = FixedStep::new(100.0);
        let s = f.advance(Duration::from_millis(25));
        assert_eq!(s.count, 2);
        assert!((s.alpha - 0.5).abs() < 1e-9);
        let s = f.advance(Duration::from_millis(5));
        assert_eq!(s.count, 1);
        assert!(s.alpha.abs() < 1e-9);
    }

    #[test]
    fn fixed_step_drops_time_beyond_the_cap() {
        let mut f = FixedStep::new(100.0).max_steps(3);
        let s = f.advance(Duration::from_secs(2));
        assert_eq!(s.count, 3);
        assert!(s.alpha.abs() < 1e-9, "a stall does not leave a backlog");
        assert_eq!(f.advance(Duration::from_millis(10)).count, 1);
    }

    #[test]
    fn input_state_tracks_keys_buttons_and_focus() {
        let mut st = InputState::default();
        let key = |code, pressed| {
            InputEvent::Key(KeyEvent {
                code,
                pressed,
                repeat: false,
                text: None,
                modifiers: Modifiers::default(),
            })
        };
        st.apply(&InputEvent::Focus(true));
        st.apply(&key(KeyCode::KeyW, true));
        st.apply(&key(KeyCode::KeyD, true));
        st.apply(&InputEvent::PointerPressed {
            button: MouseButton::Left,
            position: Point { x: 3.0, y: 4.0 },
            clicks: 1,
        });
        assert!(st.is_pressed(KeyCode::KeyW));
        assert!(st.is_button_down(MouseButton::Left));
        assert_eq!(st.pointer(), Some(Point { x: 3.0, y: 4.0 }));
        assert!((st.axis(&[KeyCode::KeyA], &[KeyCode::KeyD]) - 1.0).abs() < f32::EPSILON);
        st.apply(&key(KeyCode::KeyW, false));
        assert!(!st.is_pressed(KeyCode::KeyW));
        st.apply(&InputEvent::Focus(false));
        assert!(!st.is_pressed(KeyCode::KeyD), "losing focus releases keys");
        assert!(!st.is_button_down(MouseButton::Left));
        assert!(!st.focused());
    }

    #[test]
    fn surface_size_reports_points_and_aspect() {
        let s = SurfaceSize {
            width: 1600,
            height: 1000,
            scale: 2.0,
        };
        assert_eq!(s.logical(), (800.0, 500.0));
        assert!((s.aspect() - 1.6).abs() < 1e-6);
        assert!(!s.is_empty());
    }
}

// The per-toolkit renderers, one file each, registered link-time into each backend's slice.
day_pieces::glue_modules!(appkit, gtk, qt, uikit, material, xaml, arkui, dom);
#[cfg(feature = "dom")]
mod browser;

/// The AppKit view, reachable from this crate's integration test (tests/appkit-host.rs), which
/// drives it with real `NSEvent`s. Not part of the piece's API.
#[cfg(all(feature = "appkit", target_os = "macos"))]
#[doc(hidden)]
pub mod __appkit {
    pub use crate::appkit_impl::SurfaceView;
    use crate::{GpuSurface, SurfaceHandler};
    use objc2::MainThreadMarker;
    use objc2::rc::Retained;

    /// The view the AppKit renderer would make for `surface`, outside any Day tree.
    pub fn surface_view<H: SurfaceHandler>(
        mtm: MainThreadMarker,
        surface: &GpuSurface<H>,
    ) -> Retained<SurfaceView> {
        SurfaceView::new(mtm, surface.shared.id, day_spec::NodeId(0))
    }
}
