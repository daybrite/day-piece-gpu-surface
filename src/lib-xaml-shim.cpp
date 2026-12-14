// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

// The GPU surface piece's C++/WinRT shim: a SwapChainPanel boxed into a Day handle through the
// `day_xaml_box`/`day_xaml_unbox` functions day-toolkit-xaml-sys exports, as the media and webview
// pieces do. The renderer draws through the panel's ISwapChainPanelNative interface
// (day_gpu_xaml_native). Everything the Rust side needs comes back through one C callback, on the
// UI thread where XAML raises its events: the panel's size and composition scale, its removal
// from the tree, pointer, wheel and key input, and focus.

#include <winrt/Windows.Foundation.h>
#include <winrt/Windows.System.h>
#ifdef DAY_WINUI
#define DAY_XAML_NS winrt::Microsoft::UI::Xaml
#include <winrt/Microsoft.UI.Input.h>
#include <winrt/Microsoft.UI.Xaml.h>
#include <winrt/Microsoft.UI.Xaml.Controls.h>
#include <winrt/Microsoft.UI.Xaml.Input.h>
#else
#define DAY_XAML_NS winrt::Windows::UI::Xaml
#include <winrt/Windows.Devices.Input.h>
#include <winrt/Windows.UI.Input.h>
#include <winrt/Windows.UI.Xaml.h>
#include <winrt/Windows.UI.Xaml.Controls.h>
#include <winrt/Windows.UI.Xaml.Input.h>
#endif

#include <windows.h>

#include <cstdint>
#include <map>

namespace WUX = DAY_XAML_NS;
namespace WUXC = DAY_XAML_NS::Controls;
namespace WUXI = DAY_XAML_NS::Input;
namespace WS = winrt::Windows::System;

// The boxing functions, exported by day-toolkit-xaml-sys (already linked into the app).
extern "C" void *day_xaml_box(void *iinspectable_abi);
extern "C" void *day_xaml_unbox(void *handle);

// ISwapChainPanelNative: the same single method in both stacks, under a different IID. Declared
// here so the shim needs no DirectX interop header on the include path.
#ifdef DAY_WINUI
struct __declspec(uuid("63aad0b8-7c24-40ff-85a8-640d944cc325")) DaySwapChainPanelNative
#else
struct __declspec(uuid("f92f19d2-3ade-45a6-a20c-f6f1ea90554b")) DaySwapChainPanelNative
#endif
    : ::IUnknown {
    virtual HRESULT __stdcall SetSwapChain(::IUnknown *swap_chain) = 0;
};

// What the callback reports, matching src/lib-xaml.rs.
enum : int {
    EV_SIZE = 0,   // a = width, b = height (view units), c = composition scale
    EV_GONE = 1,   // the panel left the tree
    EV_DOWN = 2,   // a, b = position, c = pointer id, d = device; flags = button | modifiers << 4
    EV_MOVE = 3,
    EV_UP = 4,
    EV_CANCEL = 5,
    EV_WHEEL = 6,  // a, b = position, c = horizontal, d = vertical (120 a notch)
    EV_KEY = 7,    // a = virtual key, b = pressed, c = repeat, d = the character it types, or 0
    EV_FOCUS = 8,  // a = gained
    EV_ENTER = 9,
    EV_LEAVE = 10,
};

typedef void (*DayGpuCb)(uint64_t owner, int kind, double a, double b, double c, double d,
                         int flags);
static DayGpuCb g_cb = nullptr;

struct DayGpuPanel {
    uint64_t owner = 0;
    winrt::com_ptr<DaySwapChainPanelNative> native;
};
static std::map<void *, DayGpuPanel> g_panels;

static void report(uint64_t owner, int kind, double a = 0, double b = 0, double c = 0,
                   double d = 0, int flags = 0) {
    if (g_cb)
        g_cb(owner, kind, a, b, c, d, flags);
}

// Shift 1, Control 2, Alt 4, Windows 8: the Rust side's bits.
static int modifiers(WS::VirtualKeyModifiers m) {
    int bits = 0;
    if ((m & WS::VirtualKeyModifiers::Shift) == WS::VirtualKeyModifiers::Shift)
        bits |= 1;
    if ((m & WS::VirtualKeyModifiers::Control) == WS::VirtualKeyModifiers::Control)
        bits |= 2;
    if ((m & WS::VirtualKeyModifiers::Menu) == WS::VirtualKeyModifiers::Menu)
        bits |= 4;
    if ((m & WS::VirtualKeyModifiers::Windows) == WS::VirtualKeyModifiers::Windows)
        bits |= 8;
    return bits;
}

static int held_modifiers() {
    int bits = 0;
    if (GetKeyState(VK_SHIFT) < 0)
        bits |= 1;
    if (GetKeyState(VK_CONTROL) < 0)
        bits |= 2;
    if (GetKeyState(VK_MENU) < 0)
        bits |= 4;
    if (GetKeyState(VK_LWIN) < 0 || GetKeyState(VK_RWIN) < 0)
        bits |= 8;
    return bits;
}

// The character a key types with the modifiers held now, or 0. Flag 4 keeps a dead key's
// pending state for the text input that may follow.
static int typed(uint32_t vk) {
    BYTE state[256];
    if (!GetKeyboardState(state))
        return 0;
    wchar_t out[4] = {};
    UINT scan = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC);
    int n = ToUnicode(vk, scan, state, out, 4, 4);
    return n == 1 ? static_cast<int>(out[0]) : 0;
}

// Mouse 0, touch 1, pen 2.
template <typename Args> static int device(Args const &args) {
#ifdef DAY_WINUI
    using PDT = winrt::Microsoft::UI::Input::PointerDeviceType;
#else
    using PDT = winrt::Windows::Devices::Input::PointerDeviceType;
#endif
    switch (args.Pointer().PointerDeviceType()) {
    case PDT::Touch:
        return 1;
    case PDT::Pen:
        return 2;
    default:
        return 0;
    }
}

// Left 0, right 1, middle 2, other 3, from what changed in this event.
template <typename Point> static int button(Point const &pt) {
#ifdef DAY_WINUI
    using Kind = winrt::Microsoft::UI::Input::PointerUpdateKind;
#else
    using Kind = winrt::Windows::UI::Input::PointerUpdateKind;
#endif
    switch (pt.Properties().PointerUpdateKind()) {
    case Kind::RightButtonPressed:
    case Kind::RightButtonReleased:
        return 1;
    case Kind::MiddleButtonPressed:
    case Kind::MiddleButtonReleased:
        return 2;
    case Kind::XButton1Pressed:
    case Kind::XButton1Released:
    case Kind::XButton2Pressed:
    case Kind::XButton2Released:
        return 3;
    default:
        return 0;
    }
}

static void wire(WUXC::SwapChainPanel const &panel, uint64_t owner) {
    WUXC::SwapChainPanel weak = panel;
    auto size = [owner](WUXC::SwapChainPanel const &p) {
        report(owner, EV_SIZE, p.ActualWidth(), p.ActualHeight(), p.CompositionScaleX());
    };
    panel.Loaded([size](auto const &sender, auto const &) {
        size(sender.template as<WUXC::SwapChainPanel>());
    });
    panel.SizeChanged([size](auto const &sender, auto const &) {
        size(sender.template as<WUXC::SwapChainPanel>());
    });
    panel.CompositionScaleChanged([size](WUXC::SwapChainPanel const &sender, auto const &) {
        size(sender);
    });
    panel.Unloaded([owner](auto const &, auto const &) { report(owner, EV_GONE); });

    auto pointer = [owner](int kind, WUX::UIElement const &self,
                           WUXI::PointerRoutedEventArgs const &args) {
        auto pt = args.GetCurrentPoint(self);
        auto at = pt.Position();
        int flags = modifiers(args.KeyModifiers()) << 4;
        if (kind == EV_DOWN || kind == EV_UP)
            flags |= button(pt);
        report(owner, kind, at.X, at.Y, static_cast<double>(pt.PointerId()), device(args), flags);
        args.Handled(true);
    };
    panel.PointerPressed([pointer](auto const &sender, WUXI::PointerRoutedEventArgs const &args) {
        auto self = sender.template as<WUX::UIElement>();
        self.CapturePointer(args.Pointer());
        self.Focus(WUX::FocusState::Pointer);
        pointer(EV_DOWN, self, args);
    });
    panel.PointerMoved([pointer](auto const &sender, WUXI::PointerRoutedEventArgs const &args) {
        pointer(EV_MOVE, sender.template as<WUX::UIElement>(), args);
    });
    panel.PointerReleased([pointer](auto const &sender, WUXI::PointerRoutedEventArgs const &args) {
        auto self = sender.template as<WUX::UIElement>();
        pointer(EV_UP, self, args);
        self.ReleasePointerCapture(args.Pointer());
    });
    panel.PointerCanceled([pointer](auto const &sender, WUXI::PointerRoutedEventArgs const &args) {
        pointer(EV_CANCEL, sender.template as<WUX::UIElement>(), args);
    });
    panel.PointerCaptureLost([pointer](auto const &sender, WUXI::PointerRoutedEventArgs const &args) {
        pointer(EV_CANCEL, sender.template as<WUX::UIElement>(), args);
    });
    panel.PointerEntered([owner](auto const &, WUXI::PointerRoutedEventArgs const &args) {
        if (device(args) != 1)
            report(owner, EV_ENTER);
    });
    panel.PointerExited([owner](auto const &, WUXI::PointerRoutedEventArgs const &args) {
        if (device(args) != 1)
            report(owner, EV_LEAVE);
    });
    panel.PointerWheelChanged([owner](auto const &sender, WUXI::PointerRoutedEventArgs const &args) {
        auto pt = args.GetCurrentPoint(sender.template as<WUX::UIElement>());
        auto at = pt.Position();
        double delta = pt.Properties().MouseWheelDelta();
        bool horizontal = pt.Properties().IsHorizontalMouseWheel();
        report(owner, EV_WHEEL, at.X, at.Y, horizontal ? delta : 0.0, horizontal ? 0.0 : delta,
               modifiers(args.KeyModifiers()) << 4);
        args.Handled(true);
    });

    panel.IsTabStop(true);
    panel.KeyDown([owner](auto const &, WUXI::KeyRoutedEventArgs const &args) {
        auto vk = static_cast<uint32_t>(args.Key());
        bool repeat = args.KeyStatus().WasKeyDown;
        report(owner, EV_KEY, vk, 1, repeat ? 1 : 0, typed(vk), held_modifiers() << 4);
        args.Handled(true);
    });
    panel.KeyUp([owner](auto const &, WUXI::KeyRoutedEventArgs const &args) {
        report(owner, EV_KEY, static_cast<uint32_t>(args.Key()), 0, 0, 0, held_modifiers() << 4);
        args.Handled(true);
    });
    panel.GotFocus([owner](auto const &, auto const &) { report(owner, EV_FOCUS, 1); });
    panel.LostFocus([owner](auto const &, auto const &) { report(owner, EV_FOCUS, 0); });
}

extern "C" {

void day_gpu_xaml_set_cb(DayGpuCb cb) { g_cb = cb; }

// A new panel reporting to `owner`, boxed as a Day handle, or null.
void *day_gpu_xaml_new(uint64_t owner) {
    try {
        WUXC::SwapChainPanel panel;
        wire(panel, owner);
        DayGpuPanel info;
        info.owner = owner;
        info.native = panel.as<DaySwapChainPanelNative>();
        void *handle = day_xaml_box(winrt::get_abi(panel));
        if (handle)
            g_panels[handle] = info;
        return handle;
    } catch (...) {
        return nullptr;
    }
}

// The panel's ISwapChainPanelNative, borrowed: it lives until day_gpu_xaml_release.
void *day_gpu_xaml_native(void *handle) {
    auto it = g_panels.find(handle);
    return it == g_panels.end() ? nullptr : it->second.native.get();
}

// Forget a panel; returns the owner it reported to, or 0.
uint64_t day_gpu_xaml_release(void *handle) {
    auto it = g_panels.find(handle);
    if (it == g_panels.end())
        return 0;
    uint64_t owner = it->second.owner;
    g_panels.erase(it);
    return owner;
}

} // extern "C"
