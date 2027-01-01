// SPDX-License-Identifier: GPL-3.0-only
//! 诊断用工具：轮询 SMTC 当前会话的缩略图原始字节，观察同一首歌内缩略图是否还会变化。
//!
//! 用法：`cargo run -p meowody-media --example thumb_watch -- <秒数> <输出目录>`
//!
//! 与 `smtc.rs::build_snapshot` 的读取方式一致（Thumbnail → OpenReadAsync → DataReader），
//! 但不走缓存 / 残影判定，只如实记录每次读到的 标题 / 长度 / 指纹。
//! 指纹变化时把字节存到输出目录（png/jpg），便于肉眼确认哪张是「默认封面 / 占位图」。

use std::time::{Duration, Instant};

use windows::Foundation::TimeSpan;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSessionManager, GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamReference};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::HSTRING;

fn hstring_to_string(r: windows::core::Result<HSTRING>) -> String {
    r.map(|s| s.to_string()).unwrap_or_default()
}

fn read_thumbnail(thumb: &IRandomAccessStreamReference) -> Option<Vec<u8>> {
    let stream = thumb.OpenReadAsync().ok()?.join().ok()?;
    let size = stream.Size().ok()?;
    if size == 0 || size > 8 * 1024 * 1024 {
        return None;
    }
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    reader.LoadAsync(size as u32).ok()?.join().ok()?;
    let mut buf = vec![0u8; size as usize];
    reader.ReadBytes(&mut buf).ok()?;
    Some(buf)
}

fn main() {
    let seconds: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(300);
    let out_dir = std::env::args().nth(2).unwrap_or_else(|| {
        std::env::temp_dir()
            .join("meowody-thumbwatch")
            .to_string_lossy()
            .into_owned()
    });
    let _ = std::fs::create_dir_all(&out_dir);
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
        .ok()
        .and_then(|op| op.join().ok());
    let Some(manager) = manager else {
        println!("SMTC manager request failed");
        return;
    };
    let start = Instant::now();
    let mut last_key = String::new();
    let mut tick: u64 = 0;
    while start.elapsed() < Duration::from_secs(seconds) {
        tick += 1;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() % 100_000_000)
            .unwrap_or(0);
        let line = match manager.GetCurrentSession() {
            Ok(session) => {
                let status = session
                    .GetPlaybackInfo()
                    .ok()
                    .and_then(|i| i.PlaybackStatus().ok())
                    .map(|s| format!("{s:?}"))
                    .unwrap_or_default();
                match session.TryGetMediaPropertiesAsync().and_then(|op| op.join()) {
                    Ok(props) => {
                        let title = hstring_to_string(props.Title());
                        let artist = hstring_to_string(props.Artist());
                        let album = hstring_to_string(props.AlbumTitle());
                        let mut len: i64 = -1;
                        let mut fp: u64 = 0;
                        let mut dims = String::new();
                        let mut bytes_opt: Option<Vec<u8>> = None;
                        if let Ok(thumb) = props.Thumbnail()
                            && let Some(bytes) = read_thumbnail(&thumb)
                        {
                            len = bytes.len() as i64;
                            fp = meowody_media::cache::bytes_fingerprint(&bytes);
                            if let Ok(art) = meowody_media::artwork::decode(&bytes, 96) {
                                dims = format!("{}x{}", art.width, art.height);
                            }
                            bytes_opt = Some(bytes);
                        }
                        let key = format!("{title}|{len}|{fp}");
                        if key != last_key {
                            let ext = match bytes_opt.as_ref().map(|b| &b[..b.len().min(2)]) {
                                Some([0x89, 0x50]) => "png",
                                Some([0xFF, 0xD8]) => "jpg",
                                _ => "bin",
                            };
                            if let Some(b) = &bytes_opt {
                                let _ = std::fs::write(format!("{out_dir}\\thumb-{fp:016x}.{ext}"), b);
                            }
                            let saved = if bytes_opt.is_some() { "saved" } else { "empty" };
                            println!(
                                "{now}  title={title} artist={artist} album=[{album}] status={status} len={len} fp={fp} dims={dims} {saved}",
                            );
                            last_key = key;
                        }
                        String::new()
                    }
                    Err(_) => format!("{now}  props read failed"),
                }
            }
            Err(_) => format!("{now}  no session"),
        };
        if !line.is_empty() && tick % 20 == 1 {
            println!("{line}");
        }
        std::thread::sleep(Duration::from_millis(600));
    }
    println!("done after {} ticks", tick);
    // 未使用的导入抑制（TimeSpan / status 枚举在部分 windows 版本上需要）
    let _ = TimeSpan { Duration: 0 };
    let _ = GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
}
