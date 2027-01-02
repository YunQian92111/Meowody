// SPDX-License-Identifier: GPL-3.0-only
//! 酷狗 KRC 解密与逐字解析（批次 6）。
//!
//! # 格式与流程
//!
//! KRC 的传输形式通常是 **base64 字符串**（接口字段 `content` / `krc`），也可以是
//! 已经 base64 解码好的原始字节：
//!
//! 1. base64 解码 → 字节；
//! 2. 前 4 字节为 `krc1` 魔数（部分变体没有魔数，整段都是密文）；
//!    跳过魔数后**逐字节 XOR `0x6c`**；
//! 3. 得到 UTF-8 明文：
//!    - 元数据行：`[ti:歌名]` `[ar:歌手]` `[al:专辑]` `[by:制作]` `[offset:0]`
//!      `[hash:...]` `[id:$...]` `[total:...]` `[sign:...]`；
//!    - 歌词行：`[起始ms,行时长ms]<相对ms,持续ms,0>字<相对ms,持续ms,0>字...`
//! 4. 转成统一的 [`Lyrics`]（[`krc_to_lyrics`]）。
//!
//! # KRC 与 YRC 的差别（别照抄 YRC 的解析）
//!
//! | | YRC（网易云） | KRC（酷狗） |
//! |---|---|---|
//! | 传输 | 明文 | base64（密文 XOR `0x6c`，可能带 `krc1` 魔数） |
//! | 行头 | `[起始,时长]` | `[起始,时长]`（相同） |
//! | 逐字段 | `(绝对ms,持续ms,0)字` —— **绝对** | `<相对ms,持续ms,0>字` —— **相对行首**，且**括号在前** |
//!
//! 所以 KRC 的逐字段**不能**复用 `lrc::parse_yrc_words`（那里是绝对时间 + 圆括号 +
//! 字在前），本模块自带 `<...>字` 扫描器。
//!
//! # 验证边界（如实说明）
//!
//! 截至接入时没有拿到真实 KRC 样本：解密算法按公开格式移植，单测用**合成密文**
//! （同一 XOR + base64 正向构造）验证「base64 → XOR → 解析 → 统一 Lyrics」整条
//! 链路和失败路径，**不等于**线上互操作已被真数据证明。真实载荷解不出时
//! `sources.rs` 会回退到普通 lyric 字段（不会把密文当歌词显示）。

use std::time::Duration;

use base64::Engine;

use crate::lrc::{Line, Lyrics, Word, shift_time};

/// KRC 正文的 XOR 密钥（互操作常量）。
pub const KRC_XOR_KEY: u8 = 0x6c;

/// KRC 密文开头可能的 4 字节魔数（不参与 XOR）。
const KRC_MAGIC: &[u8; 4] = b"krc1";

/// KRC 解码失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KrcError {
    /// 输入为空。
    Empty,
    /// 输入不是合法的 base64。
    BadBase64,
    /// base64 解出来了，但 XOR 之后既不是 UTF-8 也不像 KRC 明文。
    BadPayload,
}

impl std::fmt::Display for KrcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "KRC 载荷为空"),
            Self::BadBase64 => write!(f, "KRC 载荷不是合法 base64"),
            Self::BadPayload => write!(f, "KRC 解密后不是可识别的明文"),
        }
    }
}

impl std::error::Error for KrcError {}

/// 宽松的 base64 解码：容忍换行/空白、缺省 padding、URL-safe 字母表。
pub(crate) fn decode_base64_loose(s: &str) -> Option<Vec<u8>> {
    let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return None;
    }
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    STANDARD
        .decode(&compact)
        .or_else(|_| STANDARD_NO_PAD.decode(&compact))
        .or_else(|_| URL_SAFE.decode(&compact))
        .or_else(|_| URL_SAFE_NO_PAD.decode(&compact))
        .ok()
}

fn xor_with_key(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|b| b ^ KRC_XOR_KEY).collect()
}

/// 把**已经 base64 解码**的 KRC 原始字节解密成明文。
///
/// 同时兼容两种线上变体：
/// - 带 `krc1` 魔数：跳过魔数后 XOR `0x6c`；
/// - 不带魔数：整段 XOR `0x6c`。
///
/// 若两种解法的结果都不像 KRC 明文（没有 `[起始,时长]` 行头 + `<...>` 逐字段），
/// 返回 [`KrcError::BadPayload`]，不把乱码当成功。
pub fn decrypt_krc_bytes(bytes: &[u8]) -> Result<String, KrcError> {
    if bytes.is_empty() {
        return Err(KrcError::Empty);
    }
    let mut candidates: Vec<Vec<u8>> = Vec::with_capacity(2);
    if bytes.starts_with(KRC_MAGIC) {
        candidates.push(xor_with_key(&bytes[KRC_MAGIC.len()..]));
        candidates.push(xor_with_key(bytes));
    } else {
        candidates.push(xor_with_key(bytes));
    }
    for cand in candidates {
        let Ok(text) = String::from_utf8(cand) else {
            continue;
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_string();
        if looks_like_krc_plain(&text) {
            return Ok(text);
        }
    }
    Err(KrcError::BadPayload)
}

/// 解密 base64（或带换行）的 KRC 载荷，返回明文字符串。
///
/// - 输入必须是 base64 文本；已经解成字节的走 [`decrypt_krc_bytes`]；
/// - 空输入 ⇒ [`KrcError::Empty`]；非 base64 ⇒ [`KrcError::BadBase64`]。
pub fn decrypt_krc(input: &str) -> Result<String, KrcError> {
    let s = input.trim().trim_start_matches('\u{feff}').trim();
    if s.is_empty() {
        return Err(KrcError::Empty);
    }
    let bytes = decode_base64_loose(s).ok_or(KrcError::BadBase64)?;
    decrypt_krc_bytes(&bytes)
}

/// 这段文本看起来是不是**明文 KRC**（而不是 LRC / QRC / YRC）。
///
/// 判据：至少有一行是 `[数字,数字]` 行头，且行内至少一个 `<数字,数字...>` 逐字段。
pub fn looks_like_krc_plain(plain: &str) -> bool {
    let plain = plain.strip_prefix('\u{feff}').unwrap_or(plain);
    plain.lines().any(|raw| {
        let raw = raw.trim();
        let Some(rest) = raw.strip_prefix('[') else {
            return false;
        };
        let Some(close) = rest.find(']') else {
            return false;
        };
        let Some((s, d)) = rest[..close].split_once(',') else {
            return false;
        };
        if s.trim().parse::<u64>().is_err() || d.trim().parse::<u64>().is_err() {
            return false;
        }
        let body = &rest[close + 1..];
        let Some(lt) = body.find('<') else {
            return false;
        };
        let Some(gt) = body[lt..].find('>').map(|i| i + lt) else {
            return false;
        };
        let inner = &body[lt + 1..gt];
        let mut parts = inner.split(',');
        matches!(
            (parts.next(), parts.next()),
            (Some(a), Some(b)) if a.trim().parse::<u64>().is_ok() && b.trim().parse::<u64>().is_ok()
        )
    })
}

/// 一行 KRC 的解析结果（纯数据，便于单测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrcLine {
    /// 行首时间（毫秒）。
    pub start_ms: u64,
    /// 行时长（毫秒，来自行头）。
    pub duration_ms: u64,
    /// 这一行的全部文本（逐字段拼接；无逐字段时取行头后的原文）。
    pub text: String,
    /// 逐字段：`(绝对开始ms, 绝对结束ms, 文本)`。
    pub words: Vec<(u64, u64, String)>,
}

/// 扫描 KRC 正文里的逐字段 `<相对ms,持续ms,0>字`。
///
/// 返回 `(绝对开始ms, 绝对结束ms, 文本)`：绝对开始 = 行首 + 相对偏移。
///
/// # 与 QRC / YRC 的顺序都不同
///
/// - QRC：`字(相对ms,持续ms)` —— 字在前、圆括号；
/// - YRC：`(绝对ms,持续ms,0)字` —— 括号在前、圆括号、绝对时间；
/// - KRC：`<相对ms,持续ms,0>字` —— 括号在前、尖括号、**相对行首**。
fn scan_krc_words(body: &str, line_start_ms: u64) -> Vec<(u64, u64, String)> {
    let mut out = Vec::new();
    let mut search = 0usize;
    while let Some(lt_rel) = body[search..].find('<') {
        let lt = search + lt_rel;
        let Some(gt_rel) = body[lt..].find('>') else {
            break;
        };
        let gt = lt + gt_rel;
        let inner = &body[lt + 1..gt];
        let text_start = gt + 1;
        let next_lt = body[text_start..]
            .find('<')
            .map(|r| text_start + r)
            .unwrap_or(body.len());
        let text = &body[text_start..next_lt];
        search = next_lt.max(gt + 1);

        let mut parts = inner.split(',');
        let (Some(s), Some(d)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(s), Ok(d)) = (s.trim().parse::<u64>(), d.trim().parse::<u64>()) else {
            continue;
        };
        // 没有文字的段（纯占位）直接丢。
        if text.trim().is_empty() {
            continue;
        }
        // P2-25：不可信时间戳用 checked_add，溢出则丢弃该段而非 panic/回绕。
        let Some(abs_start) = line_start_ms.checked_add(s) else {
            continue;
        };
        let Some(abs_end) = abs_start.checked_add(d) else {
            continue;
        };
        out.push((abs_start, abs_end, text.to_string()));
    }
    out
}

/// 解析明文 KRC（**不**做 base64 / XOR，输入应是 [`decrypt_krc`] 的结果）。
///
/// 行头是 `[起始ms,行时长ms]`；`[ti:...]` 等元数据行与非法行直接跳过。
pub fn parse_krc(plain: &str) -> Vec<KrcLine> {
    let plain = plain.strip_prefix('\u{feff}').unwrap_or(plain);
    let mut out = Vec::new();
    for raw in plain.lines() {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let Some(rest) = raw.strip_prefix('[') else {
            continue;
        };
        let Some(close) = rest.find(']') else {
            continue;
        };
        let Some((s, d)) = rest[..close].split_once(',') else {
            continue;
        };
        let (Ok(start_ms), Ok(duration_ms)) = (s.trim().parse::<u64>(), d.trim().parse::<u64>()) else {
            continue;
        };
        let body = &rest[close + 1..];

        let raw_words = scan_krc_words(body, start_ms);
        let mut text: String = raw_words.iter().map(|(_, _, t)| t.as_str()).collect();
        if text.trim().is_empty() && raw_words.is_empty() {
            // 没有逐字段的行（`[0,3000]天黑了`）：退回行头之后的原文，不能丢句子。
            text = body.trim().to_string();
        }

        // 零长/反向的段：把字并到前一段（或行首时挂到下一段），不丢字。
        let mut words: Vec<(u64, u64, String)> = Vec::with_capacity(raw_words.len());
        let mut pending_prefix = String::new();
        for (s, e, t) in raw_words {
            if e <= s {
                if let Some(prev) = words.last_mut() {
                    prev.2.push_str(&t);
                } else {
                    pending_prefix.push_str(&t);
                }
                continue;
            }
            let t = if pending_prefix.is_empty() {
                t
            } else {
                format!("{pending_prefix}{t}")
            };
            pending_prefix.clear();
            words.push((s, e, t));
        }

        out.push(KrcLine {
            start_ms,
            duration_ms,
            text,
            words,
        });
    }
    out
}

/// 把明文 KRC 转成统一的 [`Lyrics`]（逐字信息写入每行 `words`）。
///
/// - 行头 `[起始,时长]` 给出显式结束 → `words: Some(..)`（即使没有逐字段也给
///   `Some(vec![])`，与 YRC 同一约定：`words.is_some()` ⇔ 显式 end）；
/// - 行头时长为 0 的行退化为 LRC 式回落（`words: None`，end 交给 `resolve_ends`）；
/// - `[offset:]` 与 LRC 同义，同时平移 `start`/`end`/`words`。
pub fn krc_to_lyrics(plain: &str) -> Lyrics {
    let plain = plain.strip_prefix('\u{feff}').unwrap_or(plain);
    let mut out = Lyrics::default();

    // 元数据（`[ti:...]` 等）。`[哈希]` 这类没有冒号的行头不会被匹配。
    for raw in plain.lines() {
        let s = raw.trim();
        let Some(inner) = s.strip_prefix('[').and_then(|r| r.strip_suffix(']')) else {
            continue;
        };
        let Some((name, value)) = inner.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "ti" => out.title = Some(value.to_string()),
            "ar" => out.artist = Some(value.to_string()),
            "al" => out.album = Some(value.to_string()),
            "by" | "au" => out.by = Some(value.to_string()),
            "offset" => {
                if let Ok(n) = value.parse::<i64>() {
                    out.offset_ms = n;
                }
            }
            _ => {}
        }
    }

    for k in parse_krc(plain) {
        let words: Vec<Word> = k
            .words
            .iter()
            .map(|(s, e, t)| Word {
                start: Duration::from_millis(*s),
                end: Duration::from_millis(*e),
                text: t.clone(),
            })
            .collect();
        let header_end = k.start_ms.saturating_add(k.duration_ms);
        let (end_ms, words_field) = if !words.is_empty() {
            // 逐字段结束比行头更细；行头时长缺失（0）时用最后一个字段的结束兜住。
            let end = if k.duration_ms > 0 {
                header_end
            } else {
                words
                    .iter()
                    .map(|w| w.end.as_millis() as u64)
                    .max()
                    .unwrap_or(k.start_ms)
            };
            (end, Some(words))
        } else if k.duration_ms > 0 {
            (header_end, Some(Vec::new()))
        } else {
            (k.start_ms, None)
        };
        out.lines.push(Line {
            start: Duration::from_millis(k.start_ms),
            end: Duration::from_millis(end_ms),
            text: k.text,
            words: words_field,
            ..Default::default()
        });
    }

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
    out.resolve_ends(None);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// 测试用正向构造：明文 XOR 0x6c（可带 `krc1` 魔数）→ base64。
    fn encrypt_krc(plain: &str, with_magic: bool) -> String {
        let mut bytes = Vec::new();
        if with_magic {
            bytes.extend_from_slice(KRC_MAGIC);
        }
        bytes.extend(plain.as_bytes().iter().map(|b| b ^ KRC_XOR_KEY));
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    // ---------- 解密 ----------

    /// 合成密文（带 `krc1` 魔数）能解回原文，并能一路转成统一 Lyrics。
    #[test]
    fn synthetic_encrypted_krc_roundtrips_to_lyrics() {
        let plain = concat!(
            "[ti:测试歌曲]\n",
            "[ar:测试歌手]\n",
            "[offset:0]\n",
            "[1000,2000]<0,500,0>天<500,500,0>黑<1000,500,0>了\n",
            "[4000,1500]<0,700,0>我<700,800,0>走\n",
        );
        let b64 = encrypt_krc(plain, true);
        let decrypted = decrypt_krc(&b64).expect("应能解密");
        assert_eq!(decrypted, plain);

        let lyrics = krc_to_lyrics(&decrypted);
        assert_eq!(lyrics.title.as_deref(), Some("测试歌曲"));
        assert_eq!(lyrics.artist.as_deref(), Some("测试歌手"));
        assert_eq!(lyrics.lines.len(), 2);
        assert_eq!(lyrics.lines[0].start, ms(1000));
        assert_eq!(lyrics.lines[0].end, ms(3000), "行头 [1000,2000] 给出显式结束");
        assert_eq!(lyrics.lines[0].text, "天黑了");
        let w = lyrics.lines[0].words.as_ref().expect("应有逐字");
        assert_eq!(w.len(), 3);
        // KRC 逐字段是**相对行首**的：绝对 = 1000 + 0/500/1000。
        assert_eq!((w[0].start, w[0].end, w[0].chars()), (ms(1000), ms(1500), 1));
        assert_eq!((w[1].start, w[1].end, w[1].chars()), (ms(1500), ms(2000), 1));
        assert_eq!((w[2].start, w[2].end, w[2].chars()), (ms(2000), ms(2500), 1));
        assert_eq!(lyrics.lines[1].start, ms(4000));
        assert_eq!(lyrics.lines[1].end, ms(5500));
        // 擦亮进度：1500ms 时第一行唱到「黑」的起点 ⇒ 1/3。
        assert_eq!(lyrics.word_progress(0, ms(1500)), Some(1.0 / 3.0));
    }

    /// 没有 `krc1` 魔数的变体：整段 XOR。
    #[test]
    fn decrypt_accepts_variant_without_magic() {
        let plain = "[0,1000]<0,500,0>字<500,500,0>词";
        let b64 = encrypt_krc(plain, false);
        assert_eq!(decrypt_krc(&b64).unwrap(), plain);
    }

    /// 带换行/空格的 base64 与去 padding 也能解。
    #[test]
    fn decrypt_tolerates_whitespace_and_unpadded_base64() {
        let plain = "[0,1000]<0,500,0>字<500,500,0>词";
        let b64 = encrypt_krc(plain, true);
        let wrapped = format!("  {}\n{}\n", &b64[..12], &b64[12..]);
        assert_eq!(decrypt_krc(&wrapped).unwrap(), plain, "换行应被忽略");
        let unpadded = b64.trim_end_matches('=');
        let out = decrypt_krc(unpadded).or_else(|_| {
            // 某些长度下无 padding 也可解；若 base64 引擎仍要求 padding 则恢复后再看。
            decrypt_krc(&format!("{unpadded}{}", "=".repeat((4 - unpadded.len() % 4) % 4)))
        });
        assert_eq!(out.unwrap(), plain);
    }

    #[test]
    fn decrypt_rejects_empty_non_base64_and_garbage() {
        assert_eq!(decrypt_krc(""), Err(KrcError::Empty));
        assert_eq!(decrypt_krc("   \n "), Err(KrcError::Empty));
        assert_eq!(decrypt_krc("这不是 base64!!"), Err(KrcError::BadBase64));
        // 合法 base64 但 XOR 后不是明文。
        let garbage = base64::engine::general_purpose::STANDARD.encode(b"hello world, not krc");
        assert_eq!(decrypt_krc(&garbage), Err(KrcError::BadPayload));
        assert_eq!(decrypt_krc_bytes(&[]), Err(KrcError::Empty));
    }

    // ---------- 明文解析 ----------

    #[test]
    fn parses_line_with_relative_words() {
        let lines = parse_krc("[1000,2000]<0,500,0>天<500,500,0>黑<1000,500,0>了");
        assert_eq!(lines.len(), 1);
        let l = &lines[0];
        assert_eq!((l.start_ms, l.duration_ms), (1000, 2000));
        assert_eq!(l.text, "天黑了");
        assert_eq!(l.words.len(), 3);
        assert_eq!(l.words[0], (1000, 1500, "天".to_string()));
        assert_eq!(l.words[1], (1500, 2000, "黑".to_string()));
        assert_eq!(l.words[2], (2000, 2500, "了".to_string()));
    }

    /// 没有逐字段的行不能丢：文本退回行头后的原文。
    #[test]
    fn line_without_words_keeps_text() {
        let lines = parse_krc("[2000,3000]天黑了");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "天黑了");
        assert!(lines[0].words.is_empty());
    }

    /// 零长段：字不丢 —— 行中并入前一段，行首挂到下一段。
    #[test]
    fn zero_duration_words_are_merged_without_losing_text() {
        let lines = parse_krc("[0,1000]<0,500,0>天<500,0,0>黑<500,500,0>了");
        assert_eq!(lines[0].words.len(), 2);
        assert_eq!(lines[0].words[0].2, "天黑");
        assert_eq!(
            lines[0].text.chars().count(),
            lines[0].words.iter().map(|(_, _, t)| t.chars().count()).sum::<usize>()
        );
    }

    /// 元数据 / 垃圾行 / 空行都不能让解析崩，也不能被当成歌词行。
    #[test]
    fn metadata_and_malformed_lines_are_skipped() {
        let src = concat!(
            "[ti:歌名]\n",
            "[ar:歌手]\n",
            "[hash:abc123]\n",
            "[id:$00000000]\n",
            "[total:12345]\n",
            "\n",
            "这不是行头\n",
            "[1000,2000]<0,500,0>第一句\n",
            "[bad]x\n",
            "[2000,abc]<0,100,0>坏行\n",
            "[3000,1000]第二句\n",
        );
        let lines = parse_krc(src);
        assert_eq!(lines.len(), 2, "只应解析出两行合法歌词行");
        assert_eq!(lines[0].text, "第一句");
        assert_eq!(lines[1].text, "第二句");
        assert_eq!(lines[1].start_ms, 3000);
    }

    /// 明文识别：KRC 认，LRC / QRC / YRC 不认。
    #[test]
    fn looks_like_krc_plain_distinguishes_formats() {
        assert!(looks_like_krc_plain("[1000,2000]<0,500,0>天"));
        assert!(looks_like_krc_plain("[ti:x]\n[0,1000]<0,200,0>a"));
        assert!(!looks_like_krc_plain("[00:01.00]天黑了"), "LRC 不是 KRC");
        assert!(!looks_like_krc_plain("[1000]天(0,300)"), "QRC 不是 KRC");
        assert!(!looks_like_krc_plain("[0,3000](0,600,0)天"), "YRC 不是 KRC");
        assert!(!looks_like_krc_plain("[1000,2000]纯文本没有逐字段"));
        assert!(!looks_like_krc_plain(""));
    }

    // ---------- 统一 Lyrics ----------

    /// 无逐字段的 KRC 行：保留行头给的显式结束（`words: Some(vec![])` 约定）。
    #[test]
    fn krc_to_lyrics_preserves_explicit_end_for_wordless_lines() {
        let l = krc_to_lyrics("[1000,2000]天黑了\n[3000,1000]我走了\n");
        assert_eq!(l.lines.len(), 2);
        assert!(l.lines[0].has_explicit_end(), "行头时长是显式结束");
        assert_eq!(l.lines[0].end, ms(3000));
        assert!(l.lines[0].words.as_ref().unwrap().is_empty());
        assert_eq!(l.lines[1].end, ms(4000));
        assert_eq!(l.word_progress(0, ms(1500)), None, "无逐字段时退回行级渲染");
    }

    /// offset 同时平移行级与逐字段。
    #[test]
    fn krc_to_lyrics_applies_offset_to_words_too() {
        let l = krc_to_lyrics("[offset:1000]\n[2000,1000]<0,500,0>天<500,500,0>黑\n");
        assert_eq!(l.offset_ms, 1000);
        assert_eq!(l.lines[0].start, ms(1000));
        assert_eq!(l.lines[0].end, ms(2000));
        let w = l.lines[0].words.as_ref().unwrap();
        assert_eq!((w[0].start, w[0].end), (ms(1000), ms(1500)));
        assert_eq!((w[1].start, w[1].end), (ms(1500), ms(2000)));
    }

    /// 行头时长为 0 的行：不保留零长度显式结束，退化为 LRC 式回落。
    #[test]
    fn zero_duration_header_falls_back_to_next_start() {
        let l = krc_to_lyrics("[1000,0]天黑了\n[3000,1000]<0,500,0>我走了\n");
        assert_eq!(l.lines.len(), 2);
        assert!(l.lines[0].words.is_none());
        assert_eq!(l.lines[0].end, ms(3000), "零时长行头应回落到下一行 start");
    }

    /// P2-25：极端行头/逐字段时间戳不得让 u64 加法溢出 panic。
    #[test]
    fn krc_timestamp_overflow_does_not_panic() {
        let huge = u64::MAX.to_string();
        let plain = format!("[{huge},{huge}]<0,500,0>天<{huge},300,0>黑\n[1000,1000]<0,500,0>我\n");
        let l = krc_to_lyrics(&plain);
        assert_eq!(l.lines.len(), 2);
        let normal = l.lines.iter().find(|line| line.start == ms(1000)).unwrap();
        let words = normal.words.as_ref().unwrap();
        assert_eq!(words.len(), 1, "溢出的逐字段被丢弃，正常段保留");
        assert_eq!((words[0].start, words[0].end), (ms(1000), ms(1500)));
    }
}
