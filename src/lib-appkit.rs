// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! AppKit: the surface is a flipped, layer-backed `NSView` whose backing layer is a
//! `CAMetalLayer`. The view attaches the surface when it is in a window with a non-empty size,
//! keeps the layer's `contentsScale` in step with the display, and turns AppKit's events into
//! [`InputEvent`]s. Day frames it like any leaf.

use super::*;
use day_spec::NodeId;
use day_toolkit_appkit::AppKit;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSEvent, NSEventModifierFlags, NSEventPhase, NSResponder, NSTrackingArea,
    NSTrackingAreaOptions, NSView,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSRect, NSSize, ns_string};
use objc2_quartz_core::{CALayer, CAMetalLayer};

pub struct ViewIvars {
    surface: u64,
    node: NodeId,
    attached: Cell<bool>,
    /// Keyboard focus as the surface reports it: first responder of the key window.
    active: Cell<bool>,
    /// The device-dependent modifier bits of the last `flagsChanged:`, to tell which side's key
    /// moved.
    flags: Cell<usize>,
    tracking: RefCell<Option<Retained<NSTrackingArea>>>,
}

define_class!(
    #[unsafe(super(NSView, NSResponder))]
    #[thread_kind = MainThreadOnly]
    #[name = "DayGpuSurfaceView"]
    #[ivars = ViewIvars]
    pub struct SurfaceView;

    impl SurfaceView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(wantsUpdateLayer))]
        fn wants_update_layer(&self) -> bool {
            true
        }

        #[unsafe(method_id(makeBackingLayer))]
        fn make_backing_layer(&self) -> Retained<CALayer> {
            let layer = CAMetalLayer::new();
            layer.setOpaque(true);
            Retained::into_super(layer)
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            // SAFETY: NSView's own `setFrameSize:`, on the main thread.
            let () = unsafe { msg_send![super(self), setFrameSize: size] };
            self.sync();
        }

        #[unsafe(method(viewWillMoveToWindow:))]
        fn view_will_move_to_window(&self, _window: Option<&AnyObject>) {
            // SAFETY: removing this view as an observer it may or may not be is always allowed.
            unsafe { NSNotificationCenter::defaultCenter().removeObserver(self) };
        }

        #[unsafe(method(viewDidMoveToWindow))]
        fn view_did_move_to_window(&self) {
            if let Some(window) = self.window() {
                let center = NSNotificationCenter::defaultCenter();
                for name in [
                    ns_string!("NSWindowDidBecomeKeyNotification"),
                    ns_string!("NSWindowDidResignKeyNotification"),
                ] {
                    // SAFETY: `windowKeyChanged:` takes one NSNotification; the observer is
                    // removed in `viewWillMoveToWindow:` before the view leaves the window.
                    unsafe {
                        center.addObserver_selector_name_object(
                            self,
                            sel!(windowKeyChanged:),
                            Some(name),
                            Some(&window),
                        );
                    }
                }
            }
            self.sync();
            self.update_active();
        }

        #[unsafe(method(windowKeyChanged:))]
        fn window_key_changed(&self, _note: &NSNotification) {
            self.update_active();
        }

        #[unsafe(method(viewDidChangeBackingProperties))]
        fn view_did_change_backing_properties(&self) {
            self.sync();
        }

        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            day_toolkit_appkit::emit(self.ivars().node, day_spec::Event::FocusChanged(true));
            // AppKit records the view as first responder only after this returns, so the window's
            // key state is all there is to check.
            self.set_active(self.window().is_some_and(|w| w.isKeyWindow()));
            true
        }

        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            day_toolkit_appkit::emit(self.ivars().node, day_spec::Event::FocusChanged(false));
            self.set_active(false);
            true
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            if let Some(old) = self.ivars().tracking.borrow_mut().take() {
                self.removeTrackingArea(&old);
            }
            let options = NSTrackingAreaOptions::MouseMoved
                | NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveInKeyWindow
                | NSTrackingAreaOptions::InVisibleRect;
            // SAFETY: a tracking area owned by this view, with no user info.
            let area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    NSRect::ZERO,
                    options,
                    Some(self),
                    None,
                )
            };
            self.addTrackingArea(&area);
            *self.ivars().tracking.borrow_mut() = Some(area);
            // SAFETY: NSView's own `updateTrackingAreas`.
            let () = unsafe { msg_send![super(self), updateTrackingAreas] };
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if let Some(window) = self.window() {
                window.makeFirstResponder(Some(self));
            }
            self.button(event, MouseButton::Left, true);
        }
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.button(event, MouseButton::Left, false);
        }
        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.button(event, MouseButton::Right, true);
        }
        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.button(event, MouseButton::Right, false);
        }
        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.button(event, other_button(event), true);
        }
        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.button(event, other_button(event), false);
        }
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.moved(event);
        }
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.moved(event);
        }
        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            self.moved(event);
        }
        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            self.moved(event);
        }
        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &NSEvent) {
            self.send(InputEvent::PointerEntered);
            self.moved(event);
        }
        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.send(InputEvent::PointerLeft);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let (x, y) = (event.scrollingDeltaX(), event.scrollingDeltaY());
            // AppKit's deltas move content with the fingers ("natural" scrolling flips the
            // wheel too); the surface reports positive y as content moving down, the same.
            let delta = if event.hasPreciseScrollingDeltas() {
                ScrollDelta::Points { x, y }
            } else {
                ScrollDelta::Lines { x, y }
            };
            self.send(InputEvent::Scroll {
                delta,
                position: self.position(event),
                phase: scroll_phase(event),
            });
        }

        #[unsafe(method(magnifyWithEvent:))]
        fn magnify_with_event(&self, event: &NSEvent) {
            self.send(InputEvent::Zoom {
                delta: event.magnification(),
                position: self.position(event),
                phase: gesture_phase(event.phase()),
            });
        }

        #[unsafe(method(rotateWithEvent:))]
        fn rotate_with_event(&self, event: &NSEvent) {
            // AppKit measures degrees counterclockwise; the surface reports radians clockwise.
            self.send(InputEvent::Rotate {
                radians: -f64::from(event.rotation()).to_radians(),
                position: self.position(event),
                phase: gesture_phase(event.phase()),
            });
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let text = event
                .characters()
                .map(|s| s.to_string())
                .filter(|s| s.chars().any(is_typed));
            self.send(InputEvent::Key(KeyEvent {
                code: key_code(event.keyCode()),
                pressed: true,
                repeat: event.isARepeat(),
                text,
                modifiers: modifiers(event.modifierFlags()),
            }));
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            self.send(InputEvent::Key(KeyEvent {
                code: key_code(event.keyCode()),
                pressed: false,
                repeat: false,
                text: None,
                modifiers: modifiers(event.modifierFlags()),
            }));
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            let flags = event.modifierFlags();
            let raw = flags.0;
            let previous = self.ivars().flags.replace(raw);
            let code = key_code(event.keyCode());
            let mods = modifiers(flags);
            let pressed = match device_bit(code) {
                Some(bit) => raw & bit != 0,
                // Caps Lock reports its lock state.
                None => flags.contains(NSEventModifierFlags::CapsLock),
            };
            if code.is_modifier() {
                self.send(InputEvent::Key(KeyEvent {
                    code,
                    pressed,
                    repeat: false,
                    text: None,
                    modifiers: mods,
                }));
            }
            // AppKit sends no key-up for a key released while Command was held (the press went
            // to the menu as a key equivalent first), so Command's release releases the rest.
            let command = NSEventModifierFlags::Command.0;
            if previous & command != 0 && raw & command == 0 {
                self.release_held_keys(mods);
            }
            self.send(InputEvent::ModifiersChanged(mods));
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
            active: Cell::new(false),
            flags: Cell::new(0),
            tracking: RefCell::new(None),
        });
        // SAFETY: NSView's designated initializer, with a zero frame Day replaces at layout.
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        // Makes AppKit create the backing layer now, through `makeBackingLayer`.
        view.setWantsLayer(true);
        view
    }

    fn owner(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }

    fn send(&self, event: InputEvent) {
        host::input(self.ivars().surface, event);
    }

    /// Attach, resize or detach the surface to match the view's window, size and scale.
    fn sync(&self) {
        let ivars = self.ivars();
        let Some(window) = self.window() else {
            self.detach();
            return;
        };
        let Some(layer) = self.layer() else { return };
        let scale = window.backingScaleFactor();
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
            let target = SurfaceTarget::AppKit {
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

    fn update_active(&self) {
        let active = self.window().is_some_and(|w| {
            w.isKeyWindow()
                && w.firstResponder()
                    .is_some_and(|r| std::ptr::eq(&raw const *r, self.as_ref()))
        });
        self.set_active(active);
    }

    fn set_active(&self, active: bool) {
        if self.ivars().active.replace(active) != active {
            self.send(InputEvent::Focus(active));
        }
    }

    fn position(&self, event: &NSEvent) -> Point {
        let p = self.convertPoint_fromView(event.locationInWindow(), None);
        Point { x: p.x, y: p.y }
    }

    fn moved(&self, event: &NSEvent) {
        self.send(InputEvent::PointerMoved {
            position: self.position(event),
        });
    }

    fn button(&self, event: &NSEvent, button: MouseButton, pressed: bool) {
        let position = self.position(event);
        self.send(if pressed {
            InputEvent::PointerPressed {
                button,
                position,
                clicks: event.clickCount().max(1) as u32,
            }
        } else {
            InputEvent::PointerReleased { button, position }
        });
    }

    fn release_held_keys(&self, modifiers: Modifiers) {
        let Some(shared) = Shared::lookup(self.ivars().surface) else {
            return;
        };
        let held: Vec<KeyCode> = shared
            .state
            .borrow()
            .input
            .pressed_keys()
            .filter(|k| !k.is_modifier())
            .collect();
        for code in held {
            self.send(InputEvent::Key(KeyEvent {
                code,
                pressed: false,
                repeat: false,
                text: None,
                modifiers,
            }));
        }
    }
}

// --- Conversions ---------------------------------------------------------------------------

fn modifiers(flags: NSEventModifierFlags) -> Modifiers {
    Modifiers {
        shift: flags.contains(NSEventModifierFlags::Shift),
        control: flags.contains(NSEventModifierFlags::Control),
        alt: flags.contains(NSEventModifierFlags::Option),
        meta: flags.contains(NSEventModifierFlags::Command),
    }
}

/// The device-dependent `NSEvent` modifier bit for one side's modifier key (IOKit's
/// `NX_DEVICE*KEYMASK`), so releasing one Shift while the other is held reads correctly.
fn device_bit(code: KeyCode) -> Option<usize> {
    Some(match code {
        KeyCode::ControlLeft => 0x0001,
        KeyCode::ShiftLeft => 0x0002,
        KeyCode::ShiftRight => 0x0004,
        KeyCode::MetaLeft => 0x0008,
        KeyCode::MetaRight => 0x0010,
        KeyCode::AltLeft => 0x0020,
        KeyCode::AltRight => 0x0040,
        KeyCode::ControlRight => 0x2000,
        _ => return None,
    })
}

fn other_button(event: &NSEvent) -> MouseButton {
    match event.buttonNumber() {
        2 => MouseButton::Middle,
        n => MouseButton::Other(u8::try_from(n).unwrap_or(u8::MAX)),
    }
}

fn gesture_phase(phase: NSEventPhase) -> GesturePhase {
    if phase.contains(NSEventPhase::Began) || phase.contains(NSEventPhase::MayBegin) {
        GesturePhase::Began
    } else if phase.contains(NSEventPhase::Ended) || phase.contains(NSEventPhase::Cancelled) {
        GesturePhase::Ended
    } else {
        GesturePhase::Changed
    }
}

fn scroll_phase(event: &NSEvent) -> GesturePhase {
    if event.momentumPhase() == NSEventPhase::None {
        gesture_phase(event.phase())
    } else {
        GesturePhase::Momentum
    }
}

/// Whether a character from `-[NSEvent characters]` is text, rather than a control character or
/// one of AppKit's private-use function-key characters (U+F700 to U+F8FF).
fn is_typed(c: char) -> bool {
    !c.is_control() && !('\u{F700}'..='\u{F8FF}').contains(&c)
}

/// The physical key for a macOS virtual key code (`kVK_*` in Carbon's `Events.h`).
fn key_code(code: u16) -> KeyCode {
    use KeyCode as K;
    match code {
        0x00 => K::KeyA,
        0x01 => K::KeyS,
        0x02 => K::KeyD,
        0x03 => K::KeyF,
        0x04 => K::KeyH,
        0x05 => K::KeyG,
        0x06 => K::KeyZ,
        0x07 => K::KeyX,
        0x08 => K::KeyC,
        0x09 => K::KeyV,
        0x0B => K::KeyB,
        0x0C => K::KeyQ,
        0x0D => K::KeyW,
        0x0E => K::KeyE,
        0x0F => K::KeyR,
        0x10 => K::KeyY,
        0x11 => K::KeyT,
        0x12 => K::Digit1,
        0x13 => K::Digit2,
        0x14 => K::Digit3,
        0x15 => K::Digit4,
        0x16 => K::Digit6,
        0x17 => K::Digit5,
        0x18 => K::Equal,
        0x19 => K::Digit9,
        0x1A => K::Digit7,
        0x1B => K::Minus,
        0x1C => K::Digit8,
        0x1D => K::Digit0,
        0x1E => K::BracketRight,
        0x1F => K::KeyO,
        0x20 => K::KeyU,
        0x21 => K::BracketLeft,
        0x22 => K::KeyI,
        0x23 => K::KeyP,
        0x24 => K::Enter,
        0x25 => K::KeyL,
        0x26 => K::KeyJ,
        0x27 => K::Quote,
        0x28 => K::KeyK,
        0x29 => K::Semicolon,
        0x2A => K::Backslash,
        0x2B => K::Comma,
        0x2C => K::Slash,
        0x2D => K::KeyN,
        0x2E => K::KeyM,
        0x2F => K::Period,
        0x30 => K::Tab,
        0x31 => K::Space,
        0x32 => K::Backquote,
        0x33 => K::Backspace,
        0x35 => K::Escape,
        0x36 => K::MetaRight,
        0x37 => K::MetaLeft,
        0x38 => K::ShiftLeft,
        0x39 => K::CapsLock,
        0x3A => K::AltLeft,
        0x3B => K::ControlLeft,
        0x3C => K::ShiftRight,
        0x3D => K::AltRight,
        0x3E => K::ControlRight,
        0x60 => K::F5,
        0x61 => K::F6,
        0x62 => K::F7,
        0x63 => K::F3,
        0x64 => K::F8,
        0x65 => K::F9,
        0x67 => K::F11,
        0x6D => K::F10,
        0x6F => K::F12,
        0x73 => K::Home,
        0x74 => K::PageUp,
        0x75 => K::Delete,
        0x76 => K::F4,
        0x77 => K::End,
        0x78 => K::F2,
        0x79 => K::PageDown,
        0x7A => K::F1,
        0x7B => K::ArrowLeft,
        0x7C => K::ArrowRight,
        0x7D => K::ArrowDown,
        0x7E => K::ArrowUp,
        other => K::Unidentified(u32::from(other)),
    }
}

// --- The renderer --------------------------------------------------------------------------

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the renderer table fixes this signature"
)]
fn make(backend: &mut AppKit, p: &GpuSurfaceProps, id: NodeId) -> Retained<NSView> {
    Retained::into_super(SurfaceView::new(backend.mtm(), p.surface, id))
}

fn update(_backend: &mut AppKit, _h: &Retained<NSView>, patch: &GpuSurfacePatch) {
    match *patch {}
}

fn release(_backend: &mut AppKit, h: &Retained<NSView>) {
    if let Some(view) = h.downcast_ref::<SurfaceView>() {
        view.detach();
    }
}

day_spec::renderer!(day_toolkit_appkit::RENDERERS, AppKit,
    kind: KIND, props: GpuSurfaceProps, patch: GpuSurfacePatch,
    make: make, update: update, measure: day_spec::fill_measure, release: release);
