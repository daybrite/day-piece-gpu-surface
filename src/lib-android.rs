// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! Android: the surface is this crate's `SurfaceView` (src/DayGpuSurface.java). Its holder
//! callbacks hand the `Surface` to Rust, which takes an `ANativeWindow` reference for the
//! renderer and lets it go after the renderer detaches. The window exists only while the view
//! is on screen and the app is in the foreground, so backgrounding the app detaches the surface
//! and returning attaches it again. Touches, hardware keys and focus come through the same view.

use super::*;
use day_spec::{Event, NodeId};
use day_toolkit_material::jni::Env;
use day_toolkit_material::jni::objects::{JClass, JObject};
use day_toolkit_material::{AHandle, Material, java, realize};

day_toolkit_material::java_class! {
    DayGpuSurface => dev.daybrite.day.piece.gpusurface.DayGpuSurface,
    methods {
        static fn makeSurface(owner: jlong) -> android.view.View,
        static fn ownerOf(view: android.view.View) -> jlong,
    },
    native_methods {
        static fn nativeSurface(owner: jlong, surface: android.view.Surface, width: jint,
            height: jint, density: jfloat),
        static fn nativeSurfaceGone(owner: jlong),
        static fn nativeTouch(owner: jlong, phase: jint, id: jint, x: jfloat, y: jfloat),
        static fn nativeKey(owner: jlong, code: jint, pressed: jboolean, repeat: jboolean,
            unicode: jint, meta: jint),
        static fn nativeFocus(owner: jlong, gained: jboolean),
    },
}

#[link(name = "android")]
unsafe extern "C" {
    fn ANativeWindow_fromSurface(env: *mut c_void, surface: *mut c_void) -> *mut c_void;
    fn ANativeWindow_release(window: *mut c_void);
}

/// One live view: which surface it shows, the Day node for focus, and the window while the
/// view has one.
struct Slot {
    surface: u64,
    node: NodeId,
    window: Option<NonNull<c_void>>,
    density: f64,
}

day_reactive::tls_group! {
    static SLOTS: RefCell<HashMap<i64, Slot>> = RefCell::new(HashMap::new());
    static NEXT_OWNER: Cell<i64> = Cell::new(0);
}

fn slot<R>(owner: i64, f: impl FnOnce(&mut Slot) -> R) -> Option<R> {
    SLOTS.with(|s| s.borrow_mut().get_mut(&owner).map(f))
}

fn owner_token(owner: i64) -> usize {
    usize::try_from(owner).unwrap_or_default()
}

/// Detach the renderer, then release the window it drew into.
fn surface_gone(owner: i64) {
    let Some((surface, window)) = slot(owner, |s| (s.surface, s.window.take())) else {
        return;
    };
    host::detach(surface, owner_token(owner));
    if let Some(window) = window {
        // SAFETY: the reference `ANativeWindow_fromSurface` gave in `nativeSurface`, released
        // once, after the renderer let go of everything made from it.
        unsafe { ANativeWindow_release(window.as_ptr()) };
    }
}

impl DayGpuSurfaceNativeInterface for DayGpuSurfaceAPI {
    type Error = day_toolkit_material::jni::errors::Error;

    fn nativeSurface<'l>(
        env: &mut Env<'l>,
        _class: JClass<'l>,
        owner: i64,
        surface: JObject<'l>,
        width: i32,
        height: i32,
        density: f32,
    ) -> Result<(), Self::Error> {
        let density = f64::from(density).max(0.1);
        let size = SurfaceSize {
            width: u32::try_from(width).unwrap_or(0),
            height: u32::try_from(height).unwrap_or(0),
            scale: density,
        };
        let Some((id, window)) = slot(owner, |s| {
            s.density = density;
            (s.surface, s.window)
        }) else {
            return Ok(());
        };
        if window.is_some() {
            host::resize(id, owner_token(owner), size);
            return Ok(());
        }
        // SAFETY: a live JNIEnv for this thread and a local reference to a `Surface`; the window
        // comes back with a reference this crate owns until `surface_gone`.
        let raw = unsafe { ANativeWindow_fromSurface(env.get_raw().cast(), surface.as_raw().cast()) };
        let Some(window) = NonNull::new(raw) else {
            return Ok(());
        };
        slot(owner, |s| s.window = Some(window));
        host::attach(
            id,
            owner_token(owner),
            SurfaceTarget::Android { window },
            size,
        );
        Ok(())
    }

    fn nativeSurfaceGone<'l>(
        _env: &mut Env<'l>,
        _class: JClass<'l>,
        owner: i64,
    ) -> Result<(), Self::Error> {
        surface_gone(owner);
        Ok(())
    }

    fn nativeTouch<'l>(
        _env: &mut Env<'l>,
        _class: JClass<'l>,
        owner: i64,
        phase: i32,
        id: i32,
        x: f32,
        y: f32,
    ) -> Result<(), Self::Error> {
        let Some((surface, density)) = slot(owner, |s| (s.surface, s.density)) else {
            return Ok(());
        };
        let phase = match phase {
            0 => TouchPhase::Began,
            1 => TouchPhase::Moved,
            2 => TouchPhase::Ended,
            _ => TouchPhase::Cancelled,
        };
        host::input(
            surface,
            InputEvent::Touch {
                id: u64::from(id.unsigned_abs()),
                phase,
                position: Point {
                    x: f64::from(x) / density,
                    y: f64::from(y) / density,
                },
            },
        );
        Ok(())
    }

    fn nativeKey<'l>(
        _env: &mut Env<'l>,
        _class: JClass<'l>,
        owner: i64,
        code: i32,
        pressed: bool,
        repeat: bool,
        unicode: i32,
        meta: i32,
    ) -> Result<(), Self::Error> {
        let Some(surface) = slot(owner, |s| s.surface) else {
            return Ok(());
        };
        let text = u32::try_from(unicode)
            .ok()
            .and_then(char::from_u32)
            .filter(|c| *c != '\0' && !c.is_control())
            .map(String::from);
        host::input(
            surface,
            InputEvent::Key(KeyEvent {
                code: key_code(code),
                pressed,
                repeat,
                text,
                modifiers: Modifiers {
                    shift: meta & 0x1 != 0,
                    alt: meta & 0x2 != 0,
                    control: meta & 0x1000 != 0,
                    meta: meta & 0x1_0000 != 0,
                },
            }),
        );
        Ok(())
    }

    fn nativeFocus<'l>(
        _env: &mut Env<'l>,
        _class: JClass<'l>,
        owner: i64,
        gained: bool,
    ) -> Result<(), Self::Error> {
        let Some((surface, node)) = slot(owner, |s| (s.surface, s.node)) else {
            return Ok(());
        };
        day_toolkit_material::emit(node, Event::FocusChanged(gained));
        host::input(surface, InputEvent::Focus(gained));
        Ok(())
    }
}

/// An Android `KeyEvent.KEYCODE_*` value as a [`KeyCode`].
fn key_code(code: i32) -> KeyCode {
    use KeyCode as K;
    const LETTERS: [KeyCode; 26] = [
        K::KeyA, K::KeyB, K::KeyC, K::KeyD, K::KeyE, K::KeyF, K::KeyG, K::KeyH, K::KeyI,
        K::KeyJ, K::KeyK, K::KeyL, K::KeyM, K::KeyN, K::KeyO, K::KeyP, K::KeyQ, K::KeyR,
        K::KeyS, K::KeyT, K::KeyU, K::KeyV, K::KeyW, K::KeyX, K::KeyY, K::KeyZ,
    ];
    const DIGITS: [KeyCode; 10] = [
        K::Digit0, K::Digit1, K::Digit2, K::Digit3, K::Digit4, K::Digit5, K::Digit6, K::Digit7,
        K::Digit8, K::Digit9,
    ];
    const FUNCTION: [KeyCode; 12] = [
        K::F1, K::F2, K::F3, K::F4, K::F5, K::F6, K::F7, K::F8, K::F9, K::F10, K::F11, K::F12,
    ];
    let index = |base: i32| usize::try_from(code - base).unwrap_or_default();
    match code {
        7..=16 => DIGITS[index(7)],
        19 => K::ArrowUp,
        20 => K::ArrowDown,
        21 => K::ArrowLeft,
        22 => K::ArrowRight,
        29..=54 => LETTERS[index(29)],
        55 => K::Comma,
        56 => K::Period,
        57 => K::AltLeft,
        58 => K::AltRight,
        59 => K::ShiftLeft,
        60 => K::ShiftRight,
        61 => K::Tab,
        62 => K::Space,
        66 => K::Enter,
        67 => K::Backspace,
        68 => K::Backquote,
        69 => K::Minus,
        70 => K::Equal,
        71 => K::BracketLeft,
        72 => K::BracketRight,
        73 => K::Backslash,
        74 => K::Semicolon,
        75 => K::Quote,
        76 => K::Slash,
        92 => K::PageUp,
        93 => K::PageDown,
        111 => K::Escape,
        112 => K::Delete,
        113 => K::ControlLeft,
        114 => K::ControlRight,
        115 => K::CapsLock,
        117 => K::MetaLeft,
        118 => K::MetaRight,
        122 => K::Home,
        123 => K::End,
        131..=142 => FUNCTION[index(131)],
        other => K::Unidentified(other.unsigned_abs()),
    }
}

// --- The renderer --------------------------------------------------------------------------

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the renderer table fixes this signature"
)]
fn make(_backend: &mut Material, p: &GpuSurfaceProps, id: NodeId) -> AHandle {
    let owner = NEXT_OWNER.with(|n| {
        let owner = n.get() + 1;
        n.set(owner);
        owner
    });
    SLOTS.with(|s| {
        s.borrow_mut().insert(
            owner,
            Slot {
                surface: p.surface,
                node: id,
                window: None,
                density: 1.0,
            },
        );
    });
    realize("gpu surface", |env| DayGpuSurface::makeSurface(env, owner))
}

fn update(_backend: &mut Material, _h: &AHandle, patch: &GpuSurfacePatch) {
    match *patch {}
}

/// The piece left the tree. The view's surface can outlive this until the view leaves its
/// window, so detach now and forget the owner; the view's later callbacks then find nothing.
fn release(_backend: &mut Material, h: &AHandle) {
    let Some(owner) = java(|env| DayGpuSurface::ownerOf(env, h.0.as_obj())) else {
        return;
    };
    surface_gone(owner);
    SLOTS.with(|s| s.borrow_mut().remove(&owner));
}

day_spec::renderer!(day_toolkit_material::RENDERERS, Material,
    kind: KIND, props: GpuSurfaceProps, patch: GpuSurfacePatch,
    make: make, update: update, measure: day_spec::fill_measure, release: release);
