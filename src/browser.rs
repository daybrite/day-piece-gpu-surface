// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! The browser half of the web arm, staged with this crate by day-build. It watches the canvas
//! for size and input and reports both to the piece's node on the Custom channel, as text the
//! web glue (lib-dom.rs) reads back:
//!
//! | `num` | Report | Text |
//! |---|---|---|
//! | 1 | size | element, width and height in pixels, pixels per CSS pixel |
//! | 2 | pointer down | button, x, y, clicks, modifiers |
//! | 3 | pointer moved | x, y |
//! | 4 | pointer up | button, x, y |
//! | 5 | touch | phase (0 began, 1 moved, 2 ended, 3 cancelled), id, x, y |
//! | 6 | wheel | unit (0 pixels, 1 lines), dx, dy, x, y, as the DOM reports them |
//! | 7 | key | pressed, repeat, modifiers, `KeyboardEvent.code`, the typed text |
//! | 8 | focus | 1 gained, 0 lost |
//! | 9, 10 | pointer entered, left | |
//! | 11 | pinch | change in scale, x, y, phase (0 began, 1 changed, 2 ended) |
//!
//! Positions are CSS pixels from the canvas's top-left corner. Modifiers are bits: 1 Shift,
//! 2 Control, 4 Alt, 8 Meta.

day_bridge::bridge! {
    #[day_bridge::declare]
    extern "day" {
        fn attach_canvas(id: i32);
    }
    #[day_bridge::impl(js, platforms = [web])]
    js!(r#"
        function attach_canvas(id) {
            const el = dayHost.dom.element(id);
            if (!el) return;
            el.tabIndex = 0;
            const report = (code, ...values) => dayHost.dom.emit(id, code, values.join(' '));
            const handlers = [];
            const on = (target, name, handler, options) => {
                target.addEventListener(name, handler, options);
                handlers.push([target, name, handler, options]);
            };
            const mods = e => (e.shiftKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.altKey ? 4 : 0) | (e.metaKey ? 8 : 0);
            const at = e => {
                const r = el.getBoundingClientRect();
                return [e.clientX - r.left, e.clientY - r.top];
            };

            // Size in device pixels. Browsers that report the device-pixel box give exact
            // pixels; the others get the CSS size times the pixel ratio, rounded.
            let last = '';
            const size = (entry) => {
                const dpr = window.devicePixelRatio || 1;
                const box = entry?.devicePixelContentBoxSize?.[0];
                const rect = el.getBoundingClientRect();
                const w = box ? box.inlineSize : Math.round(rect.width * dpr);
                const h = box ? box.blockSize : Math.round(rect.height * dpr);
                const text = `${w} ${h} ${dpr}`;
                if (text === last) return;
                last = text;
                report(1, id, w, h, dpr);
            };
            const observer = new ResizeObserver(entries => size(entries[entries.length - 1]));
            try { observer.observe(el, { box: 'device-pixel-content-box' }); } catch { observer.observe(el); }
            // A move to a display of another density changes no CSS size, so nothing above sees it.
            let media = null;
            const watchDensity = () => {
                media?.removeEventListener('change', densityChanged);
                media = matchMedia(`(resolution: ${window.devicePixelRatio || 1}dppx)`);
                media.addEventListener('change', densityChanged);
            };
            const densityChanged = () => { size(null); watchDensity(); };
            watchDensity();

            // Pointers. Fingers report as touches; a mouse or a pen as a pointer, with a click
            // count of its own (pointer events carry none).
            let lastDown = { t: 0, x: 0, y: 0, n: 0 };
            on(el, 'pointerdown', e => {
                el.focus({ preventScroll: true });
                el.setPointerCapture(e.pointerId);
                const [x, y] = at(e);
                if (e.pointerType === 'touch') { report(5, 0, e.pointerId, x, y); e.preventDefault(); return; }
                const near = e.timeStamp - lastDown.t < 500 && Math.hypot(x - lastDown.x, y - lastDown.y) < 5;
                lastDown = { t: e.timeStamp, x, y, n: near ? lastDown.n + 1 : 1 };
                report(2, e.button, x, y, lastDown.n, mods(e));
                e.preventDefault();
            });
            on(el, 'pointermove', e => {
                const [x, y] = at(e);
                if (e.pointerType === 'touch') report(5, 1, e.pointerId, x, y);
                else report(3, x, y);
            });
            const up = (cancelled) => e => {
                const [x, y] = at(e);
                if (e.pointerType === 'touch') report(5, cancelled ? 3 : 2, e.pointerId, x, y);
                else report(4, e.button, x, y);
            };
            on(el, 'pointerup', up(false));
            on(el, 'pointercancel', up(true));
            on(el, 'pointerenter', e => { if (e.pointerType !== 'touch') report(9); });
            on(el, 'pointerleave', e => { if (e.pointerType !== 'touch') report(10); });
            on(el, 'contextmenu', e => e.preventDefault());

            // Wheels and trackpads. A trackpad pinch arrives as a wheel with Control held in
            // Chromium and Firefox, and as gesture events in Safari.
            on(el, 'wheel', e => {
                const [x, y] = at(e);
                if (e.ctrlKey && e.deltaMode === 0) report(11, -e.deltaY * 0.01, x, y, 1);
                else report(6, e.deltaMode === 0 ? 0 : 1, e.deltaX, e.deltaY, x, y);
                e.preventDefault();
            }, { passive: false });
            let scale = 1;
            const gesture = phase => e => {
                const [x, y] = at(e);
                const delta = phase === 0 ? 0 : e.scale / scale - 1;
                scale = phase === 2 ? 1 : e.scale;
                report(11, delta, x, y, phase);
                e.preventDefault();
            };
            on(el, 'gesturestart', gesture(0), { passive: false });
            on(el, 'gesturechange', gesture(1), { passive: false });
            on(el, 'gestureend', gesture(2), { passive: false });

            // Keys. Keys the page would act on (Space and the arrows scroll it) stay with the
            // surface, while shortcuts with Control or Meta still reach the browser.
            const key = pressed => e => {
                const text = pressed && e.key.length === 1 ? e.key : '';
                report(7, pressed ? 1 : 0, e.repeat ? 1 : 0, mods(e), e.code || 'Unidentified', text);
                if (!e.ctrlKey && !e.metaKey) e.preventDefault();
            };
            on(el, 'keydown', key(true));
            on(el, 'keyup', key(false));
            on(el, 'focus', () => report(8, 1));
            on(el, 'blur', () => report(8, 0));

            dayHost.dom.onRelease(id, () => {
                observer.disconnect();
                media?.removeEventListener('change', densityChanged);
                for (const [target, name, handler, options] of handlers) target.removeEventListener(name, handler, options);
            });
        }
    "#);
    #[day_bridge::impl(rust, platforms = [other])]
    fn attach_canvas(id: i32) { let _ = id; }
}

/// Watch the canvas element `id` for size and input.
pub(crate) fn attach(id: u32) {
    attach_canvas(i32::try_from(id).unwrap_or(i32::MAX));
}
