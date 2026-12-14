// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

// The day-piece-gpu-surface crate's Android view: a SurfaceView whose Surface the Rust side turns
// into an ANativeWindow for Vulkan. Staged into the app's Gradle build through
// [package.metadata.day.android]. Every callback arrives on the main thread, where Day runs, and
// goes straight to a native method; the Rust side owns all state.
package dev.daybrite.day.piece.gpusurface;

import android.content.Context;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;

import dev.daybrite.day.bridge.DayBridge;

/** A SurfaceView reporting its surface, touches, keys and focus to Rust, by owner token. */
public final class DayGpuSurface extends SurfaceView implements SurfaceHolder.Callback {
    /** Touch phases, as the Rust side numbers them. */
    private static final int BEGAN = 0, MOVED = 1, ENDED = 2, CANCELLED = 3;

    private final long owner;

    private DayGpuSurface(Context context, long owner) {
        super(context);
        this.owner = owner;
        getHolder().addCallback(this);
        setFocusable(true);
        setFocusableInTouchMode(true);
    }

    /** The view for one piece, identified to Rust by `owner`. */
    public static View makeSurface(long owner) {
        return new DayGpuSurface(DayBridge.ctx, owner);
    }

    /** The owner token of a view this class made, or 0 for any other view. */
    public static long ownerOf(View view) {
        return view instanceof DayGpuSurface ? ((DayGpuSurface) view).owner : 0;
    }

    private float density() {
        return getResources().getDisplayMetrics().density;
    }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {
        // The size arrives with surfaceChanged, which always follows.
    }

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
        nativeSurface(owner, holder.getSurface(), width, height, density());
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {
        // Returns only once the Rust side has let go of the window; rendering runs on this
        // thread, so no frame is in flight.
        nativeSurfaceGone(owner);
    }

    @Override
    public boolean onTouchEvent(MotionEvent event) {
        int action = event.getActionMasked();
        if (action == MotionEvent.ACTION_DOWN) {
            requestFocus();
        }
        int phase;
        switch (action) {
            case MotionEvent.ACTION_DOWN:
            case MotionEvent.ACTION_POINTER_DOWN:
                phase = BEGAN;
                break;
            case MotionEvent.ACTION_UP:
            case MotionEvent.ACTION_POINTER_UP:
                phase = ENDED;
                break;
            case MotionEvent.ACTION_CANCEL:
                phase = CANCELLED;
                break;
            case MotionEvent.ACTION_MOVE:
                phase = MOVED;
                break;
            default:
                return true;
        }
        if (phase == MOVED || phase == CANCELLED) {
            for (int i = 0; i < event.getPointerCount(); i++) {
                nativeTouch(owner, phase, event.getPointerId(i), event.getX(i), event.getY(i));
            }
        } else {
            int i = event.getActionIndex();
            nativeTouch(owner, phase, event.getPointerId(i), event.getX(i), event.getY(i));
        }
        return true;
    }

    @Override
    public boolean onKeyDown(int keyCode, KeyEvent event) {
        if (keyCode == KeyEvent.KEYCODE_BACK) {
            return super.onKeyDown(keyCode, event);
        }
        nativeKey(owner, keyCode, true, event.getRepeatCount() > 0, event.getUnicodeChar(),
                event.getMetaState());
        return true;
    }

    @Override
    public boolean onKeyUp(int keyCode, KeyEvent event) {
        if (keyCode == KeyEvent.KEYCODE_BACK) {
            return super.onKeyUp(keyCode, event);
        }
        nativeKey(owner, keyCode, false, false, 0, event.getMetaState());
        return true;
    }

    @Override
    protected void onFocusChanged(boolean gained, int direction, android.graphics.Rect previous) {
        super.onFocusChanged(gained, direction, previous);
        nativeFocus(owner, gained);
    }

    private static native void nativeSurface(long owner, Surface surface, int width, int height,
            float density);

    private static native void nativeSurfaceGone(long owner);

    private static native void nativeTouch(long owner, int phase, int id, float x, float y);

    private static native void nativeKey(long owner, int code, boolean pressed, boolean repeat,
            int unicode, int meta);

    private static native void nativeFocus(long owner, boolean gained);
}
