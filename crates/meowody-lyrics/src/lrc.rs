// SPDX-License-Identifier: GPL-3.0-only
// 歌词升级 L1：Word 数据模型（携带真实文本与起止）与 Line 的 is_background/内嵌译音容器
// 改编自 af-desktop/AF-Desktop commit 4551aff 的 crates/af-lyrics/src/lib.rs（GPL-3.0-only）；
// LRC 逐字符状态机仍源自 Lyricify-Lyrics-Helper（Apache-2.0）。
//! LRC 解析器：逐字符状态机。
//!
//! 算法移植自 `WXRIW/Lyricify-Lyrics-Helper`（Apache-2.0）的 `Parsers/LrcParser.cs`。
//! 移植的是**结构**（状态机、一行多时间戳、offset 符号约定），不是逐行翻译。
//!
//! # 为什么不写正则
//!
//! Lyricify 在原文件里的注释写明：「剥离开, 方便分支预测」。这不是文学修辞：
//! LRC 的一行可能同时含多个时间戳、属性和文本（`[00:01.00][00:02.00]歌词`），
//! 正则在这种混排上要写多组 alternation，回溯代价高且边界情况漏得快。
//! 逐字符状态机只有 7 个状态，每个状态 2–4 个分支。
//!
//! # 必须支持的四种写法
//!
//! 1. 简单行：`[00:18.466]今天我 寒夜里看雪飘过`
//! 2. **一行多时间戳**：`[00:01.00][00:02.00]副歌` ⇒ 展开成**两条** `Line`
//! 3. **属性行**：`[ti:]` `[ar:]` `[al:]` `[by:]` `[offset:±N]`
//! 4. **只有时间戳没有文本**：`[00:21.295]` ⇒ 合法的「间奏空行」，必须保留
//!
//! # `[offset:]` 的符号（容易搞反）
//!
//! 约定是 **`时间 -= offset`**，即 offset 为正时歌词**提前**显示。
//! 这与 Lyricify `Helpers/OffsetHelper.cs` 一致，单测钉死。

use std::time::Duration;

pub use crate::line_filter::{
    LineDecision, LineDecisionKind, LineFilterOptions, LineFilterReport, apply_line_filters, is_credit_line,
    is_instrumental_prompt,
};

/// 一行歌词里的一段逐字时间（v0.4 起；YRC/QRC/KRC/TTML 等逐字源均产出）。
///
/// 歌词升级 L1 起由「字符数」扩为携带**真实文本**与真实起止（AF-Desktop
/// `Word { start_ms, end_ms, text }` 的等价模型）：一段可以覆盖多个字符
/// （实测有 `(73190,..)hoho`），渲染层按 `text` 的字符数把擦亮进度摊开。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Word {
    /// 这一段开始（绝对时间，已做过时间轴归一化）。
    pub start: Duration,
    /// 这一段结束（绝对时间）。恒 `> start`，零长/反向的在挂载时已被丢掉。
    pub end: Duration,
    /// 这一段覆盖的真实文本。
    pub text: String,
}

impl Word {
    /// 持续时间（`end - start`，恒非零）。
    pub fn duration(&self) -> Duration {
        self.end.saturating_sub(self.start)
    }

    /// 这一段覆盖的字符数（按 `char` 数，不是字节数）。
    pub fn chars(&self) -> usize {
        self.text.chars().count()
    }

    /// 构造一段逐字。
    pub fn new(start: Duration, end: Duration, text: impl Into<String>) -> Self {
        Self {
            start,
            end,
            text: text.into(),
        }
    }
}

/// 一行没有显式结束时间时，`start` 之后默认停留多久（AF 的 `DefaultTailSeconds = 5`）。
pub const DEFAULT_TAIL: Duration = Duration::from_secs(5);

/// 一行歌词。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Line {
    /// 开始时间。
    pub start: Duration,
    /// 结束时间。由 [`Lyrics::resolve_ends`] 按四级回落填：显式（YRC 行时长）>
    /// 下一行 `start` > 曲目总时长 > `start + `[`DEFAULT_TAIL`]。
    ///
    /// 解析完就**已经**是有效值（前两级当场可定），曲目时长后来才知道时
    /// 再调一次 `resolve_ends` 就能把最后一行升级成第 3 级。
    ///
    /// # 为什么必须有结束时间，而不是「等下一行到了再换」
    ///
    /// 逐字擦亮、「这一句唱完了没有」、竖排滚动锚点全都要知道「这一句的终点」。
    /// 只有 `start` 时，最后一行永远没有终点、长间奏里的句子会一直亮着，
    /// 观感上永远慢半拍。
    pub end: Duration,
    /// 文本（可能为空 = 间奏空行）。
    pub text: String,
    /// 逐字时间。`None` = 这个来源没有逐字信息（QQ 的行级 LRC、media 端点），
    /// 渲染层按行级回落 —— **绝不做插值估算**。
    ///
    /// 不变式：`words.is_some()` ⇔ 这一行的 `end` 是**显式**的（来自 YRC 行头部的
    /// 行时长，四级回落的第 1 级）。挂载逐字的代码同时写 `end`，两者不会分叉。
    pub words: Option<Vec<Word>>,
    /// 背景人声行（TTML `<span>` / 和声标记）：渲染层可弱化显示。
    pub is_background: bool,
    /// 内嵌译文（KRC `[language:1]`、TTML `<head>` 译文、同时间戳双语 LRC）。
    pub translation: Option<String>,
    /// 内嵌音译（KRC `[language:0]`、TTML `<head>` 音译、QQ QRC 罗马音）。
    pub romanization: Option<String>,
}

impl Line {
    /// 是否是空行（间奏）。
    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// 这一行的结束时间是否来自「显式行时长」（而不是回落）。
    pub fn has_explicit_end(&self) -> bool {
        self.words.is_some()
    }

    /// 这一行内嵌的译文（没有则 `None`）。
    pub fn translation_text(&self) -> Option<&str> {
        self.translation.as_deref()
    }

    /// 这一行内嵌的音译（没有则 `None`）。
    pub fn romanization_text(&self) -> Option<&str> {
        self.romanization.as_deref()
    }
}

/// 解析结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lyrics {
    /// 按时间升序排列的行。
    pub lines: Vec<Line>,
    /// `[ti:]` 标题。
    pub title: Option<String>,
    /// `[ar:]` 艺术家。
    pub artist: Option<String>,
    /// `[al:]` 专辑。
    pub album: Option<String>,
    /// `[by:]` 制作者。
    pub by: Option<String>,
    /// `[offset:N]`（毫秒；正数表示歌词提前）。
    pub offset_ms: i64,
}

impl Lyrics {
    /// 是否为空（没有任何带文本的行）。
    pub fn is_empty(&self) -> bool {
        !self.lines.iter().any(|l| !l.is_blank())
    }

    /// 当前时间在**原始时间轴**上的行下标：`start <= at` 的最后一行（可能是空行）。
    ///
    /// 这是 karaoke 逐字高亮 / 译文与音译（`variants_at`）等调用方使用的下标：
    /// 它们必须和 LRC 时间轴逐行对齐，空行在时间轴上也是真实的一行，不能跳过。
    ///
    /// **不要用它决定「显示哪一句 / 入场 / 跑马灯」**：间奏时它可能指向空行，
    /// 早于首句时它也会提前给出首句。需要非空显示行请用
    /// [`Self::display_index_at`]（空行回退到上一句非空行、预显示返回 `None`）。
    ///
    /// 空歌词返回 `None`。早于第一句（第一条非空行）时返回第一条非空行的下标，
    /// 让 `current_and_next` 与 `variants_at` 在开头有空时间戳行时仍锚定首句。
    pub fn index_at(&self, at: Duration) -> Option<usize> {
        if self.lines.is_empty() {
            return None;
        }
        // 早于第一句（第一条非空行）时，首句预显示要锚定到第一条非空行。
        //
        // 批次 1 回归：过滤掉开头署名后，开头可能还留着合法的时间空行
        // （如 `[00:00.00]`）。若这里仍返回 0，`current_and_next` 会在
        // 空行上往前找、找不到任何非空行 ⇒ 当前句空白，下一句槽位才出现歌词。
        // 译文索引 `variants_at` 也会错位。因此提前定位到第一条非空行。
        if let Some(first) = self.lines.iter().position(|l| !l.is_blank())
            && at < self.lines[first].start
        {
            return Some(first);
        }
        // 用二分找最后一个 start <= at 的位置。
        let mut lo = 0usize;
        let mut hi = self.lines.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.lines[mid].start <= at {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            // 还没到第一行
            return Some(0);
        }
        Some(lo - 1)
    }

    /// 当前时间应显示的**非空行**下标（供歌词展示、elapsed 入场、跑马灯使用）。
    ///
    /// 与 [`Self::index_at`] 的区别：
    /// - `index_at` 返回原始时间轴上 `start <= at` 的最后一行（可能是空行，且
    ///   预显示时会返回首句）；本函数只返回非空行下标：`at` 落在间奏空行上时
    ///   回退到它之前最近的非空行，与 [`Self::current_and_next`] 选出的当前行一致。
    /// - 预显示（`at` 早于第一条非空行的 `start`）返回 `None`：此时还没有任何一句
    ///   开始演唱，入场 / elapsed / 跑马灯不应被首句提前触发。
    /// - 没有任何非空行（空歌词或只有空时间戳）时返回 `None`。
    ///
    /// 保持 `index_at` 原语义不变：karaoke / variants 仍按原始时间轴对齐。
    pub fn display_index_at(&self, at: Duration) -> Option<usize> {
        let first = self.lines.iter().position(|l| !l.is_blank())?;
        if at < self.lines[first].start {
            return None;
        }
        let idx = self.index_at(at)?;
        (0..=idx).rev().find(|&i| !self.lines[i].is_blank())
    }

    /// 给定时间，返回「当前行」与「下一行」的文本（两行呈现用）。
    ///
    /// 当前行是空行（间奏）时，返回前一个非空行作为当前行 —— 否则间奏期间
    /// 歌词区会突然空白，观感很差。
    pub fn current_and_next(&self, at: Duration) -> (Option<&Line>, Option<&Line>) {
        // 还没到第一句：当前句 = 第一条非空行，下一句 = 第二条非空行。
        // 直接按非空行取，不受开头空时间戳/间奏空行影响。
        let mut nonblank = self.lines.iter().filter(|l| !l.is_blank());
        if let Some(first) = nonblank.next()
            && at < first.start
        {
            return (Some(first), nonblank.next());
        }
        let Some(idx) = self.index_at(at) else {
            return (None, None);
        };
        // 当前行若是空行，往前找最近的非空行。
        let cur = (0..=idx).rev().map(|i| &self.lines[i]).find(|l| !l.is_blank());
        // 下一个非空行。
        let next = (idx + 1..self.lines.len())
            .map(|i| &self.lines[i])
            .find(|l| !l.is_blank());
        (cur, next)
    }

    /// 按时间升序排好（解析阶段已排，这里留给合并多条来源时用）。
    pub fn sort(&mut self) {
        self.lines.sort_by_key(|l| l.start);
    }

    /// 给每一行补上结束时间（四级回落，AF 的 `LyricLine.GetEndTime` 口径）。
    ///
    /// # 四级回落
    ///
    /// 1. **显式结束**：YRC 的行头部带行时长，解析时已经同时写好了 `end` 与 `words`。
    ///    这类行原样保留，不受本函数影响。
    /// 2. **下一行的 `start`**：普通 LRC 的默认语义。注意要跳过**同一 start** 的
    ///    重复行（多时间戳展开后可能出现），否则会出现零长度区间。
    /// 3. **曲目总时长**：只有最后一行需要它。`duration` 为 `None` 时跳过这一级。
    /// 4. **`start + `[`DEFAULT_TAIL`]**（5 秒）：兜底。
    ///
    /// # 为什么最后一行不能只靠第 2 级
    ///
    /// 没有下一行可参照时，第 2 级给不出值。若停在零长度，渲染层看到的是
    /// 「这一行从开始就结束了」⇒ 逐字擦亮瞬间完成、当前行立刻熄灭。
    /// 长间奏里最后一行会一直黑着，观感上像歌词丢了。
    ///
    /// # 为什么第 3 级要放在第 2 级之后
    ///
    /// 中间那些行如果拿总时长当终点，会一直亮到歌曲结束 —— 每一行都盖住后面所有行。
    /// 总时长只对**最后一行**有意义。
    ///
    /// # 幂等
    ///
    /// 可以反复调用（先 `None` 再 `Some(d)`）。已经有显式结束的行**永不**被改动。
    pub fn resolve_ends(&mut self, duration: Option<Duration>) {
        let n = self.lines.len();
        for i in 0..n {
            if self.lines[i].has_explicit_end() {
                continue;
            }
            let start = self.lines[i].start;
            // 第 2 级：下一个**严格更晚**的 start。
            //
            // 用 `> start` 而不是「下标 i+1 的 start」：多时间戳展开后同一秒可能
            // 连着好几行（`[00:01.00]a` 与 `[00:01.00]b`），拿 i+1 会得到零长度。
            let next = self.lines[i + 1..].iter().map(|l| l.start).find(|&t| t > start);
            let end = if let Some(t) = next {
                t
            } else if let Some(d) = duration.filter(|d| *d > start) {
                // 第 3 级：总时长（只在「没有下一行」时生效，且必须真的更晚）
                d
            } else {
                // 第 4 级：兜底 5 秒
                start + DEFAULT_TAIL
            };
            self.lines[i].end = end;
        }
    }

    /// 当前行已经唱到的比例（0..=1），供逐字擦亮用。
    ///
    /// `None` = 这一行没有逐字信息，调用方应当按整行处理。
    ///
    /// # 为什么按字符数而不是按段落数
    ///
    /// 擦亮的粒度是**字**。YRC 一段可能覆盖多个字符（实测有 `(73190,..)hoho`），
    /// 所以要把「当前在第几段」换算成「已经亮了几个字」。
    pub fn word_progress(&self, idx: usize, at: Duration) -> Option<f32> {
        let line = self.lines.get(idx)?;
        let words = line.words.as_ref()?;
        if words.is_empty() {
            return None;
        }
        let total: usize = words.iter().map(Word::chars).sum();
        if total == 0 {
            return None;
        }
        let mut lit = 0usize;
        for w in words {
            if at >= w.end {
                // 这一段整个唱完了
                lit += w.chars();
            } else if at > w.start {
                // 正在唱：按段时间线性摊到这个段的字符上
                let span = w.end.saturating_sub(w.start).as_secs_f64();
                let done = at.saturating_sub(w.start).as_secs_f64();
                let f = if span > 0.0 { (done / span).clamp(0.0, 1.0) } else { 1.0 };
                return Some(((lit as f64 + f * w.chars() as f64) / total as f64) as f32);
            } else {
                // 还没唱到这一段
                break;
            }
        }
        Some((lit as f64 / total as f64) as f32)
    }
}

/// 解析器状态（对应 Lyricify 的 `CurrentState`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// 行首 / 普通文本。
    None,
    /// 刚遇到 `[`，还不知道是时间戳还是属性。
    Bracket,
    /// 正在读时间戳的 `mm`。
    TimestampMinutes,
    /// 正在读时间戳的 `ss`。
    TimestampSeconds,
    /// 正在读时间戳的小数部分。
    TimestampFraction,
    /// 正在读属性名（`ti` / `ar` / `offset` …）。
    AttributeName,
    /// 正在读属性值。
    AttributeValue,
}

/// YRC 的行头部：`[起始ms,行时长ms]`。先单独抽出来，才能安心解析正文。
///
/// # 为什么不用正则
///
/// 这个 crate **不依赖 `regex`**（`Cargo.toml` 里刻意没有它：整条歌词链路
/// 只需要按固定分隔符切，正则会多一个重依赖、编译时间翻倍）。
/// 手写扫描在这里完全够用 —— YRC 的行头是固定格式。
fn split_yrc_header(line: &str) -> Option<(u64, u64, &str)> {
    let rest = line.strip_prefix('[')?;
    let close = rest.find(']')?;
    let head = &rest[..close];
    let body = &rest[close + 1..];
    let (start_s, dur_s) = head.split_once(',')?;
    let start: u64 = start_s.trim().parse().ok()?;
    let dur: u64 = dur_s.trim().parse().ok()?;
    if dur == 0 {
        // 零时长的行（实测出现在源站的空行上）没法算擦亮进度。
        return None;
    }
    Some((start, dur, body))
}

/// 解析 YRC 正文里的逐字段：`(起始ms,持续ms,0)字`。
///
/// 返回 `(绝对 start, 绝对 end, 文本)`。**丢掉的**：`end <= start` 的段
/// （源站偶有）、以及对齐用的 `(0,0,0)` 占位段。
///
/// # 段时间是**绝对值**，不是行内相对值（真机缺陷，用户 2026-12-11）
///
/// 我第一版按「相对行首」处理，写成 `line_start_ms + s`。那是错的，
/// 而且是**两条独立证据同时否掉**的：
///
/// | 歌 | 行数 | 首段 == 行头 | Σ段时长 == 行时长 |
/// |---|---|---|---|
/// | `1945303945` | 36 | 36 | 36 |
/// | `437856411` | 54 | 54 | 54 |
/// | `409647737` | 35 | 35 | 35 |
/// | `5257138` | 52 | 52 | 52 |
/// | `1901371647` | 57 | 57 | 57 |
/// | **合计** | **234** | **234/234** | **234/234** |
///
/// 若段首是相对行首，首段必然是 `0`（至少第一行「从本行起点开始唱」）——
/// 实测 234 行**没有一行**首段为 0，且首段恒等于行头。同时各段时长之和
/// 恒等于行头给出的行时长，说明段的时间区间整体落在 `[行头, 行头+行时长)`
/// 这一个绝对窗口内。
///
/// 若给 `parse_yrc_words` 加行首时间参数，段时间会被推后约 **2×行头**（第一行 35.77s 变成
/// 71.54s），`word_progress` 拿正常播放位置去比，永远落在所有段之前 ⇒
/// **恒返回 0，整行不擦亮**。这正是真机「逐字擦亮完全没动静」。
fn parse_yrc_words(body: &str) -> Vec<(Duration, Duration, String)> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(open) = rest.find('(') {
        let Some(close) = rest[open..].find(')').map(|i| i + open) else {
            break;
        };
        let inner = &rest[open + 1..close];
        let after = &rest[close + 1..];
        // 段后的文字：到下一个 `(` 为止。
        let text_end = after.find('(').unwrap_or(after.len());
        let text = &after[..text_end];
        rest = &after[text_end..];

        let mut parts = inner.split(',');
        let (Some(s), Some(d)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(s), Ok(d)) = (s.trim().parse::<u64>(), d.trim().parse::<u64>()) else {
            continue;
        };
        // 占位段（没有文字）直接丢。
        if text.trim().is_empty() {
            continue;
        }
        // **零时长的段不能在这里丢**：它可能带着真字（源站偶尔把两个字写在
        // 一个零长段里）。丢掉它等于丢字，擦亮会少几个字。
        // 交给 `parse_yrc` 里的合并逻辑，把这几个字并到前一段。
        //
        // 段时间**原样使用**（绝对值）。见函数文档的 234 行取证。
        let Some(end_ms) = s.checked_add(d) else { continue };
        let start = Duration::from_millis(s);
        let end = Duration::from_millis(end_ms);
        out.push((start, end, text.to_string()));
    }
    out
}

/// 把 YRC 的逐字信息**按行文本**合并进已经用 LRC 解析好的 [`Lyrics`]。
///
/// # 为什么按文本而不是按行号
///
/// YRC 与 LRC 是两份独立的时间轴，**行数不一定相等**：LRC 可能把一句拆成两行，
/// 也可能把两段间奏合成一行。按行号硬配会让整首向右/左偏移几行 ——
/// 这类错误在界面上只表现为「高亮比歌声慢半拍」，极难归因。
///
/// 按 `text.trim()` 相等来配，配不上的行就保持 `words = None`
/// （退化成行级渲染，本来就支持）。
///
/// # 为什么同文本出现多次时按顺序消费
///
/// 副歌里同一句歌词会出现多次（文本完全相同）。用一个「已用过的下标游标」
/// 从左往右配，保证第 k 次出现的文本配上第 k 次出现的 YRC 行 ——
/// 若每次都从头找，所有副歌都会配上第一个实例的时间，擦亮全错。
///
/// # 已有的 `words` 不被覆盖
///
/// 若 LRC 那边（未来的 QRC / 其它源）已经带了逐字，这里不覆盖它：
/// 调用方已经决定的更可信的信息不该被合并逻辑改掉。
///
/// # 「有没有逐字」的判据是**非空**，不是 `is_some()`
///
/// `parse_yrc` 会为「有行时长但没有逐字段」的行给 `words: Some(vec![])`
/// （那是为了让 `has_explicit_end()` 为真，见 `parse_yrc` 的注释）。
/// 所以合并时的判据必须是 `words.is_some_and(|w| !w.is_empty())` ——
/// 我第一版写 `y.words.is_some()`，证伪「删掉它」时测试**没红**，
/// 才回头发现那个条件是恒真的死代码。
pub fn merge_words(target: &mut Lyrics, yrc: &Lyrics) {
    // 只保留**有逐字**的 YRC 行，并按下标游标逐个消费。
    let mut cursor = 0usize;
    for line in &mut target.lines {
        if line.words.is_some() {
            continue; // 已有逐字，不覆盖
        }
        let want = line.text.trim();
        if want.is_empty() {
            continue; // 间奏空行没有逐字可言
        }
        // 从游标开始往后找第一条文本相同、且还没被用过的 YRC 行。
        let found = yrc.lines[cursor.min(yrc.lines.len())..]
            .iter()
            .position(|y| y.text.trim() == want && y.words.as_ref().is_some_and(|w| !w.is_empty()));
        let Some(off) = found else {
            continue;
        };
        let idx = cursor + off;
        let src = &yrc.lines[idx];
        // 逐字的时间轴要与这一行自己的 `start` 对齐。
        //
        // # 真机缺陷（用户 2026-12-11「逐字擦亮没整好」）
        //
        // 网易云 v1 端点实测（id=1945303945）：`yrc` 与 `lrc` 是两份时间基准
        // 不同的轴，同一句歌词 YRC 行头比 LRC 行头**晚约 10.25 秒**
        // （35770ms vs 25520ms，逐行差值稳定在 10.04~10.25s）。
        //
        // 我第一版写「直接把 YRC 的段搬过来即可，不做平移」—— 那是在拿一条
        // 假前提（「YRC 行头与 LRC 同源」）当结论。实测并非同源。照搬绝对时间的
        // 后果：`word_progress` 拿 LRC 时间轴的 `at` 去比 YRC 的 `w.start`，
        // 整行从头到尾 `at < w.start` ⇒ 恒返回 `lit=0` 不擦亮；唱到更靠后的行，
        // `at` 才偶然越过该行 YRC 段 ⇒ 突然「全亮」。这正是真机看到的
        // 「逐字擦亮要么不动、要么乱跳」。
        //
        // # 修复：按「这对行各自的行头之差」整体平移
        //
        // `delta = LRC.start − YRC.start`（可为负），把 YRC 的段整体搬到 LRC 轴上。
        // 每对行**独立**算 `delta`：配对本身已按文本 + 顺序消费对齐，
        // 即便源站中间某处发生漂移，各对行也能各自纠正到自己的行头。
        let delta = line.start.as_millis() as i64 - src.start.as_millis() as i64;
        // `shift_time(t, off)` = `t − off`，所以传 `−delta` 得到 `t + delta`。
        let shift = |t: Duration| shift_time(t, -delta);
        let mut words = src.words.clone().unwrap_or_default();
        for w in &mut words {
            w.start = shift(w.start);
            w.end = shift(w.end);
        }
        line.words = Some(words);
        // 显式结束（YRC 行头时长）比回落值准，一起采纳 —— 但同样要平移到 LRC 轴，
        // 否则 `end` 会落在 LRC 下一行 `start` 之后，时间轴倒挂。
        line.end = shift(src.end);
        // `words` 非空（上面刚过滤过）⇒ `has_explicit_end()` 为真 ⇒ 后续
        // `resolve_ends` 不会覆盖这个 `end`。
        cursor = idx + 1;
    }
}

/// 解析一段 YRC 文本（网易云的逐字歌词格式）。
///
/// # 格式
///
/// ```text
/// [35770,2550](35770,440,0)天(36210,300,0)黑(36510,320,0)了
/// [40020,5130](40020,310,0)我(40330,370,0)走(40700,330,0)远
/// ```
///
/// 行头是 `[起始ms,行时长ms]`（**注意：不是 LRC 的 `[mm:ss.xxx]`**），
/// 正文里每个 `(起始ms,持续ms,0)` 后面跟着它覆盖的文字。
///
/// # 逐字段的时间是**绝对值**，不是行内相对值
///
/// 段里的 `(35770,440,0)` 就是「整首歌第 35770 ms」，**不是**「相对本行起点」。
/// 这一条是 234 行真实载荷的数学取证，见 [`parse_yrc_words`] 的文档表格。
///
/// 我原来写的是「相对行首，必须加上行起始」—— 那个结论是错的，它让每段时间
/// 被推后约 2×行头，`word_progress` 恒返回 0，逐字擦亮完全不动。
///
/// # 为什么单开一个函数而不复用 `parse`
///
/// `parse` 的状态机按 LRC 的 `[mm:ss.xxx]` 设计（还带 `[offset:]`、多时间戳
/// 展开等）。YRC 的行结构完全不同，硬塞进同一个状态机会让那个状态机
/// 变成「两种格式的分支丛林」，而每条分支都要重新验证。
/// 两个格式各用一个解析器，共用 [`Line`] 这个产物 —— 那才是真正的公共部分。
///
/// # 与 `parse` 的关系
///
/// 产物满足同一个不变式：`words.is_some()` ⇔ `end` 是显式的。
/// 所以 [`Lyrics::resolve_ends`] 不会覆盖任何一行的结束时间，
/// 并且**后续的 `[offset:]` 平移照样能生效**（`shift` 会同时挪 `words`）。
fn parse_yrc_internal(input: &str) -> Lyrics {
    let mut out = Lyrics::default();
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);

    for raw_line in input.lines() {
        let raw_line = raw_line.trim();
        if raw_line.is_empty() {
            continue;
        }
        // `[offset:]` 之类的属性行与 YRC 行头长得不同，先按 LRC 的属性解析兜住。
        if let Some(v) = raw_line
            .strip_prefix("[offset:")
            .and_then(|r| r.split(']').next())
            .and_then(|v| v.trim().parse::<i64>().ok())
        {
            out.offset_ms = v;
            continue;
        }
        let Some((start_ms, dur_ms, body)) = split_yrc_header(raw_line) else {
            continue;
        };
        let words_raw = parse_yrc_words(body);
        let Some(end_ms) = start_ms.checked_add(dur_ms) else {
            continue;
        };
        // 正文 = 所有段落的文字直接拼接（YRC 的行文本**就是**逐字段拼起来）。
        //
        // # 没有逐字段时必须回退到「行头后面的原文」
        //
        // 实测有一部分行是 `[0,3000]天黑了` —— 有行时长、有文字，但**没有**
        // `(s,d,0)` 逐字段。若只从 `words_raw` 拼文字，这类行的 text 会是空串，
        // 即「整句歌词凭空消失」。所以回退到 `body` 本身。
        let mut text: String = words_raw.iter().map(|(_, _, t)| t.as_str()).collect();
        if text.trim().is_empty() && words_raw.is_empty() {
            text = body.trim().to_string();
        }
        let mut words: Vec<Word> = words_raw
            .into_iter()
            .map(|(s, e, t)| Word {
                start: s,
                end: e,
                text: t,
            })
            .collect();
        if words.is_empty() {
            // 没有逐字段的行（极少见）：退化成「有行时长但没有逐字」。
            // 仍然保留显式 `end` —— 它比回落值准得多。
            // `words: Some(vec![])` 而不是 `None`：`has_explicit_end()` 的判据是
            // `words.is_some()`（见 `Line::words` 的不变式），给 `None` 会让
            // `resolve_ends` 把这条显式 `end` 用「+5 秒」兜底覆盖掉
            // —— 实测断言红：期望 3.5s 实际 7s。
            // 空 `Vec` 同时满足两件事：`has_explicit_end()` 为真、
            // `word_progress` 因 `words.is_empty()` 返回 `None`（按行级渲染）。
            out.lines.push(Line {
                start: Duration::from_millis(start_ms),
                end: Duration::from_millis(end_ms),
                text,
                words: Some(Vec::new()),
                ..Default::default()
            });
            continue;
        }
        // 丢掉零长/反向的段（源站偶有），但要**保持文本不丢**：
        // 丢一段就会让擦亮少几个字，所以把它的文字并到前一段（行首则并到下一段）。
        let mut merged: Vec<Word> = Vec::with_capacity(words.len());
        let mut pending_prefix = String::new();
        for w in words.drain(..) {
            if w.end <= w.start {
                if let Some(prev) = merged.last_mut() {
                    prev.text.push_str(&w.text);
                } else {
                    pending_prefix.push_str(&w.text);
                }
                continue;
            }
            if pending_prefix.is_empty() {
                merged.push(w);
            } else {
                let mut w = w;
                w.text.insert_str(0, &pending_prefix);
                pending_prefix.clear();
                merged.push(w);
            }
        }
        out.lines.push(Line {
            start: Duration::from_millis(start_ms),
            end: Duration::from_millis(end_ms),
            text,
            words: if merged.is_empty() { None } else { Some(merged) },
            ..Default::default()
        });
    }

    // 应用 offset。**必须同时平移 `end` 与 `words`**：
    //
    // LRC 的 `parse` 只挪 `start` 就够了（行级没有更细的时间）。
    // YRC 不一样 —— 挪了 `start` 却不挪 `words`，行头说「第 3 秒开始」，
    // 逐字段却还在说「第 1 秒开始」，擦亮会在整行开头就冲到 100%。
    // 这是「两个时间轴各自维护」的典型分野错误，只能靠同时改死。
    if out.offset_ms != 0 {
        let offset = out.offset_ms;
        for line in &mut out.lines {
            line.start = shift_time(line.start, offset);
            line.end = shift_time(line.end, offset);
            if let Some(words) = line.words.as_mut() {
                for w in words.iter_mut() {
                    w.start = shift_time(w.start, offset);
                    w.end = shift_time(w.end, offset);
                }
            }
        }
    }

    out.sort();
    // 行过滤不在这里做：`parse_yrc` 与 `parse_with_options` 各自决定是否
    // 过滤署名/占位，合并逐字信息时不能悄悄删行。
    out.resolve_ends(None);
    out
}

/// 解析 YRC 文本并按 [`LineFilterOptions`] 执行行过滤，返回逐行报告。
pub fn parse_yrc_with_options(input: &str, options: &LineFilterOptions) -> (Lyrics, LineFilterReport) {
    let mut out = parse_yrc_internal(input);
    let report = apply_line_filters(&mut out, options);
    out.resolve_ends(None);
    (out, report)
}

/// 解析 YRC 文本（默认过滤选项，兼容既有调用点）。
pub fn parse_yrc(input: &str) -> Lyrics {
    let (out, _) = parse_yrc_with_options(input, &LineFilterOptions::default());
    out
}

/// 解析一段 LRC 文本。
///
/// 非法输入不会 panic：无法识别的 `[...]` 被当作普通文本，缺少时间戳的行被忽略。
///
/// ```
/// # use meowody_lyrics::lrc::parse;
/// let l = parse("[00:01.50]第一行\n[00:03.00]第二行\n");
/// assert_eq!(l.lines.len(), 2);
/// assert_eq!(l.lines[0].start.as_millis(), 1500);
/// assert_eq!(l.lines[1].text, "第二行");
/// ```
pub fn parse(input: &str) -> Lyrics {
    let (out, _) = parse_with_options(input, &LineFilterOptions::default());
    out
}

/// 解析一段 LRC 文本（**不执行**署名/占位行过滤）。
///
/// 译文/音译行必须走这个入口：它们不应被主歌词的署名/占位规则误过滤。
pub fn parse_raw(input: &str) -> Lyrics {
    parse_internal(input)
}

/// 解析 LRC 文本并按 [`LineFilterOptions`] 过滤行，返回逐行诊断报告。
pub fn parse_with_options(input: &str, options: &LineFilterOptions) -> (Lyrics, LineFilterReport) {
    let mut out = parse_internal(input);
    let report = apply_line_filters(&mut out, options);
    // 删除署名行后，前一行原本指向被删行 start 的 end 要重新落到下一句；
    // YRC 的显式 end 不受影响。
    out.resolve_ends(None);
    (out, report)
}

fn parse_internal(input: &str) -> Lyrics {
    let mut out = Lyrics::default();
    // 去掉 UTF-8 BOM（QQ 的接口会带）
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);

    // 一行多时间戳时，这一行收集到的时间戳都指向同一段文本。
    let mut stamps: Vec<Duration> = Vec::new();
    let mut text = String::new();
    let mut attr_name = String::new();
    let mut attr_value = String::new();

    let mut state = State::None;
    // 当前正在累积的字符缓冲（时间戳的数字或文本）。
    let mut buf = String::new();
    // 自 `[` 起的原始标签文本：非法时间戳回退时**原样保留**已解析的数字（P2-25）。
    let mut raw_tag = String::new();
    let mut ms: u64 = 0;
    let mut sec: u64 = 0;
    let mut frac_digits: u32 = 0;
    let mut frac_value: u64 = 0;

    // 收尾：把当前累积的「时间戳 + 文本」提交成若干行。
    let flush = |stamps: &mut Vec<Duration>, text: &mut String, out: &mut Lyrics| {
        if stamps.is_empty() {
            text.clear();
            return;
        }
        let t = text.trim().to_string();
        // v0.3：跳过制作人员行（作词/作曲/编曲/制作人/吉他/…）。用户要求
        // 「都过滤 按关键词 直接跳过显示下一句」。
        //
        // 放在 flush 里而不是解析循环里，是因为这里已经 `text.trim()` 过，
        // 且一行多时间戳的情形在这里刚展开完 —— 过滤一次就等于整行消失，
        // 不会出现「同一句只滤掉其中一个时间戳」的半截状态。
        //
        // 注意 `t` 为空串时必须放行（`is_credit_line("")` 返回 false）：
        // 「有时间戳但没文字」是间奏空行，`current_and_next` 靠它把当前行
        // 停留到下一句。顺手删掉会让间奏期间歌词提前跳到下一段。
        // 制作人员行的过滤**不在这里做**，见 `parse_with_options` 调用的 `apply_line_filters`。
        //
        // 原来这一段是就地 `return` 跳过。那样做有一个致命副作用：
        // 「整首都是制作人员行」时 `lines` 会变成空数组，界面上就是
        // 「这首歌没有歌词」。实测有一类纯伴奏 / 纯演奏曲目，源站给的
        // 歌词整段都是 `作词 : xxx` 这样的署名 —— 那时宁可把署名显示出来，
        // 也不能让用户看到「无歌词」。所以过滤必须能**整体回退**，
        // 而整体回退需要先知道总数，只能在收尾时做。
        for &s in stamps.iter() {
            // `end` 先留成 `start`（零长度），由末尾的 `resolve_ends` 统一填。
            // 不在这里就地算「下一行的 start」：多时间戳行展开之后顺序还没排过，
            // 而且 offset 平移发生在更晚 —— 就地算会把这两件事都算错。
            out.lines.push(Line {
                start: s,
                end: s,
                text: t.clone(),
                words: None,
                ..Default::default()
            });
        }
        stamps.clear();
        text.clear();
    };

    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        match state {
            State::None => {
                if c == '[' {
                    state = State::Bracket;
                    raw_tag.clear();
                    raw_tag.push(c);
                    buf.clear();
                } else if c == '\n' {
                    flush(&mut stamps, &mut text, &mut out);
                } else if c == '\r' {
                    // 忽略
                } else {
                    text.push(c);
                }
            }
            State::Bracket => {
                raw_tag.push(c);
                if c.is_ascii_digit() {
                    // 形如 `[00:...` ⇒ 时间戳
                    state = State::TimestampMinutes;
                    ms = 0;
                    sec = 0;
                    frac_digits = 0;
                    frac_value = 0;
                    buf.clear();
                    buf.push(c);
                } else if c.is_ascii_alphabetic() || c == '-' {
                    state = State::AttributeName;
                    attr_name.clear();
                    attr_name.push(c);
                } else {
                    // 不是我们认识的 `[...]`，当作普通文本（把 `[` 补回去）
                    text.push_str(&raw_tag);
                    state = State::None;
                }
            }
            State::TimestampMinutes => {
                raw_tag.push(c);
                if c.is_ascii_digit() {
                    buf.push(c);
                } else if c == ':' {
                    ms = buf.parse::<u64>().unwrap_or(0);
                    buf.clear();
                    state = State::TimestampSeconds;
                } else {
                    // 非法时间戳：回退，把内容当文本
                    text.push_str(&raw_tag);
                    buf.clear();
                    state = State::None;
                }
            }
            State::TimestampSeconds => {
                raw_tag.push(c);
                if c.is_ascii_digit() {
                    buf.push(c);
                } else if c == '.' || c == ':' {
                    sec = buf.parse::<u64>().unwrap_or(0);
                    buf.clear();
                    frac_digits = 0;
                    frac_value = 0;
                    state = State::TimestampFraction;
                } else if c == ']' {
                    sec = buf.parse::<u64>().unwrap_or(0);
                    // P2-25：不可信时间戳用 checked_mul/add，防 u64 溢出 panic；
                    // 溢出则整条标签按纯文本保留。
                    let total = ms
                        .checked_mul(60_000)
                        .and_then(|v| sec.checked_mul(1_000).and_then(|s| v.checked_add(s)));
                    match total {
                        Some(total) => stamps.push(Duration::from_millis(total)),
                        None => text.push_str(&raw_tag),
                    }
                    buf.clear();
                    state = State::None;
                } else {
                    text.push_str(&raw_tag);
                    buf.clear();
                    state = State::None;
                }
            }
            State::TimestampFraction => {
                raw_tag.push(c);
                if c.is_ascii_digit() {
                    // 最多取 3 位（毫秒）；多余的位忽略但继续吞掉，避免污染文本。
                    if frac_digits < 3 {
                        frac_value = frac_value * 10 + (c as u64 - b'0' as u64);
                        frac_digits += 1;
                    }
                } else if c == ']' {
                    // 小数位不足 3 位要补齐：`.5` = 500ms、`.05` = 50ms、`.005` = 5ms
                    let millis = match frac_digits {
                        0 => 0,
                        1 => frac_value * 100,
                        2 => frac_value * 10,
                        _ => frac_value,
                    };
                    let total = ms
                        .checked_mul(60_000)
                        .and_then(|v| sec.checked_mul(1_000).and_then(|s| v.checked_add(s)))
                        .and_then(|v| v.checked_add(millis));
                    match total {
                        Some(total) => stamps.push(Duration::from_millis(total)),
                        None => text.push_str(&raw_tag),
                    }
                    buf.clear();
                    frac_digits = 0;
                    frac_value = 0;
                    state = State::None;
                } else {
                    // 小数部分后面跟了非 `]`：整条当文本
                    text.push_str(&raw_tag);
                    buf.clear();
                    state = State::None;
                }
            }
            State::AttributeName => {
                if c == ':' {
                    state = State::AttributeValue;
                    attr_value.clear();
                } else if c == ']' {
                    // 没有值：`[ti]` 这种，忽略
                    state = State::None;
                } else {
                    attr_name.push(c);
                }
            }
            State::AttributeValue => {
                if c == ']' {
                    // 已知属性写进 Lyrics；未知的 `[...]` 保留成歌词正文。
                    // 方括号署名行（如 `[Lyrics by: John]`）就是靠这里存活下来，
                    // 交给行过滤器识别；未知属性行本身没有时间戳，flush 时会丢掉，
                    // 不会污染正文。
                    if !apply_attribute(&mut out, &attr_name, &attr_value) {
                        text.push('[');
                        text.push_str(&attr_name);
                        text.push(':');
                        text.push_str(&attr_value);
                        text.push(']');
                    }
                    state = State::None;
                } else if c == '\n' {
                    // 属性行没闭合：当作普通文本处理，避免吞掉后续内容
                    state = State::None;
                } else {
                    attr_value.push(c);
                }
            }
        }
        i += 1;
    }
    // 文件末尾没有换行时，最后一行也要提交
    flush(&mut stamps, &mut text, &mut out);

    // 应用 offset（`时间 -= offset`，正数表示提前）。
    // 注意：解析阶段已经生成了绝对时间，这里统一平移一次。
    if out.offset_ms != 0 {
        let offset = out.offset_ms;
        for line in &mut out.lines {
            line.start = shift_time(line.start, offset);
        }
    }

    out.sort();
    // 解析阶段就能定前两级回落（显式行时长 / 下一行 start）；
    // 第 3、4 级要等调用方给出曲目总时长，再调一次 [`Lyrics::resolve_ends`]。
    out.resolve_ends(None);
    out
}

impl Lyrics {
    /// 过滤制作人员行；若过滤会砍掉超过一半，则**整首不过滤**。
    ///
    /// 兼容旧 API：不传歌手名、只过滤署名（过滤占位文本由
    /// [`LineFilterOptions::filter_placeholders`] 单独控制）。
    #[cfg(test)]
    pub fn filter_credits(&mut self) -> bool {
        crate::line_filter::filter_credits_only(self, None)
    }

    /// 这份歌词是否**只有制作人员署名**。
    ///
    /// 空白行忽略。纯音乐提示行**不算**「只有署名」：用户裁决该提示本身要显示，
    /// 因此有提示行的载荷是可显示的。出现任何正文行/提示行 ⇒ 返回 `false`。
    pub fn is_credit_only(&self) -> bool {
        let mut any = false;
        for line in &self.lines {
            if line.is_blank() {
                continue;
            }
            if is_credit_line(&line.text) {
                any = true;
                continue;
            }
            return false;
        }
        any
    }
}

/// 按 offset（毫秒）平移时间，负数结果夹到 0。
///
/// `pub(crate)`：QRC / KRC 的统一 `Lyrics` 转换（批次 6）复用同一套 offset 语义。
pub(crate) fn shift_time(t: Duration, offset_ms: i64) -> Duration {
    let now_ms = t.as_millis() as i64;
    let shifted = (now_ms - offset_ms).max(0);
    Duration::from_millis(shifted as u64)
}

/// 处理一个属性。返回 `true` 表示这是已知的 LRC 属性（由本层消费），
/// `false` 表示未知（调用方会把原始 `[...]` 当歌词正文保留）。
fn apply_attribute(out: &mut Lyrics, name: &str, value: &str) -> bool {
    let v = value.trim();
    match name.to_ascii_lowercase().as_str() {
        "ti" => {
            out.title = Some(v.to_string());
            true
        }
        "ar" => {
            out.artist = Some(v.to_string());
            true
        }
        "al" => {
            out.album = Some(v.to_string());
            true
        }
        "by" | "au" => {
            out.by = Some(v.to_string());
            true
        }
        "offset" => {
            if let Ok(n) = v.parse::<i64>() {
                // 多个 offset 时以最后一个为准（与多数播放器一致）
                out.offset_ms = n;
            }
            true
        }
        // 已知但不需要保存的元数据属性：消费掉，不显示成歌词。
        "length" | "re" | "ve" | "tool" | "kana" | "id" | "language" | "lang" => true,
        _ => false,
    }
}

/// 把两条来源按时间对齐（用于合并翻译到原文）。
///
/// 对齐规则：**时间完全相同**才算同一行（LRC 的翻译文件与原文时间戳通常逐字一致）。
/// 找不到对应的翻译行时跳过（不猜）。
#[cfg(test)]
pub fn merge_by_time(base: &mut Lyrics, other: &Lyrics) {
    for line in &mut base.lines {
        if line.is_blank() {
            continue;
        }
        // 时间容差 1 ms：部分来源的毫秒可能差 1
        if let Some(t) = other
            .lines
            .iter()
            .find(|o| !o.is_blank() && o.start.as_millis().abs_diff(line.start.as_millis()) <= 1)
        {
            // 必须**在原文本之后**追加译文（第一版写成了 `format!("{sep}", t.text)`，
            // 把原文整个丢掉了 —— 这是单测抓到的真实缺陷）。
            line.text = format!("{}\u{1}{}", line.text, t.text);
        }
    }
    // 上面用 \u{1} 作为分隔哨兵，调用方用 `split_once('\u{1}')` 取回原文与译文。
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    // ---- 基础 ----

    #[test]
    fn parses_simple_lines() {
        let l = parse("[00:18.466]今天我 寒夜里看雪飘过\n[00:25.110]怀着冷却了的心窝漂远方\n");
        assert_eq!(l.lines.len(), 2);
        assert_eq!(l.lines[0].start, ms(18_466));
        assert_eq!(l.lines[0].text, "今天我 寒夜里看雪飘过");
        assert_eq!(l.lines[1].start, ms(25_110));
        assert!(!l.is_empty());
    }

    /// 一行多时间戳必须展开成多行（副歌重复段落）。
    #[test]
    fn multiple_timestamps_on_one_line_expand() {
        let l = parse("[00:01.00][00:02.00]副歌\n");
        assert_eq!(l.lines.len(), 2, "一行两个时间戳应展开成两行");
        assert_eq!(l.lines[0].start, ms(1000));
        assert_eq!(l.lines[1].start, ms(2000));
        assert_eq!(l.lines[0].text, "副歌");
        assert_eq!(l.lines[1].text, "副歌");
    }

    #[test]
    fn three_timestamps_expand_to_three() {
        let l = parse("[00:01.00][00:02.00][00:03.00]重复\n");
        assert_eq!(l.lines.len(), 3);
        assert!(l.lines.iter().all(|x| x.text == "重复"));
    }

    #[test]
    fn parses_attributes() {
        let l = parse("[ti:晴天]\n[ar:周杰伦]\n[al:叶惠美]\n[by:someone]\n[00:01.00]词\n");
        assert_eq!(l.title.as_deref(), Some("晴天"));
        assert_eq!(l.artist.as_deref(), Some("周杰伦"));
        assert_eq!(l.album.as_deref(), Some("叶惠美"));
        assert_eq!(l.by.as_deref(), Some("someone"));
        assert_eq!(l.lines.len(), 1);
    }

    /// `[offset:]` 的符号：正数表示歌词**提前**（`时间 -= offset`）。
    #[test]
    fn offset_subtracts_from_time() {
        let l = parse("[offset:500]\n[00:10.000]歌词\n");
        assert_eq!(l.offset_ms, 500);
        assert_eq!(l.lines[0].start, ms(9_500), "offset=500 应让 10s 提前到 9.5s");
    }

    #[test]
    fn negative_offset_delays() {
        let l = parse("[offset:-300]\n[00:10.000]歌词\n");
        assert_eq!(l.lines[0].start, ms(10_300));
    }

    /// offset 不能把时间推到负数（会 panic 或得到巨大值）。
    #[test]
    fn huge_offset_clamps_to_zero() {
        let l = parse("[offset:99999]\n[00:01.000]歌词\n");
        assert_eq!(l.lines[0].start, Duration::ZERO);
    }

    /// 只有时间戳没有文本是合法的（间奏）。
    #[test]
    fn blank_timed_line_is_kept() {
        let l = parse("[00:01.00]第一句\n[00:21.295]\n[00:31.48]第二句\n");
        assert_eq!(l.lines.len(), 3);
        assert!(l.lines[1].is_blank());
        assert_eq!(l.lines[1].start, ms(21_295));
    }

    // ---- v0.3 制作人员行过滤（用户要求「都过滤 按关键词 直接跳过显示下一句」）----

    /// 写在**开头**的制作人员行被跳过（网易云一部分歌第一行就是 `作词 : xxx`）。
    #[test]
    fn credit_lines_are_filtered() {
        let l = parse("[00:00.00]作词 : 柚子\n[00:01.00]第一句\n");
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.lines[0].text, "第一句");
    }

    /// 写在**结尾**的制作人员行同样被跳过（按位置过滤的实现会漏掉这一半）。
    #[test]
    fn credit_lines_at_tail_are_filtered() {
        let l = parse("[00:01.00]第一句\n[04:37.00]吉他 : 张泽平\n");
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.lines[0].text, "第一句");
    }

    /// 全角冒号 / 半角冒号 / 中间带空格三种写法都要识别。
    ///
    /// 第三种 `作词  ：柚子` 是最容易漏的：`strip_prefix` 之后 rest 是 `  ：柚子`，
    /// 少了那次 `trim_start` 就判不到全角冒号。
    #[test]
    fn credit_with_colon_variants() {
        for raw in [
            "[00:00.00]作词：柚子\n[00:01.00]真歌词\n",
            "[00:00.00]作词:柚子\n[00:01.00]真歌词\n",
            "[00:00.00]作词  ：柚子\n[00:01.00]真歌词\n",
            "[00:00.00]  作词 : 柚子\n[00:01.00]真歌词\n",
        ] {
            let l = parse(raw);
            assert_eq!(l.lines.len(), 1, "输入 {raw:?} 未被过滤干净");
            assert_eq!(l.lines[0].text, "真歌词");
        }
    }

    /// 一行里挤两条制作人员信息（`作词 : 张三 / 作曲 : 李四`）也要整行滤掉。
    ///
    /// # 这条为什么带一行真歌词
    ///
    /// 原版只有那一条署名行，断言「过滤完为空」。加了署名比例保护之后
    /// 那个断言不再成立（整首都被滤 ⇒ 触发保护 ⇒ 整首保留），
    /// 于是这条必须带上真歌词才测得到「整行滤掉」这件事本身。
    /// 「整首只剩署名」的情形由 `credit_filter_never_empties_the_song` 覆盖。
    #[test]
    fn credit_multiple_per_line() {
        let l = parse("[00:00.00]作词 : 张三 / 作曲 : 李四\n[00:05.00]真歌词\n");
        assert_eq!(l.lines.len(), 1, "整行都是制作人员却没被滤掉");
        assert_eq!(l.lines[0].text, "真歌词");
    }

    /// **整首都是制作人员行时必须保留不滤**（§4.1 第 18 条）。
    ///
    /// # 这条在防什么
    ///
    /// 纯伴奏 / 演奏曲 / 源站错配的歌词整段都是 `作词 : xxx` 这样的署名。
    /// 若过滤无条件生效，`lines` 变成空数组 —— 界面上就是「这首歌没有歌词」，
    /// 而用户删掉的作品往往正是这类纯音乐。宁可显示署名，也不能显示「无歌词」。
    #[test]
    fn credit_filter_never_empties_the_song() {
        let raw = "[00:00.00]作词 : 张三\n[00:01.00]作曲 : 李四\n[00:02.00]编曲 : 王五\n";
        let l = parse(raw);
        assert_eq!(l.lines.len(), 3, "整首都是署名时必须原样保留");
        assert_eq!(l.lines[0].text, "作词 : 张三");
    }

    /// 比例保护只在「非空行中署名超过一半」时生效：恰好一半仍算通过（保留 50%）。
    ///
    /// # 边界为什么这么定
    ///
    /// 4 行里滤掉 2 行 = 剩 2 行 = 恰好 50%，不该触发保护；
    /// 滤掉 3 行 = 剩 1 行 = 25%，必须保护。
    /// 这条同时钉住比较方向（`credit_count * 2 > non_blank` 而不是 `>=`）。
    #[test]
    fn credit_floor_boundary_is_exactly_half() {
        // 2 条署名 + 2 条真词 ⇒ 剩 50%，过滤生效
        let l = parse("[00:00.00]作词 : 张三\n[00:01.00]作曲 : 李四\n[00:02.00]第一句\n[00:03.00]第二句\n");
        assert_eq!(l.lines.len(), 2, "剩一半应通过，不该触发保护");

        // 3 条署名 + 1 条真词 ⇒ 剩 25%，触发保护，整首保留
        let l = parse("[00:00.00]作词 : 张三\n[00:01.00]作曲 : 李四\n[00:02.00]编曲 : 王五\n[00:03.00]唯一一句\n");
        assert_eq!(l.lines.len(), 4, "剩不足一半时必须整首保留");
    }

    /// `filter_credits` 的返回值要能区分「滤了」与「触发保护」。
    #[test]
    fn filter_credits_reports_whether_it_did_anything() {
        let mut l = parse("[00:00.00]作词 : 张三\n[00:01.00]真词\n[00:02.00]又一句\n");
        // parse 已经滤过一遍了，再调一次应该是「无事可做」但也不算保护
        let before = l.lines.len();
        let filtered = l.filter_credits();
        assert!(filtered, "全是真词时过滤应报「已过滤」（虽然没删任何行）");
        assert_eq!(l.lines.len(), before, "没东西可删，行数不变");

        // 整首都署名的情形
        let mut all_credit = Lyrics {
            lines: vec![Line {
                start: std::time::Duration::ZERO,
                end: std::time::Duration::ZERO,
                text: "作词 : 张三".into(),
                words: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(!all_credit.filter_credits(), "触发下限保护时应返回 false");
        assert_eq!(all_credit.lines.len(), 1, "触发保护时内容不得改变");
    }

    // ---- v0.4 仅署名兜底（§3.8.4 第 ③ 条）----

    /// 只有署名行 ⇒ `is_credit_only()` 为真。
    ///
    /// # 这条为什么重要
    ///
    /// 署名比例保护会**放过**这种载荷（整首都署名 ⇒ 触发保护 ⇒ 整首保留），
    /// 于是「作词：张三」会显示在媒体条上。`is_credit_only` 是给上游
    /// （`result_from_lyric_resp`）用来把这类载荷改判成「没有可显示歌词」的依据。
    #[test]
    fn credit_only_payload_is_detected() {
        let l = parse("[00:00.00]作词 : 张三\n[00:01.00]作曲 : 李四\n");
        assert_eq!(l.lines.len(), 2, "前提：署名比例保护让它整首保留");
        assert!(l.is_credit_only(), "整首都署名 ⇒ 应判成「只有署名」");
    }

    /// 「署名 + 纯音乐提示」：署名被过滤，提示行保留并且**可显示**。
    ///
    /// 用户裁决（v1.1 批次 1）：纯音乐提示行本身要显示出来。
    #[test]
    fn credit_plus_instrumental_prompt_is_playable() {
        let l = parse("[00:00.00]作词 : 张三\n[00:01.00]纯音乐，请欣赏\n");
        assert!(!l.is_credit_only(), "纯音乐提示行是可显示内容");
        assert_eq!(l.lines.len(), 1, "署名行应被过滤，只留提示行");
        assert_eq!(l.lines[0].text, "纯音乐，请欣赏");
    }

    /// 只有一句纯音乐提示（没有署名）也可显示。
    #[test]
    fn instrumental_prompt_alone_is_playable() {
        let l = parse("[00:05.00]纯音乐，请欣赏\n");
        assert!(!l.is_credit_only());
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.lines[0].text, "纯音乐，请欣赏");
    }

    /// **有任何一句正文就为假**。
    ///
    /// # 为什么必须直接构造 `Lyrics` 而不是 `parse`
    ///
    /// 我第一版用 `parse("[00:00.00]作词 : 张三\n[00:05.00]这是真歌词\n")`：
    /// `parse` 调用的 `apply_line_filters` 会**先把署名行删掉**，剩下的就只有真歌词。
    /// 于是证伪「把 `return false` 删掉（恒为 true）」时**测试没红** ——
    /// 那条测试根本没测到「遇到正文行就返回 false」这件事。
    ///
    /// 必须绕过 `apply_line_filters`（直接给 `Lyrics { lines }`），
    /// 让署名行与正文行**同时存在**，那条 `return false` 才有意义。
    #[test]
    fn any_real_line_makes_it_not_credit_only() {
        let l = Lyrics {
            lines: vec![
                Line {
                    start: Duration::ZERO,
                    end: Duration::from_secs(1),
                    text: "作词 : 张三".into(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: Duration::from_secs(1),
                    end: Duration::from_secs(5),
                    text: "这是真歌词".into(),
                    words: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert!(
            !l.is_credit_only(),
            "含一句真歌词就不能判成「只有署名」（否则会把正常歌词全清掉）"
        );
    }

    /// 空行（间奏）不影响判定。
    #[test]
    fn blank_lines_do_not_affect_the_verdict() {
        let l = parse("[00:00.00]作词 : 张三\n[00:01.00]\n[00:02.00]作曲 : 李四\n");
        assert!(l.is_credit_only(), "间奏空行不该把它变成「有正文」");
    }

    /// 完全空的歌词**不算**只有署名（`any` 为假 ⇒ 返回 false）。
    ///
    /// # 为什么要区分
    ///
    /// 「空」与「只有署名」的处置不同：空载荷说明源站这次什么都没给
    /// （可能是故障，值得重试）；只有署名是**确定的结论**（这首歌没词）。
    #[test]
    fn empty_lyrics_is_not_credit_only() {
        assert!(!Lyrics::default().is_credit_only());
        // 只有空行也不算
        let l = parse("[00:01.00]\n[00:02.00]\n");
        assert!(!l.is_credit_only());
    }

    /// 空歌词调 `filter_credits` 不 panic、返回 false。
    #[test]
    fn filter_credits_on_empty_is_a_noop() {
        let mut l = Lyrics::default();
        assert!(!l.filter_credits());
        assert!(l.lines.is_empty());
    }

    /// **间奏空行必须活下来**：`is_credit_line("")` 得是 false。
    ///
    /// 这是本次最容易写错的一条。过滤制作人员行时顺手把「有时间戳但没文字」
    /// 的行也删掉，`current_and_next` 就失去了「当前行播完了、还没下一句」的信号，
    /// 间奏期间歌词会提前跳到下一段。
    #[test]
    fn blank_timestamp_line_survives_credit_filter() {
        let l = parse("[00:05.00]\n[00:09.00]真歌词\n");
        assert_eq!(l.lines.len(), 2);
        assert!(l.lines[0].is_blank());
    }

    /// 反向看门：以关键词开头但**没有冒号**的是正常歌词，不能被误杀。
    ///
    /// 「曲终人散」以「曲」开头（单字关键词本就不收）、「制作回忆」以「制作」
    /// 开头、「演唱会」以「演唱」开头 —— 这三条正说明「必须带冒号」这条判据
    /// 不是多余的保险，而是载荷条件。若哪天有人把冒号判断放松成
    /// 「只要以关键词开头」，这条会红。
    #[test]
    fn keyword_without_colon_is_lyric_not_credit() {
        let l = parse("[00:01.00]制作回忆\n[00:02.00]演唱会开始\n[00:03.00]弦乐在響\n");
        assert_eq!(l.lines.len(), 3, "真歌词被当成制作人员行误杀");
    }

    // ---- 毫秒小数位 ----

    #[test]
    fn fraction_digits_are_normalized_to_millis() {
        // .5 = 500ms、.05 = 50ms、.005 = 5ms、.50 = 500ms
        assert_eq!(parse("[00:01.5]x\n").lines[0].start, ms(1500));
        assert_eq!(parse("[00:01.05]x\n").lines[0].start, ms(1050));
        assert_eq!(parse("[00:01.005]x\n").lines[0].start, ms(1005));
        assert_eq!(parse("[00:01.50]x\n").lines[0].start, ms(1500));
        assert_eq!(parse("[00:01.500]x\n").lines[0].start, ms(1500));
        // 没有小数部分
        assert_eq!(parse("[00:01]x\n").lines[0].start, ms(1000));
    }

    #[test]
    fn qq_double_colon_millis_format() {
        // QQ 有的版本写 `[00:12:34]`（毫秒用冒号）
        assert_eq!(parse("[00:01:50]x\n").lines[0].start, ms(1500));
    }

    // ---- 健壮性 ----

    #[test]
    fn handles_crlf_and_bom() {
        let l = parse("\u{feff}[00:01.00]a\r\n[00:02.00]b\r\n");
        assert_eq!(l.lines.len(), 2);
        assert_eq!(l.lines[0].text, "a");
        assert_eq!(l.lines[1].text, "b");
    }

    #[test]
    fn last_line_without_newline_is_kept() {
        let l = parse("[00:01.00]a\n[00:02.00]b");
        assert_eq!(l.lines.len(), 2);
        assert_eq!(l.lines[1].text, "b");
    }

    #[test]
    fn garbage_does_not_panic() {
        for s in [
            "",
            "no brackets at all",
            "[",
            "[00:",
            "[00:01.",
            "[ti:",
            "[unknown:value]",
            "[-1:00]x",
            "[00:99.99]x",
            "🎵🎵🎵",
            "[00:01.00]",
            "[][][]",
        ] {
            let _ = parse(s);
        }
    }

    /// 无法识别的时间戳按普通文本处理，不丢内容。
    #[test]
    fn unrecognized_brackets_become_text() {
        let l = parse("[hello world] and more\n[00:01.00]real\n");
        // 第一行没有时间戳 ⇒ 被丢弃（符合「没有时间戳的行不构成歌词」）
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.lines[0].text, "real");
    }

    #[test]
    fn empty_input_is_empty_lyrics() {
        let l = parse("");
        assert!(l.lines.is_empty());
        assert!(l.is_empty());
    }

    // ---- 时间定位 ----

    #[test]
    fn index_at_finds_current_line() {
        let l = parse("[00:01.00]a\n[00:05.00]b\n[00:10.00]c\n");
        assert_eq!(l.index_at(ms(0)), Some(0), "早于第一行时显示第一行");
        assert_eq!(l.index_at(ms(1_000)), Some(0));
        assert_eq!(l.index_at(ms(4_999)), Some(0));
        assert_eq!(l.index_at(ms(5_000)), Some(1));
        assert_eq!(l.index_at(ms(99_999)), Some(2));
    }

    #[test]
    fn current_and_next_skips_blank_lines() {
        let l = parse("[00:01.00]a\n[00:05.00]\n[00:09.00]b\n");
        // 在间奏（5s）时刻，当前行应回退到 a，下一行是 b
        let (cur, next) = l.current_and_next(ms(6_000));
        assert_eq!(cur.map(|x| x.text.as_str()), Some("a"), "间奏期间应保留上一句");
        assert_eq!(next.map(|x| x.text.as_str()), Some("b"));
    }

    #[test]
    fn current_and_next_at_end_has_no_next() {
        let l = parse("[00:01.00]a\n");
        let (cur, next) = l.current_and_next(ms(2000));
        assert_eq!(cur.map(|x| x.text.as_str()), Some("a"));
        assert!(next.is_none());
    }

    /// 批次 1 回归：过滤署名后若开头还留着空时间戳行，首句预显示不能变成空白。
    ///
    /// 复现：作词行与一条 `[00:00.00]` 空行同在开头，第一句在 3 秒。
    /// 在 0 秒时 `current_and_next` 必须给出「第一句 / 第二句」，
    /// 而不是「当前空 / 下一句第一句」。
    #[test]
    fn preview_before_first_line_skips_leading_blank_lines() {
        let l = parse("[00:00.00]作词：张三\n[00:00.00]\n[00:03.00]第一句\n[00:06.00]第二句\n");
        let (cur, next) = l.current_and_next(ms(0));
        assert_eq!(cur.map(|x| x.text.as_str()), Some("第一句"), "当前句应是第一句");
        assert_eq!(next.map(|x| x.text.as_str()), Some("第二句"), "下一句应是第二句");
    }

    #[test]
    fn empty_lyrics_has_no_current_line() {
        let l = parse("");
        assert_eq!(l.index_at(ms(1000)), None);
        assert_eq!(l.display_index_at(ms(1000)), None, "空歌词没有显示行");
        let (a, b) = l.current_and_next(ms(1000));
        assert!(a.is_none() && b.is_none());
    }

    // ---- 显示行下标（与 index_at 的原始时间轴下标区分）----

    /// 核心回归：`[A start=0][blank start=2][B start=5]`。
    /// - `index_at` 保留原语义：间奏空行落在时间轴上时仍返回空行下标；
    /// - `display_index_at` 在 2.5s 回退到 A（与 `current_and_next` 一致），
    ///   5s 起切到 B。
    #[test]
    fn display_index_at_skips_interlude_blank_but_index_at_does_not() {
        let l = parse("[00:00.00]A\n[00:02.00]\n[00:05.00]B\n");
        // index_at 原语义不变：空行是时间轴上真实的一行。
        assert_eq!(l.index_at(ms(0)), Some(0));
        assert_eq!(l.index_at(ms(1_999)), Some(0));
        assert_eq!(l.index_at(ms(2_000)), Some(1), "index_at 必须继续返回空行下标");
        assert_eq!(l.index_at(ms(2_500)), Some(1));
        assert_eq!(l.index_at(ms(4_999)), Some(1));
        assert_eq!(l.index_at(ms(5_000)), Some(2));

        // display_index_at 只返回非空显示行。
        assert_eq!(l.display_index_at(ms(0)), Some(0));
        assert_eq!(l.display_index_at(ms(1_999)), Some(0));
        assert_eq!(l.display_index_at(ms(2_000)), Some(0), "空行开始的时刻仍显示 A");
        assert_eq!(l.display_index_at(ms(2_500)), Some(0), "2.5s 返 A 的下标");
        assert_eq!(l.lines[l.display_index_at(ms(2_500)).unwrap()].text, "A");
        assert_eq!(l.display_index_at(ms(4_999)), Some(0), "4.999s 仍是 A");
        assert_eq!(l.display_index_at(ms(5_000)), Some(2), "5s 返 B 的下标");
        assert_eq!(l.lines[l.display_index_at(ms(5_000)).unwrap()].text, "B");
        assert_eq!(l.display_index_at(ms(99_999)), Some(2));

        // 与 current_and_next 选出的当前行保持一致。
        for at in [0, 1_999, 2_000, 2_500, 4_999, 5_000, 99_999] {
            let (cur, _) = l.current_and_next(ms(at));
            let shown = l.display_index_at(ms(at)).map(|i| &l.lines[i].text);
            assert_eq!(shown, cur.map(|x| &x.text), "at={at}ms 时两者应指向同一句");
        }
    }

    /// 预显示：at 早于首句 start 时 display_index_at 返回 None（不触发入场/跑马灯），
    /// 而 index_at 仍按既有契约返回首句下标（karaoke/variants 依赖）。
    #[test]
    fn display_index_at_is_none_before_first_line_while_index_at_anchors_first() {
        let l = parse("[00:00.00]\n[00:02.00]A\n[00:05.00]B\n");
        assert_eq!(l.index_at(ms(0)), Some(1), "index_at 预显示仍锚定到第一条非空行");
        assert_eq!(l.index_at(ms(1_999)), Some(1));
        assert_eq!(l.display_index_at(ms(0)), None, "预显示不应有显示行");
        assert_eq!(l.display_index_at(ms(1_999)), None, "首句开始前仍为 None");
        assert_eq!(l.display_index_at(ms(2_000)), Some(1), "首句 start 时刻进入显示");
        assert_eq!(l.display_index_at(ms(4_999)), Some(1));
        assert_eq!(l.display_index_at(ms(5_000)), Some(2));
    }

    /// 只有空时间戳时：index_at 仍返回原始空行下标，display_index_at 没有可显示行。
    #[test]
    fn display_index_at_is_none_for_all_blank_lines() {
        let l = parse("[00:01.00]\n[00:02.00]\n");
        assert_eq!(l.index_at(ms(3_000)), Some(1), "index_at 空行语义不变");
        assert_eq!(l.display_index_at(ms(0)), None);
        assert_eq!(l.display_index_at(ms(3_000)), None, "全是空行没有显示行");
        let (cur, next) = l.current_and_next(ms(3_000));
        assert!(cur.is_none() && next.is_none());
    }

    /// 尾随空行（唱完后出现空行）与同时间戳空行：display_index_at 都回退到上一句非空行。
    #[test]
    fn display_index_at_holds_previous_nonblank_for_trailing_or_same_time_blank() {
        let l = parse("[00:01.00]A\n[00:09.00]\n");
        assert_eq!(l.index_at(ms(10_000)), Some(1));
        assert_eq!(l.display_index_at(ms(10_000)), Some(0), "尾随空行期间保持 A");
        let (cur, _) = l.current_and_next(ms(10_000));
        assert_eq!(cur.map(|x| x.text.as_str()), Some("A"));

        let same = parse("[00:01.00]A\n[00:01.00]\n[00:05.00]B\n");
        assert_eq!(
            same.index_at(ms(1_000)),
            Some(1),
            "同时间戳后者（空行）仍是 index_at 原始结果"
        );
        assert_eq!(same.display_index_at(ms(1_000)), Some(0));
        assert_eq!(same.display_index_at(ms(4_999)), Some(0));
        assert_eq!(same.display_index_at(ms(5_000)), Some(2));
    }

    // ---- 合并 ----

    #[test]
    fn merge_by_time_pairs_equal_timestamps() {
        let mut base = parse("[00:01.00]原文一\n[00:02.00]原文二\n");
        let trans = parse("[00:01.00]译文一\n[00:09.00]无对应\n");
        merge_by_time(&mut base, &trans);
        assert_eq!(base.lines[0].text, "原文一\u{1}译文一");
        assert_eq!(base.lines[1].text, "原文二", "没有对应译文时保持原文");
    }

    // ---------- end 四级回落 ----------

    /// 第 2 级：普通 LRC 的 `end` = 下一行的 `start`。
    #[test]
    fn end_falls_back_to_next_line_start() {
        let l = parse("[00:01.00]a\n[00:03.00]b\n[00:07.00]c\n");
        assert_eq!(l.lines[0].end, Duration::from_secs(3), "第一行 end 应是第二行 start");
        assert_eq!(l.lines[1].end, Duration::from_secs(7));
    }

    /// 第 4 级：最后一行没有下一行、也没有总时长 ⇒ `start + 5s`。
    #[test]
    fn end_falls_back_to_default_tail_for_last_line() {
        let l = parse("[00:01.00]a\n[00:03.00]b\n");
        assert_eq!(
            l.lines[1].end,
            Duration::from_secs(3) + DEFAULT_TAIL,
            "最后一行应回落成 start + 5s"
        );
        assert_eq!(DEFAULT_TAIL, Duration::from_secs(5), "AF 的 DefaultTailSeconds = 5");
    }

    /// 第 3 级：给了曲目总时长时，**只有最后一行**用它当终点。
    #[test]
    fn end_falls_back_to_duration_only_for_last_line() {
        let mut l = parse("[00:01.00]a\n[00:03.00]b\n");
        l.resolve_ends(Some(Duration::from_secs(200)));
        assert_eq!(l.lines[0].end, Duration::from_secs(3), "中间行仍是下一行 start");
        assert_eq!(l.lines[1].end, Duration::from_secs(200), "最后一行应用总时长");
    }

    /// 总时长**不晚于**最后一行 start 时不算数，回落到第 4 级。
    ///
    /// # 这条挡的是什么
    ///
    /// 网易云有些歌的 `duration` 是 0（详情接口没拿到），或比最后一句歌词还早
    /// （结尾有长尾音）。若直接采用会得到 `end < start` 的**反向区间**，
    /// 渲染层按 `end - start` 算擦亮比例会得到负数。
    #[test]
    fn end_rejects_duration_not_after_start() {
        let mut l = parse("[00:01.00]a\n[00:03.00]b\n");
        // 总时长比最后一行还早
        l.resolve_ends(Some(Duration::from_secs(2)));
        assert_eq!(
            l.lines[1].end,
            Duration::from_secs(3) + DEFAULT_TAIL,
            "总时长早于 start 时应回落到 5s 兜底"
        );
        // 总时长恰好等于 start 也不行（零长度区间）
        let mut l2 = parse("[00:01.00]a\n[00:03.00]b\n");
        l2.resolve_ends(Some(Duration::from_secs(3)));
        assert_eq!(l2.lines[1].end, Duration::from_secs(3) + DEFAULT_TAIL);
    }

    /// 同一 start 的重复行不得互相给出零长度区间。
    ///
    /// 多时间戳展开会生成同 start 的连号行（`[00:01.00]a` 与另一条 `[00:01.00]b`
    /// 在合并翻译后可能相邻）。若「下一行」取下标 i+1，`end == start` ⇒
    /// 擦亮比例除零、这一行永远不亮。
    #[test]
    fn end_skips_duplicate_starts() {
        let mut l = parse("[00:01.00]a\n");
        // 手工构造两条同 start 的行（模拟多时间戳展开）
        let dup = l.lines[0].clone();
        l.lines.insert(0, dup);
        l.resolve_ends(None);
        for line in &l.lines {
            assert!(
                line.end > line.start,
                "同 start 的行必须拿到正的区间长度，实际 {:?}..{:?}",
                line.start,
                line.end
            );
        }
    }

    /// 幂等：先 `None` 再 `Some(d)` 只升级最后一行，中间行不变。
    #[test]
    fn resolve_ends_is_idempotent_and_upgradable() {
        let mut l = parse("[00:01.00]a\n[00:03.00]b\n");
        let first = l.clone();
        l.resolve_ends(None);
        assert_eq!(l, first, "再次 resolve 不该改变任何东西");
        l.resolve_ends(Some(Duration::from_secs(100)));
        assert_eq!(l.lines[0].end, Duration::from_secs(3), "中间行不该被总时长覆盖");
        let after = l.clone();
        l.resolve_ends(Some(Duration::from_secs(100)));
        assert_eq!(l, after, "带总时长重复调用也必须幂等");
    }

    /// 空歌词不得 panic。
    #[test]
    fn resolve_ends_on_empty_lyrics() {
        let mut l = Lyrics::default();
        l.resolve_ends(None);
        l.resolve_ends(Some(Duration::from_secs(10)));
        assert!(l.lines.is_empty());
    }

    /// 显式结束（YRC）的行不被回落逻辑覆盖。
    #[test]
    fn explicit_end_is_never_overwritten() {
        let mut l = parse("[00:01.00]a\n[00:03.00]b\n");
        // 给第一行一个显式结束 + 逐字，模拟 YRC 行
        l.lines[0].end = Duration::from_millis(2400);
        l.lines[0].words = Some(vec![Word {
            start: Duration::from_millis(1000),
            end: Duration::from_millis(2400),
            text: "a".into(),
        }]);
        l.resolve_ends(Some(Duration::from_secs(100)));
        assert_eq!(
            l.lines[0].end,
            Duration::from_millis(2400),
            "显式结束的行走第 1 级，不该被下一行 start 或总时长覆盖"
        );
    }

    // ---------- v0.4 YRC 与 LRC 的合并 ----------

    /// 基本合并：同文本的行挂上逐字，`end` 也采纳 YRC 的显式值。
    #[test]
    fn merge_words_matches_by_text() {
        let mut lrc = parse("[00:00.00]天黑了\n[00:03.00]我走了\n");
        let yrc = parse_yrc("[0,3000](0,600,0)天(600,600,0)黑(1200,900,0)了\n[3000,2500](3000,0,0)我\n");
        merge_words(&mut lrc, &yrc);

        assert_eq!(lrc.lines[0].text, "天黑了");
        let w = lrc.lines[0].words.as_ref().expect("第一行应挂上逐字");
        assert_eq!(w.len(), 3);
        assert_eq!(w[0].end, Duration::from_millis(600));
        assert_eq!(lrc.lines[0].end, Duration::from_millis(3000), "采纳 YRC 的行时长");
    }

    /// **按文本配，不按行号**：LRC 多出一行时不能整体错位。
    ///
    /// # 这条挡的是什么
    ///
    /// 若按行号配，`lrc.lines[1]` 会配上 YRC 的第一行，然后所有行的逐字
    /// 都往前串一位 —— 观感是「高亮永远超前一句」，而文本内容看起来完全正常。
    #[test]
    fn merge_words_survives_extra_lrc_lines() {
        let mut lrc = parse("[00:00.00]天黑了\n[00:01.00][间奏]\n[00:03.00]我走了\n");
        let yrc = parse_yrc("[0,3000](0,600,0)天(600,600,0)黑(1200,900,0)了\n[3000,2000](0,1000,0)我(1000,1000,0)走\n");
        merge_words(&mut lrc, &yrc);
        // LRC 的行：天黑了 / [间奏] / 我走了。YRC 里「我走了」不存在（它是「我走」）
        assert!(lrc.lines[0].words.is_some(), "第一行应配上");
        assert!(lrc.lines[1].words.is_none(), "间奏行不该配上逐字");
        // 「我走了」与「我走」文本不等 ⇒ 配不上，保持行级
        assert!(lrc.lines[2].words.is_none(), "文本不完全相等时不硬配（宁可退化到行级）");
    }

    /// **YRC 与 LRC 时间轴不同源时，逐字段必须平移到 LRC 轴。**
    ///
    /// # 这条挡的是真机缺陷「逐字擦亮没整好」
    ///
    /// 载荷全部取自网易云 v1 真实响应（`id=1945303945` 第 0 行）：
    /// LRC 行头 `[00:25.52]`，YRC 行头 `[35770,2550]` —— 差 10.25 秒。
    /// 若照搬 YRC 绝对时间，`word_progress` 拿 LRC 轴的 `at` 去比 YRC 的
    /// `w.start`，整行 `at < w.start` ⇒ 恒 0 不擦亮。
    ///
    /// 证伪：把 `merge_words` 里的平移删掉（直接 `line.words = src.words.clone()`），
    /// 本测试的第二段断言立刻红。
    #[test]
    fn merge_words_shifts_word_spans_onto_lrc_timeline() {
        let mut lrc = parse("[00:25.52]天黑了\n");
        // 真实载荷：末尾还有一段 (36830,1490,0) 但无文字，解析时被丢弃。
        let yrc = parse_yrc("[35770,2550](35770,440,0)天(36210,300,0)黑(36510,320,0)了(36830,1490,0)\n");
        merge_words(&mut lrc, &yrc);

        let line = &lrc.lines[0];
        let words = line.words.as_ref().expect("应挂上逐字");
        assert_eq!(words.len(), 3, "末尾无文字的段被丢弃，剩三个字");
        // 平移量 = 25520 − 35770 = −10250：
        // 35770→25520、36210→25960、36510→26260。
        assert_eq!(words[0].start, Duration::from_millis(25_520));
        assert_eq!(words[1].start, Duration::from_millis(25_960));
        assert_eq!(words[2].start, Duration::from_millis(26_260));
        // 显式结束也平移到 LRC 轴：35770+2550−10250 = 28070。
        assert_eq!(line.end, Duration::from_millis(28_070));

        // **关键断言**：唱到第二个字的中点时，进度必须约为 0.5。
        // 修复前（不平移）这里恒为 0.0。
        let mid_second = Duration::from_millis(25_960 + 150);
        let p = lrc.word_progress(0, mid_second).expect("应有逐字进度");
        assert!(
            (p - 0.5).abs() < 0.05,
            "第二个字中点进度应约 0.5，实际 {p}（0.0 = 没平移，1.0 = 段时间算错）"
        );
        // 行首一个字都没唱。
        assert_eq!(lrc.word_progress(0, Duration::from_millis(25_000)), Some(0.0));
    }

    /// 副歌里同文本重复出现时，第 k 次的黑配第 k 次。
    ///
    /// 若每次都从头找，所有副歌都会配上第一个实例的时间。
    #[test]
    fn merge_words_consumes_repeated_lines_in_order() {
        let mut lrc = parse("[00:00.00]副歌\n[00:05.00]过渡\n[00:10.00]副歌\n");
        let yrc = parse_yrc(
            "[0,1000](0,500,0)副(500,500,0)歌\n[5000,1000](0,1000,0)过\n[10000,2000](0,1000,0)副(1000,1000,0)歌\n",
        );
        merge_words(&mut lrc, &yrc);
        assert_eq!(lrc.lines[0].end, Duration::from_millis(1000), "第一次副歌取 1s");
        assert_eq!(
            lrc.lines[2].end,
            Duration::from_millis(12000),
            "第二次副歌必须取 12s（不是重复用第一个实例）"
        );
    }

    /// 已有逐字的行不被覆盖。
    #[test]
    fn merge_words_does_not_overwrite_existing() {
        let mut lrc = parse("[00:00.00]天黑了\n");
        lrc.lines[0].words = Some(vec![Word {
            start: Duration::from_millis(999),
            end: Duration::from_millis(1999),
            text: "xxx".into(),
        }]);
        let yrc = parse_yrc("[0,3000](0,600,0)天(600,600,0)黑(1200,900,0)了\n");
        merge_words(&mut lrc, &yrc);
        assert_eq!(lrc.lines[0].words.as_ref().unwrap().len(), 1, "不该被覆盖");
        assert_eq!(
            lrc.lines[0].words.as_ref().unwrap()[0].start,
            Duration::from_millis(999)
        );
    }

    /// 空 YRC 不改变任何东西（不 panic）。
    #[test]
    fn merge_words_with_empty_yrc_is_noop() {
        let mut lrc = parse("[00:00.00]天黑了\n");
        let before = lrc.lines.clone();
        merge_words(&mut lrc, &Lyrics::default());
        assert_eq!(lrc.lines, before);
    }

    /// **文本相同、但没有逐字段**的 YRC 行不该被配上。
    ///
    /// # 这条才是「判据必须是非空」的真正钉子
    ///
    /// 我第一版用 `[0,3000]`（正文也为空）测这件事 —— 它根本配不上，
    /// 所以证伪「判据改回 `is_some()`」时测试不红，那个条件是死代码。
    /// 用 `[0,3000]天黑了`（正文与目标行相同、但无逐字段）才真正踩到判据：
    /// 若判据写成 `is_some()`，`parse_yrc` 给的 `Some(vec![])` 会让它配上，
    /// 目标行的 `words` 变成空 Vec、`end` 被采纳成 3s。
    #[test]
    fn merge_words_skips_matching_text_without_word_spans() {
        let mut lrc = parse("[00:00.00]天黑了\n");
        let yrc = parse_yrc("[0,3000]天黑了\n");
        // 前提：这一行文本对得上，但没有任何逐字段
        assert_eq!(yrc.lines[0].text, "天黑了");
        assert_eq!(yrc.lines[0].words.as_deref(), Some(&[][..]), "前提：空逐字表");

        merge_words(&mut lrc, &yrc);
        assert!(lrc.lines[0].words.is_none(), "文本配上了但没有逐字段 —— 不该挂空 words");
        assert_eq!(lrc.lines[0].end, DEFAULT_TAIL, "没配上就不该采纳它的 end");
    }

    /// 「有行头、有文字、没有逐字段」的行，文字必须保住。
    ///
    /// # 这条挡的是「整句歌词凭空消失」
    ///
    /// 我第一版从 `words_raw` 拼正文，而 `words_raw` 在无逐字段时是空的 ——
    /// 于是 `[0,3000]天黑了` 解出 `text = ""`。界面上就是这一句直接不见。
    #[test]
    fn yrc_keeps_text_when_there_are_no_word_spans() {
        let l = parse_yrc("[0,3000]天黑了\n");
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.lines[0].text, "天黑了", "没有逐字段也要保住文字");
        assert_eq!(l.lines[0].end, Duration::from_millis(3000));
        assert_eq!(l.word_progress(0, Duration::from_millis(1500)), None);
    }

    // ---------- v0.4 YRC 逐字解析 ----------

    /// 基本形状：行头 `[start,dur]`、逐字段 `(s,d,0)字`。
    #[test]
    fn yrc_parses_header_and_words() {
        let l = parse_yrc("[0,3000](0,600,0)天(600,600,0)黑(1200,900,0)了\n");
        assert_eq!(l.lines.len(), 1);
        let line = &l.lines[0];
        assert_eq!(line.text, "天黑了", "正文应是各段文字直接拼接");
        assert_eq!(line.start, Duration::ZERO);
        assert_eq!(line.end, Duration::from_millis(3000), "结束时间取行头时长");

        let words = line.words.as_ref().expect("应有逐字信息");
        assert_eq!(words.len(), 3, "三个字对应三段（末尾那个没有正文的段被丢掉）");
        assert_eq!(words[0].start, Duration::ZERO);
        assert_eq!(words[0].end, Duration::from_millis(600));
        assert_eq!(words[0].chars(), 1);
        assert_eq!(words[0].text, "天");
        assert_eq!(words[2].start, Duration::from_millis(1200));
        assert_eq!(words[2].end, Duration::from_millis(2100));
    }

    /// 段内时间是**绝对值**，原样使用，不许再加行起始。
    ///
    /// # 这条挡的是真机缺陷「逐字擦亮完全不动」
    ///
    /// 我原来写的是「段内时间相对行首，必须加上行起始」，并配了
    /// `[10000,2000](0,500,0)b` 这种**相对形式**的假载荷 —— 于是测试与实现
    /// 共享同一个错误假设，一直绿着。真实载荷（234 行取证，见
    /// [`parse_yrc_words`] 的表格）里段首**恒等于行头**，是绝对时间。
    ///
    /// 照旧实现加行起始会把 10000 变成 20000，`word_progress` 拿播放位置
    /// 去比永远落在所有段之前 ⇒ 恒返回 0 ⇒ 整行不擦亮。
    ///
    /// 证伪：把 `parse_yrc_words` 改回 `line_start_ms + s`，本测试红。
    #[test]
    fn yrc_word_times_are_absolute() {
        let l = parse_yrc("[0,3000](0,600,0)a\n[10000,2000](10000,500,0)b(10500,500,0)c\n");
        let second = &l.lines[1];
        assert_eq!(second.start, Duration::from_millis(10_000));
        let words = second.words.as_ref().unwrap();
        assert_eq!(words[0].start, Duration::from_millis(10_000), "段首原样 = 绝对时间");
        assert_eq!(words[0].end, Duration::from_millis(10_500));
        assert_eq!(words[1].start, Duration::from_millis(10_500), "第二段 = 段首绝对值");
        assert_eq!(words[1].end, Duration::from_millis(11_000));
        // 关键反向断言：绝不能出现「行起 + 段首」那种双重相加的结果。
        assert_ne!(words[0].start, Duration::from_millis(20_000), "不许把行头再加一遍");
    }

    /// 一段覆盖多个字符时 `chars` 要按字数算（实测有 `(73190,..)hoho`）。
    #[test]
    fn yrc_multi_char_segment_counts_all_chars() {
        let l = parse_yrc("[0,2000](0,1000,0)hoho(1000,1000,0)gogo\n");
        let words = l.lines[0].words.as_ref().unwrap();
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].chars(), 4, "hoho 是 4 个字符");
        assert_eq!(words[0].text, "hoho");
        assert_eq!(words[1].chars(), 4);
        assert_eq!(words[1].text, "gogo");
    }

    /// 零时长的段被丢掉，但它的**字符数要并到前一段**——否则擦亮会少几个字。
    #[test]
    fn yrc_zero_duration_words_merge_into_previous() {
        let l = parse_yrc("[0,2000](0,1000,0)ab(1000,1000,0)cd(2000,0,0)ef\n");
        let words = l.lines[0].words.as_ref().unwrap();
        assert_eq!(words.len(), 2, "零长段应被并掉");
        assert_eq!(words[1].chars(), 4, "被并掉的两个字要加到前一段（2+2）");
        assert_eq!(words[1].text, "cdef");
        assert_eq!(l.lines[0].text, "abcdef", "正文仍保留全部文字");
    }

    /// 没有逐字段、但行头有时长的行：保留显式 `end`，`words` 为 `Some(vec![])`。
    #[test]
    fn yrc_header_without_words_keeps_explicit_end() {
        let l = parse_yrc("[2000,1500]\n");
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.lines[0].start, Duration::from_millis(2000));
        assert_eq!(l.lines[0].end, Duration::from_millis(3500));
        // `words` 是 `Some(空 Vec)` 而不是 `None` —— 见 parse_yrc 里的注释：
        // `has_explicit_end()` 的判据是 `words.is_some()`，必须是 Some 才能
        // 让 resolve_ends 别拿「+5 秒」覆盖这个显式 end。
        assert_eq!(l.lines[0].words.as_deref(), Some(&[][..]), "空逐字表，但不是 None");
        assert!(l.lines[0].has_explicit_end());
        assert_eq!(
            l.word_progress(0, Duration::from_millis(2500)),
            None,
            "空逐字表不参与擦亮"
        );
    }

    /// 有逐字段的行，`end` 必须是显式的（不变式：`words.is_some()` ⇒ 显式结束），
    /// 后续 `resolve_ends` 不得覆盖它。
    #[test]
    fn yrc_explicit_end_survives_resolve_ends() {
        let mut l = parse_yrc("[0,1000](0,1000,0)只有一行\n");
        let before = l.lines[0].end;
        l.resolve_ends(Some(Duration::from_secs(300)));
        assert_eq!(l.lines[0].end, before, "显式结束不该被曲目时长覆盖");
        assert!(l.lines[0].has_explicit_end());
    }

    /// `[offset:]` 必须**同时**平移行头与逐字段。
    ///
    /// 只挪行头不挪逐字段，擦亮会在整行开头就冲到 100% —— 这正是「两个
    /// 时间轴各自维护」的典型分野错误。
    ///
    /// 载荷按真实格式写（段首是绝对时间、等于行头，见
    /// [`parse_yrc_words`] 的取证）。
    #[test]
    fn yrc_offset_shifts_words_too() {
        let l = parse_yrc("[offset:500]\n[1000,1000](1000,500,0)a(1500,500,0)b\n");
        assert_eq!(l.offset_ms, 500);
        // 1000 − 500 = 500
        assert_eq!(l.lines[0].start, Duration::from_millis(500));
        assert_eq!(l.lines[0].end, Duration::from_millis(1500));
        let words = l.lines[0].words.as_ref().unwrap();
        assert_eq!(words[0].start, Duration::from_millis(500), "第一段也要提前 500");
        assert_eq!(words[1].start, Duration::from_millis(1000));
        assert_eq!(words[1].end, Duration::from_millis(1500));
    }

    /// 坏输入不 panic：非 YRC 行（LRC 格式、乱码、空行）全部忽略。
    #[test]
    fn yrc_ignores_foreign_lines() {
        let l = parse_yrc("[00:01.00]这是 LRC 不是 YRC\n乱码没有任何括号\n\n[abc,def]x\n");
        assert!(l.lines.is_empty(), "非 YRC 行不该产出歌词");
    }

    /// 零时长的**行头**整行丢掉（没法算擦亮，留着只会让时间轴出现反向区间）。
    #[test]
    fn yrc_skips_zero_duration_header() {
        let l = parse_yrc("[1000,0](0,500,0)a\n[2000,1000](0,1000,0)b\n");
        assert_eq!(l.lines.len(), 1, "零时长行头应被跳过");
        assert_eq!(l.lines[0].text, "b");
    }

    /// YRC 解析出的歌词可以直接算擦亮进度。
    #[test]
    fn yrc_words_drive_word_progress() {
        let l = parse_yrc("[0,2000](0,1000,0)ab(1000,1000,0)cd\n");
        // 1s 整：第一段（2 字）刚结束，共 4 字 ⇒ 0.5
        let p = l.word_progress(0, Duration::from_millis(1000)).unwrap();
        assert!((p - 0.5).abs() < 1e-6, "1s 时应是 2/4 = 0.5，实际 {p}");
        // 1.5s：第二段走一半 ⇒ (2 + 1)/4 = 0.75
        let p = l.word_progress(0, Duration::from_millis(1500)).unwrap();
        assert!((p - 0.75).abs() < 1e-6, "1.5s 时应是 0.75，实际 {p}");
    }

    /// YRC 里的制作人员行同样过滤，且受署名比例保护。
    #[test]
    fn yrc_also_filters_credits() {
        let l = parse_yrc("[0,1000](0,1000,0)作词 : 张三\n[1000,1000](0,1000,0)真歌词\n[2000,1000](0,1000,0)又一句\n");
        assert_eq!(l.lines.len(), 2, "署名行应被滤掉");
        assert_eq!(l.lines[0].text, "真歌词");
    }

    // ---------- 逐字擦亮比例 ----------

    fn line_with_words(spans: &[(u64, u64, usize)]) -> Line {
        Line {
            start: Duration::ZERO,
            end: Duration::from_millis(spans.last().map(|s| s.1).unwrap_or(0)),
            text: "x".repeat(spans.iter().map(|s| s.2).sum()),
            words: Some(
                spans
                    .iter()
                    .map(|&(a, b, c)| Word {
                        start: Duration::from_millis(a),
                        end: Duration::from_millis(b),
                        text: "x".repeat(c.max(1)),
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    /// 没有逐字信息时返回 `None`（调用方按整行渲染，绝不估算）。
    #[test]
    fn word_progress_is_none_without_words() {
        let l = parse("[00:01.00]abc\n");
        assert_eq!(l.word_progress(0, Duration::from_secs(2)), None);
    }

    /// 按字符数加权：多字符的一段要算多个字。
    ///
    /// 实测 YRC 有 `(73190,..)hoho` 这种一次 4 个字符的段，
    /// 若按「每段算一个字」会把进度算慢好几倍。
    #[test]
    fn word_progress_weights_by_char_count() {
        // 两段：3 字（0..1s）+ 5 字（1..2s），共 8 字
        let mut l = Lyrics::default();
        l.lines.push(line_with_words(&[(0, 1000, 3), (1000, 2000, 5)]));
        // 1s 整：第一段刚结束 ⇒ 3/8
        let p = l.word_progress(0, Duration::from_millis(1000)).unwrap();
        assert!((p - 0.375).abs() < 1e-6, "1s 时应是 3/8 = 0.375，实际 {p}");
        // 1.5s：第二段走一半 ⇒ (3 + 2.5)/8
        let p = l.word_progress(0, Duration::from_millis(1500)).unwrap();
        assert!((p - 0.6875).abs() < 1e-6, "1.5s 时应是 5.5/8 = 0.6875，实际 {p}");
        // 2s 之后：全部
        let p = l.word_progress(0, Duration::from_millis(2500)).unwrap();
        assert!((p - 1.0).abs() < 1e-6);
    }

    /// 起唱前是 0、唱完是 1，不越界。
    #[test]
    fn word_progress_stays_in_unit_range() {
        let mut l = Lyrics::default();
        l.lines.push(line_with_words(&[(1000, 2000, 2)]));
        assert_eq!(l.word_progress(0, Duration::ZERO), Some(0.0), "起唱前");
        assert_eq!(l.word_progress(0, Duration::from_secs(9)), Some(1.0), "唱完后");
    }

    /// 越界下标返回 `None` 而不是 panic。
    #[test]
    fn word_progress_handles_bad_index() {
        let l = parse("[00:01.00]a\n");
        assert_eq!(l.word_progress(99, Duration::from_secs(2)), None);
    }

    /// 真实场景：网易云的 tlyric 行数常少于 lrc（有些行没翻译）。
    #[test]
    fn merge_tolerates_missing_translations() {
        let mut base = parse("[00:01.00]a\n[00:02.00]b\n[00:03.00]c\n");
        let trans = parse("[00:02.00]B\n");
        merge_by_time(&mut base, &trans);
        assert_eq!(base.lines[0].text, "a");
        assert_eq!(base.lines[1].text, "b\u{1}B");
        assert_eq!(base.lines[2].text, "c");
    }

    // ---- 批次 1：方括号署名行解析 ----

    /// 方括号里的英文署名会被状态机当成「未知属性」；必须保留成正文，
    /// 再交给行过滤器识别，否则 `[Lyrics by: John]` 会被整条吞掉。
    #[test]
    fn square_bracket_english_credit_is_preserved_then_filtered() {
        let l = parse("[00:00.00][Lyrics by: John]\n[00:01.00]第一句\n[00:02.00]第二句\n[00:03.00]第三句\n");
        assert_eq!(l.lines.len(), 3, "方括号署名应被识别并过滤");
        assert_eq!(l.lines[0].text, "第一句");
    }

    #[test]
    fn square_bracket_chinese_credit_is_filtered() {
        let l = parse("[00:00.00][作词：张三]\n[00:01.00]第一句\n[00:02.00]第二句\n[00:03.00]第三句\n");
        assert_eq!(l.lines.len(), 3, "中文方括号署名应被过滤");
        assert_eq!(l.lines[0].text, "第一句");
    }

    /// `parse_with_options` 必须可关闭署名过滤并返回逐行诊断。
    #[test]
    fn parse_with_options_can_disable_credit_filter_and_reports_lines() {
        let raw = "[00:00.00]作词：张三\n[00:01.00]真歌词\n[00:02.00]又一句\n";
        let options = LineFilterOptions {
            filter_credits: false,
            filter_placeholders: true,
            artist: String::new(),
            title: String::new(),
        };
        let (l, report) = parse_with_options(raw, &options);
        assert_eq!(l.lines.len(), 3, "关闭署名过滤后署名行必须保留");
        assert_eq!(report.decisions.len(), 3);
        assert_eq!(report.decisions[0].kind, LineDecisionKind::Kept);
    }

    /// 占位文本默认过滤；纯音乐提示行保留（用户裁决）。
    #[test]
    fn placeholder_filtering_keeps_instrumental_prompt() {
        let l = parse("[00:00.00]暂无歌词\n[00:01.00]歌词制作中\n[00:02.00]instrumental\n[00:03.00]纯音乐，请欣赏\n");
        assert_eq!(l.lines.len(), 1, "只应留下纯音乐提示行");
        assert_eq!(l.lines[0].text, "纯音乐，请欣赏");
    }

    /// P2-25：分钟数极大导致 `ms * 60_000` 溢出时不得 panic/回绕，
    /// 该标签按纯文本留在同一行的其它有效时间戳上。
    #[test]
    fn huge_timestamp_overflow_is_kept_as_plain_text() {
        let huge = "99999999999999999";
        let l = parse(&format!(
            "[{huge}:00][00:01.00]第一行\n[{huge}:01.500][00:02.00]第二行\n"
        ));
        assert_eq!(l.lines.len(), 2);
        assert_eq!(l.lines[0].start, Duration::from_millis(1_000));
        assert_eq!(l.lines[0].text, format!("[{huge}:00]第一行"));
        assert_eq!(l.lines[1].start, Duration::from_millis(2_000));
        assert_eq!(l.lines[1].text, format!("[{huge}:01.500]第二行"));
    }

    /// P2-25：非法时间戳回退时必须保留自 `[` 起的完整标签文本，
    /// 不能把已解析的分钟/秒数字吃掉（如 `[00:ab]` 变成 `[ab]`）。
    #[test]
    fn invalid_timestamp_fallback_keeps_parsed_digits() {
        let l = parse("[00:ab][00:01.00]A\n[00:01.5x][00:02.00]B\n[12ab][00:03.00]C\n[00:04.00]正常\n");
        assert_eq!(l.lines.len(), 4);
        assert_eq!(l.lines[0].text, "[00:ab]A");
        assert_eq!(l.lines[1].text, "[00:01.5x]B");
        assert_eq!(l.lines[2].text, "[12ab]C");
        assert_eq!(l.lines[3].text, "正常");
    }
}
