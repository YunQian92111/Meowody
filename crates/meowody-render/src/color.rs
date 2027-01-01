// SPDX-License-Identifier: GPL-3.0-only
//! 8 位每通道的 RGBA 颜色，与 `wgpu` / `glyphon` / `meowody-core` 的接口边界。
//!
//! 之所以不用 `wgpu::Color`（f64 线性空间）在整条链路上传递：布局与主题层给出的都是
//! 「设计稿里的 sRGB 色值」（`#RRGGBB`），用整数结构最不容易在 sRGB/线性空间之间
//! 被反复转换。渲染时转成 0..1 的 f32 直接写进 shader 的 sRGB 数值空间（我们用的是
//! `Bgra8Unorm`，见 crate 文档）。

/// 8 位每通道的 sRGB 颜色（**非**预乘）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgba8 {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba8 {
    /// 不透明颜色。
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// 带透明度的颜色。
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// 只换 alpha，**RGB 不动**（频谱柱随电平变透明度时用；色相必须保持稳定）。
    pub const fn with_alpha(self, a: u8) -> Self {
        Self {
            r: self.r,
            g: self.g,
            b: self.b,
            a,
        }
    }

    /// 朝 `other` 混 `t`（0..=1），逐通道线性插值，**alpha 一起插**。
    ///
    /// 语义与 `meowody_core::appearance::Rgba::mix` 严格一致（同公式、同取整方向），
    /// 否则「core 算出的颜色」与「render 混出的颜色」会在中间态差 1 级。
    ///
    /// 逐字羽化用它：正在唱的那个字 = `lit.mix(rest, 1 − 完成度)`。
    /// alpha 也必须插值，否则半亮的字会比全亮的字更实，看着像闪了一下。
    pub fn mix(self, other: Self, t: f32) -> Self {
        let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
        let lerp = |a: u8, b: u8| -> u8 { (a as f32 + (b as f32 - a as f32) * t).round().clamp(0.0, 255.0) as u8 };
        Self {
            r: lerp(self.r, other.r),
            g: lerp(self.g, other.g),
            b: lerp(self.b, other.b),
            a: lerp(self.a, other.a),
        }
    }

    /// 由 `0xRRGGBB` 字面值构造（设计稿里最常见的形式）。
    pub const fn hex(rgb: u32) -> Self {
        Self {
            r: ((rgb >> 16) & 0xFF) as u8,
            g: ((rgb >> 8) & 0xFF) as u8,
            b: (rgb & 0xFF) as u8,
            a: 255,
        }
    }

    /// 全透明（用于「不画」）。
    pub const TRANSPARENT: Self = Self { r: 0, g: 0, b: 0, a: 0 };

    /// 不透明黑。
    pub const BLACK: Self = Self::rgb(0, 0, 0);

    /// 不透明白。
    pub const WHITE: Self = Self::rgb(255, 255, 255);

    /// 命中测试底盾：几乎全透明的黑（a=1，1/255 ≈ 0.4%，肉眼不可见）。
    ///
    /// # 为什么必须是单点（P1-7 颜色单点化）
    ///
    /// 全透明 host 上 alpha=0 的像素会把 `WM_LBUTTONDOWN` 放给底下的
    /// `Shell_TrayWnd`（真机 `WindowFromPoint` 只命中字形笔画）。铺这层黑底让
    /// DWM/命中测试按「非零」处理，鼠标消息才落到本窗口。颜色取黑是因为预乘
    /// 必须满足 RGB ≤ alpha，否则会被 DWM 加亮。这个语义色过去直接写在
    /// `build_scene` 的 `Rgba8::rgba(0,0,0,1)` 字面量里，现收敛到这里。
    pub const HIT_TEST_SHIELD: Self = Self::rgba(0, 0, 0, 1);

    /// 封面「不染色」tint：不透明白（贴图原样显示）。
    ///
    /// 过去在 `build_scene` 写成 `Rgba8::rgba(255,255,255,255)` 字面量；
    /// 与 [`Self::WHITE`] 同值，绘制路径用它表达「给封面乘一个中性 tint」的语义。
    pub const NEUTRAL_TINT: Self = Self::WHITE;

    /// 换成 shader 用的 0..1 f32 四元组（**非**预乘）。
    pub fn to_f32(self) -> [f32; 4] {
        [
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
            self.a as f32 / 255.0,
        ]
    }

    /// 预乘 alpha，得到 `UpdateLayeredWindow` 期望的 BGRA 字节序 `[b, g, r, a]`。
    ///
    /// 需求 §8.3 方案 (a)：CPU 侧交给 `UpdateLayeredWindow` 的 DIB 必须是**预乘** BGRA，
    /// 且 `BLENDFUNCTION.AlphaFormat = AC_SRC_ALPHA`。
    pub fn to_premultiplied_bgra(self) -> [u8; 4] {
        let a = self.a as u32;
        // 四舍五入： (c * a + 127) / 255
        let pm = |c: u8| (((c as u32) * a + 127) / 255) as u8;
        [pm(self.b), pm(self.g), pm(self.r), self.a]
    }
}

impl Default for Rgba8 {
    fn default() -> Self {
        Self::TRANSPARENT
    }
}

// 与 `meowody_core::appearance::Rgba` 互转（UI 美化的 Policy 层在 core，颜色类型在 render）。
// 两边字段同构、非预乘，转换是纯搬运 —— **不要**在这里做预乘或色彩空间变换。
impl From<Rgba8> for meowody_core::appearance::Rgba {
    fn from(c: Rgba8) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
            a: c.a,
        }
    }
}

impl From<meowody_core::appearance::Rgba> for Rgba8 {
    fn from(c: meowody_core::appearance::Rgba) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
            a: c.a,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let c = Rgba8::hex(0x11_22_33);
        assert_eq!((c.r, c.g, c.b, c.a), (0x11, 0x22, 0x33, 255));
    }

    #[test]
    fn opaque_premultiply_is_identity() {
        let c = Rgba8::rgb(0x10, 0x80, 0xF0);
        assert_eq!(c.to_premultiplied_bgra(), [0xF0, 0x80, 0x10, 0xFF]);
    }

    #[test]
    fn half_alpha_halves_channels() {
        let c = Rgba8::rgba(200, 100, 50, 128);
        let [b, g, r, a] = c.to_premultiplied_bgra();
        assert_eq!(a, 128);
        // (200*128+127)/255 = 100.4 -> 100
        assert_eq!(r, 100);
        // (100*128+127)/255 = 50.2 -> 50
        assert_eq!(g, 50);
        // (50*128+127)/255 = 25.6 -> 25
        assert_eq!(b, 25);
    }

    #[test]
    fn transparent_premultiply_is_zero_rgb() {
        let [b, g, r, a] = Rgba8::rgba(255, 255, 255, 0).to_premultiplied_bgra();
        assert_eq!((b, g, r, a), (0, 0, 0, 0));
    }

    #[test]
    fn to_f32_maps_full_range() {
        assert_eq!(Rgba8::WHITE.to_f32(), [1.0, 1.0, 1.0, 1.0]);
        assert_eq!(Rgba8::BLACK.to_f32(), [0.0, 0.0, 0.0, 1.0]);
    }
}
