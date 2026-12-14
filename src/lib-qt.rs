// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! Qt: the surface is a `QWindow` of this crate's shim (src/lib-qt-shim.cpp) inside a window
//! container widget. The window reports its size and scale, the end of its native surface, and
//! its input through one callback on the GUI thread. It attaches as a [`SurfaceTarget::Window`]:
//! an X11 window on Linux, an `NSView` on macOS. Other platform plugins, Wayland among them, give
//! no target, and the surface stays empty there.

use super::*;
use day_spec::{Event, NodeId};
use day_toolkit_qt::{Qt, QtHandle};
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use std::os::raw::c_int;

unsafe extern "C" {
    fn day_gpu_qt_set_cb(cb: extern "C" fn(u64, c_int, f64, f64, f64, f64, c_int));
    fn day_gpu_qt_new(owner: u64) -> *mut c_void;
    fn day_gpu_qt_native(
        handle: *mut c_void,
        window: *mut u64,
        display: *mut *mut c_void,
        screen: *mut c_int,
    ) -> c_int;
    fn day_gpu_qt_release(handle: *mut c_void) -> u64;
}

/// What the shim reports, matching its enum.
mod kind {
    pub const SIZE: i32 = 0;
    pub const GONE: i32 = 1;
    pub const DOWN: i32 = 2;
    pub const MOVE: i32 = 3;
    pub const UP: i32 = 4;
    pub const TOUCH: i32 = 5;
    pub const WHEEL: i32 = 6;
    pub const KEY: i32 = 7;
    pub const FOCUS: i32 = 8;
    pub const ENTER: i32 = 9;
    pub const LEAVE: i32 = 10;
}

/// One live window.
struct Slot {
    surface: u64,
    node: NodeId,
    handle: *mut c_void,
    attached: bool,
}

day_reactive::tls_group! {
    static SLOTS: RefCell<HashMap<u64, Slot>> = RefCell::new(HashMap::new());
    static NEXT_OWNER: Cell<u64> = Cell::new(0);
}

fn slot<R>(owner: u64, f: impl FnOnce(&mut Slot) -> R) -> Option<R> {
    SLOTS.with(|s| s.borrow_mut().get_mut(&owner).map(f))
}

fn token(owner: u64) -> usize {
    usize::try_from(owner).unwrap_or_default()
}

/// The window's native target, once Qt has made its native window.
fn target(handle: *mut c_void) -> Option<SurfaceTarget> {
    let (mut window, mut display, mut screen) = (0u64, std::ptr::null_mut(), 0);
    // SAFETY: a container this crate made; the shim fills the three outputs.
    let platform = unsafe { day_gpu_qt_native(handle, &raw mut window, &raw mut display, &raw mut screen) };
    match platform {
        1 => {
            let window = std::num::NonZeroU32::new(u32::try_from(window).ok()?)?;
            Some(SurfaceTarget::Window {
                window: RawWindowHandle::Xcb(raw_window_handle::XcbWindowHandle::new(window)),
                display: RawDisplayHandle::Xcb(raw_window_handle::XcbDisplayHandle::new(
                    NonNull::new(display),
                    screen,
                )),
            })
        }
        2 => {
            let view = NonNull::new(usize::try_from(window).ok()? as *mut c_void)?;
            Some(SurfaceTarget::Window {
                window: RawWindowHandle::AppKit(raw_window_handle::AppKitWindowHandle::new(view)),
                display: RawDisplayHandle::AppKit(raw_window_handle::AppKitDisplayHandle::new()),
            })
        }
        _ => None,
    }
}

fn modifiers(flags: c_int) -> Modifiers {
    let bits = flags >> 4;
    Modifiers {
        shift: bits & 1 != 0,
        control: bits & 2 != 0,
        alt: bits & 4 != 0,
        meta: bits & 8 != 0,
    }
}

fn mouse_button(flags: c_int) -> MouseButton {
    match flags & 0xf {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        _ => MouseButton::Other(3),
    }
}

/// A report from the shim, on the GUI thread.
extern "C" fn on_report(owner: u64, what: c_int, a: f64, b: f64, c: f64, d: f64, flags: c_int) {
    let Some((surface, node, handle, attached)) =
        slot(owner, |s| (s.surface, s.node, s.handle, s.attached))
    else {
        return;
    };
    let at = Point { x: a, y: b };
    let event = match what {
        kind::SIZE => {
            let scale = if c > 0.0 { c } else { 1.0 };
            let size = SurfaceSize {
                width: (a * scale).round() as u32,
                height: (b * scale).round() as u32,
                scale,
            };
            if attached {
                host::resize(surface, token(owner), size);
            } else if let Some(target) = target(handle) {
                slot(owner, |s| s.attached = true);
                host::attach(surface, token(owner), target, size);
            }
            return;
        }
        kind::GONE => {
            if attached {
                slot(owner, |s| s.attached = false);
                host::detach(surface, token(owner));
            }
            return;
        }
        kind::DOWN => InputEvent::PointerPressed {
            button: mouse_button(flags),
            position: at,
            clicks: 1,
        },
        kind::MOVE => InputEvent::PointerMoved { position: at },
        kind::UP => InputEvent::PointerReleased {
            button: mouse_button(flags),
            position: at,
        },
        kind::TOUCH => InputEvent::Touch {
            id: c.max(0.0) as u64,
            phase: match d as i32 {
                0 => TouchPhase::Began,
                1 => TouchPhase::Moved,
                2 => TouchPhase::Ended,
                _ => TouchPhase::Cancelled,
            },
            position: at,
        },
        kind::WHEEL => InputEvent::Scroll {
            delta: if flags & (1 << 16) != 0 {
                ScrollDelta::Points { x: c, y: d }
            } else {
                // 120 to a notch, and a notch reads as three lines elsewhere.
                ScrollDelta::Lines {
                    x: c / 40.0,
                    y: d / 40.0,
                }
            },
            position: at,
            phase: GesturePhase::Changed,
        },
        kind::KEY => {
            let text = char::from_u32(d as u32)
                .filter(|ch| *ch != '\0' && !ch.is_control())
                .map(String::from);
            InputEvent::Key(KeyEvent {
                code: key_code(a as u32),
                pressed: b > 0.5,
                repeat: c > 0.5,
                text,
                modifiers: modifiers(flags),
            })
        }
        kind::FOCUS => {
            let gained = a > 0.5;
            day_toolkit_qt::emit(node, Event::FocusChanged(gained));
            InputEvent::Focus(gained)
        }
        kind::ENTER => InputEvent::PointerEntered,
        kind::LEAVE => InputEvent::PointerLeft,
        _ => return,
    };
    host::input(surface, event);
}

/// A `Qt::Key` as a [`KeyCode`]. Qt names keys, not positions, so the left-hand modifier
/// stands for both.
fn key_code(key: u32) -> KeyCode {
    use KeyCode as K;
    const LETTERS: [KeyCode; 26] = [
        K::KeyA,
        K::KeyB,
        K::KeyC,
        K::KeyD,
        K::KeyE,
        K::KeyF,
        K::KeyG,
        K::KeyH,
        K::KeyI,
        K::KeyJ,
        K::KeyK,
        K::KeyL,
        K::KeyM,
        K::KeyN,
        K::KeyO,
        K::KeyP,
        K::KeyQ,
        K::KeyR,
        K::KeyS,
        K::KeyT,
        K::KeyU,
        K::KeyV,
        K::KeyW,
        K::KeyX,
        K::KeyY,
        K::KeyZ,
    ];
    const DIGITS: [KeyCode; 10] = [
        K::Digit0,
        K::Digit1,
        K::Digit2,
        K::Digit3,
        K::Digit4,
        K::Digit5,
        K::Digit6,
        K::Digit7,
        K::Digit8,
        K::Digit9,
    ];
    const FUNCTION: [KeyCode; 12] = [
        K::F1,
        K::F2,
        K::F3,
        K::F4,
        K::F5,
        K::F6,
        K::F7,
        K::F8,
        K::F9,
        K::F10,
        K::F11,
        K::F12,
    ];
    let index = |base: u32| (key - base) as usize;
    match key {
        0x20 => K::Space,
        0x27 => K::Quote,
        0x2c => K::Comma,
        0x2d => K::Minus,
        0x2e => K::Period,
        0x2f => K::Slash,
        0x30..=0x39 => DIGITS[index(0x30)],
        0x3b => K::Semicolon,
        0x3d => K::Equal,
        0x41..=0x5a => LETTERS[index(0x41)],
        0x5b => K::BracketLeft,
        0x5c => K::Backslash,
        0x5d => K::BracketRight,
        0x60 => K::Backquote,
        0x0100_0000 => K::Escape,
        0x0100_0001 => K::Tab,
        0x0100_0003 => K::Backspace,
        0x0100_0004 | 0x0100_0005 => K::Enter,
        0x0100_0007 => K::Delete,
        0x0100_0010 => K::Home,
        0x0100_0011 => K::End,
        0x0100_0012 => K::ArrowLeft,
        0x0100_0013 => K::ArrowUp,
        0x0100_0014 => K::ArrowRight,
        0x0100_0015 => K::ArrowDown,
        0x0100_0016 => K::PageUp,
        0x0100_0017 => K::PageDown,
        0x0100_0020 => K::ShiftLeft,
        // On macOS Qt calls Command "Control" and Control "Meta".
        0x0100_0021 if cfg!(target_os = "macos") => K::MetaLeft,
        0x0100_0021 => K::ControlLeft,
        0x0100_0022 if cfg!(target_os = "macos") => K::ControlLeft,
        0x0100_0022 => K::MetaLeft,
        0x0100_0023 => K::AltLeft,
        0x0100_0024 => K::CapsLock,
        0x0100_0030..=0x0100_003b => FUNCTION[index(0x0100_0030)],
        other => K::Unidentified(other),
    }
}

// --- The renderer --------------------------------------------------------------------------

fn make(_backend: &mut Qt, p: &GpuSurfaceProps, id: NodeId) -> QtHandle {
    static CALLBACK: std::sync::Once = std::sync::Once::new();
    // SAFETY: registers a plain function with the shim; it is never unregistered.
    CALLBACK.call_once(|| unsafe { day_gpu_qt_set_cb(on_report) });
    let owner = NEXT_OWNER.with(|n| {
        let owner = n.get() + 1;
        n.set(owner);
        owner
    });
    // SAFETY: creates the window and its container on the GUI thread.
    let handle = unsafe { day_gpu_qt_new(owner) };
    SLOTS.with(|s| {
        s.borrow_mut().insert(
            owner,
            Slot {
                surface: p.surface,
                node: id,
                handle,
                attached: false,
            },
        );
    });
    QtHandle(handle)
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the renderer table fixes this signature"
)]
fn update(_backend: &mut Qt, _h: &QtHandle, patch: &GpuSurfacePatch) {
    match *patch {}
}

/// The piece left the tree: detach while the native window still exists; Day then deletes the
/// container and the window with it.
fn release(_backend: &mut Qt, h: &QtHandle) {
    // SAFETY: the container this renderer made; the shim forgets it and returns its owner.
    let owner = unsafe { day_gpu_qt_release(h.0) };
    let Some(slot) = SLOTS.with(|s| s.borrow_mut().remove(&owner)) else {
        return;
    };
    if slot.attached {
        host::detach(slot.surface, token(owner));
    }
}

day_spec::renderer!(day_toolkit_qt::RENDERERS, Qt,
    kind: KIND, props: GpuSurfaceProps, patch: GpuSurfacePatch,
    make: make, update: update, measure: day_spec::fill_measure, release: release);
