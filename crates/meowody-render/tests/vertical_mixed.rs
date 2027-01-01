// SPDX-License-Identifier: GPL-3.0-only
//! 竖排混排（CJK 直立 + 拉丁整段转 90°）的可行性 spike —— 端到端像素验证。
//!
//! # 这条测试为什么存在
//!
//! v0.4 最大的技术风险不是圆盘旋转，是「同一帧里有的字转、有的字不转」：
//! `gpu.rs:should_rotate_text` 现在是**全帧二选一** ——
//! `scene.rotation_deg != 0 && scene.texts.iter().any(|t| !t.vertical)`，
//! 只要有一项不是真竖排，**整帧**文字都进中间纹理再整体旋转。
//! 而新需求要的是 CSS `writing-mode: vertical-rl; text-orientation: mixed` 的效果：
//! 中文一字一格直立、英文整词顺时针躺下、仍是同一列。
//!
//! 所以在动产品代码之前，先用这条 spike 把三块**互相独立**的不确定性分别消掉：
//!
//! 1. 切段规则：哪些字符直立、哪些归旋转段（纯 CPU 断言）。
//! 2. 几何：直立段走真竖排、旋转段走现有「横排 → 旋转贴回」，两半合成后
//!    是否真是「一列里中文直立 + 英文整词横躺」。走真 GPU 像素。
//! 3. 正字法：`。` 换 `U+FE12` 之后墨迹落在本格右上、不跨格。
//!
//! # 这条 spike **不**证明什么（不许冒充）
//!
//! 它**不证明**产品代码已经在用 `split_segments`：产品路径此刻仍是全帧二选一，
//! 这里的切段与纵向修正是本文件内的原型，与 §3.6.2 / §3.6.3
//! 的规格逐条对应。剩下真正的风险是「同一帧里两套文字层各画各的」，
//! 那必须改 `gpu.rs`（`self.text` 拆成两个 `Option<TextLayer>`）才能验，
//! 不属于 spike 能覆盖的范围。
//!
//! # 本文件里的所有数字都是实测的
//!
//! `PUNCT_DY_RATIO`、`ROTATE_*` 那些常量下方的注释记的是本机实测值。
//! 换字体或改 hhea 度量必须重跑 —— 见 `vert_forms_all_present_in_font` 与
//! `punct_dy_*` 两条。

use cosmic_text::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping};
use meowody_core::Rect;
use meowody_render::{GpuContext, Rgba8, Scene, TextItem};

/// 字号：v0.4 规格的当前行字号（Epx = Px @96dpi，§2.1）。
const FONT_PX: f32 = 18.0;
/// 字格边长 = 字宽 = 交叉轴带宽（v0.3 的核心结论：带宽必须等于字宽）。
const CELL: i32 = 18;
/// 交叉轴边距：`(48 − 18 − 4 − 16) / 2 = 5`，当前行带子落在 `x ∈ [5, 23)`。
const BAND_X: i32 = 5;
/// host 短边 / 长边（v0.4 的 480）。
const HOST_W: u32 = 48;
const HOST_H: u32 = 480;

// ---------------------------------------------------------------------------
// 被验证的规则（原型；规格见 §3.6.2 / §3.6.3）
// ---------------------------------------------------------------------------

/// 竖排表示形式映射表（31 条）。
///
/// # 这张表不能凭字形猜，判据是 Unicode 名字
///
/// 目标码点的名字必须等于 `PRESENTATION FORM FOR VERTICAL ` + 源字符名去掉
/// `FULLWIDTH ` 前缀。我曾凭「看起来像」写过 36 条，逐条查名字后发现两处是错的，
/// 而这两种错在截图里都只是「某个符号看着怪」，根本归因不到映射表：
///
/// - `''`（`U+2018/2019`）映到 `U+FE17/18` —— 那两个名字是
///   `...VERTICAL LEFT/RIGHT WHITE LENTICULAR BRACKET`，字形是 `︗︘`，
///   真正对应的是 `〖〗`（`U+3016/3017`）。映过去歌词里的引号会变成两个括号。
/// - `〖〗` 映到 `U+FE3B/FE3C` —— 那两个名字带 **BLACK**，
///   是给 `【】`（`U+3010/3011`）用的。
///
/// 所以**名字对不上的一个都不进表**，宁可让那个字符归旋转段。
/// 刻意不进表的：`''`（UAX #50 规定旋转）、`〘〙`（字体无竖排形）、
/// `．`（`U+FF0E`，中文歌词不用全角句点）、`―`（`U+2015`，与 `—` 同形只留一条）。
const VERT_FORMS: &[(char, char)] = &[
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

/// 竖排标点在格子里的纵向修正量，单位 = `font_px` 的倍数。
///
/// # 为什么要修（实测）
///
/// `︒`（`U+FE12`）的墨迹在字体坐标 `y 1566..2076`，即 em 方框的 **76%–101%**，
/// 本来就在右上角 —— 这正是正字法要的。但 cosmic-text 用 hhea 的 ascent
/// 居中行盒，而雅黑的 ascent 远大于 1em：`FONT_FAMILY` 实际指向的
/// **Microsoft YaHei UI**（`msyh.ttc` 第 1 个 face）是 `asc=2080 / desc=-521`
/// （upem 2048），`font_px = 18` 时行盒相对格子上沿被抬高
/// `(18 − 18×(2080+521)/2048) / 2 = −2.43`，基线落在 15.85。
/// 结果 `U+FE12` 的墨迹落在格内 `y 0..2`（实测，18 号字），
/// 而正字法要的位置是「本格上缘内侧、右上角」，即中心在 `0.25 × font_px`。
///
/// # 数值是扫出来的，不是照抄文档
///
/// 旧规格（§3.6.3）给的 `0.2410` 是按 `msyh.ttc` **第 0 个 face**
/// （「微软雅黑」，`asc=2167`）算的（基线 16.17），而代码用的是**第 1 个 face**
/// （「Microsoft YaHei UI」，`asc=2080`，基线 15.85）—— 两者差 0.32 px，
/// 再加上墨迹只有 2–3 个像素行，所以那个数在这里**不能用**。
/// 本机实测（各字符独占一格、逐格扫 dy）：
///
/// | font_px | dy=0 时墨迹 | 目标中心 | 需要的 dy | 比值 |
/// |---|---|---|---|---|
/// | 18 | `0..2`（中心 1.0） | 4.5 | 3.5 | **0.194** |
/// | 16 | `0..1`（中心 0.5） | 4.0 | 3.5 | **0.219** |
///
/// 两档不相等 —— 文档假设「纯度量比、随字号线性」，但墨迹只有 2–3 个像素行时
/// **取整误差占主导**，线性关系被淹没。折中取 **0.20**：18 号字落 3.6→4 px、
/// 16 号字落 3.2→3 px，两者与目标各差 0.5 px —— 亚像素级，肉眼不可辨。
/// `punct_dy_*` 两条测试把这件事钉在 ±1 px 上，改字体必须重跑。
const PUNCT_DY_RATIO: f32 = 0.20;

/// 一个混排段。
#[derive(Debug, Clone, PartialEq)]
enum Segment {
    /// 直立段：每个字符占一格，自上而下。
    Upright(Vec<char>),
    /// 旋转段：整段按横排排好后顺时针躺下，单词不拆。
    Rotated(String),
}

/// 能否直立（UAX #50 的简化版：够用即可，判错的后果只是某个罕见符号躺下）。
fn is_upright(c: char) -> bool {
    matches!(c,
        // CJK 统一表意（与 meowody-lyrics 的 `is_cjk` 同口径，含扩展 A/B）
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

/// 切段：直立字符按格拆开，拉丁/数字/半角标点合并成段（**单词不拆**）。
///
/// 合并判据是「相邻两个字符都归旋转」⇒ 同一段。半角空格本身是 ASCII，
/// 所以 `"mixed English"` 中间的半角空格不会把单词切断，与 CSS 的行为一致。
fn split_segments(text: &str) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::new();
    let mut run = String::new();
    for c in text.chars() {
        if c == '\n' || c == '\r' {
            continue;
        }
        if is_upright(c) {
            if !run.is_empty() {
                out.push(Segment::Rotated(std::mem::take(&mut run)));
            }
            out.push(Segment::Upright(vec![c]));
        } else {
            run.push(c);
        }
    }
    if !run.is_empty() {
        out.push(Segment::Rotated(run));
    }
    out
}

/// 竖排时把全角标点换成竖排表示形式；不在表里的一律原样返回。
///
/// **只在竖排下调用**，横排必须保持原码点 —— 换过去会把横排的句号变成
/// 贴在字框右上的小点（实测横排 `U+3002` 墨迹在格内 `y 14..17`，
/// 换成 `U+FE12` 后跑到 `y 0..2`，横排看着就是「句号跑到字顶上去了」）。
fn vert_form(c: char) -> char {
    VERT_FORMS
        .iter()
        .find(|(src, _)| *src == c)
        .map(|(_, dst)| *dst)
        .unwrap_or(c)
}

// ---------------------------------------------------------------------------
// 像素工具
// ---------------------------------------------------------------------------

/// 每个像素的预乘 alpha（阈值 40：抗锯齿边缘可以低到 1/255，
/// 把它算进来会让「墨迹范围」宽出 1–2 px，断言就变成噪声）。
fn alpha_at(f: &meowody_render::Frame, x: usize, y: usize) -> u8 {
    f.pixels[y * f.stride as usize + x * 4 + 3]
}

/// 逐行墨迹数（只看 `x` 落在 `[x0, x1)` 的列）。
fn ink_rows(f: &meowody_render::Frame, x0: i32, x1: i32) -> Vec<usize> {
    let lo = x0.max(0) as usize;
    let hi = (x1.min(f.width as i32)).max(0) as usize;
    let mut rows = vec![0usize; f.height as usize];
    for (y, n) in rows.iter_mut().enumerate() {
        for x in lo..hi {
            if alpha_at(f, x, y) > 40 {
                *n += 1;
            }
        }
    }
    rows
}

/// 首个/末个有墨迹的行（闭区间）；无墨迹返回 `None`。
fn ink_span_y(f: &meowody_render::Frame, x0: i32, x1: i32) -> Option<(usize, usize)> {
    let rows = ink_rows(f, x0, x1);
    Some((rows.iter().position(|n| *n > 0)?, rows.iter().rposition(|n| *n > 0)?))
}

/// 逐列墨迹数。
fn ink_cols(f: &meowody_render::Frame) -> Vec<usize> {
    let mut cols = vec![0usize; f.width as usize];
    for y in 0..f.height as usize {
        for (x, n) in cols.iter_mut().enumerate() {
            if alpha_at(f, x, y) > 40 {
                *n += 1;
            }
        }
    }
    cols
}

/// 把 `top` 叠到 `base` 上（都是预乘 BGRA，`top` 在上）。
///
/// 混排的产品实现会把两套文字层画进同一张目标纹理，这里用 CPU 合成模拟它，
/// 好在「直立段」与「旋转段」各自单独可测的同时，还能验一次合成后的整列。
fn over(base: &meowody_render::Frame, top: &meowody_render::Frame) -> meowody_render::Frame {
    assert_eq!((base.width, base.height), (top.width, top.height));
    let mut out = meowody_render::Frame::new(base.width, base.height);
    for y in 0..base.height as usize {
        for x in 0..base.width as usize {
            let o = y * out.stride as usize + x * 4;
            let a = alpha_at(top, x, y) as u32;
            for k in 0..4 {
                let b = base.pixels[y * base.stride as usize + x * 4 + k] as u32;
                let t = top.pixels[y * top.stride as usize + x * 4 + k] as u32;
                out.pixels[o + k] = (t + b * (255 - a) / 255).min(255) as u8;
            }
        }
    }
    out
}

/// 竖排任务栏的空白场景（48×480，顺时针 90°）。
fn blank() -> Scene {
    Scene::new(HOST_W, HOST_H).with_rotation(90)
}

/// 单个直立字符占一格（`rect` 高 = 一格，`layout_vertical` 因此 rows = 1）。
fn upright_cell(ch: char, cell_top: i32, dy: i32) -> TextItem {
    TextItem::new(
        ch.to_string(),
        FONT_PX,
        FONT_PX,
        Rgba8::rgba(255, 255, 255, 255),
        Rect::from_xywh(BAND_X, cell_top + dy, CELL, CELL),
    )
    .with_vertical(true)
}

/// 旋转段：在「横向排版坐标系」里排成一行，由现有整幅旋转路径贴回。
///
/// # 为什么矩形是 `(BAND_X, run_y, CELL, run_len)`
///
/// 旋转段沿**主轴**占 `run_len`、沿**交叉轴**占一格。这个矩形是**屏幕朝向**的，
/// `unrotate_rect`（`rotation_deg = 90`）会把它换成中间纹理里的
/// `(run_y, 48 − BAND_X − CELL, run_len, CELL)` —— 横排 buffer 沿中间纹理的 x 轴
/// 排开，贴回后正好落在「同一列、从 run_y 往下 run_len」那一段。
fn rotated_run(text: &str, run_y: i32, run_len: i32) -> TextItem {
    TextItem::new(
        text,
        FONT_PX,
        FONT_PX,
        Rgba8::rgba(255, 255, 255, 255),
        Rect::from_xywh(BAND_X, run_y, CELL, run_len),
    )
    .with_single_line(true)
}

/// 无 GPU 时的统一失败口径（照 `text_rotation.rs`：不许静默跳过）。
fn gpu() -> GpuContext {
    GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）")
}

// ---------------------------------------------------------------------------
// 1. 切段规则
// ---------------------------------------------------------------------------

/// 规格 §3.6.2 点名的输入：中文直立、英文整词、数字归旋转段。
#[test]
fn split_segments_keeps_cjk_upright_and_latin_whole() {
    let segs = split_segments("我是 CJK，mixed English, and 数字 123。");

    let upright: String = segs
        .iter()
        .filter_map(|s| match s {
            Segment::Upright(v) => Some(v.iter().collect::<String>()),
            Segment::Rotated(_) => None,
        })
        .collect();
    assert_eq!(upright, "我是，数字。", "直立段必须只剩 CJK 与全角标点");

    let rotated: Vec<&str> = segs
        .iter()
        .filter_map(|s| match s {
            Segment::Rotated(s) => Some(s.as_str()),
            Segment::Upright(_) => None,
        })
        .collect();
    assert_eq!(
        rotated,
        vec![" CJK", "mixed English, and ", " 123"],
        "拉丁/数字/半角标点必须合并成整段 —— 原地拆字母正是用户否掉的"
    );

    // 用户 m03299「一个字母一个字母的太蠢了」：这就是它的断言。
    for r in &rotated {
        assert!(r.chars().count() > 1, "出现单字符旋转段 {r:?}：单词被拆成了字母");
    }
}

/// 半角标点归旋转段、不做正字法（§3.6.3 第 2 条）。
#[test]
fn half_width_punct_stays_in_rotated_run() {
    let segs = split_segments("Hello, world!");
    assert_eq!(segs, vec![Segment::Rotated("Hello, world!".to_string())]);
    for c in [',', '.', '(', ')', '!', '?', ':', ';'] {
        assert!(!is_upright(c), "半角 {c:?} 不该直立");
    }
}

/// 映射表本身的硬约束：31 条、目标全在 `U+FE10..=U+FE4F`、源不重复、
/// 两条曾出错的映射当回归钉子。
#[test]
fn vert_forms_table_is_well_formed() {
    assert_eq!(VERT_FORMS.len(), 31, "§3.6.3 的映射表是 31 条（含配对的 〗）");
    for (src, dst) in VERT_FORMS {
        assert!(('\u{FE10}'..='\u{FE4F}').contains(dst), "{dst:?} 不在竖排表示形式块内");
        assert_ne!(src, dst);
        assert_eq!(
            VERT_FORMS.iter().filter(|(s, _)| s == src).count(),
            1,
            "源字符 {src:?} 重复出现"
        );
        assert!(
            VERT_FORMS.iter().filter(|(_, d)| d == dst).count() == 1,
            "目标字符 {dst:?} 被两条源共用"
        );
    }
    // 曾经猜错的两条（错法见 VERT_FORMS 的注释）。
    assert_eq!(vert_form('\u{3016}'), '\u{FE17}'); // 〖 -> ︗（不是 FE3B）
    assert_eq!(vert_form('\u{3017}'), '\u{FE18}'); // 〗 -> ︘（与 〖 配对）
    assert_eq!(vert_form('\u{3010}'), '\u{FE3B}'); // 【 -> ︻（不是 FE17）
    // 刻意不进表：引号没有竖排形，必须留在旋转段。
    assert_eq!(vert_form('\u{2018}'), '\u{2018}');
    assert_eq!(vert_form('\u{2019}'), '\u{2019}');
}

/// 换字体/换 face 的前置检查：31 条映射的**源与目标**码点都得有字形。
///
/// # 为什么用整形而不是数码点
///
/// 本 crate 没有 `fontdb` 的直接依赖，但 cosmic-text 的 `FontSystem` 就在手边：
/// 排出来 `glyph_id == 0` 就是 `.notdef`（豆腐块）。这比「数一数码点个数」严，
/// 因为「名字对不上」的映射换个字体就换不出形。
///
/// 实测（本机 `C:/Windows/Fonts/msyh.ttc`）：**两个 face 都没有 `vert`/`vrt2`
/// 特性表**（只有 `vhea`/`vmtx`），所以 `font-feature-settings: vert` 那套拿不到形；
/// 但 `U+FE10..=FE19` 10/10、`U+FE30..=U+FE4F` 32/32 全在，31 条映射 31/31 齐备。
/// **不要试图「优化」成 OpenType 特性** —— 那会直接失败。
#[test]
fn vert_forms_all_present_in_font() {
    let mut fs = FontSystem::new();
    let attrs = Attrs::new().family(Family::Name(meowody_render::FONT_FAMILY));
    let mut missing: Vec<(char, char)> = Vec::new();
    for (src, dst) in VERT_FORMS {
        for c in [*src, *dst] {
            let mut buf = Buffer::new(&mut fs, Metrics::new(FONT_PX, FONT_PX));
            buf.set_size(Some(FONT_PX * 2.0), None);
            buf.set_text(&c.to_string(), &attrs, Shaping::Advanced, None);
            buf.shape_until_scroll(&mut fs, false);
            let has = buf
                .layout_runs()
                .flat_map(|run| run.glyphs.iter())
                .any(|g| g.glyph_id != 0);
            if !has {
                missing.push((*src, *dst));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "这些码点在 {} 里没有字形（竖排标点会变成豆腐块）：{missing:?}",
        meowody_render::FONT_FAMILY
    );
}

// ---------------------------------------------------------------------------
// 2. 几何：直立段 + 旋转段合成后是否真是「一列 + 整词横躺」
// ---------------------------------------------------------------------------

/// 两个 CJK 各自独占一格（`layout_vertical` 的一字一行），墨迹填满两格。
///
/// 这条是下面那条的基准：先证明「直立段确实一字一格」，
/// 再用同一套像素工具去证明「旋转段确实整词横躺」。
#[test]
fn upright_cjk_takes_one_cell_per_char() {
    let mut gpu = gpu();
    let mut s = blank();
    s.push_text(upright_cell('我', 0, 0));
    s.push_text(upright_cell('是', CELL, 0));
    let f = gpu.render(&s).expect("直立段渲染失败");

    let rows = ink_rows(&f, BAND_X, BAND_X + CELL);
    // 两格都各自有墨：每格的下半段都要有（汉字笔画会伸到格底附近）。
    for (i, name) in [(0usize, "我"), (1usize, "是")] {
        let lo = (i * CELL as usize) + CELL as usize / 2;
        let hi = (i + 1) * CELL as usize;
        let n: usize = rows[lo..hi].iter().sum();
        assert!(n > 20, "第 {i} 格（{name}）下半段只有 {n} 个墨迹像素，不像占满一格");
    }
    let span = ink_span_y(&f, BAND_X, BAND_X + CELL).expect("直立段没有墨迹");
    assert!(
        span.1 >= 2 * CELL as usize - 2,
        "两字的墨迹只到 y={}，两格的下沿是 {} —— 没有各自占一格",
        span.1,
        2 * CELL
    );
}

/// 拉丁整词必须**整段躺下**，而不是一个字母一行。
///
/// # 判据为什么是「沿主轴的总长度」而不是「墨迹连续性」
///
/// 两种排法在单格噪声下很像：拆字母时每个字母也各自有横向墨迹。真正的差别是
/// 总长度 —— 横排每字符平均步进约 0.5em，一字一格则是 1.0em，**差一倍**，
/// 抗锯齿噪声掩盖不了。实测（18 号字）：
///
/// | 文本 | cosmic-text 步进 | 实测墨迹长度 |
/// |---|---|---|
/// | `English`（7 字母） | 61.5 px = **3.42 格** | 60 px |
/// | `mixed English, and ` | 166.7 px = **9.26 格** | 159 px |
/// | `我是`（按横排） | 36.0 px = 2.00 格 | 36 px |
///
/// ⇒ 阈值取 5 格（90 px）：「整词横躺」在 3.4 格附近，「拆字母」至少 7 格，
/// 中间有 1.6 格的余量。
#[test]
fn latin_run_renders_as_rotated_word_not_per_letter() {
    let mut gpu = gpu();
    let word = "English"; // 7 个字母

    let mut s = blank();
    s.push_text(rotated_run(word, 0, 12 * CELL));
    let f = gpu.render(&s).expect("旋转段渲染失败");
    let span = ink_span_y(&f, 0, BAND_X + CELL + 4).expect("旋转段没有墨迹");
    let len = span.1 - span.0 + 1;

    assert!(
        len < 5 * CELL as usize,
        "「{word}」沿主轴占了 {len} px（{:.2} 格）：≥5 格说明单词被拆成了一字母一行",
        len as f32 / CELL as f32
    );
    assert!(len > CELL as usize, "旋转段只有 {len} px，太短 —— 整词被裁掉了");

    // 反过来，多词的步进也得跟着文本长度走（证明它是真横排，不是碰巧短）。
    let mut s2 = blank();
    s2.push_text(rotated_run("mixed English, and", 0, 12 * CELL));
    let f2 = gpu.render(&s2).expect("渲染失败");
    let span2 = ink_span_y(&f2, 0, BAND_X + CELL + 4).expect("没有墨迹");
    let len2 = span2.1 - span2.0 + 1;
    assert!(
        len2 < 12 * CELL as usize,
        "「mixed English, and」放不进 12 格（实测 9.26 格 = 167 px）"
    );
    assert!(
        len2 > len + 3 * CELL as usize,
        "长句 {len2} px 与单词 {len} px 差不到 3 格 —— 旋转段没有按横排步进排"
    );
}

/// 旋转段的墨迹必须落在自己的那一格横向范围内，不能压到下一行的带宽。
///
/// 「仍是单列」在 48 宽的 host 里只有 1 列可放，这条是上一条的加强版：
/// 它要求整段旋转文字的**交叉轴**宽度不超过一格 —— 否则英文躺下之后
/// 会顶到 16 号字的下一行带宽上（`x ≥ 27`）。
#[test]
fn rotated_run_stays_within_its_cell_width() {
    let mut gpu = gpu();
    let mut s = blank();
    s.push_text(rotated_run("handgloves", 0, 10 * CELL));
    let f = gpu.render(&s).expect("渲染失败");
    let cols = ink_cols(&f);
    // 允许各溢出 2 px：雅黑的 em 方框高 1.32em（≈23.8 px at 18），
    // 但笔画（cap + descender ≈ 0.93em ≈ 16.7 px）仍在一格内，超出的是抗锯齿与
    // 「g」的下伸部。真机上这一格右侧紧邻 4 Epx 列间隙，溢 2 px 仍在间隙里。
    let lo = BAND_X - 2;
    let hi = BAND_X + CELL + 2;
    for (x, n) in cols.iter().enumerate() {
        if *n == 0 {
            continue;
        }
        assert!(
            (x as i32) >= lo && (x as i32) < hi,
            "旋转段在 x={x} 有 {n} 个像素，超出带宽 [{lo}, {hi})"
        );
    }
}

/// 合成后的整列：直立段在上、旋转段在下，**仍然只有一列**，且两段相接不重叠。
///
/// 这条是 spike 的主断言 —— 它回答「混排到底能不能兑现成一列中的两种朝向」。
#[test]
fn composed_mixed_column_is_single_column() {
    let mut gpu = gpu();

    // 直立段：两格中文。
    let mut up = blank();
    up.push_text(upright_cell('我', 0, 0));
    up.push_text(upright_cell('是', CELL, 0));
    let up_f = gpu.render(&up).expect("直立段渲染失败");

    // 旋转段：从第 2 格开始，6 格长度（"English" 实测 3.42 格，放得下）。
    let mut rot = blank();
    rot.push_text(rotated_run("English", 2 * CELL, 6 * CELL));
    let rot_f = gpu.render(&rot).expect("旋转段渲染失败");

    let up_span = ink_span_y(&up_f, BAND_X, BAND_X + CELL).expect("直立段无墨");
    let rot_span = ink_span_y(&rot_f, BAND_X, BAND_X + CELL).expect("旋转段无墨");
    assert!(
        rot_span.0 >= 2 * CELL as usize - 1,
        "旋转段起点 y={} 早于第 2 格（{}）—— 两段会重叠",
        rot_span.0,
        2 * CELL
    );
    assert!(
        up_span.1 < rot_span.0,
        "直立段墨迹到 y={}，旋转段从 y={} 开始 —— 它们叠在一起了",
        up_span.1,
        rot_span.0
    );

    // 合成：只有一列（全部墨迹落在 `[BAND_X-2, BAND_X+CELL+2)`）。
    let composed = over(&up_f, &rot_f);
    let cols = ink_cols(&composed);
    let lo = BAND_X as usize;
    let hi = (BAND_X + CELL) as usize;
    for (x, n) in cols.iter().enumerate() {
        if *n == 0 {
            continue;
        }
        assert!(
            x >= lo && x < hi + 2,
            "x={x} 有 {n} 个墨迹像素，落在列外（列是 [{lo}, {hi})）：混排跑出了带宽，变成两列"
        );
    }

    // 合成后整列是「直立两格 + 旋转约 3.4 格」，总长必须显著长于直立段单独。
    let span = ink_span_y(&composed, BAND_X, BAND_X + CELL).expect("合成后无墨");
    assert!(
        span.1 > up_span.1 + CELL as usize,
        "合成后总长只到 y={}，直立段自己就到 {} —— 旋转段没有画进来",
        span.1,
        up_span.1
    );
}

// ---------------------------------------------------------------------------
// 3. 正字法：换码点 + 纵向修正
// ---------------------------------------------------------------------------

/// `。` 在竖排里必须换成 `U+FE12`，且在横排里**必须保持原码点**。
///
/// 换形之后墨迹位置完全不同（实测 18 号字、单格外框）：
/// `U+3002` 在格内 `y 14..17`（居右下，横排习惯），
/// `U+FE12` 在格内 `y 0..2`（贴右上，竖排习惯）。
/// 所以「换没换」是可像素判定的，不必去读 buffer 的字符。
#[test]
fn punct_uses_vertical_form_only_in_vertical_mode() {
    let mut gpu = gpu();

    // 竖排：用竖排形。
    let mut v = blank();
    v.push_text(upright_cell(vert_form('\u{3002}'), 0, 0));
    let vf = gpu.render(&v).expect("渲染失败");
    let v_span = ink_span_y(&vf, BAND_X, BAND_X + CELL).expect("竖排句号无墨");
    assert!(
        v_span.1 < 6,
        "竖排句号墨迹到 y={}（格高 {CELL}），不像竖排形 `U+FE12`（实测应在 0..2）——\
         可能没换码点，或者换成了别的字",
        v_span.1
    );

    // 横排：保持原码点。
    let mut h = Scene::new(HOST_W, HOST_H); // 不设旋转 ⇒ 横排
    h.push_text(TextItem::new(
        '\u{3002}'.to_string(),
        FONT_PX,
        FONT_PX,
        Rgba8::rgba(255, 255, 255, 255),
        Rect::from_xywh(BAND_X, 0, CELL, CELL),
    ));
    let hf = gpu.render(&h).expect("渲染失败");
    let h_span = ink_span_y(&hf, BAND_X, BAND_X + CELL).expect("横排句号无墨");
    assert!(
        h_span.0 >= 10,
        "横排句号墨迹从 y={} 起（实测原码点是 14..17，竖排形是 0..2）——\
         横排被误换成了竖排形，句号跑到字顶上去了",
        h_span.0
    );
}

/// 修正量必须真的把墨迹挪进本格，而且挪过头同样不行。
///
/// 这条把 `PUNCT_DY_RATIO = 0.20` 钉在像素上（±1 px）。
/// 把常量改成 0 会让第一条断言红；改成 0.5 会让第二条红。
#[test]
fn punct_dy_keeps_ink_at_top_right_of_its_cell() {
    let mut gpu = gpu();
    let dy = (PUNCT_DY_RATIO * FONT_PX).round() as i32;

    // 不修正 vs 修正：各画一个独占一格的句号（第 1 格，y ∈ [18,36)）。
    let mut no_fix = blank();
    no_fix.push_text(upright_cell(vert_form('\u{3002}'), CELL, 0));
    let f0 = gpu.render(&no_fix).expect("渲染失败");
    let s0 = ink_span_y(&f0, BAND_X, BAND_X + CELL).expect("无墨");
    let rel0 = s0.0 as i32 - CELL;

    let mut fixed = blank();
    fixed.push_text(upright_cell(vert_form('\u{3002}'), CELL, dy));
    let f1 = gpu.render(&fixed).expect("渲染失败");
    let s1 = ink_span_y(&f1, BAND_X, BAND_X + CELL).expect("无墨");
    let rel1 = s1.0 as i32 - CELL;

    // 1) 修正量确实生效（实测不修正时 rel0 = 0，修正后应上移到 ~3–4）。
    assert_eq!(rel0, 0, "不修正时墨迹应贴格子顶边（实测 rel=0）");
    assert!(
        (3..=5).contains(&rel1),
        "修正后墨迹起点在格内 y={rel1}（目标 3..=5，目标中心 0.25em = 4.5）：\
         `PUNCT_DY_RATIO` 偏小或偏大"
    );

    // 2) 没有挪到格子下半部（那是「居下」而不是正字法）。
    assert!(
        rel1 < (CELL / 2),
        "墨迹起点 {rel1} 在格子下半部（格高 {CELL}）—— 修正过头，不是贴右上"
    );

    // 3) 墨迹整体仍在**本格**内，不跨到上一格。
    assert!(
        s1.1 < (2 * CELL) as usize,
        "墨迹到 y={}，本格下沿是 {} —— 跨到了下一格",
        s1.1,
        2 * CELL
    );
    let above: usize = ink_rows(&f1, BAND_X, BAND_X + CELL)[..CELL as usize].iter().sum();
    assert_eq!(
        above, 0,
        "第 0 格（`y < {CELL}`）出现 {above} 个墨迹像素 —— 句号跨到了上一格"
    );
}

/// 整段竖排里，句号不得污染上一格：`[字, 。]` 的第 0 格墨迹必须与「只有字」一致。
///
/// # 这条测的是「标点单独成 buffer」这个落法
///
/// §3.6.3 说每个标点单独成一个 buffer，因为 `dy` 只对标点生效。
/// 如果偷懒把标点留在整段 buffer 里，`dy` 无处可加，`U+FE12` 的墨迹
/// 会往上顶到上一格 —— 实测（一个 buffer 装 `"字\n︒"`）第 0 格的
/// `y 16..17` 从 5/4 个像素涨到 9/8 个，第 1 格从 `y 32..35` 变成 `y 18..20`，
/// 也就是句号整个跑到上一格去了。
#[test]
fn punct_in_whole_run_buffer_bleeds_upward() {
    let mut gpu = gpu();

    // 基准：只有一个「字」，独占第 0 格。
    let mut base = blank();
    base.push_text(upright_cell('字', 0, 0));
    let base_f = gpu.render(&base).expect("渲染失败");
    let base_rows = ink_rows(&base_f, BAND_X, BAND_X + CELL);

    // 反面样本：把 `︒` 塞进同一个 buffer（也就是「不单独成格」的错误做法）。
    let mut bad = blank();
    bad.push_text(
        TextItem::new(
            "字\n\u{FE12}",
            FONT_PX,
            FONT_PX,
            Rgba8::rgba(255, 255, 255, 255),
            Rect::from_xywh(BAND_X, 0, CELL, 2 * CELL),
        )
        .with_vertical(true),
    );
    let bad_f = gpu.render(&bad).expect("渲染失败");
    let bad_rows = ink_rows(&bad_f, BAND_X, BAND_X + CELL);

    // 第 0 格尾部（最后 2 行）多出来的墨迹 = 句号越界的部分。
    let tail = (CELL - 2) as usize..CELL as usize;
    let added: usize = tail.clone().map(|y| bad_rows[y].saturating_sub(base_rows[y])).sum();
    assert!(
        added > 0,
        "把 `U+FE12` 放进整段 buffer 之后，第 0 格尾部没有多出墨迹 —— 这条反例不成立，\
         说明 §3.6.3「每个标点单独成 buffer」的必要性没有被验证到"
    );

    // 正确做法：标点单独成格 + dy，第 0 格尾部必须与基准一致。
    let mut good = blank();
    good.push_text(upright_cell('字', 0, 0));
    good.push_text(upright_cell(
        vert_form('\u{3002}'),
        CELL,
        (PUNCT_DY_RATIO * FONT_PX).round() as i32,
    ));
    let good_f = gpu.render(&good).expect("渲染失败");
    let good_rows = ink_rows(&good_f, BAND_X, BAND_X + CELL);
    let extra: usize = tail.map(|y| good_rows[y].saturating_sub(base_rows[y])).sum();
    assert_eq!(
        extra, 0,
        "单独成格之后，第 0 格尾部仍多出 {extra} 个墨迹像素 —— `dy` 没生效或方向反了"
    );
}
