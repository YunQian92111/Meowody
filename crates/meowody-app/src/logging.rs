// SPDX-License-Identifier: GPL-3.0-only
//! 日志：按大小滚动 + 有界队列（AC-NF5.2）+ 隐私过滤（AC-NF5.3）。
//!
//! # 为什么不直接用 `tracing_appender::rolling`
//!
//! `tracing-appender 0.2.5` 的滚动**只按时间**（`minutely` / `hourly` / `daily`），
//! 没有「按大小」的档位。AC-NF5.2 要求的是「**5 MiB × 5**」，按时间滚无法保证单文件
//! 不超限（一次 4 小时播放的 INFO 日志只有几百 KB，但开了 `debug` 或歌词检索刷屏时
//! 单分钟就能过 5 MiB）。
//!
//! 所以这里自己实现 [`SizeRolling`]：写盘前检查当前文件大小，超限就
//! `config.log → config.log.1 → … → config.log.4`，**只保留 5 个**。
//!
//! # 有界队列
//!
//! [`tracing_appender::non_blocking`] 用一个**有界** `crossbeam` channel 把日志写盘
//! 挪到后台线程。队列满时**丢弃新日志**而不是反压写日志的线程——
//! 这正是 AC-NF5.2 要的「写日志不阻塞渲染线程」。丢弃会打一条
//! `Some messages have been dropped`（由 tracing-appender 自己打印）。
//!
//! 丢日志对渲染线程是**唯一正确**的选择：宁可丢日志，也不能让 20 Hz 的渲染节拍
//! 卡在磁盘 IO 上（那会同时违反 AC-NF4.2 的视觉连续与 AC-NF1.1 的 CPU 预算）。
//!
//! # 隐私（AC-NF5.3）
//!
//! 本模块不记录路径。**诊断/配置路径只记「目录名」不记全路径**，
//! 由调用方保证；[`redact_path`] 提供统一的脱敏工具。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(test)]
use meowody_core::BAND_COUNT_DEFAULT;

/// 单文件上限（AC-NF5.2：5 MiB）。
pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// 保留文件数（AC-NF5.2：5 个，含当前文件）。
pub const MAX_FILES: usize = 5;

/// 非阻塞队列容量（条）。
///
/// 4096 条足够吸收一次 `WM_DISPLAYCHANGE` 风暴（实测一次重建约 30 条日志），
/// 内存占用上限约 4096 × 平均 200 字节 ≈ 800 KB。
pub const QUEUE_CAPACITY: usize = 4096;

/// 日志文件名。
///
/// **故意不叫 `meowody.log`**：v1 在同目录下已经写过 `meowody.log`
/// （`[INFO] [tid:…]` 旧格式，用户可能还想翻）。同名追加会把两代日志
/// 混进一个文件，按大小滚动时还会先滚掉 v1 的历史记录。
/// 换个名字既不动用户的旧文件，也让「哪一行是谁写的」一眼可分。
pub const LOG_NAME: &str = "meowody-v2.log";

/// 进程级「日志写入失败（丢行）」计数（M-21）。
///
/// [`SizeRolling`] 实例被 `non_blocking` 后台线程持有后，外部拿不到它，
/// 用全局原子计数让诊断面板/导出仍能读到「这段时间丢了多少行」。
static WRITE_FAILURES: AtomicU64 = AtomicU64::new(0);
/// 是否已为首次失败发过 stderr 提示（只提示一次，别刷屏）。
static WRITE_FAILURE_WARNED: AtomicBool = AtomicBool::new(false);

/// 诊断面板/导出读取的「日志写入失败（丢行）」累计计数（M-21）。
///
/// 轮转失败等导致的丢行此前完全静默（`tracing` 以为写成功）——诊断最依赖的
/// 证据消失却无人知晓。现在失败会计入这里，诊断文本里会展示。
pub fn write_failures() -> u64 {
    WRITE_FAILURES.load(Ordering::Relaxed)
}

/// 按大小滚动、保留固定份数的 writer。
///
/// 实现 `io::Write` 以便交给 `tracing_appender::non_blocking`。
pub struct SizeRolling {
    dir: PathBuf,
    name: String,
    max_bytes: u64,
    max_files: usize,
    file: Option<File>,
    written: u64,
    /// 因轮转/重开失败而跳过的写入次数（诊断用）。
    failures: u64,
}

impl std::fmt::Debug for SizeRolling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SizeRolling")
            .field("dir", &self.dir.display().to_string())
            .field("max_bytes", &self.max_bytes)
            .field("max_files", &self.max_files)
            .field("written", &self.written)
            .field("failures", &self.failures)
            .finish()
    }
}

impl SizeRolling {
    /// 在 `dir` 下创建 `name` 的滚动 writer。
    pub fn new(dir: impl AsRef<Path>, name: &str) -> io::Result<Self> {
        Self::with_limits(dir, name, MAX_FILE_BYTES, MAX_FILES)
    }

    /// 指定上限（单测用小阈值）。
    pub fn with_limits(dir: impl AsRef<Path>, name: &str, max_bytes: u64, max_files: usize) -> io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let mut me = Self {
            dir,
            name: name.to_string(),
            max_bytes: max_bytes.max(64),
            max_files: max_files.max(1),
            file: None,
            written: 0,
            failures: 0,
        };
        me.open()?;
        Ok(me)
    }

    /// 当前文件路径。
    pub fn path(&self) -> PathBuf {
        self.dir.join(&self.name)
    }

    /// 第 `n` 份归档的路径（`n` 从 1 开始）。
    fn archive_path(&self, n: usize) -> PathBuf {
        self.dir.join(format!("{}.{n}", self.name))
    }

    /// 打开（或重开）当前文件，按已有大小续写。
    fn open(&mut self) -> io::Result<()> {
        let p = self.path();
        let f = OpenOptions::new().create(true).append(true).open(&p)?;
        self.written = f.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(f);
        Ok(())
    }

    /// 记一次「丢行」：实例计数 + 全局计数，首次失败向 stderr 提示一次。
    ///
    /// **不能在这里调 `tracing`**：那条日志会再次走本 writer，形成递归。
    /// stderr 在 GUI 子系统下通常没有接收方，但写它不出错，开发期终端可见。
    fn note_failure(&mut self) {
        self.failures = self.failures.saturating_add(1);
        WRITE_FAILURES.fetch_add(1, Ordering::Relaxed);
        if !WRITE_FAILURE_WARNED.swap(true, Ordering::Relaxed) {
            eprintln!("Meowody: 日志写入失败，开始丢弃日志行（累计计数见诊断导出）");
        }
    }

    /// 轮转：`name.3 → name.4`、`name.2 → name.3` … `name → name.1`，然后新建 `name`。
    ///
    /// 保留 `max_files - 1` 份归档 + 1 份当前文件。
    pub fn rotate(&mut self) -> io::Result<()> {
        self.file = None; // 先把句柄放掉，否则 Windows 上改名会失败
        let keep = self.max_files.saturating_sub(1);
        if keep == 0 {
            // 只保留当前文件：直接清空。
            let _ = fs::remove_file(self.path());
            return self.open();
        }
        // 从最老的一份开始删/挪，避免覆盖。
        let _ = fs::remove_file(self.archive_path(keep));
        for n in (1..keep).rev() {
            let from = self.archive_path(n);
            if from.exists() {
                let _ = fs::rename(&from, self.archive_path(n + 1));
            }
        }
        if self.path().exists() {
            fs::rename(self.path(), self.archive_path(1))?;
        }
        self.written = 0;
        self.open()
    }

    /// 目录里现有的日志文件名（从新到旧，单测与诊断用）。
    pub fn files(&self) -> Vec<PathBuf> {
        let mut out = vec![self.path()];
        for n in 1..self.max_files {
            let p = self.archive_path(n);
            if p.exists() {
                out.push(p);
            }
        }
        out
    }

    /// 写失败次数（诊断用；写日志失败绝不能拖垮主程序）。
    #[cfg(test)]
    pub fn failures(&self) -> u64 {
        self.failures
    }
}

impl Write for SizeRolling {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // 超限先轮转（一次写入本身可能就很大，轮转后仍然写进去，不会丢）。
        // 轮转失败不能让日志把程序搞崩：`rotate` 会把 `file` 置空，
        // 下面拿不到句柄时计入 `failures` 并丢弃这次日志，程序继续跑。
        if self.written + buf.len() as u64 > self.max_bytes && self.rotate().is_err() && self.open().is_err() {
            // 轮转失败（典型：日志正被查看器/杀软打开，无 FILE_SHARE_DELETE）且
            // 重开也失败：记一次丢行。轮转失败但重开成功时**继续写当前文件**
            // （退化为暂不轮转，M-21），当前文件可能暂时超出 5 MiB 上限，
            // 但丢日志比超限更伤诊断；下一轮超限判定会再试轮转。
            self.note_failure();
            return Ok(buf.len());
        }
        let Some(f) = self.file.as_mut() else {
            // 文件句柄都没了（轮转失败且重开失败）：丢弃这次日志，计入失败次数。
            self.note_failure();
            return Ok(buf.len());
        };
        match f.write_all(buf) {
            Ok(()) => {
                self.written += buf.len() as u64;
                Ok(buf.len())
            }
            Err(e) => {
                self.note_failure();
                // 报告「写成功」以免 tracing 重试刷屏；错误通过 failures 计数体现。
                let _ = e;
                Ok(buf.len())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.file.as_mut() {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

/// 路径脱敏（AC-NF5.3）。
///
/// 把绝对路径压成「最后两段」，例如
/// `C:\Users\Alice\AppData\Local\Meowody\config.toml` → `Meowody\config.toml`。
/// 用户名、盘符、更深层的目录都不进日志。
pub fn redact_path(p: &str) -> String {
    let parts: Vec<&str> = p.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    match parts.len() {
        0 => "<空>".into(),
        1 => parts[0].to_string(),
        // `C:\Config.toml` 这种「盘符 + 文件名」只有两段，取末两段仍会带出盘符；
        // 末两段里若含段尾冒号（即盘符本身），只保留文件名。
        _ if parts[parts.len() - 2].ends_with(':') => parts[parts.len() - 1].to_string(),
        _ => format!("{}\\{}", parts[parts.len() - 2], parts[parts.len() - 1]),
    }
}

/// 路径脱敏后的日志包装：**所有要打路径的地方都必须走这里**。
///
/// AC-NF5.3 要求日志里不出现用户的文件路径。`tracing` 的字段值不会自动过
/// [`redact_path`]，所以每个调用点都得手动套一层——很容易漏（实测漏了两处，
/// 日志里累积了 2101 行含 `C:\Users\<用户名>`）。
/// 这里返回一个 `Display` 包装，让漏用变成一个显眼的类型错误：字段值不再是
/// `&str`，而是 `RedactedPath<'_>`。
pub struct RedactedPath<'a>(pub &'a std::path::Path);

impl std::fmt::Display for RedactedPath<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&redact_path(&self.0.to_string_lossy()))
    }
}

/// 日志目录：`<配置目录>\logs`（§8.7）。
///
/// 与 `config.toml` 同根，用户翻日志时不用记两个路径。
pub fn logs_dir() -> PathBuf {
    crate::config::config_dir().join("logs")
}

/// 日志初始化结果。
pub struct Logging {
    /// 必须活到进程结束：drop 它会把队列里剩余日志刷盘。
    _guard: tracing_appender::non_blocking::WorkerGuard,
    /// 日志目录（诊断用，**不进日志本身**）。
    pub dir: PathBuf,
}

/// 初始化日志。
///
/// `dir`：日志目录（通常与配置同目录）。
/// `level`：默认级别（`MEOWODY_LOG` 环境变量优先）。
///
/// 返回的 [`Logging`] **必须**在 `main` 里存活到结束，否则最后的日志会丢。
pub fn init(dir: impl AsRef<Path>, default_level: &str) -> io::Result<Logging> {
    use tracing_subscriber::EnvFilter;

    let dir = dir.as_ref().to_path_buf();
    let rolling = SizeRolling::new(&dir, LOG_NAME)?;
    let (writer, guard) = tracing_appender::non_blocking::NonBlockingBuilder::default()
        .lossy(true) // 队列满时丢弃，**不反压**（AC-NF5.2）
        .buffered_lines_limit(QUEUE_CAPACITY)
        .finish(rolling);

    let filter = EnvFilter::try_from_env("MEOWODY_LOG").unwrap_or_else(|_| EnvFilter::new(default_level));

    // 同时写 stderr：从终端启动时能直接看到（打包成安装版后 stderr 无接收方，
    // 但写它不会出错）。文件层带线程名与毫秒时间戳，便于和真机现象对齐。
    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(false)
        .with_target(false)
        .with_thread_names(true);

    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    let _ = tracing_subscriber::registry().with(filter).with(file_layer).try_init();
    Ok(Logging { _guard: guard, dir })
}

/// 频谱柱数日志用的默认值（诊断行里出现，保持与配置一致）。
#[cfg(test)]
pub const DEFAULT_BANDS: u8 = BAND_COUNT_DEFAULT;

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("meowody-log-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn redact_keeps_only_last_two_segments() {
        assert_eq!(
            redact_path(r"C:\Users\Alice\AppData\Local\Meowody\config.toml"),
            r"Meowody\config.toml"
        );
        assert_eq!(redact_path("/home/u/a/b.log"), "a\\b.log");
        assert_eq!(redact_path("meowody.log"), "meowody.log");
        assert_eq!(redact_path(""), "<空>");
        // 用户名绝不能出现。
        assert!(!redact_path(r"C:\Users\Alice\secret\x.txt").contains("Alice"));
    }

    #[test]
    fn redact_strips_the_drive_letter_when_only_two_segments() {
        // 「盘符 + 文件名」两段时，末两段里第二段就是盘符本身，
        // naive 的末两段拼接会把 `C:` 带出来。
        assert_eq!(redact_path(r"C:\config.toml"), "config.toml");
        assert_eq!(redact_path("D:/x.log"), "x.log");
        // 三段以上不受影响。
        assert_eq!(redact_path(r"C:\Meowody\x.log"), r"Meowody\x.log");
    }

    #[test]
    fn redacted_path_display_never_leaks_the_user_name() {
        // 这是所有日志调用点的统一入口：类型一变，漏用就成了编译错误。
        let p = std::path::Path::new(r"C:\Users\Alice\mw-trans\frames\frame-00010.png");
        let shown = format!("{}", RedactedPath(p));
        assert_eq!(shown, r"frames\frame-00010.png");
        assert!(!shown.contains("Alice"));
        assert!(!shown.contains("Users"));
    }

    #[test]
    fn rotates_at_the_size_limit() {
        let dir = tmp_dir("rotate");
        // 用 256 字节 × 3 份，等价于 5 MiB × 5 的行为。
        let mut w = SizeRolling::with_limits(&dir, "t.log", 256, 3).unwrap();
        for i in 0..20 {
            writeln!(w, "line {i:02} {}", "-".repeat(20)).unwrap();
        }
        w.flush().unwrap();
        let files = w.files();
        assert_eq!(files.len(), 3, "必须正好保留 3 份：{files:?}");
        // 当前文件不超过上限太多（允许最后一次写入越过）。
        let cur = fs::metadata(&files[0]).unwrap().len();
        assert!(cur <= 256 + 64, "当前文件 {cur} 字节超过了上限的合理范围");
        assert_eq!(w.failures(), 0);
    }

    #[test]
    fn archives_are_numbered_and_oldest_is_dropped() {
        let dir = tmp_dir("archive");
        let mut w = SizeRolling::with_limits(&dir, "t.log", 128, 3).unwrap();
        // 每一行 ~60 字节，两行就会轮转一次。
        for i in 0..40 {
            writeln!(w, "record {i:03} xxxxxxxxxxxxxxxxxxxxxxxxxxxxx").unwrap();
        }
        w.flush().unwrap();
        // 命名必须是 t.log / t.log.1 / t.log.2，不能出现 t.log.3（超出 max_files）。
        assert!(dir.join("t.log").exists());
        assert!(dir.join("t.log.1").exists());
        assert!(dir.join("t.log.2").exists());
        assert!(!dir.join("t.log.3").exists(), "保留 3 份时不该出现 .3");
        // 最老的记录必须已经滚掉（不能无限增长）。
        let all: String = w
            .files()
            .iter()
            .map(|p| fs::read_to_string(p).unwrap())
            .collect::<Vec<_>>()
            .join("");
        assert!(all.contains("record 039"), "最新一条必须在：{all}");
        assert!(!all.contains("record 000"), "最早一条必须已被丢弃");
    }

    /// M-21：轮转失败（归档目标被只读锁住，模拟查看器/杀软占用）时必须退化为
    /// 「继续写当前文件」，而不是把 `file` 留空、之后所有日志静默丢弃。
    #[test]
    fn rotate_failure_degrades_to_appending_current_file() {
        let dir = tmp_dir("rotatefail");
        let mut w = SizeRolling::with_limits(&dir, "t.log", 256, 3).unwrap();
        // 先写满触发一次正常轮转，得到 t.log.1（每行 52 字节，第 5 行越界）。
        for i in 0..5 {
            writeln!(w, "record {i:03} {}", "-".repeat(40)).unwrap();
        }
        w.flush().unwrap();
        assert!(dir.join("t.log.1").exists(), "应已轮转出归档");

        // 把归档 t.log.1 设为只读 → 下一次轮转的 rename(t.log → t.log.1) 必然失败。
        {
            let mut perm = fs::metadata(dir.join("t.log.1")).unwrap().permissions();
            perm.set_readonly(true);
            fs::set_permissions(dir.join("t.log.1"), perm).unwrap();
        }

        // 继续写 6 行：第 5 行起每次都触发轮转失败 → 退化续写当前文件，一行都不能丢。
        for i in 5..11 {
            writeln!(w, "record {i:03} {}", "-".repeat(40)).unwrap();
        }
        w.flush().unwrap();
        // 核心回归：旧代码在轮转失败后把 `file` 留空，此后**每行**都进丢行分支
        // （failures 会一路涨）。修复后重开成功 ⇒ 一行都不该丢。
        // 注意：`writeln!` 的 write_fmt 会拆成多次 `write()`，轮转可能在行中间触发，
        // 单行内容可能被分到两个文件——所以只断言计数与「当前文件仍在接收写入」，
        // 不按整行跨文件拼接断言。
        assert_eq!(w.failures(), 0, "轮转失败但重开成功时不得计丢行");
        let cur = fs::read_to_string(dir.join("t.log")).unwrap();
        assert!(!cur.is_empty(), "失败后当前文件必须继续接收写入");
        assert!(cur.contains("010"), "最后一段写入必须落到当前文件：{cur:?}");

        // 收尾解除只读（t.log.* 可能都被轮转链挪过位），保证临时目录可清理。
        for entry in fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
            if entry.file_name().to_string_lossy().starts_with("t.log") {
                clear_readonly(&entry.path());
            }
        }
    }

    /// 测试收尾：解除只读。`set_readonly(false)` 的 clippy 顾虑（Unix 世界可写）
    /// 不适用于本仓库的唯一目标平台 Windows；仅测试使用。
    #[allow(clippy::permissions_set_readonly_false)]
    fn clear_readonly(p: &Path) {
        let Ok(meta) = fs::metadata(p) else {
            return;
        };
        let mut perm = meta.permissions();
        if perm.readonly() {
            perm.set_readonly(false);
            let _ = fs::set_permissions(p, perm);
        }
    }

    #[test]
    fn max_files_one_only_keeps_current() {
        let dir = tmp_dir("single");
        let mut w = SizeRolling::with_limits(&dir, "t.log", 64, 1).unwrap();
        for i in 0..10 {
            writeln!(w, "row {i} yyyyyyyyyyyyyyyyyyyyyyyy").unwrap();
        }
        w.flush().unwrap();
        assert_eq!(w.files().len(), 1);
        assert!(!dir.join("t.log.1").exists());
    }

    #[test]
    fn reopening_appends_to_existing_file() {
        // 进程重启后必须续写，不能把上次的日志清掉（用户排查问题时最需要上一次的尾巴）。
        let dir = tmp_dir("append");
        {
            let mut w = SizeRolling::with_limits(&dir, "t.log", 1 << 20, 5).unwrap();
            writeln!(w, "first run").unwrap();
            w.flush().unwrap();
        }
        {
            let mut w = SizeRolling::with_limits(&dir, "t.log", 1 << 20, 5).unwrap();
            writeln!(w, "second run").unwrap();
            w.flush().unwrap();
        }
        let text = fs::read_to_string(dir.join("t.log")).unwrap();
        assert!(text.contains("first run"), "重启后不能清空旧日志：{text}");
        assert!(text.contains("second run"));
    }

    #[test]
    fn constants_match_the_requirement() {
        // AC-NF5.2「5 MiB × 5」——这些数字是需求原文，改它必须改需求。
        assert_eq!(MAX_FILE_BYTES, 5 * 1024 * 1024);
        assert_eq!(MAX_FILES, 5);
        assert_eq!(DEFAULT_BANDS, 14);
    }

    #[test]
    fn write_never_errors_even_when_file_is_gone() {
        // 日志写失败绝不能把调用方（渲染线程）带崩：必须始终返回 Ok。
        let dir = tmp_dir("gone");
        let mut w = SizeRolling::with_limits(&dir, "t.log", 1 << 20, 2).unwrap();
        // 模拟「句柄没了」：先放掉句柄，再把整个目录删掉。
        // （Windows 上文件被占用时目录删不掉，所以必须先放句柄。）
        w.file = None;
        let _ = fs::remove_dir_all(&dir);
        write!(w, "still alive despite missing directory").expect("写日志失败不能报错给调用方");
        assert!(w.failures() > 0, "失败必须被计数（否则诊断时看不出日志丢了）");
    }
}
