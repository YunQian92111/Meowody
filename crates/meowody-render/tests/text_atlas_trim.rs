// SPDX-License-Identifier: GPL-3.0-only
//! 字形图集（glyphon `TextAtlas`）的回收回归 —— 真机「歌词串字」的根因测试。
//!
//! # 真机缺陷（用户 2026-12-19 报「随机显示别的歌的几个字」）
//!
//! 进程跑约 30 分钟后，屏幕上会冒出别的歌词的字形（截到过三首前的歌「就可以」，
//! 以及下一行后面接着一堆外来字）。根因是 `TextLayer::prepare` 每帧只往 glyphon 的
//! atlas 里加字形、**从不调用 `atlas.trim()`**：
//!
//! - glyphon 的 `TextAtlas` 把「本帧用到的字形」记在 `glyphs_in_use` 里；
//! - `try_allocate` 淘汰 LRU 字形时，碰到 in_use 就直接放弃并返回 None；
//! - 所以这些字形**永远不可回收** ⇒ 图集只能一路翻倍（256→512→…→
//!   `max_texture_dimension_2d`）⇒ 填满后每次 `prepare` 都以 `AtlasFull` 失败；
//! - `prepare` 失败时 `glyph_vertices` 已清了一半、顶点缓冲却还是旧帧的 ⇒
//!   `render` 拿旧缓冲画旧歌词（「串字」）。
//!
//! 换行过渡逐帧插值字号，每帧都造出一批新字形 key，图集涨得比静态文字快得多 ——
//! 这解释了「跑一阵才犯」「重启就好」。
//!
//! # 这条测试抓什么
//!
//! 用一块 `max_texture_dimension_2d = 256` 的小设备（图集初始就是 256²，长不大）让
//! 「图集满」在单测里立刻发生：
//!
//! 1. 先塞 400 个互不相同的汉字（20px）⇒ 必然 `AtlasFull`（证实这块设备确实会满）；
//! 2. 紧接着准备一帧普通的几个字的歌词 ⇒ 必须成功。
//!
//! 只有 `prepare` 末尾（**失败也**）调了 `atlas.trim()`、把 `glyphs_in_use` 清掉，
//! 第 2 步才可能淘汰第 1 步的字形腾出位置；没 trim 时会继续 `AtlasFull`。

use meowody_core::Rect;
use meowody_render::{Rgba8, TextItem, TextLayer};

fn small_atlas_device() -> (wgpu::Device, wgpu::Queue) {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::DX12,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        force_fallback_adapter: false,
        compatible_surface: None,
        apply_limit_buckets: false,
    }))
    .expect("需要可用的 GPU 适配器（与 GpuContext 同一块卡）");
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("meowody-atlas-trim-test"),
        required_limits: wgpu::Limits {
            max_texture_dimension_2d: 256,
            ..Default::default()
        },
        ..Default::default()
    }))
    .expect("需要可用的 GPU 设备");
    (device, queue)
}

#[test]
fn full_glyph_atlas_can_evict_after_trim_instead_of_staying_atlas_full() {
    const W: u32 = 2048;
    const H: u32 = 240;
    let (device, queue) = small_atlas_device();
    let mut layer = TextLayer::new(&device, &queue, wgpu::TextureFormat::Bgra8Unorm);
    layer.resize(&queue, W, H, W, H);

    // 400 个互不相同的汉字（U+4E00 起），20px：2048 宽会折成 4 行，全在 240 高之内。
    // 20px 汉字一个约 22×22 px 的图集块 → 400 个远超 256×256 的容量。
    let big: String = (0u32..400).filter_map(|i| char::from_u32(0x4E00 + i)).collect();
    let big_item = TextItem::new(
        big,
        20.0,
        20.0,
        Rgba8::rgba(255, 255, 255, 255),
        Rect::from_xywh(0, 0, W as i32, H as i32),
    );
    let first = layer.prepare(&device, &queue, &[&big_item], 0);
    let err = first.expect_err("前提：256×256 的图集装不下 400 个 20px 汉字，必须先 AtlasFull 一次");
    assert!(err.contains("AtlasFull"), "第一帧应当因图集满而失败，实际错误：{err}");

    // 图集满后紧接着来一帧普通歌词（就是截图里那种 3 个字）：必须成功。
    //
    // 没有 trim 的话：上一帧的字形全在 `glyphs_in_use` 里 → `try_allocate` 淘汰不动
    // → 图集尺寸已到 256 上限、`grow` 返回 false → 这里会再次 `AtlasFull`，
    // 真机表现就是「上一帧的旧歌词一直钉在屏幕上」。
    let small = TextItem::new(
        "就可以",
        20.0,
        20.0,
        Rgba8::rgba(255, 255, 255, 255),
        Rect::from_xywh(0, 0, 200, 40),
    );
    let second = layer.prepare(&device, &queue, &[&small], 0);
    assert!(
        second.is_ok(),
        "trim 之后应能淘汰上一帧的字形腾出位置，实际仍失败：{second:?}"
    );
}
