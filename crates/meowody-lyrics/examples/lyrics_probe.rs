// SPDX-License-Identifier: GPL-3.0-only
//! 诊断用工具：在产品主程序之外，用同一套 `LyricsWorker` 发一次检索请求并打印结果。
//!
//! 用法：`cargo run -p meowody-lyrics --example lyrics_probe -- <title> <artist> [songId]`
//!
//! 分别验证「带网易云 songId 的精确路径」与「只有标题+歌手的搜索路径」，
//! 用来判断歌词丢失是网络/接口/解析问题，还是主程序状态问题。

use std::time::{Duration, Instant};

use meowody_lyrics::{ChineseConversion, LyricsRequest, LyricsWorker};

fn main() {
    let mut args = std::env::args().skip(1);
    let title = args.next().unwrap_or_else(|| "底牌".to_string());
    let artist = args.next().unwrap_or_else(|| "7wiz".to_string());
    let song_id = args.next().filter(|s| !s.is_empty());

    let mut worker = LyricsWorker::spawn(ChineseConversion::Simplified).expect("spawn worker");
    let handle = worker.handle().expect("handle");

    handle.request(LyricsRequest {
        title: title.clone(),
        artist: artist.clone(),
        aumid: "cloudmusic.exe".to_string(),
        duration_ms: 0,
        enabled: true,
        offline: false,
        conversion: ChineseConversion::Simplified,
        filter_credits: true,
        filter_placeholders: true,
        netease_song_id: song_id.clone(),
    });

    let start = Instant::now();
    let mut got = None;
    while start.elapsed() < Duration::from_secs(20) {
        if let Some(bundle) = handle.latest() {
            got = Some(bundle);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    match got {
        Some(b) => {
            println!(
                "title={title:?} artist={artist:?} song_id={song_id:?} elapsed_ms={}",
                start.elapsed().as_millis()
            );
            println!(
                "has_lyrics={} lines={} duration_ms={} source={:?} no_lyrics_confirmed={} matched_title={:?} score={} id={:?}",
                b.has_lyrics(),
                b.lyrics.lines.len(),
                b.duration_ms,
                b.source.map(|s| s.display_name()),
                b.no_lyrics_confirmed,
                b.matched_title,
                b.score,
                b.identity.netease_song_id
            );
            for line in b.lyrics.lines.iter().take(5) {
                println!("  [{:?}] {}", line.start, line.text);
            }
        }
        None => println!("TIMEOUT: no result within 20s (title={title:?} artist={artist:?} song_id={song_id:?})"),
    }
    worker.shutdown();
}
