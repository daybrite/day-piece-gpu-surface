// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! WinUI: the surface is a `SwapChainPanel` made by this crate's shim (src/lib-xaml-shim.cpp),
//! which reports the panel's size and composition scale, its removal from the tree, and its
//! input through one callback on the UI thread. The panel attaches once it has a size, and
//! detaches when it leaves the tree; the renderer draws through its `ISwapChainPanelNative`.

use super::*;
use day_spec::{Event, NodeId};
use day_toolkit_winui::{WinHandle, Xaml};
use std::os::raw::c_int;

unsafe extern "C" {
    fn day_gpu_xaml_set_cb(cb: extern "C" fn(u64, c_int, f64, f64, f64, f64, c_int));
    fn day_gpu_xaml_new(owner: u64) -> *mut c_void;
    fn day_gpu_xaml_native(handle: *mut c_void) -> *mut c_void;
    fn day_gpu_xaml_release(handle: *mut c_void) -> u64;
}

/// What the shim reports, matching its enum.
mod kind {
    pub const SIZE: i32 = 0;
    pub const GONE: i32 = 1;
    pub const DOWN: i32 = 2;
    pub const MOVE: i32 = 3;
    pub const UP: i32 = 4;
    pub const CANCEL: i32 = 5;
    pub const WHEEL: i32 = 6;
    pub const KEY: i32 = 7;
    pub const FOCUS: i32 = 8;
    pub const ENTER: i32 = 9;
    pub const LEAVE: i32 = 10;
}

/// One live panel.
struct Slot {
    surface: u64,
    node: NodeId,
    panel: NonNull<c_void>,
    attached: bool,
    /// The pointers pressed now, by id.
    down: HashSet<u64>,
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

/// A report from the shim, on the UI thread.
extern "C" fn on_report(owner: u64, what: c_int, a: f64, b: f64, c: f64, d: f64, flags: c_int) {
    let Some((surface, node, panel, attached)) =
        slot(owner, |s| (s.surface, s.node, s.panel, s.attached))
    else {
        return;
    };
    let at = Point { x: a, y: b };
    let touch = d.round() as i32 == 1;
    let id = c as u64;
    match what {
        kind::DOWN => {
            slot(owner, |s| s.down.insert(id));
        }
        // WinUI reports a lost capture after every release; only the first end of a press counts.
        kind::UP | kind::CANCEL if slot(owner, |s| s.down.remove(&id)) != Some(true) => return,
        _ => {}
    }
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
            } else if !size.is_empty() {
                slot(owner, |s| s.attached = true);
                host::attach(
                    surface,
                    token(owner),
                    SurfaceTarget::SwapChainPanel { panel },
                    size,
                );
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
        kind::DOWN if touch => InputEvent::Touch {
            id,
            phase: TouchPhase::Began,
            position: at,
        },
        kind::MOVE if touch => InputEvent::Touch {
            id,
            phase: TouchPhase::Moved,
            position: at,
        },
        kind::UP if touch => InputEvent::Touch {
            id,
            phase: TouchPhase::Ended,
            position: at,
        },
        kind::CANCEL if touch => InputEvent::Touch {
            id,
            phase: TouchPhase::Cancelled,
            position: at,
        },
        kind::DOWN => InputEvent::PointerPressed {
            button: mouse_button(flags),
            position: at,
            clicks: 1,
        },
        kind::MOVE => InputEvent::PointerMoved { position: at },
        kind::UP | kind::CANCEL => InputEvent::PointerReleased {
            button: mouse_button(flags),
            position: at,
        },
        kind::WHEEL => InputEvent::Scroll {
            // 120 to a notch, and a notch reads as three lines elsewhere.
            delta: ScrollDelta::Lines {
                x: c / 40.0,
                y: d / 40.0,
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
            day_toolkit_winui::emit(node, Event::FocusChanged(gained));
            InputEvent::Focus(gained)
        }
        kind::ENTER => InputEvent::PointerEntered,
        kind::LEAVE => InputEvent::PointerLeft,
        _ => return,
    };
    host::input(surface, event);
}

/// A Windows virtual key as a [`KeyCode`].
fn key_code(vk: u32) -> KeyCode {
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
    let index = |base: u32| (vk - base) as usize;
    match vk {
        0x08 => K::Backspace,
        0x09 => K::Tab,
        0x0D => K::Enter,
        0x10 | 0xA0 => K::ShiftLeft,
        0xA1 => K::ShiftRight,
        0x11 | 0xA2 => K::ControlLeft,
        0xA3 => K::ControlRight,
        0x12 | 0xA4 => K::AltLeft,
        0xA5 => K::AltRight,
        0x14 => K::CapsLock,
        0x1B => K::Escape,
        0x20 => K::Space,
        0x21 => K::PageUp,
        0x22 => K::PageDown,
        0x23 => K::End,
        0x24 => K::Home,
        0x25 => K::ArrowLeft,
        0x26 => K::ArrowUp,
        0x27 => K::ArrowRight,
        0x28 => K::ArrowDown,
        0x2E => K::Delete,
        0x30..=0x39 => DIGITS[index(0x30)],
        0x41..=0x5A => LETTERS[index(0x41)],
        0x5B => K::MetaLeft,
        0x5C => K::MetaRight,
        0x70..=0x7B => FUNCTION[index(0x70)],
        0xBA => K::Semicolon,
        0xBB => K::Equal,
        0xBC => K::Comma,
        0xBD => K::Minus,
        0xBE => K::Period,
        0xBF => K::Slash,
        0xC0 => K::Backquote,
        0xDB => K::BracketLeft,
        0xDC => K::Backslash,
        0xDD => K::BracketRight,
        0xDE => K::Quote,
        other => K::Unidentified(other),
    }
}

// --- The renderer --------------------------------------------------------------------------

fn make(_backend: &mut Xaml, p: &GpuSurfaceProps, id: NodeId) -> WinHandle {
    static CALLBACK: std::sync::Once = std::sync::Once::new();
    // SAFETY: registers a plain function with the shim; it is never unregistered.
    CALLBACK.call_once(|| unsafe { day_gpu_xaml_set_cb(on_report) });
    let owner = NEXT_OWNER.with(|n| {
        let owner = n.get() + 1;
        n.set(owner);
        owner
    });
    // SAFETY: creates and boxes a panel on the UI thread; a null handle means it failed.
    let handle = unsafe { day_gpu_xaml_new(owner) };
    // SAFETY: the handle came from `day_gpu_xaml_new`; null in, null out.
    let panel = NonNull::new(unsafe { day_gpu_xaml_native(handle) });
    if let Some(panel) = panel {
        SLOTS.with(|s| {
            s.borrow_mut().insert(
                owner,
                Slot {
                    surface: p.surface,
                    node: id,
                    panel,
                    attached: false,
                    down: HashSet::new(),
                },
            );
        });
    }
    WinHandle(handle)
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the renderer table fixes this signature"
)]
fn update(_backend: &mut Xaml, _h: &WinHandle, patch: &GpuSurfacePatch) {
    match *patch {}
}

/// The piece left the tree: detach first, then let the shim drop the panel's interface.
fn release(_backend: &mut Xaml, h: &WinHandle) {
    // SAFETY: the handle this renderer made; the shim forgets it and returns its owner.
    let owner = unsafe { day_gpu_xaml_release(h.0) };
    let Some(slot) = SLOTS.with(|s| s.borrow_mut().remove(&owner)) else {
        return;
    };
    if slot.attached {
        host::detach(slot.surface, token(owner));
    }
}

day_spec::renderer!(day_toolkit_winui::RENDERERS, Xaml,
    kind: KIND, props: GpuSurfaceProps, patch: GpuSurfacePatch,
    make: make, update: update, measure: day_spec::fill_measure, release: release);
