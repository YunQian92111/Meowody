// SPDX-License-Identifier: GPL-3.0-only
//! QQ 音乐 QRC 解密与逐字解析。
//!
//! # 状态（批次 6 接入）
//!
//! 批次 6 起本模块接入 `sources.rs`：QQ 的 `qrc` 字段、以及主歌词字段里出现的
//! 加密 QRC（hex / base64 / `[qrc:...]` 标记）会先经 [`decrypt_qrc`] 解密，
//! 再用 [`parse_qrc`] / [`qrc_to_lyrics`] 转成统一的 [`Lyrics`]。
//!
//! # 验证边界（如实说明）
//!
//! 截至接入时，**仍然没有拿到过真实的 QRC 载荷**（QQ 侧实测 `qrc` 字段 len 0、
//! crypt=0，见 `sources.rs` 的 `QqLyricData`）。因此：
//! - 解密流程按公开参考实现移植，**没有真实样本逐字节核对**；
//! - 本模块的往返测试用**合成加密**（测试里用同一把密钥正向 3DES + zlib）
//!   验证「解密 → 解压 → 解析 → 统一 `Lyrics`」整条链路，以及各条失败路径；
//! - 真实载荷若解不出来，`sources.rs` 会回退到普通 `lyric` 字段（绝不把密文
//!   当歌词显示），并在 debug 日志里留下原因。
//!
//! # 格式与流程
//!
//! 依据 Lyricify-Lyrics-Helper（Apache-2.0，算法移植 + 标注来源）：
//!
//! 1. 十六进制字符串 → 字节数组；
//! 2. **3DES 解密**（ECB，密钥是硬编码 ASCII `!@#)(*$%123ZXC!@!@#)(NHL`）；
//! 3. **zlib 解压**；
//! 4. 去掉 UTF-8 BOM；
//! 5. 得到明文 QRC：`[行首时间]字(开始ms,持续ms)字(开始ms,持续ms)...`
//!
//! 3DES 用 RustCrypto 的 `des` crate、zlib 用 `flate2` —— **不自己写 DES**
//! （参考实现里的 `DESHelper.cs` 只是因为 C# 那边不想引第三方）。
//!
//! # 为什么 QRC 的解析不复用 `lrc::parse_yrc`
//!
//! 两者逐字段格式相同（`(开始ms,持续ms)`），但**行首时间格式不同**：
//! YRC 是 `[起始ms,行时长ms]`，QRC 是 `[起始ms]`（行时长要由逐字段的最后一个
//! 音节推出来）。所以这里只复用「逐字段扫描」那部分思路，行头单独解析。

use std::io::Read;
use std::time::Duration;

use crate::lrc::{Line, Lyrics, Word, shift_time};

/// QRC 的 3DES 密钥（互操作常量，来源见模块注释）。
///
/// 24 字节 = 3DES 的三把 8 字节密钥。属于「互操作常量」而非可版权内容，
/// 但按纪律仍标注来源：Lyricify-Lyrics-Helper（Apache-2.0）`Decrypter.cs`。
pub const QRC_KEY: &[u8; 24] = b"!@#)(*$%123ZXC!@!@#)(NHL";

/// 解密失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrcError {
    /// 十六进制串非法（奇数长度 / 非 hex 字符）。
    BadHex,
    /// 密文长度不是 8 的倍数（3DES 块大小）。
    BadBlockLen,
    /// 3DES 解密失败。
    Des(String),
    /// zlib 解压失败（载荷不是 zlib，或密钥/流程不对）。
    Inflate(String),
}

impl std::fmt::Display for QrcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadHex => write!(f, "QRC 载荷不是合法十六进制"),
            Self::BadBlockLen => write!(f, "QRC 密文长度不是 8 的倍数"),
            Self::Des(m) => write!(f, "QRC 3DES 解密失败：{m}"),
            Self::Inflate(m) => write!(f, "QRC zlib 解压失败：{m}"),
        }
    }
}

impl std::error::Error for QrcError {}

/// 十六进制串 → 字节（**不**接受 `0x` 前缀与空白）。
fn decode_hex(s: &str) -> Result<Vec<u8>, QrcError> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return Err(QrcError::BadHex);
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16).ok_or(QrcError::BadHex)?;
        let lo = (pair[1] as char).to_digit(16).ok_or(QrcError::BadHex)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

/// 解密 QRC 载荷（十六进制字符串），返回明文（已去 BOM）。
///
/// 等价于 [`decrypt_qrc_bytes`] 的「hex → 字节」前置步骤。
///
/// # 3DES 用 ECB
///
/// 参考实现用的是无 IV 的逐块解密（等价于 ECB）。3DES-ECB 对**结构化文本**
/// 有已知的块重复问题，但这里密文只用于还原歌词、且每个块独立解密即可，
/// 与参考实现保持一致 —— **不要擅自改成 CBC**，那会让输出与参考实现对不上，
/// 而在「没有真样本」的前提下无法判断谁对。
pub fn decrypt_qrc(hex_payload: &str) -> Result<String, QrcError> {
    let data = decode_hex(hex_payload)?;
    decrypt_qrc_bytes(&data)
}

/// 解密 QRC 载荷（**已经解好 hex 的原始密文字节**），返回明文（已去 BOM）。
///
/// 单独拆出来是为了兼容 QQ 接口把 `qrc` 字段直接给成 base64（而不是 hex）
/// 的变体：调用方先 base64 解码拿到字节，再进这里。
pub fn decrypt_qrc_bytes(data: &[u8]) -> Result<String, QrcError> {
    use des::TdesEde3;
    use des::cipher::{BlockCipherDecrypt, KeyInit, array::Array};

    let mut data = data.to_vec();
    if data.is_empty() {
        return Ok(String::new());
    }
    if !data.len().is_multiple_of(8) {
        return Err(QrcError::BadBlockLen);
    }

    // 密钥与块都用 `try_from`（`cipher` 0.5 已弃用 `from_slice` / `clone_from_slice`）。
    let key = Array::try_from(&QRC_KEY[..]).map_err(|e| QrcError::Des(e.to_string()))?;
    let cipher = TdesEde3::new(&key);
    // 逐块解密（ECB 语义）。`cipher` 0.5 的 `BlockCipherDecrypt::decrypt_block`
    // 吃 `&mut Block<Self>`（8 字节），按块切即可，语义与参考实现一致。
    for chunk in data.as_chunks_mut::<8>().0 {
        let mut block = Array::try_from(&chunk[..]).map_err(|e| QrcError::Des(e.to_string()))?;
        cipher.decrypt_block(&mut block);
        chunk.copy_from_slice(&block);
    }

    /// QRC 解密后 zlib 解压的字节上限（P2-25：防解压炸弹 OOM）。
    ///
    /// 一首 10 分钟逐字歌词的 QRC 明文约几十 KB；8 MiB 留足余量。
    const MAX_INFLATE_BYTES: u64 = 8 * 1024 * 1024;

    // zlib 解压。`ZlibDecoder` 吃的是 zlib 头（不是裸 deflate），与参考实现一致。
    // P2-25：多读 1 字节以便**触顶即拒绝**（而不是静默截断成半截歌词）。
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(&data[..])
        .take(MAX_INFLATE_BYTES + 1)
        .read_to_end(&mut out)
        .map_err(|e| QrcError::Inflate(e.to_string()))?;
    if out.len() as u64 > MAX_INFLATE_BYTES {
        return Err(QrcError::Inflate(format!(
            "解压后超过 {MAX_INFLATE_BYTES} 字节上限，拒绝解压炸弹"
        )));
    }

    let text = String::from_utf8_lossy(&out).into_owned();
    // 去 UTF-8 BOM（参考实现第 4 步）。
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

/// 一行 QRC 的解析结果（**纯数据**，便于单测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrcLine {
    /// 行首时间（毫秒）。
    pub start_ms: u64,
    /// 这一行的全部文本（逐字段拼接）。
    pub text: String,
    /// 逐字段：`(绝对开始ms, 绝对结束ms, 文本)`。
    pub words: Vec<(u64, u64, String)>,
}

/// 解析明文 QRC。
///
/// # 格式
///
/// `[起始ms]字(开始ms,持续ms)字(开始ms,持续ms)...`
///
/// 与 YRC 的差别只有行头：YRC 是 `[起始ms,行时长ms]`（行时长显式给出），
/// QRC 是 `[起始ms]`（行时长由最后一个音节推出）。
///
/// # 逐字段时间是**绝对值**还是相对值
///
/// QRC 的 `(开始ms,持续ms)` 里**开始是相对行首的**（与 YRC 一致）。
/// 参考实现的 `QrcParser` 也是这么算的。
///
/// # 退化行
///
/// - 没有逐字段的行（`[0]天黑了`）仍然保留，文本取行头之后的原文
///   —— 否则整句会凭空消失（`parse_yrc` 里踩过同一个坑）。
/// - 零时长 / 反向的段：丢时间但**把字并到前一段**，不丢字。
pub fn parse_qrc(plain: &str) -> Vec<QrcLine> {
    let mut out = Vec::new();
    // 去 BOM：`decrypt_qrc` 已经去过一次，但直接调 `parse_qrc`（单测、将来的
    // 本地 `.qrc` 文件）时输入可能带 BOM。带 BOM 时第一行会以 `\u{feff}[` 开头，
    // `strip_prefix('[')` 直接不匹配 ⇒ **整行被丢掉**（实测只剩 1 行而不是 2 行）。
    let plain = plain.strip_prefix('\u{feff}').unwrap_or(plain);
    for raw in plain.lines() {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        // 行头 `[起始ms]`（QRC 没有行时长，只有起始）。
        let Some(rest) = raw.strip_prefix('[') else {
            continue;
        };
        let Some(close) = rest.find(']') else {
            continue;
        };
        let Ok(start_ms) = rest[..close].trim().parse::<u64>() else {
            continue;
        };
        let body = &rest[close + 1..];

        let raw_words = scan_words(body, start_ms);
        let mut text: String = raw_words.iter().map(|(_, _, t)| t.as_str()).collect();
        if text.trim().is_empty() && raw_words.is_empty() {
            // 没有逐字段：退回行头之后的原文（见函数注释「退化行」）。
            text = body.trim().to_string();
        }

        // 零长/反向的段：把字并到前一段，不丢字（与 `parse_yrc` 同一纪律）。
        //
        // 行首的零长段没有「前一段」可并（`[0]天(0,0)黑(0,300)`）：先把字暂存
        // 到 `pending_prefix`，挂到**下一个有效段**的文字前面。不能直接丢 ——
        // 否则 `text` 里有两个字、`words` 只覆盖一个字，`word_progress`
        // 的分母会变小，擦亮会提前到 100%。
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

        out.push(QrcLine { start_ms, text, words });
    }
    out
}

/// 扫描正文里的逐字段 `字(开始ms,持续ms)`，返回 `(绝对开始, 绝对结束, 文本)`。
///
/// # 关键差别：QRC 是「字在前、括号在后」
///
/// 参考实现（Lyricify-Lyrics-Helper）的格式：
/// `[行首时间]字(开始ms,持续ms)字(开始ms,持续ms)...`
///
/// 而 **YRC 是反过来的**（`(起始ms,持续ms,0)字`）—— 见 `lrc::parse_yrc_words`。
/// 第一版照 YRC 的顺序扫，**第一个字被当成「上一个括号之后的文字」吞掉了**
/// （实测 `天(0,300)黑(300,300)了(600,400)` 解出 `"黑了"`，第一个字丢失），
/// 被 `parses_line_with_words` 抓到。
///
/// # 扫描方式
///
/// 逐个找 `(`，它**前面**到上一个 `)` 结尾的那一段就是这一段的文字。
/// 括号里是 `开始ms,持续ms`。
///
/// # 为什么不用正则
///
/// 这个 crate **不依赖 `regex`**（见 `lrc.rs` 的同款注释）。格式简单定长，
/// 手写扫描足够。
fn scan_words(body: &str, line_start_ms: u64) -> Vec<(u64, u64, String)> {
    let mut out = Vec::new();
    // `consumed` = 正文里已经归属给某个段落的字节数。
    let mut consumed = 0usize;
    let mut search_from = 0usize;
    while let Some(open_rel) = body[search_from..].find('(') {
        let open = search_from + open_rel;
        let Some(close_rel) = body[open..].find(')') else {
            break;
        };
        let close = open + close_rel;
        // 这一段的文字：上一个段落的右括号之后，到本段的左括号之前。
        let text = &body[consumed..open];
        let inner = &body[open + 1..close];
        consumed = close + 1;
        search_from = close + 1;

        let mut parts = inner.split(',');
        let (Some(s), Some(d)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(s), Ok(d)) = (s.trim().parse::<u64>(), d.trim().parse::<u64>()) else {
            continue;
        };
        if text.trim().is_empty() {
            // 没有文字的段（纯占位）直接丢。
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

/// 这段文本看起来是不是**明文 QRC**（而不是 LRC / YRC / 加密载荷）。
///
/// 判据：至少有一行是 `[数字]正文`，且以下二者之一成立：
/// - 正文里至少有一个合法的 `字(开始ms,持续ms)` 逐字段；
/// - 正文里**没有**括号逐字段（退化形态：只有 `[毫秒]正文` 的行级 QRC）。
///
/// 只看结构 —— 一行成立就归 QRC，之后由 [`parse_qrc`] 逐行解析、
/// 由调用方决定是否可显示。LRC 的 `[mm:ss.xx]` 行头解析不成 `u64`，
/// YRC 的 `[开始,时长]` 行头带逗号也解析不成 `u64`，都不会误入。
pub fn looks_like_qrc_plain(plain: &str) -> bool {
    let plain = plain.strip_prefix('\u{feff}').unwrap_or(plain);
    plain.lines().any(|raw| {
        let raw = raw.trim();
        let Some(rest) = raw.strip_prefix('[') else {
            return false;
        };
        let Some(close) = rest.find(']') else {
            return false;
        };
        if rest[..close].trim().parse::<u64>().is_err() {
            return false;
        }
        let mut body = &rest[close + 1..];
        let mut saw_paren = false;
        while let Some(open) = body.find('(') {
            saw_paren = true;
            let Some(close2) = body[open..].find(')').map(|i| i + open) else {
                break;
            };
            let inner = &body[open + 1..close2];
            let mut parts = inner.split(',');
            let valid = matches!(
                (parts.next(), parts.next()),
                (Some(s), Some(d))
                    if s.trim().parse::<u64>().is_ok() && d.trim().parse::<u64>().is_ok()
            );
            if valid {
                return true;
            }
            body = &body[close2 + 1..];
        }
        // 退化形态：`[毫秒]正文`、正文里一个括号都没有。若出现了括号但都不是合法
        // 逐字段（如 `(abc,300)`），仍然不算 QRC。
        !saw_paren && !body.trim().is_empty()
    })
}

/// 把明文 QRC 转成统一的 [`Lyrics`]，逐字信息写入每行的 `words`。
///
/// # 时间约定
///
/// - 逐字段时间是**相对行首**的（[`parse_qrc`] 已换算成绝对毫秒）；
/// - 有逐字段的行：`end` 取最后一个字段的结束（显式结束，`words: Some(..)`）；
/// - 没有逐字段的行：`words: None`，`end` 由 [`Lyrics::resolve_ends`] 按
///   「下一行 start → 末尾默认 5 秒」回落，与 LRC 行级语义一致；
/// - `[offset:]` 与 LRC 同义（`时间 - offset`），会同时平移 `start`/`end`/`words`。
pub fn qrc_to_lyrics(plain: &str) -> Lyrics {
    let plain = plain.strip_prefix('\u{feff}').unwrap_or(plain);
    let mut out = Lyrics::default();

    // 元数据行（`[ti:...]` 等）。`parse_qrc` 会直接跳过非数字行头，互不干扰。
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

    for q in parse_qrc(plain) {
        let words: Vec<Word> = q
            .words
            .iter()
            .map(|(s, e, t)| Word {
                start: Duration::from_millis(*s),
                end: Duration::from_millis(*e),
                text: t.clone(),
            })
            .collect();
        let (end, words) = if words.is_empty() {
            (Duration::from_millis(q.start_ms), None)
        } else {
            let end_ms = q.words.iter().map(|(_, e, _)| *e).max().unwrap_or(q.start_ms);
            (Duration::from_millis(end_ms), Some(words))
        };
        out.lines.push(Line {
            start: Duration::from_millis(q.start_ms),
            end,
            text: q.text,
            words,
            ..Default::default()
        });
    }

    // offset：与 `parse_yrc_internal` 相同，三段时间必须同时平移。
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

    // ---------- 十六进制解码 ----------

    #[test]
    fn hex_decodes_upper_and_lower_case() {
        assert_eq!(decode_hex("00ff10AB").unwrap(), vec![0x00, 0xff, 0x10, 0xab]);
        assert_eq!(decode_hex("").unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn hex_rejects_odd_length_and_non_hex() {
        assert_eq!(decode_hex("abc"), Err(QrcError::BadHex), "奇数长度");
        assert_eq!(decode_hex("zz"), Err(QrcError::BadHex), "非 hex 字符");
    }

    // ---------- 解密失败路径（不需要真样本就能验） ----------

    /// 载荷不是 8 的倍数 ⇒ 明确报错，而不是 panic 或悄悄截断。
    #[test]
    fn decrypt_rejects_non_multiple_of_block_size() {
        // 6 字节 = 12 个 hex 字符，不是 8 的倍数。
        assert_eq!(decrypt_qrc("001122334455"), Err(QrcError::BadBlockLen));
    }

    /// 非法 hex 必须在**解密之前**就被拦下（否则会拿半截数据去跑 3DES）。
    #[test]
    fn decrypt_rejects_bad_hex_before_touching_des() {
        assert_eq!(decrypt_qrc("zzzz"), Err(QrcError::BadHex));
    }

    /// 空载荷返回空串，不 panic。
    #[test]
    fn decrypt_of_empty_payload_is_empty() {
        assert_eq!(decrypt_qrc("").unwrap(), "");
        assert_eq!(decrypt_qrc("   ").unwrap(), "");
    }

    /// 合法 hex + 长度对但**不是 zlib** ⇒ 必须报 `Inflate`，不能当成成功。
    ///
    /// 这条挡的是「3DES 解出一堆乱码后一路当成歌词」—— 那会让界面上出现
    /// 一屏乱码，而日志里什么都看不到。
    #[test]
    fn decrypt_of_garbage_fails_at_inflate_not_silently() {
        // 16 字节全 0：长度合法，3DES 能解，但解出来几乎不可能是 zlib。
        let r = decrypt_qrc("00000000000000000000000000000000");
        assert!(matches!(r, Err(QrcError::Inflate(_))), "乱码必须报 Inflate，实际 {r:?}");
    }

    // ---------- 明文解析（格式可以脱离解密单独验） ----------

    /// 标准 QRC 行：行首 + 逐字段。
    #[test]
    fn parses_line_with_words() {
        let lines = parse_qrc("[1000]天(0,300)黑(300,300)了(600,400)");
        assert_eq!(lines.len(), 1);
        let l = &lines[0];
        assert_eq!(l.start_ms, 1000);
        assert_eq!(l.text, "天黑了");
        assert_eq!(l.words.len(), 3);
        // 逐字段时间是**相对行首**的 ⇒ 绝对值 = 行首 + 相对。
        assert_eq!(l.words[0], (1000, 1300, "天".to_string()));
        assert_eq!(l.words[1], (1300, 1600, "黑".to_string()));
        assert_eq!(l.words[2], (1600, 2000, "了".to_string()));
    }

    /// **没有逐字段的行不能丢** —— 否则整句歌词凭空消失。
    #[test]
    fn line_without_words_keeps_its_text() {
        let lines = parse_qrc("[2000]天黑了");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "天黑了", "没有逐字段时必须退回原文");
        assert!(lines[0].words.is_empty());
    }

    /// 零时长段：丢时间但**不丢字**（并到前一段）。
    #[test]
    fn zero_duration_word_merges_into_previous() {
        let lines = parse_qrc("[0]天(0,300)黑(300,0)了(300,400)");
        assert_eq!(lines.len(), 1);
        let l = &lines[0];
        assert_eq!(l.text, "天黑了", "文本必须完整");
        assert_eq!(l.words.len(), 2, "零长段应并入前一段");
        assert_eq!(l.words[0].2, "天黑", "零长段的字必须并到前一段");
    }

    /// 多行 + 空行 + 垃圾行都不能让解析崩。
    #[test]
    fn malformed_lines_are_skipped_not_fatal() {
        let src = "[0]第一句(0,100)\n\n这不是行头\n[1000]第二句(0,100)\n[bad]x\n";
        let lines = parse_qrc(src);
        assert_eq!(lines.len(), 2, "只应解析出两行合法行");
        assert_eq!(lines[0].text, "第一句");
        assert_eq!(lines[1].text, "第二句");
    }

    /// 行头是**单个时间戳**（QRC 与 YRC 的关键差别：YRC 是 `[起始,时长]`）。
    ///
    /// 这条挡的是「照搬 YRC 的行头解析」—— 那样 `[1000]` 会被判成非法行丢掉。
    #[test]
    fn qrc_header_has_no_duration_unlike_yrc() {
        let lines = parse_qrc("[1000]字(0,100)");
        assert_eq!(lines.len(), 1, "QRC 行头只有起始时间，必须能解析");
        assert_eq!(lines[0].start_ms, 1000);
    }

    /// BOM 开头不影响解析（解密流程会去 BOM，但解析器也该能容忍）。
    #[test]
    fn parse_tolerates_bom_and_crlf() {
        let lines = parse_qrc("\u{feff}[0]字(0,100)\r\n[1000]词(0,100)\r\n");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "字");
        assert_eq!(lines[1].text, "词");
    }

    // ---------- 合成加密往返 + 统一 Lyrics（批次 6） ----------

    /// 测试用正向加密：明文 → zlib → 3DES-ECB → 十六进制。
    ///
    /// 与 [`decrypt_qrc`] 用同一把密钥/同一种模式。**不是**真样本 ——
    /// 只证明「解密 → 解压 → 解析」这条链路自身自洽，不证明算法与 QQ 线上一致。
    fn encrypt_qrc(plain: &str) -> String {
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

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// P2-25：解密后 zlib 解压超过 8 MiB 的上限必须**拒绝**，不能静默截断。
    #[test]
    fn inflate_bomb_above_limit_is_rejected() {
        let plain = "A".repeat(8 * 1024 * 1024 + 1);
        let hex = encrypt_qrc(&plain);
        assert!(
            matches!(decrypt_qrc(&hex), Err(QrcError::Inflate(_))),
            "超过 8 MiB 的解压结果必须报 Inflate"
        );
    }

    /// 合成密文：hex → 3DES → zlib → 明文 → 统一 Lyrics（逐字 + 元数据 + 行结束）。
    #[test]
    fn synthetic_encrypted_payload_roundtrips_to_lyrics() {
        let plain = concat!(
            "[ti:测试歌曲]\n",
            "[ar:测试歌手]\n",
            "[offset:0]\n",
            "[1000]天(0,300)黑(300,300)了(600,400)\n",
            "[3000]我(0,500)走(500,500)了(1000,300)\n",
        );
        let hex = encrypt_qrc(plain);
        assert_eq!(decrypt_qrc(&hex).unwrap(), plain, "解密必须逐字还原明文");

        let lyrics = qrc_to_lyrics(plain);
        assert_eq!(lyrics.title.as_deref(), Some("测试歌曲"));
        assert_eq!(lyrics.artist.as_deref(), Some("测试歌手"));
        assert_eq!(lyrics.lines.len(), 2);
        // 第一行：start=1000，end=最后一个字的结束 2000，3 个逐字段。
        assert_eq!(lyrics.lines[0].start, ms(1000));
        assert_eq!(lyrics.lines[0].end, ms(2000));
        assert_eq!(lyrics.lines[0].text, "天黑了");
        let w0 = lyrics.lines[0].words.as_ref().expect("应有逐字");
        assert_eq!(w0.len(), 3);
        assert_eq!((w0[0].start, w0[0].end, w0[0].chars()), (ms(1000), ms(1300), 1));
        assert_eq!((w0[1].start, w0[1].end, w0[1].chars()), (ms(1300), ms(1600), 1));
        assert_eq!((w0[2].start, w0[2].end, w0[2].chars()), (ms(1600), ms(2000), 1));
        // 第二行：start=3000，end=3000+1300=4300。
        assert_eq!(lyrics.lines[1].start, ms(3000));
        assert_eq!(lyrics.lines[1].end, ms(4300));
        assert_eq!(lyrics.lines[1].words.as_ref().unwrap().len(), 3);
        // 逐字进度可用：唱到 2000ms 时第二行还没开始。
        assert_eq!(lyrics.word_progress(0, ms(2000)), Some(1.0));
    }

    /// 原始密文字节入口（对应 base64 包装的 qrc 变体）。
    #[test]
    fn decrypt_qrc_bytes_accepts_raw_ciphertext() {
        let plain = "[0]字(0,100)";
        let hex = encrypt_qrc(plain);
        let data = decode_hex(&hex).unwrap();
        assert_eq!(decrypt_qrc_bytes(&data).unwrap(), plain);
        assert_eq!(decrypt_qrc_bytes(&[]).unwrap(), "");
        assert_eq!(decrypt_qrc_bytes(&[0u8; 5]), Err(QrcError::BadBlockLen));
    }

    /// 没有逐字段的行：`words: None`，end 按「下一行 start」回落。
    #[test]
    fn qrc_to_lyrics_line_without_words_falls_back_to_next_start() {
        let l = qrc_to_lyrics("[1000]天黑了\n[3000]我走了\n");
        assert_eq!(l.lines.len(), 2);
        assert!(l.lines[0].words.is_none());
        assert_eq!(l.lines[0].end, ms(3000), "无逐字的行应回落到下一行 start");
        assert_eq!(l.lines[1].end, ms(8000), "最后一行回落 start + 默认尾巴");
    }

    /// 零长段的字并入前一段后，`words` 的字数总和仍等于行文本字数。
    #[test]
    fn qrc_to_lyrics_keeps_word_char_coverage_after_merging_zero_len() {
        // 行首零长段、行中零长段各一个。
        let l = qrc_to_lyrics("[0]天(0,0)黑(0,300)了(300,400)\n");
        let words = l.lines[0].words.as_ref().unwrap();
        assert_eq!(words.len(), 2, "零长段不单独占位");
        let total: usize = words.iter().map(|w| w.chars()).sum();
        assert_eq!(total, l.lines[0].text.chars().count(), "words 必须覆盖整行文字");
        assert_eq!(words[0].chars(), 2, "行首零长段的字挂到下一段");
        assert_eq!((words[0].start, words[0].end), (ms(0), ms(300)));
    }

    /// offset 必须同时平移行级与逐字段（与 YRC 同一条纪律）。
    #[test]
    fn qrc_to_lyrics_applies_offset_to_words_too() {
        let l = qrc_to_lyrics("[offset:1000]\n[2000]天(0,300)黑(300,300)\n");
        assert_eq!(l.offset_ms, 1000);
        assert_eq!(l.lines[0].start, ms(1000));
        assert_eq!(l.lines[0].end, ms(1600));
        let w = l.lines[0].words.as_ref().unwrap();
        assert_eq!((w[0].start, w[0].end), (ms(1000), ms(1300)));
        assert_eq!((w[1].start, w[1].end), (ms(1300), ms(1600)));
    }

    /// 明文识别：QRC 认、LRC / YRC / 空文本不认。
    #[test]
    fn looks_like_qrc_plain_distinguishes_formats() {
        assert!(looks_like_qrc_plain("[1000]天(0,300)黑(300,300)了(600,400)"));
        assert!(looks_like_qrc_plain("[ti:x]\n[1000]天(0,300)"));
        assert!(!looks_like_qrc_plain("[00:01.00]天黑了"), "LRC 不是 QRC");
        assert!(!looks_like_qrc_plain("[0,3000](0,600,0)天"), "YRC 不是 QRC");
        assert!(!looks_like_qrc_plain("[1000]天(abc,300)"), "括号里不是数字不算");
        assert!(!looks_like_qrc_plain(""));
        assert!(!looks_like_qrc_plain("[ti:只有元数据]"));
    }

    /// P2-25：逐字段的极端时间戳不得让 `line_start_ms + s + d` 溢出 panic。
    #[test]
    fn qrc_word_timestamp_overflow_does_not_panic() {
        let huge = u64::MAX.to_string();
        let plain = format!("[1000]天({huge},300)黑(0,300)\n");
        let l = qrc_to_lyrics(&plain);
        assert_eq!(l.lines.len(), 1);
        let words = l.lines[0].words.as_ref().unwrap();
        assert_eq!(words.len(), 1, "溢出段被丢弃，正常段保留");
        assert_eq!((words[0].start, words[0].end), (ms(1000), ms(1300)));
    }
}
