// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

// The GPU surface piece's Qt shim: a QWindow of its own, embedded in the widget tree through
// QWidget::createWindowContainer, so the renderer draws into a real native window (an X11 window
// on Linux, an NSView on macOS). The container is the Day handle. The window reports its size and
// scale, the end of its native surface, and its input through one C callback on the GUI thread.
//
// A window container has known limits: the native window always draws over sibling widgets,
// it cannot be translucent, and QWidget::grab() does not capture it.

#include <QtGlobal>
#include <QEvent>
#include <QExposeEvent>
#include <QFocusEvent>
#include <QGuiApplication>
#include <QKeyEvent>
#include <QMouseEvent>
#include <QPlatformSurfaceEvent>
#include <QResizeEvent>
#include <QTouchEvent>
#include <QWheelEvent>
#include <QWidget>
#include <QWindow>

#include <cstdint>
#include <map>

// What the callback reports, matching src/lib-qt.rs.
enum : int {
    SIZE = 0,   // a = width, b = height (view units), c = scale
    GONE = 1,   // the native surface is about to go away
    DOWN = 2,   // a, b = position, c = 0; flags = button | modifiers << 4
    MOVE = 3,
    UP = 4,
    TOUCH = 5,  // a, b = position, c = touch id, d = phase (0 began, 1 moved, 2 ended, 3 cancelled)
    WHEEL = 6,  // a, b = position, c = horizontal, d = vertical; flags bit 16 = in pixels
    KEY = 7,    // a = Qt key, b = pressed, c = repeat, d = the character it types, or 0
    FOCUS = 8,  // a = gained
    ENTER = 9,
    LEAVE = 10,
};

typedef void (*DayGpuCb)(uint64_t owner, int kind, double a, double b, double c, double d,
                         int flags);
static DayGpuCb g_cb = nullptr;

static void report(uint64_t owner, int kind, double a = 0, double b = 0, double c = 0,
                   double d = 0, int flags = 0) {
    if (g_cb)
        g_cb(owner, kind, a, b, c, d, flags);
}

// Shift 1, Control 2, Alt 4, Meta 8, with Apple keyboards' Command as Meta as everywhere else.
static int modifiers(Qt::KeyboardModifiers m) {
    int bits = 0;
    if (m & Qt::ShiftModifier)
        bits |= 1;
#ifdef Q_OS_MACOS
    if (m & Qt::MetaModifier)
        bits |= 2;
    if (m & Qt::ControlModifier)
        bits |= 8;
#else
    if (m & Qt::ControlModifier)
        bits |= 2;
    if (m & Qt::MetaModifier)
        bits |= 8;
#endif
    if (m & Qt::AltModifier)
        bits |= 4;
    return bits;
}

static int button(Qt::MouseButton b) {
    switch (b) {
    case Qt::RightButton:
        return 1;
    case Qt::MiddleButton:
        return 2;
    case Qt::LeftButton:
        return 0;
    default:
        return 3;
    }
}

class DayGpuWindow : public QWindow {
public:
    uint64_t owner = 0;
    bool reported = false;

    DayGpuWindow() {
#if defined(Q_OS_MACOS)
        setSurfaceType(QSurface::MetalSurface);
#else
        setSurfaceType(QSurface::VulkanSurface);
#endif
    }

    void size_report() {
        QSize s = size();
        if (!isExposed() || s.isEmpty())
            return;
        reported = true;
        report(owner, SIZE, s.width(), s.height(), devicePixelRatio());
    }

protected:
    void exposeEvent(QExposeEvent *) override { size_report(); }
    void resizeEvent(QResizeEvent *) override { size_report(); }

    bool event(QEvent *e) override {
        switch (e->type()) {
        case QEvent::PlatformSurface:
            if (static_cast<QPlatformSurfaceEvent *>(e)->surfaceEventType() ==
                QPlatformSurfaceEvent::SurfaceAboutToBeDestroyed) {
                reported = false;
                report(owner, GONE);
            }
            break;
#if QT_VERSION >= QT_VERSION_CHECK(6, 6, 0)
        case QEvent::DevicePixelRatioChange:
            size_report();
            break;
#endif
        case QEvent::Enter:
            report(owner, ENTER);
            break;
        case QEvent::Leave:
            report(owner, LEAVE);
            break;
        default:
            break;
        }
        return QWindow::event(e);
    }

    void mousePressEvent(QMouseEvent *e) override {
        requestActivate();
        mouse(DOWN, e);
    }
    void mouseMoveEvent(QMouseEvent *e) override { mouse(MOVE, e); }
    void mouseReleaseEvent(QMouseEvent *e) override { mouse(UP, e); }

    void mouse(int kind, QMouseEvent *e) {
        // Touches synthesized into mouse events come through touchEvent already.
        if (e->source() != Qt::MouseEventNotSynthesized)
            return;
        QPointF at = e->position();
        int flags = modifiers(e->modifiers()) << 4;
        if (kind != MOVE)
            flags |= button(e->button());
        report(owner, kind, at.x(), at.y(), 0, 0, flags);
        e->accept();
    }

    void wheelEvent(QWheelEvent *e) override {
        QPointF at = e->position();
        int flags = modifiers(e->modifiers()) << 4;
        QPoint pixels = e->pixelDelta();
        if (!pixels.isNull()) {
            report(owner, WHEEL, at.x(), at.y(), pixels.x(), pixels.y(), flags | (1 << 16));
        } else {
            QPoint angle = e->angleDelta();
            report(owner, WHEEL, at.x(), at.y(), angle.x(), angle.y(), flags);
        }
        e->accept();
    }

    void touchEvent(QTouchEvent *e) override {
        for (const QEventPoint &p : e->points()) {
            int phase = 1;
            switch (p.state()) {
            case QEventPoint::Pressed:
                phase = 0;
                break;
            case QEventPoint::Released:
                phase = 2;
                break;
            case QEventPoint::Stationary:
                continue;
            default:
                phase = 1;
                break;
            }
            if (e->type() == QEvent::TouchCancel)
                phase = 3;
            QPointF at = p.position();
            report(owner, TOUCH, at.x(), at.y(), p.id(), phase);
        }
        e->accept();
    }

    void key(QKeyEvent *e, bool pressed) {
        QString text = e->text();
        int typed = 0;
        if (pressed && text.size() == 1 && text.at(0).isPrint())
            typed = text.at(0).unicode();
        report(owner, KEY, e->key(), pressed ? 1 : 0, e->isAutoRepeat() ? 1 : 0, typed,
               modifiers(e->modifiers()) << 4);
        e->accept();
    }
    void keyPressEvent(QKeyEvent *e) override { key(e, true); }
    void keyReleaseEvent(QKeyEvent *e) override { key(e, false); }

    void focusInEvent(QFocusEvent *) override { report(owner, FOCUS, 1); }
    void focusOutEvent(QFocusEvent *) override { report(owner, FOCUS, 0); }
};

static std::map<void *, DayGpuWindow *> g_windows;

extern "C" {

void day_gpu_qt_set_cb(DayGpuCb cb) { g_cb = cb; }

// A container widget holding a new GPU window that reports to `owner`.
void *day_gpu_qt_new(uint64_t owner) {
    auto *window = new DayGpuWindow();
    window->owner = owner;
    QWidget *container = QWidget::createWindowContainer(window);
    container->setFocusPolicy(Qt::StrongFocus);
    container->setMinimumSize(1, 1);
    g_windows[container] = window;
    return container;
}

// The native window and display, for the renderer:
//   1 X11 (xcb): window = the X window id, display = the xcb_connection_t, screen = its screen
//   2 AppKit:    window = the NSView
//   0 none (another platform plugin, such as Wayland)
int day_gpu_qt_native(void *handle, uint64_t *window, void **display, int *screen) {
    auto it = g_windows.find(handle);
    if (it == g_windows.end())
        return 0;
    DayGpuWindow *w = it->second;
    *window = static_cast<uint64_t>(w->winId());
    *display = nullptr;
    *screen = 0;
#if defined(Q_OS_MACOS)
    return 2;
#elif defined(Q_OS_LINUX)
    if (QGuiApplication::platformName() == QStringLiteral("xcb")) {
        if (auto *x11 = qGuiApp->nativeInterface<QNativeInterface::QX11Application>()) {
            *display = x11->connection();
            *screen = 0;
            return 1;
        }
    }
    return 0;
#else
    return 0;
#endif
}

// Forget a container; returns the owner it reported to, or 0. Day deletes the widget, which
// deletes the window and with it the native surface.
uint64_t day_gpu_qt_release(void *handle) {
    auto it = g_windows.find(handle);
    if (it == g_windows.end())
        return 0;
    uint64_t owner = it->second->owner;
    it->second->owner = 0;
    g_windows.erase(it);
    return owner;
}

} // extern "C"
