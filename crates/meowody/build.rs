// SPDX-License-Identifier: GPL-3.0-only
//! 构建期资源：把图标与版本信息嵌进 exe。
//!
//! # 为什么不写 manifest
//!
//! M8 的 DPI 感知是**运行时**调的（`meowody_win::enable_per_monitor_v2()`），
//! 这样失败时能降级并记日志、单测也能直接断言返回值。如果在 manifest 里
//! 再声明一次 `dpiAwareness`，Windows 会按 manifest 直接设定，运行时那次调用
//! 就变成「改不了」的空操作，**失败降级的设计随之失效**。
//!
//! 所以这里**故意不写应用清单**，只嵌图标与版本信息；DPI 感知完全由运行时
//! `meowody_win::enable_per_monitor_v2()` 负责（P2-23：文档与代码对齐）。

fn main() {
    println!("cargo:rerun-if-changed=../../assets/meowody.ico");
    println!("cargo:rerun-if-changed=build.rs");

    let mut res = winresource::WindowsResource::new();

    res.set_icon("../../assets/meowody.ico");
    res.set("ProductName", "Meowody");
    res.set("FileDescription", "Meowody 任务栏媒体条");
    res.set(
        "LegalCopyright",
        "GPL-3.0-only · Copyright (C) 2026-2027 YunQian · https://github.com/YunQian92111/Meowody",
    );
    // **故意不写 manifest**（M9 实测：写错了会让 exe 根本起不来）。
    //
    // 第一版在这里嵌了一段 `assemblyIdentity processorArchitecture="*"` 的清单，
    // 结果安装出来的 exe 一启动就报
    //   应用程序无法启动，因为应用程序的并行配置不正确 (os error 14001)
    // 而同一份代码直接在 target/release 下跑却没事 —— 因为 winresource 生成的
    // 清单在 exe 被复制后仍然生效，问题只是被「从构建目录运行」这个巧合掩盖了。
    //
    // 三个具体的坑：
    // ① `processorArchitecture="*"` 在**应用程序**清单里是不合法的；通配符只用于
    //    依赖项列表。写 `amd64` 才行，写 `*` 会让 SxS 解析失败。
    // ② 同时调 `set("ApplicationManifest", "")` 与 `set_manifest(...)` 会与
    //    winresource 自己的生成逻辑打架。
    // ③ 我们**本来就不需要应用程序清单**：DPI 感知是运行时调的，
    //    `asInvoker` 是默认行为，exe 名字不含 setup/install/update 不会触发
    //    安装程序检测启发式。写多余的东西只会多一个失败点。

    if let Err(e) = res.compile() {
        println!("cargo:warning=winresource 编译失败，本次不嵌入图标：{e}");
    }
}
