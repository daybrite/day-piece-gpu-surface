// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! The AppKit host in-process, in a window that is never shown: the view attaches a
//! `CAMetalLayer` surface when it joins the window, follows its size, turns real `NSEvent`s into
//! the surface's input, and detaches when it leaves. Day is not running, so the test stands in
//! for the backend's main-loop door, the one piece of Day the surface needs here.

use day_piece_gpu_surface::__appkit::surface_view;
use day_piece_gpu_surface::{
    Frame, GpuSurface, KeyCode, MouseButton, Point, Redraw, SurfaceHandler, SurfaceSize,
    SurfaceTarget,
};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEvent,
    NSEventModifierFlags, NSEventType, NSView, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Mutex;

type Posted = Box<dyn FnOnce() + Send>;

/// What the stand-in main-loop door has queued.
static POSTED: Mutex<Vec<Posted>> = Mutex::new(Vec::new());

/// Runs what was posted, as the next turn of the main loop would.
fn turn() {
    loop {
        let batch = std::mem::take(&mut *POSTED.lock().expect("the queue"));
        if batch.is_empty() {
            return;
        }
        for f in batch {
            f();
        }
    }
}

#[derive(Default)]
struct Seen {
    attached: Option<(SurfaceTarget, SurfaceSize)>,
    detached: bool,
}

struct Recorder(Rc<RefCell<Seen>>);

impl SurfaceHandler for Recorder {
    fn attach(&mut self, target: &SurfaceTarget, size: SurfaceSize) {
        self.0.borrow_mut().attached = Some((*target, size));
    }
    fn frame(&mut self, _: &mut Frame) -> Redraw {
        Redraw::Wait
    }
    fn detach(&mut self) {
        self.0.borrow_mut().detached = true;
    }
}

fn key(window: &NSWindow, kind: NSEventType, chars: &str, code: u16) {
    let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        kind,
        NSPoint::ZERO,
        NSEventModifierFlags::empty(),
        0.0,
        window.windowNumber(),
        None,
        &NSString::from_str(chars),
        &NSString::from_str(chars),
        false,
        code,
    )
    .expect("a key event");
    window.sendEvent(&event);
}

/// A mouse event at `at` in the view's coordinates (points from the top left), handed to the
/// view's responder method: AppKit does not route mouse events to a window that was never
/// ordered in.
fn mouse(window: &NSWindow, view: &NSView, kind: NSEventType, at: Point) {
    let location = view.convertPoint_toView(NSPoint::new(at.x, at.y), None);
    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind,
        location,
        NSEventModifierFlags::empty(),
        0.0,
        window.windowNumber(),
        None,
        0,
        1,
        1.0,
    )
    .expect("a mouse event");
    match kind {
        NSEventType::LeftMouseDown => view.mouseDown(&event),
        NSEventType::LeftMouseUp => view.mouseUp(&event),
        NSEventType::LeftMouseDragged => view.mouseDragged(&event),
        _ => view.mouseMoved(&event),
    }
}

fn main() {
    let mtm = MainThreadMarker::new().expect("the test's own main runs on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    // No Dock icon and no activation: the window below is never ordered in.
    app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
    day_reactive::install_main_poster(|f| POSTED.lock().expect("the queue").push(f));

    // SAFETY: a plain titled window, released by Rust (not on close), used on the main thread.
    let window = unsafe {
        let w = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(800.0, 600.0)),
            NSWindowStyleMask::Titled,
            NSBackingStoreType::Buffered,
            false,
        );
        w.setReleasedWhenClosed(false);
        w
    };
    let scale = window.backingScaleFactor();
    let pixels = |points: f64| (points * scale).round() as u32;

    let seen = Rc::new(RefCell::new(Seen::default()));
    let surface = GpuSurface::new(Recorder(seen.clone()));
    let view = surface_view(mtm, &surface);
    let content: Retained<NSView> = window.contentView().expect("a content view");
    view.setFrame(content.bounds());

    // Joining the window reports the surface; the handler hears on the next turn of the loop.
    content.addSubview(&view);
    assert!(
        seen.borrow().attached.is_none(),
        "attach waits for the loop"
    );
    turn();
    let (target, size) = seen.borrow().attached.expect("the surface attached");
    assert_eq!((size.width, size.height), (pixels(800.0), pixels(600.0)));
    assert!((size.scale - scale).abs() < f64::EPSILON);
    let layer = view.layer().expect("a backing layer");
    assert_eq!(
        target.metal_layer().map(|p| p.as_ptr().cast_const()),
        Some(std::ptr::from_ref(&*layer).cast()),
        "the target is the view's own layer"
    );
    assert!(
        layer.class().name().to_str() == Ok("CAMetalLayer"),
        "the backing layer is a CAMetalLayer, not {:?}",
        layer.class().name()
    );
    assert!(surface.is_attached());

    // A new frame size reaches the surface at once.
    view.setFrameSize(NSSize::new(400.0, 300.0));
    let size = surface.size().expect("a size");
    assert_eq!((size.width, size.height), (pixels(400.0), pixels(300.0)));

    // Keys through the window to the first responder, polled the way a game reads them.
    assert!(
        window.makeFirstResponder(Some(&view)),
        "the view takes the keyboard"
    );
    key(&window, NSEventType::KeyDown, "w", 13);
    assert!(surface.input().is_pressed(KeyCode::KeyW));
    key(&window, NSEventType::KeyDown, "d", 2);
    assert!((surface.input().axis(&[KeyCode::KeyA], &[KeyCode::KeyD]) - 1.0).abs() < f32::EPSILON);
    key(&window, NSEventType::KeyUp, "w", 13);
    key(&window, NSEventType::KeyUp, "d", 2);
    assert!(!surface.input().any_pressed(&[KeyCode::KeyW, KeyCode::KeyD]));

    // The pointer, in points from the view's top left.
    let at = Point { x: 120.0, y: 40.0 };
    mouse(&window, &view, NSEventType::LeftMouseDown, at);
    assert!(surface.input().is_button_down(MouseButton::Left));
    assert_eq!(surface.input().pointer(), Some(at));
    let to = Point { x: 180.0, y: 90.0 };
    mouse(&window, &view, NSEventType::LeftMouseDragged, to);
    assert_eq!(surface.input().pointer(), Some(to));
    mouse(&window, &view, NSEventType::LeftMouseUp, to);
    assert!(!surface.input().is_button_down(MouseButton::Left));

    // Leaving the window gives the surface up at once.
    view.removeFromSuperview();
    assert!(seen.borrow().detached, "the handler let go of the layer");
    assert!(!surface.is_attached());
    turn();

    println!("appkit-host: attach, resize, keys, pointer and detach all behave");
}
