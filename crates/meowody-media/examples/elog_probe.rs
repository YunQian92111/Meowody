// SPDX-License-Identifier: GPL-3.0-only
//! 诊断用工具：只读轮询网易云 `cloudmusic.elog`，打印重建出的播放状态。
//!
//! 用法：`cargo run -p meowody-media --example elog_probe -- <秒数> [日志路径]`
//!
//! 与产品内 `ElogWorker` 使用同一套 `ElogTail` / `parse_header` / `apply_line`，
//! 但不经过主程序，用来独立判断「elog 解码 / songId 提取」这一段是否正常。

use std::time::{Duration, Instant};

use meowody_media::elog::{ElogState, apply_line, parse_header};
use meowody_media::elog_tail::ElogTail;

fn now_uptime_ms() -> u64 {
    // 与产品内 `now_uptime_ms` 同口径：GetTickCount64（毫秒）。
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }
}

fn main() {
    let seconds: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(12);
    let path = std::env::args()
        .nth(2)
        .map(std::path::PathBuf::from)
        .or_else(ElogTail::default_path)
        .expect("elog path");
    println!("elog = {}", path.display());
    let mut tail = ElogTail::new(path);
    let mut state = ElogState::default();
    let mut parsed_total: u64 = 0;
    let start = Instant::now();
    let mut last_seq = u64::MAX;
    while start.elapsed() < Duration::from_secs(seconds) {
        let batch = tail.poll();
        if batch.had_new {
            if batch.rolled {
                state = ElogState::default();
                println!("[rolled]");
            }
            let mut parsed = 0u64;
            for line in &batch.lines {
                let Some(h) = parse_header(line) else {
                    continue;
                };
                apply_line(&mut state, &line[h.body_offset..], h.uptime_ms);
                parsed += 1;
            }
            parsed_total += parsed;
            println!(
                "batch: lines={} parsed={} total={}",
                batch.lines.len(),
                parsed,
                parsed_total
            );
        }
        if state.last_seq != last_seq {
            last_seq = state.last_seq;
            let now = now_uptime_ms();
            println!(
                "state: play={:?} song_id={:?} song_id_uptime={:?} base={:?} base_uptime={} pos_at_now={:?} usable={} now_uptime={} lines_total={}",
                state.play,
                state.song_id,
                state.song_id_uptime_ms,
                state.base,
                state.base_uptime_ms,
                state.position_at(now),
                state.is_usable(),
                now,
                parsed_total
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    println!("done: parsed_total={parsed_total}");
}
