// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

//! Compiles the native shims per feature: the Qt shim (src/lib-qt-shim.cpp) against the Qt that
//! pkg-config finds, and the WinUI shim (src/lib-xaml-shim.cpp) with MSVC and the Windows SDK's
//! C++/WinRT projection, the recipes the media and webview pieces use, and generates the
//! browser bridge (src/browser.rs) on every build.

fn main() {
    day_build::bridge::generate().expect("gpu surface browser bridge");
    println!("cargo:rerun-if-changed=src/lib-xaml-shim.cpp");
    println!("cargo:rerun-if-changed=src/lib-qt-shim.cpp");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_FEATURE_QT").is_ok() {
        build_qt();
    }
    if std::env::var("CARGO_FEATURE_XAML").is_ok() && std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        build_xaml();
    }
}

fn build_xaml() {
    let cppwinrt = day_toolchain::cppwinrt_include_for_build_script().expect(
        "Windows 10/11 SDK cppwinrt headers not found. Install the Windows SDK \
         (Visual Studio 'Desktop development with C++'), or point DAY_CPPWINRT / \
         DAY_WINDOWS_KITS_ROOT at a relocated install.",
    );
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++20")
        .file("src/lib-xaml-shim.cpp")
        .includes(day_toolchain::winappsdk::shim_includes(&cppwinrt))
        .flag("/EHsc")
        .flag("/bigobj")
        .flag_if_supported("/permissive-");
    if day_toolchain::winappsdk::shim_is_winui() {
        build.define("DAY_WINUI", None);
    }
    build.compile("daygpusurfacexamlshim");
}

fn build_qt() {
    // day-toolkit-qt-sys already links Qt's Core, Gui and Widgets; the shim needs only their
    // headers.
    let out = std::process::Command::new("pkg-config")
        .args(["--cflags", "Qt6Widgets"])
        .output()
        .expect("pkg-config, to find Qt6Widgets");
    assert!(
        out.status.success(),
        "pkg-config --cflags Qt6Widgets failed: is Qt 6 installed?\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut build = cc::Build::new();
    build.cpp(true).std("c++17").file("src/lib-qt-shim.cpp");
    for flag in String::from_utf8_lossy(&out.stdout).split_whitespace() {
        build.flag(flag);
    }
    build.flag_if_supported("-Wno-unused-parameter");
    build.compile("daygpusurfaceqtshim");
}
