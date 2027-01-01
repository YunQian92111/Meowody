// SPDX-License-Identifier: GPL-3.0-only
//! 加密 / 特殊编码歌词载荷的统一识别与解码（批次 6）。
//!
//! # 为什么单独一个模块
//!
//! 「加密歌词」有四种形态、三套解码算法，但 `sources.rs` 只关心一件事：
//! **这段字符串是不是特殊载荷？解出来能不能变成统一的 [`Lyrics`]？**
//! 把识别顺序与错误语义集中在这里，QQ / 网易云两个来源就共用同一套判据，
//! 不会出现「QQ 认 KRC、网易云不认」之类的漂移。
//!
//! # 识别顺序（先认标记，再认明文结构，最后才猜密文）
//!
//! 1. 显式标记 `[qrc:...]` / `[krc:...]`（大小写不敏感）；
//! 2. 明文 KRC（`[a,b]<off,dur,0>字`）与明文 QRC（`[a]字(off,dur)`）；
//! 3. QRC hex 密文：偶数长度、全十六进制、长度 ≥ 32 且是 16 的倍数；
//! 4. base64 包装：KRC 密文（`krc1` + XOR `0x6c`）、base64 的 QRC 原始密文字节、
//!    base64 的明文 QRC / 明文 KRC。
//!
//! 返回 `None` 表示「看起来不是特殊载荷」—— 调用方继续按普通 LRC / YRC 处理；
//! 返回 `Some(Err(..))` 表示「**像**特殊载荷但解不出来」—— 调用方**绝不能**把原文
//! 当 LRC 显示（否则界面上会出现一屏密文），应回退到其它字段或当作没拿到歌词。
//!
//! # 验证边界
//!
//! 无真实线上样本：QRC / KRC 的算法按公开实现移植，单测用合成密文往返验证。
//! 见 `qrc.rs` / `krc.rs` 模块文档的「验证边界」。

use std::fmt;

use crate::krc::{self, KrcError};
use crate::lrc::Lyrics;
use crate::qrc::{self, QrcError};

/// 识别出的特殊载荷类型（诊断日志 / 测试用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecialPayloadKind {
    /// 加密 QRC（hex / base64 原始密文 / `[qrc:...]`）。
    Qrc,
    /// 加密 KRC（base64 的 XOR 密文 / `[krc:...]`）。
    Krc,
    /// 明文 QRC。
    PlainQrc,
    /// 明文 KRC。
    PlainKrc,
}

impl SpecialPayloadKind {
    /// 日志/诊断里的短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Qrc => "qrc",
            Self::Krc => "krc",
            Self::PlainQrc => "plain-qrc",
            Self::PlainKrc => "plain-krc",
        }
    }
}

/// 解出来的特殊载荷：统一成 [`Lyrics`]（未做行过滤，调用方按选项过滤）。
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedSpecialLyrics {
    /// 载荷种类。
    pub kind: SpecialPayloadKind,
    /// 统一后的歌词（逐字在每行 `words` 里；end 已解析好）。
    pub lyrics: Lyrics,
}

impl DecodedSpecialLyrics {
    /// 是否带逐字时间（至少一行有非空 `words`）。
    pub fn has_word_timing(&self) -> bool {
        self.lyrics
            .lines
            .iter()
            .any(|l| l.words.as_ref().is_some_and(|w| !w.is_empty()))
    }
}

/// 特殊载荷解码失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecialPayloadError {
    /// QRC 解密 / 解压 / 解析失败。
    Qrc(QrcError),
    /// KRC base64 / XOR / 解析失败。
    Krc(KrcError),
    /// 解出来了，但没有任何歌词行（例如只有元数据）。
    Empty,
    /// 带 `[qrc:...]` / `[krc:...]` 标记，但标记里的内容既不是 hex 也不是 base64。
    Unrecognized,
}

impl fmt::Display for SpecialPayloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Qrc(e) => write!(f, "QRC 解码失败：{e}"),
            Self::Krc(e) => write!(f, "KRC 解码失败：{e}"),
            Self::Empty => write!(f, "特殊载荷解码后没有歌词行"),
            Self::Unrecognized => write!(f, "带标记的特殊载荷内容无法识别（hex/base64 都不是）"),
        }
    }
}

impl std::error::Error for SpecialPayloadError {}

impl From<QrcError> for SpecialPayloadError {
    fn from(e: QrcError) -> Self {
        Self::Qrc(e)
    }
}

impl From<KrcError> for SpecialPayloadError {
    fn from(e: KrcError) -> Self {
        Self::Krc(e)
    }
}

/// 去掉 `[qrc:...]` / `[krc:...]` 包装，返回冒号后、末尾 `]` 之前的内容。
///
/// 只在**整段**就是一个 `[...]` 时认（`[qrc:...]` 独占整个字符串）；
/// 普通 LRC 行 `[00:01.00]...` 的冒号前是 `00`，不会误认。
fn strip_marker<'a>(s: &'a str, tag: &str) -> Option<&'a str> {
    let t = s.trim();
    if t.len() < 2 || !t.starts_with('[') || !t.ends_with(']') {
        return None;
    }
    let inner = &t[1..t.len() - 1];
    let (name, rest) = inner.split_once(':')?;
    if name.trim().eq_ignore_ascii_case(tag) {
        let rest = rest.trim();
        if rest.is_empty() { None } else { Some(rest) }
    } else {
        None
    }
}

/// 像不像 QRC 的十六进制密文：全 hex、长度 ≥ 32、且是 16 的倍数。
///
/// 16 个 hex 字符 = 8 字节 = 一个 3DES 块；密文只有一块时 zlib 解不出东西，
/// 所以门槛放在 32 个 hex 字符（两块）。普通 LRC 一定带 `[`，不会落进来。
fn looks_like_qrc_hex(s: &str) -> bool {
    let n = s.len();
    n >= 32 && n.is_multiple_of(16) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 像不像 base64 文本（标准或 URL-safe 字母表，可带 ≤2 个 `=`）。
fn looks_like_base64(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 16 {
        return false;
    }
    let pad = b.iter().rev().take_while(|&&c| c == b'=').count();
    if pad > 2 || b.len() - pad == 0 {
        return false;
    }
    b[..b.len() - pad]
        .iter()
        .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'-' | b'_'))
}

/// 收尾：把 [`Lyrics`] 包成 `Some(Ok(..))`；没有行则 `Some(Err(Empty))`。
fn finish(kind: SpecialPayloadKind, lyrics: Lyrics) -> Option<Result<DecodedSpecialLyrics, SpecialPayloadError>> {
    if lyrics.lines.is_empty() {
        return Some(Err(SpecialPayloadError::Empty));
    }
    Some(Ok(DecodedSpecialLyrics { kind, lyrics }))
}

/// 解 QRC 密文（hex 或 base64 原始字节）成统一 Lyrics。
fn decode_qrc_cipher(inner: &str) -> Result<DecodedSpecialLyrics, SpecialPayloadError> {
    let inner = inner.trim();
    let plain = if looks_like_qrc_hex(inner) {
        qrc::decrypt_qrc(inner)?
    } else if let Some(bytes) = krc::decode_base64_loose(inner) {
        qrc::decrypt_qrc_bytes(&bytes)?
    } else {
        return Err(SpecialPayloadError::Unrecognized);
    };
    finish(SpecialPayloadKind::Qrc, qrc::qrc_to_lyrics(&plain)).unwrap_or(Err(SpecialPayloadError::Empty))
}

/// 解 KRC 载荷（base64 密文 / 明文 KRC）成统一 Lyrics。
fn decode_krc_payload(inner: &str) -> Result<DecodedSpecialLyrics, SpecialPayloadError> {
    let inner = inner.trim();
    if krc::looks_like_krc_plain(inner) {
        return finish(SpecialPayloadKind::PlainKrc, krc::krc_to_lyrics(inner))
            .unwrap_or(Err(SpecialPayloadError::Empty));
    }
    if let Ok(plain) = krc::decrypt_krc(inner) {
        return finish(SpecialPayloadKind::Krc, krc::krc_to_lyrics(&plain)).unwrap_or(Err(SpecialPayloadError::Empty));
    }
    if let Some(bytes) = krc::decode_base64_loose(inner) {
        if let Ok(text) = String::from_utf8(bytes) {
            let t = text.strip_prefix('\u{feff}').unwrap_or(&text).trim();
            if krc::looks_like_krc_plain(t) {
                return finish(SpecialPayloadKind::PlainKrc, krc::krc_to_lyrics(t))
                    .unwrap_or(Err(SpecialPayloadError::Empty));
            }
            if qrc::looks_like_qrc_plain(t) {
                return finish(SpecialPayloadKind::PlainQrc, qrc::qrc_to_lyrics(t))
                    .unwrap_or(Err(SpecialPayloadError::Empty));
            }
        }
        return Err(SpecialPayloadError::Krc(KrcError::BadPayload));
    }
    Err(SpecialPayloadError::Unrecognized)
}

/// 尝试把 `raw` 当作「加密 / 特殊编码」歌词载荷解码。
///
/// # 返回值语义（调用方必须按这三种情况分支）
///
/// - `None`：看起来**不是**特殊载荷 —— 按普通 LRC / YRC 处理；
/// - `Some(Ok(decoded))`：确认是特殊载荷并成功解出统一 [`Lyrics`]；
/// - `Some(Err(err))`：**像**特殊载荷但解不出来 —— 绝不能把原文当 LRC 显示；
///   应回退到普通 `lyric` 字段，或按「没拿到歌词」处理。
///
/// 本函数**不做**行过滤（署名/占位）：调用方拿到 `decoded.lyrics` 后按
/// [`crate::line_filter::apply_line_filters`] 的选项处理，并重新 `resolve_ends(None)`。
pub fn decode_special_payload(raw: &str) -> Option<Result<DecodedSpecialLyrics, SpecialPayloadError>> {
    let s = raw.trim();
    let s = s.strip_prefix('\u{feff}').unwrap_or(s).trim();
    if s.is_empty() {
        return None;
    }

    // 1) 显式标记。
    if let Some(inner) = strip_marker(s, "qrc") {
        if qrc::looks_like_qrc_plain(inner) {
            return finish(SpecialPayloadKind::PlainQrc, qrc::qrc_to_lyrics(inner));
        }
        return Some(decode_qrc_cipher(inner));
    }
    if let Some(inner) = strip_marker(s, "krc") {
        return Some(decode_krc_payload(inner));
    }

    // 2) 明文结构。
    if krc::looks_like_krc_plain(s) {
        return finish(SpecialPayloadKind::PlainKrc, krc::krc_to_lyrics(s));
    }
    if qrc::looks_like_qrc_plain(s) {
        return finish(SpecialPayloadKind::PlainQrc, qrc::qrc_to_lyrics(s));
    }

    // 3) QRC hex 密文。
    if looks_like_qrc_hex(s) {
        return Some(match qrc::decrypt_qrc(s) {
            Ok(plain) => {
                finish(SpecialPayloadKind::Qrc, qrc::qrc_to_lyrics(&plain)).unwrap_or(Err(SpecialPayloadError::Empty))
            }
            Err(e) => Err(SpecialPayloadError::Qrc(e)),
        });
    }

    // 4) base64 包装。
    if looks_like_base64(s) && !s.contains(char::is_whitespace) {
        // 4a) KRC 密文（krc1 + XOR 0x6c）。
        if let Ok(plain) = krc::decrypt_krc(s) {
            return finish(SpecialPayloadKind::Krc, krc::krc_to_lyrics(&plain));
        }
        if let Some(bytes) = krc::decode_base64_loose(s) {
            // 4b) base64(QRC 原始密文字节)：3DES → zlib → 明文 QRC。
            if let Ok(text) = qrc::decrypt_qrc_bytes(&bytes)
                && !text.trim().is_empty()
            {
                return Some(
                    finish(SpecialPayloadKind::Qrc, qrc::qrc_to_lyrics(&text))
                        .unwrap_or(Err(SpecialPayloadError::Empty)),
                );
            }
            // 4c) base64(明文 QRC / 明文 KRC)。
            if let Ok(text) = String::from_utf8(bytes) {
                let t = text.strip_prefix('\u{feff}').unwrap_or(&text).trim();
                if krc::looks_like_krc_plain(t) {
                    return finish(SpecialPayloadKind::PlainKrc, krc::krc_to_lyrics(t));
                }
                if qrc::looks_like_qrc_plain(t) {
                    return finish(SpecialPayloadKind::PlainQrc, qrc::qrc_to_lyrics(t));
                }
            }
        }
        // base64 但解出来不是 QRC / KRC：不归本模块管
        // （可能是普通 base64 的 LRC，由调用方自己的 base64 解码处理）。
        return None;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::krc::KRC_XOR_KEY;
    use crate::qrc::QRC_KEY;

    fn ms(n: u64) -> std::time::Duration {
        std::time::Duration::from_millis(n)
    }

    /// 合成 QRC 密文（hex）：明文 → zlib → 3DES-ECB → hex。
    fn encrypt_qrc_hex(plain: &str) -> String {
        use des::TdesEde3;
        use des::cipher::{BlockCipherEncrypt, KeyInit, array::Array};
        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use std::io::Write;

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(plain.as_bytes()).unwrap();
        let mut data = enc.finish().unwrap();
        let rem = data.len() % 8;
        if rem != 0 {
            data.resize(data.len() + (8 - rem), 0);
        }
        let key = Array::try_from(&QRC_KEY[..]).unwrap();
        let cipher = TdesEde3::new(&key);
        for chunk in data.as_chunks_mut::<8>().0 {
            let mut block = Array::try_from(&chunk[..]).unwrap();
            cipher.encrypt_block(&mut block);
            chunk.copy_from_slice(&block);
        }
        data.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// 合成 QRC 原始密文字节（给 base64 包装变体用）。
    fn encrypt_qrc_bytes(plain: &str) -> Vec<u8> {
        let hex = encrypt_qrc_hex(plain);
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    /// 合成 KRC 密文（base64）：`krc1` + XOR → base64。
    fn encrypt_krc_b64(plain: &str, with_magic: bool) -> String {
        use base64::Engine;
        let mut bytes = Vec::new();
        if with_magic {
            bytes.extend_from_slice(b"krc1");
        }
        bytes.extend(plain.as_bytes().iter().map(|b| b ^ KRC_XOR_KEY));
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    const QRC_PLAIN: &str =
        "[ti:测试]\n[1000]天(0,300)黑(300,300)了(600,400)\n[3000]我(0,500)走(500,500)了(1000,300)\n";
    const KRC_PLAIN: &str =
        "[ti:测试]\n[1000,2000]<0,500,0>天<500,500,0>黑<1000,500,0>了\n[4000,1500]<0,700,0>我<700,800,0>走\n";

    #[test]
    fn qrc_hex_payload_decodes_to_lyrics_with_words() {
        let hex = encrypt_qrc_hex(QRC_PLAIN);
        let got = decode_special_payload(&hex).expect("hex 应被识别").expect("应能解码");
        assert_eq!(got.kind, SpecialPayloadKind::Qrc);
        assert!(got.has_word_timing());
        assert_eq!(got.lyrics.title.as_deref(), Some("测试"));
        assert_eq!(got.lyrics.lines.len(), 2);
        assert_eq!(got.lyrics.lines[0].start, ms(1000));
        assert_eq!(got.lyrics.lines[0].end, ms(2000));
        assert_eq!(got.lyrics.lines[0].text, "天黑了");
        assert_eq!(got.lyrics.lines[1].words.as_ref().unwrap()[2].end, ms(4300));
    }

    #[test]
    fn qrc_base64_cipher_and_marked_forms_decode() {
        use base64::Engine;
        let raw = encrypt_qrc_bytes(QRC_PLAIN);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
        let got = decode_special_payload(&b64).expect("base64 密文应被识别").unwrap();
        assert_eq!(got.kind, SpecialPayloadKind::Qrc);
        assert_eq!(got.lyrics.lines.len(), 2);

        // `[qrc:hex]` 标记。
        let hex = encrypt_qrc_hex(QRC_PLAIN);
        let marked = format!("[qrc:{hex}]");
        let got = decode_special_payload(&marked).unwrap().unwrap();
        assert_eq!(got.kind, SpecialPayloadKind::Qrc);
        assert_eq!(got.lyrics.lines.len(), 2);

        // 大小写不敏感。
        let marked_upper = format!("[QRC:{hex}]");
        assert!(decode_special_payload(&marked_upper).unwrap().is_ok());

        // `[qrc:...]` 里直接放明文 QRC。
        let marked_plain = format!("[qrc:{}]", QRC_PLAIN.trim());
        let got = decode_special_payload(&marked_plain).unwrap().unwrap();
        assert_eq!(got.kind, SpecialPayloadKind::PlainQrc);
        assert_eq!(got.lyrics.lines.len(), 2);
    }

    #[test]
    fn krc_base64_payload_decodes_to_lyrics_with_words() {
        for with_magic in [true, false] {
            let b64 = encrypt_krc_b64(KRC_PLAIN, with_magic);
            let got = decode_special_payload(&b64)
                .expect("KRC base64 应被识别")
                .expect("应能解码");
            assert_eq!(got.kind, SpecialPayloadKind::Krc, "magic={with_magic}");
            assert!(got.has_word_timing());
            assert_eq!(got.lyrics.lines.len(), 2);
            assert_eq!(got.lyrics.lines[0].start, ms(1000));
            assert_eq!(got.lyrics.lines[0].end, ms(3000));
            assert_eq!(got.lyrics.lines[0].text, "天黑了");
            let w = got.lyrics.lines[0].words.as_ref().unwrap();
            assert_eq!((w[0].start, w[0].end), (ms(1000), ms(1500)));
            assert_eq!((w[2].start, w[2].end), (ms(2000), ms(2500)));
            assert_eq!(got.lyrics.lines[1].end, ms(5500));
        }
    }

    #[test]
    fn krc_marked_and_plain_forms_decode() {
        let b64 = encrypt_krc_b64(KRC_PLAIN, true);
        let marked = format!("[krc:{b64}]");
        let got = decode_special_payload(&marked).unwrap().unwrap();
        assert_eq!(got.kind, SpecialPayloadKind::Krc);

        let got = decode_special_payload(KRC_PLAIN).unwrap().unwrap();
        assert_eq!(got.kind, SpecialPayloadKind::PlainKrc);
        assert_eq!(got.lyrics.lines.len(), 2);
        assert!(got.has_word_timing());

        // base64(明文 KRC)。
        use base64::Engine;
        let plain_b64 = base64::engine::general_purpose::STANDARD.encode(KRC_PLAIN);
        let got = decode_special_payload(&plain_b64).unwrap().unwrap();
        assert_eq!(got.kind, SpecialPayloadKind::PlainKrc);
        assert_eq!(got.lyrics.lines.len(), 2);
    }

    #[test]
    fn plain_qrc_text_is_recognized() {
        let got = decode_special_payload(QRC_PLAIN).unwrap().unwrap();
        assert_eq!(got.kind, SpecialPayloadKind::PlainQrc);
        assert_eq!(got.lyrics.lines.len(), 2);
        assert!(got.has_word_timing());
        // QRC 无逐字段的退化行也保留。
        let got = decode_special_payload("[1000]天黑了\n[3000]我走了\n").unwrap().unwrap();
        assert_eq!(got.kind, SpecialPayloadKind::PlainQrc);
        assert_eq!(got.lyrics.lines.len(), 2);
        assert!(!got.has_word_timing());
        assert_eq!(got.lyrics.lines[0].end, ms(3000));
    }

    /// 普通 LRC / YRC / 空串 ⇒ `None`（调用方按普通文本处理）。
    #[test]
    fn ordinary_lrc_and_yrc_are_not_special() {
        assert!(decode_special_payload("[00:01.00]天黑了\n[00:03.00]我走了\n").is_none());
        assert!(decode_special_payload("[0,3000](0,600,0)天(600,600,0)黑\n").is_none());
        assert!(decode_special_payload("").is_none());
        assert!(decode_special_payload("   \n").is_none());
        assert!(decode_special_payload("\u{feff}").is_none());
        assert!(decode_special_payload("作词：张三\n作曲：李四\n").is_none());
        // 百度/QQ 的 JSON 制作人行。
        assert!(decode_special_payload("{\"t\":0,\"c\":[{\"tx\":\"作词: 张三\"}]}\n").is_none());
    }

    /// 看起来是密文但解不出来 ⇒ `Some(Err)`，**不是** `None`。
    /// （否则调用方会把密文交给 LRC 解析器 —— 结果虽为空，但错误原因就丢了。）
    #[test]
    fn undecodable_ciphertext_reports_some_err_not_none() {
        // 长度合法（32 hex = 16 字节 = 两块）但 3DES 后不是 zlib。
        let garbage = "00000000000000000000000000000000";
        match decode_special_payload(garbage) {
            Some(Err(SpecialPayloadError::Qrc(_))) => {}
            other => panic!("应报 QRC 解码失败，实际 {other:?}"),
        }
        // 合法 hex 但长度不是 16 的倍数 ⇒ 不算 QRC 密文候选（走 base64 分支也解不出）⇒ None。
        assert!(decode_special_payload("00112233445566778899aabbccddeeff0").is_none());

        // `[krc:...]` 里是乱码。
        match decode_special_payload("[krc:这不是base64!!!]") {
            Some(Err(_)) => {}
            other => panic!("带 krc 标记的乱码应报错，实际 {other:?}"),
        }
    }

    /// 明文 QRC 只有元数据没有歌词行 ⇒ `Some(Err(Empty))`。
    #[test]
    fn metadata_only_plain_qrc_is_empty_error() {
        // `[ti:...]` 本身不满足 looks_like_qrc_plain（没有带括号的字段）⇒ None。
        assert!(decode_special_payload("[ti:只有元数据]\n[ar:某人]\n").is_none());
        // 带一个逐字段行但文本为空 ⇒ 会有行，不算 Empty；真正 Empty 来自加密路径。
        let hex = encrypt_qrc_hex("[ti:只有元数据]\n");
        match decode_special_payload(&hex) {
            Some(Err(SpecialPayloadError::Empty)) => {}
            other => panic!("解密后无歌词行应报 Empty，实际 {other:?}"),
        }
    }
}
