// SPDX-License-Identifier: GPL-3.0-only
//! 主进程侧 `SessionWorker`：SMTC 子进程代理、看门退避重启与健康快照。
//!
//! 改编自 af-desktop/AF-Desktop commit `4551aff`（GPL-3.0-only）：
//! - JobObject / `CREATE_NO_WINDOW` 子进程托管与管道安全校验：
//!   `apps/af-runtime/src/smtc.rs:77-112,949-1022,1107-1144`；
//! - 看门、退避、熔断与 `MOW-MEDIA-104/105` 事件码：
//!   `apps/af-runtime/src/smtc.rs:636-751`；
//! - 独立读帧线程与请求超时：`apps/af-runtime/src/smtc.rs:1146-1164,1402-1408`；
//! - `DiagnosticGate` 限频：`apps/af-runtime/src/media/independent.rs:330-349`。
//!
//! 与 AF 的差异：Meowody 在 S6 复用了 AF 的通用多会话目录
//! （[`crate::directory::Directory`]）来选择当前来源；封面解码/缓存/残影判定
//! 留在主进程，子进程只按需返回缩略图字节。控制请求经看门线程串行化，主线程
//! `snapshot()` 始终是非阻塞内存读。

use std::collections::VecDeque;
use std::io::{self, Read};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Com::CoCreateGuid;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows::core::PCWSTR;

use crate::cache::ArtworkKey;
use crate::clock;
use crate::diagnostic_gate::DiagnosticGate;
use crate::directory::{Candidate, Directory, Observation, Policy};
use crate::recovery::RecoveryPolicy;
use crate::smtc::{ArtworkTracker, clamp_update_age};
use crate::smtc_ipc::{Pipe, check_peer, create_bounded_server, current_logon_sid};
use crate::smtc_protocol::{
    Frame, FrameKind, MAX_ARTWORK_BYTES, MediaActionWire, PARENT_PID_ARG, PIPE_ARG, PROTOCOL_VERSION, WORKER_ARG,
    WirePlaybackState, WireSession, WorkerEvent, WorkerRequest, WorkerResponse, decode_event, decode_response,
    encode_frame, encode_request, read_frame,
};
use crate::snapshot::{Capabilities, MediaSnapshot, PlaybackState, SourceCandidate, Timeline};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const COLD_START_TIMEOUT: Duration = Duration::from_millis(2_500);
const REFRESH_TIMEOUT: Duration = Duration::from_millis(950);
const ARTWORK_TIMEOUT: Duration = Duration::from_millis(1_100);
const COMMAND_TIMEOUT: Duration = Duration::from_millis(1_500);
const PIPE_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const STOP_TIMEOUT: Duration = Duration::from_millis(600);
const SNAPSHOT_REFRESH_INTERVAL: Duration = Duration::from_millis(50);
const CONTROL_REPLY_TIMEOUT: Duration = Duration::from_millis(1_500);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(4);
const IDLE_WAIT: Duration = Duration::from_millis(100);
const MIN_WAIT: Duration = Duration::from_millis(5);

/// SMTC 子进程/看门的启动错误。
#[derive(Debug)]
pub enum WorkerError {
    /// 看门线程创建失败。
    Spawn(String),
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(message) => write!(f, "启动 SMTC 工作进程失败：{message}"),
        }
    }
}

impl std::error::Error for WorkerError {}

/// 主进程可观测的 SMTC worker 健康快照（诊断页两行之一）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkerHealth {
    /// 子进程当前是否存活（看门线程最近一次观测）。
    pub alive: bool,
    /// 子进程 PID；无子进程时为 `None`。
    pub pid: Option<u32>,
    /// 当前 worker epoch；每次成功启动递增，旧 key/generation 失效。
    pub epoch: u64,
    /// 首次启动之后成功重启的次数。
    pub restarts: u32,
    /// 连续失败计数（健康满 30s 后复位）。
    pub consecutive_failures: usize,
    /// 60s 滑动窗口内失败次数。
    pub failures_in_window: usize,
    /// 熔断器是否打开（30s 后允许半开探测）。
    pub circuit_open: bool,
    /// 最近一次本地事件码（`MOW-MEDIA-104/105`）。
    pub last_error_code: Option<&'static str>,
    /// 最近一次失败原因（脱敏，不含路径）。
    pub last_error: Option<String>,
    /// 最近一次成功取回会话的单调 tick（毫秒）。
    pub last_success_tick: Option<u64>,
}

/// 当前可控制/可取封面的目标；跨 worker 重启由 `epoch` 失效。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    key: String,
    generation: u64,
    epoch: u64,
}

enum ClientCommand {
    Control {
        target: Target,
        operation: MediaActionWire,
        reply: Sender<Option<bool>>,
    },
    Shutdown {
        done: Sender<()>,
    },
    /// 设置多会话选择策略（自动 / 最近会话 / 偏好应用 / 白名单）。
    SetPolicy {
        policy: Policy,
        reply: Sender<()>,
    },
    /// 手选某个候选来源；`None` 表示清除手选、恢复自动。
    SelectSource {
        key: Option<String>,
        reply: Sender<bool>,
    },
}

/// 主进程 SMTC 代理句柄。
pub struct SessionWorker {
    commands: Sender<ClientCommand>,
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<MediaSnapshot>>>,
    health: Arc<Mutex<WorkerHealth>>,
    target: Arc<Mutex<Option<Target>>>,
    policy: Arc<Mutex<Policy>>,
    supervisor: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SessionWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionWorker").finish_non_exhaustive()
    }
}

impl SessionWorker {
    /// 启动看门线程（实际子进程由看门线程异步拉起，失败会按 `RecoveryPolicy` 退避重试）。
    pub fn spawn() -> Result<Self, WorkerError> {
        let (commands, command_rx) = bounded(16);
        let stop = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(None));
        let health = Arc::new(Mutex::new(WorkerHealth::default()));
        let target = Arc::new(Mutex::new(None));
        let policy = Arc::new(Mutex::new(Policy::default()));
        let thread_latest = Arc::clone(&latest);
        let thread_health = Arc::clone(&health);
        let thread_target = Arc::clone(&target);
        let thread_policy = Arc::clone(&policy);
        let thread_stop = Arc::clone(&stop);
        let supervisor = std::thread::Builder::new()
            .name("smtc-supervisor".into())
            .spawn(move || {
                let mut supervisor = Supervisor::new(thread_latest, thread_health, thread_target, thread_policy);
                supervisor.run(command_rx, thread_stop);
            })
            .map_err(|error| WorkerError::Spawn(error.to_string()))?;
        Ok(Self {
            commands,
            stop,
            latest,
            health,
            target,
            policy,
            supervisor: Some(supervisor),
        })
    }

    /// 非阻塞读取看门线程最近一次发布的有效快照。
    pub fn snapshot(&self) -> Option<MediaSnapshot> {
        self.latest.lock().ok().and_then(|slot| slot.clone())
    }

    /// 非阻塞读取健康快照。
    pub fn health(&self) -> WorkerHealth {
        self.health.lock().map(|health| health.clone()).unwrap_or_default()
    }

    /// 当前生效的多会话选择策略（看门线程处理后的副本）。
    pub fn policy(&self) -> Policy {
        self.policy.lock().map(|policy| policy.clone()).unwrap_or_default()
    }

    /// 更新多会话选择策略；看门线程下一拍即可用新策略重算选中来源。
    pub fn set_policy(&self, policy: Policy) -> bool {
        let (reply, waiter) = bounded(1);
        if self
            .commands
            .try_send(ClientCommand::SetPolicy { policy, reply })
            .is_err()
        {
            return false;
        }
        waiter.recv_timeout(CONTROL_REPLY_TIMEOUT).is_ok()
    }

    /// 手选一个候选来源（按会话 key）；`None` 清除手选、回到自动策略。
    pub fn select_source(&self, key: Option<&str>) -> bool {
        let (reply, waiter) = bounded(1);
        if self
            .commands
            .try_send(ClientCommand::SelectSource {
                key: key.map(str::to_owned),
                reply,
            })
            .is_err()
        {
            return false;
        }
        waiter.recv_timeout(CONTROL_REPLY_TIMEOUT).ok().unwrap_or(false)
    }

    /// 播放。
    pub fn play(&self) -> Option<bool> {
        self.send_control(MediaActionWire::Play)
    }

    /// 暂停。
    pub fn pause(&self) -> Option<bool> {
        self.send_control(MediaActionWire::Pause)
    }

    /// 播放/暂停切换。
    pub fn toggle(&self) -> Option<bool> {
        self.send_control(MediaActionWire::Toggle)
    }

    /// 上一首。
    pub fn previous(&self) -> Option<bool> {
        self.send_control(MediaActionWire::Previous)
    }

    /// 下一首。
    pub fn next(&self) -> Option<bool> {
        self.send_control(MediaActionWire::Next)
    }

    fn send_control(&self, operation: MediaActionWire) -> Option<bool> {
        let target = self.target.lock().ok().and_then(|slot| slot.clone())?;
        let (reply, waiter) = bounded(1);
        self.commands
            .try_send(ClientCommand::Control {
                target,
                operation,
                reply,
            })
            .ok()?;
        waiter.recv_timeout(CONTROL_REPLY_TIMEOUT).ok().flatten()
    }
}

impl Drop for SessionWorker {
    fn drop(&mut self) {
        let (done_tx, done_rx) = bounded(1);
        let sent = self
            .commands
            .try_send(ClientCommand::Shutdown { done: done_tx })
            .is_ok();
        self.stop.store(true, Ordering::Release);
        if sent {
            let _ = done_rx.recv_timeout(SHUTDOWN_WAIT);
        }
        if let Some(handle) = self.supervisor.take()
            && handle.is_finished()
        {
            let _ = handle.join();
        }
    }
}

enum RequestError {
    Disconnected(String),
    Timeout,
    Protocol(String),
}

impl RequestError {
    fn reason(&self) -> &'static str {
        match self {
            Self::Disconnected(_) => "worker_disconnected",
            Self::Timeout => "worker_timeout",
            Self::Protocol(_) => "worker_protocol_error",
        }
    }
}

enum ArtworkOutcome {
    Bytes(Vec<u8>),
    Rejected(String),
    Fault(RequestError),
}

/// 子进程托管的匿名 JobObject；句柄关闭即终止子进程。
struct JobObject(OwnedHandle);

impl JobObject {
    fn create_kill_on_close() -> io::Result<Self> {
        // SAFETY: 创建匿名 Job；成功句柄交由 OwnedHandle 独占管理。
        let handle = unsafe {
            let raw = CreateJobObjectW(None, PCWSTR::null())
                .map_err(|error| io::Error::other(format!("CreateJobObjectW failed: {error}")))?;
            OwnedHandle::from_raw_handle(raw.0)
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: info 在调用期间有效，长度与结构精确匹配，句柄由本对象持有。
        unsafe {
            SetInformationJobObject(
                HANDLE(handle.as_raw_handle()),
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        }
        .map_err(|error| io::Error::other(format!("SetInformationJobObject failed: {error}")))?;
        Ok(Self(handle))
    }

    fn assign(&self, child: &Child) -> io::Result<()> {
        // SAFETY: Job 句柄与 child 进程句柄在调用期间均有效。
        unsafe { AssignProcessToJobObject(HANDLE(self.0.as_raw_handle()), HANDLE(child.as_raw_handle())) }
            .map_err(|error| io::Error::other(format!("AssignProcessToJobObject failed: {error}")))
    }
}

struct PipeReader<'a>(&'a Pipe);

impl Read for PipeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read_some_blocking(buf)
    }
}

fn read_frame_pipe(pipe: &Pipe) -> io::Result<Option<Frame>> {
    read_frame(&mut PipeReader(pipe))
}

struct RunningWorker {
    epoch: u64,
    pid: u32,
    child: Child,
    _job: JobObject,
    pipe: Pipe,
    frame_rx: Receiver<io::Result<Frame>>,
    reader_thread: Option<JoinHandle<()>>,
    next_request_id: u32,
    exited: bool,
    ready: bool,
    protocol_ok: bool,
    dirty: bool,
}

impl RunningWorker {
    fn poll_exited(&mut self) -> bool {
        if self.exited {
            return true;
        }
        match self.child.try_wait() {
            Ok(Some(_)) => {
                self.exited = true;
                true
            }
            _ => false,
        }
    }

    fn mark_ready(&mut self) {
        self.ready = true;
    }

    fn request_timeout(&self, steady_timeout: Duration) -> Duration {
        effective_request_timeout(self.ready, steady_timeout)
    }

    fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    fn next_id(&mut self) -> u32 {
        let current = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        current
    }

    fn request(
        &mut self,
        request: WorkerRequest,
        timeout: Duration,
        gate: &mut DiagnosticGate,
    ) -> Result<(WorkerResponse, Option<Vec<u8>>), RequestError> {
        if self.poll_exited() {
            return Err(RequestError::Disconnected("SMTC worker is not running".into()));
        }
        let request_id = self.next_id();
        let frame = encode_request(request_id, &request).map_err(|e| RequestError::Protocol(e.to_string()))?;
        let bytes = encode_frame(&frame).map_err(|e| RequestError::Protocol(e.to_string()))?;
        if let Err(error) = self.pipe.write_all_timeout(&bytes, PIPE_WRITE_TIMEOUT) {
            return Err(if error.kind() == io::ErrorKind::TimedOut {
                RequestError::Timeout
            } else {
                RequestError::Disconnected(format!("SMTC worker pipe write failed: {error}"))
            });
        }

        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RequestError::Timeout);
            }
            match self.frame_rx.recv_timeout(remaining) {
                Ok(Ok(frame)) => match frame.kind {
                    FrameKind::Event => {
                        if let Ok(event) = decode_event(&frame) {
                            match event {
                                WorkerEvent::SessionsDirty => self.dirty = true,
                                WorkerEvent::Diagnostic { stage, message } => {
                                    let stage_key = diagnostic_stage(&stage);
                                    if gate.should_report(stage_key, Instant::now()) {
                                        tracing::warn!(
                                            event = "MOW-MEDIA-104",
                                            error_code = "MOW-MEDIA-104",
                                            stage = %stage,
                                            message = %message,
                                            "SMTC 子进程诊断"
                                        );
                                    }
                                }
                            }
                        }
                    }
                    FrameKind::Response => {
                        if frame.request_id != request_id {
                            continue;
                        }
                        let response = decode_response(&frame).map_err(|e| RequestError::Protocol(e.to_string()))?;
                        return Ok((response, frame.binary));
                    }
                    FrameKind::Request => {
                        return Err(RequestError::Protocol(
                            "unexpected request frame from SMTC worker".into(),
                        ));
                    }
                },
                Ok(Err(error)) => {
                    return Err(if error.kind() == io::ErrorKind::InvalidData {
                        RequestError::Protocol(error.to_string())
                    } else {
                        RequestError::Disconnected(format!("SMTC worker pipe read failed: {error}"))
                    });
                }
                Err(RecvTimeoutError::Timeout) => return Err(RequestError::Timeout),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(RequestError::Disconnected("SMTC worker reader closed".into()));
                }
            }
        }
    }
}

impl Drop for RunningWorker {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.exited = true;
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

fn diagnostic_stage(stage: &str) -> &'static str {
    match stage {
        "worker_apartment_failed" => "worker_apartment_failed",
        "worker_manager_failed" => "worker_manager_failed",
        "worker_artwork_failed" => "worker_artwork_failed",
        "smtc_capture_race_fallback_cached" => "smtc_capture_race_fallback_cached",
        _ => "worker_diagnostic",
    }
}

fn effective_request_timeout(ready: bool, steady_timeout: Duration) -> Duration {
    if ready {
        steady_timeout
    } else {
        steady_timeout.max(COLD_START_TIMEOUT)
    }
}

fn spawn_worker(sid: &str) -> io::Result<RunningWorker> {
    let pipe_name = new_pipe_name();
    let server = create_bounded_server(&pipe_name, sid, true, 2)?;
    let job = JobObject::create_kill_on_close()?;
    let exe = worker_executable()?;
    let mut child = Command::new(exe)
        .arg(WORKER_ARG)
        .arg(PIPE_ARG)
        .arg(&pipe_name)
        .arg(PARENT_PID_ARG)
        .arg(std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    if let Err(error) = job.assign(&child) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let child_pid = child.id();
    if let Err(error) = server.connect(CONNECT_TIMEOUT) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    match check_peer(&server, sid, false) {
        Ok(peer_pid) if peer_pid == child_pid => {}
        Ok(peer_pid) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("SMTC worker peer PID mismatch: expected {child_pid}, got {peer_pid}"),
            ));
        }
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    }
    let reader_pipe = match server.try_clone() {
        Ok(pipe) => pipe,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    let (frame_tx, frame_rx) = bounded::<io::Result<Frame>>(32);
    let reader_thread = match std::thread::Builder::new()
        .name("smtc-pipe-read".into())
        .spawn(move || {
            loop {
                match read_frame_pipe(&reader_pipe) {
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
        }) {
        Ok(handle) => handle,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    Ok(RunningWorker {
        epoch: 0,
        pid: child_pid,
        child,
        _job: job,
        pipe: server,
        frame_rx,
        reader_thread: Some(reader_thread),
        next_request_id: 1,
        exited: false,
        ready: false,
        protocol_ok: false,
        dirty: false,
    })
}

/// 生产环境始终启动当前 exe 的 `--smtc-worker`；调试构建允许集成测试覆盖 exe 路径。
fn worker_executable() -> io::Result<std::path::PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("MEOWODY_SMTC_WORKER_EXE") {
        return Ok(std::path::PathBuf::from(path));
    }
    std::env::current_exe()
}

fn new_pipe_name() -> String {
    // SAFETY: CoCreateGuid 按值返回新的 128 位 GUID，不借用外部缓冲区。
    let guid = unsafe { CoCreateGuid() }.map(format_guid).unwrap_or_else(|_| {
        static FALLBACK: AtomicU64 = AtomicU64::new(1);
        format!("{:032x}", FALLBACK.fetch_add(1, Ordering::Relaxed))
    });
    format!(r"\\.\pipe\Meowody.Smtc.{}.{}", std::process::id(), guid)
}

fn format_guid(guid: windows::core::GUID) -> String {
    let d4 = guid.data4;
    format!(
        "{:08x}{:04x}{:04x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        guid.data1, guid.data2, guid.data3, d4[0], d4[1], d4[2], d4[3], d4[4], d4[5], d4[6], d4[7]
    )
}

struct Supervisor {
    sid: Option<String>,
    worker: Option<RunningWorker>,
    recovery: RecoveryPolicy,
    worker_epoch: u64,
    restarts: u32,
    next_restart_at: Option<Instant>,
    next_refresh: Instant,
    latest: Arc<Mutex<Option<MediaSnapshot>>>,
    health: Arc<Mutex<WorkerHealth>>,
    target: Arc<Mutex<Option<Target>>>,
    policy_slot: Arc<Mutex<Policy>>,
    policy: Policy,
    directory: Directory,
    observation_sequence: u64,
    tracker: ArtworkTracker,
    last_artwork_target: Option<(String, u64, u64)>,
    next_artwork_at: Option<Instant>,
    gate: DiagnosticGate,
    last_error_code: Option<&'static str>,
    last_error: Option<String>,
    last_success_tick: Option<u64>,
}

impl Supervisor {
    fn new(
        latest: Arc<Mutex<Option<MediaSnapshot>>>,
        health: Arc<Mutex<WorkerHealth>>,
        target: Arc<Mutex<Option<Target>>>,
        policy_slot: Arc<Mutex<Policy>>,
    ) -> Self {
        Self {
            sid: None,
            worker: None,
            recovery: RecoveryPolicy::new(),
            worker_epoch: 0,
            restarts: 0,
            next_restart_at: None,
            next_refresh: Instant::now(),
            latest,
            health,
            target,
            policy_slot,
            policy: Policy::default(),
            directory: Directory::default(),
            observation_sequence: 0,
            tracker: ArtworkTracker::for_sessions(crate::cache::DEFAULT_CACHED_SESSIONS),
            last_artwork_target: None,
            next_artwork_at: None,
            gate: DiagnosticGate::default(),
            last_error_code: None,
            last_error: None,
            last_success_tick: None,
        }
    }

    fn run(&mut self, command_rx: Receiver<ClientCommand>, stop: Arc<AtomicBool>) {
        let mut pending: VecDeque<ClientCommand> = VecDeque::new();
        let mut shutdown_done: Option<Sender<()>> = None;
        loop {
            while let Ok(command) = command_rx.try_recv() {
                pending.push_back(command);
            }
            let mut shutting_down = false;
            while let Some(command) = pending.pop_front() {
                match command {
                    ClientCommand::Control {
                        target,
                        operation,
                        reply,
                    } => self.handle_control(target, operation, reply),
                    ClientCommand::Shutdown { done } => {
                        shutdown_done = Some(done);
                        shutting_down = true;
                        break;
                    }
                    ClientCommand::SetPolicy { policy, reply } => {
                        self.policy = policy;
                        if let Ok(mut slot) = self.policy_slot.lock() {
                            *slot = self.policy.clone();
                        }
                        self.next_refresh = Instant::now();
                        let _ = reply.try_send(());
                    }
                    ClientCommand::SelectSource { key, reply } => {
                        let ok = match key {
                            Some(key) => self.directory.select(&key),
                            None => {
                                self.directory.clear_selection();
                                true
                            }
                        };
                        if ok {
                            self.next_refresh = Instant::now();
                        }
                        let _ = reply.try_send(ok);
                    }
                }
            }
            if stop.load(Ordering::Acquire) {
                while let Ok(command) = command_rx.try_recv() {
                    if let ClientCommand::Shutdown { done } = command {
                        shutdown_done = Some(done);
                    }
                }
                shutting_down = true;
            }
            if shutting_down {
                break;
            }

            self.reconcile_worker();
            self.maybe_refresh();
            self.publish_health();
            if let Some(worker) = self.worker.as_mut()
                && worker.take_dirty()
            {
                self.next_refresh = Instant::now();
            }

            let wait = self.next_wait();
            match command_rx.recv_timeout(wait) {
                Ok(command) => pending.push_back(command),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        self.shutdown_worker();
        self.publish_health();
        if let Some(done) = shutdown_done {
            let _ = done.try_send(());
        }
    }

    fn next_wait(&self) -> Duration {
        let mut wait = IDLE_WAIT;
        if self.worker.is_some() {
            wait = wait.min(self.next_refresh.saturating_duration_since(Instant::now()));
        }
        if let Some(at) = self.next_restart_at {
            wait = wait.min(at.saturating_duration_since(Instant::now()));
        }
        wait.max(MIN_WAIT)
    }

    fn reconcile_worker(&mut self) {
        let now_ms = clock_ms();
        let exited = self.worker.as_mut().is_some_and(RunningWorker::poll_exited);
        if exited {
            self.drop_worker();
            self.record_failure(now_ms, "worker_exited");
        }
        if self.worker.is_none()
            && self.recovery.can_probe_restart(now_ms)
            && self.next_restart_at.is_none_or(|at| Instant::now() >= at)
        {
            self.next_restart_at = None;
            self.try_spawn_worker(now_ms);
        }
    }

    fn try_spawn_worker(&mut self, now_ms: u64) {
        let sid = match &self.sid {
            Some(sid) => sid.clone(),
            None => match current_logon_sid() {
                Ok(sid) => {
                    self.sid = Some(sid.clone());
                    sid
                }
                Err(error) => {
                    self.last_error = Some(format!("sid_failed: {error}"));
                    self.record_failure(now_ms, "sid_failed");
                    return;
                }
            },
        };
        match spawn_worker(&sid) {
            Ok(mut worker) => {
                if self.worker_epoch > 0 {
                    self.restarts = self.restarts.saturating_add(1);
                }
                self.worker_epoch = self.worker_epoch.saturating_add(1);
                worker.epoch = self.worker_epoch;
                self.worker = Some(worker);
                self.next_refresh = Instant::now();
            }
            Err(error) => {
                self.last_error = Some(format!("worker_spawn_failed: {error}"));
                self.record_failure(now_ms, "worker_spawn_failed");
            }
        }
    }

    fn drop_worker(&mut self) {
        self.worker = None;
        self.set_target(None);
        self.last_artwork_target = None;
        self.next_artwork_at = None;
    }

    fn reset_worker(&mut self, reason: &'static str) {
        let now_ms = clock_ms();
        self.drop_worker();
        self.record_failure(now_ms, reason);
        self.publish_health();
    }

    fn record_failure(&mut self, now_ms: u64, reason: &'static str) {
        let decision = self.recovery.record_unexpected_exit(now_ms);
        self.last_error_code = Some("MOW-MEDIA-104");
        if self.last_error.is_none() {
            self.last_error = Some(reason.to_owned());
        }
        if decision.circuit_opened {
            self.next_restart_at = None;
            self.last_error_code = Some("MOW-MEDIA-105");
            let detail = self.last_error.take().unwrap_or_else(|| reason.to_owned());
            self.last_error = Some(format!("circuit_open: {detail}"));
            tracing::warn!(
                event = "MOW-MEDIA-105",
                error_code = "MOW-MEDIA-105",
                result = "circuit_open",
                reason,
                failures_in_window = decision.failures_in_window,
                "SMTC worker 连续失败，熔断打开"
            );
        } else if decision.should_restart {
            self.next_restart_at = Some(Instant::now() + Duration::from_millis(decision.delay_ms));
            tracing::warn!(
                event = "MOW-MEDIA-104",
                error_code = "MOW-MEDIA-104",
                result = "scheduled_restart",
                reason,
                delay_ms = decision.delay_ms,
                failures_in_window = decision.failures_in_window,
                "SMTC worker 异常退出，安排退避重启"
            );
        }
    }

    fn handle_control(&mut self, target: Target, operation: MediaActionWire, reply: Sender<Option<bool>>) {
        let current_target = self.target.lock().ok().and_then(|slot| slot.clone());
        let Some(worker) = self.worker.as_mut() else {
            let _ = reply.try_send(None);
            return;
        };
        if worker.poll_exited() || worker.epoch != target.epoch || current_target.as_ref() != Some(&target) {
            let _ = reply.try_send(None);
            return;
        }
        let timeout = worker.request_timeout(COMMAND_TIMEOUT);
        let request = WorkerRequest::Control {
            key: target.key,
            generation: target.generation,
            operation,
        };
        let gate = &mut self.gate;
        let outcome = worker.request(request, timeout, gate);
        match outcome {
            Ok((response, _)) if response.ok => {
                let _ = reply.try_send(Some(true));
            }
            Ok((response, _)) => {
                let message = response.error.unwrap_or_else(|| "unknown".into());
                tracing::warn!(
                    event = "MOW-MEDIA-104",
                    result = "control_rejected",
                    operation = ?operation,
                    error = %message,
                    "SMTC 控制被拒绝"
                );
                if message.starts_with("stale:") {
                    self.next_refresh = Instant::now();
                }
                let _ = reply.try_send(Some(false));
            }
            Err(error) => {
                let reason = error.reason();
                tracing::warn!(
                    event = "MOW-MEDIA-104",
                    error_code = "MOW-MEDIA-104",
                    result = reason,
                    "SMTC 控制请求失败"
                );
                let _ = reply.try_send(None);
                self.reset_worker(reason);
            }
        }
    }

    fn maybe_refresh(&mut self) {
        if Instant::now() < self.next_refresh {
            return;
        }
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        if !worker.protocol_ok {
            let outcome = {
                let Some(worker) = self.worker.as_mut() else {
                    return;
                };
                if worker.poll_exited() {
                    return;
                }
                let timeout = worker.request_timeout(REFRESH_TIMEOUT);
                let gate = &mut self.gate;
                worker.request(
                    WorkerRequest::Hello {
                        version: PROTOCOL_VERSION,
                    },
                    timeout,
                    gate,
                )
            };
            match outcome {
                Ok((response, _)) if response.ok => {
                    if let Some(worker) = self.worker.as_mut() {
                        worker.protocol_ok = true;
                    }
                }
                Ok((response, _)) => {
                    let message = response.error.unwrap_or_else(|| "unknown".into());
                    self.last_error_code = Some("MOW-MEDIA-104");
                    self.last_error = Some(format!("worker_protocol_error: {message}"));
                    tracing::warn!(
                        event = "MOW-MEDIA-104",
                        error_code = "MOW-MEDIA-104",
                        result = "worker_protocol_error",
                        error = %message,
                        "SMTC worker 协议协商失败，重置工作进程"
                    );
                    self.reset_worker("worker_protocol_error");
                    return;
                }
                Err(error) => {
                    let reason = error.reason();
                    let detail = match error {
                        RequestError::Disconnected(message) | RequestError::Protocol(message) => message,
                        RequestError::Timeout => "handshake request timed out".into(),
                    };
                    self.last_error = Some(format!("{reason}: {detail}"));
                    tracing::warn!(
                        event = "MOW-MEDIA-104",
                        error_code = "MOW-MEDIA-104",
                        result = reason,
                        error = %detail,
                        "SMTC worker 协议协商失败，重置工作进程"
                    );
                    self.reset_worker(reason);
                    return;
                }
            }
        }
        let Some(worker) = self.worker.as_mut() else {
            return;
        };
        if worker.poll_exited() {
            return;
        }
        let timeout = worker.request_timeout(REFRESH_TIMEOUT);
        let gate = &mut self.gate;
        let outcome = worker.request(WorkerRequest::GetSessions, timeout, gate);
        self.next_refresh = Instant::now() + SNAPSHOT_REFRESH_INTERVAL;
        match outcome {
            Ok((response, _)) if response.ok => {
                let now_ms = clock_ms();
                if let Some(worker) = self.worker.as_mut() {
                    worker.mark_ready();
                }
                self.recovery.mark_healthy(now_ms);
                self.last_success_tick = Some(now_ms);
                if self.last_error_code.is_some() {
                    tracing::info!(
                        event = "MOW-MEDIA-104",
                        error_code = "MOW-MEDIA-104",
                        result = "worker_recovered",
                        "SMTC worker 已恢复健康"
                    );
                }
                self.log_diagnostic_recovery();
                self.last_error_code = None;
                self.last_error = None;
                self.apply_sessions(response);
            }
            Ok((response, _)) => {
                if let Some(worker) = self.worker.as_mut() {
                    worker.mark_ready();
                }
                let message = response.error.unwrap_or_else(|| "unknown".into());
                self.last_error_code = Some("MOW-MEDIA-104");
                self.last_error = Some(format!("worker_sessions_error: {message}"));
                if self.gate.should_report("worker_sessions_error", Instant::now()) {
                    tracing::warn!(
                        event = "MOW-MEDIA-104",
                        error_code = "MOW-MEDIA-104",
                        result = "worker_sessions_error",
                        error = %message,
                        "SMTC worker 读取会话失败"
                    );
                }
            }
            Err(error) => {
                let reason = error.reason();
                let detail = match error {
                    RequestError::Disconnected(message) | RequestError::Protocol(message) => message,
                    RequestError::Timeout => "request timed out".into(),
                };
                self.last_error = Some(format!("{reason}: {detail}"));
                tracing::warn!(
                    event = "MOW-MEDIA-104",
                    error_code = "MOW-MEDIA-104",
                    result = reason,
                    error = %detail,
                    "SMTC worker 会话请求失败，重置工作进程"
                );
                self.reset_worker(reason);
            }
        }
    }

    fn log_diagnostic_recovery(&mut self) {
        let mut recovered = false;
        for stage in [
            "worker_sessions_error",
            "worker_artwork_error",
            "worker_apartment_failed",
            "worker_manager_failed",
            "worker_artwork_failed",
            "smtc_capture_race_fallback_cached",
            "worker_diagnostic",
        ] {
            recovered |= self.gate.take_recovery(stage);
        }
        if recovered {
            tracing::info!(
                event = "MOW-MEDIA-104",
                error_code = "MOW-MEDIA-104",
                result = "diagnostic_recovered",
                "SMTC 诊断阶段已恢复"
            );
        }
    }

    fn apply_sessions(&mut self, response: WorkerResponse) {
        let WorkerResponse {
            sessions, focused_key, ..
        } = response;
        // 原始候选（全部当前会话）用于快照/UI 展示；白名单过滤与自动选择由
        // `Directory` 负责（AF `crates/af-media/src/lib.rs` 的通用策略）。
        let candidates: Vec<SourceCandidate> = sessions.iter().map(source_candidate_from_wire).collect();
        self.observation_sequence = self.observation_sequence.wrapping_add(1).max(1);
        let selection = observe_directory(
            &mut self.directory,
            &self.policy,
            self.observation_sequence,
            clock_ms(),
            &sessions,
            focused_key,
        );
        let selected = selection
            .key
            .as_deref()
            .and_then(|key| sessions.iter().find(|session| session.key == key));
        let Some(session) = selected else {
            self.set_target(None);
            self.last_artwork_target = None;
            self.next_artwork_at = None;
            self.publish_snapshot(snapshot_from_wire(None, candidates, None, false, None));
            return;
        };
        let key = ArtworkKey::new(&session.title, &session.artist, &session.album);
        let epoch = self.worker.as_ref().map_or(self.worker_epoch, |worker| worker.epoch);
        let target = Target {
            key: session.key.clone(),
            generation: session.generation,
            epoch,
        };
        let target_changed =
            self.last_artwork_target.as_ref() != Some(&(session.key.clone(), session.generation, epoch));
        let retry_due = self.next_artwork_at.is_some_and(|at| Instant::now() >= at);
        let mut fetched = None;
        if session.artwork_available && !key.is_empty() && (target_changed || retry_due) {
            match self.request_artwork(&session.key, session.generation) {
                ArtworkOutcome::Bytes(bytes) => {
                    self.last_artwork_target = Some((session.key.clone(), session.generation, epoch));
                    self.next_artwork_at = None;
                    fetched = Some(bytes);
                }
                ArtworkOutcome::Rejected(message) => {
                    self.last_error_code = Some("MOW-MEDIA-104");
                    self.last_error = Some(format!("worker_artwork_error: {message}"));
                    if self.gate.should_report("worker_artwork_error", Instant::now()) {
                        tracing::warn!(
                            event = "MOW-MEDIA-104",
                            error_code = "MOW-MEDIA-104",
                            result = "worker_artwork_error",
                            error = %message,
                            "SMTC worker 读取封面失败"
                        );
                    }
                    if message.starts_with("stale:") {
                        self.last_artwork_target = None;
                        self.next_artwork_at = Some(Instant::now() + Duration::from_millis(100));
                        self.next_refresh = Instant::now();
                    } else {
                        self.next_artwork_at = Some(Instant::now() + Duration::from_millis(200));
                    }
                }
                ArtworkOutcome::Fault(error) => {
                    let reason = error.reason();
                    let detail = match error {
                        RequestError::Disconnected(message) | RequestError::Protocol(message) => message,
                        RequestError::Timeout => "artwork request timed out".into(),
                    };
                    self.last_error = Some(format!("{reason}: {detail}"));
                    tracing::warn!(
                        event = "MOW-MEDIA-104",
                        error_code = "MOW-MEDIA-104",
                        result = reason,
                        error = %detail,
                        "SMTC worker 封面请求失败，重置工作进程"
                    );
                    self.reset_worker(reason);
                    return;
                }
            }
        }
        let artwork = if key.is_empty() {
            None
        } else {
            self.tracker
                .resolve_artwork(&key, &session.album, &session.title, fetched.as_deref())
        };
        if fetched.is_some() {
            self.next_artwork_at = self.tracker.retry_interval().map(|interval| Instant::now() + interval);
        }
        let snapshot = snapshot_from_wire(Some(session), candidates, selection.key, selection.manual, artwork);
        self.set_target(Some(target));
        self.publish_snapshot(snapshot);
    }

    fn request_artwork(&mut self, key: &str, generation: u64) -> ArtworkOutcome {
        let Some(worker) = self.worker.as_mut() else {
            return ArtworkOutcome::Fault(RequestError::Disconnected("SMTC worker is not running".into()));
        };
        if worker.poll_exited() {
            return ArtworkOutcome::Fault(RequestError::Disconnected("SMTC worker is not running".into()));
        }
        let timeout = worker.request_timeout(ARTWORK_TIMEOUT);
        let gate = &mut self.gate;
        match worker.request(
            WorkerRequest::Artwork {
                key: key.to_owned(),
                generation,
            },
            timeout,
            gate,
        ) {
            Ok((response, binary)) if response.ok => {
                let valid = binary.filter(|bytes| !bytes.is_empty() && bytes.len() <= MAX_ARTWORK_BYTES);
                match valid {
                    Some(bytes) => ArtworkOutcome::Bytes(bytes),
                    None => ArtworkOutcome::Rejected("SMTC artwork bytes missing or exceed 512 KiB".into()),
                }
            }
            Ok((response, _)) => {
                ArtworkOutcome::Rejected(response.error.unwrap_or_else(|| "unknown artwork error".into()))
            }
            Err(error) => ArtworkOutcome::Fault(error),
        }
    }

    fn set_target(&self, value: Option<Target>) {
        if let Ok(mut slot) = self.target.lock() {
            *slot = value;
        }
    }

    fn publish_snapshot(&self, snapshot: MediaSnapshot) {
        if let Ok(mut slot) = self.latest.lock() {
            *slot = Some(snapshot);
        }
    }

    fn publish_health(&self) {
        let alive = self.worker.as_ref().is_some_and(|worker| !worker.exited);
        let pid = self.worker.as_ref().map(|worker| worker.pid);
        let health = WorkerHealth {
            alive,
            pid,
            epoch: self.worker_epoch,
            restarts: self.restarts,
            consecutive_failures: self.recovery.consecutive_failures(),
            failures_in_window: self.recovery.failures_in_window(),
            circuit_open: self.recovery.is_circuit_open(),
            last_error_code: self.last_error_code,
            last_error: self.last_error.clone(),
            last_success_tick: self.last_success_tick,
        };
        if let Ok(mut slot) = self.health.lock() {
            *slot = health;
        }
    }

    fn shutdown_worker(&mut self) {
        let Some(mut worker) = self.worker.take() else {
            self.set_target(None);
            return;
        };
        let gate = &mut self.gate;
        let _ = worker.request(WorkerRequest::Stop, STOP_TIMEOUT, gate);
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if worker.poll_exited() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // RunningWorker::drop 会在子进程未退出时 kill/wait，并回收读帧线程。
        drop(worker);
        self.set_target(None);
    }
}

fn normalized_source(source_id: &str) -> String {
    let normalized = crate::smtc::source_id(source_id);
    if normalized.is_empty() {
        "unknown".to_owned()
    } else {
        normalized
    }
}

/// 把一次 `GetSessions` 响应喂给多会话目录并返回最新选择（S6）。
///
/// 观测被拒绝（时钟回退 / 空来源等）时记一条结构化警告并沿用目录已有选择。
fn observe_directory(
    directory: &mut Directory,
    policy: &Policy,
    sequence: u64,
    now_ms: u64,
    sessions: &[WireSession],
    focused_key: Option<String>,
) -> crate::directory::Selection {
    let observed: Vec<Candidate> = sessions
        .iter()
        .map(|session| Candidate {
            key: session.key.clone(),
            source_id: normalized_source(&session.source_id),
            playing: matches!(session.state, WirePlaybackState::Playing),
            recovering: session.recovering,
        })
        .collect();
    let observation = Observation {
        sequence,
        now_ms,
        focused_key,
        candidates: observed,
    };
    if let Err(error) = directory.observe(observation, policy.clone()) {
        tracing::warn!(
            event = "MOW-MEDIA-104",
            error_code = "MOW-MEDIA-104",
            result = "directory_rejected",
            error,
            "SMTC 来源目录观测被拒绝"
        );
    }
    directory.selection()
}

fn source_candidate_from_wire(session: &WireSession) -> SourceCandidate {
    SourceCandidate {
        key: session.key.clone(),
        source_id: normalized_source(&session.source_id),
        source_app_id: session.source_app_id.clone(),
        title: session.title.clone(),
        artist: session.artist.clone(),
        playing: matches!(session.state, WirePlaybackState::Playing),
        recovering: session.recovering,
    }
}

fn snapshot_from_wire(
    session: Option<&WireSession>,
    candidates: Vec<SourceCandidate>,
    selection_key: Option<String>,
    selection_manual: bool,
    artwork: Option<crate::snapshot::Artwork>,
) -> MediaSnapshot {
    let Some(session) = session else {
        return MediaSnapshot {
            candidates,
            selection_key: None,
            selection_manual: false,
            ..MediaSnapshot::default()
        };
    };
    MediaSnapshot {
        has_session: true,
        state: match session.state {
            WirePlaybackState::Closed => PlaybackState::Closed,
            WirePlaybackState::Paused => PlaybackState::Paused,
            WirePlaybackState::Playing => PlaybackState::Playing,
        },
        title: session.title.clone(),
        artist: session.artist.clone(),
        album: session.album.clone(),
        source_app_id: session.source_app_id.clone(),
        candidates,
        selection_key,
        selection_manual,
        caps: Capabilities {
            can_play: session.caps.can_play,
            can_pause: session.caps.can_pause,
            can_previous: session.caps.can_previous,
            can_next: session.caps.can_next,
        },
        timeline: Timeline {
            position: Duration::from_millis(session.timeline.position_ms),
            duration: Duration::from_millis(session.timeline.duration_ms),
            captured_at: Some(Instant::now()),
            update_age: clamp_update_age(session.timeline.update_age_ms),
            updated_year: session.timeline.updated_year,
        },
        artwork,
        generation: session.generation,
    }
}

fn clock_ms() -> u64 {
    clock::now().as_millis().min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_start_timeout_relaxes_first_request_and_restores_steady_timeout() {
        assert_eq!(effective_request_timeout(false, REFRESH_TIMEOUT), COLD_START_TIMEOUT);
        assert_eq!(effective_request_timeout(false, ARTWORK_TIMEOUT), COLD_START_TIMEOUT);
        assert_eq!(effective_request_timeout(false, COMMAND_TIMEOUT), COLD_START_TIMEOUT);
        assert_eq!(effective_request_timeout(true, REFRESH_TIMEOUT), REFRESH_TIMEOUT);
        assert_eq!(effective_request_timeout(true, ARTWORK_TIMEOUT), ARTWORK_TIMEOUT);
        assert_eq!(effective_request_timeout(true, COMMAND_TIMEOUT), COMMAND_TIMEOUT);
        assert_eq!(
            effective_request_timeout(false, Duration::from_secs(5)),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn pipe_names_are_unique_and_scoped_to_current_pid() {
        let first = new_pipe_name();
        let second = new_pipe_name();
        let prefix = format!(r"\\.\pipe\Meowody.Smtc.{}.", std::process::id());
        assert!(first.starts_with(&prefix), "{first}");
        assert!(second.starts_with(&prefix), "{second}");
        assert_ne!(first, second);
    }

    #[test]
    fn diagnostic_stages_are_mapped_to_static_keys() {
        assert_eq!(diagnostic_stage("worker_apartment_failed"), "worker_apartment_failed");
        assert_eq!(diagnostic_stage("unknown-stage"), "worker_diagnostic");
    }

    /// 崩溃注入（逻辑级）：连续 5 次 worker 异常退出触发熔断，半开健康探测可闭合。
    #[test]
    fn crash_injection_opens_circuit_and_half_open_recovers() {
        let latest = Arc::new(Mutex::new(None));
        let health = Arc::new(Mutex::new(WorkerHealth::default()));
        let target = Arc::new(Mutex::new(None));
        let policy = Arc::new(Mutex::new(Policy::default()));
        let mut supervisor = Supervisor::new(Arc::clone(&latest), Arc::clone(&health), Arc::clone(&target), policy);

        for step in 0..4u64 {
            supervisor.record_failure(1_000 + step * 1_000, "worker_exited");
            assert!(!supervisor.recovery.is_circuit_open(), "step {step} 不应提前熔断");
            supervisor.publish_health();
            let current = health.lock().unwrap().clone();
            assert_eq!(current.last_error_code, Some("MOW-MEDIA-104"));
            assert_eq!(current.consecutive_failures, (step + 1) as usize);
        }
        supervisor.record_failure(5_000, "worker_exited");
        supervisor.publish_health();
        let opened = health.lock().unwrap().clone();
        assert!(supervisor.recovery.is_circuit_open());
        assert!(opened.circuit_open);
        assert_eq!(opened.failures_in_window, 5);
        assert_eq!(opened.last_error_code, Some("MOW-MEDIA-105"));
        assert_eq!(opened.last_error.as_deref(), Some("circuit_open: worker_exited"));
        assert!(!supervisor.recovery.can_probe_restart(5_000 + 29_999));
        assert!(supervisor.recovery.can_probe_restart(5_000 + 30_000));

        supervisor.recovery.mark_healthy(35_000);
        supervisor.publish_health();
        let recovered = health.lock().unwrap().clone();
        assert!(!recovered.circuit_open);
        assert!(!supervisor.recovery.is_circuit_open());
    }

    #[test]
    fn snapshot_from_wire_preserves_core_fields_and_caps_update_age() {
        let session = WireSession {
            key: "smtc-1".into(),
            source_app_id: "CloudMusic.exe".into(),
            source_id: "cloudmusic".into(),
            generation: 7,
            state: WirePlaybackState::Playing,
            title: "晴天".into(),
            artist: "周杰伦".into(),
            album: "叶惠美".into(),
            caps: crate::smtc_protocol::WireCapabilities {
                can_play: true,
                can_pause: true,
                can_previous: true,
                can_next: true,
            },
            timeline: crate::smtc_protocol::WireTimeline {
                position_ms: 10_000,
                duration_ms: 200_000,
                updated_year: Some(2026),
                update_age_ms: Some(600_000),
            },
            artwork_available: false,
            recovering: false,
        };
        let candidates = vec![source_candidate_from_wire(&session)];
        let snapshot = snapshot_from_wire(Some(&session), candidates, Some("smtc-1".into()), false, None);
        assert!(snapshot.has_session);
        assert_eq!(snapshot.source_app_id, "CloudMusic.exe");
        assert_eq!(snapshot.generation, 7);
        assert_eq!(snapshot.timeline.update_age, Some(Duration::from_secs(15)));
        assert_eq!(snapshot.timeline.duration, Duration::from_secs(200));
        assert_eq!(snapshot.state, PlaybackState::Playing);
        assert_eq!(snapshot.selection_key.as_deref(), Some("smtc-1"));
        assert_eq!(snapshot.candidates.len(), 1);
        assert_eq!(snapshot.candidates[0].source_id, "cloudmusic");
        assert!(snapshot.candidates[0].playing);
    }

    #[test]
    fn snapshot_without_selection_still_exposes_candidates() {
        let session = WireSession {
            key: "smtc-2".into(),
            source_app_id: "Spotify.exe".into(),
            source_id: "spotify".into(),
            generation: 3,
            state: WirePlaybackState::Paused,
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            caps: crate::smtc_protocol::WireCapabilities::default(),
            timeline: crate::smtc_protocol::WireTimeline::default(),
            artwork_available: false,
            recovering: true,
        };
        let snapshot = snapshot_from_wire(None, vec![source_candidate_from_wire(&session)], None, false, None);
        assert!(!snapshot.has_session);
        assert_eq!(snapshot.selection_key, None);
        assert_eq!(snapshot.candidates.len(), 1);
        assert_eq!(snapshot.candidates[0].key, "smtc-2");
        assert!(snapshot.candidates[0].recovering);
        assert!(!snapshot.candidates[0].playing);
        assert_eq!(normalized_source("  "), "unknown");
    }

    fn wire_session(key: &str, source_id: &str, app_id: &str, state: WirePlaybackState) -> WireSession {
        WireSession {
            key: key.into(),
            source_app_id: app_id.into(),
            source_id: source_id.into(),
            generation: 1,
            state,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            caps: crate::smtc_protocol::WireCapabilities::default(),
            timeline: crate::smtc_protocol::WireTimeline::default(),
            artwork_available: false,
            recovering: false,
        }
    }

    /// 多应用切换 / 手选来源 / 偏好应用 / 白名单在客户端目录上的回归（S6 §6.4）。
    #[test]
    fn multi_session_directory_switches_sources_and_applies_policy() {
        let latest = Arc::new(Mutex::new(None));
        let health = Arc::new(Mutex::new(WorkerHealth::default()));
        let target = Arc::new(Mutex::new(None));
        let policy_slot = Arc::new(Mutex::new(Policy::default()));
        let mut supervisor = Supervisor::new(
            Arc::clone(&latest),
            Arc::clone(&health),
            Arc::clone(&target),
            policy_slot,
        );
        let sessions = vec![
            wire_session("smtc-1", "cloudmusic", "CloudMusic.exe", WirePlaybackState::Paused),
            wire_session("smtc-2", "spotify", "Spotify.exe", WirePlaybackState::Playing),
        ];
        let apply = |supervisor: &mut Supervisor, sessions: Vec<WireSession>| {
            supervisor.apply_sessions(WorkerResponse {
                ok: true,
                protocol_version: PROTOCOL_VERSION,
                sessions,
                focused_key: Some("smtc-1".into()),
                ..Default::default()
            });
            latest.lock().unwrap().clone().expect("snapshot published")
        };

        // 自动：优先正在播放的 spotify，即使焦点在 cloudmusic。
        let snapshot = apply(&mut supervisor, sessions.clone());
        assert!(snapshot.has_session);
        assert_eq!(
            snapshot.selection_key.as_deref(),
            Some("smtc-2"),
            "自动优先正在播放的来源"
        );
        assert_eq!(snapshot.source_app_id, "Spotify.exe");
        assert!(!snapshot.selection_manual);
        assert_eq!(snapshot.candidates.len(), 2, "快照携带全部候选来源");
        assert_eq!(target.lock().unwrap().as_ref().map(|t| t.key.as_str()), Some("smtc-2"));

        // 手选 cloudmusic（暂停中）：手选保持，不被自动策略立即覆盖。
        assert!(supervisor.directory.select("smtc-1"));
        let snapshot = apply(&mut supervisor, sessions.clone());
        assert_eq!(snapshot.selection_key.as_deref(), Some("smtc-1"));
        assert_eq!(snapshot.source_app_id, "CloudMusic.exe");
        assert!(snapshot.selection_manual, "手选态随快照暴露给来源菜单");
        assert_eq!(target.lock().unwrap().as_ref().map(|t| t.key.as_str()), Some("smtc-1"));

        // 偏好应用 spotify：策略变化清除手选并自动切到偏好来源。
        supervisor.policy = Policy {
            selection: crate::directory::SelectionMode::PreferredApplication {
                source_id: "spotify".into(),
            },
            allowed_sources: None,
        };
        let snapshot = apply(&mut supervisor, sessions.clone());
        assert_eq!(snapshot.selection_key.as_deref(), Some("smtc-2"));
        assert!(!snapshot.selection_manual);

        // 白名单只允许 cloudmusic：自动策略下只选 cloudmusic（另一个仍在候选列表里供菜单重新勾选）。
        supervisor.policy = Policy {
            selection: crate::directory::SelectionMode::Automatic,
            allowed_sources: Some(vec!["cloudmusic".into()]),
        };
        let snapshot = apply(&mut supervisor, sessions.clone());
        assert_eq!(snapshot.selection_key.as_deref(), Some("smtc-1"));
        assert_eq!(snapshot.candidates.len(), 2);

        // 白名单为空列表（禁止全部来源）：无选中，但仍保留候选列表。
        supervisor.policy = Policy {
            selection: crate::directory::SelectionMode::Automatic,
            allowed_sources: Some(Vec::new()),
        };
        let snapshot = apply(&mut supervisor, sessions);
        assert!(!snapshot.has_session);
        assert_eq!(snapshot.selection_key, None);
        assert_eq!(snapshot.candidates.len(), 2);
        assert!(target.lock().unwrap().is_none());
    }
}
