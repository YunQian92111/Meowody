// SPDX-License-Identifier: GPL-3.0-only
//! 网易云 elog 的**增量读取器**（只读文件，不持有解码状态机）。
//!
//! # 为什么必须增量读
//!
//! 日志现在 13 MB 且**一直在增长**（客户端每条日志都往里追加）。每 400 ms 全量
//! 重读 + 全量解码会持续吃掉几十毫秒 CPU，直接违背 AC-NF1.1（暂停 CPU < 0.5%）。
//!
//! 所以只读「上次读到的位置之后」那一段。冷启动解一次尾部（够重建当前状态即可，
//! 不需要历史），之后每次只读新增字节。
//!
//! # 三个必须处理的边界
//!
//! 1. **文件被轮转 / 截断**（客户端重启时可能重写）：文件变短或文件标识变化 ⇒ 游标归零重来。
//! 2. **读到半行**：追加写入可能在任意字节处被我们截断。留着残行等下次，
//!    不能把半行当完整行解析（否则会漏事件或误解析）。
//! 3. **多字节字符被截断**：`pending` 保存**原始字节**，只在凑齐完整行（遇到 `\n`）
//!    后才解码，避免读边界把中文切出两个 `U+FFFD` 而漏掉 `setPlayingPosition` 事件。
//!
//! # 冷启动只读尾部
//!
//! 13 MB 全解一遍要几百毫秒，而重建「当前在放什么」只需要**最后几 KB**。
//! 所以首次读只取尾部 [`COLD_TAIL_BYTES`]，从第一个完整行开始解析。

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// 冷启动时读多少尾部字节。
///
/// # 这个数字是实测出来的，不是拍的
///
/// 冷启动必须覆盖到**最近一次 `load完成`（新歌起播）事件**，否则重建不出
/// `songId` 与位置基准。
///
/// 实测本机日志：一条 `load完成` 之后还会跟着大量 `PlayerBuffering*`、
/// `native播放资源状态`、`render_process_center` 之类的噪音行，
/// **跑到 103 KB（427 行）之后才到文件末尾**。原先取 64 KB 时正好落在
/// 噪音区里 ⇒ 冷启动从没见过起播事件 ⇒ `song_id` 为空、位置恒 0
/// （这一步实测踩过：诊断里显示「已解析行=351 曾可用=false songId=<无>」）。
///
/// 取 512 KB：是实测值的 5 倍余量，一次性读入 + 解码约 1–2 ms，
/// 换来的是「冷启动立刻就有正确位置」。
pub const COLD_TAIL_BYTES: u64 = 512 * 1024;

/// 单次增量读取的上限。
///
/// 日志在「客户端刚启动、一次性冲刷大量历史」时可能瞬时增长很多，
/// 一次性读几百 MB 会卡住后台线程。超过上限就先读这么多，剩下的下一轮再来
/// （游标按实际读到的字节推进，不丢数据）。
pub const MAX_READ_BYTES: u64 = 1024 * 1024;

/// 增量读取器：只负责「给我新解出来的行」，不解释内容。
#[derive(Debug)]
pub struct ElogTail {
    path: PathBuf,
    /// 下一次从哪里开始读（字节偏移）。
    offset: u64,
    /// 上次读到的文件长度（用于检测「变短 = 轮转/截断」）。
    last_len: u64,
    /// 文件创建时间（用于检测「同长度或更长的轮转」）。
    last_created: Option<std::time::SystemTime>,
    /// 上次读剩下的半行原始字节（还没遇到换行符，可能截断在 UTF-8 字符中间）。
    pending: Vec<u8>,
    /// 是否已经做过首次（冷启动）读取。
    primed: bool,
}

/// 一次读取的结果。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TailBatch {
    /// 本次新解出来的完整行。
    pub lines: Vec<String>,
    /// 文件是否被截断/轮转过（调用方据此重置状态机）。
    pub rolled: bool,
    /// 是否读到了新字节（`false` 表示这一轮没有新内容，可以跳过后续处理）。
    pub had_new: bool,
}

impl ElogTail {
    /// 按路径创建；文件不存在也算成功（之后每轮会重试，客户端可能还没启动）。
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            offset: 0,
            last_len: 0,
            last_created: None,
            pending: Vec::new(),
            primed: false,
        }
    }

    /// 默认路径：`%LOCALAPPDATA%\NetEase\CloudMusic\cloudmusic.elog`。
    ///
    /// 返回 `None` 表示取不到 `LOCALAPPDATA`（极罕见）。
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA")?;
        Some(
            Path::new(&base)
                .join("NetEase")
                .join("CloudMusic")
                .join("cloudmusic.elog"),
        )
    }

    /// 读一轮。
    ///
    /// 任何 IO 失败都返回默认的 `TailBatch`（空、未变化）——本模块**绝不向上抛错**，
    /// 因为它的全部用途是「有就用，没有就降级」。
    pub fn poll(&mut self) -> TailBatch {
        let mut batch = TailBatch::default();
        let Ok(meta) = std::fs::metadata(&self.path) else {
            // 文件不存在（客户端没装/没启动）：什么都不做。
            return batch;
        };
        let len = meta.len();
        let file_id = file_identity(&meta);

        // 冷启动 / 轮转后都要「从尾部开始，且丢掉第一行（它是从中间切断的半行）」。
        let mut drop_first = false;
        let rotated =
            len < self.last_len || (file_id.is_some() && self.last_created.is_some() && file_id != self.last_created);
        if !self.primed || rotated {
            batch.rolled = self.primed && rotated;
            self.primed = true;
            let start = len.saturating_sub(COLD_TAIL_BYTES);
            // 只有真的从中间开始时才有半行；从 0 开始读时第一行是完整的。
            drop_first = start > 0;
            self.offset = start;
            self.pending.clear();
        }
        self.last_len = len;
        self.last_created = file_id;
        if len <= self.offset {
            return batch;
        }

        let want = (len - self.offset).min(MAX_READ_BYTES);
        let Ok(mut f) = std::fs::File::open(&self.path) else {
            return batch;
        };
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return batch;
        }
        let mut buf = vec![0u8; want as usize];
        let got = match f.read(&mut buf) {
            Ok(n) => n,
            Err(_) => return batch,
        };
        if got == 0 {
            return batch;
        }
        buf.truncate(got);
        self.offset += got as u64;
        batch.had_new = true;

        // 与上一次剩下的半行**原始字节**拼起来，先逐字节查表（elog 是单字节替换密码，
        // 与长度无关），再在解码后的字节流里按 `\n` 切完整行、仅对完整行做 UTF-8 解码：
        // 绝不按读块边界做 UTF-8 解码，否则跨边界的中文字符两侧各变成一个 U+FFFD。
        let mut joined = std::mem::take(&mut self.pending);
        joined.extend_from_slice(&buf);
        let decoded: Vec<u8> = joined.iter().map(|&b| crate::elog::DECODE_TABLE[b as usize]).collect();

        let mut start = 0usize;
        let mut first_complete = false;
        while let Some(rel) = decoded[start..].iter().position(|&b| b == b'\n') {
            let nl = start + rel;
            let line = String::from_utf8_lossy(&decoded[start..nl]);
            start = nl + 1;
            // 冷启动从文件中间切入时，第一条「完整行」其实是被切掉开头的半行，
            // 它的内容不可信（可能把 `[55840:...` 的前半截当成正文），丢掉。
            if drop_first && !first_complete {
                first_complete = true;
                continue;
            }
            first_complete = true;
            let trimmed = line.trim_end_matches('\r');
            if !trimmed.is_empty() {
                batch.lines.push(trimmed.to_owned());
            }
        }
        // 查表是等长的，所以解码流里的下标同样对应原始字节里的下标。
        self.pending = joined[start..].to_vec();
        batch
    }

    /// 当前游标（诊断用）。
    pub const fn offset(&self) -> u64 {
        self.offset
    }
}

/// 文件标识（Windows 用文件索引；同路径被替换成新文件时它会变）。
fn file_identity(meta: &std::fs::Metadata) -> Option<std::time::SystemTime> {
    // 轮转（删除/重命名后新建）会改变创建时间；原地截断则由 `len < last_len` 捕获。
    // 不用 `MetadataExt::file_index()`：它在稳定版 Rust 上尚未稳定（windows_by_handle）。
    meta.created().ok()
}

/// 读一次系统运行时长（毫秒，`GetTickCount64`）。
///
/// # 为什么不能用 [`crate::clock::now`]
///
/// `clock::now` 用的是 `QueryUnbiasedInterruptTime`——**不含系统睡眠**。
/// 而 elog 里的时间戳就是 `GetTickCount64`（含睡眠）。两者在合盖一晚之后会相差
/// 几小时，用它算位置会得到荒谬的结果。这里必须与日志**同源**。
///
/// 非 Windows 平台返回 0（本 crate 本来就只在 Windows 上编译进产品）。
#[cfg(windows)]
pub fn now_uptime_ms() -> u64 {
    // SAFETY: `GetTickCount64` 无参数、无失败路径，只返回一个 u64。
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }
}

#[cfg(not(windows))]
pub fn now_uptime_ms() -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("meowody-elog-{tag}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    /// 用反表把明文编成 elog 字节（真实日志就是这种编码）。
    fn encode(plain: &str) -> Vec<u8> {
        let mut inverse = [0u8; 256];
        for (orig, &dec) in crate::elog::DECODE_TABLE.iter().enumerate() {
            inverse[dec as usize] = orig as u8;
        }
        plain.bytes().map(|b| inverse[b as usize]).collect()
    }

    #[test]
    fn missing_file_is_silent() {
        let d = tmpdir("missing");
        let mut t = ElogTail::new(d.join("nope.elog"));
        let b = t.poll();
        assert_eq!(b, TailBatch::default(), "文件不存在时必须静默返回空批次");
        assert!(!b.had_new);
    }

    #[test]
    fn incremental_read_only_returns_new_lines() {
        let d = tmpdir("incr");
        let p = d.join("a.elog");
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(&encode("line1\nline2\n")).unwrap();
        f.flush().unwrap();

        let mut t = ElogTail::new(&p);
        // 冷启动：文件很小，全部读到
        let b1 = t.poll();
        assert!(b1.had_new);
        assert_eq!(b1.lines, vec!["line1", "line2"]);

        // 没有新内容：空批次
        let b2 = t.poll();
        assert!(!b2.had_new, "没有新字节时不该报有新内容");
        assert!(b2.lines.is_empty());

        // 追加一行：只返回那一行
        f.write_all(&encode("line3\n")).unwrap();
        f.flush().unwrap();
        let b3 = t.poll();
        assert_eq!(b3.lines, vec!["line3"], "增量读只能返回新行");
    }

    #[test]
    fn partial_line_is_buffered_until_complete() {
        let d = tmpdir("partial");
        let p = d.join("b.elog");
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(&encode("first\nhalf")).unwrap();
        f.flush().unwrap();

        let mut t = ElogTail::new(&p);
        let b1 = t.poll();
        assert_eq!(b1.lines, vec!["first"], "半行不能当成完整行");
        assert_eq!(t.pending, encode("half"), "半行原始字节必须留着");

        // 补上剩余的字节
        f.write_all(&encode("-done\n")).unwrap();
        f.flush().unwrap();
        let b2 = t.poll();
        assert_eq!(b2.lines, vec!["half-done"], "补齐后应拼成一行");
    }

    #[test]
    fn truncation_resets_and_rereads() {
        let d = tmpdir("trunc");
        let p = d.join("c.elog");
        std::fs::write(&p, encode("aaaa\nbbbb\ncccc\n")).unwrap();
        let mut t = ElogTail::new(&p);
        let b1 = t.poll();
        assert_eq!(b1.lines.len(), 3);

        // 客户端重写日志（变短）
        std::fs::write(&p, encode("new1\n")).unwrap();
        let b2 = t.poll();
        assert!(b2.rolled, "文件变短必须报告轮转");
        assert_eq!(b2.lines, vec!["new1"], "轮转后要重新读出内容");
    }

    #[test]
    fn cold_start_only_reads_tail() {
        // 造一个远大于 COLD_TAIL_BYTES 的文件，确认冷启动不读全部。
        let d = tmpdir("cold");
        let p = d.join("d.elog");
        let mut f = std::fs::File::create(&p).unwrap();
        // 填充量取窗口的 3 倍，保证「全量读」与「只读尾部」能被区分。
        let chunk = "x".repeat(64 * 1024);
        for _ in 0..((COLD_TAIL_BYTES / (64 * 1024)) * 3) {
            f.write_all(&encode(&format!("{chunk}\n"))).unwrap();
        }
        f.write_all(&encode("THE_LAST_LINE\n")).unwrap();
        f.flush().unwrap();
        let size = std::fs::metadata(&p).unwrap().len();
        assert!(size > COLD_TAIL_BYTES * 2, "前置：文件必须明显大于窗口");

        let mut t = ElogTail::new(&p);
        let b = t.poll();
        assert!(b.lines.iter().any(|l| l == "THE_LAST_LINE"), "尾部内容必须读到");
        assert!(
            t.offset() > COLD_TAIL_BYTES,
            "游标必须落在尾部区域内（不是从 0 开始全读）"
        );
        // 读到的字节数不能超过窗口上限
        assert!(
            t.offset() - (size - COLD_TAIL_BYTES) <= COLD_TAIL_BYTES,
            "冷启动读取量必须受 COLD_TAIL_BYTES 约束"
        );
    }

    #[test]
    fn blank_lines_are_skipped() {
        let d = tmpdir("blank");
        let p = d.join("e.elog");
        std::fs::write(&p, encode("a\n\n\nb\n")).unwrap();
        let mut t = ElogTail::new(&p);
        let b = t.poll();
        assert_eq!(b.lines, vec!["a", "b"], "空行不该冒出来");
    }

    #[test]
    fn crlf_is_tolerated() {
        let d = tmpdir("crlf");
        let p = d.join("f.elog");
        std::fs::write(&p, encode("a\r\nb\r\n")).unwrap();
        let mut t = ElogTail::new(&p);
        let b = t.poll();
        assert_eq!(b.lines, vec!["a", "b"]);
    }

    /// P2-25：跨读边界的多字节 UTF-8（中文）不得解码成两侧各一个 U+FFFD，
    /// 否则 `setPlayingPosition` 之类的中文事件会被漏掉。
    #[test]
    fn multibyte_utf8_split_across_polls_is_not_corrupted() {
        let d = tmpdir("utf8split");
        let p = d.join("g.elog");
        let bytes = encode("中文一行\n");
        // 中(3) + 文(3)：在第 4 字节处切开，正好落在「文」的中间。
        assert_eq!(bytes.len(), 13, "UTF-8 中文 4 字 + LF = 13 字节");
        let split = 4;
        std::fs::write(&p, &bytes[..split]).unwrap();
        let mut t = ElogTail::new(&p);
        let b1 = t.poll();
        assert!(b1.lines.is_empty(), "半行不该产出任何行");
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(&bytes[split..]).unwrap();
        f.flush().unwrap();
        let b2 = t.poll();
        assert_eq!(b2.lines, vec!["中文一行"], "跨边界中文必须完整无 U+FFFD");
    }
}
