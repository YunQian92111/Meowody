// SPDX-License-Identifier: GPL-3.0-only
//! 竖排混排（v0.4 §3.6.2）与正字法（§3.6.3）的**纯逻辑**。
//!
//! 这个模块只做三件事，全部可单测、不碰 GPU、不碰字体：
//!
//! 1. **切段**：[`split_segments`] 把一行歌词切成「直立段」与「旋转段」。
//!    CSS 的 `writing-mode: vertical-rl; text-orientation: mixed` 就是这个意思 ——
//!    CJK 一字一格直立，拉丁字母/数字/半角标点整段顺时针躺下、**单词不拆**。
//! 2. **正字法**：[`vert_form`] 把全角标点换成 Unicode 的竖排表示形式
//!    （`。` → `︒`）。这只在竖排下做，横排必须保持原码点。
//! 3. **格内纵移**：[`PUNCT_DY_RATIO`]，见该常量的注释。
//!
//! # 为什么单独成一个模块而不是塞进 `text.rs`
//!
//! `text.rs` 管的是「怎么把一个字符串排进一个矩形」，它不该知道
//! 「哪个字符该直立」。切段规则属于**排版策略**，调用方（应用层）要拿它
//! 决定产出几个 `TextItem`。放在 `text.rs` 里会让那个文件同时承担
//! 「通用排版」和「歌词竖排规则」两件事，而后者会随用户偏好变。

use meowody_core::Rect;

use crate::color::Rgba8;
use crate::lyric_view::{self, LyricColorInput, LyricColors};

pub use crate::lyric_view::{CompactLevel, CompactRowMetrics};

/// 一个混排段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    /// 直立段：占一格，字形正立。
    ///
    /// 一段直立里若要放多个字，它们在主轴上必须逐格排开、**每格有独立的
    /// 纵向修正**（标点要下移，见 [`PUNCT_DY_RATIO`]）。一次性打包会让调用方
    /// 拿不到「第几个字在第几格」的对应关系，所以干脆一个字一个 `Upright`。
    Upright(char),
    /// 旋转段：整段按横排排好后顺时针躺下，单词不拆。
    Rotated(String),
}

/// 能否直立（UAX #50 的简化版）。
///
/// # 判错的后果
///
/// 只是某个罕见符号躺下或立起，不会崩、不会错位。所以这里刻意**不追求
/// 完整的 Unicode 清单**，而是覆盖中文歌词实际会出现的字符集：
///
/// - CJK 统一表意（含扩展 A / 兼容区 / 扩展 B 的多字节平面）
/// - 假名（含 々 与长音符 `ー`）
/// - 谚文（韩文歌词：用户给的 AF 截图里韩文就是直立的）
/// - CJK 标点、全角形式、竖排表示形式
///
/// ASCII 与拉丁扩展**一律归旋转段** —— 这是「一个字母一个字母太蠢了」
/// 用户要求的落点。
pub fn is_upright(c: char) -> bool {
    matches!(c,
        // CJK 统一表意（与 meowody-lyrics 的 `is_cjk` 同口径）
        '\u{3400}'..='\u{4DBF}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{20000}'..='\u{2A6DF}'
        // 假名（含 々 与长音符）
        | '\u{3040}'..='\u{309F}'
        | '\u{30A0}'..='\u{30FF}'
        | '\u{31F0}'..='\u{31FF}'
        | '\u{3005}'
        // 谚文
        | '\u{AC00}'..='\u{D7AF}'
        | '\u{1100}'..='\u{11FF}'
        // CJK 标点、全角形式、竖排表示形式
        | '\u{3000}'..='\u{303F}'
        | '\u{FF01}'..='\u{FF60}'
        | '\u{FE10}'..='\u{FE4F}'
    )
}

/// 切段：直立字符各自成段，连续的非直立字符合并成一个旋转段。
///
/// # 合并判据是「相邻两个字符都归旋转」
///
/// 半角空格本身是 ASCII，所以 `"mixed English"` 中间的空格不会把单词切断 ——
/// 与 CSS `text-orientation: mixed` 的行为一致。空格落在段首/段尾时会跟着
/// 段一起躺下，视觉上就是「词间空白」，不会多出一格。
pub fn split_segments(text: &str) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::new();
    let mut run = String::new();
    for c in text.chars() {
        // 换行符在竖排里没有意义（一格一个字，没有「行」的概念）。
        if c == '\n' || c == '\r' {
            continue;
        }
        if is_upright(c) {
            if !run.is_empty() {
                out.push(Segment::Rotated(std::mem::take(&mut run)));
            }
            out.push(Segment::Upright(c));
        } else {
            run.push(c);
        }
    }
    if !run.is_empty() {
        out.push(Segment::Rotated(run));
    }
    out
}

/// 竖排表示形式映射表（31 条）。
///
/// # 这张表不能凭字形猜，判据是 Unicode 名字
///
/// 目标码点的名字必须等于 `PRESENTATION FORM FOR VERTICAL ` + 源字符名去掉
/// `FULLWIDTH ` 前缀。我曾凭「看起来像」写过 36 条，逐条查名字后发现两处是错的，
/// 而这两种错在截图里都只是「某个符号看着怪」，根本归因不到映射表：
///
/// - `‘’`（`U+2018/2019`）映到 `U+FE17/18` —— 那两个名字是
///   `...VERTICAL LEFT/RIGHT WHITE LENTICULAR BRACKET`，字形是 `︗︘`，
///   真正对应的是 `〖〗`（`U+3016/3017`）。映过去歌词里的引号会变成两个括号。
/// - `〖〗` 映到 `U+FE3B/FE3C` —— 那两个名字带 **BLACK**，
///   是给 `【】`（`U+3010/3011`）用的。
///
/// 所以**名字对不上的一个都不进表**，宁可让那个字符归旋转段。
/// `〖`（`U+3016`）与 `〗`（`U+3017`）按 Unicode 名字分别对应
/// `U+FE17` / `U+FE18`——`〖` 原先漏了配对的 `〗`，导致竖排歌词里
/// `〖` 替换成 `︗` 而 `〗` 保持横排（P2）。
/// 刻意不进表的：`‘’`（UAX #50 规定旋转）、`〘〙`（字体无竖排形）、
/// `．`（`U+FF0E`，中文歌词不用全角句点）、`―`（`U+2015`，与 `—` 同形只留一条）。
pub const VERT_FORMS: &[(char, char)] = &[
    ('\u{2013}', '\u{FE32}'), // – -> ︲ EN DASH
    ('\u{2014}', '\u{FE31}'), // — -> ︱ EM DASH
    ('\u{2025}', '\u{FE30}'), // ‥ -> ︰ TWO DOT LEADER
    ('\u{2026}', '\u{FE19}'), // … -> ︙ VERTICAL HORIZONTAL ELLIPSIS
    ('\u{3001}', '\u{FE11}'), // 、 -> ︑ IDEOGRAPHIC COMMA
    ('\u{3002}', '\u{FE12}'), // 。 -> ︒ IDEOGRAPHIC FULL STOP
    ('\u{3008}', '\u{FE3F}'), // 〈 -> ︿ LEFT ANGLE BRACKET
    ('\u{3009}', '\u{FE40}'), // 〉 -> ﹀ RIGHT ANGLE BRACKET
    ('\u{300A}', '\u{FE3D}'), // 《 -> ︽ LEFT DOUBLE ANGLE BRACKET
    ('\u{300B}', '\u{FE3E}'), // 》 -> ︾ RIGHT DOUBLE ANGLE BRACKET
    ('\u{300C}', '\u{FE41}'), // 「 -> ﹁ LEFT CORNER BRACKET
    ('\u{300D}', '\u{FE42}'), // 」 -> ﹂ RIGHT CORNER BRACKET
    ('\u{300E}', '\u{FE43}'), // 『 -> ﹃ LEFT WHITE CORNER BRACKET
    ('\u{300F}', '\u{FE44}'), // 』 -> ﹄ RIGHT WHITE CORNER BRACKET
    ('\u{3010}', '\u{FE3B}'), // 【 -> ︻ LEFT BLACK LENTICULAR BRACKET
    ('\u{3011}', '\u{FE3C}'), // 】 -> ︼ RIGHT BLACK LENTICULAR BRACKET
    ('\u{3014}', '\u{FE39}'), // 〔 -> ︹ LEFT TORTOISE SHELL BRACKET
    ('\u{3015}', '\u{FE3A}'), // 〕 -> ︺ RIGHT TORTOISE SHELL BRACKET
    ('\u{3016}', '\u{FE17}'), // 〖 -> ︗ LEFT WHITE LENTICULAR BRACKET
    ('\u{3017}', '\u{FE18}'), // 〗 -> ︘ RIGHT WHITE LENTICULAR BRACKET
    ('\u{FF01}', '\u{FE15}'), // ！ -> ︕ EXCLAMATION MARK
    ('\u{FF08}', '\u{FE35}'), // （ -> ︵ LEFT PARENTHESIS
    ('\u{FF09}', '\u{FE36}'), // ） -> ︶ RIGHT PARENTHESIS
    ('\u{FF0C}', '\u{FE10}'), // ， -> ︐ COMMA
    ('\u{FF1A}', '\u{FE13}'), // ： -> ︓ COLON
    ('\u{FF1B}', '\u{FE14}'), // ； -> ︔ SEMICOLON
    ('\u{FF1F}', '\u{FE16}'), // ？ -> ︖ QUESTION MARK
    ('\u{FF3B}', '\u{FE47}'), // ［ -> ﹇ LEFT SQUARE BRACKET
    ('\u{FF3D}', '\u{FE48}'), // ］ -> ﹈ RIGHT SQUARE BRACKET
    ('\u{FF5B}', '\u{FE37}'), // ｛ -> ︷ LEFT CURLY BRACKET
    ('\u{FF5D}', '\u{FE38}'), // ｝ -> ︸ RIGHT CURLY BRACKET
];

/// 竖排时把全角标点换成竖排表示形式；不在表里的一律原样返回。
///
/// **只在竖排下调用**。横排换过去会把句号搬到字框右上角
/// （实测横排 `U+3002` 墨迹在格内 `y 14..17`，换成 `U+FE12` 后跑到 `y 0..2`）。
pub fn vert_form(c: char) -> char {
    VERT_FORMS
        .iter()
        .find(|(src, _)| *src == c)
        .map(|(_, dst)| *dst)
        .unwrap_or(c)
}

/// 这个字符是否需要格内纵移（只有映射表里的标点需要）。
pub fn needs_dy(c: char) -> bool {
    VERT_FORMS.iter().any(|(src, _)| *src == c)
}

/// 竖排标点在格子里的纵向修正量，单位 = `font_px` 的倍数。
///
/// # 为什么要修（实测）
///
/// `︒`（`U+FE12`）的墨迹在字体坐标 `y 1566..2076`，即 em 方框的 **76%–101%**，
/// 本来就在右上角 —— 这正是正字法要的。但 cosmic-text 用 hhea 的 ascent
/// 居中行盒，而 `FONT_FAMILY` 实际指向的 **Microsoft YaHei UI**（`msyh.ttc`
/// 第 1 个 face）是 `asc=2080 / desc=-521`（upem 2048），`font_px = 18` 时
/// 行盒相对格子上沿被抬高 `(18 − 18×(2080+521)/2048) / 2 = −2.43`，
/// 基线落在 15.85。结果 `U+FE12` 的墨迹落在格内 `y 0..2`（实测，18 号字），
/// 而正字法要的位置是「本格上缘内侧」，即中心在 `0.25 × font_px`。
///
/// # 数值是扫出来的，不是照抄文档
///
/// 旧规格（§3.6.3）给的 `0.2410` 是按 `msyh.ttc` **第 0 个 face**
/// （「微软雅黑」，`asc=2167`）算的（基线 16.17），而代码用的是**第 1 个 face**
/// （`asc=2080`，基线 15.85）—— 两者差 0.32 px，再加上墨迹只有 2–3 个像素行，
/// 所以那个数在这里**不能用**。本机实测（各字符独占一格、逐格扫 dy）：
///
/// | font_px | dy=0 时墨迹 | 目标中心 | 需要的 dy | 比值 |
/// |---|---|---|---|---|
/// | 18 | `0..2`（中心 1.0） | 4.5 | 3.5 | **0.194** |
/// | 16 | `0..1`（中心 0.5） | 4.0 | 3.5 | **0.219** |
///
/// 两档不相等 —— 文档假设「纯度量比、随字号线性」，但墨迹只有 2–3 个像素行时
/// **取整误差占主导**，线性关系被淹没。折中取 **0.20**：18 号字落 3.6→4 px、
/// 16 号字落 3.2→3 px，两者与目标各差 0.5 px —— 亚像素级，肉眼不可辨。
/// `crates/meowody-render/tests/vertical_mixed.rs` 的 `punct_dy_*` 两条把它钉在
/// ±1 px 上，改字体必须重跑。
pub const PUNCT_DY_RATIO: f32 = 0.20;

/// 标点在本格内的纵向修正量（像素，向下为正）。
pub fn punct_dy(font_px: f32) -> i32 {
    (font_px * PUNCT_DY_RATIO).round() as i32
}

/// 测量一段横排文字在给定字号下的像素宽度（用于竖排旋转段占多少主轴长度）。
///
/// # 为什么这里有自己的一套 `FontSystem`
///
/// 调用方（`meowody-app` 的 `build_lyrics`）拿不到渲染层的 `TextLayer` ——
/// 那个结构活在 `GpuContext` 里，被 `build_scene(&mut self)` 的可变借用占着。
/// 为了量一段文字的宽度就把 GPU 传进排版决策，是把两层的职责搅在一起。
///
/// 代价是**多一份字体系统**（本机 387 ms，见 `fonts.rs`）。所以这里用
/// `thread_local` + 懒初始化：整个进程只建一次，且只在**真的出现旋转段**时
/// 才建（纯中文歌词一行都不会触发）。
///
/// # 精度
///
/// 与 `text.rs` 的 `layout_one` 用同一族字体（同一个 `FONT_FAMILY`），
/// 同一 `Metrics`，所以宽度与真实排版一致到亚像素。**不去追求完全相同**：
/// 差 1–2 px 只会让旋转段末尾多/少一点空白，不影响可读性。
pub fn measure_run_px(text: &str, font_px: f32) -> f32 {
    use std::cell::RefCell;
    thread_local! {
        static FS: RefCell<Option<cosmic_text::FontSystem>> = const { RefCell::new(None) };
        // 测量结果缓存：键 = (文本, 字号)。
        //
        // # 为什么必须缓存（性能护栏）
        //
        // 调用方（`session::vertical_content_len` 与 `push_vertical_mixed`）
        // 现在**每帧**都要量当前行的英文段。一次 `measure_run_px` 实测 ~78 µs，
        // 20 Hz × 每帧几段 ≈ 每秒 3 ms 纯重复劳动 —— 而歌词文本**每几秒才换一行**。
        // 这里做一次有界缓存，把「每帧测量」降成「每行测量」。
        //
        // 有界（16 项）+ 满了整体清空：歌词文本的基数是「一首歌几十行」，
        // 16 项足够覆盖「当前行 + 下一行 + 刚换过的几行」，清空代价可忽略。
        // 不用 LRU 计数器是因为这里没有「淘汰谁更亏」的信息 —— 换行后旧文本
        // 再被命中的概率极低。
        static CACHE: RefCell<Vec<(String, f32, f32)>> = const { RefCell::new(Vec::new()) };
    }
    if text.is_empty() || font_px <= 0.0 {
        return 0.0;
    }
    if let Some(hit) = CACHE.with(|c| {
        c.borrow()
            .iter()
            .find(|(t, f, _)| t == text && *f == font_px)
            .map(|(_, _, w)| *w)
    }) {
        return hit;
    }
    let w = FS.with(|cell| {
        let mut slot = cell.borrow_mut();
        let fs = slot.get_or_insert_with(cosmic_text::FontSystem::new);
        let metrics = cosmic_text::Metrics::new(font_px, font_px);
        let mut buffer = cosmic_text::Buffer::new(fs, metrics);
        // 宽给一个很大的值、`Wrap::None`：要的是「整段排一行的真实宽度」。
        buffer.set_size(Some(f32::MAX / 4.0), None);
        buffer.set_wrap(cosmic_text::Wrap::None);
        let attrs = cosmic_text::Attrs::new().family(cosmic_text::Family::Name(crate::text::FONT_FAMILY));
        buffer.set_text(text, &attrs, cosmic_text::Shaping::Advanced, None);
        buffer.shape_until_scroll(fs, false);
        let mut w: f32 = 0.0;
        for run in buffer.layout_runs() {
            w = w.max(run.line_w);
        }
        if w.is_finite() && w > 0.0 { w } else { 0.0 }
    });
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= 16 {
            c.clear();
        }
        c.push((text.to_string(), font_px, w));
    });
    w
}

/// 把一个「沿主轴、宽一格」的区间与槽位求交，返回这一格**落在槽内的可见区**。
///
/// # 为什么必须求交
///
/// 滚动时（`marquee_offset`）第一格可能已经滑出槽位上方。`glyphon` 的裁剪
/// 边界就是 `TextArea` 的四条边，而它们全部由 `TextItem::rect` 推出 ——
/// **不给交集就等于让字画到槽位外面**，实测会盖到频谱上。
///
/// # 交集的两种用法（v1.5 起分开）
///
/// - **直立格**：交集只是「可见裁剪窗」（`TextItem::clip_rect`）。排版原点由
///   调用方按游标单独给出（`TextItem::rect`，可以比 `slot.y` 更靠上），
///   字形先从真正的位置画出来，再由 glyphon 的 `TextBounds` 裁掉槽外像素。
///   旧实现把交集直接当排版矩形 ⇒ 顶格被钉在槽顶不动、后面的格往上叠（真机缺陷）。
/// - **旋转段 / 省略号**：仍直接把交集当排版矩形（见下面「提前露尾」）。
///
/// # 已知的取舍：旋转段滚动时会「提前露尾」
///
/// 旋转段整段是**一个** `TextItem`，而 glyphon 总是从 `rect` 的左上角开始画
/// 那段的第一个字。所以把 `rect.y` 夹到槽位顶，等于让整段**下移**
/// 「已经滑出的那截」—— 直立格自 v1.5 起已不再这样（见上），只有旋转段
/// 仍沿用交集当起点。
///
/// 观感上的差别只出现在「一段英文正在滑出槽位」的那一两帧，且此时它已
/// 基本不可见（滑出量超过一格）。要彻底消掉得按字宽逐字裁前缀，代价是
/// 每帧多几次排版 —— v0.4 不做（留待后续）。
pub fn clip_to_slot(slot: Rect, main_start: f32, len: f32) -> Option<Rect> {
    if len <= 0.0 {
        return None;
    }
    // 真实区间与槽位沿主轴求交。
    let top = main_start.max(slot.y as f32);
    let bottom = (main_start + len).min(slot.bottom() as f32);
    if bottom <= top {
        // 完全滑出槽位（上方或下方）—— 这一格本帧不该画。
        return None;
    }
    Some(Rect::from_xywh(
        slot.x,
        top.round() as i32,
        slot.w,
        (bottom - top).round().max(1.0) as i32,
    ))
}

/// 歌词槽**主轴尾端**的 alpha 渐隐：给出一格所在位置的 alpha 乘数（0..=1）。
///
/// # 语义（先读 `meowody_core::LYRIC_EDGE_FADE_EPX` 的文档）
///
/// 只作用在尾端。`main_pos` 是这一格在主轴上的起点，`slot_end` 是槽尾坐标
/// （竖排 = `slot.bottom()`，横排 = `slot.right()`），`band` 是渐隐带宽度（Px）。
///
/// - 起点早于 `slot_end − band`（完全在带外）⇒ 恒 **1.0**，一个字节都不改；
/// - 起点正好在 `slot_end − band` ⇒ **1.0**（带子的起点是「开始淡」）；
/// - 起点到 `slot_end` ⇒ **0.0**（完全溶出）；
/// - 中间线性。
///
/// # 为什么按「格起点」而不是「格中心」或「格底端」
///
/// 格内 alpha 是**整格统一**的（字形 alpha 走 `TextArea.default_color`，
/// 不能逐像素改），所以每一格只能取一个值。取格起点有三个好处：
///
/// 1. **单调**：越靠后的格越淡，不会出现「后一格比前一格还实」；
/// 2. **可复现**：不依赖 `h/2` 的取整，纯整数坐标就能算；
/// 3. **带子起点不留残影**：起点 = `slot_end − band` 的格恰为 1.0，
///    不会出现「第一格就淡了半截」这种被读成渲染故障的观感。
///
/// # 边界
///
/// - `band <= 0` ⇒ 恒 1.0（关闭渐隐，也是本函数能被安全当作「未启用」的方式）；
/// - `main_pos` 超出带子之后也夹回 0，不会出负数。
pub fn edge_fade_alpha(main_pos: f32, slot_end: f32, band: f32) -> f32 {
    // NaN 也走这条：`!(band > 0.0)` 对 NaN 为真，但 clippy 会提示改成
    // `band <= 0.0`，而那样 NaN 会漏过去、后面算出 NaN alpha。显式写 finite。
    if !band.is_finite() || band <= 0.0 || !main_pos.is_finite() || !slot_end.is_finite() {
        return 1.0;
    }
    let start = slot_end - band;
    if main_pos <= start {
        return 1.0;
    }
    if main_pos >= slot_end {
        return 0.0;
    }
    // 线性：起点 1.0 → 槽尾 0.0。
    1.0 - (main_pos - start) / band
}

/// 竖排混排的旋转段整段一个 `TextItem`，宽度可能超过带子，
/// 所以它的 alpha 乘数按**段起点**算一次（与直立格同口径）。
pub fn edge_fade_alpha_for_rect(rect: Rect, slot: Rect, band: f32) -> f32 {
    edge_fade_alpha(rect.y as f32, slot.bottom() as f32, band)
}

// ---- L5：竖排路径的自动对比度 / 矮槽压缩辅助 ----

/// 自动对比度解析在**竖排路径**的应用点：与横排共用
/// [`lyric_view::resolve_lyric_colors`]（WCAG AA 高亮色对槽背景 ≥ 4.5:1；
/// 高对比模式三色都取 `foreground`）。返回的高亮 / 底色供
/// [`vertical_colors_with_fade`] 乘上渐隐 alpha 后写进 `TextItem::lit_color` / `color`。
pub fn resolve_vertical_colors(input: &LyricColorInput, auto_color: bool, high_contrast: bool) -> LyricColors {
    lyric_view::resolve_lyric_colors(input, auto_color, None, None, high_contrast)
}

/// 竖排一格（或旋转段）的实际绘制色：把 [`LyricColors`] 的 `base` / `highlight`
/// 各自乘上渐隐系数 `fade_alpha`（通常来自 [`edge_fade_alpha`]），返回
/// `(未唱色, 已唱色)`，直接交给 `TextItem::new(..., rest, ...)` + `with_karaoke(_, lit)`。
/// 非有限 `fade_alpha` 按 1.0（不误伤整行）。
pub fn vertical_colors_with_fade(colors: LyricColors, fade_alpha: f32) -> (Rgba8, Rgba8) {
    let f = if fade_alpha.is_finite() {
        fade_alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let scale = |c: Rgba8| -> Rgba8 {
        let a = (f32::from(c.a) * f).round().clamp(0.0, 255.0) as u8;
        c.with_alpha(a)
    };
    (scale(colors.base), scale(colors.highlight))
}

/// 竖排双行（主行 + 次行）在矮槽里的三级压缩度量：直接复用
/// [`lyric_view::compute_compact_row_metrics`]（`shaped_*_h` 传 0，取自然行高
/// `ceil(size × 1.24)` 与 `1.10em` 下限）。调用方按返回的
/// `primary_lh` / `secondary_lh` / `row1_y` / `row2_y` / `fits_two_rows` 决定
/// 竖排格高与是否只画主行。
pub fn compact_vertical_row_layout(slot: Rect, primary_size: f32, secondary_size: f32, gap: f32) -> CompactRowMetrics {
    lyric_view::compute_compact_row_metrics(slot, primary_size, secondary_size, gap, 0.0, 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 渐隐带**之外**的格一个字节都不许改（恒 1.0）。
    ///
    /// 这是「没填满 ≠ 要变淡」的守卫：常态帧内容只占到槽的 57%，
    /// 底端大面积无墨迹，那些位置必须完全不受影响。
    #[test]
    fn edge_fade_leaves_cells_before_the_band_untouched() {
        // 槽尾 480、带 24 ⇒ 带起点 456。
        for pos in [148.0, 200.0, 300.0, 400.0, 455.9] {
            assert_eq!(
                edge_fade_alpha(pos, 480.0, 24.0),
                1.0,
                "{pos} 在带外，必须恒 1.0（不许让常态帧变淡）"
            );
        }
    }

    /// 带子起点恰为 1.0、槽尾恰为 0.0，中间单调下降。
    #[test]
    fn edge_fade_is_monotonic_from_band_start_to_slot_end() {
        let (end, band) = (480.0, 24.0);
        assert_eq!(edge_fade_alpha(end - band, end, band), 1.0, "带起点必须正好 1.0");
        assert_eq!(edge_fade_alpha(end, end, band), 0.0, "槽尾必须正好 0.0");

        let mut prev = 1.0;
        for i in 0..=24 {
            let pos = (end - band) + i as f32;
            let a = edge_fade_alpha(pos, end, band);
            assert!(a <= prev + 1e-6, "必须单调不增：pos={pos} 处 {a} > 前一个 {prev}");
            prev = a;
        }
        // 中点应约 0.5（线性）
        let mid = edge_fade_alpha(end - band / 2.0, end, band);
        assert!((mid - 0.5).abs() < 0.02, "中线应约 0.5，实际 {mid}");
    }

    /// 带子上限之外（超过槽尾）夹到 0，不许出负数。
    #[test]
    fn edge_fade_never_goes_negative() {
        for pos in [480.0, 500.0, 1000.0] {
            assert_eq!(edge_fade_alpha(pos, 480.0, 24.0), 0.0, "{pos} 必须夹成 0.0");
        }
    }

    /// `band <= 0` 表示关闭：恒 1.0。
    #[test]
    fn edge_fade_is_disabled_when_band_is_zero_or_negative() {
        for band in [0.0, -1.0] {
            assert_eq!(edge_fade_alpha(479.0, 480.0, band), 1.0, "band={band} 必须表示「关闭」");
        }
    }

    /// NaN / 非有限输入不许产生 NaN alpha（NaN 会让整格消失或乱码）。
    #[test]
    fn edge_fade_rejects_non_finite_inputs() {
        assert_eq!(edge_fade_alpha(f32::NAN, 480.0, 24.0), 1.0);
        assert_eq!(edge_fade_alpha(470.0, f32::NAN, 24.0), 1.0);
        assert_eq!(edge_fade_alpha(470.0, 480.0, f32::NAN), 1.0);
        assert_eq!(edge_fade_alpha(470.0, 480.0, f32::INFINITY), 1.0);
    }

    /// 竖排：`Rect` 版本按矩形起点 `y` 算，且用 `slot.bottom()` 当槽尾。
    #[test]
    fn edge_fade_rect_uses_rect_top_and_slot_bottom() {
        // 槽 y148..480，带 24 ⇒ 带起点 456。
        let slot = meowody_core::Rect::from_xywh(5, 148, 18, 332);
        assert_eq!(
            edge_fade_alpha_for_rect(Rect::from_xywh(5, 148, 18, 18), slot, 24.0),
            1.0
        );
        assert_eq!(
            edge_fade_alpha_for_rect(Rect::from_xywh(5, 456, 18, 18), slot, 24.0),
            1.0
        );
        assert_eq!(
            edge_fade_alpha_for_rect(Rect::from_xywh(5, 480, 18, 18), slot, 24.0),
            0.0
        );
    }

    /// 缓存键必须含字号：同一文本在不同字号下宽度不同。
    ///
    /// 若只按文本缓存，18 号量过的结果会被 16 号命中，下一行（16 号）
    /// 会按当前行（18 号）的宽度算截断 —— 表现为「下一行少截一个字」。
    #[test]
    fn measure_cache_key_includes_font_size() {
        let big = measure_run_px("Tonight I wanna drown", 18.0);
        let small = measure_run_px("Tonight I wanna drown", 16.0);
        assert!(big > small, "18 号必须比 16 号宽：{big} vs {small}");
        // 再取一次（走缓存）必须与首次一致
        assert_eq!(measure_run_px("Tonight I wanna drown", 18.0), big);
        assert_eq!(measure_run_px("Tonight I wanna drown", 16.0), small);
    }

    /// 缓存不能让「首次测量」与「命中缓存」给出不同值。
    #[test]
    fn measure_is_stable_across_cache_hit() {
        let text = "DINOSAUR";
        let first = measure_run_px(text, 18.0);
        let second = measure_run_px(text, 18.0);
        assert_eq!(first, second, "缓存命中必须返回同一个值");
    }

    /// §3.6.2 点名的输入：中文直立、英文整词、数字归旋转段。
    #[test]
    fn split_keeps_cjk_upright_and_latin_whole() {
        let segs = split_segments("我是 CJK，mixed English, and 数字 123。");

        let upright: String = segs
            .iter()
            .filter_map(|s| match s {
                Segment::Upright(c) => Some(*c),
                Segment::Rotated(_) => None,
            })
            .collect();
        assert_eq!(upright, "我是，数字。", "直立段必须只剩 CJK 与全角标点");

        let rotated: Vec<&str> = segs
            .iter()
            .filter_map(|s| match s {
                Segment::Rotated(r) => Some(r.as_str()),
                Segment::Upright(_) => None,
            })
            .collect();
        assert_eq!(
            rotated,
            vec![" CJK", "mixed English, and ", " 123"],
            "拉丁/数字/半角标点必须合并成整段 —— 原地拆字母正是用户否掉的"
        );

        // 用户要求「一个字母一个字母的太蠢了」：这就是它的断言。
        for r in &rotated {
            assert!(r.chars().count() > 1, "出现单字符旋转段 {r:?}：单词被拆成了字母");
        }
    }

    /// 半角标点归旋转段、不做正字法。
    #[test]
    fn half_width_punct_stays_in_rotated_run() {
        assert_eq!(
            split_segments("Hello, world!"),
            vec![Segment::Rotated("Hello, world!".to_string())]
        );
        for c in [',', '.', '(', ')', '!', '?', ':', ';'] {
            assert!(!is_upright(c), "半角 {c:?} 不该直立");
        }
    }

    /// 映射表本身的硬约束：31 条、目标全在 `U+FE10..=U+FE4F`、源与目标都不重复。
    #[test]
    fn vert_forms_table_is_well_formed() {
        assert_eq!(VERT_FORMS.len(), 31, "§3.6.3 的映射表是 31 条（含配对的 〗）");
        for (src, dst) in VERT_FORMS {
            assert!(
                ('\u{FE10}'..='\u{FE4F}').contains(dst),
                "{src:?} 的目标 {dst:?} 不在竖排表示形式区"
            );
            assert_eq!(
                VERT_FORMS.iter().filter(|(s, _)| s == src).count(),
                1,
                "源字符 {src:?} 重复"
            );
            assert_eq!(
                VERT_FORMS.iter().filter(|(_, d)| d == dst).count(),
                1,
                "目标字符 {dst:?} 重复"
            );
        }
        // 曾经猜错的两条（错法见 VERT_FORMS 的注释）。
        assert_eq!(vert_form('\u{3016}'), '\u{FE17}'); // 〖 -> ︗（不是 FE3B）
        assert_eq!(vert_form('\u{3017}'), '\u{FE18}'); // 〗 -> ︘（与 〖 配对）
        assert_eq!(vert_form('\u{3010}'), '\u{FE3B}'); // 【 -> ︻（不是 FE17）
        // `‘’` 按 UAX #50 归旋转段，不换形。
        assert_eq!(vert_form('\u{2018}'), '\u{2018}');
        assert_eq!(vert_form('\u{2019}'), '\u{2019}');
    }

    /// 竖排里 `「你好。」` 的句号与引号必须换成竖排形式；普通字符不动。
    #[test]
    fn vert_form_maps_only_in_vertical_mode() {
        assert_eq!(vert_form('\u{300C}'), '\u{FE41}'); // 「
        assert_eq!(vert_form('\u{3002}'), '\u{FE12}'); // 。
        assert_eq!(vert_form('你'), '你', "普通的字不该被换");
        assert_eq!(vert_form('a'), 'a', "ASCII 不该被换");
    }

    /// `needs_dy` 与映射表必须一致：表里的才纵移。
    #[test]
    fn needs_dy_matches_table() {
        assert!(needs_dy('\u{3002}'));
        assert!(needs_dy('\u{FF0C}'));
        assert!(!needs_dy('你'));
        assert!(!needs_dy(','));
    }

    /// 破折号 / 省略号这类「本来就在中间」的也算标点，要纵移。
    #[test]
    fn dashes_and_ellipsis_are_punctuation_too() {
        for c in ['\u{2014}', '\u{2026}', '\u{3001}'] {
            assert!(needs_dy(c), "{c:?} 应算标点");
        }
    }

    /// 空串 / 纯空白不得 panic，也不得产出空旋转段。
    #[test]
    fn split_handles_empty_and_blank() {
        assert!(split_segments("").is_empty());
        assert!(split_segments("\n\r\n").is_empty());
        assert_eq!(split_segments("   "), vec![Segment::Rotated("   ".to_string())]);
    }

    /// 韩文必须直立（用户提供的效果图里韩文就是直立的）。
    #[test]
    fn hangul_is_upright() {
        for c in ['\u{AC00}', '\u{D55C}', '\u{D7A8}'] {
            assert!(is_upright(c), "谚文 {c:?} 应直立");
        }
    }

    /// 宽度测量：非空串给出正宽度，且长串比短串宽；空串为 0。
    ///
    /// 这条**不钉具体像素值**（换字体就会变），只钉「单调、非零、有限」这三个
    /// 让下游（旋转段占位）不会崩的性质。
    #[test]
    fn measure_run_px_is_positive_and_monotonic() {
        assert_eq!(measure_run_px("", 18.0), 0.0);
        assert_eq!(measure_run_px("abc", 0.0), 0.0);
        let a = measure_run_px("ab", 18.0);
        let b = measure_run_px("abcd", 18.0);
        assert!(a > 0.0 && a.is_finite(), "短串宽度应是正的有限值，实际 {a}");
        assert!(b > a, "长串必须比短串宽：{b} vs {a}");
        // 字号翻倍，宽度大致也翻倍（允许 ±25%：不同字号的 hinting 不同）。
        let big = measure_run_px("abcd", 36.0);
        assert!(big > b * 1.5 && big < b * 2.5, "字号翻倍宽度应接近翻倍：{big} vs {b}");
    }

    /// 纵移量与字号成正比，且 18 / 16 两档都落在 3–4 px（见 PUNCT_DY_RATIO 的表）。
    #[test]
    fn punct_dy_is_pinned_to_measured_pixels() {
        assert_eq!(punct_dy(18.0), 4, "18 号字实测需要 3.5 px ⇒ 取整 4");
        assert_eq!(punct_dy(16.0), 3, "16 号字实测需要 3.5 px ⇒ 取整 3");
        assert_eq!(punct_dy(0.0), 0);
    }

    /// 竖排槽位求交：完全滑出的格丢掉，部分可见的裁到槽内。
    #[test]
    fn clip_drops_cells_outside_the_slot() {
        let slot = Rect::from_xywh(5, 100, 18, 180); // y ∈ [100, 280)
        // 完全在槽内：原样
        assert_eq!(clip_to_slot(slot, 120.0, 18.0), Some(Rect::from_xywh(5, 120, 18, 18)));
        // 完全滑出上方（80..98 全在 100 之上）
        assert_eq!(clip_to_slot(slot, 80.0, 18.0), None);
        // 跨槽头顶：95..113 与 100..280 的交是 100..113 ⇒ 13 高
        let r = clip_to_slot(slot, 95.0, 18.0).unwrap();
        assert_eq!((r.y, r.h), (100, 13), "跨槽头顶时高度必须按交集算");
        // 完全滑出下方
        assert_eq!(clip_to_slot(slot, 300.0, 18.0), None);
    }

    /// 求交后的高度不得超过「槽位底」与「本段真实末端」两者中更早的那个。
    ///
    /// 只夹到槽位底是不够的：一段只有 50 长的旋转段若被放到槽顶，
    /// 按槽位底算会得到 390 的矩形 —— 排版器会照这个高度重排，
    /// 整段文字被拉成一根长条。
    #[test]
    fn clip_never_exceeds_the_run_itself() {
        let slot = Rect::from_xywh(5, 10, 18, 400);
        let r = clip_to_slot(slot, 20.0, 50.0).unwrap();
        assert_eq!(r.h, 50, "本段只有 50 长，不该撑满剩下的 390");
    }

    /// 零长 / 负长的段不产出矩形（不画）。
    #[test]
    fn clip_rejects_non_positive_length() {
        let slot = Rect::from_xywh(5, 10, 18, 400);
        assert_eq!(clip_to_slot(slot, 20.0, 0.0), None);
        assert_eq!(clip_to_slot(slot, 20.0, -3.0), None);
    }

    // ---- L5：竖排自动对比度 / 矮槽压缩 ----

    fn dark_skin() -> LyricColorInput {
        LyricColorInput {
            surface: Rgba8::rgb(0x1B, 0x1B, 0x1F),
            foreground: Rgba8::WHITE,
            accent: Rgba8::rgb(0x20, 0x20, 0x20),
            muted: Rgba8::rgb(0xB0, 0xB0, 0xB0),
            dark: true,
        }
    }

    /// 竖排路径解析出的高亮色对槽背景必须 ≥ 4.5:1；高对比模式取 foreground。
    #[test]
    fn vertical_colors_meet_auto_contrast_threshold() {
        let input = dark_skin();
        let colors = resolve_vertical_colors(&input, true, false);
        let ratio = lyric_view::contrast_ratio(colors.highlight, input.surface);
        assert!(ratio >= 4.5, "竖排高亮色对比度 {ratio} < 4.5");
        assert_eq!(colors.base, input.muted);

        let hc = resolve_vertical_colors(&input, true, true);
        assert_eq!(hc.highlight, input.foreground);
        assert_eq!(hc.base, input.foreground);
    }

    /// 渐隐 alpha 必须同时乘到未唱 / 已唱两色上，且不动 RGB；非有限值按 1.0。
    #[test]
    fn vertical_colors_with_fade_scales_alpha_only() {
        let colors = LyricColors {
            highlight: Rgba8::rgba(200, 100, 50, 255),
            base: Rgba8::rgba(10, 20, 30, 160),
            glow: Rgba8::WHITE,
        };
        let (base, highlight) = vertical_colors_with_fade(colors, 0.5);
        assert_eq!(base, Rgba8::rgba(10, 20, 30, 80));
        assert_eq!(highlight, Rgba8::rgba(200, 100, 50, 128));
        // 0 归零 alpha、1 原样、越界夹取
        assert_eq!(vertical_colors_with_fade(colors, 0.0).1.a, 0);
        assert_eq!(vertical_colors_with_fade(colors, 1.0).1.a, 255);
        assert_eq!(vertical_colors_with_fade(colors, 5.0).1.a, 255);
        // 非有限值按 1.0（不把整行乘没）
        assert_eq!(vertical_colors_with_fade(colors, f32::NAN).0, colors.base);
        assert_eq!(vertical_colors_with_fade(colors, f32::INFINITY).1.a, 255);
    }

    /// 竖排矮槽压缩档位与横排共用同一算法：48 高 ⇒ 原样双行；42 高 ⇒ 压行高；30 高 ⇒ 只留主行。
    #[test]
    fn compact_vertical_row_layout_picks_three_levels() {
        let full = compact_vertical_row_layout(Rect::from_xywh(0, 0, 48, 48), 20.0, 14.0, 2.0);
        assert_eq!(full.level, CompactLevel::Full);
        assert!(full.fits_two_rows);

        let compressed = compact_vertical_row_layout(Rect::from_xywh(0, 0, 48, 42), 20.0, 14.0, 2.0);
        assert_eq!(compressed.level, CompactLevel::Compressed);
        assert!(compressed.fits_two_rows);

        let single = compact_vertical_row_layout(Rect::from_xywh(0, 0, 48, 30), 20.0, 14.0, 2.0);
        assert_eq!(single.level, CompactLevel::SingleRow);
        assert!(!single.fits_two_rows);
    }
}
