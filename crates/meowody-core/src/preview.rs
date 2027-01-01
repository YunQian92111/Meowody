// SPDX-License-Identifier: GPL-3.0-only
//! 共享频谱几何与 PNG 导出辅助（设置页预览已删除）。
//!
//! 纯函数：零 IO、零 Win32、零时间源。原生 `spectrum_view` 与 `effective` 共用这里的
//! 频谱几何（基线 / 槽位 / 间隔 / 生长跨度 / 像素格亮度），避免原生渲染另写一套算式；
//! 另提供最小 PNG 编码供导出帧诊断与 `examples/palette_ab.rs` 共用（不引新依赖）。

use crate::appearance::bar_alpha_with_base;
use crate::config::{SPECTRUM_HEIGHT_MAX_PERCENT, SPECTRUM_HEIGHT_MIN_PERCENT};
use crate::geometry::{PhysicalEdge, Rect};
use crate::units::px_from_epx;

/// 生长轴可用跨度（像素）：`round(全长 × percent / 100)`，percent 夹到 30..=100。
///
/// 与 `meowody-app::spectrum_view` 共用同一算式（生产渲染与诊断导出同源）。
pub fn growth_px(grow_full: i32, height_percent: u8) -> i32 {
    if grow_full <= 0 {
        return 0;
    }
    let pct = height_percent.clamp(SPECTRUM_HEIGHT_MIN_PERCENT, SPECTRUM_HEIGHT_MAX_PERCENT) as i64;
    let grow = ((grow_full as i64) * pct + 50) / 100;
    grow.clamp(0, grow_full as i64) as i32
}

/// 四边物理基线（UT_SPEC §3.1）：Bottom=底、Top=顶、Left=左、Right=右。
pub fn baseline_for(edge: PhysicalEdge, rect: Rect) -> i32 {
    match edge {
        PhysicalEdge::Bottom => rect.y + rect.h,
        PhysicalEdge::Top => rect.y,
        PhysicalEdge::Left => rect.x,
        PhysicalEdge::Right => rect.x + rect.w,
    }
}

/// 把排列轴按 `count` 等分（余数摊到前 `rem` 个槽位），返回 `(起点, 槽宽)` 列表。
///
/// 与 `spectrum_view::Painter::slots` 共用。
pub fn slots_for(total: i32, count: usize, origin: i32) -> Vec<(i32, i32)> {
    let end = origin + total;
    if count == 0 || total <= 0 {
        return Vec::new();
    }
    let count_i = count as i32;
    let step = (total / count_i).max(1);
    let rem = (total - step * count_i).max(0);
    let mut out = Vec::with_capacity(count);
    let mut cursor = origin;
    for b in 0..count_i {
        if cursor >= end {
            break;
        }
        let want = step + if b < rem { 1 } else { 0 };
        let adv = want.min(end - cursor);
        if adv <= 0 {
            break;
        }
        out.push((cursor, adv));
        cursor += adv;
    }
    out
}

/// 槽位之间的缝：`step >= 4` 才留缝（按 DPI 从 1 Epx 换算）。
pub fn slot_gap_for(step: i32, dpi: u32) -> i32 {
    if step >= 4 {
        px_from_epx(1, dpi).max(1).min(step - 1)
    } else {
        0
    }
}

/// 像素柱静息基线刻度 alpha（≤36，与发声亮柱拉开 ≥4 倍亮度差）。
pub const PIXEL_BASELINE_TICK_ALPHA: u8 = 32;

/// 像素柱单格亮度：与 `level` 单调对应；小数格按填充比例渐变 alpha。
pub fn pixel_cell_alpha(level: f32, row: usize, rows: usize, base_alpha: u8) -> u8 {
    if rows == 0 {
        return 0;
    }
    let lv = if level.is_nan() { 0.0 } else { level.clamp(0.0, 1.0) };
    let exact = lv * rows as f32;
    if exact < 0.5 {
        return 0;
    }
    let fill = (exact - row as f32).clamp(0.0, 1.0);
    if fill <= 0.0 {
        return 0;
    }
    let full = bar_alpha_with_base(lv, base_alpha) as f32;
    (full * fill).round().clamp(1.0, 255.0) as u8
}

// ---------------------------------------------------------------------------
// 最小 PNG 编码（导出帧诊断 / 示例用，零外部依赖）
// ---------------------------------------------------------------------------

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        *slot = c;
    }
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = table[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut payload = Vec::with_capacity(4 + data.len());
    payload.extend_from_slice(kind);
    payload.extend_from_slice(data);
    out.extend_from_slice(&payload);
    out.extend_from_slice(&crc32(&payload).to_be_bytes());
}

/// 最小 PNG 编码（RGBA8 直通色、无滤波、单个 IDAT 的 zlib store 块；不引 image crate）。
///
/// 与 `meowody-app` 的导出帧诊断以及 `examples/palette_ab.rs` 共用。
pub fn encode_png_rgba(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    if w == 0 || h == 0 || rgba.len() < (w as usize * h as usize * 4) {
        return Vec::new();
    }
    // zlib：无压缩 store 块。
    let mut raw = Vec::with_capacity((w as usize * 4 + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0u8); // filter: None
        raw.extend_from_slice(&rgba[y * w as usize * 4..(y + 1) * w as usize * 4]);
    }
    let mut z = vec![0x78, 0x01];
    let mut i = 0;
    while i < raw.len() {
        let n = (raw.len() - i).min(65535);
        let last = if i + n >= raw.len() { 1u8 } else { 0 };
        z.push(last);
        z.extend_from_slice(&(n as u16).to_le_bytes());
        z.extend_from_slice(&(!(n as u16)).to_le_bytes());
        z.extend_from_slice(&raw[i..i + n]);
        i += n;
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &raw {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8bit RGBA
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &z);
    png_chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_matches_physical_edges() {
        let r = Rect::from_xywh(10, 20, 96, 48);
        assert_eq!(baseline_for(PhysicalEdge::Bottom, r), 68);
        assert_eq!(baseline_for(PhysicalEdge::Top, r), 20);
        assert_eq!(baseline_for(PhysicalEdge::Left, r), 10);
        assert_eq!(baseline_for(PhysicalEdge::Right, r), 106);
    }

    #[test]
    fn bar_growth_follows_physical_edge_direction() {
        // 横排：Bottom 基线在底边、向屏幕上方生长；Top 基线在顶边、向屏幕下方生长。
        let rect = Rect::from_xywh(0, 0, 96, 48);
        let grow = growth_px(rect.h, 100);
        assert_eq!(grow, 48, "100% 高度应占满生长轴");
        let bottom = baseline_for(PhysicalEdge::Bottom, rect);
        assert_eq!(bottom, 48);
        assert!(bottom - grow < 1, "Bottom 满电平应向上触顶");
        let top = baseline_for(PhysicalEdge::Top, rect);
        assert_eq!(top, 0);
        assert!(top + grow > 47, "Top 满电平应向下触底");

        // 竖排：Left 基线在左边、向屏幕右方生长；Right 基线在右边、向屏幕左方生长。
        let rect_v = Rect::from_xywh(0, 0, 48, 96);
        let grow_v = growth_px(rect_v.w, 100);
        assert_eq!(grow_v, 48, "100% 高度应占满生长轴");
        let left = baseline_for(PhysicalEdge::Left, rect_v);
        assert_eq!(left, 0);
        assert!(left + grow_v > 47, "Left 满电平应向右触底");
        let right = baseline_for(PhysicalEdge::Right, rect_v);
        assert_eq!(right, 48);
        assert!(right - grow_v < 1, "Right 满电平应向左触顶");
    }

    #[test]
    fn encode_png_rgba_produces_valid_png() {
        let rgba = vec![255u8, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 0, 255, 255, 255, 255];
        let png = encode_png_rgba(2, 2, &rgba);
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        assert_eq!(encode_png_rgba(0, 2, &rgba).len(), 0);
        // 尺寸为 0 或像素数据不足时返回空，调用方按空处理。
        assert!(encode_png_rgba(2, 2, &rgba[..4]).is_empty());
        // IHDR 紧随签名：长度 13、类型 IHDR、宽高 2×2、8bit RGBA。
        assert_eq!(&png[8..12], &13u32.to_be_bytes());
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[16..20], &2u32.to_be_bytes());
        assert_eq!(&png[20..24], &2u32.to_be_bytes());
        assert_eq!(&png[24..29], &[8, 6, 0, 0, 0]);
        // 以空 IEND 收尾（CRC 固定为 0xAE426082）。
        assert_eq!(
            &png[png.len() - 12..],
            &[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]
        );
    }
}
