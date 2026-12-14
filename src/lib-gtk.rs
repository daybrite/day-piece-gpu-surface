// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! GTK: GTK 4 gives a widget no native surface of its own, so the surface is a
//! [`SurfaceTarget::Frames`] target. The renderer draws offscreen and hands each frame to the
//! sink, and this `GtkDrawingArea` paints the latest one. The area also reports its size and
//! scale, and its input through event controllers. Each frame takes a copy through memory, so
//! this costs more than the direct surfaces of the other toolkits; sharing GPU buffers with GTK
//! (dmabuf textures) is the planned faster path.

use super::*;
use day_spec::{Event, NodeId};
use day_toolkit_gtk::Gtk;
use gtk4::glib::translate::IntoGlib;
use gtk4::prelude::*;
use gtk4::{cairo, gdk, glib};

/// One live area.
struct Slot {
    surface: u64,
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

/// The latest frame, as cairo paints it.
type Latest = Rc<RefCell<Option<cairo::ImageSurface>>>;

/// Copy a frame into the cairo surface, reusing it while the size holds. Cairo's ARGB32 is
/// premultiplied BGRA in memory on little-endian machines, the order a sink takes.
fn store(latest: &Latest, pixels: &[u8], width: u32, height: u32, stride: usize) {
    let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) else {
        return;
    };
    let mut slot = latest.borrow_mut();
    let reuse = slot
        .as_ref()
        .is_some_and(|s| s.width() == w && s.height() == h);
    if !reuse {
        *slot = cairo::ImageSurface::create(cairo::Format::ARgb32, w, h).ok();
    }
    let Some(image) = slot.as_mut() else {
        return;
    };
    let target_stride = usize::try_from(image.stride()).unwrap_or(0);
    let row = width as usize * 4;
    if let Ok(mut data) = image.data() {
        for y in 0..height as usize {
            let (from, to) = (y * stride, y * target_stride);
            if let (Some(src), Some(dst)) = (
                pixels.get(from..from + row),
                data.get_mut(to..to + row),
            ) {
                dst.copy_from_slice(src);
            }
        }
    }
    image.mark_dirty();
}

fn modifiers(state: gdk::ModifierType) -> Modifiers {
    Modifiers {
        shift: state.contains(gdk::ModifierType::SHIFT_MASK),
        control: state.contains(gdk::ModifierType::CONTROL_MASK),
        alt: state.contains(gdk::ModifierType::ALT_MASK),
        meta: state.intersects(gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK),
    }
}

fn mouse_button(button: u32) -> MouseButton {
    match button {
        1 => MouseButton::Left,
        2 => MouseButton::Middle,
        3 => MouseButton::Right,
        other => MouseButton::Other(u8::try_from(other).unwrap_or(u8::MAX)),
    }
}

/// The size in pixels the area has now.
fn size_of(area: &gtk4::DrawingArea) -> SurfaceSize {
    let scale = f64::from(area.scale_factor().max(1));
    SurfaceSize {
        width: (f64::from(area.width()) * scale).round() as u32,
        height: (f64::from(area.height()) * scale).round() as u32,
        scale,
    }
}

/// Attach once the area is realized and has a size; resize after that.
fn sync(area: &gtk4::DrawingArea, owner: u64, latest: &Latest) {
    let Some((surface, attached)) = slot(owner, |s| (s.surface, s.attached)) else {
        return;
    };
    let size = size_of(area);
    if attached {
        host::resize(surface, token(owner), size);
        return;
    }
    if !area.is_realized() || size.is_empty() {
        return;
    }
    slot(owner, |s| s.attached = true);
    let weak = area.downgrade();
    let latest = latest.clone();
    host::presenter(
        surface,
        Some(Box::new(move |pixels, width, height, stride| {
            store(&latest, pixels, width, height, stride);
            if let Some(area) = weak.upgrade() {
                area.queue_draw();
            }
        })),
    );
    host::attach(
        surface,
        token(owner),
        SurfaceTarget::Frames(FrameSink::new(surface)),
        size,
    );
}

fn detach(owner: u64) {
    let Some((surface, attached)) = slot(owner, |s| (s.surface, s.attached)) else {
        return;
    };
    if attached {
        slot(owner, |s| s.attached = false);
        host::detach(surface, token(owner));
        host::presenter(surface, None);
    }
}

fn wire_input(area: &gtk4::DrawingArea, surface: u64, node: NodeId) {
    let click = gtk4::GestureClick::new();
    click.set_button(0);
    click.connect_pressed(move |gesture, clicks, x, y| {
        if let Some(widget) = gesture.widget() {
            widget.grab_focus();
        }
        host::input(
            surface,
            InputEvent::PointerPressed {
                button: mouse_button(gesture.current_button()),
                position: Point { x, y },
                clicks: u32::try_from(clicks).unwrap_or(1),
            },
        );
    });
    click.connect_released(move |gesture, _, x, y| {
        host::input(
            surface,
            InputEvent::PointerReleased {
                button: mouse_button(gesture.current_button()),
                position: Point { x, y },
            },
        );
    });
    area.add_controller(click);

    let motion = gtk4::EventControllerMotion::new();
    motion.connect_motion(move |_, x, y| {
        host::input(
            surface,
            InputEvent::PointerMoved {
                position: Point { x, y },
            },
        );
    });
    motion.connect_enter(move |_, _, _| host::input(surface, InputEvent::PointerEntered));
    motion.connect_leave(move |_| host::input(surface, InputEvent::PointerLeft));
    area.add_controller(motion);

    let scroll = gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::BOTH_AXES);
    scroll.connect_scroll(move |controller, dx, dy| {
        let position = controller
            .current_event()
            .and_then(|e| e.position())
            .map_or(Point { x: 0.0, y: 0.0 }, |(x, y)| Point { x, y });
        // GTK's positive y scrolls down, away from the content; the piece's moves content down.
        let delta = if controller.unit() == gdk::ScrollUnit::Surface {
            ScrollDelta::Points { x: -dx, y: -dy }
        } else {
            ScrollDelta::Lines { x: -dx, y: -dy }
        };
        host::input(
            surface,
            InputEvent::Scroll {
                delta,
                position,
                phase: GesturePhase::Changed,
            },
        );
        glib::Propagation::Stop
    });
    area.add_controller(scroll);

    let keys = gtk4::EventControllerKey::new();
    keys.connect_key_pressed(move |_, keyval, _, state| {
        let text = keyval
            .to_unicode()
            .filter(|c| !c.is_control())
            .map(String::from);
        host::input(
            surface,
            InputEvent::Key(KeyEvent {
                code: key_code(keyval),
                pressed: true,
                repeat: false,
                text,
                modifiers: modifiers(state),
            }),
        );
        glib::Propagation::Stop
    });
    keys.connect_key_released(move |_, keyval, _, state| {
        host::input(
            surface,
            InputEvent::Key(KeyEvent {
                code: key_code(keyval),
                pressed: false,
                repeat: false,
                text: None,
                modifiers: modifiers(state),
            }),
        );
    });
    area.add_controller(keys);

    let focus = gtk4::EventControllerFocus::new();
    focus.connect_enter(move |_| {
        day_toolkit_gtk::emit(node, Event::FocusChanged(true));
        host::input(surface, InputEvent::Focus(true));
    });
    focus.connect_leave(move |_| {
        day_toolkit_gtk::emit(node, Event::FocusChanged(false));
        host::input(surface, InputEvent::Focus(false));
    });
    area.add_controller(focus);
}

/// A GDK key symbol as a [`KeyCode`]. GDK names keys, not positions, so the left-hand
/// modifier stands for a generic one.
fn key_code(keyval: gdk::Key) -> KeyCode {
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
    let sym = keyval.to_lower().into_glib();
    let index = |base: u32| (sym - base) as usize;
    match sym {
        0x20 => K::Space,
        0x27 => K::Quote,
        0x2c => K::Comma,
        0x2d => K::Minus,
        0x2e => K::Period,
        0x2f => K::Slash,
        0x30..=0x39 => DIGITS[index(0x30)],
        0x3b => K::Semicolon,
        0x3d => K::Equal,
        0x5b => K::BracketLeft,
        0x5c => K::Backslash,
        0x5d => K::BracketRight,
        0x60 => K::Backquote,
        0x61..=0x7a => LETTERS[index(0x61)],
        0xff08 => K::Backspace,
        0xff09 => K::Tab,
        0xff0d | 0xff8d => K::Enter,
        0xff1b => K::Escape,
        0xff50 => K::Home,
        0xff51 => K::ArrowLeft,
        0xff52 => K::ArrowUp,
        0xff53 => K::ArrowRight,
        0xff54 => K::ArrowDown,
        0xff55 => K::PageUp,
        0xff56 => K::PageDown,
        0xff57 => K::End,
        0xffbe..=0xffc9 => FUNCTION[index(0xffbe)],
        0xffe1 => K::ShiftLeft,
        0xffe2 => K::ShiftRight,
        0xffe3 => K::ControlLeft,
        0xffe4 => K::ControlRight,
        0xffe5 => K::CapsLock,
        0xffe7 | 0xffeb => K::MetaLeft,
        0xffe8 | 0xffec => K::MetaRight,
        0xffe9 => K::AltLeft,
        0xffea => K::AltRight,
        0xffff => K::Delete,
        other => K::Unidentified(other),
    }
}

// --- The renderer --------------------------------------------------------------------------

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the renderer table fixes this signature"
)]
fn make(_backend: &mut Gtk, p: &GpuSurfaceProps, id: NodeId) -> gtk4::Widget {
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
                attached: false,
            },
        );
    });
    let area = gtk4::DrawingArea::new();
    area.set_focusable(true);
    area.set_widget_name(&format!("day-gpu-surface-{owner}"));
    let latest: Latest = Rc::new(RefCell::new(None));
    {
        let latest = latest.clone();
        area.set_draw_func(move |area, cr, width, height| {
            let image = latest.borrow();
            if let Some(image) = image.as_ref() {
                let scale = f64::from(area.scale_factor().max(1));
                cr.scale(1.0 / scale, 1.0 / scale);
                if cr.set_source_surface(image, 0.0, 0.0).is_ok() {
                    let _ = cr.paint();
                }
            } else {
                cr.set_source_rgb(0.0, 0.0, 0.0);
                cr.rectangle(0.0, 0.0, f64::from(width), f64::from(height));
                let _ = cr.fill();
            }
        });
    }
    {
        let latest = latest.clone();
        area.connect_resize(move |area, _, _| sync(area, owner, &latest));
    }
    {
        let latest = latest.clone();
        area.connect_realize(move |area| sync(area, owner, &latest));
    }
    area.connect_scale_factor_notify(move |area| sync(area, owner, &latest));
    area.connect_unrealize(move |_| detach(owner));
    wire_input(&area, p.surface, id);
    // SAFETY: the owner travels on the widget, read back in `release`; it is a plain integer.
    unsafe { area.set_data("day-gpu-surface-owner", owner) };
    area.upcast()
}

fn update(_backend: &mut Gtk, _h: &gtk4::Widget, patch: &GpuSurfacePatch) {
    match *patch {}
}

/// The piece left the tree: detach now; the widget goes with Day's tree.
fn release(_backend: &mut Gtk, h: &gtk4::Widget) {
    // SAFETY: the key holds a `u64`, set in `make`.
    let Some(owner) = (unsafe { h.data::<u64>("day-gpu-surface-owner") }) else {
        return;
    };
    // SAFETY: the pointer `data` returned is valid while the widget lives, which it does here.
    let owner = unsafe { *owner.as_ref() };
    detach(owner);
    SLOTS.with(|s| s.borrow_mut().remove(&owner));
}

day_spec::renderer!(day_toolkit_gtk::RENDERERS, Gtk,
    kind: KIND, props: GpuSurfaceProps, patch: GpuSurfacePatch,
    make: make, update: update, measure: day_spec::fill_measure, release: release);
