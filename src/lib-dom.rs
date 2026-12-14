// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! Web (web-dom): the surface is a `<canvas>` element, tagged with a `data-raw-handle`
//! attribute so WebGPU code finds it from a raw `Web` window handle. The browser half
//! (browser.rs) reports the canvas's size and input to the piece's node as `Event::Custom`,
//! and the front end hands them to [`report`]. The canvas has a surface from the first
//! non-empty size until the piece leaves the tree.

use super::*;
use day_spec::NodeId;
use day_toolkit_dom::{Dom, DomHandle};

/// What the browser half reports, as the Custom event's `num` (browser.rs lists the texts).
mod code {
    pub const SIZE: i32 = 1;
    pub const DOWN: i32 = 2;
    pub const MOVE: i32 = 3;
    pub const UP: i32 = 4;
    pub const TOUCH: i32 = 5;
    pub const WHEEL: i32 = 6;
    pub const KEY: i32 = 7;
    pub const FOCUS: i32 = 8;
    pub const ENTER: i32 = 9;
    pub const LEAVE: i32 = 10;
    pub const PINCH: i32 = 11;
}

/// One live canvas: the surface it shows, and whether that surface is attached.
struct Slot {
    surface: u64,
    attached: bool,
}

day_reactive::tls_group! {
    // Keyed by the canvas's element id.
    static SLOTS: RefCell<HashMap<u32, Slot>> = RefCell::new(HashMap::new());
}

fn token(element: u32) -> usize {
    element as usize
}

fn numbers(text: &str) -> impl Iterator<Item = f64> + '_ {
    text.split_whitespace().map(|n| n.parse().unwrap_or(0.0))
}

fn modifiers(bits: f64) -> Modifiers {
    let bits = bits as u32;
    Modifiers {
        shift: bits & 1 != 0,
        control: bits & 2 != 0,
        alt: bits & 4 != 0,
        meta: bits & 8 != 0,
    }
}

fn mouse_button(button: f64) -> MouseButton {
    match button as i32 {
        0 => MouseButton::Left,
        1 => MouseButton::Middle,
        2 => MouseButton::Right,
        other => MouseButton::Other(u8::try_from(other).unwrap_or(u8::MAX)),
    }
}

/// A report from the browser half, which arrived at the piece's node as `Event::Custom`.
pub(crate) fn report(surface: u64, _node: NodeId, num: f64, text: &str) {
    let mut n = numbers(text);
    let point = |n: &mut dyn Iterator<Item = f64>| Point {
        x: n.next().unwrap_or(0.0),
        y: n.next().unwrap_or(0.0),
    };
    let event = match num as i32 {
        code::SIZE => {
            let element = n.next().unwrap_or(0.0) as u32;
            let size = SurfaceSize {
                width: n.next().unwrap_or(0.0).max(0.0) as u32,
                height: n.next().unwrap_or(0.0).max(0.0) as u32,
                scale: n.next().filter(|s| *s > 0.0).unwrap_or(1.0),
            };
            let attached = SLOTS.with(|s| s.borrow().get(&element).map(|slot| slot.attached));
            match attached {
                Some(true) => host::resize(surface, token(element), size),
                Some(false) if !size.is_empty() => {
                    SLOTS.with(|s| {
                        if let Some(slot) = s.borrow_mut().get_mut(&element) {
                            slot.attached = true;
                        }
                    });
                    host::attach(
                        surface,
                        token(element),
                        SurfaceTarget::Web { canvas: element },
                        size,
                    );
                }
                _ => {}
            }
            return;
        }
        code::DOWN => {
            let button = mouse_button(n.next().unwrap_or(0.0));
            let position = point(&mut n);
            InputEvent::PointerPressed {
                button,
                position,
                clicks: n.next().unwrap_or(1.0).max(1.0) as u32,
            }
        }
        code::MOVE => InputEvent::PointerMoved {
            position: point(&mut n),
        },
        code::UP => {
            let button = mouse_button(n.next().unwrap_or(0.0));
            InputEvent::PointerReleased {
                button,
                position: point(&mut n),
            }
        }
        code::TOUCH => {
            let phase = match n.next().unwrap_or(3.0) as i32 {
                0 => TouchPhase::Began,
                1 => TouchPhase::Moved,
                2 => TouchPhase::Ended,
                _ => TouchPhase::Cancelled,
            };
            let id = n.next().unwrap_or(0.0).max(0.0) as u64;
            InputEvent::Touch {
                id,
                phase,
                position: point(&mut n),
            }
        }
        code::WHEEL => {
            let lines = n.next().unwrap_or(0.0) > 0.5;
            // The DOM's positive y scrolls down, away from the content; the piece's moves content
            // down.
            let (x, y) = (-n.next().unwrap_or(0.0), -n.next().unwrap_or(0.0));
            let delta = if lines {
                ScrollDelta::Lines { x, y }
            } else {
                ScrollDelta::Points { x, y }
            };
            InputEvent::Scroll {
                delta,
                position: point(&mut n),
                phase: GesturePhase::Changed,
            }
        }
        code::KEY => {
            // "pressed repeat modifiers code text": the text, last, may hold a space.
            let mut parts = text.splitn(5, ' ');
            let mut flag = || parts.next().and_then(|p| p.parse::<f64>().ok()).unwrap_or(0.0);
            let (pressed, repeat, bits) = (flag() > 0.5, flag() > 0.5, flag());
            let code = key_code(parts.next().unwrap_or(""));
            let typed = parts.next().unwrap_or("");
            InputEvent::Key(KeyEvent {
                code,
                pressed,
                repeat,
                text: (!typed.is_empty()).then(|| typed.to_string()),
                modifiers: modifiers(bits),
            })
        }
        code::FOCUS => InputEvent::Focus(n.next().unwrap_or(0.0) > 0.5),
        code::ENTER => InputEvent::PointerEntered,
        code::LEAVE => InputEvent::PointerLeft,
        code::PINCH => {
            let delta = n.next().unwrap_or(0.0);
            let position = point(&mut n);
            let phase = match n.next().unwrap_or(1.0) as i32 {
                0 => GesturePhase::Began,
                2 => GesturePhase::Ended,
                _ => GesturePhase::Changed,
            };
            InputEvent::Zoom {
                delta,
                position,
                phase,
            }
        }
        _ => return,
    };
    host::input(surface, event);
}

/// A `KeyboardEvent.code` as a [`KeyCode`]. The piece names its keys after these values, so
/// the table is the names themselves.
fn key_code(name: &str) -> KeyCode {
    use KeyCode as K;
    const KEYS: &[(&str, KeyCode)] = &[
        ("KeyA", K::KeyA),
        ("KeyB", K::KeyB),
        ("KeyC", K::KeyC),
        ("KeyD", K::KeyD),
        ("KeyE", K::KeyE),
        ("KeyF", K::KeyF),
        ("KeyG", K::KeyG),
        ("KeyH", K::KeyH),
        ("KeyI", K::KeyI),
        ("KeyJ", K::KeyJ),
        ("KeyK", K::KeyK),
        ("KeyL", K::KeyL),
        ("KeyM", K::KeyM),
        ("KeyN", K::KeyN),
        ("KeyO", K::KeyO),
        ("KeyP", K::KeyP),
        ("KeyQ", K::KeyQ),
        ("KeyR", K::KeyR),
        ("KeyS", K::KeyS),
        ("KeyT", K::KeyT),
        ("KeyU", K::KeyU),
        ("KeyV", K::KeyV),
        ("KeyW", K::KeyW),
        ("KeyX", K::KeyX),
        ("KeyY", K::KeyY),
        ("KeyZ", K::KeyZ),
        ("Digit0", K::Digit0),
        ("Digit1", K::Digit1),
        ("Digit2", K::Digit2),
        ("Digit3", K::Digit3),
        ("Digit4", K::Digit4),
        ("Digit5", K::Digit5),
        ("Digit6", K::Digit6),
        ("Digit7", K::Digit7),
        ("Digit8", K::Digit8),
        ("Digit9", K::Digit9),
        ("Minus", K::Minus),
        ("Equal", K::Equal),
        ("BracketLeft", K::BracketLeft),
        ("BracketRight", K::BracketRight),
        ("Backslash", K::Backslash),
        ("Semicolon", K::Semicolon),
        ("Quote", K::Quote),
        ("Backquote", K::Backquote),
        ("Comma", K::Comma),
        ("Period", K::Period),
        ("Slash", K::Slash),
        ("Space", K::Space),
        ("Enter", K::Enter),
        ("NumpadEnter", K::Enter),
        ("Tab", K::Tab),
        ("Backspace", K::Backspace),
        ("Delete", K::Delete),
        ("Escape", K::Escape),
        ("ArrowUp", K::ArrowUp),
        ("ArrowDown", K::ArrowDown),
        ("ArrowLeft", K::ArrowLeft),
        ("ArrowRight", K::ArrowRight),
        ("Home", K::Home),
        ("End", K::End),
        ("PageUp", K::PageUp),
        ("PageDown", K::PageDown),
        ("ShiftLeft", K::ShiftLeft),
        ("ShiftRight", K::ShiftRight),
        ("ControlLeft", K::ControlLeft),
        ("ControlRight", K::ControlRight),
        ("AltLeft", K::AltLeft),
        ("AltRight", K::AltRight),
        ("MetaLeft", K::MetaLeft),
        ("MetaRight", K::MetaRight),
        ("OSLeft", K::MetaLeft),
        ("OSRight", K::MetaRight),
        ("CapsLock", K::CapsLock),
        ("F1", K::F1),
        ("F2", K::F2),
        ("F3", K::F3),
        ("F4", K::F4),
        ("F5", K::F5),
        ("F6", K::F6),
        ("F7", K::F7),
        ("F8", K::F8),
        ("F9", K::F9),
        ("F10", K::F10),
        ("F11", K::F11),
        ("F12", K::F12),
    ];
    KEYS.iter()
        .find(|(n, _)| *n == name)
        .map_or(K::Unidentified(0), |(_, k)| *k)
}

// --- The renderer --------------------------------------------------------------------------

fn make(backend: &mut Dom, p: &GpuSurfaceProps, _id: NodeId) -> DomHandle {
    let h = backend.element("canvas");
    backend.set_attr(&h, "data-raw-handle", &h.0.to_string());
    // Fill the frame Day's layout assigns, with no browser gestures of its own: touches pan and
    // zoom the surface's content, never the page.
    backend.set_attr(
        &h,
        "style",
        "display:block;width:100%;height:100%;touch-action:none;outline:none",
    );
    SLOTS.with(|s| {
        s.borrow_mut().insert(
            h.0,
            Slot {
                surface: p.surface,
                attached: false,
            },
        );
    });
    super::browser::attach(h.0);
    h
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the renderer table fixes this signature"
)]
fn update(_backend: &mut Dom, _h: &DomHandle, patch: &GpuSurfacePatch) {
    match *patch {}
}

/// The piece left the tree: detach while the canvas still exists.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the renderer table fixes this signature"
)]
fn release(_backend: &mut Dom, h: &DomHandle) {
    let Some(slot) = SLOTS.with(|s| s.borrow_mut().remove(&h.0)) else {
        return;
    };
    if slot.attached {
        host::detach(slot.surface, token(h.0));
    }
}

// Defines `register()`, which `gpu_surface` calls: web-dom's registry is filled at runtime.
day_spec::dom_renderer!(day_toolkit_dom::register_renderer, Dom,
    kind: KIND, props: GpuSurfaceProps, patch: GpuSurfacePatch,
    make: make, update: update, measure: day_spec::fill_measure, release: release);
