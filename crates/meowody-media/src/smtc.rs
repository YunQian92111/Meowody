// SPDX-License-Identifier: GPL-3.0-only
//! SMTC 线程：WinRT 会话读取与播放控制（§8.2 / FR-1 / FR-2）。
//!
//! # 线程模型
//!
//! ```text
//! main 线程                         smtc 线程（MTA）
//!   │                                  │ 每 50 ms 自主 build_snapshot()
//!   ├─ snapshot() ◄─ Arc<Mutex<Latest>>│ 并发布到共享槽位（非阻塞）
//!   │                                  │
//!   ├─ Gate::sender ──Command──────►  Gate::receiver（播放/暂停/切歌/seek/Shutdown）
//!   │                                  │ 串行执行每个命令并回执
//!   ◄──── Reply::send ─────────────────┘
//!   └─ Waiter::wait()（仅控制命令，最多 500 ms）
//! ```
//!
//! **主线程永远不调 WinRT，也不等待 WinRT 往返**：快照由 smtc 线程按自己的节拍刷新，
//! 主线程只读最近一次发布的结果。所有 COM 对象只在 smtc 线程上创建与使用
//! （`GlobalSystemMediaTransportControlsSessionManager` 不是 `Send`）。
//!
//! 2026-12-31 真机定位：此前主线程每 50 ms 发 `Refresh` 并等回执，单次跨进程 SMTC
//! 读取（媒体属性 + 缩略图）阻塞约 29 ms，直接把 165 Hz 的帧节拍拖成 ~39 fps。
//! 把刷新搬到后台线程后，主线程 `poll_media` 只剩内存拷贝。
//!
//! # COM 初始化
//!
//! `CoInitializeEx(None, COINIT_MULTITHREADED)`。MTA 是必须的：STA 需要我们跑消息泵，
//! 而这条线程的职责是「被命令驱动」，没有消息循环。
//!
//! # 快照构造
//!
//! [`build_snapshot`] 把 WinRT 对象读完、立刻转换成纯数据 [`MediaSnapshot`]。
//! COM 对象在函数返回时全部释放，快照里一个 COM 指针都没有（`arc-swap` 要求 `Send + Sync`）。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::RecvTimeoutError;
use windows::Foundation::TimeSpan;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamReference};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::HSTRING;

use crate::artwork;
use crate::cache::{ArtworkCache, ArtworkKey, ThumbVerdict, thumb_verdict};
use crate::gate::{Command, Gate, reply_pair};
use crate::snapshot::{Artwork, Capabilities, MediaSnapshot, PlaybackState, Timeline};

/// 封面目标边长（Px）。144 dpi 下短边是 72、192 dpi 是 96；取 96 让高 DPI 也清晰。
///
/// 96 Px 的 RGBA = 36 KB/张，8 张 = 288 KB，远低于 AC-NF1.3 的 90 MB。
pub const ARTWORK_SIZE: u32 = 96;

/// 封面字节上限（防异常数据）。
pub const MAX_THUMBNAIL_BYTES: u64 = 8 * 1024 * 1024;

/// SMTC 线程的启动错误。
#[derive(Debug)]
pub enum WorkerError {
    /// 线程创建失败。
    Spawn(String),
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(m) => write!(f, "启动 smtc 线程失败：{m}"),
        }
    }
}

impl std::error::Error for WorkerError {}

/// SMTC 工作线程的句柄。
pub struct SessionWorker {
    /// 命令发送端（main 线程持有）。
    sender: crossbeam_channel::Sender<Command>,
    /// 后台线程最近一次发布的快照：主线程只读这份缓存，**不等待 WinRT**。
    latest: Arc<Mutex<Option<MediaSnapshot>>>,
    /// 线程句柄（`Drop` 时 detach，由 OS 在进程退出时回收）。
    handle: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for SessionWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionWorker").finish_non_exhaustive()
    }
}

impl SessionWorker {
    /// 启动 smtc 线程。
    ///
    /// 注意：线程内部的 COM 初始化是**同步**的，但 `RequestAsync().join()` 可能要几百毫秒。
    /// 因此 `spawn` 不等待初始化完成——第一次命令会排队，等初始化完再执行。
    pub fn spawn() -> Result<Self, WorkerError> {
        let gate = Gate::new();
        let sender = gate.sender.clone();
        let latest = Arc::new(Mutex::new(None));
        let thread_latest = Arc::clone(&latest);
        let handle = std::thread::Builder::new()
            .name("smtc".into())
            .spawn(move || run_worker(gate, thread_latest))
            .map_err(|e| WorkerError::Spawn(e.to_string()))?;
        Ok(Self {
            sender,
            latest,
            handle: Some(handle),
        })
    }

    /// 非阻塞读取后台线程最近一次发布的快照。
    ///
    /// 快照由 `smtc` 线程按 [`SNAPSHOT_REFRESH_INTERVAL`] 自行刷新并发布到共享槽位；
    /// 主线程（20 Hz 的 `poll_media`）只做一次内存拷贝，绝不再把自己的帧节拍
    /// 押在一次跨进程 WinRT 往返上（实测同步 `Refresh` 每次阻塞 ~29 ms，直接把
    /// 165 Hz 主循环拖成 ~39 fps）。
    ///
    /// 初次刷新尚未完成时返回 `None`（调用方沿用旧快照即可）。
    pub fn snapshot(&self) -> Option<MediaSnapshot> {
        self.latest.lock().ok().and_then(|slot| slot.clone())
    }

    /// 播放。
    pub fn play(&self) -> Option<bool> {
        self.send_bool(Command::Play)
    }

    /// 暂停。
    pub fn pause(&self) -> Option<bool> {
        self.send_bool(Command::Pause)
    }

    /// 播放/暂停切换。
    pub fn toggle(&self) -> Option<bool> {
        self.send_bool(Command::TogglePlayPause)
    }

    /// 上一首。
    pub fn previous(&self) -> Option<bool> {
        self.send_bool(Command::Previous)
    }

    /// 下一首。
    pub fn next(&self) -> Option<bool> {
        self.send_bool(Command::Next)
    }

    /// seek 到 `position`。
    pub fn seek(&self, position: Duration) -> Option<bool> {
        let (reply, waiter) = reply_pair();
        self.sender.try_send(Command::Seek { position, reply }).ok()?;
        waiter.wait()
    }

    fn send_bool(&self, build: impl FnOnce(crate::gate::Reply<bool>) -> Command) -> Option<bool> {
        let (reply, waiter) = reply_pair();
        self.sender.try_send(build(reply)).ok()?;
        waiter.wait()
    }
}

impl Drop for SessionWorker {
    fn drop(&mut self) {
        let _ = self.sender.try_send(Command::Shutdown);
        // 不 join：Drop 里 join 可能卡住（COM 调用卡死时）。
        // 线程会在收到 Shutdown 后自行退出；进程退出时 OS 会回收。
        // 这里把 handle 丢弃即可（detach 语义）。
        let _ = self.handle.take();
    }
}

/// 快照刷新节拍：与主循环的媒体轮询（20 Hz）保持一致。
///
/// 刷新完全在 `smtc` 线程上做；主线程只读最近一次发布的结果。
const SNAPSHOT_REFRESH_INTERVAL: Duration = Duration::from_millis(50);

/// `smtc` 线程：处理控制命令，并按固定节拍自主刷新快照发布到共享槽位。
fn run_worker(gate: Gate, latest: Arc<Mutex<Option<MediaSnapshot>>>) {
    // SAFETY: 这是专用的 smtc 线程，COM 初始化与反初始化成对出现。
    let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if init.is_err() {
        tracing::error!("smtc 线程 COM 初始化失败：{init:?}");
        return;
    }

    let mut state = WorkerState::new();
    let mut next_refresh = Instant::now();
    loop {
        // 睡到「下一条控制命令」或「下一次刷新到点」，两者谁先到处理谁。
        let wait = next_refresh.saturating_duration_since(Instant::now());
        let mut refresh_now = wait.is_zero();
        if !wait.is_zero() {
            match gate.receiver.recv_timeout(wait) {
                Ok(Command::Shutdown) => break,
                Ok(Command::Refresh(reply)) => {
                    let snap = build_snapshot(&mut state);
                    publish_snapshot(&latest, &snap);
                    reply.send(snap);
                    let after = Instant::now();
                    let grid = next_refresh + SNAPSHOT_REFRESH_INTERVAL;
                    next_refresh = if grid > after {
                        grid
                    } else {
                        after + SNAPSHOT_REFRESH_INTERVAL
                    };
                    continue;
                }
                Ok(cmd) => {
                    match cmd {
                        Command::Play(reply) => reply.send(with_session(&mut state, |s| s.TryPlayAsync())),
                        Command::Pause(reply) => reply.send(with_session(&mut state, |s| s.TryPauseAsync())),
                        Command::TogglePlayPause(reply) => {
                            reply.send(with_session(&mut state, |s| s.TryTogglePlayPauseAsync()))
                        }
                        Command::Previous(reply) => reply.send(with_session(&mut state, |s| s.TrySkipPreviousAsync())),
                        Command::Next(reply) => reply.send(with_session(&mut state, |s| s.TrySkipNextAsync())),
                        Command::Seek { position, reply } => {
                            let ticks = duration_to_ticks(position);
                            reply.send(with_session(&mut state, |s| s.TryChangePlaybackPositionAsync(ticks)));
                        }
                        Command::Shutdown | Command::Refresh(_) => unreachable!(),
                    }
                    // 控制命令之后立刻刷新一次，让播放状态 / 时间线尽快反映到界面。
                    refresh_now = true;
                }
                Err(RecvTimeoutError::Timeout) => refresh_now = true,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        if refresh_now {
            let snap = build_snapshot(&mut state);
            publish_snapshot(&latest, &snap);
            let after = Instant::now();
            let grid = next_refresh + SNAPSHOT_REFRESH_INTERVAL;
            next_refresh = if grid > after {
                grid
            } else {
                after + SNAPSHOT_REFRESH_INTERVAL
            };
        }
    }

    // SAFETY: 与上面的 CoInitializeEx 成对。
    unsafe {
        CoUninitialize();
    }
}

/// 把最新快照发布到共享槽位（只覆盖，不排队；主线程总是拿最新一份）。
fn publish_snapshot(latest: &Mutex<Option<MediaSnapshot>>, snap: &MediaSnapshot) {
    if let Ok(mut slot) = latest.lock() {
        *slot = Some(snap.clone());
    }
}

/// 在有活动会话时执行一个异步操作并等待结果。
///
/// 无会话时返回 false（AC-2.4：不派发命令、不崩溃、不弹窗）。
fn with_session(
    state: &mut WorkerState,
    op: impl FnOnce(
        &GlobalSystemMediaTransportControlsSession,
    ) -> windows::core::Result<windows_future::IAsyncOperation<bool>>,
) -> bool {
    let Some(session) = state.session.as_ref() else {
        return false;
    };
    match op(session) {
        Ok(operation) => join_bounded(&operation, "播放控制").unwrap_or(false),
        Err(e) => {
            tracing::warn!("SMTC 操作调用失败：{e}");
            false
        }
    }
}

/// WinRT 异步操作等待上限（P2-25：源应用挂起时 `join()` 可能永久阻塞 smtc 线程）。
const ASYNC_TIMEOUT: Duration = Duration::from_secs(2);

/// `IAsyncOperation` / `IAsyncOperationWithProgress` 共有的状态查询与取结果入口。
/// WinRT 异步对象（`!Send`）不能跨线程传进 channel，因此用同线程轮询 `Status()`
/// 的方式做有界等待，避免 `join()` / `GetResults()` 在源应用挂起时永久阻塞。
trait AsyncPoll<T> {
    fn poll_status(&self) -> windows::core::Result<windows_future::AsyncStatus>;
    fn poll_results(&self) -> windows::core::Result<T>;
}

impl<T: windows::core::RuntimeType> AsyncPoll<T> for windows_future::IAsyncOperation<T> {
    fn poll_status(&self) -> windows::core::Result<windows_future::AsyncStatus> {
        self.Status()
    }
    fn poll_results(&self) -> windows::core::Result<T> {
        self.GetResults()
    }
}

impl<T: windows::core::RuntimeType, P: windows::core::RuntimeType> AsyncPoll<T>
    for windows_future::IAsyncOperationWithProgress<T, P>
{
    fn poll_status(&self) -> windows::core::Result<windows_future::AsyncStatus> {
        self.Status()
    }
    fn poll_results(&self) -> windows::core::Result<T> {
        self.GetResults()
    }
}

/// WinRT 异步操作的轮询间隔：前 100 ms 用 1 ms 细粒度（正常操作通常 1–2 ms 内完成，
/// 10 ms 粒度会把一次快照的 3 个异步等待白白拖长 ~30 ms），之后退到 10 ms 低频轮询，
/// 仍保留 [`ASYNC_TIMEOUT`] 的挂起保护。
const ASYNC_POLL_STEP: Duration = Duration::from_millis(1);
/// 等待超过 [`ASYNC_POLL_FAST_WINDOW`] 后放慢到的轮询间隔。
const ASYNC_POLL_STEP_SLOW: Duration = Duration::from_millis(10);
/// 快速轮询窗口。
const ASYNC_POLL_FAST_WINDOW: Duration = Duration::from_millis(100);

/// 根据耗时上限决定本轮轮询是否该放弃（纯函数便于单测）。
fn async_poll_timed_out(elapsed: Duration, timeout: Duration) -> bool {
    elapsed >= timeout
}

/// 有界等待一个 WinRT 异步操作；超时返回 `None` 并记 warn，不卡死 smtc 线程。
fn join_bounded<T>(op: &impl AsyncPoll<T>, what: &str) -> Option<T> {
    let start = Instant::now();
    use windows_future::AsyncStatus;
    loop {
        if let Ok(status) = op.poll_status() {
            match status {
                AsyncStatus::Completed => {
                    return match op.poll_results() {
                        Ok(v) => Some(v),
                        Err(e) => {
                            tracing::warn!("SMTC {what} 失败：{e}");
                            None
                        }
                    };
                }
                AsyncStatus::Error | AsyncStatus::Canceled => {
                    tracing::warn!("SMTC {what} 状态异常：{status:?}");
                    return None;
                }
                AsyncStatus::Started => {}
                _ => {}
            }
        }
        if async_poll_timed_out(start.elapsed(), ASYNC_TIMEOUT) {
            tracing::warn!("SMTC {what} 超时（>{ASYNC_TIMEOUT:?}），放弃本轮等待");
            return None;
        }
        let elapsed = start.elapsed();
        std::thread::sleep(if elapsed < ASYNC_POLL_FAST_WINDOW {
            ASYNC_POLL_STEP
        } else {
            ASYNC_POLL_STEP_SLOW
        });
    }
}

/// smtc 线程的可变状态。
struct WorkerState {
    manager: Option<GlobalSystemMediaTransportControlsSessionManager>,
    /// M-05：上一次尝试请求管理器的时刻（成功后不再需要；失败时限频重试用）。
    last_manager_try: Option<Instant>,
    session: Option<GlobalSystemMediaTransportControlsSession>,
    /// 按缩略图**字节内容指纹**寻址的位图 LRU（不是按曲目 key 缓存）。
    cache: ArtworkCache,
    generation: u64,
    /// 上一次采纳封面时的元数据 key（用于判断「key 是不是新的」）。
    last_key: Option<ArtworkKey>,
    /// 当前采纳 / 显示中的封面的**原始字节**指纹（`0` = 还没采纳过）。
    ///
    /// 它代表「此刻这张图」。每轮快照都会重读缩略图字节并与它比较：
    /// 相同 ⇒ 图没变；不同 ⇒ 播放器换了图（换歌，或同一首的封面细化）。
    last_thumb_fp: u64,
    /// 上一次采纳的封面**解码后像素**指纹（`0` = 还没采纳过，仅诊断用）。
    last_pix_fp: u64,
    /// 上一次采纳封面时的专辑名（用于判断「同专辑共用封面」）。
    last_album: Option<String>,
    /// 上一次成功读到的播放状态（`GetPlaybackInfo` 瞬时失败时沿用，避免误报暂停）。
    last_state: PlaybackState,
    /// 第一次看到「字节与上次相同」的时刻（用于给残影判定一个时间窗口）。
    ///
    /// 一旦连续相同超过 [`crate::cache::STALE_GRACE`]，就不再当作切歌瞬间的残影，
    /// 而是允许**显示**（但不把它记为当前封面的归属 —— 见 [`ThumbVerdict::ShowOnly`]）。
    same_fp_since: Option<Instant>,
}

impl WorkerState {
    fn new() -> Self {
        let (manager, last_manager_try) = request_manager();
        Self {
            manager,
            last_manager_try,
            session: None,
            cache: ArtworkCache::default(),
            generation: 0,
            last_key: None,
            last_thumb_fp: 0,
            last_pix_fp: 0,
            last_album: None,
            last_state: PlaybackState::Closed,
            same_fp_since: None,
        }
    }

    /// 当前采纳封面的位图（按 [`Self::last_thumb_fp`] 从内容缓存取）。
    fn current_artwork(&mut self) -> Option<Artwork> {
        let fp = self.last_thumb_fp;
        if fp == 0 {
            return None;
        }
        self.cache.get(fp)
    }

    /// 取这份缩略图字节对应的位图：内容指纹命中缓存就直接复用，没有再解码并**按指纹**入缓存。
    ///
    /// 缓存按内容寻址 ⇒ 同一份字节无论属于哪首歌都复用同一张位图；字节一变就是另一条
    /// 条目（内容不同绝不会拿到旧图）。这是对旧「按曲目 key 缓存」的根本修正。
    fn decode_or_cached(&mut self, bytes: &[u8], fp: u64) -> Option<Artwork> {
        if let Some(hit) = self.cache.get(fp) {
            return Some(hit);
        }
        let decoded = artwork::decode(bytes, ARTWORK_SIZE).ok()?;
        self.cache.insert(fp, decoded.clone());
        Some(decoded)
    }

    /// 用**本轮刚读到**的缩略图字节决定这一帧显示哪张封面（每轮快照都会调用）。
    ///
    /// # 做法（2026-12-24 参考 AF Media Bar：`ArtworkLoader.GetThumbnail` + `MediaSnapshotBuilder`）
    ///
    /// AF 每次构建快照都重新读 SMTC 的缩略图字节，只按 `SHA256(bytes)` 缓存解码结果 ——
    /// 它**不会把一张图按曲目 key 钉死在缓存里**。播放器把图换掉（默认图 → 真封面）时，
    /// 下一轮读到的字节就变了、自然换图，没有「命中即终点」这条路。
    ///
    /// 这里照做：
    /// - `bytes = None`：本轮没读到缩略图。同曲目偶发读失败沿用上一张；换了歌（key 新）宁可空着。
    /// - 字节指纹与当前封面相同（`fp_unchanged`）：同一张图 —— 同曲目轮询 / 元数据精修 /
    ///   同专辑共用封面直接沿用；换歌瞬间仍走 [`thumb_verdict`] 的 Stale/ShowOnly 残影判定。
    /// - 字节指纹变了：新图（换歌的新封面，或同一首的封面细化，如默认蓝底小云朵 → 真封面）。
    ///   解码（内容缓存命中则复用）后立即采纳并更新簿记。
    fn resolve_artwork(&mut self, key: &ArtworkKey, album: &str, title: &str, bytes: Option<&[u8]>) -> Option<Artwork> {
        let key_is_new = crate::cache::artwork_key_is_new(self.last_key.as_ref(), key);
        let Some(bytes) = bytes else {
            // 本轮没读到缩略图（属性缺失 / 读取失败）。
            // 同一首曲目的偶发读失败不能把封面闪成占位符：沿用上一张；
            // 换了歌（key 新）则宁可空着也不显示上一首的图。
            return if key_is_new { None } else { self.current_artwork() };
        };

        let fp = crate::cache::bytes_fingerprint(bytes);
        let fp_unchanged = fp != 0 && fp == self.last_thumb_fp;
        // 只在「首次看到这种状态」时打日志：每轮都写会刷爆 debug 日志（20 Hz）。
        let first_sighting = !fp_unchanged || self.same_fp_since.is_none();
        let unchanged_for = if fp_unchanged {
            self.same_fp_since.get_or_insert_with(Instant::now).elapsed()
        } else {
            self.same_fp_since = None;
            Duration::ZERO
        };
        // 同专辑共用封面是正常情况（字节相同、专辑相同时直接采纳）。
        let same_album = !album.trim().is_empty()
            && self
                .last_album
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(album.trim()));
        let verdict = thumb_verdict(key_is_new, fp_unchanged, same_album, unchanged_for);

        match verdict {
            // 残影：不显示，也不更新簿记（上层画占位符，下个心跳再来一次通常就换上新图了）。
            ThumbVerdict::Stale => {
                if first_sighting {
                    tracing::debug!(
                        title = %title,
                        fp = fp,
                        "缩略图与上一首相同，判定为残影，本轮不采用"
                    );
                }
                None
            }
            // 超时仍是同一份字节：先显示，并把 last_* 更新为这轮元数据/字节，
            // 避免后续同专辑歌曲反复走 ShowOnly；内容寻址缓存仍只按字节指纹复用。
            ThumbVerdict::ShowOnly => {
                if first_sighting {
                    tracing::debug!(
                        title = %title,
                        fp = fp,
                        waited_ms = unchanged_for.as_millis() as u64,
                        "缩略图等待超时仍未变，先显示但不采纳为当前封面"
                    );
                }
                let decoded = self.decode_or_cached(bytes, fp)?;
                let pix_fp = crate::cache::bytes_fingerprint(&decoded.rgba);
                self.last_thumb_fp = fp;
                self.last_pix_fp = pix_fp;
                self.last_key = Some(key.clone());
                self.last_album = Some(album.to_string());
                self.same_fp_since = None;
                Some(decoded)
            }
            // 同一份字节：同曲目轮询 / 元数据精修 / 同专辑共用封面。沿用当前位图，只更新簿记。
            ThumbVerdict::Accept if fp_unchanged => {
                self.last_key = Some(key.clone());
                self.last_album = Some(album.to_string());
                self.same_fp_since = None;
                self.current_artwork()
            }
            // 字节变了：换歌的新封面，或同一首的封面细化 —— 立刻换图。
            ThumbVerdict::Accept => {
                let decoded = self.decode_or_cached(bytes, fp)?;
                let pix_fp = crate::cache::bytes_fingerprint(&decoded.rgba);
                if !key_is_new {
                    tracing::debug!(
                        title = %title,
                        len = bytes.len(),
                        fp = fp,
                        last_fp = self.last_thumb_fp,
                        "同 key 封面细化：缩略图字节变了，换成新图并按内容指纹更新缓存"
                    );
                } else {
                    tracing::debug!(
                        title = %title,
                        album = %album,
                        len = bytes.len(),
                        fp = fp,
                        pix_fp = pix_fp,
                        last_fp = self.last_thumb_fp,
                        last_pix_fp = self.last_pix_fp,
                        same_album = same_album,
                        "缩略图探查：新字节，采纳为当前封面"
                    );
                }
                self.last_thumb_fp = fp;
                self.last_pix_fp = pix_fp;
                self.last_key = Some(key.clone());
                self.last_album = Some(album.to_string());
                self.same_fp_since = None;
                Some(decoded)
            }
        }
    }

    /// 重试拿一次管理器（M-05）。
    fn retry_manager(&mut self) {
        let (manager, last_try) = request_manager();
        self.manager = manager;
        self.last_manager_try = last_try;
    }
}

/// M-05：管理器重试的最小间隔。
///
/// `RequestAsync()` 在登录早期可能失败（SMTC 服务尚未就绪）；只请求一次的话，
/// 失败后 `manager` 永远为 `None`，媒体条直到重启都为空。失败时限频 5 s 重试。
const MANAGER_RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// 现在是否该重试一次管理器请求（纯函数便于单测）。
fn manager_retry_due(last: Option<Instant>, now: Instant) -> bool {
    match last {
        None => true,
        Some(t) => now.saturating_duration_since(t) >= MANAGER_RETRY_INTERVAL,
    }
}

/// 请求一次 SMTC 管理器。返回（结果，本次尝试时刻——成功后为 `None`）。
fn request_manager() -> (
    Option<GlobalSystemMediaTransportControlsSessionManager>,
    Option<Instant>,
) {
    match GlobalSystemMediaTransportControlsSessionManager::RequestAsync() {
        Ok(op) => match join_bounded(&op, "管理器请求") {
            Some(m) => (Some(m), None),
            None => (None, Some(Instant::now())),
        },
        Err(e) => {
            tracing::warn!("SMTC RequestAsync 调用失败：{e}");
            (None, Some(Instant::now()))
        }
    }
}

/// 构造一份快照（读 WinRT）。
fn build_snapshot(state: &mut WorkerState) -> MediaSnapshot {
    // M-05：管理器还没拿到（启动竞争失败）时限频重试，而不是永久空到重启。
    if state.manager.is_none() && manager_retry_due(state.last_manager_try, Instant::now()) {
        state.retry_manager();
    }
    let Some(manager) = state.manager.as_ref() else {
        return MediaSnapshot::empty();
    };
    let session = match manager.GetCurrentSession() {
        Ok(s) => s,
        Err(_) => {
            state.session = None;
            return MediaSnapshot::empty();
        }
    };
    state.session = Some(session.clone());

    let generation = state.generation;
    state.generation = state.generation.wrapping_add(1);
    let mut snap = MediaSnapshot {
        has_session: true,
        generation,
        ..Default::default()
    };

    // 播放状态 + 能力
    let mut got_status = None;
    if let Ok(info) = session.GetPlaybackInfo() {
        if let Ok(status) = info.PlaybackStatus() {
            got_status = Some(map_status(status));
        }
        if let Ok(controls) = info.Controls() {
            snap.caps = Capabilities {
                can_play: controls.IsPlayEnabled().unwrap_or(false),
                can_pause: controls.IsPauseEnabled().unwrap_or(false),
                can_previous: controls.IsPreviousEnabled().unwrap_or(false),
                can_next: controls.IsNextEnabled().unwrap_or(false),
                can_seek: controls.IsPlaybackPositionEnabled().unwrap_or(false),
            };
        }
    }
    state.last_state = fallback_state(state.last_state, got_status);
    snap.state = state.last_state;

    // 时间线
    if let Ok(tl) = session.GetTimelineProperties() {
        let updated = tl.LastUpdatedTime().ok();
        // 「上报时刻离现在多久」：用系统当前时间减去播放器给的时间戳。
        // 网易云这类 LastUpdatedTime 为 0 的播放器会算出一个荒谬的巨大值，
        // 但那种情况下 `updated_year` 已经把它判成无效，这个值不会被用到。
        let age = updated.and_then(|dt| {
            let reported_ticks = dt.UniversalTime;
            if reported_ticks <= 0 {
                return None;
            }
            let now_ticks = current_filetime_ticks()?;
            let delta = now_ticks.checked_sub(reported_ticks)?;
            (delta >= 0).then(|| Duration::from_nanos((delta as u64).saturating_mul(100)))
        });
        snap.timeline = Timeline {
            position: spans_to_duration(tl.Position().unwrap_or_default()),
            duration: spans_to_duration(tl.EndTime().unwrap_or_default()),
            min_seek: spans_to_duration(tl.MinSeekTime().unwrap_or_default()),
            max_seek: spans_to_duration(tl.MaxSeekTime().unwrap_or_default()),
            captured_at: Some(Instant::now()),
            update_age: age,
            updated_year: updated.map(datetime_year),
        };
    }

    // 元数据 + 封面
    if let Ok(op) = session.TryGetMediaPropertiesAsync()
        && let Some(props) = join_bounded(&op, "媒体属性读取")
    {
        snap.title = hstring_to_string(props.Title());
        snap.artist = hstring_to_string(props.Artist());
        snap.album = hstring_to_string(props.AlbumTitle());
        let key = ArtworkKey::new(&snap.title, &snap.artist, &snap.album);
        if !key.is_empty() {
            // 每轮都无条件读缩略图字节（2026-12-24 参考 AF Media Bar）。
            // 不再有「先按曲目 key 查缓存、命中就跳过读取」：那条路会让切歌瞬间
            // 收到的默认封面（蓝底小云朵）写进缓存后被永久钉死。
            let bytes = match props.Thumbnail() {
                Ok(thumb) => read_thumbnail(&thumb),
                Err(_) => None,
            };
            snap.artwork = state.resolve_artwork(&key, &snap.album, &snap.title, bytes.as_deref());
        }
    }

    snap.source_app_id = hstring_to_string(session.SourceAppUserModelId());
    snap
}

/// 映射 SMTC 的播放状态。
fn map_status(status: GlobalSystemMediaTransportControlsSessionPlaybackStatus) -> PlaybackState {
    match status {
        GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing => PlaybackState::Playing,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused
        | GlobalSystemMediaTransportControlsSessionPlaybackStatus::Stopped => PlaybackState::Paused,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus::Changing => PlaybackState::Playing,
        _ => PlaybackState::Closed,
    }
}

/// `GetPlaybackInfo` 瞬时失败时沿用上次状态，别让 `has_session=true` 配默认 Closed
/// 被上层当成一帧异常状态。
fn fallback_state(last: PlaybackState, got: Option<PlaybackState>) -> PlaybackState {
    got.unwrap_or(last)
}

/// `TimeSpan`（100ns 单位）转 `Duration`（负值夹到 0）。
pub fn spans_to_duration(ts: TimeSpan) -> Duration {
    let ticks = ts.Duration;
    if ticks <= 0 {
        return Duration::ZERO;
    }
    Duration::from_nanos((ticks as u64).saturating_mul(100))
}

/// 从 WinRT `DateTime` 里取年份（`None` = 时间线未初始化）。
///
/// `DateTime::UniversalTime` 是「自 1601-01-01 起的 100 ns 数」，未初始化时是 0。
/// 这里直接用整数日期算法还原年份，不引 `chrono`（只为取一个年，不值得多一个依赖）。
fn datetime_year(dt: windows::Foundation::DateTime) -> u16 {
    year_from_filetime_ticks(dt.UniversalTime).unwrap_or(0)
}

/// 当前时刻的 FILETIME 风格 ticks（自 1601-01-01 起的 100 ns）。
///
/// 用 `GetSystemTimePreciseAsFileTime`（Win8+），失败回退 `GetSystemTimeAsFileTime`。
/// 只用于算「播放器上报的时间戳离现在多久」，不参与进度累计，因此不怕系统时间被改。
fn current_filetime_ticks() -> Option<i64> {
    use windows::Win32::System::SystemInformation::{GetSystemTimeAsFileTime, GetSystemTimePreciseAsFileTime};
    // SAFETY: 这两个函数只写返回值，无副作用、无指针参数。
    unsafe {
        let mut ft = GetSystemTimePreciseAsFileTime();
        if ft.dwLowDateTime == 0 && ft.dwHighDateTime == 0 {
            ft = GetSystemTimeAsFileTime();
        }
        if ft.dwLowDateTime == 0 && ft.dwHighDateTime == 0 {
            return None;
        }
        Some(((ft.dwHighDateTime as i64) << 32) | (ft.dwLowDateTime as i64))
    }
}

/// 1601-01-01 到 1970-01-01 之间的天数。
const EPOCH_1601_TO_1970_DAYS: i64 = 134_774;

/// FILETIME 风格的 100 ns tick → 年份；非法/为 0 时返回 `None`。
///
/// 用 Howard Hinnant 的 `civil_from_days`（公有领域算法），纯整数运算、无查表。
pub fn year_from_filetime_ticks(ticks: i64) -> Option<u16> {
    if ticks <= 0 {
        return None;
    }
    const TICKS_PER_DAY: i64 = 864_000_000_000;
    let days_1601 = ticks / TICKS_PER_DAY;
    let days_unix = days_1601 - EPOCH_1601_TO_1970_DAYS;
    let year = civil_year_from_days(days_unix)?;
    u16::try_from(year).ok()
}

/// 自 1970-01-01 起的天数 → 公历年（Hinnant 算法）。
fn civil_year_from_days(days: i64) -> Option<i64> {
    if !(0..=1_000_000).contains(&days) {
        return None;
    }
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    Some(if month <= 2 { y + 1 } else { y })
}

/// `Duration` 转 `TimeSpan` 的 ticks（100ns）。
pub fn duration_to_ticks(d: Duration) -> i64 {
    (d.as_nanos() / 100).min(i64::MAX as u128) as i64
}

fn hstring_to_string(r: windows::core::Result<HSTRING>) -> String {
    r.map(|s| s.to_string()).unwrap_or_default()
}

/// 读缩略图字节流。
fn read_thumbnail(thumb: &IRandomAccessStreamReference) -> Option<Vec<u8>> {
    let stream = join_bounded(&thumb.OpenReadAsync().ok()?, "缩略图打开")?;
    let size = stream.Size().ok()?;
    if size == 0 || size > MAX_THUMBNAIL_BYTES {
        return None;
    }
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    join_bounded(&reader.LoadAsync(size as u32).ok()?, "缩略图读取")?;
    let mut buf = vec![0u8; size as usize];
    reader.ReadBytes(&mut buf).ok()?;
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_to_duration_handles_negative_and_zero() {
        assert_eq!(spans_to_duration(TimeSpan { Duration: 0 }), Duration::ZERO);
        assert_eq!(spans_to_duration(TimeSpan { Duration: -100 }), Duration::ZERO);
        assert_eq!(
            spans_to_duration(TimeSpan { Duration: 10_000_000 }),
            Duration::from_secs(1)
        );
    }

    /// M-05 回归：管理器请求失败后必须限频重试（5 s），而不是永久空到重启。
    #[test]
    fn manager_retry_is_rate_limited() {
        let now = Instant::now();
        // 从未尝试过 → 立即重试。
        assert!(manager_retry_due(None, now));
        // 刚试过 → 还不到 5 s，不重试。
        assert!(!manager_retry_due(Some(now), now));
        assert!(!manager_retry_due(Some(now - Duration::from_millis(4_999)), now));
        // 到了 5 s → 重试。
        assert!(manager_retry_due(Some(now - Duration::from_millis(5_000)), now));
        assert!(manager_retry_due(Some(now - Duration::from_secs(60)), now));
        assert_eq!(MANAGER_RETRY_INTERVAL, Duration::from_secs(5));
    }

    #[test]
    fn duration_to_ticks_roundtrip() {
        assert_eq!(duration_to_ticks(Duration::from_secs(1)), 10_000_000);
        assert_eq!(duration_to_ticks(Duration::ZERO), 0);
        let d = Duration::from_millis(1500);
        assert_eq!(
            spans_to_duration(TimeSpan {
                Duration: duration_to_ticks(d)
            }),
            d
        );
    }

    #[test]
    fn artwork_size_fits_budget() {
        assert_eq!(ARTWORK_SIZE, 96);
        let bytes = (ARTWORK_SIZE as usize).pow(2) * 4 * crate::cache::MAX_ENTRIES;
        assert!(bytes < 1_000_000, "封面缓存上限过大：{bytes}");
    }

    #[test]
    fn status_mapping_covers_all_variants() {
        use GlobalSystemMediaTransportControlsSessionPlaybackStatus as S;
        assert_eq!(map_status(S::Playing), PlaybackState::Playing);
        assert_eq!(map_status(S::Paused), PlaybackState::Paused);
        assert_eq!(map_status(S::Stopped), PlaybackState::Paused);
        assert_eq!(map_status(S::Closed), PlaybackState::Closed);
    }

    /// 网易云实测：`LastUpdatedTime` 是 WinRT 零值（1601 年）→ 必须判成「未初始化」。
    #[test]
    fn zero_filetime_is_not_a_valid_year() {
        assert_eq!(year_from_filetime_ticks(0), None);
        assert_eq!(year_from_filetime_ticks(-1), None);
    }

    /// 常规 FILETIME 值要还原出正确的年份。
    #[test]
    fn filetime_year_is_correct() {
        // 1601-01-01 起 134774 天 = 1970-01-01
        let ticks_1970 = 134_774i64 * 864_000_000_000;
        assert_eq!(year_from_filetime_ticks(ticks_1970), Some(1970));
        // 2026-12-02 附近的年（构造一个 2026-06-01 的近似值）
        // 2026-01-01 = 1970 + 56 年；这 56 年里有 14 个闰年（1972..2024）
        let days_2026 = 56 * 365 + 14;
        let ticks_2026 = (134_774 + days_2026) as i64 * 864_000_000_000;
        assert_eq!(year_from_filetime_ticks(ticks_2026), Some(2026));
        let ticks_2027 = ticks_2026 + 365 * 864_000_000_000;
        assert_eq!(year_from_filetime_ticks(ticks_2027), Some(2027));
    }

    /// P2-25：WinRT 异步等待必须有界——超时后放弃本轮，不得卡死 smtc 线程。
    #[test]
    fn async_poll_timeout_bound_is_positive_and_reached() {
        assert_eq!(ASYNC_TIMEOUT, Duration::from_secs(2));
        assert!(!async_poll_timed_out(ASYNC_TIMEOUT - ASYNC_POLL_STEP, ASYNC_TIMEOUT));
        assert!(async_poll_timed_out(ASYNC_TIMEOUT, ASYNC_TIMEOUT));
        assert!(async_poll_timed_out(
            ASYNC_TIMEOUT + Duration::from_secs(1),
            ASYNC_TIMEOUT
        ));
    }

    /// `GetPlaybackInfo` 瞬时失败时沿用上次状态，不误报一帧 Closed/Paused。
    #[test]
    fn playback_info_failure_keeps_last_state() {
        assert_eq!(fallback_state(PlaybackState::Playing, None), PlaybackState::Playing);
        assert_eq!(
            fallback_state(PlaybackState::Playing, Some(PlaybackState::Paused)),
            PlaybackState::Paused
        );
        assert_eq!(fallback_state(PlaybackState::Closed, None), PlaybackState::Closed);
    }
}
