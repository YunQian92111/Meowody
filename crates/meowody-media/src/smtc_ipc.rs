// SPDX-License-Identifier: GPL-3.0-only
//! Windows 命名管道 IPC 与对端安全校验（重叠 I/O 的同步封装）。
//!
//! 改编自 af-desktop/AF-Desktop commit 4551aff
//! （`crates/af-wire/src/security.rs` 的登录 SID 读取、SDDL 管道创建与对端校验，
//! `apps/af-runtime/src/smtc.rs` 的管道名与对端 PID 校验），版权归 AmorFate 及贡献者，
//! 依 GPL-3.0-only 许可使用。
//!
//! 改动：`tokio` 命名管道替换为 `windows` 0.62 的直接封装 —— 管道句柄统一带
//! `FILE_FLAG_OVERLAPPED`，每次 `ConnectNamedPipe`/`ReadFile`/`WriteFile` 都使用
//! 独立事件 + [`GetOverlappedResult`]；带超时的操作在超时后用 [`CancelIoEx`] 取消，
//! 并阻塞等待该重叠 I/O 彻底完成（`GetOverlappedResult(..., true)`）后才返回，
//! 绝不把栈上的 `OVERLAPPED` 留给内核。
//!
//! 管道只用于本机父子进程通信：服务端 SDDL 限定当前登录 SID 并带 Medium 完整性
//! 标签（`D:P(A;;GA;;;{sid})S:(ML;;NWNR;;;ME)`），拒绝远程客户端，连接后再以
//! [`check_peer`] 校验对端 PID 与登录 SID。

use std::ffi::c_void;
use std::io::{self, Read};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_GROUPS, TOKEN_QUERY, TokenLogonSid,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use crate::smtc_protocol::{Frame, encode_frame, read_frame};

/// 管道名固定前缀（本机命名管道命名空间）。
const PIPE_PREFIX: &str = r"\\.\pipe\";
/// 每个管道实例的输入/输出缓冲区大小。
const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
/// `open_client` 重试打开忙/未就绪管道的间隔。
const OPEN_RETRY_INTERVAL: Duration = Duration::from_millis(5);
/// `ERROR_PIPE_NOT_FOUND`（"No process is on the other end of the pipe."）。
const ERROR_PIPE_NOT_FOUND: i32 = 233;

/// 当前进程令牌的登录 SID 字符串（`S-1-5-5-X-Y`）。
pub fn current_logon_sid() -> io::Result<String> {
    // SAFETY: GetCurrentProcess 返回当前进程的伪句柄，无需关闭。
    process_logon_sid(unsafe { GetCurrentProcess() })
}

/// 校验 SID 字符串是否为 `S-1-<数字>-<数字>...` 形式（仅 ASCII 数字，不允许空段）。
pub fn is_valid_sid(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// 创建带登录 SID ACL 与 Medium 完整性标签的服务端命名管道实例。
///
/// - `name`：`\\.\pipe\<名字>` 完整路径，或裸管道名（自动补前缀）；
/// - `sid`：当前登录 SID（见 [`current_logon_sid`]）；
/// - `first`：是否设置 `FILE_FLAG_FIRST_PIPE_INSTANCE`（首个实例必须为 `true`）；
/// - `instances`：最大实例数，必须在 `1..=254`。
///
/// 管道为双工字节流、`FILE_FLAG_OVERLAPPED`、`PIPE_REJECT_REMOTE_CLIENTS`。
pub fn create_bounded_server(name: &str, sid: &str, first: bool, instances: usize) -> io::Result<Pipe> {
    if !(1..=254).contains(&instances) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Pipe max instances must be in 1..=254",
        ));
    }
    if !is_valid_sid(sid) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid Windows SID format",
        ));
    }
    let path = pipe_path(name)?;
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

    let sddl: Vec<u16> = format!("D:P(A;;GA;;;{sid})S:(ML;;NWNR;;;ME)\0")
        .encode_utf16()
        .collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: SDDL 为 NUL 结尾的 UTF-16；成功时返回由 LocalFree 释放的描述符。
    let allocation = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
        .map_err(win32_to_io)?;
        LocalAllocation(descriptor.0)
    };
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: allocation.0,
        bInheritHandle: false.into(),
    };

    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;

    // SAFETY: path 为 NUL 结尾的 UTF-16；attributes 与描述符在创建期间有效；
    // 返回句柄的所有权转移给 OwnedHandle。
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            open_mode,
            pipe_mode,
            instances as u32,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            Some(&attributes as *const SECURITY_ATTRIBUTES),
        )
    };
    if handle.is_invalid() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: handle 是刚创建的合法管道句柄，所有权转移给 OwnedHandle。
    Ok(Pipe {
        handle: unsafe { OwnedHandle::from_raw_handle(handle.0) },
    })
}

/// 打开已存在的服务端管道；对 `ERROR_PIPE_BUSY` / 未找到在 `timeout` 内重试，
/// 超时返回 `io::ErrorKind::TimedOut`。句柄带 `FILE_FLAG_OVERLAPPED`。
pub fn open_client(name: &str, timeout: Duration) -> io::Result<Pipe> {
    let path = pipe_path(name)?;
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let started = Instant::now();
    loop {
        // SAFETY: wide 为 NUL 结尾的 UTF-16 管道路径；返回句柄所有权交给 OwnedHandle。
        let result = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        };
        match result {
            Ok(handle) => {
                // SAFETY: handle 是 CreateFileW 返回的合法句柄，所有权转移给 OwnedHandle。
                return Ok(Pipe {
                    handle: unsafe { OwnedHandle::from_raw_handle(handle.0) },
                });
            }
            Err(error) => {
                let error = win32_to_io(error);
                if !is_retryable_open_error(&error) {
                    return Err(error);
                }
                let elapsed = started.elapsed();
                if elapsed >= timeout {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("timed out opening pipe {path}: {error}"),
                    ));
                }
                let remaining = timeout - elapsed;
                std::thread::sleep(remaining.min(OPEN_RETRY_INTERVAL));
            }
        }
    }
}

/// 命名管道句柄（`FILE_FLAG_OVERLAPPED`），提供带超时的重叠 I/O 同步封装。
#[derive(Debug)]
pub struct Pipe {
    handle: OwnedHandle,
}

impl Pipe {
    fn raw_handle(&self) -> HANDLE {
        HANDLE(self.handle.as_raw_handle())
    }

    /// 复制一份句柄（供读帧线程与写端分别持有），两者指向同一管道实例。
    pub fn try_clone(&self) -> io::Result<Pipe> {
        self.handle.try_clone().map(|handle| Pipe { handle })
    }

    /// 服务端等待客户端连接。
    ///
    /// 使用重叠 `ConnectNamedPipe` + 事件等待；`ERROR_PIPE_CONNECTED` 视为成功。
    /// 超时则 `CancelIoEx` 并阻塞等待 I/O 完成回收后返回 `TimedOut`。
    pub fn connect(&self, timeout: Duration) -> io::Result<()> {
        let event = create_event()?;
        let mut overlapped = OVERLAPPED {
            hEvent: HANDLE(event.as_raw_handle()),
            ..Default::default()
        };
        let handle = self.raw_handle();

        // SAFETY: handle 是有效的服务端管道句柄；overlapped 与 event 在本次调用返回前
        // 保持存活，任何 pending I/O 都会在返回前完成或被取消并回收。
        let result = unsafe { ConnectNamedPipe(handle, Some(&mut overlapped)) };
        let error = match result {
            Ok(()) => return Ok(()),
            Err(error) => win32_to_io(error),
        };
        if error.raw_os_error() == Some(ERROR_PIPE_CONNECTED.0 as i32) {
            return Ok(());
        }
        if error.raw_os_error() != Some(ERROR_IO_PENDING.0 as i32) {
            return Err(error);
        }
        if !wait_event(&event, timeout)? {
            cancel_and_reap(handle, &overlapped);
            return Err(timeout_error("ConnectNamedPipe"));
        }
        let mut transferred = 0u32;
        // SAFETY: 事件已触发说明重叠操作完成；GetOverlappedResult 读取完成状态。
        match unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, false) } {
            Ok(()) => Ok(()),
            Err(error) => {
                let error = win32_to_io(error);
                if error.raw_os_error() == Some(ERROR_PIPE_CONNECTED.0 as i32) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    /// 在总超时 `timeout` 内写完 `bytes`（循环处理部分写）。
    ///
    /// 超时返回 `TimedOut`；此时管道上可能已写入部分字节，调用方应丢弃该连接。
    pub fn write_all_timeout(&self, bytes: &[u8], timeout: Duration) -> io::Result<()> {
        let started = Instant::now();
        let mut written = 0usize;
        while written < bytes.len() {
            let remaining = timeout.saturating_sub(started.elapsed());
            let chunk = &bytes[written..];
            let count = self.write_once(chunk, remaining)?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "pipe write returned zero bytes",
                ));
            }
            written += count;
        }
        Ok(())
    }

    fn write_once(&self, chunk: &[u8], timeout: Duration) -> io::Result<usize> {
        let _len = u32::try_from(chunk.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pipe write exceeds u32 length"))?;
        let event = create_event()?;
        let mut overlapped = OVERLAPPED {
            hEvent: HANDLE(event.as_raw_handle()),
            ..Default::default()
        };
        let handle = self.raw_handle();
        let mut written = 0u32;

        // SAFETY: handle 有效；chunk 在本次调用返回前保持存活（pending 时等待完成或
        // 取消并回收），内核不会在函数返回后继续引用它。
        let result = unsafe { WriteFile(handle, Some(chunk), Some(&mut written), Some(&mut overlapped)) };
        let error = match result {
            Ok(()) => return Ok(written as usize),
            Err(error) => win32_to_io(error),
        };
        if error.raw_os_error() != Some(ERROR_IO_PENDING.0 as i32) {
            return Err(error);
        }
        if !wait_event(&event, timeout)? {
            cancel_and_reap(handle, &overlapped);
            return Err(timeout_error("pipe write"));
        }
        let mut transferred = 0u32;
        // SAFETY: 事件已触发说明重叠写完成；GetOverlappedResult 读取实际写入字节数。
        match unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, false) } {
            Ok(()) => Ok(transferred as usize),
            Err(error) => Err(win32_to_io(error)),
        }
    }

    /// 阻塞读取最多 `buf.len()` 字节；对端正常关闭（EOF）返回 `Ok(0)`。
    pub fn read_some_blocking(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let _len = u32::try_from(buf.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pipe read exceeds u32 length"))?;
        let event = create_event()?;
        let mut overlapped = OVERLAPPED {
            hEvent: HANDLE(event.as_raw_handle()),
            ..Default::default()
        };
        let handle = self.raw_handle();
        let mut read = 0u32;

        // SAFETY: handle 有效；buf 在重叠读完成前保持存活（本函数阻塞到完成才返回），
        // 内核不会在函数返回后继续写入它。
        let result = unsafe { ReadFile(handle, Some(&mut *buf), Some(&mut read), Some(&mut overlapped)) };
        let error = match result {
            Ok(()) => return Ok(read as usize),
            Err(error) => win32_to_io(error),
        };
        if is_eof_error(&error) {
            return Ok(0);
        }
        if error.raw_os_error() != Some(ERROR_IO_PENDING.0 as i32) {
            return Err(error);
        }
        if !wait_event(&event, Duration::from_millis(u64::from(INFINITE)))? {
            // INFINITE 不会超时；仅为防御性处理，确保不留下未回收的重叠 I/O。
            cancel_and_reap(handle, &overlapped);
            return Err(timeout_error("pipe read"));
        }
        let mut transferred = 0u32;
        // SAFETY: 事件已触发说明重叠读完成；GetOverlappedResult 读取实际读取字节数。
        match unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, false) } {
            Ok(()) => Ok(transferred as usize),
            Err(error) => {
                let error = win32_to_io(error);
                if is_eof_error(&error) { Ok(0) } else { Err(error) }
            }
        }
    }

    /// 阻塞读满 `buf.len()` 字节；对端在填满前关闭返回 `UnexpectedEof`。
    pub fn read_exact_blocking(&self, buf: &mut [u8]) -> io::Result<()> {
        let mut filled = 0usize;
        while filled < buf.len() {
            match self.read_some_blocking(&mut buf[filled..])? {
                0 => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "pipe closed before requested bytes were read",
                    ));
                }
                count => filled += count,
            }
        }
        Ok(())
    }
}

/// 校验管道对端进程：读取对端 PID（`peer_is_server` 决定取服务端还是客户端 PID），
/// 以 `PROCESS_QUERY_LIMITED_INFORMATION` 打开对端并比较令牌登录 SID。
///
/// 返回对端 PID；SID 不同返回 `PermissionDenied`。
pub fn check_peer(pipe: &Pipe, sid: &str, peer_is_server: bool) -> io::Result<u32> {
    let handle = pipe.raw_handle();
    let mut pid = 0u32;
    // SAFETY: handle 是已连接管道句柄，pid 是可写的 u32 槽位。
    unsafe {
        let result = if peer_is_server {
            GetNamedPipeServerProcessId(handle, &mut pid)
        } else {
            GetNamedPipeClientProcessId(handle, &mut pid)
        };
        result.map_err(win32_to_io)?;
    }
    // SAFETY: 以最小查询权限打开对端进程，句柄由 OwnedHandle 关闭。
    let process = unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).map_err(win32_to_io)?;
        OwnedHandle::from_raw_handle(process.0)
    };
    let peer_sid = process_logon_sid(HANDLE(process.as_raw_handle()))?;
    if peer_sid != sid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Pipe peer is in a different logon session",
        ));
    }
    Ok(pid)
}

/// 从管道读取一帧；对端正常关闭（首字节 EOF）返回 `Ok(None)`。
pub fn read_frame_pipe(pipe: &Pipe) -> io::Result<Option<Frame>> {
    let mut reader = PipeReader { pipe };
    read_frame(&mut reader)
}

/// 编码并在 `timeout` 内把一帧完整写入管道。
pub fn write_frame_timeout(pipe: &Pipe, frame: &Frame, timeout: Duration) -> io::Result<()> {
    let bytes = encode_frame(frame)?;
    pipe.write_all_timeout(&bytes, timeout)
}

/// 让 [`read_frame`] 能直接消费 [`Pipe`] 的适配器（每次 `read` 走阻塞重叠读）。
struct PipeReader<'a> {
    pipe: &'a Pipe,
}

impl Read for PipeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.pipe.read_some_blocking(buf)
    }
}

/// 读取指定进程令牌的登录 SID；缓冲区由 `Vec<usize>` 保证指针对齐。
fn process_logon_sid(process: HANDLE) -> io::Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: process 句柄在调用期间有效；成功后由 OwnedHandle 独占返回句柄。
    let owned_token = unsafe {
        OpenProcessToken(process, TOKEN_QUERY, &mut token).map_err(win32_to_io)?;
        OwnedHandle::from_raw_handle(token.0)
    };
    let token = HANDLE(owned_token.as_raw_handle());
    let mut needed = 0u32;
    // SAFETY: 首次只读取所需长度，不传入目标缓冲区。
    let size = unsafe { GetTokenInformation(token, TokenLogonSid, None, 0, &mut needed) };
    let sized = match size {
        Err(error) => win32_to_io(error).raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER.0 as i32),
        Ok(()) => false,
    };
    if !sized || (needed as usize) < size_of::<TOKEN_GROUPS>() {
        return Err(io::Error::other("Cannot size logon SID"));
    }
    let mut storage = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
    let mut sid = PWSTR::null();
    // SAFETY: 缓冲区大小足够并按指针宽度对齐，SID 在缓冲区存活期间转换。
    let allocation = unsafe {
        GetTokenInformation(
            token,
            TokenLogonSid,
            Some(storage.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .map_err(win32_to_io)?;
        let groups = &*storage.as_ptr().cast::<TOKEN_GROUPS>();
        if groups.GroupCount != 1 || groups.Groups[0].Sid.0.is_null() {
            return Err(io::Error::other("Token has no unique logon SID"));
        }
        ConvertSidToStringSidW(groups.Groups[0].Sid, &mut sid).map_err(win32_to_io)?;
        LocalAllocation(sid.0.cast())
    };
    // SAFETY: 转换返回 NUL 结尾的字符串，allocation 保持其存活。
    let sid = unsafe { sid.to_string() }.map_err(io::Error::other)?;
    drop(allocation);
    Ok(sid)
}

/// 由 `LocalAlloc` 系列 API 返回、须用 `LocalFree` 释放的缓冲区守卫。
struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: 指针由 Win32 的 LocalAlloc 系列函数返回，此处是唯一释放方。
        unsafe { LocalFree(Some(HLOCAL(self.0))) };
    }
}

/// 规范化管道名：接受 `\\.\pipe\<名字>` 完整路径或裸管道名；拒绝空名、远程路径与
/// 多余的反斜杠分隔。
fn pipe_path(name: &str) -> io::Result<String> {
    if let Some(rest) = name.strip_prefix(PIPE_PREFIX) {
        if rest.is_empty() || rest.contains('\\') || rest.contains('/') {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid pipe name"));
        }
        Ok(name.to_owned())
    } else if name.is_empty() || name.contains('\\') || name.contains('/') {
        Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid pipe name"))
    } else {
        Ok(format!("{PIPE_PREFIX}{name}"))
    }
}

/// 创建匿名手动重置事件；每次重叠操作使用独立事件，避免上一次信号残留。
fn create_event() -> io::Result<OwnedHandle> {
    // SAFETY: 匿名手动重置事件；返回句柄由 OwnedHandle 独占并在操作完成后关闭。
    let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(win32_to_io)?;
    // SAFETY: handle 是刚创建的合法事件句柄，所有权转移给 OwnedHandle。
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

/// 等待事件；`true` 表示已触发，`false` 表示超时，`WAIT_FAILED` 返回系统错误。
fn wait_event(event: &OwnedHandle, timeout: Duration) -> io::Result<bool> {
    let millis = duration_millis(timeout);
    // SAFETY: event 是有效的事件句柄；返回值按 Win32 约定解释。
    let result = unsafe { WaitForSingleObject(HANDLE(event.as_raw_handle()), millis) };
    if result == WAIT_OBJECT_0 {
        Ok(true)
    } else if result == WAIT_TIMEOUT {
        Ok(false)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// 取消重叠操作并阻塞等待其彻底完成，确保内核不再引用栈上的 `OVERLAPPED` 与缓冲区。
fn cancel_and_reap(handle: HANDLE, overlapped: &OVERLAPPED) {
    // SAFETY: overlapped 指向调用方栈上仍在进行的重叠 I/O；CancelIoEx 只标记取消，
    // 下面的 GetOverlappedResult(..., true) 等内核完成并解除对栈内存的引用后才返回。
    // 若 I/O 恰好在取消前完成，CancelIoEx 返回 ERROR_NOT_FOUND，随后的等待立即返回。
    unsafe {
        let _ = CancelIoEx(handle, Some(overlapped as *const OVERLAPPED));
        let mut transferred = 0u32;
        let _ = GetOverlappedResult(handle, overlapped, &mut transferred, true);
    }
}

fn duration_millis(timeout: Duration) -> u32 {
    let millis = timeout.as_millis();
    if millis >= u128::from(u32::MAX) {
        u32::MAX
    } else {
        millis as u32
    }
}

fn timeout_error(operation: &str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, format!("{operation} timed out"))
}

fn is_retryable_open_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code)
            if code == ERROR_PIPE_BUSY.0 as i32
                || code == ERROR_FILE_NOT_FOUND.0 as i32
                || code == ERROR_PIPE_NOT_FOUND
    )
}

fn is_eof_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code)
            if code == ERROR_BROKEN_PIPE.0 as i32
                || code == ERROR_NO_DATA.0 as i32
                || code == ERROR_PIPE_NOT_FOUND
    )
}

/// 把 `windows` 的 Win32 错误（`HRESULT_FROM_WIN32`）还原为 `io::Error` 的 OS 错误码。
fn win32_to_io(error: windows::core::Error) -> io::Error {
    let code = (error.code().0 as u32) & 0xFFFF;
    io::Error::from_raw_os_error(code as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smtc_protocol::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_pipe_name(tag: &str) -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        format!(r"\\.\pipe\Meowody.Smtc.Test.{tag}.{}.{seq}", std::process::id())
    }

    fn sample_session() -> WireSession {
        WireSession {
            key: "smtc-1".into(),
            source_app_id: "Spotify.exe".into(),
            source_id: "spotify".into(),
            generation: 5,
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

    #[test]
    fn sid_validation_and_instance_bounds_reject_invalid_inputs() {
        assert!(is_valid_sid("S-1-5-5-0-123456"));
        assert!(!is_valid_sid(""));
        assert!(!is_valid_sid("S-2-5-0"));
        assert!(!is_valid_sid("S-1-5-)(A;;GA;;;WD)"));
        assert!(!is_valid_sid("S-1-"));
        assert!(!is_valid_sid("S-1-5--1"));
        assert!(!is_valid_sid("S-1-5-5-0-1 "));

        let err0 = create_bounded_server(r"\\.\pipe\meowody-test-invalid", "S-1-5-5-0-1", true, 0).unwrap_err();
        assert_eq!(err0.kind(), io::ErrorKind::InvalidInput);

        let err255 = create_bounded_server(r"\\.\pipe\meowody-test-invalid", "S-1-5-5-0-1", true, 255).unwrap_err();
        assert_eq!(err255.kind(), io::ErrorKind::InvalidInput);

        let err_sid =
            create_bounded_server(r"\\.\pipe\meowody-test-invalid", "S-1-5-5-0-1)(A;;GA;;;WD)", true, 2).unwrap_err();
        assert_eq!(err_sid.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn pipe_path_accepts_full_and_bare_names_and_rejects_paths() {
        assert_eq!(
            pipe_path(r"\\.\pipe\Meowody.Smtc.1.abc").unwrap(),
            r"\\.\pipe\Meowody.Smtc.1.abc"
        );
        assert_eq!(pipe_path("Meowody.Smtc.1.abc").unwrap(), r"\\.\pipe\Meowody.Smtc.1.abc");
        assert_eq!(pipe_path("").unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(pipe_path(r"\\.\pipe\").unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            pipe_path(r"\\server\pipe\x").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            pipe_path(r"\\.\pipe\a\b").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn bounded_server_accepts_current_logon_sid_with_integrity_label() {
        let sid = current_logon_sid().expect("current logon sid");
        assert!(is_valid_sid(&sid), "sid={sid}");
        let name = unique_pipe_name("create");
        let server = create_bounded_server(&name, &sid, true, 2).expect("create bounded server with ML SACL");
        // 首个实例已占用：同名的第二个 first=true 实例必须被拒绝。
        let duplicate = create_bounded_server(&name, &sid, true, 2).expect_err("duplicate first instance must fail");
        assert_ne!(duplicate.kind(), io::ErrorKind::InvalidInput);
        drop(server);
        // 释放后同名可重新创建。
        let recreated = create_bounded_server(&name, &sid, true, 2).expect("recreate after drop");
        drop(recreated);
    }

    #[test]
    fn server_and_client_round_trip_frames_and_verify_peer() {
        let sid = current_logon_sid().expect("current logon sid");
        let name = unique_pipe_name("round-trip");
        let server = create_bounded_server(&name, &sid, true, 2).expect("create bounded server");

        let client_name = name.clone();
        let client_sid = sid.clone();
        let client = std::thread::spawn(move || -> io::Result<()> {
            let pipe = open_client(&client_name, Duration::from_secs(5))?;
            assert_eq!(check_peer(&pipe, &client_sid, true)?, std::process::id());

            let request = encode_request(
                11,
                &WorkerRequest::Control {
                    key: "smtc-1".into(),
                    generation: 5,
                    operation: MediaActionWire::Toggle,
                },
            )?;
            write_frame_timeout(&pipe, &request, Duration::from_secs(5))?;

            let response = read_frame_pipe(&pipe)?.expect("response frame");
            assert_eq!(response.kind, FrameKind::Response);
            assert_eq!(response.request_id, 11);
            assert_eq!(
                response.binary.as_deref(),
                Some([0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0xff, 0x00].as_slice())
            );
            let response = decode_response(&response)?;
            assert!(response.ok);
            assert_eq!(response.artwork_content_type.as_deref(), Some("image/png"));
            assert_eq!(response.focused_key.as_deref(), Some("smtc-1"));
            assert_eq!(response.sessions, vec![sample_session()]);

            let event = read_frame_pipe(&pipe)?.expect("event frame");
            assert_eq!(event.kind, FrameKind::Event);
            assert_eq!(event.request_id, 0);
            assert!(matches!(
                decode_event(&event)?,
                WorkerEvent::Diagnostic { stage, message }
                    if stage == "worker.artwork" && message == "thumbnail stream closed early"
            ));
            Ok(())
        });

        server.connect(Duration::from_secs(5)).expect("server connect");
        assert_eq!(
            check_peer(&server, &sid, false).expect("client peer"),
            std::process::id()
        );
        let other_sid = format!("{sid}9");
        assert_eq!(
            check_peer(&server, &other_sid, false).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let frame = read_frame_pipe(&server)
            .expect("read request frame")
            .expect("request frame");
        assert_eq!(frame.kind, FrameKind::Request);
        assert_eq!(frame.request_id, 11);
        assert!(matches!(
            decode_request(&frame).expect("decode request"),
            WorkerRequest::Control {
                key,
                generation: 5,
                operation: MediaActionWire::Toggle,
            } if key == "smtc-1"
        ));

        let raw_png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0xff, 0x00];
        let response = encode_response(
            11,
            &WorkerResponse {
                ok: true,
                focused_key: Some("smtc-1".into()),
                artwork_content_type: Some("image/png".into()),
                sessions: vec![sample_session()],
                ..Default::default()
            },
            Some(raw_png),
        )
        .expect("encode response");
        write_frame_timeout(&server, &response, Duration::from_secs(5)).expect("write response");

        let event = encode_event(&WorkerEvent::Diagnostic {
            stage: "worker.artwork".into(),
            message: "thumbnail stream closed early".into(),
        })
        .expect("encode event");
        write_frame_timeout(&server, &event, Duration::from_secs(5)).expect("write event");

        client.join().expect("client thread panicked").expect("client io");

        // 客户端线程结束时已丢弃句柄：服务端读到 EOF（None）。
        assert!(read_frame_pipe(&server).expect("read eof").is_none());
    }

    #[test]
    fn connect_timeout_cancels_pending_io_and_handle_remains_usable() {
        let sid = current_logon_sid().expect("current logon sid");
        let name = unique_pipe_name("connect-timeout");
        let server = create_bounded_server(&name, &sid, true, 2).expect("create server");

        let err = server
            .connect(Duration::from_millis(40))
            .expect_err("connect must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        let client_name = name.clone();
        let client = std::thread::spawn(move || -> io::Result<()> {
            let pipe = open_client(&client_name, Duration::from_secs(5))?;
            let event = encode_event(&WorkerEvent::SessionsDirty)?;
            write_frame_timeout(&pipe, &event, Duration::from_secs(5))?;
            Ok(())
        });

        server.connect(Duration::from_secs(5)).expect("connect after cancel");
        let frame = read_frame_pipe(&server).expect("read frame").expect("frame present");
        assert!(matches!(
            decode_event(&frame).expect("decode event"),
            WorkerEvent::SessionsDirty
        ));
        client.join().expect("client thread panicked").expect("client io");
    }

    #[test]
    fn open_client_retries_until_timeout_for_missing_pipe() {
        let name = unique_pipe_name("missing");
        let started = Instant::now();
        let err = open_client(&name, Duration::from_millis(60)).expect_err("missing pipe must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= Duration::from_millis(40));
    }

    #[test]
    fn write_times_out_when_peer_does_not_read() {
        let sid = current_logon_sid().expect("current logon sid");
        let name = unique_pipe_name("write-timeout");
        let server = create_bounded_server(&name, &sid, true, 2).expect("create server");

        let client_name = name.clone();
        let client = std::thread::spawn(move || -> io::Result<()> {
            let pipe = open_client(&client_name, Duration::from_secs(5))?;
            let payload = vec![0x5a; 1024 * 1024];
            let err = pipe
                .write_all_timeout(&payload, Duration::from_millis(60))
                .expect_err("write must time out");
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            Ok(())
        });

        server.connect(Duration::from_secs(5)).expect("server connect");
        // 服务端故意不读：客户端写满管道缓冲后超时并取消。
        client.join().expect("client thread panicked").expect("client io");
    }

    #[test]
    fn raw_byte_stream_read_write_round_trip_and_eof() {
        let sid = current_logon_sid().expect("current logon sid");
        let name = unique_pipe_name("raw-bytes");
        let server = create_bounded_server(&name, &sid, true, 2).expect("create server");

        let client_name = name.clone();
        let client = std::thread::spawn(move || -> io::Result<()> {
            let pipe = open_client(&client_name, Duration::from_secs(5))?;
            pipe.write_all_timeout(b"hello", Duration::from_secs(5))?;
            let mut buf = [0u8; 5];
            pipe.read_exact_blocking(&mut buf)?;
            assert_eq!(&buf, b"world");
            let mut probe = [0u8; 4];
            assert_eq!(pipe.read_some_blocking(&mut probe)?, 0);
            Ok(())
        });

        server.connect(Duration::from_secs(5)).expect("server connect");
        let mut buf = [0u8; 5];
        server.read_exact_blocking(&mut buf).expect("read hello");
        assert_eq!(&buf, b"hello");
        server
            .write_all_timeout(b"world", Duration::from_secs(5))
            .expect("write world");
        let cloned = server.try_clone().expect("clone server handle");
        drop(cloned);
        drop(server);
        client.join().expect("client thread panicked").expect("client io");
    }
}
