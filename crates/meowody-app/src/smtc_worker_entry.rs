// SPDX-License-Identifier: GPL-3.0-only
//! `meowody.exe --smtc-worker` 的薄入口：把参数解析与子进程执行留在 app/media 层。
//!
//! `main` 在日志/DPI/GUI/托盘/单实例初始化之前调用
//! [`maybe_run_worker`]；返回 `Some(exit_code)` 表示当前进程应作为 SMTC
//! 子进程运行并直接退出，返回 `None` 表示按正常 GUI 启动继续。

use std::ffi::OsString;

/// 若命令行以 `--smtc-worker` 开头则运行 SMTC 子进程并返回退出码；否则返回 `None`。
///
/// 以 `--smtc-worker` 开头但参数不完整时返回 `Some(2)`，不落回 GUI 启动。
pub fn maybe_run_worker(args: &[OsString]) -> Option<i32> {
    let is_worker = args
        .first()
        .is_some_and(|arg| arg.to_string_lossy() == meowody_media::smtc_protocol::WORKER_ARG);
    if !is_worker {
        return None;
    }
    let Some((pipe_name, parent_pid)) = meowody_media::smtc_protocol::try_parse_worker_args(args) else {
        return Some(2);
    };
    Some(meowody_media::smtc_worker::run_worker(&pipe_name, parent_pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_worker_arguments_are_left_to_normal_startup() {
        assert_eq!(maybe_run_worker(&[]), None);
        assert_eq!(maybe_run_worker(&[OsString::from("--exit")]), None);
        assert_eq!(maybe_run_worker(&[OsString::from("--quit")]), None);
    }

    #[test]
    fn malformed_worker_arguments_exit_with_code_two() {
        assert_eq!(maybe_run_worker(&[OsString::from("--smtc-worker")]), Some(2));
        assert_eq!(
            maybe_run_worker(&[
                OsString::from("--smtc-worker"),
                OsString::from("--pipe"),
                OsString::from("p"),
            ]),
            Some(2)
        );
        assert_eq!(
            maybe_run_worker(&[
                OsString::from("--smtc-worker"),
                OsString::from("--pipe"),
                OsString::from("p"),
                OsString::from("--parent-pid"),
                OsString::from("0"),
            ]),
            Some(2)
        );
    }
}
