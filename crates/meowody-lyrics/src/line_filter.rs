// SPDX-License-Identifier: GPL-3.0-only
// 歌词升级 L4：词表扩展、头尾信息行推断与版权/瞬态判定复用/改编自 af-desktop/AF-Desktop
// commit 4551aff 的 crates/af-lyrics/src/content.rs（GPL-3.0-only）；既有 40 词表、50% 署名保护
// 与逐行诊断报告保留。
//! 歌词文本行的识别与过滤（批次 1）。
//!
//! 全部是**纯函数**：不访问网络、不依赖 UI、不猜时间。输入是去掉了时间戳的
//! 一行文本（`Line::text`），输出是「保留 / 过滤」的逐行判定。
//!
//! # 判据只有一个：关键词 + 分隔符
//!
//! 署名行不能靠「在开头 / 在结尾 / 歌有多长」来猜 —— 实测有歌把署名写在开头，
//! 也有歌写在尾部。所以这里只认「关键词后面跟着分隔符」：
//! `作词 : 张三`、`OP：xxx`、`Lyrics by: John`、`（编曲 | 李四）`。
//! 没有分隔符的「制作回忆」「演唱会开始」一律当正文保留。
//!
//! # 歌手名的用途（防误删）
//!
//! 元数据里的歌手名只在**放宽匹配**时收紧：候选行包含当前歌手名、
//! 且关键词不在行首时，不删。行首就是「关键词 + 分隔符」的强署名仍然删除
//! （例如 `作词：周杰伦` 即使周杰伦是歌手也确实是署名）。
//!
//! # 保护比例
//!
//! 若可识别署名超过**非空行数**的一半，**整首不删署名**（`ratio_protected`）；
//! 恰好一半仍过滤（间奏空行不计入分母）。这是边界口径，测试钉死。
//!
//! # 与 AF `content.rs` 词表的关系（L4）
//!
//! 除本文件既有的中文署名表 / 缩写 / 英文短语外，还复用
//! [`crate::af_lyrics::content`] 的信息行（170+ 中英词）、版权声明、腾讯翻译权、
//! `Lyrics:` 等署名标记与瞬态/占位词表；命中原因在 [`LineDecisionKind`] 里区分
//! （`FilteredCredit` / `FilteredInfoLine` / `FilteredCopyright` / `FilteredTransient`）。
//! 头尾连续信息行推断来自 AF 的 `check_info_lines`，但只对与当前元数据标题/歌手
//! 沾边的非信息行生效，避免把短歌首句正文误当标题删掉。

use crate::af_lyrics::content::{
    InfoLineKind, infer_info_lines, info_line_kind, info_line_starts_strong, is_placeholder_marker, is_transient_marker,
};
use crate::lrc::{Line, Lyrics};

/// 短行「包含判定」的最大字符数（AF 的 `MaximumContainedMarkerLength = 24`）。
pub const SHORT_LINE_MAX_CHARS: usize = 24;

/// 可能被误认为署名的中文关键词。
///
/// 单字「词」「曲」也收录，但**仍必须跟分隔符**：`词：张三`/`曲：李四` 是网易云
/// 常见署名；`曲终人散`/`词不达意` 没有分隔符，不会被误删。
/// 这是我们自己维护的保守词表，不依赖位置。
const CHINESE_CREDIT_KEYWORDS: &[&str] = &[
    // 著作权署名
    "词曲",
    "作词",
    "作曲",
    "词",
    "曲",
    "编曲",
    "编配",
    "乐谱",
    // 制作与演奏
    "制作人",
    "制作",
    "监制",
    "出品",
    "发行",
    "企划",
    "统筹",
    "吉他",
    "键盘",
    "贝斯",
    "鼓",
    "弦乐",
    "管乐",
    "打击乐",
    "和声",
    "合成器",
    "编程",
    "指挥",
    "演唱",
    "原唱",
    "翻唱",
    // 录音与后期
    "混音",
    "母带",
    "录音",
    "缩混",
    "后期",
    // 视觉与版权
    "设计",
    "摄影",
    "剪辑",
    "海报",
    "封面",
    "版权",
];

/// 缩写类署名：只接受「关键词 + 分隔符」，大小写不敏感。
const ABBREV_CREDIT_KEYWORDS: &[&str] = &["isrc", "op", "sp", "mv"];

/// 英文署名短语（大小写不敏感）。
const ENGLISH_CREDIT_KEYWORDS: &[&str] = &["lyrics by", "written by", "composed by", "arranged by"];

/// 占位文本标记（短行包含判定；纯音乐提示行单独保留）。
const PLACEHOLDER_MARKERS: &[&str] = &[
    "暂无歌词",
    "暫無歌詞",
    "歌词制作中",
    "歌詞製作中",
    "歌词加载中",
    "歌詞載入中",
    "instrumental",
];

/// 瞬态提示标记（歌词加载中/歌词制作中）：单独给出 `FilteredTransient` 原因。
///
/// 它们仍留在 [`PLACEHOLDER_MARKERS`] 里，保证 `is_placeholder_line` 的既有口径不变；
/// 判定顺序上瞬态先于占位，所以诊断里看到的是更具体的原因。
const TRANSIENT_MARKERS: &[&str] = &["歌词加载中", "歌詞載入中", "歌词制作中", "歌詞製作中"];

/// 过滤选项（由配置 + 请求元数据构造）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineFilterOptions {
    /// 是否执行署名过滤（总开关）。
    pub filter_credits: bool,
    /// 是否过滤占位文本。
    pub filter_placeholders: bool,
    /// 元数据中的歌手名（用于放宽匹配时防误删）。
    pub artist: String,
    /// 元数据中的歌曲标题（用于识别开头的「标题 - 歌手」信息行）。
    pub title: String,
}

impl Default for LineFilterOptions {
    fn default() -> Self {
        Self {
            filter_credits: true,
            filter_placeholders: true,
            artist: String::new(),
            title: String::new(),
        }
    }
}

impl LineFilterOptions {
    /// 用配置开关与艺术家构造。
    pub fn new(filter_credits: bool, filter_placeholders: bool, artist: &str) -> Self {
        Self {
            filter_credits,
            filter_placeholders,
            artist: artist.trim().to_string(),
            title: String::new(),
        }
    }

    /// 补上当前歌曲标题（用于过滤 `歌名 - 歌手` 信息头行）。
    pub fn with_title(mut self, title: &str) -> Self {
        self.title = title.trim().to_string();
        self
    }
}

/// 一行文本的判定结果类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineDecisionKind {
    /// 保留（普通正文 / 空行 / 关闭过滤后的署名或占位）。
    Kept,
    /// 纯音乐提示行保留。
    KeptInstrumentalPrompt,
    /// 因署名超过一半而整首保留。
    KeptByRatioProtection,
    /// 过滤：歌名 - 歌手信息头行。
    FilteredHeader,
    /// 过滤：署名。
    FilteredCredit,
    /// 过滤：AF 词表命中的信息行（制作人员/录音/演奏/致谢等）。
    FilteredInfoLine,
    /// 过滤：版权声明（未经许可不得使用、腾讯享有翻译权等）。
    FilteredCopyright,
    /// 过滤：瞬态提示（歌词加载中 / 歌词制作中）。
    FilteredTransient,
    /// 过滤：占位文本。
    FilteredPlaceholder,
}

impl LineDecisionKind {
    /// 是否最终保留在歌词正文里。
    pub const fn kept(self) -> bool {
        matches!(
            self,
            Self::Kept | Self::KeptInstrumentalPrompt | Self::KeptByRatioProtection
        )
    }

    /// 诊断页使用的中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Kept => "保留",
            Self::KeptInstrumentalPrompt => "保留:纯音乐提示",
            Self::KeptByRatioProtection => "保留:署名保护",
            Self::FilteredHeader => "过滤:标题头",
            Self::FilteredCredit => "过滤:署名",
            Self::FilteredInfoLine => "过滤:信息行",
            Self::FilteredCopyright => "过滤:版权声明",
            Self::FilteredTransient => "过滤:瞬态提示",
            Self::FilteredPlaceholder => "过滤:占位",
        }
    }
}

/// 单独一行的判定（诊断用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineDecision {
    /// 该行在原歌词里的开始时间（毫秒），诊断显示用。
    pub start_ms: u64,
    /// 原文本（过滤前的文本，诊断仍能看到它）。
    pub text: String,
    /// 判定结果。
    pub kind: LineDecisionKind,
}

impl LineDecision {
    /// 诊断里的一行可读文本。
    pub fn diagnostic_label(&self) -> String {
        format!(
            "[{}] {:02}:{:02}.{:03} {}",
            self.kind.label(),
            self.start_ms / 60_000,
            (self.start_ms / 1000) % 60,
            self.start_ms % 1000,
            self.text
        )
    }
}

/// 一次过滤的完整报告。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineFilterReport {
    /// 逐行判定（按原始顺序，包含被删除的行）。
    pub decisions: Vec<LineDecision>,
    /// 被过滤的署名行数。
    pub filtered_credits: usize,
    /// 被过滤的信息行数（AF 词表命中的制作/演奏/致谢等信息行）。
    pub filtered_info_lines: usize,
    /// 被过滤的版权声明行数。
    pub filtered_copyrights: usize,
    /// 被过滤的瞬态提示行数。
    pub filtered_transients: usize,
    /// 被过滤的占位行数。
    pub filtered_placeholders: usize,
    /// 被过滤的「歌名 - 歌手」信息头行数。
    pub filtered_headers: usize,
    /// 是否触发了「署名超过一半 → 整首不过滤」保护。
    pub ratio_protected: bool,
}

impl LineFilterReport {
    /// 是否真的删掉了任何行。
    #[cfg(test)]
    pub fn removed_any(&self) -> bool {
        self.filtered_credits > 0
            || self.filtered_info_lines > 0
            || self.filtered_copyrights > 0
            || self.filtered_transients > 0
            || self.filtered_placeholders > 0
            || self.filtered_headers > 0
    }
}

/// 去掉整行最外层的括号（`[]` `()` `（）` `【】` `「」` `『』`）。
///
/// 只去掉「整行都被一对括号包住」的情况：`（作词：张三）` ⇒ `作词：张三`；
/// `我（爱）你` 不会被拆，因为首尾不是一对包住整行的括号。
fn trim_wrapping_brackets(text: &str) -> &str {
    let mut s = text.trim();
    loop {
        let Some(inner) = strip_one_wrapper(s) else {
            return s;
        };
        s = inner.trim();
    }
}

fn strip_one_wrapper(s: &str) -> Option<&str> {
    const PAIRS: &[(char, char)] = &[
        ('(', ')'),
        ('（', '）'),
        ('[', ']'),
        ('【', '】'),
        ('「', '」'),
        ('『', '』'),
        ('《', '》'),
    ];
    let first = s.chars().next()?;
    let last = s.chars().next_back()?;
    for &(open, close) in PAIRS {
        if first == open && last == close && s.len() >= open.len_utf8() + close.len_utf8() {
            return Some(&s[open.len_utf8()..s.len() - close.len_utf8()]);
        }
    }
    None
}

/// 关键词后面的分隔符：全角/半角冒号、竖线、破折号。
///
/// 不把 `/` 当分隔符：它在署名行里常用来分隔两名作者（`作词 : 张三 / 作曲 : 李四`），
/// 若把 `作词/张三` 也认成署名会扩大误杀面。
fn is_credit_separator(c: char) -> bool {
    matches!(c, ':' | '：' | '|' | '｜' | '-' | '–' | '—')
}

/// 关键词后是否有内容（用于英文 `by` 后的空格分隔）。
///
/// `Lyrics by John Doe` 里 `by` 后面没有冒号，是空格分隔。为了不把
/// `Written by the wind` 这种歌词误删，只有后续首字符像名字（大写字母 /
/// 汉字 / 引号）时才算。严格的冒号 / 竖线格式不走过这个限制。
fn looks_like_credit_value(rest: &str) -> bool {
    let r = rest.trim_start();
    let Some(first) = r.chars().next() else {
        return false;
    };
    first.is_uppercase() || crate::multilingual::is_cjk(first) || matches!(first, '「' | '『' | '"' | '\'' | '“' | '‘')
}

/// 在 `text[start..]` 里，关键词之后是否跟着分隔符（或英文 `by` 后的名字）。
fn has_separator_after(after: &str, allow_space_delimiter: bool) -> bool {
    let trimmed = after.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if is_credit_separator(first) {
        return true;
    }
    allow_space_delimiter
        && (after.starts_with(char::is_whitespace) || after.is_empty())
        && looks_like_credit_value(after)
}

/// 英文 / 缩写关键词的匹配结果：是否存在匹配、是否有行首强匹配。
fn scan_ascii_credit(text: &str, keywords: &[&str], allow_space_delimiter: bool) -> (bool, bool) {
    let lower = text.to_ascii_lowercase();
    let mut any = false;
    let mut strict_start = false;
    for kw in keywords {
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(kw) {
            let start = from + rel;
            let end = start + kw.len();
            from = end;
            // 左边不能是字母或数字（避免在 `Open` / `mvp` 里误命中 `op` / `mv`）。
            let prev_is_ascii_alnum = lower[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            if prev_is_ascii_alnum {
                continue;
            }
            let after = &text[end..];
            if has_separator_after(after, allow_space_delimiter) {
                any = true;
                if start == 0 {
                    strict_start = true;
                }
            }
        }
    }
    (any, strict_start)
}

/// 中文关键词的匹配结果（关键词后跟随分隔符）。
fn scan_chinese_credit(text: &str) -> (bool, bool) {
    let mut any = false;
    let mut strict_start = false;
    for kw in CHINESE_CREDIT_KEYWORDS {
        let mut from = 0usize;
        while let Some(rel) = text[from..].find(kw) {
            let start = from + rel;
            let end = start + kw.len();
            from = end;
            let after = &text[end..];
            let trimmed = after.trim_start();
            if trimmed.starts_with(is_credit_separator) {
                any = true;
                if start == 0 {
                    strict_start = true;
                }
            }
        }
    }
    (any, strict_start)
}

/// 是否是制作人员/版权署名行。
pub fn is_credit_line(text: &str) -> bool {
    is_credit_line_with_artist(text, None)
}

/// 既有的 40 词表 + 缩写 + 英文短语署名匹配。
fn meowody_credit_match(text: &str, artist: Option<&str>) -> bool {
    let trimmed = trim_wrapping_brackets(text);
    if trimmed.is_empty() {
        return false;
    }
    let (cn_any, cn_strict) = scan_chinese_credit(trimmed);
    let (abbr_any, abbr_strict) = scan_ascii_credit(trimmed, ABBREV_CREDIT_KEYWORDS, false);
    let (en_any, en_strict) = scan_ascii_credit(trimmed, ENGLISH_CREDIT_KEYWORDS, true);
    let any = cn_any || abbr_any || en_any;
    if !any {
        return false;
    }
    let strict_start = cn_strict || abbr_strict || en_strict;
    if strict_start {
        return true;
    }
    // 弱匹配（关键词在行中）：若这一行包含当前歌手名，提高删除门槛 —— 保留。
    let artist = artist.map(str::trim).filter(|a| !a.is_empty());
    if let Some(a) = artist {
        let lower = trimmed.to_ascii_lowercase();
        let artist_lower = a.to_ascii_lowercase();
        if lower.contains(&artist_lower) {
            return false;
        }
    }
    true
}

/// 元数据标题/歌手转成可选项（空白串视作没有）。
fn meta_title(title: &str) -> Option<&str> {
    let t = title.trim();
    (!t.is_empty()).then_some(t)
}

fn meta_artist(artist: &str) -> Option<&str> {
    let a = artist.trim();
    (!a.is_empty()).then_some(a)
}

/// 用 AF `content.rs` 的信息行词表判定并给出原因，同时沿用 Meowody 的歌手名防误删：
///
/// - 版权/翻译权声明直接命中（不属于歌手署名弱匹配）；
/// - 其余信息行若行内出现当前歌手名、且不是行首强匹配（`翻译：张三`），保守保留。
fn af_info_match(text: &str, title: &str, artist: &str) -> Option<InfoLineKind> {
    let kind = info_line_kind(text, meta_title(title), meta_artist(artist))?;
    if matches!(kind, InfoLineKind::Copyright | InfoLineKind::TencentClaim) {
        return Some(kind);
    }
    if let Some(a) = meta_artist(artist) {
        let lower = text.to_lowercase();
        if !info_line_starts_strong(text) && lower.contains(&a.to_lowercase()) {
            return None;
        }
    }
    Some(kind)
}

/// 头尾位置推断只对「与当前元数据标题/歌手沾边」的非信息行生效。
///
/// AF 的开头成对规则会把「任意首行 + 紧随其后的信息行」整体当成标题/署名区；
/// 短歌里例如「第一句 / 吉他 : 张泽平」首句是正文，不能被连坐误删。
fn inferred_matches_metadata(text: &str, title: &str, artist: &str) -> bool {
    let lower = text.to_lowercase();
    let title = title.trim().to_lowercase();
    if !title.is_empty() && lower.contains(&title) {
        return true;
    }
    let artist = artist.trim().to_lowercase();
    if artist.is_empty() {
        return false;
    }
    if lower.contains(&artist) {
        return true;
    }
    artist
        .split(['/', '&', ',', '，', '、', ';', '；'])
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .any(|token| lower.contains(token))
}

/// 是否是署名/信息行；`artist` 非空时，对「行内出现歌手名、关键词不在行首」的
/// 弱匹配收紧（避免把带歌手名的歌词行误删）。
///
/// 判定先走 Meowody 既有词表，再复用 AF `content.rs` 的信息行/版权词表
/// （`℗ : ...`、`Lyrics: ...`、`腾讯享有翻译权`、`未经许可不得使用...` 等）。
pub fn is_credit_line_with_artist(text: &str, artist: Option<&str>) -> bool {
    if meowody_credit_match(text, artist) {
        return true;
    }
    af_info_match(text, "", artist.unwrap_or("")).is_some()
}

/// 信息头行里「歌名」与「歌手」之间的分隔符。
fn strip_header_separator(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let c = s.chars().next()?;
    if matches!(c, '-' | '–' | '—' | '：' | ':' | '|' | '｜' | '/' | '·' | '•') {
        Some(s[c.len_utf8()..].trim_start())
    } else {
        None
    }
}

/// `line` 是否形如 `first <分隔符> second`。
fn header_order(line: &str, first: &str, second: &str) -> bool {
    if first.is_empty() || second.is_empty() || !line.starts_with(first) {
        return false;
    }
    let rest = &line[first.len()..];
    let Some(rest) = strip_header_separator(rest) else {
        return false;
    };
    rest.starts_with(second)
}

/// 是否是歌词开头的「歌名 - 歌手」信息头行。
///
/// 例：`坐上火车去拉萨 - 徐千雅 (Kiya Xu)`。只认**同时包含当前元数据的标题
/// 和歌手**、且按 `标题<分隔符>歌手`（或反向）排列的行，避免误删正文里
/// 恰好出现歌名的句子。
pub fn is_metadata_header_line(text: &str, title: &str, artist: &str) -> bool {
    let title = title.trim();
    let artist = artist.trim();
    if title.is_empty() || artist.is_empty() {
        return false;
    }
    let line = trim_wrapping_brackets(text).to_lowercase();
    let title_l = title.to_lowercase();
    for token in artist
        .split(['/', '&', ',', '，', '、', ';', '；'])
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        let artist_l = token.to_lowercase();
        if header_order(&line, &title_l, &artist_l) || header_order(&line, &artist_l, &title_l) {
            return true;
        }
    }
    false
}

/// 纯音乐 / 无歌词提示行（**保留显示**，不按占位过滤）。
///
/// 用户裁决（v1.1 批次 1）：纯音乐提示行本身要显示出来；「暂无歌词」/
/// 「歌词制作中」/`instrumental` 才按占位文本过滤。
pub fn is_instrumental_prompt(text: &str) -> bool {
    let t = trim_wrapping_brackets(text);
    let t = t.trim_end_matches(['。', '.', '!', '！']).trim();
    matches!(
        t,
        "纯音乐，请欣赏"
            | "纯音乐, 请欣赏"
            | "纯音乐,请欣赏"
            | "纯音乐请欣赏"
            | "純音樂，請欣賞"
            | "此歌曲为没有填词的纯音乐，请您欣赏"
            | "此歌曲为没有填词的纯音乐, 请您欣赏"
            | "此歌曲为没有填词的纯音乐"
            | "此歌曲為沒有填詞的純音樂"
    )
}

/// 是否是应过滤的瞬态提示行（歌词加载中/歌词制作中）。
///
/// 复用 AF `content.rs` 的归一化与标记（去空白/括号/小写、≤24 字包含判定），
/// 并保留 Meowody 既有的繁体「歌詞製作中」等写法。
pub fn is_transient_line(text: &str) -> bool {
    let trimmed = trim_wrapping_brackets(text);
    if trimmed.is_empty() || is_instrumental_prompt(trimmed) {
        return false;
    }
    if is_transient_marker(trimmed) {
        return true;
    }
    let chars = trimmed.chars().count();
    if chars <= SHORT_LINE_MAX_CHARS {
        return TRANSIENT_MARKERS.iter().any(|marker| trimmed.contains(marker));
    }
    TRANSIENT_MARKERS
        .iter()
        .any(|marker| trimmed == *marker || trimmed.trim_end_matches(['。', '.', '!', '！']).trim() == *marker)
}

/// 是否是应过滤的占位文本。
///
/// 规则：≤ [`SHORT_LINE_MAX_CHARS`] 字的短行做「包含」判定（如
/// `[00:00.00]歌词制作中，请稍候`）；长行只做精确匹配，避免误删正文里
/// 恰好出现这些词的歌词。纯音乐提示行由 [`is_instrumental_prompt`] 保留。
pub fn is_placeholder_line(text: &str) -> bool {
    let trimmed = trim_wrapping_brackets(text);
    if trimmed.is_empty() || is_instrumental_prompt(trimmed) {
        return false;
    }
    let chars = trimmed.chars().count();
    let lower = trimmed.to_ascii_lowercase();
    if chars <= SHORT_LINE_MAX_CHARS {
        for marker in PLACEHOLDER_MARKERS {
            if lower.contains(marker) || trimmed.contains(marker) {
                return true;
            }
        }
        // AF content.rs 的占位词表（该歌曲暂无歌词 / nolyrics / lyricsunavailable 等）。
        return is_placeholder_marker(trimmed);
    }
    PLACEHOLDER_MARKERS
        .iter()
        .any(|m| lower == *m || trimmed == *m || trimmed.trim_end_matches(['。', '.', '!', '！']).trim() == *m)
        || is_placeholder_marker(trimmed)
}

/// 不考虑比例保护、也不考虑头尾位置推断时，单行按词表得到的结论。
#[cfg(test)]
fn direct_line_kind(text: &str, options: &LineFilterOptions) -> LineDecisionKind {
    if options.filter_credits && is_metadata_header_line(text, &options.title, &options.artist) {
        return LineDecisionKind::FilteredHeader;
    }
    if options.filter_credits {
        if meowody_credit_match(text, Some(&options.artist)) {
            return LineDecisionKind::FilteredCredit;
        }
        if let Some(kind) = af_info_match(text, &options.title, &options.artist) {
            return match kind {
                InfoLineKind::CreditBy => LineDecisionKind::FilteredCredit,
                InfoLineKind::Keyword => LineDecisionKind::FilteredInfoLine,
                InfoLineKind::Copyright | InfoLineKind::TencentClaim => LineDecisionKind::FilteredCopyright,
            };
        }
    }
    if options.filter_placeholders && is_transient_line(text) {
        return LineDecisionKind::FilteredTransient;
    }
    if options.filter_placeholders && is_placeholder_line(text) {
        return LineDecisionKind::FilteredPlaceholder;
    }
    if is_instrumental_prompt(text) {
        return LineDecisionKind::KeptInstrumentalPrompt;
    }
    LineDecisionKind::Kept
}

/// 判断这一行会被归为什么（不考虑比例保护；用于单元测试与诊断）。
#[cfg(test)]
pub fn classify_line(text: &str, options: &LineFilterOptions) -> LineDecisionKind {
    if text.trim().is_empty() {
        return LineDecisionKind::Kept;
    }
    direct_line_kind(text, options)
}

/// 对整首歌词执行行过滤，返回逐行诊断报告。
///
/// 读过 [`LineFilterReport::decisions`] 后，调用方能知道**被删掉的每一行是什么**。
pub fn apply_line_filters(lyrics: &mut Lyrics, options: &LineFilterOptions) -> LineFilterReport {
    let before = lyrics.lines.len();
    // 每行的直接署名/信息行原因（不含头尾位置推断）。
    let (credit_flags, af_flags): (Vec<bool>, Vec<Option<InfoLineKind>>) = if options.filter_credits {
        lyrics
            .lines
            .iter()
            .map(|l| {
                if l.is_blank() {
                    return (false, None);
                }
                let meowody = meowody_credit_match(&l.text, Some(&options.artist));
                let af = if meowody {
                    None
                } else {
                    af_info_match(&l.text, &options.title, &options.artist)
                };
                (meowody, af)
            })
            .unzip()
    } else {
        (vec![false; before], vec![None; before])
    };
    let header_flags: Vec<bool> = if options.filter_credits {
        lyrics
            .lines
            .iter()
            .map(|l| is_metadata_header_line(&l.text, &options.title, &options.artist))
            .collect()
    } else {
        vec![false; before]
    };
    // 头尾连续信息行推断：复用 AF content.rs 的 check_info_lines（与 AF 解析同源）。
    let inferred_flags: Vec<bool> = if options.filter_credits {
        let texts: Vec<&str> = lyrics.lines.iter().map(|l| l.text.as_str()).collect();
        infer_info_lines(&texts, meta_title(&options.title), meta_artist(&options.artist))
    } else {
        vec![false; before]
    };
    // 「署名类」= 既有署名 + AF 信息行/版权声明 + 头尾推断出的信息行（空行与标题头不计）。
    let credit_like: Vec<bool> = (0..before)
        .map(|i| {
            options.filter_credits
                && !lyrics.lines[i].is_blank()
                && !header_flags[i]
                && (credit_flags[i]
                    || af_flags[i].is_some()
                    || inferred_flags[i]
                        && inferred_matches_metadata(&lyrics.lines[i].text, &options.title, &options.artist))
        })
        .collect();
    let credit_count = credit_like.iter().filter(|x| **x).count();
    // 「署名超过一半 ⇒ 整首不过滤」。分母只数**非空行**：空行是间奏占位，
    // 绝不能拿来稀释署名比例（3 署名 + 3 空行若按 6 行算，会把署名全删光只剩空行）。
    // 用整数判断避免浮点边界：4 行 2 署名（恰好一半）⇒ 4 > 4 为假 ⇒ 过滤；
    // 3 署名 ⇒ 6 > 4 ⇒ 保护。
    let non_blank = lyrics.lines.iter().filter(|l| !l.is_blank()).count();
    let ratio_protected = non_blank > 0 && credit_count * 2 > non_blank;

    let mut report = LineFilterReport {
        ratio_protected,
        ..Default::default()
    };
    let mut kept: Vec<Line> = Vec::with_capacity(before);
    for (index, line) in lyrics.lines.iter().cloned().enumerate() {
        let (kind, keep) = if line.is_blank() {
            (LineDecisionKind::Kept, true)
        } else if header_flags[index] {
            report.filtered_headers += 1;
            (LineDecisionKind::FilteredHeader, false)
        } else if credit_like[index] {
            if ratio_protected {
                (LineDecisionKind::KeptByRatioProtection, true)
            } else {
                let kind = if credit_flags[index] {
                    LineDecisionKind::FilteredCredit
                } else {
                    match af_flags[index] {
                        Some(InfoLineKind::CreditBy) => LineDecisionKind::FilteredCredit,
                        Some(InfoLineKind::Copyright | InfoLineKind::TencentClaim) => {
                            LineDecisionKind::FilteredCopyright
                        }
                        Some(InfoLineKind::Keyword) | None => LineDecisionKind::FilteredInfoLine,
                    }
                };
                match kind {
                    LineDecisionKind::FilteredCredit => report.filtered_credits += 1,
                    LineDecisionKind::FilteredCopyright => report.filtered_copyrights += 1,
                    _ => report.filtered_info_lines += 1,
                }
                (kind, false)
            }
        } else if options.filter_placeholders && is_transient_line(&line.text) {
            report.filtered_transients += 1;
            (LineDecisionKind::FilteredTransient, false)
        } else if options.filter_placeholders && is_placeholder_line(&line.text) {
            report.filtered_placeholders += 1;
            (LineDecisionKind::FilteredPlaceholder, false)
        } else if is_instrumental_prompt(&line.text) {
            (LineDecisionKind::KeptInstrumentalPrompt, true)
        } else {
            (LineDecisionKind::Kept, true)
        };

        report.decisions.push(LineDecision {
            start_ms: line.start.as_millis() as u64,
            text: line.text.clone(),
            kind,
        });
        if keep {
            kept.push(line);
        }
    }
    lyrics.lines = kept;
    report
}

/// 只过滤署名（兼容旧 `LineFilterOptions` 的调用点）。返回是否执行了过滤。
pub fn filter_credits_only(lyrics: &mut Lyrics, artist: Option<&str>) -> bool {
    if lyrics.lines.is_empty() {
        return false;
    }
    let options = LineFilterOptions {
        filter_credits: true,
        filter_placeholders: false,
        artist: artist.unwrap_or_default().to_string(),
        title: String::new(),
    };
    let report = apply_line_filters(lyrics, &options);
    // 触发保护时整首保留；「整首只有署名」也返回 false（保护），与旧行为一致。
    if report.ratio_protected {
        return false;
    }
    // 旧行为：即使没有删任何行，只要未触发保护也返回 true（过滤成功执行）。
    true
}

/// 拼出逐行诊断文本（每行 `[保留]` / `[过滤:署名]` / `[过滤:占位]` 等）。
#[cfg(test)]
pub fn format_line_diagnostics(report: &LineFilterReport) -> String {
    let mut out = String::new();
    for d in &report.decisions {
        out.push_str(&d.diagnostic_label());
        out.push_str("\r\n");
    }
    out
}

/// 空行的时间辅助：把毫秒转成 `Duration`（单测用）。
#[cfg(test)]
pub fn ms(ms: u64) -> std::time::Duration {
    std::time::Duration::from_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keep(_text: &str) -> LineFilterOptions {
        LineFilterOptions {
            filter_credits: true,
            filter_placeholders: true,
            artist: String::new(),
            title: String::new(),
        }
    }

    #[test]
    fn chinese_credit_keywords_are_recognized() {
        for raw in [
            "作词：张三",
            "作曲 : 李四",
            "词：二娃@李军",
            "曲：二娃@李军",
            "词：",
            "曲：",
            "编曲：王五",
            "制作人 : 赵六",
            "演唱：周杰伦",
            "原唱：费玉清",
            "混音：小李",
            "版权：某某公司",
        ] {
            assert!(is_credit_line(raw), "应识别为署名：{raw}");
        }
    }

    #[test]
    fn abbreviations_are_recognized_case_insensitively() {
        for raw in ["OP : 某某", "sp：某某", "ISRC: CN-XXX", "MV：张三", "op | 某某"] {
            assert!(is_credit_line(raw), "应识别为缩写署名：{raw}");
        }
    }

    #[test]
    fn english_credit_phrases_are_recognized() {
        for raw in [
            "Lyrics by: John Doe",
            "written by Jane",
            "Composed by : Someone",
            "ARRANGED BY: Someone",
            "Lyrics by John Doe",
        ] {
            assert!(is_credit_line(raw), "应识别为英文署名：{raw}");
        }
    }

    #[test]
    fn wrapped_bracket_credit_lines_are_recognized() {
        for raw in [
            "（作词：张三）",
            "(作曲 : 李四)",
            "[编曲：王五]",
            "【演唱：周杰伦】",
            "（Lyrics by: John Doe）",
            "「Written by: Jane」",
        ] {
            assert!(is_credit_line(raw), "括号署名行应识别：{raw}");
        }
    }

    #[test]
    fn separators_include_full_width_half_width_colon_and_pipe() {
        for raw in [
            "作词: 张三",
            "作词：张三",
            "作词 | 张三",
            "作词｜张三",
            "Lyrics by: John",
            "Lyrics by｜John",
        ] {
            assert!(is_credit_line(raw), "分隔符应识别：{raw}");
        }
    }

    #[test]
    fn keyword_without_separator_is_kept() {
        for raw in ["制作回忆", "演唱会开始", "曲终人散", "词不达意", "Written by the wind"] {
            assert!(!is_credit_line(raw), "真歌词不能误删：{raw}");
        }
    }

    #[test]
    fn placeholder_lines_are_filtered_but_instrumental_prompt_is_kept() {
        for raw in [
            "暂无歌词",
            "歌词制作中",
            "instrumental",
            "（歌词制作中）",
            "暂无歌词，请稍候",
            "[Instrumental]",
        ] {
            assert!(is_placeholder_line(raw), "应过滤占位：{raw}");
        }
        for raw in [
            "纯音乐，请欣赏",
            "纯音乐, 请欣赏",
            "此歌曲为没有填词的纯音乐，请您欣赏",
            "（纯音乐，请欣赏）",
        ] {
            assert!(is_instrumental_prompt(raw), "纯音乐提示行应保留：{raw}");
            assert!(!is_placeholder_line(raw), "纯音乐提示行不能被占位过滤：{raw}");
        }
    }

    #[test]
    fn short_lines_use_contains_judgement_but_long_lines_do_not() {
        assert!(is_placeholder_line("暂无歌词，请等待一下"));
        // 超过 24 字且只是包含标记词的正文不能被删。
        let long = "这一句歌词很长很长很长很长很长很长很长很长很长 instrumental 还是正文";
        assert!(long.chars().count() > SHORT_LINE_MAX_CHARS);
        assert!(!is_placeholder_line(long), "长行不能只靠包含判定删除");
    }

    #[test]
    fn artist_name_raises_threshold_for_mid_line_matches() {
        // 行首强署名：即使是当前歌手名也确实是署名。
        assert!(is_credit_line_with_artist("作词：周杰伦", Some("周杰伦")));
        // 关键词在行中、又包含当前歌手名：保守保留。
        assert!(!is_credit_line_with_artist("周杰伦 - 作词：方文山", Some("周杰伦")));
        // 不含歌手名的行中匹配仍按关键词+分隔符识别。
        assert!(is_credit_line_with_artist("周杰伦 - 作词：方文山", Some("别人")));
    }

    #[test]
    fn options_can_disable_credit_filter_only() {
        let mut lyrics = Lyrics {
            lines: vec![
                Line {
                    start: ms(0),
                    end: ms(1000),
                    text: "作词：张三".into(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: ms(1000),
                    end: ms(3000),
                    text: "真歌词".into(),
                    words: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let options = LineFilterOptions {
            filter_credits: false,
            filter_placeholders: true,
            artist: String::new(),
            title: String::new(),
        };
        apply_line_filters(&mut lyrics, &options);
        assert_eq!(lyrics.lines.len(), 2, "关掉总开关后署名必须保留");
        assert_eq!(lyrics.lines[0].text, "作词：张三");
    }

    #[test]
    fn more_than_half_credits_protects_entire_song_but_exactly_half_filters() {
        // 恰好一半（4 行 2 署名）⇒ 过滤
        let mut exact = Lyrics {
            lines: vec![
                Line {
                    start: ms(0),
                    end: ms(1),
                    text: "作词：张三".into(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: ms(1),
                    end: ms(2),
                    text: "作曲：李四".into(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: ms(2),
                    end: ms(3),
                    text: "第一句".into(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: ms(3),
                    end: ms(4),
                    text: "第二句".into(),
                    words: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let report = apply_line_filters(&mut exact, &keep(""));
        assert_eq!(exact.lines.len(), 2, "恰好一半应过滤");
        assert!(!report.ratio_protected);

        // 超过一半（3 署名 + 1 正文）⇒ 整首不过滤
        let mut over = Lyrics {
            lines: vec![
                Line {
                    start: ms(0),
                    end: ms(1),
                    text: "作词：张三".into(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: ms(1),
                    end: ms(2),
                    text: "作曲：李四".into(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: ms(2),
                    end: ms(3),
                    text: "编曲：王五".into(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: ms(3),
                    end: ms(4),
                    text: "唯一一句".into(),
                    words: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let report = apply_line_filters(&mut over, &keep(""));
        assert_eq!(over.lines.len(), 4, "超过一半应整首保留");
        assert!(report.ratio_protected);
        assert_eq!(report.decisions[0].kind, LineDecisionKind::KeptByRatioProtection);
    }

    #[test]
    fn report_records_every_line_including_filtered_ones() {
        let mut lyrics = Lyrics {
            lines: vec![
                Line {
                    start: ms(0),
                    end: ms(1),
                    text: "作词：张三".into(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: ms(1),
                    end: ms(2),
                    text: "暂无歌词".into(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: ms(2),
                    end: ms(3),
                    text: "真歌词".into(),
                    words: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let report = apply_line_filters(&mut lyrics, &keep(""));
        assert_eq!(lyrics.lines.len(), 1);
        assert_eq!(report.decisions.len(), 3, "诊断必须包含被过滤的行");
        assert_eq!(report.decisions[0].kind, LineDecisionKind::FilteredCredit);
        assert_eq!(report.decisions[1].kind, LineDecisionKind::FilteredPlaceholder);
        assert_eq!(report.decisions[2].kind, LineDecisionKind::Kept);
        let text = format_line_diagnostics(&report);
        assert!(text.contains("[过滤:署名]"), "{text}");
        assert!(text.contains("作词：张三"), "诊断应能看到被过滤的原文");
        assert!(text.contains("[保留]"), "{text}");
    }

    /// P2-25：署名比例保护的分母只数非空行——3 条署名 + 3 个间奏空行
    /// 若把空行计入分母会得到 `6 > 6` 为假，把署名全删只剩空行。
    #[test]
    fn blank_lines_do_not_dilute_credit_ratio_protection() {
        let mut lyrics = Lyrics {
            lines: ["作词：张三", "作曲：李四", "编曲：王五", "", "", ""]
                .into_iter()
                .enumerate()
                .map(|(i, text)| Line {
                    start: ms(i as u64),
                    end: ms(i as u64 + 1),
                    text: text.into(),
                    words: None,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let report = apply_line_filters(&mut lyrics, &keep(""));
        assert!(report.ratio_protected, "3 条非空行全是署名 ⇒ 必须触发比例保护");
        assert_eq!(lyrics.lines.len(), 6, "保护生效时署名与空行全部保留");
    }

    fn lyrics_from(texts: &[&str]) -> Lyrics {
        Lyrics {
            lines: texts
                .iter()
                .enumerate()
                .map(|(i, text)| Line {
                    start: ms(i as u64),
                    end: ms(i as u64 + 1),
                    text: (*text).into(),
                    words: None,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn with_artist(artist: &str) -> LineFilterOptions {
        LineFilterOptions {
            filter_credits: true,
            filter_placeholders: true,
            artist: artist.to_string(),
            title: String::new(),
        }
    }

    /// L4：复用 AF content.rs 的信息行/版权词表，并为新词表命中的行给出逐行原因。
    #[test]
    fn af_word_list_reasons_are_reported_per_line() {
        let opts = keep("");
        for (raw, expected, label) in [
            ("℗ : Example Records", LineDecisionKind::FilteredInfoLine, "过滤:信息行"),
            ("宣发：某某公司", LineDecisionKind::FilteredInfoLine, "过滤:信息行"),
            ("翻译：外文组", LineDecisionKind::FilteredInfoLine, "过滤:信息行"),
            ("Lyrics: someone", LineDecisionKind::FilteredCredit, "过滤:署名"),
            ("腾讯享有翻译权", LineDecisionKind::FilteredCopyright, "过滤:版权声明"),
            (
                "未经许可不得使用本作品",
                LineDecisionKind::FilteredCopyright,
                "过滤:版权声明",
            ),
        ] {
            let got = classify_line(raw, &opts);
            assert_eq!(got, expected, "{raw}");
            assert_eq!(got.label(), label, "{raw}");
            assert!(!got.kept(), "被过滤的新词表行不能算保留：{raw}");
            assert!(is_credit_line(raw), "新词表应识别为署名/信息行：{raw}");
        }
        // AF 明确不把这些当信息行：不能扩大误删面。
        for raw in [
            "℗ 2024 Example Records",
            "未经许可使用本作品",
            "制作回忆",
            "Written by the wind",
        ] {
            assert_eq!(classify_line(raw, &opts), LineDecisionKind::Kept, "{raw}");
            assert!(!is_credit_line(raw), "{raw}");
        }
    }

    /// L4：瞬态提示（歌词加载中/制作中）有独立原因，同时保持占位口径兼容。
    #[test]
    fn transient_lines_get_their_own_reason_and_keep_placeholder_compat() {
        let opts = keep("");
        assert_eq!(LineDecisionKind::FilteredTransient.label(), "过滤:瞬态提示");
        assert!(!LineDecisionKind::FilteredTransient.kept());
        assert!(!LineDecisionKind::FilteredInfoLine.kept());
        assert!(!LineDecisionKind::FilteredCopyright.kept());
        for raw in [
            "歌词加载中",
            "歌词制作中",
            "（歌詞製作中）",
            "[歌词加载中，请稍候]",
            "歌詞載入中",
        ] {
            assert_eq!(classify_line(raw, &opts), LineDecisionKind::FilteredTransient, "{raw}");
            assert!(is_transient_line(raw), "{raw}");
            // 兼容口径：瞬态行仍属于占位过滤（既有调用方/测试依赖）。
            assert!(is_placeholder_line(raw), "{raw}");
        }
        // 普通占位仍归占位，并吸收 AF 的「该歌曲暂无歌词 / nolyrics」等写法。
        for raw in ["暂无歌词", "该歌曲暂无歌词", "lyrics unavailable", "nolyrics"] {
            assert_eq!(
                classify_line(raw, &opts),
                LineDecisionKind::FilteredPlaceholder,
                "{raw}"
            );
            assert!(!is_transient_line(raw), "{raw}");
        }
        // 关闭占位开关时瞬态行保留（与原占位开关语义一致）。
        let no_placeholder = LineFilterOptions {
            filter_credits: true,
            filter_placeholders: false,
            artist: String::new(),
            title: String::new(),
        };
        assert_eq!(classify_line("歌词加载中", &no_placeholder), LineDecisionKind::Kept);
        // 纯音乐提示仍保留，不被瞬态/占位误伤（含 AF 繁体写法）。
        for raw in ["纯音乐，请欣赏", "純音樂，請欣賞", "此歌曲為沒有填詞的純音樂"] {
            assert_eq!(
                classify_line(raw, &opts),
                LineDecisionKind::KeptInstrumentalPrompt,
                "{raw}"
            );
            assert!(is_instrumental_prompt(raw), "{raw}");
            assert!(!is_transient_line(raw), "{raw}");
            assert!(!is_placeholder_line(raw), "{raw}");
        }
    }

    /// L4：头尾连续信息行推断（复用 AF check_info_lines），但不会连坐误删正文首句。
    #[test]
    fn head_and_tail_info_lines_are_inferred_from_position() {
        let mut lyrics = lyrics_from(&[
            "七里香",
            "作词：方文山",
            "窗外的麻雀",
            "在电线杆上多嘴",
            "我接着写",
            "把永远爱你写进诗的结尾",
            "℗ : Example Records",
        ]);
        let options = keep("").with_title("七里香");
        let report = apply_line_filters(&mut lyrics, &options);
        assert!(!report.ratio_protected, "3 条信息行 / 7 非空行不应触发保护");
        assert_eq!(
            report.decisions[0].kind,
            LineDecisionKind::FilteredInfoLine,
            "开头歌名行由头尾推断过滤"
        );
        assert_eq!(report.decisions[1].kind, LineDecisionKind::FilteredCredit);
        assert_eq!(
            report.decisions[6].kind,
            LineDecisionKind::FilteredInfoLine,
            "尾部 ℗ 信息行应被过滤"
        );
        assert_eq!(lyrics.lines.len(), 4, "四句正文留下");
        assert_eq!(report.filtered_info_lines, 2);
        assert_eq!(report.filtered_credits, 1);

        // 没有元数据标题时，不做「首行连坐」推断：短歌首句正文必须保留。
        let mut short = lyrics_from(&["第一句", "吉他 : 张泽平"]);
        let report = apply_line_filters(&mut short, &keep(""));
        assert!(!report.ratio_protected, "1 条署名 / 2 非空行恰好一半应过滤");
        assert_eq!(
            report.decisions[0].kind,
            LineDecisionKind::Kept,
            "首句正文不能被位置推断误删"
        );
        assert_eq!(report.decisions[1].kind, LineDecisionKind::FilteredCredit);
        assert_eq!(short.lines.len(), 1);
        assert_eq!(short.lines[0].text, "第一句");

        // 元数据标题匹配首行时，哪怕只是歌名（不含歌手）也能按头部信息区过滤。
        let mut titled = lyrics_from(&["夜曲", "编曲：某某", "一群嗜血的蚂蚁", "被腐肉所吸引"]);
        let report = apply_line_filters(&mut titled, &keep("").with_title("夜曲"));
        assert_eq!(report.decisions[0].kind, LineDecisionKind::FilteredInfoLine);
        assert_eq!(report.decisions[1].kind, LineDecisionKind::FilteredCredit);
        assert_eq!(titled.lines.len(), 2);
    }

    /// L4：多歌手拆分与演讲者标签豁免（单歌手 / 多歌手 / 全角冒号）。
    #[test]
    fn multi_artist_and_speaker_labels_are_exempt() {
        // 不带元数据时，含关键词的演讲者标签确实会命中 AF 信息行词表。
        for raw in ["钢琴家：", "钢琴家:", "Mixer:", "交响乐队："] {
            assert!(is_credit_line(raw), "{raw}");
        }
        // 单歌手演讲者标签豁免（半角 / 全角冒号、冒号前带空格）。
        for raw in ["钢琴家：", "钢琴家:", "钢琴家 :", "Mixer:"] {
            let artist = if raw == "Mixer:" { "Mixer" } else { "钢琴家" };
            assert!(!is_credit_line_with_artist(raw, Some(artist)), "{raw}");
            assert_eq!(
                classify_line(raw, &with_artist(artist)),
                LineDecisionKind::Kept,
                "{raw}"
            );
        }
        // 多歌手：元数据以 `/`、`&`、`、` 等分隔时，任一歌手名都能豁免演讲者标签。
        for artist in ["阿信 / 钢琴家", "钢琴家 & 阿信", "阿信、钢琴家", "阿信,钢琴家"] {
            assert!(
                !is_credit_line_with_artist("钢琴家：", Some(artist)),
                "多歌手演讲者标签应豁免：{artist}"
            );
        }
        assert!(!is_credit_line_with_artist("交响乐队：", Some("钢琴家 / 交响乐队")));
        // 带内容的行不是纯演讲者标签：行首强匹配仍然删除。
        assert!(is_credit_line_with_artist("钢琴家：某人", Some("钢琴家")));
        assert!(is_credit_line_with_artist("翻译：阿信", Some("阿信")));
        // 行中出现歌手名、关键词不在行首的弱匹配保守保留（与既有 40 词表一致）。
        assert!(!is_credit_line_with_artist("周杰伦 - 翻译：阿信", Some("阿信")));
        assert!(is_credit_line_with_artist("周杰伦 - 翻译：阿信", Some("别人")));
    }

    /// L4：新词表参与 50% 署名保护与整首兜底；逐行计数、原因标签与诊断格式保持兼容。
    #[test]
    fn ratio_protection_and_report_counts_cover_new_word_list() {
        let mut protected = lyrics_from(&["宣发：某公司", "鸣谢：某团队", "未经许可不得使用本作品", "唯一一句"]);
        let report = apply_line_filters(&mut protected, &keep(""));
        assert!(
            report.ratio_protected,
            "3 条信息行/版权声明 / 4 非空行超过一半 ⇒ 整首兜底保留"
        );
        assert_eq!(protected.lines.len(), 4);
        for decision in &report.decisions[..3] {
            assert_eq!(decision.kind, LineDecisionKind::KeptByRatioProtection);
            assert!(decision.kind.kept());
        }
        assert_eq!(report.decisions[3].kind, LineDecisionKind::Kept);
        assert_eq!(report.filtered_info_lines, 0, "保护生效时不计数为已过滤");
        assert_eq!(report.filtered_copyrights, 0);

        let mut normal = lyrics_from(&[
            "作词：张三",
            "宣发：某公司",
            "Lyrics: someone",
            "腾讯享有翻译权",
            "歌词加载中",
            "暂无歌词",
            "第一句",
            "第二句",
            "第三句",
            "第四句",
        ]);
        let report = apply_line_filters(&mut normal, &keep(""));
        assert!(!report.ratio_protected);
        assert_eq!(normal.lines.len(), 4, "只留四句正文");
        assert_eq!(report.filtered_credits, 2, "作词 + Lyrics:");
        assert_eq!(report.filtered_info_lines, 1, "宣发");
        assert_eq!(report.filtered_copyrights, 1, "腾讯翻译权");
        assert_eq!(report.filtered_transients, 1, "歌词加载中");
        assert_eq!(report.filtered_placeholders, 1, "暂无歌词");
        assert_eq!(report.filtered_headers, 0);
        assert_eq!(report.decisions[0].kind, LineDecisionKind::FilteredCredit);
        assert_eq!(report.decisions[1].kind, LineDecisionKind::FilteredInfoLine);
        assert_eq!(report.decisions[2].kind, LineDecisionKind::FilteredCredit);
        assert_eq!(report.decisions[3].kind, LineDecisionKind::FilteredCopyright);
        assert_eq!(report.decisions[4].kind, LineDecisionKind::FilteredTransient);
        assert_eq!(report.decisions[5].kind, LineDecisionKind::FilteredPlaceholder);
        assert_eq!(report.decisions[6].kind, LineDecisionKind::Kept);
        let text = format_line_diagnostics(&report);
        for needle in [
            "[过滤:署名]",
            "[过滤:信息行]",
            "[过滤:版权声明]",
            "[过滤:瞬态提示]",
            "[过滤:占位]",
            "[保留]",
        ] {
            assert!(text.contains(needle), "缺少诊断标签 {needle}：{text}");
        }
        assert!(text.contains("腾讯享有翻译权"), "诊断必须保留原文：{text}");
        assert!(text.contains("[过滤:版权声明] 00:00.003 腾讯享有翻译权"), "{text}");
    }

    /// L4：新词表不与既有 40 词表 / 缩写 / 英文短语 / 标题头 / 占位/纯音乐口径冲突。
    #[test]
    fn new_word_list_does_not_change_legacy_filter_semantics() {
        let opts = keep("");
        for raw in [
            "作词：张三",
            "版权：某某公司",
            "Lyrics by: John Doe",
            "（作词：张三）",
            "OP : 某某",
        ] {
            assert_eq!(
                classify_line(raw, &opts),
                LineDecisionKind::FilteredCredit,
                "既有词表仍归署名：{raw}"
            );
        }
        for raw in ["制作回忆", "演唱会开始", "曲终人散", "词不达意", "Written by the wind"] {
            assert_eq!(classify_line(raw, &opts), LineDecisionKind::Kept, "{raw}");
        }
        assert_eq!(
            classify_line("[Instrumental]", &opts),
            LineDecisionKind::FilteredPlaceholder
        );
        assert_eq!(
            classify_line("纯音乐，请欣赏", &opts),
            LineDecisionKind::KeptInstrumentalPrompt
        );
        assert_eq!(classify_line("", &opts), LineDecisionKind::Kept);
        let header = LineFilterOptions {
            filter_credits: true,
            filter_placeholders: true,
            artist: "徐千雅".into(),
            title: "坐上火车去拉萨".into(),
        };
        assert_eq!(
            classify_line("坐上火车去拉萨 - 徐千雅 (Kiya Xu)", &header),
            LineDecisionKind::FilteredHeader,
            "标题头仍优先于署名/信息行"
        );
    }
}
