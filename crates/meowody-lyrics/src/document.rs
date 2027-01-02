// SPDX-License-Identifier: GPL-3.0-only
// 改编自 af-desktop/AF-Desktop commit 4551aff 的 crates/af-lyrics/src/lib.rs（GPL-3.0-only）：
// 统一时间轴文档模型与解析入口的桥接；把 AF `Document` 转为 Meowody 既有 `Lyrics` 模型。
//! 统一歌词文档引擎（Meowody 桥接层）。
//!
//! 歌词升级 L1 起，Meowody 的解析底座由两部分组成：
//! - 保留的 `lrc.rs` Lyricify 状态机 / `qrc.rs` 标准 3DES / `krc.rs` / `encrypted.rs` 三态密文错误；
//! - 移植自 AF-Desktop `af-lyrics`（commit `4551aff`，GPL-3.0-only）的 [`crate::af_lyrics`]
//!   纯逻辑库：统一时间轴文档模型（LRC/SRT/ASS/YRC/QRC/KRC/Lyricify/TTML）、编码探测、
//!   容器解码（AF QRC 专用 DES 变体优先 → 标准 3DES 回退）、内容分类与伴随译文/音译容差。
//!
//! 本文件把 AF 的 [`af_lyrics::Document`] 转成 Meowody 既有的 [`crate::lrc::Lyrics`]
//! 数据模型（`Word` 已升级为携带真实文本与起止），供检索 worker、本地库与渲染层共用。

use std::time::Duration;

use crate::af_lyrics::{self, Content, Document, Format, ParseError, ParseOptions};
use crate::line_filter::{LineDecision, LineFilterOptions, LineFilterReport, apply_line_filters};
use crate::lrc::{Line, Lyrics, Word};

/// 解析后的统一歌词结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLyrics {
    /// 主歌词（逐行带内嵌译文/音译、背景行标记与逐字）。
    pub lyrics: Lyrics,
    /// 每行译文（与 `lyrics.lines` 等长；无则 `None`）。
    pub translations: Vec<Option<String>>,
    /// 每行音译（同上）。
    pub romanizations: Vec<Option<String>>,
    /// 识别出的主格式。
    pub format: Format,
    /// 内容五态分类：正文 / 仅署名 / 纯音乐 / 确认无歌词 / 缺失。
    pub content: Content,
    /// 是否含逐字时间轴（任一非空 `words`）。
    pub has_word_timing: bool,
    /// Meowody 行过滤的逐行诊断报告。
    pub line_report: LineFilterReport,
}

impl ParsedLyrics {
    /// 逐行判定（诊断页用）。
    pub fn line_decisions(&self) -> &[LineDecision] {
        &self.line_report.decisions
    }

    /// 是否可作为歌词正文显示。
    pub fn has_lyrics(&self) -> bool {
        self.lyrics.lines.iter().any(|l| !l.is_blank())
    }
}

impl From<ParseError> for crate::sources::SourceError {
    fn from(_: ParseError) -> Self {
        crate::sources::SourceError::Shape("歌词载荷无法解析".into())
    }
}

/// 把 AF 文档转换为 Meowody 的 [`ParsedLyrics`]（不做行过滤）。
pub fn document_to_parsed(doc: Document) -> ParsedLyrics {
    let format = doc.format;
    let content = doc.content;
    let mut translations = Vec::with_capacity(doc.lines.len());
    let mut romanizations = Vec::with_capacity(doc.lines.len());
    let mut lines = Vec::with_capacity(doc.lines.len());
    let mut has_word_timing = false;
    let word_timed_format = !matches!(format, Format::Lrc | Format::Srt | Format::Ass);
    for line in doc.lines {
        translations.push(line.translation.clone());
        romanizations.push(line.romanization.clone());
        let words = if line.words.is_empty() {
            // 保留「显式行时长但没有逐字段」的行：单词表为空但 `words: Some(vec![])`
            // 是 Meowody 的既有不变式（`has_explicit_end() ⇔ words.is_some()`）。
            if word_timed_format && line.end_ms > line.start_ms {
                Some(Vec::new())
            } else {
                None
            }
        } else {
            has_word_timing = true;
            Some(
                line.words
                    .into_iter()
                    .map(|w| Word {
                        start: Duration::from_millis(w.start_ms),
                        end: Duration::from_millis(w.end_ms),
                        text: w.text,
                    })
                    .collect(),
            )
        };
        lines.push(Line {
            start: Duration::from_millis(line.start_ms),
            end: Duration::from_millis(line.end_ms),
            text: line.text,
            words,
            is_background: line.is_background,
            translation: line.translation,
            romanization: line.romanization,
        });
    }
    let lyrics = Lyrics {
        lines,
        ..Default::default()
    };
    ParsedLyrics {
        lyrics,
        translations,
        romanizations,
        format,
        content,
        has_word_timing,
        line_report: LineFilterReport::default(),
    }
}

/// 统一解析入口：字节输入（自动 BOM/UTF-16/传统代码页探测、容器与格式分派）。
///
/// `af_options` 提供标题/歌手/时长与内容过滤开关；`line_options` 沿用 Meowody 的行过滤
/// 配置并产出逐行诊断。解析失败返回 [`ParseError`]；调用方须把密文/坏容器视为「没拿到」，
/// 绝不把密文当歌词显示。
pub fn parse_bytes(
    lyrics: &[u8],
    translation: Option<&[u8]>,
    romanization: Option<&[u8]>,
    af_options: ParseOptions<'_>,
    line_options: &LineFilterOptions,
) -> Result<ParsedLyrics, ParseError> {
    let doc = af_lyrics::parse_with_options(lyrics, translation, romanization, af_options)?;
    Ok(apply_meowody_line_filter(document_to_parsed(doc), line_options))
}

/// 本地歌词文件解析入口：识别同一文件内同时间戳双语/三语 LRC/ASS/SRT，
/// 外部伴随译文/音译优先并保留 500ms 容差。
pub fn parse_local_bytes(
    lyrics: &[u8],
    translation: Option<&[u8]>,
    romanization: Option<&[u8]>,
    af_options: ParseOptions<'_>,
    line_options: &LineFilterOptions,
) -> Result<ParsedLyrics, ParseError> {
    let doc = af_lyrics::parse_local_with_options(lyrics, translation, romanization, af_options)?;
    Ok(apply_meowody_line_filter(document_to_parsed(doc), line_options))
}

/// 把 Meowody 既有行过滤诊断接到解析结果上（空文本行保持空行）。
fn apply_meowody_line_filter(mut parsed: ParsedLyrics, line_options: &LineFilterOptions) -> ParsedLyrics {
    let report = apply_line_filters(&mut parsed.lyrics, line_options);
    parsed.line_report = report;
    parsed
}

/// 文本形式的便捷入口（未做编码探测；直接 UTF-8 文本，适用于接口返回的已解码字段）。
pub fn parse_text(
    lyrics: &str,
    translation: Option<&str>,
    romanization: Option<&str>,
    af_options: ParseOptions<'_>,
    line_options: &LineFilterOptions,
) -> Result<ParsedLyrics, ParseError> {
    parse_bytes(
        lyrics.as_bytes(),
        translation.map(str::as_bytes),
        romanization.map(str::as_bytes),
        af_options,
        line_options,
    )
}

/// 对旧单源解析器（Meowody `lrc.rs` 等）产出的歌词做内容五态分类。
///
/// 歌词升级 L4：把内容分类接入仲裁——纯音乐提示/仅署名结果不作为高分提前收口的依据，
/// 让其他来源有机会给出真正歌词；若全部来源都只有提示/署名，仍保留该结果兜底显示。
pub fn classify_content(lyrics: &Lyrics) -> Content {
    let nonblank: Vec<&Line> = lyrics.lines.iter().filter(|line| !line.is_blank()).collect();
    if nonblank.is_empty() {
        return Content::Missing;
    }
    if nonblank
        .iter()
        .all(|line| crate::line_filter::is_instrumental_prompt(&line.text))
    {
        return Content::Instrumental;
    }
    if lyrics.is_credit_only() {
        return Content::CreditsOnly;
    }
    Content::Lyrics
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts<'a>() -> ParseOptions<'a> {
        ParseOptions::default()
    }

    #[test]
    fn parses_yrc_into_words_with_real_text() {
        let parsed = parse_text(
            "[1000,1000](1000,600,0)Hello (1600,400,0)World\n",
            None,
            None,
            opts(),
            &LineFilterOptions::default(),
        )
        .unwrap();
        assert_eq!(parsed.format, Format::Yrc);
        assert!(parsed.has_word_timing);
        let line = &parsed.lyrics.lines[0];
        assert_eq!(line.words.as_ref().unwrap()[0].text, "Hello ");
        assert_eq!(line.words.as_ref().unwrap()[0].chars(), 6);
        // "Hello "（6 字符）唱到一半 ⇒ 3 个字符 / 全行 11 个字符。
        let p = parsed.lyrics.word_progress(0, Duration::from_millis(1300)).unwrap();
        assert!((p - 3.0 / 11.0).abs() < 1e-6, "p={p}");
    }

    #[test]
    fn parses_lrc_with_translation_tolerance() {
        let parsed = parse_text(
            "[00:01.00]one\n[00:05.00]two\n",
            Some("[00:01.20]一\n[00:05.00]二\n"),
            None,
            opts(),
            &LineFilterOptions::default(),
        )
        .unwrap();
        assert_eq!(parsed.translations[0].as_deref(), Some("一"));
        assert_eq!(parsed.translations[1].as_deref(), Some("二"));
        assert_eq!(parsed.lyrics.lines[0].translation.as_deref(), Some("一"));
    }

    #[test]
    fn parses_srt_and_ttml_through_unified_engine() {
        let srt = "1\n00:00:01,000 --> 00:00:03,000\nHello\n\n2\n00:00:04,500 --> 00:00:06,000\nWorld\n";
        let parsed = parse_text(srt, None, None, opts(), &LineFilterOptions::default()).unwrap();
        assert_eq!(parsed.format, Format::Srt);
        assert_eq!(parsed.lyrics.lines.len(), 2);
        assert_eq!(parsed.lyrics.lines[1].start, Duration::from_millis(4500));

        let ttml = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="00:00:01.000" end="00:00:03.000">Hi</p></div></body></tt>"#;
        let parsed = parse_text(ttml, None, None, opts(), &LineFilterOptions::default()).unwrap();
        assert_eq!(parsed.format, Format::Ttml);
        assert_eq!(parsed.lyrics.lines[0].text, "Hi");
    }

    #[test]
    fn qrc_variant_ciphertext_decodes_then_parses() {
        let hex = "C5C78D7D1CC1EA89D2FB3974AC223E9C705A372C03CF6E8353205F9B3AC2F69D7C74D995A964CE777D6772410C61AEABA6D4CE69454C727057FC767AC804E84B";
        let parsed = parse_bytes(hex.as_bytes(), None, None, opts(), &LineFilterOptions::default()).unwrap();
        assert_eq!(parsed.format, Format::Qrc);
        assert_eq!(parsed.lyrics.lines[0].text, "Probe");
        assert!(parsed.has_word_timing);
    }

    #[test]
    fn invalid_container_returns_error_not_ciphertext() {
        let bad = "C5C78D7D1CC1EA89D2FB3974AC223E9C705A372C03CF6E8353205F9B3AC2F69D";
        let r = parse_bytes(bad.as_bytes(), None, None, opts(), &LineFilterOptions::default());
        assert!(r.is_err(), "坏密文必须报错而不是把密文当歌词");
    }

    #[test]
    fn credits_only_content_is_classified() {
        let parsed = parse_text(
            "[00:00.00]作词 : 张三\n[00:01.00]作曲 : 李四\n",
            None,
            None,
            opts(),
            &LineFilterOptions::default(),
        )
        .unwrap();
        assert_eq!(parsed.content, Content::CreditsOnly);
    }
}
