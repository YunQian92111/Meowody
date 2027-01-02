// SPDX-License-Identifier: GPL-3.0-only
//! SMTC 独立工作进程与主进程之间的命名管道二进制帧协议（纯 `std` 同步实现）。
//!
//! 改编自 af-desktop/AF-Desktop commit 4551aff
//! （`apps/af-runtime/src/smtc_protocol.rs`），版权归 AmorFate 及贡献者，
//! 依 GPL-3.0-only 许可使用。
//!
//! 改动：
//! - `tokio` 异步 I/O 改为 `std::io::{Read, Write}` 同步帧编解码（不引入 tokio）；
//! - 会话载荷改为本 crate 的 [`WireSession`]（含 `generation`、能力与时间线），
//!   动作枚举限定为 [`MediaActionWire`]（不含 Stop/CycleRepeat/多会话）；
//! - 所有 JSON 结构体/枚举启用 `deny_unknown_fields`；事件新增 `Diagnostic`。
//!
//! # 帧格式
//!
//! 13 字节小端头 `kind(1) + request_id(4) + header_len(4) + binary_len(4)`，
//! 后接 UTF-8 JSON header 与可选二进制载荷（封面原始字节）。

use std::ffi::OsString;
use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

/// 子进程命令行开关：`meowody.exe --smtc-worker --pipe <name> --parent-pid <pid>`。
pub const WORKER_ARG: &str = "--smtc-worker";
/// 管道名参数（值为 `\\.\pipe\...` 完整路径，或裸管道名）。
pub const PIPE_ARG: &str = "--pipe";
/// 父进程 PID 参数。
pub const PARENT_PID_ARG: &str = "--parent-pid";
/// JSON header 上限（256 KiB）。
pub const MAX_HEADER_BYTES: usize = 256 * 1024;
/// 单帧二进制载荷上限（4 MiB）。
pub const MAX_BINARY_BYTES: usize = 4 * 1024 * 1024;
/// 原始封面字节上限（512 KiB）。
pub const MAX_ARTWORK_BYTES: usize = 512 * 1024;
/// 固定帧头长度：`kind(1) + request_id(4) + header_len(4) + binary_len(4)`。
pub const FRAME_HEADER_LEN: usize = 13;
/// 协议版本号（S6 §6.5）。帧头格式与限额保持不变；版本通过 `Hello` 请求与
/// `WorkerResponse.protocol_version` 交换，下轮可在不破坏 13B 帧头的前提下
/// 增量扩展命令（例如按 `session_key` 切换/过滤/刷新目录）。
pub const PROTOCOL_VERSION: u16 = 1;

/// 帧类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum FrameKind {
    Request = 1,
    Response = 2,
    Event = 3,
}

impl FrameKind {
    fn from_byte(byte: u8) -> io::Result<Self> {
        match byte {
            1 => Ok(Self::Request),
            2 => Ok(Self::Response),
            3 => Ok(Self::Event),
            _ => Err(invalid_data(format!(
                "unsupported SMTC frame kind: {byte} (protocol v{PROTOCOL_VERSION}; supported kinds: 1=request, 2=response, 3=event)"
            ))),
        }
    }
}

/// 一帧：13 字节头解析后的 `kind` / `request_id` + JSON header + 可选二进制。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Frame {
    pub kind: FrameKind,
    pub request_id: u32,
    pub header: Vec<u8>,
    pub binary: Option<Vec<u8>>,
}

/// 主进程 → 子进程的请求。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerRequest {
    /// 版本协商/连通性探测；`version` 是调用方期望的协议版本。
    Hello {
        version: u16,
    },
    GetSessions,
    Artwork {
        key: String,
        generation: u64,
    },
    Control {
        key: String,
        generation: u64,
        operation: MediaActionWire,
    },
    Stop,
}

/// 允许跨进程下发的媒体动作（不含 Stop/CycleRepeat，不做多会话广播）。
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum MediaActionWire {
    Play,
    Pause,
    Toggle,
    Previous,
    Next,
}

/// 子进程 → 主进程的响应。
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerResponse {
    pub ok: bool,
    /// 对端协议版本；缺省视为 v1，保证旧载荷仍可解码。
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u16,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub sessions: Vec<WireSession>,
    #[serde(default)]
    pub focused_key: Option<String>,
    #[serde(default)]
    pub artwork_content_type: Option<String>,
}

/// 子进程 → 主进程的异步事件。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerEvent {
    SessionsDirty,
    Diagnostic { stage: String, message: String },
}

fn default_protocol_version() -> u16 {
    PROTOCOL_VERSION
}

/// 单个 SMTC 会话的跨进程表示。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireSession {
    pub key: String,
    pub source_app_id: String,
    pub source_id: String,
    pub generation: u64,
    pub state: WirePlaybackState,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub caps: WireCapabilities,
    pub timeline: WireTimeline,
    pub artwork_available: bool,
    /// 本轮元数据读取是否处于恢复中（失败/刚出现时为 true）。
    #[serde(default)]
    pub recovering: bool,
}

/// 播放状态。
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum WirePlaybackState {
    Closed,
    Paused,
    Playing,
}

/// 会话可用的媒体控制能力。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireCapabilities {
    pub can_play: bool,
    pub can_pause: bool,
    pub can_previous: bool,
    pub can_next: bool,
}

/// 时间线快照。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireTimeline {
    pub position_ms: u64,
    pub duration_ms: u64,
    pub updated_year: Option<u16>,
    pub update_age_ms: Option<u64>,
}

/// 把一帧编码为完整字节序列（13 字节头 + header + binary），并校验限额。
pub fn encode_frame(frame: &Frame) -> io::Result<Vec<u8>> {
    let header_len = frame.header.len();
    if header_len > MAX_HEADER_BYTES {
        return Err(invalid_data(format!("SMTC frame header exceeds limit: {header_len}")));
    }
    let binary = frame.binary.as_deref().unwrap_or(&[]);
    let binary_len = binary.len();
    if binary_len > MAX_BINARY_BYTES {
        return Err(invalid_data(format!("SMTC frame binary exceeds limit: {binary_len}")));
    }
    let header_len_u32 = u32::try_from(header_len).map_err(invalid_data)?;
    let binary_len_u32 = u32::try_from(binary_len).map_err(invalid_data)?;

    let mut bytes = Vec::with_capacity(FRAME_HEADER_LEN + header_len + binary_len);
    let mut prefix = [0u8; FRAME_HEADER_LEN];
    prefix[0] = frame.kind as u8;
    prefix[1..5].copy_from_slice(&frame.request_id.to_le_bytes());
    prefix[5..9].copy_from_slice(&header_len_u32.to_le_bytes());
    prefix[9..13].copy_from_slice(&binary_len_u32.to_le_bytes());
    bytes.extend_from_slice(&prefix);
    bytes.extend_from_slice(&frame.header);
    bytes.extend_from_slice(binary);
    Ok(bytes)
}

/// 把一帧写入任意同步 writer（校验限额后写出并 flush）。
pub fn write_frame<W: Write>(writer: &mut W, frame: &Frame) -> io::Result<()> {
    let bytes = encode_frame(frame)?;
    writer.write_all(&bytes)?;
    writer.flush()
}

/// 从任意同步 reader 读取一帧。
///
/// 首字节即 EOF（或 `read` 直接返回 `UnexpectedEof`）返回 `Ok(None)`；头部/载荷
/// 被截断返回 `UnexpectedEof`；超限或未知 `kind` 返回 `InvalidData`。
pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<Option<Frame>> {
    let mut kind_byte = [0u8; 1];
    loop {
        match reader.read(&mut kind_byte) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    let kind = FrameKind::from_byte(kind_byte[0])?;

    let mut rest = [0u8; FRAME_HEADER_LEN - 1];
    reader.read_exact(&mut rest)?;
    let request_id = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
    let header_len = u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize;
    let binary_len = u32::from_le_bytes([rest[8], rest[9], rest[10], rest[11]]) as usize;

    if header_len > MAX_HEADER_BYTES {
        return Err(invalid_data(format!("SMTC frame header exceeds limit: {header_len}")));
    }
    if binary_len > MAX_BINARY_BYTES {
        return Err(invalid_data(format!("SMTC frame binary exceeds limit: {binary_len}")));
    }

    let mut header = vec![0u8; header_len];
    if header_len > 0 {
        reader.read_exact(&mut header)?;
    }
    let binary = if binary_len > 0 {
        let mut bytes = vec![0u8; binary_len];
        reader.read_exact(&mut bytes)?;
        Some(bytes)
    } else {
        None
    };

    Ok(Some(Frame {
        kind,
        request_id,
        header,
        binary,
    }))
}

/// 把请求编码为 `Request` 帧。
pub fn encode_request(request_id: u32, request: &WorkerRequest) -> io::Result<Frame> {
    encode_json_frame(FrameKind::Request, request_id, request, None)
}

/// 解码 `Request` 帧；未知字段（含无字段变体上的多余键）与未知操作均拒绝。
pub fn decode_request(frame: &Frame) -> io::Result<WorkerRequest> {
    check_unit_variant_has_no_extra_fields(&frame.header, "op", &["get_sessions", "stop"])?;
    decode_json_frame(FrameKind::Request, frame)
}

/// 把响应（及可选二进制载荷）编码为 `Response` 帧。
pub fn encode_response(request_id: u32, response: &WorkerResponse, binary: Option<Vec<u8>>) -> io::Result<Frame> {
    encode_json_frame(FrameKind::Response, request_id, response, binary)
}

/// 解码 `Response` 帧。
pub fn decode_response(frame: &Frame) -> io::Result<WorkerResponse> {
    decode_json_frame(FrameKind::Response, frame)
}

/// 把事件编码为 `Event` 帧（`request_id` 固定为 0）。
pub fn encode_event(event: &WorkerEvent) -> io::Result<Frame> {
    encode_json_frame(FrameKind::Event, 0, event, None)
}

/// 解码 `Event` 帧；未知字段（含无字段变体上的多余键）与未知事件均拒绝。
pub fn decode_event(frame: &Frame) -> io::Result<WorkerEvent> {
    check_unit_variant_has_no_extra_fields(&frame.header, "event", &["sessions_dirty"])?;
    decode_json_frame(FrameKind::Event, frame)
}

/// 解析 `--smtc-worker --pipe <name> --parent-pid <pid>`（允许两个选项交换顺序）。
///
/// 拒绝：缺少 `--smtc-worker` 或任一选项、选项重复、PID 为 0/非数字、管道名为空或
/// 以 `--` 开头、任何多余参数。
pub fn try_parse_worker_args(args: &[OsString]) -> Option<(String, u32)> {
    let [first, rest @ ..] = args else {
        return None;
    };
    if first != WORKER_ARG {
        return None;
    }

    let mut pipe = None;
    let mut parent_pid = None;
    let mut remaining = rest;
    while !remaining.is_empty() {
        remaining = match remaining {
            [flag, value, tail @ ..] if flag == PIPE_ARG && pipe.is_none() => {
                let text = value.to_str()?;
                if text.is_empty() || text.starts_with("--") {
                    return None;
                }
                pipe = Some(text.to_owned());
                tail
            }
            [flag, value, tail @ ..] if flag == PARENT_PID_ARG && parent_pid.is_none() => {
                let pid = value.to_str()?.parse::<u32>().ok()?;
                if pid == 0 {
                    return None;
                }
                parent_pid = Some(pid);
                tail
            }
            _ => return None,
        };
    }

    Some((pipe?, parent_pid?))
}

fn encode_json_frame<T: Serialize>(
    kind: FrameKind,
    request_id: u32,
    value: &T,
    binary: Option<Vec<u8>>,
) -> io::Result<Frame> {
    let header = serde_json::to_vec(value).map_err(invalid_data)?;
    if header.len() > MAX_HEADER_BYTES {
        return Err(invalid_data(format!(
            "SMTC frame header exceeds limit: {}",
            header.len()
        )));
    }
    if binary.as_deref().is_some_and(|b| b.len() > MAX_BINARY_BYTES) {
        return Err(invalid_data("SMTC frame binary exceeds limit"));
    }
    Ok(Frame {
        kind,
        request_id,
        header,
        binary,
    })
}

fn decode_json_frame<T: for<'de> Deserialize<'de>>(expected: FrameKind, frame: &Frame) -> io::Result<T> {
    if frame.kind != expected {
        return Err(invalid_data(format!(
            "unexpected SMTC frame kind: expected {expected:?}, got {:?}",
            frame.kind
        )));
    }
    serde_json::from_slice(&frame.header).map_err(invalid_data)
}

/// `serde` 的内部标签枚举对**无字段变体**（`GetSessions`/`Stop`/`SessionsDirty`）会忽略
/// 多余字段（`InternallyTaggedUnitVisitor` 直接吞掉剩余条目），因此在这里补一道
/// 严格校验：命中无字段变体时，JSON 对象只允许包含标签键本身。
fn check_unit_variant_has_no_extra_fields(header: &[u8], tag: &str, unit_variants: &[&str]) -> io::Result<()> {
    let Ok(serde_json::Value::Object(object)) = serde_json::from_slice::<serde_json::Value>(header) else {
        return Ok(());
    };
    let Some(variant) = object.get(tag).and_then(serde_json::Value::as_str) else {
        return Ok(());
    };
    if unit_variants.contains(&variant) && object.len() != 1 {
        return Err(invalid_data(format!(
            "unexpected fields in SMTC {tag} frame for {variant}"
        )));
    }
    Ok(())
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample_session() -> WireSession {
        WireSession {
            key: "smtc-1".into(),
            source_app_id: "Spotify.exe".into(),
            source_id: "spotify".into(),
            generation: 4,
            state: WirePlaybackState::Playing,
            title: "Title".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            caps: WireCapabilities {
                can_play: true,
                can_pause: true,
                can_previous: true,
                can_next: true,
            },
            timeline: WireTimeline {
                position_ms: 1_000,
                duration_ms: 180_000,
                updated_year: Some(2027),
                update_age_ms: Some(250),
            },
            artwork_available: true,
            recovering: false,
        }
    }

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().copied().map(OsString::from).collect()
    }

    #[test]
    fn frames_round_trip_with_request_response_event_and_raw_binary() {
        let mut buf = Vec::new();

        let req = encode_request(
            7,
            &WorkerRequest::Control {
                key: "smtc-1".into(),
                generation: 9,
                operation: MediaActionWire::Toggle,
            },
        )
        .unwrap();
        write_frame(&mut buf, &req).unwrap();

        let raw_png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0xff, 0x00];
        let resp = encode_response(
            7,
            &WorkerResponse {
                ok: true,
                sessions: vec![sample_session()],
                focused_key: Some("smtc-1".into()),
                artwork_content_type: Some("image/png".into()),
                ..Default::default()
            },
            Some(raw_png.clone()),
        )
        .unwrap();
        write_frame(&mut buf, &resp).unwrap();

        let event = encode_event(&WorkerEvent::SessionsDirty).unwrap();
        write_frame(&mut buf, &event).unwrap();

        let diagnostic = encode_event(&WorkerEvent::Diagnostic {
            stage: "worker.artwork".into(),
            message: "thumbnail stream closed early".into(),
        })
        .unwrap();
        write_frame(&mut buf, &diagnostic).unwrap();

        let mut reader = Cursor::new(buf);

        let read_req = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(read_req.kind, FrameKind::Request);
        assert_eq!(read_req.request_id, 7);
        assert!(read_req.binary.is_none());
        assert!(matches!(
            decode_request(&read_req).unwrap(),
            WorkerRequest::Control {
                key,
                generation: 9,
                operation: MediaActionWire::Toggle,
            } if key == "smtc-1"
        ));

        let read_resp = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(read_resp.kind, FrameKind::Response);
        assert_eq!(read_resp.request_id, 7);
        assert_eq!(read_resp.binary.as_deref(), Some(raw_png.as_slice()));
        let decoded_resp = decode_response(&read_resp).unwrap();
        assert!(decoded_resp.ok);
        assert_eq!(decoded_resp.artwork_content_type.as_deref(), Some("image/png"));
        assert_eq!(decoded_resp.focused_key.as_deref(), Some("smtc-1"));
        assert_eq!(decoded_resp.sessions, vec![sample_session()]);

        let read_event = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(read_event.kind, FrameKind::Event);
        assert_eq!(read_event.request_id, 0);
        assert!(matches!(decode_event(&read_event).unwrap(), WorkerEvent::SessionsDirty));

        let read_diagnostic = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(read_diagnostic.kind, FrameKind::Event);
        assert_eq!(read_diagnostic.request_id, 0);
        assert!(matches!(
            decode_event(&read_diagnostic).unwrap(),
            WorkerEvent::Diagnostic { stage, message }
                if stage == "worker.artwork" && message == "thumbnail stream closed early"
        ));

        assert!(read_frame(&mut reader).unwrap().is_none());
    }

    #[test]
    fn all_requests_actions_and_states_round_trip_with_snake_case_tags() {
        let requests = [
            (WorkerRequest::GetSessions, r#""op":"get_sessions""#),
            (
                WorkerRequest::Artwork {
                    key: "k".into(),
                    generation: 2,
                },
                r#""op":"artwork""#,
            ),
            (
                WorkerRequest::Control {
                    key: "k".into(),
                    generation: 3,
                    operation: MediaActionWire::Toggle,
                },
                r#""op":"control""#,
            ),
            (WorkerRequest::Stop, r#""op":"stop""#),
        ];
        for (request, expected) in requests {
            let frame = encode_request(1, &request).unwrap();
            let header = String::from_utf8(frame.header.clone()).unwrap();
            assert!(header.contains(expected), "header={header}");
            let decoded = decode_request(&frame).unwrap();
            assert_eq!(
                serde_json::to_value(&decoded).unwrap(),
                serde_json::to_value(&request).unwrap()
            );
        }

        let actions = [
            (MediaActionWire::Play, "play"),
            (MediaActionWire::Pause, "pause"),
            (MediaActionWire::Toggle, "toggle"),
            (MediaActionWire::Previous, "previous"),
            (MediaActionWire::Next, "next"),
        ];
        for (action, wire) in actions {
            assert_eq!(serde_json::to_value(action).unwrap(), serde_json::json!(wire));
            let frame = encode_request(
                2,
                &WorkerRequest::Control {
                    key: "k".into(),
                    generation: 1,
                    operation: action,
                },
            )
            .unwrap();
            assert!(matches!(
                decode_request(&frame).unwrap(),
                WorkerRequest::Control { operation, .. } if operation == action
            ));
        }

        let states = [
            (WirePlaybackState::Closed, "closed"),
            (WirePlaybackState::Paused, "paused"),
            (WirePlaybackState::Playing, "playing"),
        ];
        for (state, wire) in states {
            assert_eq!(serde_json::to_value(state).unwrap(), serde_json::json!(wire));
        }

        let diagnostic = encode_event(&WorkerEvent::Diagnostic {
            stage: "s".into(),
            message: "m".into(),
        })
        .unwrap();
        let header = String::from_utf8(diagnostic.header.clone()).unwrap();
        assert!(header.contains(r#""event":"diagnostic""#), "header={header}");
        let dirty = encode_event(&WorkerEvent::SessionsDirty).unwrap();
        assert_eq!(
            String::from_utf8(dirty.header.clone()).unwrap(),
            r#"{"event":"sessions_dirty"}"#
        );
    }

    #[test]
    fn rejects_oversized_header_and_binary_and_unknown_kind() {
        let mut sink = Vec::new();
        let huge_header = Frame {
            kind: FrameKind::Request,
            request_id: 1,
            header: vec![b'a'; MAX_HEADER_BYTES + 1],
            binary: None,
        };
        assert_eq!(
            encode_frame(&huge_header).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            write_frame(&mut sink, &huge_header).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let huge_binary = Frame {
            kind: FrameKind::Response,
            request_id: 2,
            header: br#"{"ok":true}"#.to_vec(),
            binary: Some(vec![0u8; MAX_BINARY_BYTES + 1]),
        };
        assert_eq!(
            encode_frame(&huge_binary).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            write_frame(&mut sink, &huge_binary).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(sink.is_empty(), "超限帧不得写出任何字节");

        // 恰好等于上限的帧可以编码。
        let boundary = Frame {
            kind: FrameKind::Response,
            request_id: 3,
            header: vec![b'a'; MAX_HEADER_BYTES],
            binary: Some(vec![0u8; MAX_BINARY_BYTES]),
        };
        let encoded = encode_frame(&boundary).unwrap();
        assert_eq!(encoded.len(), FRAME_HEADER_LEN + MAX_HEADER_BYTES + MAX_BINARY_BYTES);
        let decoded = read_frame(&mut Cursor::new(encoded)).unwrap().unwrap();
        assert_eq!(decoded.header.len(), MAX_HEADER_BYTES);
        assert_eq!(decoded.binary.as_deref().map(<[u8]>::len), Some(MAX_BINARY_BYTES));

        let mut bad_header_prefix = [0u8; FRAME_HEADER_LEN];
        bad_header_prefix[0] = FrameKind::Request as u8;
        bad_header_prefix[5..9].copy_from_slice(&((MAX_HEADER_BYTES + 1) as u32).to_le_bytes());
        assert_eq!(
            read_frame(&mut bad_header_prefix.as_slice()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let mut bad_binary_prefix = [0u8; FRAME_HEADER_LEN];
        bad_binary_prefix[0] = FrameKind::Response as u8;
        bad_binary_prefix[9..13].copy_from_slice(&((MAX_BINARY_BYTES + 1) as u32).to_le_bytes());
        assert_eq!(
            read_frame(&mut bad_binary_prefix.as_slice()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let mut bad_kind = [0u8; FRAME_HEADER_LEN];
        bad_kind[0] = 9;
        assert_eq!(
            read_frame(&mut bad_kind.as_slice()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut zero_kind = [0u8; FRAME_HEADER_LEN];
        zero_kind[0] = 0;
        assert_eq!(
            read_frame(&mut zero_kind.as_slice()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn eof_on_first_byte_returns_none_and_truncated_streams_error() {
        let empty: [u8; 0] = [];
        assert!(read_frame(&mut empty.as_slice()).unwrap().is_none());

        // 帧头不完整。
        let err = read_frame(&mut [FrameKind::Request as u8, 1, 2].as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        // 帧头完整但 header 被截断。
        let mut header_only = [0u8; FRAME_HEADER_LEN];
        header_only[0] = FrameKind::Request as u8;
        header_only[5..9].copy_from_slice(&5u32.to_le_bytes());
        let err = read_frame(&mut header_only.as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        // header 完整但 binary 被截断。
        let mut with_header = header_only.to_vec();
        with_header[9..13].copy_from_slice(&5u32.to_le_bytes());
        with_header.extend_from_slice(&[1, 2, 3]);
        let err = read_frame(&mut with_header.as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let mut body_prefix = [0u8; FRAME_HEADER_LEN];
        body_prefix[0] = FrameKind::Response as u8;
        body_prefix[9..13].copy_from_slice(&8u32.to_le_bytes());
        let mut truncated_binary = body_prefix.to_vec();
        truncated_binary.extend_from_slice(&[1, 2, 3]);
        let err = read_frame(&mut truncated_binary.as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn rejects_unknown_fields_and_unknown_variants() {
        let frame_with = |kind: FrameKind, header: &str| Frame {
            kind,
            request_id: 1,
            header: header.as_bytes().to_vec(),
            binary: None,
        };

        // 未知操作 / 未知事件 / 被排除的动作。
        assert!(decode_request(&frame_with(FrameKind::Request, r#"{"op":"cycle_repeat"}"#)).is_err());
        assert!(decode_request(&frame_with(FrameKind::Request, r#"{"op":"artwork","key":"k"}"#)).is_err());
        assert!(
            decode_request(&frame_with(
                FrameKind::Request,
                r#"{"op":"artwork","key":"k","generation":1,"extra":2}"#
            ))
            .is_err()
        );
        assert!(
            decode_request(&frame_with(
                FrameKind::Request,
                r#"{"op":"control","key":"k","generation":1,"operation":"play","extra":true}"#
            ))
            .is_err()
        );
        assert!(serde_json::from_str::<MediaActionWire>(r#""stop""#).is_err());
        assert!(serde_json::from_str::<MediaActionWire>(r#""cycle_repeat""#).is_err());
        assert!(decode_event(&frame_with(FrameKind::Event, r#"{"event":"unknown"}"#)).is_err());
        assert!(decode_event(&frame_with(FrameKind::Event, r#"{"event":"diagnostic","stage":"s"}"#)).is_err());
        assert!(
            decode_event(&frame_with(
                FrameKind::Event,
                r#"{"event":"diagnostic","stage":"s","message":"m","extra":1}"#
            ))
            .is_err()
        );

        // 无字段变体上的多余键：serde 内部标签枚举默认会吞掉，这里由 decode_* 补严格校验。
        assert!(decode_request(&frame_with(FrameKind::Request, r#"{"op":"stop","extra":1}"#)).is_err());
        assert!(decode_request(&frame_with(FrameKind::Request, r#"{"op":"get_sessions","extra":1}"#)).is_err());
        assert!(
            decode_event(&frame_with(
                FrameKind::Event,
                r#"{"event":"sessions_dirty","extra":true}"#
            ))
            .is_err()
        );

        // 响应 / WireSession / 嵌套结构：deny_unknown_fields 直接生效。
        assert!(serde_json::from_str::<WorkerResponse>(r#"{"ok":true,"unexpected":1}"#).is_err());
        let session = sample_session();
        let mut value = serde_json::to_value(&session).unwrap();
        value["extra"] = serde_json::json!(1);
        assert!(serde_json::from_value::<WireSession>(value).is_err());
        let mut value = serde_json::to_value(&session).unwrap();
        value["caps"]["can_stop"] = serde_json::json!(true);
        assert!(serde_json::from_value::<WireSession>(value).is_err());
        let mut value = serde_json::to_value(&session).unwrap();
        value["timeline"]["extra"] = serde_json::json!(0);
        assert!(serde_json::from_value::<WireSession>(value).is_err());
        let mut value = serde_json::to_value(&session).unwrap();
        value["state"] = serde_json::json!("buffering");
        assert!(serde_json::from_value::<WireSession>(value).is_err());

        // 帧类型不匹配也拒绝。
        let event_frame = encode_event(&WorkerEvent::SessionsDirty).unwrap();
        assert!(decode_request(&event_frame).is_err());
        let response_frame = encode_response(
            1,
            &WorkerResponse {
                ok: true,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert!(decode_event(&response_frame).is_err());
        assert!(decode_request(&response_frame).is_err());
    }

    #[test]
    fn parses_worker_args_and_rejects_invalid_forms() {
        assert_eq!(
            try_parse_worker_args(&os(&[
                "--smtc-worker",
                "--pipe",
                r"\\.\pipe\Meowody.Smtc.1.abc",
                "--parent-pid",
                "1234",
            ])),
            Some((r"\\.\pipe\Meowody.Smtc.1.abc".into(), 1234))
        );
        assert_eq!(
            try_parse_worker_args(&os(&["--smtc-worker", "--parent-pid", "42", "--pipe", "pipe-a",])),
            Some(("pipe-a".into(), 42))
        );
        assert_eq!(
            try_parse_worker_args(&os(&[
                "--smtc-worker",
                "--pipe",
                "pipe-a",
                "--parent-pid",
                "4294967295"
            ])),
            Some(("pipe-a".into(), u32::MAX))
        );
        assert_eq!(try_parse_worker_args(&os(&[])), None);
        assert_eq!(
            try_parse_worker_args(&os(&["serve", "--pipe", "pipe-a", "--parent-pid", "42"])),
            None
        );
        assert_eq!(try_parse_worker_args(&os(&["--smtc-worker", "--pipe", "pipe-a"])), None);
        assert_eq!(
            try_parse_worker_args(&os(&["--smtc-worker", "--parent-pid", "42"])),
            None
        );
        assert_eq!(
            try_parse_worker_args(&os(&["--smtc-worker", "--pipe", "pipe-a", "--parent-pid", "0"])),
            None
        );
        assert_eq!(
            try_parse_worker_args(&os(&[
                "--smtc-worker",
                "--pipe",
                "pipe-a",
                "--parent-pid",
                "4294967296"
            ])),
            None
        );
        assert_eq!(
            try_parse_worker_args(&os(&["--smtc-worker", "--pipe", "pipe-a", "--parent-pid", "-1"])),
            None
        );
        assert_eq!(
            try_parse_worker_args(&os(&["--smtc-worker", "--pipe", "pipe-a", "--parent-pid", "abc"])),
            None
        );
        assert_eq!(
            try_parse_worker_args(&os(&["--smtc-worker", "--pipe", "--parent-pid", "42"])),
            None
        );
        assert_eq!(
            try_parse_worker_args(&os(&["--smtc-worker", "--pipe", "", "--parent-pid", "42"])),
            None
        );
        assert_eq!(
            try_parse_worker_args(&os(&[
                "--smtc-worker",
                "--pipe",
                "pipe-a",
                "--pipe",
                "pipe-b",
                "--parent-pid",
                "42",
            ])),
            None
        );
        assert_eq!(
            try_parse_worker_args(&os(&[
                "--smtc-worker",
                "--pipe",
                "pipe-a",
                "--parent-pid",
                "42",
                "--parent-pid",
                "43",
            ])),
            None
        );
        assert_eq!(
            try_parse_worker_args(&os(&[
                "--smtc-worker",
                "--pipe",
                "pipe-a",
                "--parent-pid",
                "42",
                "--extra",
            ])),
            None
        );
        assert_eq!(
            try_parse_worker_args(&os(&[
                "--smtc-worker",
                "--pipe",
                "pipe-a",
                "--parent-pid",
                "42",
                "extra",
            ])),
            None
        );
        assert_eq!(
            try_parse_worker_args(&os(&["--smtc-worker", "--pipe", "pipe-a", "--parent-pid"])),
            None
        );
    }
}
