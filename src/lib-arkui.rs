// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! HarmonyOS: the surface is an `XComponent` this crate builds in ArkTS
//! (platform/harmony/ets/Index.ets), which reports its surface id and size, touches, keys and
//! focus through `pieceEvent`. They reach the piece's node as `Event::Custom`, and the front end
//! hands them to [`report`]. The surface id becomes an `OHNativeWindow` for Vulkan, held from
//! attach until the surface goes away or the piece leaves the tree.

use super::*;
use day_spec::{Event, NodeId};
use day_toolkit_arkui::{AHandle, ArkUi, piece};

#[link(name = "native_window")]
unsafe extern "C" {
    fn OH_NativeWindow_CreateNativeWindowFromSurfaceId(
        surface_id: u64,
        window: *mut *mut c_void,
    ) -> i32;
    fn OH_NativeWindow_DestroyNativeWindow(window: *mut c_void);
}

/// What the ArkTS side reports, as `pieceEvent`'s `num`.
mod code {
    pub const SURFACE: i32 = 1;
    pub const GONE: i32 = 2;
    pub const TOUCH: i32 = 3;
    pub const KEY: i32 = 4;
    pub const FOCUS: i32 = 5;
}

/// One live surface: its window while it has one.
#[derive(Default)]
struct Slot {
    window: Option<NonNull<c_void>>,
    native_id: u64,
}

day_reactive::tls_group! {
    static SLOTS: RefCell<HashMap<u64, Slot>> = RefCell::new(HashMap::new());
    // The surface each ArkTS node shows, keyed by the handle's pointer.
    static HANDLES: RefCell<HashMap<usize, (u64, NodeId)>> = RefCell::new(HashMap::new());
}

fn token(node: NodeId) -> usize {
    usize::try_from(node.0).unwrap_or_default()
}

/// Detach the renderer, then destroy the window it drew into.
fn surface_gone(surface: u64, node: NodeId) {
    let window = SLOTS.with(|s| {
        s.borrow_mut()
            .get_mut(&surface)
            .and_then(|slot| slot.window.take())
    });
    let Some(window) = window else {
        return;
    };
    host::detach(surface, token(node));
    // SAFETY: the window `OH_NativeWindow_CreateNativeWindowFromSurfaceId` made, destroyed once,
    // after the renderer let go of everything made from it.
    unsafe { OH_NativeWindow_DestroyNativeWindow(window.as_ptr()) };
}

fn numbers(text: &str) -> impl Iterator<Item = f64> + '_ {
    text.split_whitespace().map(|n| n.parse().unwrap_or(0.0))
}

/// A report from the ArkTS side, which arrived at the piece's node as `Event::Custom`.
pub(crate) fn report(surface: u64, node: NodeId, num: f64, text: &str) {
    match num as i32 {
        code::SURFACE => {
            let mut parts = text.split_whitespace();
            let native_id: u64 = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
            let mut rest = parts.map(|n| n.parse::<f64>().unwrap_or(0.0));
            let (width, height) = (rest.next().unwrap_or(0.0), rest.next().unwrap_or(0.0));
            let scale = rest.next().filter(|d| *d > 0.0).unwrap_or(1.0);
            let size = SurfaceSize {
                width: width.max(0.0) as u32,
                height: height.max(0.0) as u32,
                scale,
            };
            let current = SLOTS.with(|s| {
                s.borrow()
                    .get(&surface)
                    .map(|slot| (slot.window, slot.native_id))
            });
            match current {
                Some((Some(_), id)) if id == native_id => {
                    host::resize(surface, token(node), size);
                    return;
                }
                Some((Some(_), _)) => surface_gone(surface, node),
                _ => {}
            }
            let mut raw = std::ptr::null_mut();
            // SAFETY: an id the XComponent's controller just reported; the window comes back
            // owned by this crate until `surface_gone`.
            let made = unsafe { OH_NativeWindow_CreateNativeWindowFromSurfaceId(native_id, &raw mut raw) };
            let Some(window) = NonNull::new(raw).filter(|_| made == 0) else {
                return;
            };
            SLOTS.with(|s| {
                let mut slots = s.borrow_mut();
                let slot = slots.entry(surface).or_default();
                slot.window = Some(window);
                slot.native_id = native_id;
            });
            host::attach(
                surface,
                token(node),
                SurfaceTarget::Ohos { window },
                size,
            );
        }
        code::GONE => surface_gone(surface, node),
        code::TOUCH => {
            let mut n = numbers(text);
            let phase = match n.next().unwrap_or(3.0) as i32 {
                0 => TouchPhase::Began,
                1 => TouchPhase::Moved,
                2 => TouchPhase::Ended,
                _ => TouchPhase::Cancelled,
            };
            let id = n.next().unwrap_or(0.0).max(0.0) as u64;
            let position = Point {
                x: n.next().unwrap_or(0.0),
                y: n.next().unwrap_or(0.0),
            };
            host::input(
                surface,
                InputEvent::Touch {
                    id,
                    phase,
                    position,
                },
            );
        }
        code::KEY => {
            let mut n = numbers(text);
            let code = n.next().unwrap_or(0.0) as i32;
            let pressed = n.next().unwrap_or(0.0) > 0.5;
            host::input(
                surface,
                InputEvent::Key(KeyEvent {
                    code: key_code(code),
                    pressed,
                    repeat: false,
                    text: None,
                    modifiers: Modifiers::default(),
                }),
            );
        }
        code::FOCUS => {
            let gained = text == "1";
            day_toolkit_arkui::emit(node, Event::FocusChanged(gained));
            host::input(surface, InputEvent::Focus(gained));
        }
        _ => {}
    }
}

/// An OpenHarmony `KeyCode` as a [`KeyCode`].
fn key_code(code: i32) -> KeyCode {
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
    let index = |base: i32| usize::try_from(code - base).unwrap_or_default();
    match code {
        2000..=2009 => DIGITS[index(2000)],
        2012 => K::ArrowUp,
        2013 => K::ArrowDown,
        2014 => K::ArrowLeft,
        2015 => K::ArrowRight,
        2017..=2042 => LETTERS[index(2017)],
        2043 => K::Comma,
        2044 => K::Period,
        2045 => K::AltLeft,
        2046 => K::AltRight,
        2047 => K::ShiftLeft,
        2048 => K::ShiftRight,
        2049 => K::Tab,
        2050 => K::Space,
        2054 => K::Enter,
        2055 => K::Backspace,
        2056 => K::Backquote,
        2057 => K::Minus,
        2058 => K::Equal,
        2059 => K::BracketLeft,
        2060 => K::BracketRight,
        2061 => K::Backslash,
        2062 => K::Semicolon,
        2063 => K::Quote,
        2064 => K::Slash,
        2068 => K::PageUp,
        2069 => K::PageDown,
        2070 => K::Escape,
        2071 => K::Delete,
        2072 => K::ControlLeft,
        2073 => K::ControlRight,
        2074 => K::CapsLock,
        2076 => K::MetaLeft,
        2077 => K::MetaRight,
        2081 => K::Home,
        2082 => K::End,
        2090..=2101 => FUNCTION[index(2090)],
        other => K::Unidentified(other.unsigned_abs()),
    }
}

// --- The renderer --------------------------------------------------------------------------

fn make(_backend: &mut ArkUi, p: &GpuSurfaceProps, id: NodeId) -> AHandle {
    let h = piece::make(KIND, id, "");
    HANDLES.with(|m| m.borrow_mut().insert(h.0 as usize, (p.surface, id)));
    SLOTS.with(|s| {
        s.borrow_mut().entry(p.surface).or_default();
    });
    h
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the renderer table fixes this signature"
)]
fn update(_backend: &mut ArkUi, _h: &AHandle, patch: &GpuSurfacePatch) {
    match *patch {}
}

/// The piece left the tree: detach and destroy the window now; the ArkTS node is disposed by
/// the bridge, and its later reports find nothing.
fn release(_backend: &mut ArkUi, h: &AHandle) {
    let Some((surface, node)) = HANDLES.with(|m| m.borrow_mut().remove(&(h.0 as usize))) else {
        return;
    };
    surface_gone(surface, node);
    SLOTS.with(|s| s.borrow_mut().remove(&surface));
}

day_spec::renderer!(day_toolkit_arkui::RENDERERS, ArkUi,
    kind: KIND, props: GpuSurfaceProps, patch: GpuSurfacePatch,
    make: make, update: update, measure: day_spec::fill_measure, release: release);
