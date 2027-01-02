// SPDX-License-Identifier: GPL-3.0-only
//! `--smtc-worker` 子进程：独占 WinRT apartment 与 SMTC 会话句柄。
//!
//! 改编自 af-desktop/AF-Desktop commit `4551aff`（GPL-3.0-only）：
//! - 子进程骨架/父进程看门/事件原子 dirty：`apps/af-runtime/src/smtc_worker.rs`；
//! - MTA apartment 与异步取消守卫：`apps/af-runtime/src/winrt.rs`；
//! - 捕获版本双检/`last_good` 回退：`apps/af-runtime/src/smtc_worker.rs:485-578,755-778`；
//! - 封面流限额、短读校验、CloseOnDrop 与 512px/JPEG 压缩流水线：
//!   `apps/af-runtime/src/smtc_worker.rs:698-874`。
//!
//! Meowody 只保留单会话模型（`GetCurrentSession`）；多会话目录属 S6，未启用。
//! 子进程不初始化文件日志：所有诊断经 `WorkerEvent::Diagnostic` 回传主进程。

use std::io::{self, Read};
use std::marker::PhantomData;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use crossbeam_channel::RecvTimeoutError;
use windows::Foundation::{IClosable, TypedEventHandler};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status, MediaPropertiesChangedEventArgs,
    SessionsChangedEventArgs,
};
use windows::Storage::Streams::DataReader;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::{Interface, RuntimeType};
use windows_future::{AsyncStatus, IAsyncOperation};

use crate::smtc::{normalize_timeline, year_from_filetime_ticks};
use crate::smtc_ipc::{Pipe, check_peer, current_logon_sid, open_client};
use crate::smtc_protocol::{
    Frame, FrameKind, MAX_ARTWORK_BYTES, MAX_BINARY_BYTES, MediaActionWire, PROTOCOL_VERSION, WireCapabilities,
    WirePlaybackState, WireSession, WireTimeline, WorkerEvent, WorkerRequest, WorkerResponse, decode_request,
    encode_event, encode_frame, encode_response, read_frame,
};
use crate::snapshot::PlaybackState;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PIPE_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const MANAGER_TIMEOUT: Duration = Duration::from_millis(750);
const METADATA_TIMEOUT: Duration = Duration::from_millis(500);
const STREAM_TIMEOUT: Duration = Duration::from_millis(400);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(1);
const ASYNC_POLL_FAST_WINDOW: Duration = Duration::from_millis(100);
const ASYNC_POLL_STEP: Duration = Duration::from_millis(1);
const ASYNC_POLL_STEP_SLOW: Duration = Duration::from_millis(10);
const MAX_CAPTURE_RETRIES: usize = 3;
/// 通用多会话目录上限（S6 §6.4：`GetSessions()` 枚举最多 64 个 SMTC 会话）。
const MAX_SESSIONS: u32 = 64;
const MAX_ARTWORK_DIM: u32 = 512;
const MAX_ARTWORK_DECODE_DIM: u32 = 4096;
const MAX_ARTWORK_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
const ARTWORK_ALPHA_BG: [u8; 3] = [0x18, 0x18, 0x18];
const ARTWORK_JPEG_QUALITIES: [u8; 3] = [85, 72, 55];
const MANAGER_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const STALE_MESSAGE: &str = "stale: the session changed";
const REJECTED_PREFIX: &str = "rejected: ";

/// 子进程入口：连接父进程管道、校验对端、启动 WinRT MTA 并服务请求。
pub fn run_worker(pipe_name: &str, parent_pid: u32) -> i32 {
    if pipe_name.is_empty() || parent_pid == 0 {
        return 2;
    }
    let parent_exited = Arc::new(AtomicBool::new(false));
    spawn_parent_watcher(parent_pid, Arc::clone(&parent_exited));

    let Ok(sid) = current_logon_sid() else {
        return 3;
    };
    let pipe = match open_client(pipe_name, CONNECT_TIMEOUT) {
        Ok(pipe) => pipe,
        Err(_) => return if parent_exited.load(Ordering::Acquire) { 0 } else { 4 },
    };
    if parent_exited.load(Ordering::Acquire) {
        return 0;
    }
    match check_peer(&pipe, &sid, true) {
        Ok(pid) if pid == parent_pid => {}
        _ => return 5,
    }

    let Ok(_apartment) = Apartment::start() else {
        let _ = send_diagnostic(&pipe, "worker_apartment_failed", "RoInitialize(MTA) failed");
        return 6;
    };
    let dirty = Arc::new(AtomicBool::new(false));
    let mut state = WorkerState::new(Arc::clone(&dirty));

    let Ok(reader_pipe) = pipe.try_clone() else {
        return 7;
    };
    let (frame_tx, frame_rx) = crossbeam_channel::bounded::<io::Result<Frame>>(16);
    let reader = std::thread::Builder::new()
        .name("smtc-worker-read".into())
        .spawn(move || {
            let mut reader = PipeReader(&reader_pipe);
            loop {
                match read_frame(&mut reader) {
                    Ok(Some(frame)) => {
                        if frame_tx.send(Ok(frame)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = frame_tx.send(Err(error));
                        break;
                    }
                }
            }
        });
    let Ok(reader_handle) = reader else {
        return 7;
    };

    let mut exit_code = 0;
    loop {
        if parent_exited.load(Ordering::Acquire) {
            break;
        }
        if dirty.swap(false, Ordering::AcqRel) && write_event(&pipe, &WorkerEvent::SessionsDirty).is_err() {
            exit_code = 8;
            break;
        }
        for (stage, message) in state.take_diagnostics() {
            if write_event(&pipe, &WorkerEvent::Diagnostic { stage, message }).is_err() {
                exit_code = 8;
                break;
            }
        }
        if exit_code != 0 {
            break;
        }

        match frame_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(Ok(frame)) => {
                let (should_stop, reply) = state.handle_frame(&frame);
                for (stage, message) in state.take_diagnostics() {
                    let _ = write_event(&pipe, &WorkerEvent::Diagnostic { stage, message });
                }
                if let Some(reply) = reply
                    && write_frame_pipe(&pipe, &reply).is_err()
                {
                    exit_code = 8;
                    break;
                }
                if should_stop {
                    break;
                }
            }
            Ok(Err(_)) => {
                exit_code = 8;
                break;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // 显式先释放会话与 Manager 事件订阅，再让 apartment 执行 RoUninitialize。
    drop(state);
    drop(_apartment);
    // 关闭本线程持有的写端。读线程自己持有一份管道句柄并阻塞在 ReadFile 上；
    // 父端尚未关闭时 join 会永久等待。本入口是独立子进程，返回后由进程退出
    // 统一回收读线程（OS 关闭其句柄），因此这里只 detach 不 join。
    drop(pipe);
    drop(reader_handle);
    exit_code
}

fn spawn_parent_watcher(parent_pid: u32, exited: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new()
        .name("smtc-parent-watch".into())
        .spawn(move || {
            // SAFETY: 仅请求 PROCESS_SYNCHRONIZE 监听父进程退出；成功句柄由 OwnedHandle 独占。
            let handle = unsafe {
                OpenProcess(PROCESS_SYNCHRONIZE, false, parent_pid).map(|raw| OwnedHandle::from_raw_handle(raw.0))
            };
            if let Ok(handle) = handle {
                // SAFETY: 句柄在等待期间有效；父进程退出后返回。
                let _ = unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), INFINITE) };
            }
            exited.store(true, Ordering::Release);
        });
}

/// 与创建线程绑定的 WinRT MTA 守卫（`!Send`）。
struct Apartment(PhantomData<Rc<()>>);

impl Apartment {
    fn start() -> windows::core::Result<Self> {
        // SAFETY: 守卫与创建它的线程绑定，Drop 中配对 RoUninitialize。
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self(PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: 当前线程成功初始化过 WinRT。
        unsafe { RoUninitialize() };
    }
}

/// 超时即取消的 WinRT 异步操作守卫。
struct Pending<T: RuntimeType + 'static>(Option<IAsyncOperation<T>>);

impl<T: RuntimeType + 'static> Drop for Pending<T> {
    fn drop(&mut self) {
        if let Some(operation) = &self.0 {
            let _ = operation.Cancel();
        }
    }
}

fn async_wait_timed_out(elapsed: Duration, budget: Duration) -> bool {
    elapsed >= budget
}

/// 有界等待一个 WinRT 异步操作；超时后 `Pending::Drop` 调用 `Cancel()`。
fn wait_operation<T: RuntimeType + 'static>(
    operation: IAsyncOperation<T>,
    budget: Duration,
    what: &str,
) -> io::Result<T> {
    let mut pending = Pending(Some(operation));
    let start = Instant::now();
    loop {
        let status = pending
            .0
            .as_ref()
            .expect("pending operation alive")
            .Status()
            .map_err(|e| io::Error::other(format!("SMTC {what} 状态查询失败：{e}")))?;
        match status {
            AsyncStatus::Completed => {
                let operation = pending.0.take().expect("completed operation alive");
                return operation
                    .GetResults()
                    .map_err(|e| io::Error::other(format!("SMTC {what} 失败：{e}")));
            }
            AsyncStatus::Error | AsyncStatus::Canceled => {
                pending.0 = None;
                return Err(io::Error::other(format!("SMTC {what} 状态异常：{status:?}")));
            }
            AsyncStatus::Started => {}
            _ => {}
        }
        if async_wait_timed_out(start.elapsed(), budget) {
            // 函数返回时 pending 被 Drop → Cancel()。
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("SMTC {what} 超时（>{budget:?}），取消异步操作"),
            ));
        }
        let elapsed = start.elapsed();
        std::thread::sleep(if elapsed < ASYNC_POLL_FAST_WINDOW {
            ASYNC_POLL_STEP
        } else {
            ASYNC_POLL_STEP_SLOW
        });
    }
}

/// 把管道借用适配成 `std::io::Read`，供协议层顺序读帧。
struct PipeReader<'a>(&'a Pipe);

impl Read for PipeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read_some_blocking(buf)
    }
}

fn write_frame_pipe(pipe: &Pipe, frame: &Frame) -> io::Result<()> {
    let bytes = encode_frame(frame)?;
    pipe.write_all_timeout(&bytes, PIPE_WRITE_TIMEOUT)
}

fn write_event(pipe: &Pipe, event: &WorkerEvent) -> io::Result<()> {
    let frame = encode_event(event)?;
    write_frame_pipe(pipe, &frame)
}

fn send_diagnostic(pipe: &Pipe, stage: &str, message: &str) -> io::Result<()> {
    write_event(
        pipe,
        &WorkerEvent::Diagnostic {
            stage: stage.to_owned(),
            message: message.to_owned(),
        },
    )
}

#[derive(Clone, Debug, Default)]
struct TrackData {
    title: String,
    artist: String,
    album: String,
    artwork_available: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Published {
    generation: u64,
    catalog_revision: u64,
    track_revision: u64,
}

struct Catalog {
    manager: Manager,
    revision: Arc<AtomicU64>,
    subscription: i64,
}

impl Drop for Catalog {
    fn drop(&mut self) {
        let _ = self.manager.RemoveSessionsChanged(self.subscription);
    }
}

struct SessionEntry {
    session: Session,
    key: String,
    source_app_id: String,
    source_id: String,
    revision: Arc<AtomicU64>,
    subscription: i64,
    track: Option<(u64, TrackData)>,
    published: Option<Published>,
    last_state: PlaybackState,
}

impl SessionEntry {
    fn new(session: Session, key: String, dirty: Arc<AtomicBool>) -> io::Result<Self> {
        let source_app_id = session
            .SourceAppUserModelId()
            .map(|value| value.to_string_lossy())
            .map_err(|e| io::Error::other(format!("SMTC source AUMID 读取失败：{e}")))?;
        let id = crate::smtc::source_id(&source_app_id);
        let revision = Arc::new(AtomicU64::new(0));
        let changed = Arc::clone(&revision);
        let handler = TypedEventHandler::<Session, MediaPropertiesChangedEventArgs>::new(move |_, _| {
            // 事件回调只置原子量，绝不重入 WinRT。
            changed.fetch_add(1, Ordering::AcqRel);
            dirty.store(true, Ordering::Release);
            Ok(())
        });
        let subscription = session
            .MediaPropertiesChanged(&handler)
            .map_err(|e| io::Error::other(format!("SMTC MediaPropertiesChanged 订阅失败：{e}")))?;
        Ok(Self {
            session,
            key,
            source_app_id,
            source_id: id,
            revision,
            subscription,
            track: None,
            published: None,
            last_state: PlaybackState::Closed,
        })
    }

    /// 捕获本会话当前状态。返回的 `generation` 是 **元数据修订号**（稍后由
    /// `capture_sessions` 替换为稳定的发布代际）。播放已关闭时返回 `None`。
    ///
    /// 改编自 AF `apps/af-runtime/src/smtc_worker.rs:318-351` 的 `SessionEntry::capture`。
    fn capture(&mut self) -> Option<WireSession> {
        let (state, _) = read_playback(&self.session, self.last_state);
        if state == PlaybackState::Closed {
            return None;
        }
        self.last_state = state;
        let generation = self.revision.load(Ordering::Acquire);
        if self.track.as_ref().is_none_or(|(saved, _)| *saved != generation) {
            self.track = None;
            if let Some(track) = read_track(&self.session)
                && self.revision.load(Ordering::Acquire) == generation
            {
                self.track = Some((generation, track));
            }
        }
        let (state, caps) = read_playback(&self.session, self.last_state);
        if state == PlaybackState::Closed {
            return None;
        }
        self.last_state = state;
        let recovering = self.track.as_ref().is_none_or(|(saved, _)| *saved != generation);
        let track = self.track.as_ref().map(|(_, track)| track.clone()).unwrap_or_default();
        Some(WireSession {
            key: self.key.clone(),
            source_app_id: self.source_app_id.clone(),
            source_id: self.source_id.clone(),
            generation,
            state: wire_state(state),
            title: track.title,
            artist: track.artist,
            album: track.album,
            caps,
            timeline: read_timeline(&self.session),
            artwork_available: track.artwork_available,
            recovering,
        })
    }
}

impl Drop for SessionEntry {
    fn drop(&mut self) {
        let _ = self.session.RemoveMediaPropertiesChanged(self.subscription);
    }
}

struct WorkerState {
    // 字段顺序很重要：会话先于 Manager 释放，反注册事件回调后再结束 apartment。
    sessions: Vec<SessionEntry>,
    catalog: Option<Catalog>,
    last_manager_try: Option<Instant>,
    dirty: Arc<AtomicBool>,
    next_id: u64,
    sequence: u64,
    last_good: Option<(Vec<WireSession>, Option<String>)>,
    diagnostics: Vec<(String, String)>,
    /// 酷狗权威播放时钟（用户授权只读进程内存；仅影响酷狗会话的 WireTimeline）。
    kugou_clock: crate::kugou::KugouClock,
}

impl WorkerState {
    fn new(dirty: Arc<AtomicBool>) -> Self {
        let mut state = Self {
            sessions: Vec::new(),
            catalog: None,
            last_manager_try: None,
            dirty,
            next_id: 0,
            sequence: 0,
            last_good: None,
            diagnostics: Vec::new(),
            kugou_clock: crate::kugou::KugouClock::start(),
        };
        state.ensure_catalog();
        state
    }

    fn push_diag(&mut self, stage: &str, message: impl Into<String>) {
        self.diagnostics.push((stage.to_owned(), message.into()));
    }

    fn take_diagnostics(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.diagnostics)
    }

    fn ensure_catalog(&mut self) -> bool {
        if self.catalog.is_some() {
            return true;
        }
        if !manager_retry_due(self.last_manager_try, Instant::now()) {
            return false;
        }
        self.last_manager_try = Some(Instant::now());
        match request_manager() {
            Ok(manager) => {
                let revision = Arc::new(AtomicU64::new(0));
                let changed = Arc::clone(&revision);
                let dirty = Arc::clone(&self.dirty);
                let handler = TypedEventHandler::<Manager, SessionsChangedEventArgs>::new(move |_, _| {
                    changed.fetch_add(1, Ordering::AcqRel);
                    dirty.store(true, Ordering::Release);
                    Ok(())
                });
                match manager.SessionsChanged(&handler) {
                    Ok(subscription) => {
                        self.catalog = Some(Catalog {
                            manager,
                            revision,
                            subscription,
                        });
                        true
                    }
                    Err(error) => {
                        self.push_diag("worker_manager_failed", format!("SessionsChanged 订阅失败：{error}"));
                        false
                    }
                }
            }
            Err(error) => {
                self.push_diag("worker_manager_failed", error.to_string());
                false
            }
        }
    }

    fn handle_frame(&mut self, frame: &Frame) -> (bool, Option<Frame>) {
        if frame.kind != FrameKind::Request {
            return (false, None);
        }
        let request = match decode_request(frame) {
            Ok(request) => request,
            Err(error) => {
                let response = err_response(error.to_string());
                return (false, encode_response(frame.request_id, &response, None).ok());
            }
        };
        let (should_stop, response, binary) = match request {
            WorkerRequest::Hello { version } => {
                let supported = (1..=PROTOCOL_VERSION).contains(&version);
                let response = if supported {
                    WorkerResponse {
                        ok: true,
                        protocol_version: PROTOCOL_VERSION,
                        ..Default::default()
                    }
                } else {
                    WorkerResponse {
                        ok: false,
                        protocol_version: PROTOCOL_VERSION,
                        error: Some(format!(
                            "unsupported protocol version {version}; supported 1..={PROTOCOL_VERSION}"
                        )),
                        ..Default::default()
                    }
                };
                (false, response, None)
            }
            WorkerRequest::GetSessions => match self.get_sessions() {
                Ok((sessions, focused_key)) => (
                    false,
                    WorkerResponse {
                        ok: true,
                        protocol_version: PROTOCOL_VERSION,
                        sessions,
                        focused_key,
                        ..Default::default()
                    },
                    None,
                ),
                Err(error) => (false, err_response(error.to_string()), None),
            },
            WorkerRequest::Artwork { key, generation } => match self.read_artwork(&key, generation) {
                Ok((content_type, bytes)) => (
                    false,
                    WorkerResponse {
                        ok: true,
                        artwork_content_type: Some(content_type),
                        ..Default::default()
                    },
                    Some(bytes),
                ),
                Err(error) => (false, err_response(error), None),
            },
            WorkerRequest::Control {
                key,
                generation,
                operation,
            } => match self.control(&key, generation, operation) {
                Ok(()) => (
                    false,
                    WorkerResponse {
                        ok: true,
                        ..Default::default()
                    },
                    None,
                ),
                Err(error) => (false, err_response(error), None),
            },
            WorkerRequest::Stop => (
                true,
                WorkerResponse {
                    ok: true,
                    ..Default::default()
                },
                None,
            ),
        };
        (should_stop, encode_response(frame.request_id, &response, binary).ok())
    }

    fn get_sessions(&mut self) -> io::Result<(Vec<WireSession>, Option<String>)> {
        if !self.ensure_catalog() {
            return Err(io::Error::other("SMTC manager unavailable"));
        }
        for attempt in 0..MAX_CAPTURE_RETRIES {
            match self.capture_sessions() {
                Err(error) if error.kind() == io::ErrorKind::Interrupted && attempt + 1 < MAX_CAPTURE_RETRIES => {
                    continue;
                }
                result => return resolve_capture_result(result, &mut self.last_good, &mut self.diagnostics),
            }
        }
        unreachable!("capture retry loop terminates on final attempt")
    }

    /// 枚举 `GetSessions()`（最多 [`MAX_SESSIONS`] 个）并捕获全部可见会话。
    ///
    /// 改编自 AF `apps/af-runtime/src/smtc_worker.rs:500-578` 的 `capture_sessions`：
    /// 刷新前后双检目录 revision 与每个会话的 track revision；不一致返回
    /// `Interrupted`，由调用方重试或回退 `last_good`。
    fn capture_sessions(&mut self) -> io::Result<(Vec<WireSession>, Option<String>)> {
        if !self.ensure_catalog() {
            return Err(io::Error::other("SMTC manager unavailable"));
        }
        let catalog_rev = self
            .catalog
            .as_ref()
            .ok_or_else(|| io::Error::other("SMTC manager unavailable"))?
            .revision
            .load(Ordering::Acquire);
        let sessions = self.sessions_from_system()?;
        self.sessions.retain(|entry| sessions.contains(&entry.session));
        for session in sessions {
            if !self.sessions.iter().any(|entry| entry.session == session)
                && playback_state(&session) != PlaybackState::Closed
            {
                self.next_id = self.next_id.wrapping_add(1).max(1);
                let entry = SessionEntry::new(session, format!("smtc-{}", self.next_id), Arc::clone(&self.dirty))?;
                self.sessions.push(entry);
            }
        }
        let mut focused_key = self
            .catalog
            .as_ref()
            .and_then(|catalog| catalog.manager.GetCurrentSession().ok())
            .and_then(|focused| {
                self.sessions
                    .iter()
                    .find(|entry| entry.session == focused)
                    .map(|entry| entry.key.clone())
            });
        let mut views = Vec::with_capacity(self.sessions.len());
        let mut index = 0;
        while index < self.sessions.len() {
            if self.sessions[index]
                .published
                .is_some_and(|previous| previous.catalog_revision != catalog_rev)
            {
                self.sessions[index].track = None;
            }
            if let Some(view) = self.sessions[index].capture() {
                views.push(view);
                index += 1;
            } else {
                let removed = self.sessions.remove(index);
                if focused_key.as_deref() == Some(removed.key.as_str()) {
                    focused_key = None;
                }
            }
        }
        let catalog_changed = self
            .catalog
            .as_ref()
            .is_none_or(|catalog| catalog_revision_changed(catalog, catalog_rev));
        if catalog_changed
            || views
                .iter()
                .zip(&self.sessions)
                .any(|(view, entry)| view.generation != entry.revision.load(Ordering::Acquire))
        {
            return Err(capture_interrupted());
        }
        // 酷狗 SMTC 时间线恒 0：用 AF 移植的只读进程内存时钟覆盖（非阻塞取最新读数）。
        for view in &mut views {
            if let Some(timeline) = self.kugou_clock.timeline_for(view) {
                tracing::debug!(title = %view.title, pos = timeline.position_ms, dur = timeline.duration_ms, "酷狗内存时间线覆盖");
                view.timeline = timeline;
            }
        }
        self.sequence = self.sequence.wrapping_add(1).max(1);
        for (view, entry) in views.iter_mut().zip(&mut self.sessions) {
            let track_revision = view.generation;
            let published = entry
                .published
                .filter(|previous| {
                    previous.catalog_revision == catalog_rev && previous.track_revision == track_revision
                })
                .unwrap_or(Published {
                    generation: self.sequence,
                    catalog_revision: catalog_rev,
                    track_revision,
                });
            entry.published = Some(published);
            view.generation = published.generation;
        }
        Ok((views, focused_key))
    }

    fn sessions_from_system(&self) -> io::Result<Vec<Session>> {
        let catalog = self
            .catalog
            .as_ref()
            .ok_or_else(|| io::Error::other("SMTC manager unavailable"))?;
        let view = catalog
            .manager
            .GetSessions()
            .map_err(|e| io::Error::other(format!("GetSessions 调用失败：{e}")))?;
        let count = view
            .Size()
            .map_err(|e| io::Error::other(format!("GetSessions Size 失败：{e}")))?;
        if count > MAX_SESSIONS {
            return Err(io::Error::other("SMTC directory exceeds the session limit"));
        }
        let mut sessions = Vec::with_capacity(count as usize);
        for index in 0..count {
            sessions.push(
                view.GetAt(index)
                    .map_err(|e| io::Error::other(format!("GetSessions GetAt({index}) 失败：{e}")))?,
            );
        }
        Ok(sessions)
    }

    fn read_artwork(&mut self, key: &str, generation: u64) -> Result<(String, Vec<u8>), String> {
        let published = self.find_published(key, generation)?;
        let session = self
            .sessions
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.session.clone())
            .ok_or_else(stale)?;
        let result = read_thumbnail_bytes(&session);
        match result {
            Ok(artwork) => {
                self.check_published(key, generation, published)?;
                Ok(artwork)
            }
            Err(error) => {
                self.push_diag("worker_artwork_failed", error.to_string());
                Err(error.to_string())
            }
        }
    }

    fn control(&mut self, key: &str, generation: u64, operation: MediaActionWire) -> Result<(), String> {
        let published = self.find_published(key, generation)?;
        let session = self
            .sessions
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.session.clone())
            .ok_or_else(stale)?;
        let (state, caps) = read_playback(&session, PlaybackState::Closed);
        let supported = match operation {
            MediaActionWire::Play => caps.can_play,
            MediaActionWire::Pause => caps.can_pause,
            MediaActionWire::Toggle => caps.can_play || caps.can_pause,
            MediaActionWire::Previous => caps.can_previous,
            MediaActionWire::Next => caps.can_next,
        };
        if state == PlaybackState::Closed || !supported {
            return Err(rejected("The session does not support this action"));
        }
        self.check_published(key, generation, published)?;

        let async_operation = match operation {
            MediaActionWire::Play => session.TryPlayAsync(),
            MediaActionWire::Pause => session.TryPauseAsync(),
            MediaActionWire::Toggle => session.TryTogglePlayPauseAsync(),
            MediaActionWire::Previous => session.TrySkipPreviousAsync(),
            MediaActionWire::Next => session.TrySkipNextAsync(),
        }
        .map_err(|e| e.to_string())?;
        let accepted = wait_operation(async_operation, COMMAND_TIMEOUT, "播放控制").map_err(|e| e.to_string())?;
        if !accepted {
            return Err(rejected("The session declined the action"));
        }
        Ok(())
    }

    fn find_published(&self, key: &str, generation: u64) -> Result<Published, String> {
        let entry = self.sessions.iter().find(|entry| entry.key == key).ok_or_else(stale)?;
        let published = entry.published.ok_or_else(stale)?;
        if published.generation != generation {
            return Err(stale());
        }
        self.check_published(key, generation, published)?;
        Ok(published)
    }

    fn check_published(&self, key: &str, generation: u64, expected: Published) -> Result<(), String> {
        let Some(catalog) = self.catalog.as_ref() else {
            return Err(stale());
        };
        let Some(entry) = self.sessions.iter().find(|entry| entry.key == key) else {
            return Err(stale());
        };
        let still_listed = catalog.manager.GetSessions().ok().is_some_and(|sessions| {
            (0..sessions.Size().unwrap_or(0))
                .any(|index| sessions.GetAt(index).is_ok_and(|session| session == entry.session))
        });
        if !still_listed
            || entry.published != Some(expected)
            || expected.generation != generation
            || expected.catalog_revision != catalog.revision.load(Ordering::Acquire)
            || expected.track_revision != entry.revision.load(Ordering::Acquire)
        {
            return Err(stale());
        }
        Ok(())
    }
}

fn catalog_revision_changed(catalog: &Catalog, expected: u64) -> bool {
    catalog.revision.load(Ordering::Acquire) != expected
}

fn capture_interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "SMTC changed during refresh")
}

fn resolve_capture_result(
    result: io::Result<(Vec<WireSession>, Option<String>)>,
    last_good: &mut Option<(Vec<WireSession>, Option<String>)>,
    diagnostics: &mut Vec<(String, String)>,
) -> io::Result<(Vec<WireSession>, Option<String>)> {
    match result {
        Ok((sessions, focused_key)) => {
            *last_good = Some((sessions.clone(), focused_key.clone()));
            Ok((sessions, focused_key))
        }
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
            if let Some(cached) = last_good.as_ref() {
                diagnostics.push((
                    "smtc_capture_race_fallback_cached".to_owned(),
                    "SMTC changed during refresh; using last good capture".to_owned(),
                ));
                Ok(cached.clone())
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

fn request_manager() -> io::Result<Manager> {
    let operation = Manager::RequestAsync().map_err(|e| io::Error::other(format!("RequestAsync 调用失败：{e}")))?;
    wait_operation(operation, MANAGER_TIMEOUT, "管理器请求")
}

fn manager_retry_due(last: Option<Instant>, now: Instant) -> bool {
    match last {
        None => true,
        Some(t) => now.saturating_duration_since(t) >= MANAGER_RETRY_INTERVAL,
    }
}

fn read_playback(session: &Session, last_state: PlaybackState) -> (PlaybackState, WireCapabilities) {
    let mut caps = WireCapabilities {
        can_play: false,
        can_pause: false,
        can_previous: false,
        can_next: false,
    };
    let mut got_state = None;
    if let Ok(info) = session.GetPlaybackInfo() {
        if let Ok(status) = info.PlaybackStatus() {
            got_state = Some(map_status(status));
        }
        if let Ok(controls) = info.Controls() {
            caps = WireCapabilities {
                can_play: controls.IsPlayEnabled().unwrap_or(false),
                can_pause: controls.IsPauseEnabled().unwrap_or(false),
                can_previous: controls.IsPreviousEnabled().unwrap_or(false),
                can_next: controls.IsNextEnabled().unwrap_or(false),
            };
        }
    }
    (got_state.unwrap_or(last_state), caps)
}

fn map_status(status: Status) -> PlaybackState {
    match status {
        Status::Playing => PlaybackState::Playing,
        Status::Paused | Status::Stopped => PlaybackState::Paused,
        Status::Changing => PlaybackState::Playing,
        _ => PlaybackState::Closed,
    }
}

fn playback_state(session: &Session) -> PlaybackState {
    session
        .GetPlaybackInfo()
        .ok()
        .and_then(|info| info.PlaybackStatus().ok())
        .map(map_status)
        .unwrap_or(PlaybackState::Closed)
}

fn wire_state(state: PlaybackState) -> WirePlaybackState {
    match state {
        PlaybackState::Closed => WirePlaybackState::Closed,
        PlaybackState::Paused => WirePlaybackState::Paused,
        PlaybackState::Playing => WirePlaybackState::Playing,
    }
}

fn read_timeline(session: &Session) -> WireTimeline {
    let Ok(timeline) = session.GetTimelineProperties() else {
        return WireTimeline {
            position_ms: 0,
            duration_ms: 0,
            updated_year: None,
            update_age_ms: None,
        };
    };
    let start_ms = timeline.StartTime().unwrap_or_default().Duration / 10_000;
    let end_ms = timeline.EndTime().unwrap_or_default().Duration / 10_000;
    let position_ms = timeline.Position().unwrap_or_default().Duration / 10_000;
    let normalized = normalize_timeline(start_ms, end_ms, position_ms);
    let updated = timeline.LastUpdatedTime().ok();
    let updated_year = updated.map(|dt| year_from_filetime_ticks(dt.UniversalTime).unwrap_or(0));
    let update_age_ms = updated.and_then(|dt| {
        let reported = dt.UniversalTime;
        if reported <= 0 {
            return None;
        }
        let now = current_filetime_ticks()?;
        let delta = now.checked_sub(reported)?;
        u64::try_from(delta).ok().map(|delta| delta / 10_000)
    });
    WireTimeline {
        position_ms: normalized.position_ms,
        duration_ms: normalized.duration_ms,
        updated_year,
        update_age_ms,
    }
}

fn read_track(session: &Session) -> Option<TrackData> {
    let operation = session.TryGetMediaPropertiesAsync().ok()?;
    let properties = wait_operation(operation, METADATA_TIMEOUT, "媒体属性读取").ok()?;
    Some(TrackData {
        title: hstring_to_string(properties.Title()),
        artist: hstring_to_string(properties.Artist()),
        album: hstring_to_string(properties.AlbumTitle()),
        artwork_available: properties.Thumbnail().is_ok(),
    })
}

fn hstring_to_string(result: windows::core::Result<windows::core::HSTRING>) -> String {
    result.map(|value| value.to_string_lossy()).unwrap_or_default()
}

fn current_filetime_ticks() -> Option<i64> {
    use windows::Win32::System::SystemInformation::{GetSystemTimeAsFileTime, GetSystemTimePreciseAsFileTime};
    // SAFETY: 两个函数只写返回值，无指针参数与副作用。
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

struct CloseOnDrop(IClosable);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}

fn read_thumbnail_bytes(session: &Session) -> io::Result<(String, Vec<u8>)> {
    let properties = wait_operation(
        session
            .TryGetMediaPropertiesAsync()
            .map_err(|e| io::Error::other(format!("缩略图属性请求失败：{e}")))?,
        STREAM_TIMEOUT,
        "缩略图属性",
    )?;
    let thumbnail = properties
        .Thumbnail()
        .map_err(|e| io::Error::other(format!("缩略图引用缺失：{e}")))?;
    let stream = wait_operation(
        thumbnail
            .OpenReadAsync()
            .map_err(|e| io::Error::other(format!("缩略图打开请求失败：{e}")))?,
        STREAM_TIMEOUT,
        "缩略图打开",
    )?;
    let stream_close = CloseOnDrop(
        stream
            .cast::<IClosable>()
            .map_err(|e| io::Error::other(format!("缩略图流 IClosable 转换失败：{e}")))?,
    );
    let length = stream
        .Size()
        .map_err(|e| io::Error::other(format!("缩略图长度读取失败：{e}")))?;
    if length == 0 || length > MAX_BINARY_BYTES as u64 {
        return Err(io::Error::other("SMTC artwork must contain between 1 byte and 4 MiB"));
    }
    let length_u32 = length as u32;
    let content_type = stream
        .ContentType()
        .map(|value| value.to_string_lossy())
        .unwrap_or_else(|_| "application/octet-stream".to_owned());
    let input = stream
        .GetInputStreamAt(0)
        .map_err(|e| io::Error::other(format!("缩略图输入流读取失败：{e}")))?;
    let reader = DataReader::CreateDataReader(&input)
        .map_err(|e| io::Error::other(format!("缩略图 DataReader 创建失败：{e}")))?;
    let reader_close = CloseOnDrop(
        reader
            .cast::<IClosable>()
            .map_err(|e| io::Error::other(format!("缩略图 DataReader IClosable 转换失败：{e}")))?,
    );
    let read = wait_operation(
        reader
            .LoadAsync(length_u32)
            .map_err(|e| io::Error::other(format!("缩略图读取请求失败：{e}")))?,
        STREAM_TIMEOUT,
        "缩略图读取",
    )?;
    if read != length_u32 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "SMTC artwork ended early"));
    }
    let mut bytes = vec![0u8; length as usize];
    reader
        .ReadBytes(&mut bytes)
        .map_err(|e| io::Error::other(format!("缩略图读取字节失败：{e}")))?;
    drop(reader_close);
    drop(stream_close);
    compress_artwork_if_needed(content_type, bytes)
}

/// 将 `(512 KiB, 4 MiB]` 的高清封面按比例缩至最大边 512px 并逐档 JPEG 压缩至 512 KiB 以内。
fn compress_artwork_if_needed(content_type: String, bytes: Vec<u8>) -> io::Result<(String, Vec<u8>)> {
    if bytes.is_empty() || bytes.len() > MAX_BINARY_BYTES {
        return Err(io::Error::other("SMTC artwork must contain between 1 byte and 4 MiB"));
    }
    if bytes.len() <= MAX_ARTWORK_BYTES {
        return Ok((content_type, bytes));
    }

    let mut reader = image::ImageReader::new(io::Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| io::Error::other(format!("failed to sniff SMTC artwork format: {e}")))?;
    if reader.format().is_none() {
        return Err(io::Error::other("unsupported or unrecognized SMTC artwork format"));
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_ARTWORK_DECODE_DIM);
    limits.max_image_height = Some(MAX_ARTWORK_DECODE_DIM);
    limits.max_alloc = Some(MAX_ARTWORK_DECODE_ALLOC);
    reader.limits(limits);

    let decoded = reader
        .decode()
        .map_err(|e| io::Error::other(format!("failed to decode SMTC artwork: {e}")))?;
    let resized = if decoded.width() > MAX_ARTWORK_DIM || decoded.height() > MAX_ARTWORK_DIM {
        decoded.resize(MAX_ARTWORK_DIM, MAX_ARTWORK_DIM, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    let rgb = flatten_artwork_to_rgb8(resized);

    for quality in ARTWORK_JPEG_QUALITIES {
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
            .encode(rgb.as_raw(), rgb.width(), rgb.height(), image::ExtendedColorType::Rgb8)
            .map_err(|e| io::Error::other(format!("failed to encode SMTC artwork as JPEG: {e}")))?;
        if out.len() <= MAX_ARTWORK_BYTES {
            return Ok(("image/jpeg".to_owned(), out));
        }
    }
    Err(io::Error::other("SMTC artwork exceeds 512 KiB after compression"))
}

/// 将含 Alpha 通道的封面按 source-over 混合到 `#181818`，再输出 RGB8。
///
/// 只在 JPEG 重编码路径调用；主进程的普通封面解码仍保留透明底。
fn flatten_artwork_to_rgb8(image: image::DynamicImage) -> image::RgbImage {
    if !image.color().has_alpha() {
        return image.to_rgb8();
    }
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut buf = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for &[r, g, b, a] in rgba.as_raw().as_chunks::<4>().0 {
        match a {
            u8::MAX => buf.extend_from_slice(&[r, g, b]),
            0 => buf.extend_from_slice(&ARTWORK_ALPHA_BG),
            _ => {
                let alpha = u16::from(a);
                let inv = u16::from(u8::MAX - a);
                buf.extend_from_slice(&[
                    ((u16::from(r) * alpha + u16::from(ARTWORK_ALPHA_BG[0]) * inv + 127) / 255) as u8,
                    ((u16::from(g) * alpha + u16::from(ARTWORK_ALPHA_BG[1]) * inv + 127) / 255) as u8,
                    ((u16::from(b) * alpha + u16::from(ARTWORK_ALPHA_BG[2]) * inv + 127) / 255) as u8,
                ]);
            }
        }
    }
    image::RgbImage::from_raw(width, height, buf).expect("flattened RGB buffer length matches dimensions")
}

fn rejected(message: &str) -> String {
    format!("{REJECTED_PREFIX}{message}")
}

fn stale() -> String {
    STALE_MESSAGE.to_owned()
}

fn err_response(error: String) -> WorkerResponse {
    WorkerResponse {
        ok: false,
        error: Some(error),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_noisy_png(width: u32, height: u32) -> Vec<u8> {
        let mut img = image::RgbImage::new(width, height);
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for pixel in img.pixels_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            pixel.0 = [state as u8, (state >> 8) as u8, (state >> 16) as u8];
        }
        let mut encoded = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut io::Cursor::new(&mut encoded), image::ImageFormat::Png)
            .expect("encode noisy test PNG");
        encoded
    }

    fn sample_session(key: &str, generation: u64) -> WireSession {
        WireSession {
            key: key.to_owned(),
            source_app_id: "Spotify.exe".to_owned(),
            source_id: "spotify".to_owned(),
            generation,
            state: WirePlaybackState::Playing,
            title: "title".to_owned(),
            artist: "artist".to_owned(),
            album: "album".to_owned(),
            caps: WireCapabilities {
                can_play: true,
                can_pause: true,
                can_previous: false,
                can_next: false,
            },
            timeline: WireTimeline {
                position_ms: 0,
                duration_ms: 0,
                updated_year: None,
                update_age_ms: None,
            },
            artwork_available: false,
            recovering: false,
        }
    }

    #[test]
    fn resolve_capture_result_caches_ok_and_falls_back_only_on_interrupted() {
        let mut last_good = None;
        let mut diagnostics = Vec::new();

        let err = resolve_capture_result(
            Err(io::Error::new(io::ErrorKind::Interrupted, "race")),
            &mut last_good,
            &mut diagnostics,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(last_good.is_none());

        let first = resolve_capture_result(
            Ok((vec![sample_session("smtc-1", 1)], Some("smtc-1".to_owned()))),
            &mut last_good,
            &mut diagnostics,
        )
        .unwrap();
        assert_eq!(first.0[0].key, "smtc-1");
        assert_eq!(first.1.as_deref(), Some("smtc-1"));
        let cached = resolve_capture_result(
            Err(io::Error::new(io::ErrorKind::Interrupted, "race")),
            &mut last_good,
            &mut diagnostics,
        )
        .unwrap();
        assert_eq!(cached.0[0].key, "smtc-1");
        assert_eq!(cached.0[0].generation, 1);
        assert_eq!(cached.1.as_deref(), Some("smtc-1"));
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].0, "smtc_capture_race_fallback_cached");

        let other = resolve_capture_result(
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed")),
            &mut last_good,
            &mut diagnostics,
        )
        .unwrap_err();
        assert_eq!(other.kind(), io::ErrorKind::BrokenPipe);
        assert!(last_good.is_some());

        let second = resolve_capture_result(
            Ok((vec![sample_session("smtc-2", 2)], None)),
            &mut last_good,
            &mut diagnostics,
        )
        .unwrap();
        assert_eq!(second.0[0].key, "smtc-2");
        assert_eq!(second.1, None);
        let cached = resolve_capture_result(
            Err(io::Error::new(io::ErrorKind::Interrupted, "race")),
            &mut last_good,
            &mut diagnostics,
        )
        .unwrap();
        assert_eq!(cached.0[0].key, "smtc-2");
    }

    #[test]
    fn hello_reports_protocol_version_and_rejects_unsupported_versions() {
        let dirty = Arc::new(AtomicBool::new(false));
        let mut state = WorkerState::new(dirty);
        let request = crate::smtc_protocol::encode_request(
            1,
            &WorkerRequest::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        let (stop, response_frame) = state.handle_frame(&request);
        assert!(!stop);
        let response = crate::smtc_protocol::decode_response(response_frame.as_ref().unwrap()).unwrap();
        assert!(response_frame.unwrap().binary.is_none());
        assert!(response.ok);
        assert_eq!(response.protocol_version, PROTOCOL_VERSION);

        let request = crate::smtc_protocol::encode_request(
            2,
            &WorkerRequest::Hello {
                version: PROTOCOL_VERSION + 1,
            },
        )
        .unwrap();
        let (stop, response_frame) = state.handle_frame(&request);
        assert!(!stop);
        let response = crate::smtc_protocol::decode_response(response_frame.as_ref().unwrap()).unwrap();
        assert!(response_frame.unwrap().binary.is_none());
        assert!(!response.ok);
        assert_eq!(response.protocol_version, PROTOCOL_VERSION);
        assert!(
            response
                .error
                .unwrap_or_default()
                .contains("unsupported protocol version")
        );
    }

    #[test]
    fn compress_artwork_rejects_empty_and_over_binary_limit() {
        assert!(compress_artwork_if_needed("image/png".to_owned(), Vec::new()).is_err());
        assert!(compress_artwork_if_needed("image/png".to_owned(), vec![0u8; MAX_BINARY_BYTES + 1]).is_err());
    }

    #[test]
    fn compress_artwork_passes_through_under_or_equal_artwork_limit() {
        let small = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a];
        let (content_type, bytes) = compress_artwork_if_needed("image/png".to_owned(), small.clone()).unwrap();
        assert_eq!(content_type, "image/png");
        assert_eq!(bytes, small);

        let exact_limit = vec![0xAB; MAX_ARTWORK_BYTES];
        let (content_type, bytes) = compress_artwork_if_needed("image/webp".to_owned(), exact_limit.clone()).unwrap();
        assert_eq!(content_type, "image/webp");
        assert_eq!(bytes.len(), MAX_ARTWORK_BYTES);
        assert_eq!(bytes, exact_limit);
    }

    #[test]
    fn compress_artwork_resizes_and_reencodes_oversized_png_to_jpeg() {
        let png = make_noisy_png(1024, 1024);
        assert!(
            png.len() > MAX_ARTWORK_BYTES && png.len() <= MAX_BINARY_BYTES,
            "expected noisy 1024x1024 PNG in (512 KiB, 4 MiB], got {} bytes",
            png.len()
        );
        let (content_type, compressed) = compress_artwork_if_needed("image/png".to_owned(), png).unwrap();
        assert_eq!(content_type, "image/jpeg");
        assert!(!compressed.is_empty());
        assert!(compressed.len() <= MAX_ARTWORK_BYTES);
        let decoded = image::load_from_memory(&compressed).expect("decode compressed JPEG");
        assert_eq!(decoded.width().max(decoded.height()), MAX_ARTWORK_DIM);
    }

    #[test]
    fn flatten_artwork_blends_alpha_onto_neutral_dark_gray() {
        let mut rgba = image::RgbaImage::new(3, 1);
        rgba.put_pixel(0, 0, image::Rgba([0, 0, 0, 0]));
        rgba.put_pixel(1, 0, image::Rgba([255, 0, 0, 128]));
        rgba.put_pixel(2, 0, image::Rgba([12, 34, 56, 255]));
        let rgb = flatten_artwork_to_rgb8(image::DynamicImage::ImageRgba8(rgba));
        assert_eq!(rgb.get_pixel(0, 0).0, ARTWORK_ALPHA_BG);
        assert_eq!(rgb.get_pixel(1, 0).0, [140, 12, 12]);
        assert_eq!(rgb.get_pixel(2, 0).0, [12, 34, 56]);
    }

    #[test]
    fn compress_artwork_rejects_corrupt_and_over_dimension_limit_images() {
        let unknown_bytes = vec![0xFF; MAX_ARTWORK_BYTES + 128];
        assert!(compress_artwork_if_needed("application/octet-stream".to_owned(), unknown_bytes).is_err());

        let mut corrupt_png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        corrupt_png.resize(MAX_ARTWORK_BYTES + 128, 0x5A);
        assert!(compress_artwork_if_needed("image/png".to_owned(), corrupt_png).is_err());

        let oversized_dim_png = make_noisy_png(MAX_ARTWORK_DECODE_DIM + 1, 64);
        assert!(
            oversized_dim_png.len() > MAX_ARTWORK_BYTES && oversized_dim_png.len() <= MAX_BINARY_BYTES,
            "expected over-dimension PNG in (512 KiB, 4 MiB], got {} bytes",
            oversized_dim_png.len()
        );
        assert!(compress_artwork_if_needed("image/png".to_owned(), oversized_dim_png).is_err());
    }

    #[test]
    fn manager_retry_is_rate_limited() {
        let now = Instant::now();
        assert!(manager_retry_due(None, now));
        assert!(!manager_retry_due(Some(now), now));
        assert!(!manager_retry_due(Some(now - Duration::from_millis(4_999)), now));
        assert!(manager_retry_due(Some(now - Duration::from_millis(5_000)), now));
        assert_eq!(MANAGER_RETRY_INTERVAL, Duration::from_secs(5));
    }

    #[test]
    fn async_wait_timeout_bound_is_positive_and_reached() {
        assert!(!async_wait_timed_out(ASYNC_POLL_STEP, Duration::from_secs(1)));
        assert!(async_wait_timed_out(Duration::from_secs(1), Duration::from_secs(1)));
        assert!(async_wait_timed_out(Duration::from_secs(2), Duration::from_secs(1)));
    }

    #[test]
    fn status_mapping_covers_all_variants() {
        assert_eq!(map_status(Status::Playing), PlaybackState::Playing);
        assert_eq!(map_status(Status::Paused), PlaybackState::Paused);
        assert_eq!(map_status(Status::Stopped), PlaybackState::Paused);
        assert_eq!(map_status(Status::Changing), PlaybackState::Playing);
        assert_eq!(map_status(Status::Closed), PlaybackState::Closed);
    }
}
