// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! UIKit: the surface is a `UIView` whose layer class is `CAMetalLayer`. The view attaches the
//! surface when it is in a window with a non-empty size, keeps the layer's scale in step with
//! the screen, and turns touches and hardware-keyboard presses into [`InputEvent`]s. Day frames
//! it like any leaf. The display link stops in the background, so no frame (and no GPU work,
//! which iOS forbids there) runs while the app is not visible.

use super::*;
use day_spec::{Event, NodeId};
use day_toolkit_uikit::Uikit;
use objc2::rc::Retained;
use objc2::runtime::AnyClass;
use objc2::{ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_core_foundation::CGRect;
use objc2_foundation::NSSet;
use objc2_quartz_core::CAMetalLayer;
use objc2_ui_kit::{
    UIEvent, UIKeyModifierFlags, UIPress, UIPressesEvent, UIResponder, UITouch, UIView,
};

pub struct ViewIvars {
    surface: u64,
    node: NodeId,
    attached: Cell<bool>,
}

define_class!(
    #[unsafe(super(UIView, UIResponder))]
    #[thread_kind = MainThreadOnly]
    #[name = "DayGpuSurfaceUIView"]
    #[ivars = ViewIvars]
    pub struct SurfaceView;

    impl SurfaceView {
        #[unsafe(method(layerClass))]
        fn layer_class() -> &'static AnyClass {
            CAMetalLayer::class()
        }

        #[unsafe(method(canBecomeFirstResponder))]
        fn can_become_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(layoutSubviews))]
        fn layout_subviews(&self) {
            // SAFETY: UIView's own `layoutSubviews`, on the main thread.
            let () = unsafe { msg_send![super(self), layoutSubviews] };
            self.sync();
        }

        #[unsafe(method(didMoveToWindow))]
        fn did_move_to_window(&self) {
            // SAFETY: UIView's own `didMoveToWindow`, on the main thread.
            let () = unsafe { msg_send![super(self), didMoveToWindow] };
            self.sync();
        }

        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            // SAFETY: UIResponder's own `becomeFirstResponder`, on the main thread.
            let became: bool = unsafe { msg_send![super(self), becomeFirstResponder] };
            if became {
                day_toolkit_uikit::emit(self.ivars().node, Event::FocusChanged(true));
                self.send(InputEvent::Focus(true));
            }
            became
        }

        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            // SAFETY: UIResponder's own `resignFirstResponder`, on the main thread.
            let resigned: bool = unsafe { msg_send![super(self), resignFirstResponder] };
            if resigned {
                day_toolkit_uikit::emit(self.ivars().node, Event::FocusChanged(false));
                self.send(InputEvent::Focus(false));
            }
            resigned
        }

        #[unsafe(method(touchesBegan:withEvent:))]
        fn touches_began(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            // A touch gives the surface the hardware keyboard, as a click does on a desktop.
            if !self.isFirstResponder() {
                self.becomeFirstResponder();
            }
            self.touches(touches, TouchPhase::Began);
        }

        #[unsafe(method(touchesMoved:withEvent:))]
        fn touches_moved(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.touches(touches, TouchPhase::Moved);
        }

        #[unsafe(method(touchesEnded:withEvent:))]
        fn touches_ended(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.touches(touches, TouchPhase::Ended);
        }

        #[unsafe(method(touchesCancelled:withEvent:))]
        fn touches_cancelled(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.touches(touches, TouchPhase::Cancelled);
        }

        #[unsafe(method(pressesBegan:withEvent:))]
        fn presses_began(&self, presses: &NSSet<UIPress>, _event: Option<&UIPressesEvent>) {
            self.presses(presses, true);
        }

        #[unsafe(method(pressesEnded:withEvent:))]
        fn presses_ended(&self, presses: &NSSet<UIPress>, _event: Option<&UIPressesEvent>) {
            self.presses(presses, false);
        }

        #[unsafe(method(pressesCancelled:withEvent:))]
        fn presses_cancelled(&self, presses: &NSSet<UIPress>, _event: Option<&UIPressesEvent>) {
            self.presses(presses, false);
        }
    }
);

impl SurfaceView {
    /// A view for the surface with `surface`'s id, reporting focus to Day's `node`.
    pub fn new(mtm: MainThreadMarker, surface: u64, node: NodeId) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ViewIvars {
            surface,
            node,
            attached: Cell::new(false),
        });
        // SAFETY: UIView's designated initializer, with a zero frame Day replaces at layout.
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: CGRect::ZERO] };
        view.setMultipleTouchEnabled(true);
        view.setOpaque(true);
        view
    }

    fn owner(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }

    fn send(&self, event: InputEvent) {
        host::input(self.ivars().surface, event);
    }

    fn metal_layer(&self) -> Retained<CAMetalLayer> {
        let layer = self.layer();
        // SAFETY: `layerClass` makes every instance's layer a CAMetalLayer.
        unsafe { Retained::cast_unchecked(layer) }
    }

    /// Attach, resize or detach the surface to match the view's window, size and scale.
    fn sync(&self) {
        let ivars = self.ivars();
        let Some(window) = self.window() else {
            self.detach();
            return;
        };
        let scale = window.screen().scale();
        self.setContentScaleFactor(scale);
        let layer = self.metal_layer();
        layer.setContentsScale(scale);
        let bounds = self.bounds().size;
        let size = SurfaceSize {
            width: (bounds.width * scale).round() as u32,
            height: (bounds.height * scale).round() as u32,
            scale,
        };
        if ivars.attached.get() {
            host::resize(ivars.surface, self.owner(), size);
        } else if !size.is_empty() {
            let target = SurfaceTarget::UiKit {
                view: NonNull::from(self).cast(),
                layer: NonNull::from(&*layer).cast(),
            };
            ivars.attached.set(true);
            host::attach(ivars.surface, self.owner(), target, size);
        }
    }

    /// Give the surface up: the view left its window or the piece left the tree.
    pub fn detach(&self) {
        if self.ivars().attached.replace(false) {
            host::detach(self.ivars().surface, self.owner());
        }
    }

    fn touches(&self, touches: &NSSet<UITouch>, phase: TouchPhase) {
        for touch in touches {
            let p = touch.locationInView(Some(self));
            self.send(InputEvent::Touch {
                // A UITouch is the same object from touch-down to lift.
                id: std::ptr::from_ref(&*touch) as u64,
                phase,
                position: Point { x: p.x, y: p.y },
            });
        }
    }

    fn presses(&self, presses: &NSSet<UIPress>, pressed: bool) {
        for press in presses {
            let Some(key) = press.key(self.mtm()) else {
                continue;
            };
            let flags = key.modifierFlags();
            let modifiers = Modifiers {
                shift: flags.contains(UIKeyModifierFlags::Shift),
                control: flags.contains(UIKeyModifierFlags::Control),
                alt: flags.contains(UIKeyModifierFlags::Alternate),
                meta: flags.contains(UIKeyModifierFlags::Command),
            };
            let text = if pressed {
                Some(key.characters().to_string()).filter(|t| t.chars().all(is_typed) && !t.is_empty())
            } else {
                None
            };
            self.send(InputEvent::Key(KeyEvent {
                code: key_code(key.keyCode().0),
                pressed,
                repeat: false,
                text,
                modifiers,
            }));
        }
    }
}

/// Whether `c` is text a key typed, not a control character or a function-key code point.
fn is_typed(c: char) -> bool {
    !c.is_control() && !('\u{F700}'..='\u{F8FF}').contains(&c)
}

/// A USB HID keyboard usage (what `UIKey.keyCode` reports) as a [`KeyCode`].
fn key_code(usage: isize) -> KeyCode {
    use KeyCode as K;
    const LETTERS: [KeyCode; 26] = [
        K::KeyA, K::KeyB, K::KeyC, K::KeyD, K::KeyE, K::KeyF, K::KeyG, K::KeyH, K::KeyI,
        K::KeyJ, K::KeyK, K::KeyL, K::KeyM, K::KeyN, K::KeyO, K::KeyP, K::KeyQ, K::KeyR,
        K::KeyS, K::KeyT, K::KeyU, K::KeyV, K::KeyW, K::KeyX, K::KeyY, K::KeyZ,
    ];
    const DIGITS: [KeyCode; 10] = [
        K::Digit1, K::Digit2, K::Digit3, K::Digit4, K::Digit5, K::Digit6, K::Digit7, K::Digit8,
        K::Digit9, K::Digit0,
    ];
    const FUNCTION: [KeyCode; 12] = [
        K::F1, K::F2, K::F3, K::F4, K::F5, K::F6, K::F7, K::F8, K::F9, K::F10, K::F11, K::F12,
    ];
    let Ok(u) = usize::try_from(usage) else {
        return K::Unidentified(0);
    };
    match u {
        0x04..=0x1D => LETTERS[u - 0x04],
        0x1E..=0x27 => DIGITS[u - 0x1E],
        0x28 => K::Enter,
        0x29 => K::Escape,
        0x2A => K::Backspace,
        0x2B => K::Tab,
        0x2C => K::Space,
        0x2D => K::Minus,
        0x2E => K::Equal,
        0x2F => K::BracketLeft,
        0x30 => K::BracketRight,
        0x31 => K::Backslash,
        0x33 => K::Semicolon,
        0x34 => K::Quote,
        0x35 => K::Backquote,
        0x36 => K::Comma,
        0x37 => K::Period,
        0x38 => K::Slash,
        0x39 => K::CapsLock,
        0x3A..=0x45 => FUNCTION[u - 0x3A],
        0x4A => K::Home,
        0x4B => K::PageUp,
        0x4C => K::Delete,
        0x4D => K::End,
        0x4E => K::PageDown,
        0x4F => K::ArrowRight,
        0x50 => K::ArrowLeft,
        0x51 => K::ArrowDown,
        0x52 => K::ArrowUp,
        0xE0 => K::ControlLeft,
        0xE1 => K::ShiftLeft,
        0xE2 => K::AltLeft,
        0xE3 => K::MetaLeft,
        0xE4 => K::ControlRight,
        0xE5 => K::ShiftRight,
        0xE6 => K::AltRight,
        0xE7 => K::MetaRight,
        other => K::Unidentified(u32::try_from(other).unwrap_or(u32::MAX)),
    }
}

// --- The renderer --------------------------------------------------------------------------

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the renderer table fixes this signature"
)]
fn make(backend: &mut Uikit, p: &GpuSurfaceProps, id: NodeId) -> Retained<UIView> {
    Retained::into_super(SurfaceView::new(backend.mtm(), p.surface, id))
}

fn update(_backend: &mut Uikit, _h: &Retained<UIView>, patch: &GpuSurfacePatch) {
    match *patch {}
}

fn release(_backend: &mut Uikit, h: &Retained<UIView>) {
    if let Some(view) = h.downcast_ref::<SurfaceView>() {
        view.detach();
    }
}

day_spec::renderer!(day_toolkit_uikit::RENDERERS, Uikit,
    kind: KIND, props: GpuSurfaceProps, patch: GpuSurfacePatch,
    make: make, update: update, measure: day_spec::fill_measure, release: release);
