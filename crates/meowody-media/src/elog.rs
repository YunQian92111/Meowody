// SPDX-License-Identifier: GPL-3.0-only
//! 网易云音乐播放位置：读客户端自己的 `cloudmusic.elog`（本地文件，只读）。
//!
//! # 为什么需要这个模块
//!
//! 网易云音乐 3.x **不往系统 SMTC 注册时间轴**：`TimelineProperties` 五字段全 0、
//! `LastUpdatedTime` 恒为 1601 年、`IsPlaybackPositionEnabled=false`。
//! 因此按 AC-3.6，进度条整体隐藏是事实正确的——但用户看不到「播到哪」，
//! 歌词也无法与歌声对齐（只能从第 1 行开始显示）。
//!
//! 除此之外它**没有任何可用的 IPC**：实测 `127.0.0.1:20017` 对所有候选路径
//! 返回 `HTTP/1.1 404 Not Found`；UI Automation 在主窗口
//! （`OrpheusBrowserHost`，内嵌 Chromium）下只能看到一个
//! `Chrome Legacy Window` 面板，没有任何 `Slider`/`ProgressBar` 控件。
//!
//! 唯一的真实数据来源是它**自己写的日志**
//! `%LOCALAPPDATA%\NetEase\CloudMusic\cloudmusic.elog`。日志里逐条记录播放事件：
//!
//! ```text
//! 【playing】,"native播放state",1,"1351520305_INHGXC"
//! 【playing】,"native播放资源load完成，开始播放",{"songId":"1351520305",...}
//! 【playing】,"setPlayingPosition",12.3
//! ```
//!
//! 时间是 `GetTickCount64` 口径的毫秒，所以「当前位置 = 基准位置 + (现在 − 基准时刻)」
//! 能做到毫秒级对齐（实测 10 秒间隔误差 7 ms）。
//!
//! # 边界与纪律（**改这个文件前必读**）
//!
//! 1. **只读**。不注入、不 Hook、不改内存、不联网。只 `File::open` 一个普通文件。
//! 2. **只取四样**：播放状态、位置、`songId`、时长/曲目元信息。
//!    **绝不读取、绝不落盘、绝不写日志** 日志里的 `musicurl`（带签名的播放地址）
//!    与任何用户路径。
//! 3. **必须能失效降级**。编码表是按实测字节反推的，客户端换编码就解不出来。
//!    任何失败都返回 `None` 并让上层退回「已播时长条」（`ProgressDisplay::ElapsedOnly`），
//!    **不报错、不弹窗、不刷日志**。
//! 4. **独立线程 + 增量读**。日志现在 13 MB 且持续增长，全量解码要几百毫秒，
//!    绝不能放在 UI 线程上。
//!
//! # 来源
//!
//! 解码表与事件匹配规则来自 [`YouRanCoder/netease-cloudmusic-detector-py`]（**MIT**），
//! 按算法重写而非逐行翻译；同一算法亦见于 `jx70/dsh-cloudmusic-player`（MIT）。
//!
//! [`YouRanCoder/netease-cloudmusic-detector-py`]: https://github.com/YouRanCoder/netease-cloudmusic-detector-py

use std::time::Duration;

/// 日志逐字节解码表（256 项）。
///
/// # 算法（来自参考实现的实测反推，不是猜测）
///
/// 对每个字节 `b`：取高半字节 `high = b >> 4`、低半字节 `low = b & 0x0F`，
/// 先算 `hex_digit = (high ^ ((low + 8) % 16)) % 16`，
/// 再还原 `hex_digit * 16 + (b >> 6) * 4 + (~high & 3)`。
///
/// 这是**纯函数**、与文件内容无关，所以编译期就能算好；这里用 `const fn`
/// 生成常量表，运行时零开销（比每次打开文件时再建表更省）。
const fn build_decode_table() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        let high = (b >> 4) as u32;
        let low = (b & 0x0F) as u32;
        let hex_digit = (high ^ ((low + 8) % 16)) % 16;
        let restored = hex_digit * 16 + ((b >> 6) as u32) * 4 + ((!high) & 3);
        table[b] = (restored & 0xFF) as u8;
        b += 1;
    }
    table
}

/// 解码表常量（见 [`build_decode_table`]）。
pub const DECODE_TABLE: [u8; 256] = build_decode_table();

/// 解码一段 elog 字节。
///
/// 逐字节查表替换，纯函数、不做 IO。非 UTF-8 的残字节用替换字符兜底
/// （日志是追加写的，读到的尾部可能截断在多字节字符中间）。
pub fn decode(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        out.push(DECODE_TABLE[b as usize]);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 一条日志行的头部：`[pid:tid:MMDD/HHMMSS:uptime_ms:LEVEL:file(line)]`。
///
/// 只解析出**需要的两个字段**：`uptime_ms`（位置推算的时间基）与行尾正文。
/// `pid`/`tid` 用于过滤（见 [`ElogState::apply_line`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineHeader {
    /// 进程 ID。
    pub pid: u32,
    /// 线程 ID。
    pub tid: u32,
    /// 系统运行时长（毫秒，`GetTickCount64` 口径）。
    ///
    /// **必须与 `GetTickCount64` 同源**：实测两者对齐误差 7 ms/10 s。
    /// 不能用 `QueryUnbiasedInterruptTime`（那个不含睡眠时间，合盖一晚就会错开几小时）。
    pub uptime_ms: u64,
    /// 正文在原始行里的字节偏移（跳过头部）。
    pub body_offset: usize,
}

/// 解析行头；不是合法日志行就返回 `None`。
pub fn parse_header(line: &str) -> Option<LineHeader> {
    // 形如：`[55840:11688:1205/143334:77641984:INFO:app.cpp(1231)] [2026-12-05 14:33:34] ...`
    //
    // 六段：pid、tid、`MMDD/HHMMSS`（日期与时间**合在**一段里）、uptime_ms、级别、文件(行)。
    let rest = line.strip_prefix('[')?;
    let close = rest.find(']')?;
    let head = &rest[..close];
    let mut parts = head.split(':');
    let pid = parts.next()?.parse().ok()?;
    let tid = parts.next()?.parse().ok()?;
    let _datetime = parts.next()?;
    let uptime_ms = parts.next()?.parse().ok()?;
    let _level = parts.next()?;
    Some(LineHeader {
        pid,
        tid,
        uptime_ms,
        body_offset: 1 + close + 1,
    })
}

/// 当前播放状态（只区分「在放」与「没在放」，够画进度条了）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ElogPlayState {
    /// 未知（还没见到任何状态事件）。
    #[default]
    Unknown,
    /// 正在播放。
    Playing,
    /// 暂停。
    Paused,
}

/// 没有看到 `Leave buffering!` 时，从起播锚点回退推进的等待上限。
///
/// 正常路径里新曲必须等网易云自己的 `Leave buffering!`（真正开始出声）之后才走表；
/// 10 秒仍没等到才当作客户端日志格式变化，回退到 load 时刻并在诊断里标记。
pub const AUDIO_START_FALLBACK_MS: u64 = 10_000;

/// `Leave buffering!` 早于 `Play`/`load` 出现时，最多允许提前多久被采用。
///
/// 真实客户端在下一首起播前会先写 `Enter buffering!`、`Leave buffering!`，再写
/// `Play <id>|resume` 与 `load`（实测两者相差 47ms，有时同毫秒）。窗口只取紧邻
/// 边界的 100ms：既能接住这种倒序，又不会把上一首曲中缓冲恢复的 Leave
/// （常见于用户刚恢复就切歌）误当成下一首的起播时刻。
pub const AUDIO_START_PENDING_WINDOW_MS: u64 = 100;

/// 从 elog 元数据事件解析出的当前曲目信息（只取匹配/时长需要的字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedTrackMetadata {
    id: String,
    duration_ms: u64,
    title: String,
    artists: String,
}

/// 从 elog 里重建出来的播放状态。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ElogState {
    /// 播放状态。
    pub play: ElogPlayState,
    /// 歌曲 ID。
    ///
    /// **比标题/艺术家可靠得多**：它是网易云自己的主键，可用它精确取歌词；
    /// `Play <id>|resume` 或资源 load 完成都会更新它。
    pub song_id: Option<String>,
    /// `song_id` 最近一次由新曲事件写下的时刻（`uptime_ms`）。
    pub song_id_uptime_ms: Option<u64>,
    /// 基准位置（seek 后的位置；新曲起播前为 0）。
    pub base: Duration,
    /// 基准时刻（`uptime_ms`，见 [`LineHeader::uptime_ms`]）。
    pub base_uptime_ms: u64,
    /// 最近一次事件的行号（诊断用；也用于判断「有没有新事件」）。
    pub last_seq: u64,

    // ---- 真正开始出声之前的等待 / 缓冲冻结（P0：歌词与进度基准）----
    /// 新曲已经 load / Play，但还没等到该曲的 `Leave buffering!`。
    ///
    /// 为真时 `position_at()` 在等待窗内恒返回 0；即使 `play` 已被
    /// `native播放state,1` 置为 Playing，也绝不按墙钟提前走表。
    pub waiting_audio_start: bool,
    /// 曲中卡顿：`Enter buffering!` 的时刻；期间位置冻结在 [`Self::base`]。
    pub buffering_since_uptime_ms: Option<u64>,
    /// `Leave buffering!` 出现在 `Play`/`load` 之前的暂存起播时刻。
    pub pending_audio_start_uptime_ms: Option<u64>,
    /// 超过 [`AUDIO_START_FALLBACK_MS`] 仍未等到 Leave，已回退到 load 基准。
    pub audio_start_fallback: bool,
    /// 最近一次 `Play`/资源 load 的时刻（诊断与回退锚点）。
    pub audio_loaded_uptime_ms: Option<u64>,
    /// 真正开始出声的时刻（该曲第一次 `Leave buffering!`）；回退态下仍为 None，
    /// 之后迟到的 Leave 会据此把位置重新对齐到真实出声点。
    pub audio_started_uptime_ms: Option<u64>,
    /// 最近一次 `Leave buffering!` 的 uptime（诊断）。
    pub last_leave_buffering_uptime_ms: Option<u64>,

    // ---- 曲目元信息（只来自 playOneTrackInPlayingList / checkPlayPrivilege）----
    /// 元信息里的曲目 id；只有与 [`Self::song_id`] 相同才可用于时长与匹配。
    pub track_meta_id: Option<String>,
    /// 当前元信息曲目的总时长（毫秒）。
    pub track_duration_ms: u64,
    /// 元信息曲名（用于门控比对，不用于显示）。
    pub track_title: String,
    /// 元信息歌手（多个用 `" / "` 连接）。
    pub track_artists: String,
    /// 最近一次元信息事件的 uptime（诊断）。
    pub track_meta_uptime_ms: Option<u64>,
}

impl ElogState {
    /// 当前播放位置：真实出声点（Leave）之后才推进；暂停 / 缓冲期间冻结。
    ///
    /// 新曲在等 `Leave buffering!` 时恒为 0；超过
    /// [`AUDIO_START_FALLBACK_MS`] 仍没有 Leave 才回退到 load 锚点。
    pub fn position_at(&self, now_uptime_ms: u64) -> Duration {
        if self.waiting_audio_start {
            // 只有 Playing 才允许回退推进；暂停中的等待不能把暂停时间算进去。
            let waited = now_uptime_ms.saturating_sub(self.base_uptime_ms);
            if self.play == ElogPlayState::Playing && waited >= AUDIO_START_FALLBACK_MS {
                return Duration::from_millis(waited);
            }
            return Duration::ZERO;
        }
        if self.buffering_since_uptime_ms.is_some() {
            return self.base;
        }
        if self.play != ElogPlayState::Playing {
            return self.base;
        }
        let elapsed = now_uptime_ms.saturating_sub(self.base_uptime_ms);
        self.base.saturating_add(Duration::from_millis(elapsed))
    }

    /// 是否已拿到可用的播放位置。
    ///
    /// 判据：见过至少一个状态事件（`play != Unknown`）且 `song_id` 已就位。
    /// 两者缺一都可能把「上一首的残留」当成这一首。
    pub fn is_usable(&self) -> bool {
        self.play != ElogPlayState::Unknown && self.song_id.is_some()
    }

    /// 与当前 `song_id` 对应的曲目总时长；元信息 id 不匹配时返回 `None`。
    pub fn current_track_duration(&self) -> Option<Duration> {
        let song = self.song_id.as_deref()?;
        if self.track_meta_id.as_deref() == Some(song) && self.track_duration_ms > 0 {
            Some(Duration::from_millis(self.track_duration_ms))
        } else {
            None
        }
    }

    /// 把等待起播超时的状态落成回退标记（由后台线程每轮与事件处理时调用）。
    ///
    /// `position_at()` 本身也能在超时后给出回退位置；这里额外把状态固化，
    /// 让诊断能明确看到 `audio_start_fallback=true`。
    pub fn settle_audio_start_fallback(&mut self, now_uptime_ms: u64) {
        if self.waiting_audio_start
            && self.audio_started_uptime_ms.is_none()
            && self.play == ElogPlayState::Playing
            && now_uptime_ms.saturating_sub(self.base_uptime_ms) >= AUDIO_START_FALLBACK_MS
        {
            self.waiting_audio_start = false;
            self.audio_start_fallback = true;
            self.buffering_since_uptime_ms = None;
        }
    }
}

/// 从一行正文里提取事件（返回是否改动了状态）。
///
/// | 事件 | 用途 |
/// |---|---|
/// | `Play <id>_...|resume|...` | 新曲开始：收 id，进入等待真实出声 |
/// | `"native播放资源load完成，开始播放"` | 新曲资源就绪：收 `songId`，仍等待真实出声 |
/// | `Leave buffering!` | 真正开始出声 / 曲中恢复；新曲从这一刻走表 |
/// | `Enter buffering!` | 曲中卡顿：冻结在当前位置 |
/// | `"native播放state",N` | 状态切换；`1` = 播放、`2` = 暂停 |
/// | `"setPlayingPosition",X` | seek：基准改为 X 秒 |
/// | `playOneTrackInPlayingList` / `checkPlayPrivilege` | 只取曲目元信息（时长/标题/歌手），**不当起播** |
/// | `{"actionId":"exitApp"}` | 客户端退出：整份状态归零 |
///
/// **故意不认** `PlayerBufferingEnd` / `PlayerBuffering`：前者实测可滞后 17 秒，
/// 后者只是缓冲状态通知，都不能作为真正出声的基准。
pub fn apply_line(state: &mut ElogState, body: &str, uptime_ms: u64) -> bool {
    let before = state.clone();

    // 清掉过期的「Leave 先于 load」暂存，避免很久以前的 Leave 被新曲误用。
    if let Some(pending) = state.pending_audio_start_uptime_ms
        && uptime_ms.saturating_sub(pending) > AUDIO_START_PENDING_WINDOW_MS
    {
        state.pending_audio_start_uptime_ms = None;
    }
    // 上一拍就已超过 10 秒没有 Leave：先把回退态固化，再处理新事件。
    state.settle_audio_start_fallback(uptime_ms);

    if body.contains("\"actionId\":\"exitApp\"") {
        reset_all(state);
    } else if body.contains("\"native播放资源load完成，开始播放\"") {
        if let Some(id) = extract_song_id(body) {
            begin_track(state, &id, uptime_ms, true);
        }
    } else if let Some(id) = extract_play_song_id(body) {
        begin_track(state, &id, uptime_ms, false);
    } else if let Some(v) = extract_state(body) {
        apply_play_state(state, v, uptime_ms);
    } else if body.contains("Enter buffering!") {
        enter_buffering(state, uptime_ms);
    } else if body.contains("Leave buffering!") {
        leave_buffering(state, uptime_ms);
    } else if body.contains("\"playOneTrackInPlayingList\"") || body.contains("\"checkPlayPrivilege\"") {
        if let Some(meta) = parse_track_metadata(body) {
            apply_track_metadata(state, meta, uptime_ms);
        }
    } else if let Some(pos) = extract_position(body) {
        // 显式 seek：位置立刻对齐目标，并清掉正在进行的缓冲冻结。
        state.base = pos;
        state.base_uptime_ms = uptime_ms;
        state.waiting_audio_start = false;
        state.audio_start_fallback = false;
        state.buffering_since_uptime_ms = None;
        state.pending_audio_start_uptime_ms = None;
        if state.audio_started_uptime_ms.is_none() {
            state.audio_started_uptime_ms = Some(uptime_ms);
        }
    }

    // 事件本身可能是超过 10 秒等待后的第一条（例如 state=1 在 12 秒才到）。
    state.settle_audio_start_fallback(uptime_ms);
    state.last_seq = state.last_seq.wrapping_add(1);
    *state != before
}

fn reset_all(state: &mut ElogState) {
    let last_seq = state.last_seq;
    *state = ElogState {
        last_seq,
        ..Default::default()
    };
}

/// 新曲事件（`Play` 或资源 load）。同一曲的重复事件幂等；换曲才重置位置。
fn begin_track(state: &mut ElogState, id: &str, uptime_ms: u64, load_event: bool) {
    if state.song_id.as_deref() == Some(id) {
        // 同一曲：Play 先到、load 后到时只补上 load 时刻；重复行不重置已走的位置。
        if load_event {
            if state.audio_loaded_uptime_ms.is_none() {
                state.audio_loaded_uptime_ms = Some(uptime_ms);
                if state.waiting_audio_start {
                    // 回退锚点按真正的 load 时刻算，而不是早几十毫秒的 Play。
                    state.base_uptime_ms = uptime_ms;
                }
            } else if state.audio_loaded_uptime_ms == Some(uptime_ms) {
                // 完全重复的 load 行：无操作。
            }
        }
        return;
    }

    // 换曲：上一曲的起播/缓冲/seek 状态全部作废。
    state.song_id = Some(id.to_owned());
    state.song_id_uptime_ms = Some(uptime_ms);
    state.base = Duration::ZERO;
    state.base_uptime_ms = uptime_ms;
    state.waiting_audio_start = true;
    state.buffering_since_uptime_ms = None;
    state.audio_start_fallback = false;
    state.audio_loaded_uptime_ms = load_event.then_some(uptime_ms);
    state.audio_started_uptime_ms = None;
    state.last_leave_buffering_uptime_ms = None;

    // 元信息只在与当前 songId 相同的时候保留；否则清除，避免把上一首时长带过来。
    if state.track_meta_id.as_deref() != Some(id) {
        state.track_meta_id = None;
        state.track_duration_ms = 0;
        state.track_title.clear();
        state.track_artists.clear();
        state.track_meta_uptime_ms = None;
    }

    // 真实日志里下一首可能是 Leave 先于 Play/load 到达；窗口内直接采用该起点。
    if let Some(pending) = state.pending_audio_start_uptime_ms
        && pending <= uptime_ms
        && uptime_ms.saturating_sub(pending) <= AUDIO_START_PENDING_WINDOW_MS
    {
        state.waiting_audio_start = false;
        state.audio_started_uptime_ms = Some(pending);
        state.base_uptime_ms = pending;
        if state.play == ElogPlayState::Unknown {
            // 已经有真实 Leave 作为出声点；即使状态行还没出现，也可开始走表。
            state.play = ElogPlayState::Playing;
        }
    }
    state.pending_audio_start_uptime_ms = None;
}

fn apply_play_state(state: &mut ElogState, value: u32, uptime_ms: u64) {
    let next = if value == 1 {
        ElogPlayState::Playing
    } else {
        ElogPlayState::Paused
    };
    if next == state.play {
        return;
    }
    if state.waiting_audio_start && state.audio_started_uptime_ms.is_none() {
        // 状态可以先变成 Playing，但位置必须继续等真实出声的 Leave。
        if next == ElogPlayState::Paused {
            state.base = Duration::ZERO;
            state.base_uptime_ms = uptime_ms;
        } else if state.play == ElogPlayState::Paused {
            // 暂停期间不累计等待时间：恢复时把回退锚点挪到恢复这一刻。
            state.base = Duration::ZERO;
            state.base_uptime_ms = uptime_ms;
        }
        state.play = next;
        return;
    }
    let frozen = state.position_at(uptime_ms);
    state.base = frozen;
    state.base_uptime_ms = uptime_ms;
    state.play = next;
}

fn enter_buffering(state: &mut ElogState, uptime_ms: u64) {
    if state.buffering_since_uptime_ms.is_some() {
        return;
    }
    if !state.waiting_audio_start && (state.audio_started_uptime_ms.is_some() || state.audio_start_fallback) {
        // 曲中卡顿：把此刻位置冻进 base；Leave 时再从同一位置继续。
        // 已进入 10 秒回退态同理：回退基准已开始推进，缓冲期间绝不能退回 0。
        let frozen = state.position_at(uptime_ms);
        state.base = frozen;
        state.base_uptime_ms = uptime_ms;
    }
    state.buffering_since_uptime_ms = Some(uptime_ms);
}

fn leave_buffering(state: &mut ElogState, uptime_ms: u64) {
    // 完全相同的重复 Leave 行幂等（真实日志里 Enter 与 Leave 可以同一毫秒）。
    if state.last_leave_buffering_uptime_ms == Some(uptime_ms) {
        return;
    }
    // 新曲可能连续更新：每次新曲开始都会清空 last_leave，所以这里只需防同曲重复。
    state.last_leave_buffering_uptime_ms = Some(uptime_ms);

    if state.audio_started_uptime_ms.is_none() {
        if state.song_id.is_some() || state.waiting_audio_start || state.audio_start_fallback {
            if state.audio_start_fallback && state.buffering_since_uptime_ms.take().is_some() {
                // 回退起播后已经经历过 Enter：这次 Leave 是曲中缓冲恢复，不是首次出声。
                // 保留 Enter 时冻结的 base，只从这一刻续走，避免整首进度回跳。
                state.base_uptime_ms = uptime_ms;
                state.pending_audio_start_uptime_ms = None;
                if state.play == ElogPlayState::Unknown {
                    state.play = ElogPlayState::Playing;
                }
                return;
            }
            // 当前曲目的第一次真实出声：位置从 0 开始，从这一刻走表。
            // 即使此前已进入 10s 回退态，迟到的真实 Leave 也重新对齐到真实出声点。
            state.waiting_audio_start = false;
            state.audio_start_fallback = false;
            state.base = Duration::ZERO;
            state.base_uptime_ms = uptime_ms;
            state.audio_started_uptime_ms = Some(uptime_ms);
            if state.play == ElogPlayState::Unknown {
                // load/Play 与 Leave 都已出现，说明播放管线已真正出声。
                // （若暂停状态先到，play 已是 Paused，这里保持 Paused 不推进。）
                state.play = ElogPlayState::Playing;
            }
            state.buffering_since_uptime_ms = None;
            state.pending_audio_start_uptime_ms = None;
        } else {
            // 还没有任何曲目信息：可能是下一首的 Leave 先于 Play/load 到达。
            state.pending_audio_start_uptime_ms = Some(uptime_ms);
            state.buffering_since_uptime_ms = None;
        }
        return;
    }

    // 已出声后的 Leave：从冻结位置继续；同时暂存为「下一首可能先写 Leave」的候选。
    if state.buffering_since_uptime_ms.take().is_some() {
        state.base_uptime_ms = uptime_ms;
    }
    state.pending_audio_start_uptime_ms = Some(uptime_ms);
}

fn apply_track_metadata(state: &mut ElogState, meta: ParsedTrackMetadata, uptime_ms: u64) {
    state.track_meta_id = Some(meta.id);
    state.track_duration_ms = meta.duration_ms;
    state.track_title = meta.title;
    state.track_artists = meta.artists;
    state.track_meta_uptime_ms = Some(uptime_ms);
}

/// `Play 2714744130_3VC8Y2|resume|1RM9TN` → 当前曲目 id。
///
/// 只认真正进入播放管线的 `|resume|` 事件；没在 `Play` 之后的其它文本一律忽略。
fn extract_play_song_id(body: &str) -> Option<String> {
    let idx = body.rfind("Play ")?;
    let rest = &body[idx + "Play ".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let after = &rest[digits.len()..];
    if !after.starts_with('_') || !after.contains("|resume|") {
        return None;
    }
    Some(digits)
}

/// 从 `playOneTrackInPlayingList` / `checkPlayPrivilege` 中取曲目元信息。
///
/// 这里只解析事件自带的 JSON（不含 `musicurl`，也不会读取/打印它），
/// 用 workspace 已有的 `serde_json` 避免手搓字符串解析在转义/中文名上出错。
fn parse_track_metadata(body: &str) -> Option<ParsedTrackMetadata> {
    let start = body
        .find("\"playOneTrackInPlayingList\",")
        .map(|i| i + "\"playOneTrackInPlayingList\",".len())
        .or_else(|| {
            body.find("\"checkPlayPrivilege\",")
                .map(|i| i + "\"checkPlayPrivilege\",".len())
        })?;
    let tail = body.get(start..)?;
    let open = tail.find('{')?;
    let close = tail.rfind('}')?;
    let value: serde_json::Value = serde_json::from_str(tail.get(open..=close)?).ok()?;
    let track = value.get("track").unwrap_or(&value);
    let id = match track.get("id")? {
        serde_json::Value::String(s) if !s.trim().is_empty() => s.trim().to_owned(),
        serde_json::Value::Number(n) if n.is_u64() => n.to_string(),
        _ => return None,
    };
    let duration_ms = track.get("duration").and_then(serde_json::Value::as_u64).unwrap_or(0);
    let title = track
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let artists = track
        .get("artists")
        .and_then(serde_json::Value::as_array)
        .map(|artists| {
            artists
                .iter()
                .filter_map(|artist| artist.get("name").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .unwrap_or_default();
    if duration_ms == 0 && title.is_empty() && artists.is_empty() {
        return None;
    }
    Some(ParsedTrackMetadata {
        id,
        duration_ms,
        title,
        artists,
    })
}

/// `"native播放state",1`（可能带 `,"<songId>_<rand>"` 第三段）。
fn extract_state(body: &str) -> Option<u32> {
    let idx = body.find("\"native播放state\",")?;
    let rest = &body[idx + "\"native播放state\",".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// `"setPlayingPosition",12.3`（秒，可能是小数）。
fn extract_position(body: &str) -> Option<Duration> {
    let idx = body.find("\"setPlayingPosition\",")?;
    let rest = &body[idx + "\"setPlayingPosition\",".len()..];
    let num: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let secs: f64 = num.parse().ok()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    // M-01：`Duration::from_secs_f64` 在 secs > u64::MAX 秒（≈1.8e19）时 panic，
    // 而数字过滤器接受 `"99999999999999999999"`（1e20）这类值——一行畸形数据
    // 就会永久杀死 elog 线程（进度条 + songId 门控失效直到重启）。
    // 超过一周的播放位置没有任何意义，直接当作不可解析丢弃。
    const MAX_POSITION_SECS: f64 = 7.0 * 24.0 * 3600.0;
    if secs > MAX_POSITION_SECS {
        return None;
    }
    Some(Duration::from_secs_f64(secs))
}

/// 从 `{"songId":"1351520305",...}` 这类 JSON 片段里抠 songId。
///
/// 不引入 JSON 解析器：这是一个**单字段**、格式稳定、且失败必须静默的路径，
/// 为它拉一个解析依赖不值得。抠不到就返回 `None`（上层退回标题匹配）。
fn extract_song_id(body: &str) -> Option<String> {
    let idx = body.find("\"songId\"")?;
    let rest = &body[idx + "\"songId\"".len()..];
    let rest = rest.trim_start_matches(':').trim_start();
    if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"')?;
        let id = &stripped[..end];
        return (!id.is_empty()).then(|| id.to_owned());
    }
    // 也可能是裸数字（`"songId":1351520305`）
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty()).then_some(digits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_table_is_a_bijection() {
        // 逐字节替换必须是双射，否则两种原始字节会解成同一个字符，信息不可逆。
        let mut seen = [false; 256];
        for &v in DECODE_TABLE.iter() {
            assert!(!seen[v as usize], "解码表不是双射：{v} 出现两次");
            seen[v as usize] = true;
        }
    }

    /// M-01 回归：巨大 `setPlayingPosition` 值（数字过滤器接受 1e20 这类输入）
    /// 不能再让 `Duration::from_secs_f64` panic —— panic 会杀死 elog 线程，
    /// 进度条与 songId 门控永久失效直到重启。
    #[test]
    fn huge_position_is_rejected_not_panic() {
        assert_eq!(
            extract_position(r#""setPlayingPosition",99999999999999999999"#),
            None,
            "1e20 秒必须被拒绝（旧代码在此 panic）"
        );
        assert_eq!(
            extract_position(r#""setPlayingPosition",12.3"#),
            Some(Duration::from_secs_f64(12.3))
        );
        assert_eq!(extract_position(r#""setPlayingPosition",0"#), Some(Duration::ZERO));
        // 边界：一周以内仍有效，一周以上拒绝。
        assert_eq!(
            extract_position(r#""setPlayingPosition",604799"#),
            Some(Duration::from_secs(604_799))
        );
        assert_eq!(extract_position(r#""setPlayingPosition",604801"#), None);
        // 非有限值与负数照旧拒绝。
        assert_eq!(extract_position(r#""setPlayingPosition",-1"#), None);
        assert_eq!(extract_position(r#""setPlayingPosition",nan"#), None);
    }

    /// 解码必须能还原任意 ASCII 原文（用反表构造「编码后」的字节）。
    ///
    /// 这条同时也证明了解码表确实对得上：真实日志解出来是可读文本
    /// （本机实测解出 `[55840:11688:1205/143334:...]` 这样的行头）。
    #[test]
    fn decode_restores_arbitrary_ascii() {
        // 反表：decoded 字节 -> 原始字节
        let mut inverse = [0u8; 256];
        for (orig, &dec) in DECODE_TABLE.iter().enumerate() {
            inverse[dec as usize] = orig as u8;
        }
        let plain = b"[55840:11688:1205/143334:77641984:INFO:app.cpp(1231)] \xe3\x80\x90\xe3\x80\x91";
        let encoded: Vec<u8> = plain.iter().map(|&p| inverse[p as usize]).collect();
        let text = decode(&encoded);
        assert_eq!(text.as_bytes(), plain, "解码必须逐字节还原原文");
        assert!(text.starts_with('['));
        assert!(text.contains("77641984"), "行头里的 uptime 必须可读");
    }

    #[test]
    fn header_parsing_extracts_uptime() {
        let line = "[55840:11688:1205/143334:77641984:INFO:app.cpp(1231)] [2026-12-05 14:33:34] 【playing】,x";
        let h = parse_header(line).expect("合法行头必须能解析");
        assert_eq!(h.pid, 55840);
        assert_eq!(h.tid, 11688);
        assert_eq!(h.uptime_ms, 77641984);
        assert!(
            line[h.body_offset..].trim_start().starts_with("[2026"),
            "正文应紧跟在行头之后，实际 {:?}",
            &line[h.body_offset..]
        );
    }

    #[test]
    fn header_rejects_non_log_lines() {
        assert!(parse_header("").is_none());
        assert!(parse_header("随便一行中文").is_none());
        assert!(parse_header("[1:2:3]").is_none(), "字段不足必须拒绝");
    }

    #[test]
    fn state_event_parsing() {
        let body = "【playing】,\"native播放state\",1,\"1351520305_INHGXC\"";
        assert_eq!(extract_state(body), Some(1));
        let body = "【playing】,\"native播放state\",2";
        assert_eq!(extract_state(body), Some(2));
        assert_eq!(extract_state("没有这个事件"), None);
    }

    #[test]
    fn position_event_parsing() {
        assert_eq!(
            extract_position("【playing】,\"setPlayingPosition\",12.3"),
            Some(Duration::from_secs_f64(12.3))
        );
        assert_eq!(
            extract_position("【playing】,\"setPlayingPosition\",0"),
            Some(Duration::ZERO)
        );
        assert_eq!(extract_position("无关行"), None);
    }

    #[test]
    fn song_id_parsing_handles_both_shapes() {
        let a = r#"【playing】,"native播放资源load完成，开始播放",{"bitrate":4999,"songId":"1351520305","fileSize":26081256}"#;
        assert_eq!(extract_song_id(a).as_deref(), Some("1351520305"));
        // 裸数字形式
        assert_eq!(
            extract_song_id(r#"{"songId":1351520305}"#).as_deref(),
            Some("1351520305")
        );
        assert_eq!(extract_song_id("无关行"), None);
    }

    fn load(st: &mut ElogState, id: &str, t: u64) {
        let body = format!(r#"【playing】,"native播放资源load完成，开始播放",{{"songId":"{id}"}}"#);
        apply_line(st, &body, t);
    }

    fn play_id(st: &mut ElogState, id: &str, t: u64) {
        apply_line(st, &format!("Play {id}_TOKEN|resume|TOKEN2"), t);
    }

    fn state(st: &mut ElogState, value: u32, t: u64) {
        apply_line(st, &format!(r#"【playing】,"native播放state",{value}"#), t);
    }

    fn metadata(st: &mut ElogState, id: &str, duration: u64, title: &str, artist: &str, t: u64) {
        let body = format!(
            r#"【playing】,"playOneTrackInPlayingList",{{"id":"{id}","track":{{"id":"{id}","duration":{duration},"name":"{title}","artists":[{{"id":"1","name":"{artist}"}}]}}}}"#
        );
        apply_line(st, &body, t);
    }

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn play_event_parsing_requires_resume_and_numeric_id() {
        assert_eq!(
            extract_play_song_id("Play 2714744130_3VC8Y2|resume|1RM9TN").as_deref(),
            Some("2714744130")
        );
        assert_eq!(extract_play_song_id("Play abc|resume|x"), None);
        assert_eq!(extract_play_song_id("Play 123_abc|pause|x"), None);
        assert_eq!(extract_play_song_id("playOneTrackInPlayingList"), None);
    }

    #[test]
    fn metadata_parsing_reads_duration_title_and_artists() {
        let body = r#"【playing】,"playOneTrackInPlayingList",{"id":"2714744130","track":{"id":"2714744130","duration":248377,"name":"爱似水仙(盛开在冬天的水仙)","artists":[{"id":"1","name":"李雨霏_晚饭"},{"id":"2","name":"Guest"}]}}"#;
        let meta = parse_track_metadata(body).expect("元信息事件必须可解析");
        assert_eq!(meta.id, "2714744130");
        assert_eq!(meta.duration_ms, 248_377);
        assert_eq!(meta.title, "爱似水仙(盛开在冬天的水仙)");
        assert_eq!(meta.artists, "李雨霏_晚饭 / Guest");

        let check = r#"【playing】,"checkPlayPrivilege",{"id":"108914","duration":267946,"name":"江南","artists":[{"name":"林俊杰"}]}"#;
        let meta = parse_track_metadata(check).expect("checkPlayPrivilege 也带时长");
        assert_eq!(meta.id, "108914");
        assert_eq!(meta.duration_ms, 267_946);
        assert_eq!(meta.artists, "林俊杰");
    }

    #[test]
    fn state_machine_reconstructs_position_only_after_leave() {
        let mut st = ElogState::default();
        assert!(!st.is_usable(), "什么都没见过时不可用");

        load(&mut st, "42", 1_000);
        state(&mut st, 1, 1_000);
        assert!(st.is_usable());
        assert_eq!(st.play, ElogPlayState::Playing);
        assert_eq!(st.song_id.as_deref(), Some("42"));
        assert_eq!(st.song_id_uptime_ms, Some(1_000));
        assert!(st.waiting_audio_start, "load 之后必须等待真实出声");
        assert_eq!(st.position_at(5_000), Duration::ZERO, "等待 Leave 期间不得走表");

        // 5 秒后才真正出声：位置从 Leave 时刻从 0 开始。
        apply_line(&mut st, "audio_player.cpp(518)] Leave buffering!", 6_000);
        assert!(!st.waiting_audio_start);
        assert_eq!(st.audio_started_uptime_ms, Some(6_000));
        assert_eq!(st.position_at(6_000), Duration::ZERO);
        assert_eq!(st.position_at(8_000), Duration::from_secs(2));

        // seek 到 100 秒（此刻 uptime 8_000）。
        apply_line(&mut st, r#"【playing】,"setPlayingPosition",100"#, 8_000);
        assert_eq!(st.position_at(8_000), Duration::from_secs(100));
        assert_eq!(st.position_at(10_000), Duration::from_secs(102));

        // 暂停：位置冻结在暂停那一刻。
        state(&mut st, 2, 12_000);
        assert_eq!(st.play, ElogPlayState::Paused);
        assert_eq!(st.position_at(12_000), Duration::from_secs(104));
        assert_eq!(st.position_at(60_000), Duration::from_secs(104), "暂停期间不得推进");

        // 恢复播放（uptime 90_000）：从冻结位置继续。
        state(&mut st, 1, 90_000);
        assert_eq!(st.position_at(91_000), Duration::from_secs(105));
    }

    #[test]
    fn long_buffer_waits_until_leave_buffering() {
        let mut st = ElogState::default();
        load(&mut st, "2714744130", 1_000);
        state(&mut st, 1, 1_400);
        apply_line(&mut st, "Enter buffering!", 1_500);
        assert_eq!(st.position_at(1_500), Duration::ZERO);
        assert_eq!(st.position_at(4_500), Duration::ZERO, "Enter/Leave 之间不能预先走表");
        apply_line(&mut st, "Leave buffering!", 4_600);
        assert_eq!(st.position_at(4_600), Duration::ZERO);
        assert_eq!(st.position_at(5_600), Duration::from_secs(1));
        assert_eq!(
            st.position_at(10_000),
            Duration::from_millis(5_400),
            "必须从 Leave 起算，不是从 load 起算"
        );
    }

    #[test]
    fn cached_fast_start_uses_leave_time() {
        let mut st = ElogState::default();
        load(&mut st, "42", 1_000);
        apply_line(&mut st, "Leave buffering!", 1_234);
        assert_eq!(st.position_at(2_234), Duration::from_secs(1));
    }

    #[test]
    fn leave_before_load_is_adopted_once_load_arrives() {
        let mut st = ElogState::default();
        apply_line(&mut st, "Leave buffering!", 1_000);
        assert_eq!(st.song_id, None, "仅有 Leave 不能凭空造曲目");
        assert_eq!(st.pending_audio_start_uptime_ms, Some(1_000));
        load(&mut st, "1983451257", 1_050);
        assert_eq!(st.song_id.as_deref(), Some("1983451257"));
        assert!(!st.waiting_audio_start, "load 必须采用刚出现的 Leave");
        assert_eq!(st.audio_started_uptime_ms, Some(1_000));
        assert_eq!(st.position_at(2_000), Duration::from_secs(1));
        assert_eq!(
            st.position_at(2_050),
            ms(1_050),
            "1.05s 是 Leave@1000 到 2050 的实际间隔"
        );
    }

    #[test]
    fn real_order_enter_leave_play_load_starts_new_track_at_leave() {
        let mut st = ElogState::default();
        load(&mut st, "A", 500);
        apply_line(&mut st, "Leave buffering!", 700);
        state(&mut st, 1, 700);
        assert_eq!(st.position_at(5_000), ms(4_300));

        // 真实日志：下一首会先 Enter→Leave→Play→load。
        apply_line(&mut st, "Enter buffering!", 5_000);
        apply_line(&mut st, "Leave buffering!", 5_000);
        play_id(&mut st, "B", 5_000);
        load(&mut st, "B", 5_047);
        assert_eq!(st.song_id.as_deref(), Some("B"));
        assert_eq!(st.audio_started_uptime_ms, Some(5_000));
        assert_eq!(
            st.position_at(6_000),
            Duration::from_secs(1),
            "B 必须从自己的 Leave 起算"
        );
    }

    #[test]
    fn mid_song_recovery_leave_does_not_anchor_the_next_track() {
        let mut st = ElogState::default();
        load(&mut st, "A", 1_000);
        apply_line(&mut st, "Leave buffering!", 1_200);
        state(&mut st, 1, 1_200);
        // A 曲中卡顿后恢复：这个 Leave 是 A 的续播，不是下一首 B 的起播。
        apply_line(&mut st, "Enter buffering!", 5_000);
        apply_line(&mut st, "Leave buffering!", 5_700);
        assert_eq!(st.position_at(5_700), ms(3_800), "恢复瞬间仍冻结在进入缓冲时的位置");
        // 用户很快切到 B（离 A 的恢复 Leave 只有 300ms），B 必须等自己的 Leave。
        play_id(&mut st, "B", 6_000);
        load(&mut st, "B", 6_040);
        assert!(
            st.waiting_audio_start,
            "上一曲曲中恢复的 Leave 在窗口外，不能被 B 当成起播"
        );
        assert_eq!(st.position_at(8_000), Duration::ZERO, "B 在自身 Leave 前不得走表");
        apply_line(&mut st, "Leave buffering!", 9_000);
        assert_eq!(st.audio_started_uptime_ms, Some(9_000));
        assert_eq!(st.position_at(10_000), Duration::from_secs(1));
    }

    #[test]
    fn mid_song_stall_freezes_and_resumes_without_jump() {
        let mut st = ElogState::default();
        load(&mut st, "42", 1_000);
        apply_line(&mut st, "Leave buffering!", 1_200);
        assert_eq!(st.position_at(5_000), ms(3_800));
        apply_line(&mut st, "Enter buffering!", 5_000);
        assert_eq!(st.position_at(6_000), ms(3_800), "缓冲期间位置冻结");
        apply_line(&mut st, "Leave buffering!", 7_000);
        assert_eq!(st.position_at(7_000), ms(3_800), "恢复瞬间不回跳");
        // 1.2s→5.0s 播放 3.8s；5.0s→7.0s 缓冲 2s 不计；7.0s→8.0s 再播 1s ⇒ 4.8s。
        assert_eq!(st.position_at(8_000), ms(4_800));
    }

    #[test]
    fn pause_and_resume_during_buffering_stays_frozen_then_continues_once() {
        let mut st = ElogState::default();
        load(&mut st, "42", 1_000);
        apply_line(&mut st, "Leave buffering!", 1_200);
        apply_line(&mut st, "Enter buffering!", 3_000);
        assert_eq!(st.position_at(3_000), ms(1_800));
        // 缓冲期间暂停、恢复：既不能重复扣、也不能在 Leave 前偷走。
        state(&mut st, 2, 4_000);
        assert_eq!(st.position_at(5_000), ms(1_800));
        state(&mut st, 1, 5_200);
        assert_eq!(st.position_at(5_900), ms(1_800));
        apply_line(&mut st, "Leave buffering!", 6_000);
        assert_eq!(st.position_at(6_000), ms(1_800));
        assert_eq!(st.position_at(7_000), ms(2_800), "缓冲结束后只继续走一次");

        // 正常曲中暂停 60s 再恢复，不重复计费、不回跳。
        state(&mut st, 2, 8_000);
        assert_eq!(st.position_at(8_000), ms(3_800));
        state(&mut st, 1, 68_000);
        assert_eq!(st.position_at(69_000), ms(4_800));
    }

    #[test]
    fn waiting_without_leave_falls_back_after_ten_seconds_and_realigns_on_late_leave() {
        let mut st = ElogState::default();
        load(&mut st, "42", 1_000);
        state(&mut st, 1, 1_000);
        assert_eq!(st.position_at(10_999), Duration::ZERO, "10s 内绝不允许提前走表");
        assert_eq!(st.position_at(11_000), Duration::from_secs(10), "10s 后才允许回退");
        st.settle_audio_start_fallback(11_000);
        assert!(st.audio_start_fallback, "回退必须标记诊断");
        assert!(!st.waiting_audio_start);
        assert_eq!(st.position_at(12_000), Duration::from_secs(11));

        // 迟到的真实 Leave：重新对齐到真实出声点（从 0 开始）。
        apply_line(&mut st, "Leave buffering!", 15_000);
        assert!(!st.audio_start_fallback);
        assert_eq!(st.audio_started_uptime_ms, Some(15_000));
        assert_eq!(st.position_at(15_000), Duration::ZERO);
        assert_eq!(st.position_at(16_000), Duration::from_secs(1));
    }

    #[test]
    fn buffering_after_audio_start_fallback_freezes_and_resumes_without_jumping_back() {
        let mut st = ElogState::default();
        load(&mut st, "42", 1_000);
        state(&mut st, 1, 1_000);
        assert_eq!(st.position_at(12_000), Duration::from_secs(11));
        st.settle_audio_start_fallback(12_000);
        assert!(st.audio_start_fallback);

        // 回退走表途中卡顿：冻结在 11s，不能退回 0。
        apply_line(&mut st, "Enter buffering!", 12_000);
        assert_eq!(st.position_at(13_000), Duration::from_secs(11));
        // 缓冲恢复：从 11s 续走，且不会把 audio_start_fallback 当成首次出声而归零。
        apply_line(&mut st, "Leave buffering!", 13_000);
        assert_eq!(st.position_at(13_000), Duration::from_secs(11));
        assert_eq!(st.position_at(14_000), Duration::from_secs(12));
        assert!(st.audio_start_fallback);
        assert_eq!(st.audio_started_uptime_ms, None);

        // 再来一次卡顿/恢复：同样保持进度，不触发迟到 Leave 的归零重对齐。
        apply_line(&mut st, "Enter buffering!", 15_000);
        assert_eq!(st.position_at(16_000), Duration::from_secs(13));
        apply_line(&mut st, "Leave buffering!", 16_000);
        assert_eq!(st.position_at(17_000), Duration::from_secs(14));
    }

    #[test]
    fn multiple_tracks_reset_and_exit_clears_every_field() {
        let mut st = ElogState::default();
        metadata(&mut st, "A", 200_000, "A歌", "歌手A", 100);
        load(&mut st, "A", 1_000);
        apply_line(&mut st, "Leave buffering!", 1_200);
        state(&mut st, 1, 1_200);
        assert_eq!(st.current_track_duration(), Some(Duration::from_secs(200)));
        assert_eq!(st.position_at(3_000), ms(1_800));

        // 换 B：旧的起播状态 / 时长元信息不能带过去；B 在 Leave 前保持 0。
        load(&mut st, "B", 5_000);
        state(&mut st, 1, 5_100);
        assert_eq!(st.song_id.as_deref(), Some("B"));
        assert_eq!(st.current_track_duration(), None, "A 的时长不能贴给 B");
        assert_eq!(st.track_meta_id, None);
        assert_eq!(st.position_at(6_000), Duration::ZERO);
        metadata(&mut st, "B", 180_000, "B歌", "歌手B", 6_500);
        assert_eq!(st.current_track_duration(), Some(Duration::from_secs(180)));
        apply_line(&mut st, "Leave buffering!", 6_800);
        assert_eq!(st.position_at(7_800), Duration::from_secs(1));

        // 退出：全部状态清空；之后旧日志即使残留重复行也不能立刻冒充当前曲目。
        apply_line(&mut st, r#"【app】,{"actionId":"exitApp"}"#, 8_000);
        assert_eq!(st.play, ElogPlayState::Unknown);
        assert!(!st.is_usable());
        assert_eq!(st.song_id, None);
        assert_eq!(st.song_id_uptime_ms, None);
        assert_eq!(st.base, Duration::ZERO);
        assert!(!st.waiting_audio_start);
        assert_eq!(st.buffering_since_uptime_ms, None);
        assert_eq!(st.pending_audio_start_uptime_ms, None);
        assert!(!st.audio_start_fallback);
        assert_eq!(st.audio_loaded_uptime_ms, None);
        assert_eq!(st.audio_started_uptime_ms, None);
        assert_eq!(st.last_leave_buffering_uptime_ms, None);
        assert_eq!(st.track_meta_id, None);
        assert_eq!(st.track_duration_ms, 0);
        assert_eq!(st.track_title, "");
        assert_eq!(st.track_artists, "");
        assert_eq!(st.current_track_duration(), None);
    }

    #[test]
    fn duplicate_events_are_idempotent_and_seek_clears_buffer_freeze() {
        let mut st = ElogState::default();
        load(&mut st, "42", 1_000);
        apply_line(&mut st, "Leave buffering!", 1_234);
        state(&mut st, 1, 1_300);
        assert_eq!(st.position_at(2_234), ms(1_000));
        let before = st.clone();
        // 同一条 load / Leave / state 行再次出现（大小写/重复日志）不得重置基准。
        load(&mut st, "42", 1_000);
        apply_line(&mut st, "Leave buffering!", 1_234);
        state(&mut st, 1, 1_300);
        assert_eq!(st.base, before.base);
        assert_eq!(st.base_uptime_ms, before.base_uptime_ms);
        assert_eq!(st.audio_started_uptime_ms, before.audio_started_uptime_ms);
        assert_eq!(st.position_at(2_234), ms(1_000));

        // 曲中缓冲时 seek：清掉冻结并立刻对齐到目标。
        apply_line(&mut st, "Enter buffering!", 5_000);
        assert_eq!(st.position_at(6_000), ms(3_766));
        apply_line(&mut st, r#"【playing】,"setPlayingPosition",10"#, 6_000);
        assert_eq!(st.buffering_since_uptime_ms, None);
        assert_eq!(st.position_at(6_000), Duration::from_secs(10));
        assert_eq!(st.position_at(7_000), Duration::from_secs(11));
    }

    #[test]
    fn track_duration_is_keyed_to_matching_song_id_and_missing_metadata_is_ignored() {
        let mut st = ElogState::default();
        metadata(&mut st, "42", 267_946, "江南", "林俊杰", 500);
        assert_eq!(
            st.current_track_duration(),
            None,
            "还没有 songId 时不能提前用未知曲目的时长"
        );
        load(&mut st, "42", 1_000);
        assert_eq!(st.current_track_duration(), Some(ms(267_946)));
        assert_eq!(st.track_title, "江南");
        assert_eq!(st.track_artists, "林俊杰");
        // 到了下一首但 load 还没跟上：元信息 id 与当前 songId 不同 ⇒ 不返回时长。
        metadata(&mut st, "43", 180_000, "下一首", "某歌手", 5_000);
        assert_eq!(st.current_track_duration(), None);
    }

    #[test]
    fn unrelated_lines_do_not_change_state() {
        let mut st = ElogState {
            play: ElogPlayState::Playing,
            song_id: Some("7".into()),
            song_id_uptime_ms: Some(400),
            base: Duration::from_secs(12),
            base_uptime_ms: 500,
            audio_started_uptime_ms: Some(500),
            ..Default::default()
        };
        let snapshot = st.clone();
        for line in [
            "【playing】,\"checkPlayPrivilege\",{\"id\":1}",
            "【playing】,\"playOneTrackInPlayingList\",{\"id\":2}",
            "PlayerBufferingEnd 7_x",
            "[Storage] save id: XYZ",
            "",
        ] {
            apply_line(&mut st, line, 9_999);
        }
        assert_eq!(st.play, snapshot.play, "无关行不得改状态");
        assert_eq!(st.song_id, snapshot.song_id);
        assert_eq!(st.song_id_uptime_ms, snapshot.song_id_uptime_ms);
        assert_eq!(st.base, snapshot.base, "无关行不得改基准");
        assert_eq!(st.base_uptime_ms, snapshot.base_uptime_ms);
    }

    #[test]
    fn position_never_goes_backwards_while_playing() {
        // 单调性：真正出声后，同一份状态连续采样位置只能增。
        let mut st = ElogState::default();
        load(&mut st, "1", 1_000);
        apply_line(&mut st, "Leave buffering!", 1_000);
        state(&mut st, 1, 1_000);
        let mut prev = Duration::ZERO;
        for now in (1_000..20_000).step_by(250) {
            let p = st.position_at(now);
            assert!(p >= prev, "位置倒退：{prev:?} -> {p:?} @ {now}");
            prev = p;
        }
        assert!(prev > Duration::ZERO);
    }
}
