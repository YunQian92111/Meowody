// SPDX-License-Identifier: GPL-3.0-only
//! 歌词多语言适配（需求 §2.4 的 L1–L4）。
//!
//! 四件事，全部是**纯函数**（AC-L5：输入输出为纯文本对，不依赖网络、不依赖 UI）：
//!
//! | # | 能力 | 函数 |
//! |---|---|---|
//! | L1 | 翻译行（按顺序取第一个有内容的来源） | [`select_secondary`] |
//! | L2 | 音译行（只来自 QQ 的 `roma`） | [`select_secondary`] + [`Source`] |
//! | L3 | 繁简转换（含假名的按日文原样返回） | [`crate::convert`] |
//! | L4 | 假名标注过滤（含「有译文时的例外」） | [`strip_annotations`] |
//!
//! # 为什么第二行要「按顺序取第一个有内容的来源」
//!
//! 需求原文（§2.4 L1）：「第二行按用户给定顺序取**第一个有内容的来源**，
//! 默认『下一句 → 翻译 → 音译』」。这是 AF-Media-Bar `LyricsSecondaryLinePolicy.cs`
//! 的算法。关键点是**不能出现空白的第二行** —— 若选中的来源没有内容，
//! 要自动回退到下一个来源，而不是显示一行的空白。

/// 第二行可选的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecondarySource {
    /// 下一句歌词（默认首选）。
    NextLine,
    /// 翻译行。
    Translation,
    /// 音译（罗马音）行。
    Romanization,
}

/// 第二行来源的配置顺序。
///
/// 需求默认是「下一句 → 翻译 → 音译」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecondaryOrder {
    order: [SecondarySource; 3],
}

impl Default for SecondaryOrder {
    fn default() -> Self {
        Self {
            order: [
                SecondarySource::NextLine,
                SecondarySource::Translation,
                SecondarySource::Romanization,
            ],
        }
    }
}

impl SecondaryOrder {
    /// 按**当前行文本的语言**选顺序（v0.4 §3.5.3，用户 m03299）。
    ///
    /// # 规则
    ///
    /// - **外语歌**（当前行含假名 ⇒ 日文；或含拉丁字母但无 CJK ⇒ 西文）：
    ///   第二行优先显示**中文翻译**。用户要的是「听不懂的时候有个中文能看」。
    /// - **中文歌**：第二行显示**下一句**。中文歌的翻译字段多半是错的或空的
    ///   （实测部分中文歌的 `tlyric` 是同一句的英文意译），拿它当第二行很怪。
    ///
    /// # 为什么按「当前行」而不是整首
    ///
    /// 中英混排的歌（主歌中文、副歌英文）很常见。按整首判会把整首固定成一种，
    /// 副歌就永远看不到翻译。按当前行判则逐句自适应。
    ///
    /// # 判据为什么用假名而不是「有没有汉字」
    ///
    /// 日文歌同时有汉字与假名，中文歌只有汉字。所以「含假名」是区分日文与中文
    /// 的**唯一**可靠信号（日文里纯汉字的一行会被当成中文 —— 那是少数，
    /// 且那一行本来也不需要翻译）。
    pub fn for_text(text: &str) -> Self {
        let has_kana = contains_kana(text);
        // # 「非中文文字」的判据必须覆盖所有非 CJK 文字，不能只认拉丁
        //
        // 真机缺陷（用户 2026-12-11）：俄语歌《МАГНИТОЛА》的下一行**没有显示翻译**，
        // 而是把下一句原文又显示了一遍。源站实测**有 34/35 行译文** —— 所以不是没数据，
        // 是判定漏了：旧写法 `c.is_ascii_alphabetic() || ('\u{00C0}'..='\u{024F}')`
        // 只覆盖拉丁字母，**西里尔文（U+0400..U+04FF）完全不在内**，
        // 于是 `foreign` 为假 ⇒ 走「中文歌」分支 ⇒ 下一句优先。
        //
        // 改成「是字母、且不是汉字、且不是假名」：拉丁、西里尔、希腊、谚文、
        // 阿拉伯、天城文…… 一律算外语。汉字本身 `is_alphabetic()` 为真，
        // 必须显式排除；假名也排除（它由 `has_kana` 单独判，见下）。
        let has_foreign_letter = text.chars().any(|c| c.is_alphabetic() && !is_cjk(c) && !is_kana(c));
        let has_cjk = text.chars().any(is_cjk);
        // 含汉字 ⇒ 按中文处理（中英混排「I love 你」仍是中文歌，用户裁决）；
        // 含假名 ⇒ 日文，即使同时含汉字也算外语。
        let foreign = has_kana || (has_foreign_letter && !has_cjk);
        if foreign {
            // 外语：翻译优先，其次音译，最后下一句（都没有时仍要给点东西）
            Self::new(&[
                SecondarySource::Translation,
                SecondarySource::Romanization,
                SecondarySource::NextLine,
            ])
        } else {
            // 中文：下一句优先
            Self::new(&[
                SecondarySource::NextLine,
                SecondarySource::Translation,
                SecondarySource::Romanization,
            ])
        }
    }

    /// 用给定顺序建一个配置（去重；缺的补默认顺序）。
    pub fn new(order: &[SecondarySource]) -> Self {
        let mut out: Vec<SecondarySource> = Vec::with_capacity(3);
        for &s in order {
            if !out.contains(&s) {
                out.push(s);
            }
        }
        for s in [
            SecondarySource::NextLine,
            SecondarySource::Translation,
            SecondarySource::Romanization,
        ] {
            if !out.contains(&s) {
                out.push(s);
            }
        }
        // 上面保证至少 3 个唯一项；再裁到 3
        Self {
            order: [out[0], out[1], out[2]],
        }
    }

    /// 按顺序遍历。
    pub fn iter(&self) -> impl Iterator<Item = SecondarySource> + '_ {
        self.order.iter().copied()
    }
}

/// 一行歌词在某一时刻可用的全部候选（用来挑第二行）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineVariants {
    /// 当前行的原文。
    pub current: Option<String>,
    /// 下一句的原文。
    pub next: Option<String>,
    /// 当前行的翻译。
    pub translation: Option<String>,
    /// 当前行的音译。
    pub romanization: Option<String>,
}

impl LineVariants {
    /// 取指定来源的文本；空字符串视为「没有内容」。
    pub fn get(&self, src: SecondarySource) -> Option<&str> {
        let v = match src {
            SecondarySource::NextLine => self.next.as_deref(),
            SecondarySource::Translation => self.translation.as_deref(),
            SecondarySource::Romanization => self.romanization.as_deref(),
        };
        v.filter(|s| !s.trim().is_empty())
    }
}

/// **L1/L2 的核心**：按配置顺序取第一个有内容的来源作为第二行。
///
/// 需求（AC-L1）：「无翻译但下一个来源有内容时，按配置顺序回退，
/// **不出现空白的第二行**」。
///
/// 返回 `(来源, 文本)`；全部来源都没内容时返回 `None`
/// （此时界面应只显示当前行，而不是留一行空白）。
pub fn select_secondary<'a>(variants: &'a LineVariants, order: &SecondaryOrder) -> Option<(SecondarySource, &'a str)> {
    for src in order.iter() {
        if let Some(text) = variants.get(src) {
            return Some((src, text));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// L4：假名标注过滤
// ---------------------------------------------------------------------------

/// 判断一个字符是否是假名（含长音符、标点）。
///
/// 假名的 Unicode 范围（CJK 字表）：
/// 平假名 `U+3040..=U+309F`、片假名 `U+30A0..=U+30FF`、片假名扩展 `U+31F0..=U+31FF`。
/// 额外把 `々`（同之上标）与长音符 `ー` 视作假名成分。
pub fn is_kana(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{309F}'   // 平假名
        | '\u{30A0}'..='\u{30FF}' // 片假名
        | '\u{31F0}'..='\u{31FF}' // 片假名扩展
        | '\u{3005}'              // 々
    )
}

/// 判断一个字符是否是 CJK 汉字（用于「含假名按日文处理」的判定）。
pub fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{4E00}'..='\u{9FFF}'
        | '\u{3400}'..='\u{4DBF}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{20000}'..='\u{2A6DF}'
    )
}

/// 文本是否含假名（⇒ 按日文处理，繁简转换要跳过）。
pub fn contains_kana(s: &str) -> bool {
    s.chars().any(is_kana)
}

/// 找出文本里所有「括号段」的**字节区间**。
///
/// 仅支持全角 `（）` 与半角 `()`（不处理 `「」`，那由 [`all_bracket_spans`] 覆盖）；
/// 嵌套不处理，取最近的右括号（不匹配的括号忽略）。
pub fn bracket_spans(s: &str) -> Vec<(usize, usize, bool)> {
    // (start_byte, end_byte_exclusive, is_full_width)
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let (open_len, is_full) = match s[i..].chars().next() {
            Some('（') => (3, true),
            Some('(') => (1, false),
            _ => {
                i += s[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                continue;
            }
        };
        let close = if is_full { '）' } else { ')' };
        let content_start = i + open_len;
        // 找匹配的右括号（不处理嵌套，取最近的）
        if let Some(rel) = s[content_start..].find(close) {
            let end = content_start + rel + close.len_utf8();
            out.push((i, end, is_full));
            i = end;
        } else {
            i = content_start;
        }
    }
    out
}

/// 取括号内的内容（去掉括号本身）。
pub fn bracket_contents(s: &str) -> Vec<&str> {
    bracket_spans(s)
        .into_iter()
        .map(|(a, b, _)| {
            let inner_start = a + if s[a..].starts_with('（') { 3 } else { 1 };
            let inner_end = b - if s[..b].ends_with('）') { 3 } else { 1 };
            &s[inner_start..inner_end]
        })
        .collect()
}

/// 一段括号内容是否「全是假名/长音符/空白/标点」（= 标注音，应隐藏）。
///
/// 需求 §2.4 L4：「隐藏**纯假名**括号标注」。所以：
/// - `（きゅん）` ⇒ 全假名 ⇒ 是标注，隐藏；
/// - `（心跳~）` ⇒ 汉字 ⇒ 不是标注，保留；
/// - `（ドキドキ）` ⇒ 全假名 ⇒ 隐藏；
/// - `（！）` ⇒ 全标点、没有假名 ⇒ **不是**假名标注，保留。
pub fn is_kana_annotation(inner: &str) -> bool {
    let mut has_kana = false;
    for c in inner.chars() {
        if is_kana(c) {
            has_kana = true;
        } else if c.is_whitespace()
            || c.is_ascii_punctuation()
            || matches!(
                c,
                '！' | '？' | '，' | '。' | '、' | '～' | '~' | '·' | '・' | '…' | '—' | 'ー'
            )
        {
            // 允许标点与空白混在假名里
            continue;
        } else {
            // 出现汉字/拉丁字母/数字 ⇒ 不是纯假名标注
            return false;
        }
    }
    has_kana
}

/// L4 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripResult {
    /// 处理后的文本。
    pub text: String,
    /// 被删掉的标注数量。
    pub removed: usize,
}

/// **L4：隐藏纯假名括号标注。**
///
/// 参数 `translation` 是**同一时间点的译文行**（`None` = 没有译文）。
///
/// # 两条规则（需求 §2.4 L4 原文）
///
/// 1. 隐藏纯假名括号标注，**保留原文档与全部时间片**（这条函数只改文本，
///    调用方负责保留 `Line`/时间戳 —— 删文本不删时间片）。
/// 2. **例外**：若译文行自身带括号内容（如「！（キュン）」对「！（心跳~）」），
///    则**整行保留** —— 那是唱出来的人声，不是标注音。
///
/// 第 2 条是本函数最容易写错的地方：判断依据是**译文行**有没有括号，
/// 而不是主行。见单测 `keeps_brackets_when_translation_also_has_them`。
pub fn strip_annotations(text: &str, translation: Option<&str>) -> StripResult {
    // 规则 2 的例外：译文行带括号 ⇒ 整行保留。
    if let Some(t) = translation
        && !bracket_contents(t).is_empty()
    {
        return StripResult {
            text: text.to_string(),
            removed: 0,
        };
    }

    let spans = bracket_spans(text);
    if spans.is_empty() {
        return StripResult {
            text: text.to_string(),
            removed: 0,
        };
    }

    let mut out = String::with_capacity(text.len());
    let mut removed = 0usize;
    let mut cursor = 0usize;
    for (a, b, _) in spans {
        let inner = {
            let inner_start = a + if text[a..].starts_with('（') { 3 } else { 1 };
            let inner_end = b - if text[..b].ends_with('）') { 3 } else { 1 };
            &text[inner_start..inner_end]
        };
        out.push_str(&text[cursor..a]);
        if is_kana_annotation(inner) {
            removed += 1;
            // 不追加这段（删掉）
        } else {
            out.push_str(&text[a..b]);
        }
        cursor = b;
    }
    out.push_str(&text[cursor..]);

    // 删完可能留下多余空白，收一下（但不改非空白字符）。
    let trimmed = collapse_spaces(&out);
    StripResult { text: trimmed, removed }
}

/// 把所有括号段的**字节区间**找出来（含括号本身）。
///
/// 与 [`bracket_spans`] 不同：这里覆盖圆括号、方括号、全角方括号、
/// 直角引号等常见标注括号，供「隐藏所有括号标注」开关使用。
/// 嵌套只取最外层；不匹配的括号原样保留。
fn all_bracket_spans(s: &str) -> Vec<(usize, usize)> {
    const PAIRS: &[(char, char)] = &[
        ('(', ')'),
        ('（', '）'),
        ('[', ']'),
        ('【', '】'),
        ('「', '」'),
        ('『', '』'),
        ('《', '》'),
    ];
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < s.len() {
        let Some(c) = s[i..].chars().next() else {
            break;
        };
        if let Some(&(open, close)) = PAIRS.iter().find(|&&(o, _)| o == c) {
            let content_start = i + open.len_utf8();
            if let Some(rel) = s[content_start..].find(close) {
                let end = content_start + rel + close.len_utf8();
                out.push((i, end));
                i = end;
                continue;
            }
            i = content_start;
            continue;
        }
        i += c.len_utf8();
    }
    out
}

/// 隐藏所有括号内的标注内容（批次 1「括号类符号隐藏」开关）。
///
/// 例：`你好（Yeah）[注]` ⇒ `你好`。与 [`strip_annotations`] 不同，这里不做
/// 「译文带括号就整行保留」的例外——用户显式打开这个开关时，就是要隐藏所有
/// 括号内容。
pub fn strip_all_bracket_annotations(text: &str) -> StripResult {
    let spans = all_bracket_spans(text);
    if spans.is_empty() {
        return StripResult {
            text: text.to_string(),
            removed: 0,
        };
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut removed = 0usize;
    for (a, b) in spans {
        out.push_str(&text[cursor..a]);
        removed += 1;
        cursor = b;
    }
    out.push_str(&text[cursor..]);
    StripResult {
        text: collapse_spaces(&out),
        removed,
    }
}

/// 渲染层使用的显示文本净化。
///
/// - `hide_bracket` 优先：隐藏所有括号内标注；
/// - 否则 `hide_kana`：只隐藏纯假名括号注音（既有行为，译文带括号时保留）；
/// - 两者都关：原样返回。
pub fn filter_display_text(text: &str, translation: Option<&str>, hide_kana: bool, hide_bracket: bool) -> String {
    if hide_bracket {
        strip_all_bracket_annotations(text).text
    } else if hide_kana {
        strip_annotations(text, translation).text
    } else {
        text.to_string()
    }
}

/// 把连续空白压成一个空格并去首尾空白（只处理 ASCII 空格与全角空格）。
fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = false;
    for c in s.chars() {
        if c == ' ' || c == '\u{3000}' {
            if !last_space {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(c);
            last_space = false;
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- L1：第二行来源选择 ----

    #[test]
    fn default_order_is_next_then_translation_then_romanization() {
        let o = SecondaryOrder::default();
        let v: Vec<_> = o.iter().collect();
        assert_eq!(
            v,
            vec![
                SecondarySource::NextLine,
                SecondarySource::Translation,
                SecondarySource::Romanization
            ]
        );
    }

    /// 默认顺序下，有下一句就选下一句（即使也有翻译）。
    #[test]
    fn next_line_wins_by_default() {
        let v = LineVariants {
            current: Some("当前".into()),
            next: Some("下一句".into()),
            translation: Some("译文".into()),
            romanization: Some("romaji".into()),
        };
        let (src, text) = select_secondary(&v, &SecondaryOrder::default()).unwrap();
        assert_eq!(src, SecondarySource::NextLine);
        assert_eq!(text, "下一句");
    }

    /// **AC-L1 的核心**：没有下一句时回退到翻译，**不出现空白第二行**。
    #[test]
    fn falls_back_to_translation_when_no_next_line() {
        let v = LineVariants {
            current: Some("当前".into()),
            next: None,
            translation: Some("译文".into()),
            romanization: Some("romaji".into()),
        };
        let (src, text) = select_secondary(&v, &SecondaryOrder::default()).unwrap();
        assert_eq!(src, SecondarySource::Translation);
        assert_eq!(text, "译文");
    }

    /// 下一句是空字符串时也视为「没有内容」，要回退。
    #[test]
    fn empty_string_counts_as_absent() {
        let v = LineVariants {
            current: Some("当前".into()),
            next: Some("   ".into()),
            translation: Some("译文".into()),
            romanization: None,
        };
        let (src, _) = select_secondary(&v, &SecondaryOrder::default()).unwrap();
        assert_eq!(src, SecondarySource::Translation, "纯空白的下一句应被跳过");
    }

    // ---- v0.4：第二行按语言选（§4.1 第 20/21 条）----

    /// 日文歌：第二行优先翻译（用户 m03299「外语歌第二行显示中文翻译」）。
    #[test]
    fn japanese_song_prefers_translation() {
        let order = SecondaryOrder::for_text("夜に駆ける");
        let v = LineVariants {
            current: Some("当前行".into()),
            next: Some("下一句".into()),
            translation: Some("向着夜晚奔跑".into()),
            romanization: None,
        };
        let (src, text) = select_secondary(&v, &order).unwrap();
        assert_eq!(src, SecondarySource::Translation);
        assert_eq!(text, "向着夜晚奔跑");
    }

    /// 中文歌即使有翻译字段，第二行仍是**下一句**。
    ///
    /// # 为什么这条要单独钉
    ///
    /// 实测一部分中文歌的 `tlyric` 是同一句的英文意译。若第二行取翻译，
    /// 用户看到的是「中文歌词下面配英文」，而他要的是下一句中文。
    #[test]
    fn chinese_song_prefers_next_line_even_with_translation() {
        let order = SecondaryOrder::for_text("我在这座城市里");
        let v = LineVariants {
            current: Some("当前行".into()),
            next: Some("下一句".into()),
            translation: Some("an english paraphrase".into()),
            romanization: None,
        };
        let (src, text) = select_secondary(&v, &order).unwrap();
        assert_eq!(src, SecondarySource::NextLine, "中文歌不该优先翻译");
        assert_eq!(text, "下一句");
    }

    /// 西文歌（拉丁字母、无 CJK）也优先翻译。
    #[test]
    fn latin_song_prefers_translation() {
        let order = SecondaryOrder::for_text("We were young");
        let v = LineVariants {
            current: Some("当前行".into()),
            next: Some("next line".into()),
            translation: Some("我们曾年轻".into()),
            romanization: None,
        };
        let (src, _) = select_secondary(&v, &order).unwrap();
        assert_eq!(src, SecondarySource::Translation);
    }

    /// **西里尔文（俄语）也是外语** —— 真机缺陷修复。
    ///
    /// 用户 2026-12-11 真机报：《МАГНИТОЛА》的下一行没显示翻译。
    /// 源站实测**有 34/35 行译文**，所以不是没数据 —— 是旧判据只认拉丁字母
    /// （`is_ascii_alphabetic() || U+00C0..U+024F`），西里尔文（U+0400..U+04FF）
    /// 完全不在内，于是被判成「中文歌」走了下一句优先。
    #[test]
    fn cyrillic_song_prefers_translation() {
        for text in ["Магнитола", "ДЕТИ RAVE", "Как дела"] {
            let order = SecondaryOrder::for_text(text);
            let v = LineVariants {
                current: Some(text.into()),
                next: Some("следующая строка".into()),
                translation: Some("录音机".into()),
                romanization: None,
            };
            let (src, picked) = select_secondary(&v, &order).unwrap();
            assert_eq!(
                src,
                SecondarySource::Translation,
                "{text:?} 是俄语，下一行必须优先翻译（实际选了 {src:?} → {picked:?}）"
            );
        }
    }

    /// 其它非拉丁、非 CJK 的文字体系同样算外语（希腊 / 谚文 / 阿拉伯）。
    #[test]
    fn non_latin_foreign_scripts_prefer_translation() {
        for text in ["Αγάπη μου", "사랑합니다", "مرحبا"] {
            let order = SecondaryOrder::for_text(text);
            let v = LineVariants {
                current: Some(text.into()),
                next: Some("next".into()),
                translation: Some("翻译".into()),
                romanization: None,
            };
            let (src, _) = select_secondary(&v, &order).unwrap();
            assert_eq!(src, SecondarySource::Translation, "{text:?} 应判为外语");
        }
    }

    /// 中英混排的一行（含 CJK 汉字 + 拉丁字母）按**中文**处理。
    ///
    /// 判据是「含 CJK 汉字 ⇒ 不是外语」：`I love 你` 这种句子主体仍是中文，
    /// 用户不需要它的翻译。
    #[test]
    fn mixed_line_with_cjk_counts_as_chinese() {
        let order = SecondaryOrder::for_text("I love 你");
        let v = LineVariants {
            current: Some("当前行".into()),
            next: Some("下一句".into()),
            translation: Some("我爱你的翻译".into()),
            romanization: None,
        };
        let (src, _) = select_secondary(&v, &order).unwrap();
        assert_eq!(src, SecondarySource::NextLine);
    }

    /// 外语歌没有翻译时回退到音译，再没有才回退下一句。
    #[test]
    fn foreign_song_falls_back_when_no_translation() {
        let order = SecondaryOrder::for_text("さようなら");
        // 只有音译
        let v = LineVariants {
            current: Some("当前行".into()),
            next: Some("下一句".into()),
            translation: None,
            romanization: Some("sayounara".into()),
        };
        assert_eq!(select_secondary(&v, &order).unwrap().0, SecondarySource::Romanization);
        // 什么都没有
        let v = LineVariants {
            current: Some("当前行".into()),
            next: Some("下一句".into()),
            translation: None,
            romanization: None,
        };
        assert_eq!(
            select_secondary(&v, &order).unwrap().0,
            SecondarySource::NextLine,
            "三个都缺时必须仍给出下一句，而不是 None"
        );
    }

    /// 空行按中文处理（取下一句）—— 空行没有语言可言，退回默认顺序最安全。
    #[test]
    fn empty_line_uses_next_line_order() {
        let order = SecondaryOrder::for_text("");
        let v = LineVariants {
            current: Some("当前行".into()),
            next: Some("下一句".into()),
            translation: Some("译".into()),
            romanization: None,
        };
        assert_eq!(select_secondary(&v, &order).unwrap().0, SecondarySource::NextLine);
    }

    /// **AC-L2**：只有音译有内容时回退到音译。
    #[test]
    fn falls_back_to_romanization() {
        let v = LineVariants {
            current: Some("当前".into()),
            next: None,
            translation: None,
            romanization: Some("romaji".into()),
        };
        let (src, text) = select_secondary(&v, &SecondaryOrder::default()).unwrap();
        assert_eq!(src, SecondarySource::Romanization);
        assert_eq!(text, "romaji");
    }

    /// 全部来源都没有内容 ⇒ `None`（界面只显示当前行，不留空白行）。
    #[test]
    fn all_absent_returns_none() {
        let v = LineVariants {
            current: Some("当前".into()),
            ..Default::default()
        };
        assert!(select_secondary(&v, &SecondaryOrder::default()).is_none());
    }

    /// 顺序可配置：把翻译放第一位就优先翻译。
    #[test]
    fn custom_order_is_respected() {
        let v = LineVariants {
            current: Some("当前".into()),
            next: Some("下一句".into()),
            translation: Some("译文".into()),
            romanization: None,
        };
        let order = SecondaryOrder::new(&[SecondarySource::Translation, SecondarySource::NextLine]);
        let (src, text) = select_secondary(&v, &order).unwrap();
        assert_eq!(src, SecondarySource::Translation);
        assert_eq!(text, "译文");
    }

    /// 顺序配置容许残缺：只给一个也能补全成三项。
    #[test]
    fn partial_order_is_completed() {
        let o = SecondaryOrder::new(&[SecondarySource::Romanization]);
        let v: Vec<_> = o.iter().collect();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], SecondarySource::Romanization);
        assert!(v.contains(&SecondarySource::NextLine));
        assert!(v.contains(&SecondarySource::Translation));
    }

    /// 重复项被去重。
    #[test]
    fn duplicate_order_entries_are_deduped() {
        let o = SecondaryOrder::new(&[
            SecondarySource::Translation,
            SecondarySource::Translation,
            SecondarySource::Translation,
        ]);
        let v: Vec<_> = o.iter().collect();
        assert_eq!(v.len(), 3);
        assert_eq!(v.iter().filter(|&&s| s == SecondarySource::Translation).count(), 1);
    }

    // ---- L4：假名判定 ----

    #[test]
    fn kana_detection_covers_the_spec_ranges() {
        assert!(is_kana('あ')); // U+3042 平假名
        assert!(is_kana('ア')); // U+30A2 片假名
        assert!(is_kana('ㇰ')); // U+31F0 片假名扩展
        assert!(!is_kana('漢'));
        assert!(!is_kana('a'));
        assert!(!is_kana('1'));
    }

    #[test]
    fn cjk_detection() {
        assert!(is_cjk('漢'));
        assert!(is_cjk('一'));
        assert!(!is_cjk('あ'));
        assert!(!is_cjk('a'));
    }

    #[test]
    fn contains_kana_works_on_sentences() {
        assert!(contains_kana("きゅん"));
        assert!(contains_kana("君のことが好き"));
        assert!(!contains_kana("纯粹中文"));
        assert!(!contains_kana("pure ascii"));
    }

    // ---- L4：括号解析 ----

    #[test]
    fn finds_full_width_and_half_width_brackets() {
        let spans = bracket_spans("这是（全角）和(半角)的测试");
        assert_eq!(spans.len(), 2);
        assert!(spans[0].2, "第一个是全角");
        assert!(!spans[1].2, "第二个是半角");
    }

    #[test]
    fn extracts_bracket_contents() {
        let c = bracket_contents("（きゅん）与(ドキドキ)");
        assert_eq!(c, vec!["きゅん", "ドキドキ"]);
    }

    #[test]
    fn unmatched_bracket_is_ignored() {
        assert!(bracket_spans("没有右括号（的一半").is_empty());
    }

    // ---- L4：标注判定 ----

    #[test]
    fn pure_kana_is_annotation() {
        assert!(is_kana_annotation("きゅん"));
        assert!(is_kana_annotation("ドキドキ"));
        assert!(is_kana_annotation("！ドキ"));
        assert!(is_kana_annotation("ふぅ…"));
    }

    #[test]
    fn kanji_or_latin_is_not_annotation() {
        assert!(!is_kana_annotation("心跳~"));
        assert!(!is_kana_annotation("Yeah!"));
        assert!(!is_kana_annotation("123"));
    }

    /// 纯标点（没有假名）**不是**假名标注 —— 不能误删。
    #[test]
    fn pure_punctuation_is_not_kana_annotation() {
        assert!(!is_kana_annotation("！"));
        assert!(!is_kana_annotation("…"));
        assert!(!is_kana_annotation(""));
    }

    // ---- L4：过滤 ----

    #[test]
    fn strips_kana_annotation() {
        let r = strip_annotations("君のことが好き（きゅん）", None);
        assert_eq!(r.text, "君のことが好き");
        assert_eq!(r.removed, 1);
    }

    #[test]
    fn strips_multiple_annotations() {
        let r = strip_annotations("あ（ふぅ）い（ドキ）う", None);
        // 括号紧贴字符时删掉后不留下空格（原文本来就没有空格）
        assert_eq!(r.text, "あいう");
        assert_eq!(r.removed, 2);
    }

    /// 非假名的括号内容要保留（那是歌词本身）。
    #[test]
    fn keeps_non_kana_brackets() {
        let r = strip_annotations("这是（心跳~）的声音", None);
        assert_eq!(r.text, "这是（心跳~）的声音");
        assert_eq!(r.removed, 0);
    }

    /// **规则 2 的例外（需求点名要单测）**：
    /// 译文行自身带括号内容 ⇒ 主行整行保留，不删那个括号。
    ///
    /// 需求原文：「若译文行自身带括号内容（如『！（キュン）』对『！（心跳~）』），
    /// 则整行保留——因为那是唱出来的人声而非标注音」。
    #[test]
    fn keeps_brackets_when_translation_also_has_them() {
        let main = "！（キュン）";
        let trans = "！（心跳~）";
        let r = strip_annotations(main, Some(trans));
        assert_eq!(r.text, main, "译文也带括号时，主行必须整行保留");
        assert_eq!(r.removed, 0);
    }

    /// 译文有括号但主行没有：主行原样（没什么可删的）。
    #[test]
    fn translation_brackets_without_main_brackets() {
        let r = strip_annotations("普通歌词", Some("（注）"));
        assert_eq!(r.text, "普通歌词");
        assert_eq!(r.removed, 0);
    }

    /// 译文**没有**括号时，主行的假名标注要正常删掉（确认例外不会误伤正常路径）。
    #[test]
    fn strips_when_translation_has_no_brackets() {
        let r = strip_annotations("好き（ドキ）", Some("喜欢"));
        assert_eq!(r.text, "好き");
        assert_eq!(r.removed, 1);
    }

    /// 空文本与无括号文本都要安全。
    #[test]
    fn handles_empty_and_plain_text() {
        assert_eq!(strip_annotations("", None).text, "");
        assert_eq!(strip_annotations("no brackets", None).removed, 0);
        assert_eq!(strip_annotations("纯中文", Some("")).text, "纯中文");
    }

    /// 删掉标注后不应留下多余空格。
    #[test]
    fn collapses_whitespace_after_removal() {
        let r = strip_annotations("前  （きゅん）  后", None);
        assert_eq!(r.text, "前 后");
    }

    /// **AC-L4 的「时间轴不受影响」**：本函数只处理文本，
    /// 时间片由调用方（`Lyrics`）保留。这里验证「删文本不产生额外行」。
    #[test]
    fn stripping_does_not_add_lines() {
        let r = strip_annotations("あ（きゅん）", None);
        assert!(!r.text.contains('\n'), "删标注不能引入换行");
    }

    // ---- 批次 1：假名/括号隐藏开关 ----

    #[test]
    fn hide_kana_toggle_can_be_disabled() {
        let raw = "君のことが好き（きゅん）";
        assert_eq!(filter_display_text(raw, None, true, false), "君のことが好き");
        assert_eq!(
            filter_display_text(raw, None, false, false),
            raw,
            "关掉开关必须保留注音"
        );
    }

    #[test]
    fn hide_all_bracket_annotations_removes_round_and_square_annotations() {
        assert_eq!(strip_all_bracket_annotations("你好（Yeah）[注]【え】").text, "你好");
        assert_eq!(
            filter_display_text("你好（Yeah）[注]", Some("你好（Yeah）"), true, true),
            "你好",
            "隐藏所有括号时，译文带括号也不能阻止主行隐藏"
        );
        // 默认关闭时保持既有观感：非假名括号不删。
        assert_eq!(
            filter_display_text("这是（心跳~）的声音", None, true, false),
            "这是（心跳~）的声音"
        );
    }
}
