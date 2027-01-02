// SPDX-License-Identifier: GPL-3.0-only
//! 端到端冒烟：真实 `meowody.exe --smtc-worker` 子进程 + 安全命名管道。
//!
//! 覆盖 S2「启动→连管道→取会话→Stop」与 S4 generation 校验（错误目标必须被拒）。

#![cfg(windows)]

use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use meowody_media::smtc_ipc::{
    check_peer, create_bounded_server, current_logon_sid, read_frame_pipe, write_frame_timeout,
};
use meowody_media::smtc_protocol::{
    Frame, MediaActionWire, PARENT_PID_ARG, PIPE_ARG, PROTOCOL_VERSION, WORKER_ARG, WorkerRequest, WorkerResponse,
    decode_response, encode_request,
};

struct ChildGuard(Child);

impl ChildGuard {
    fn id(&self) -> u32 {
        self.0.id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.0.try_wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn unique_pipe_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(r"\\.\pipe\Meowody.SmtcSmoke.{}.{}", std::process::id(), nanos)
}

fn request(
    server: &meowody_media::smtc_ipc::Pipe,
    frames: &Receiver<std::io::Result<Frame>>,
    request_id: u32,
    request: WorkerRequest,
) -> (WorkerResponse, Option<Vec<u8>>) {
    let frame = encode_request(request_id, &request).expect("encode request");
    write_frame_timeout(server, &frame, Duration::from_secs(2)).expect("write request");
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "等待 request {request_id} 响应超时");
        let incoming = frames
            .recv_timeout(remaining)
            .expect("worker closed pipe before response");
        let frame = incoming.expect("read frame");
        match frame.kind {
            meowody_media::smtc_protocol::FrameKind::Event => continue,
            meowody_media::smtc_protocol::FrameKind::Response if frame.request_id == request_id => {
                let response = decode_response(&frame).expect("decode response");
                return (response, frame.binary);
            }
            meowody_media::smtc_protocol::FrameKind::Response => continue,
            meowody_media::smtc_protocol::FrameKind::Request => panic!("worker must not send requests"),
        }
    }
}

#[test]
fn worker_connects_get_sessions_rejects_stale_generation_and_stops() {
    let sid = current_logon_sid().expect("current logon sid");
    let name = unique_pipe_name();
    let server = create_bounded_server(&name, &sid, true, 2).expect("create secure server");

    let exe = env!("CARGO_BIN_EXE_meowody");
    let child = Command::new(exe)
        .arg(WORKER_ARG)
        .arg(PIPE_ARG)
        .arg(&name)
        .arg(PARENT_PID_ARG)
        .arg(std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn meowody --smtc-worker");
    let mut child = ChildGuard(child);

    server.connect(Duration::from_secs(5)).expect("worker connects");
    let peer_pid = check_peer(&server, &sid, false).expect("verify worker peer");
    assert_eq!(peer_pid, child.id(), "管道客户端必须是本次启动的 --smtc-worker 子进程");

    let reader_pipe = server.try_clone().expect("clone pipe for reader");
    let (frame_tx, frame_rx) = mpsc::channel();
    let reader_thread = thread::spawn(move || {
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
    });

    // 0) S6 协议版本协商：Hello 必须回报当前协议版本。
    let (hello, _) = request(
        &server,
        &frame_rx,
        100,
        WorkerRequest::Hello {
            version: PROTOCOL_VERSION,
        },
    );
    assert!(hello.ok, "Hello response ok: {:?}", hello.error);
    assert_eq!(hello.protocol_version, PROTOCOL_VERSION);

    // 1) 取会话：SMTC 管理器在登录早期可能尚不可用；只要协议响应完整即可，
    //    若可用则结构必须合法（S6：通用多会话目录，最多 64 个会话）。
    let (sessions, _) = request(&server, &frame_rx, 1, WorkerRequest::GetSessions);
    if sessions.ok {
        assert!(sessions.sessions.len() <= 64, "目录最多 64 个会话");
        if let Some(focused) = &sessions.focused_key {
            assert!(
                sessions.sessions.iter().any(|session| &session.key == focused),
                "focused_key 必须指向目录中的会话"
            );
        }
        for session in &sessions.sessions {
            assert!(!session.key.is_empty());
            assert!(session.generation > 0);
            assert_eq!(
                session.source_id,
                meowody_media::smtc::source_id(&session.source_app_id)
            );
        }
    } else {
        let error = sessions.error.unwrap_or_default();
        assert!(
            error.contains("SMTC") || error.contains("manager") || error.contains("timeout") || error.contains("超时"),
            "unexpected worker error: {error}"
        );
    }

    // 2) Control 的过期 key/generation 必须被拒绝（不会误控新会话）。
    let (control, _) = request(
        &server,
        &frame_rx,
        2,
        WorkerRequest::Control {
            key: "does-not-exist".into(),
            generation: u64::MAX,
            operation: MediaActionWire::Play,
        },
    );
    assert!(!control.ok);
    assert!(
        control.error.as_deref().is_some_and(|e| e.starts_with("stale:")),
        "stale control must be rejected: {:?}",
        control.error
    );

    // 3) Artwork 同样做 generation 校验。
    let (artwork, binary) = request(
        &server,
        &frame_rx,
        3,
        WorkerRequest::Artwork {
            key: "does-not-exist".into(),
            generation: u64::MAX,
        },
    );
    assert!(!artwork.ok);
    assert!(binary.is_none());
    assert!(
        artwork.error.as_deref().is_some_and(|e| e.starts_with("stale:")),
        "stale artwork must be rejected: {:?}",
        artwork.error
    );

    // 4) Stop 优雅退出：子进程必须在合理时间内自行结束（不是被 Drop kill）。
    let (stop, _) = request(&server, &frame_rx, 4, WorkerRequest::Stop);
    assert!(stop.ok, "Stop response ok: {:?}", stop.error);
    drop(server);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut status = None;
    while Instant::now() < deadline {
        status = child.try_wait().expect("try_wait worker");
        if status.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let status = status.expect("--smtc-worker 收到 Stop 后应自行退出");
    assert_eq!(status.code(), Some(0), "Stop 后退出码应为 0");
    let _ = reader_thread.join();
}
