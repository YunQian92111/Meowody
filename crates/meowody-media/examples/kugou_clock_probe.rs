// SPDX-License-Identifier: GPL-3.0-only
//! 诊断探针：直接驱动酷狗只读内存时钟，打印 SMTC 基线与内存时间线读数。
//! 用法：cargo run -p meowody-media --example kugou_clock_probe --offline -- <title> <artist>

use std::time::{Duration, Instant};

use meowody_media::kugou::KugouClock;
use meowody_media::smtc_protocol::{WireCapabilities, WirePlaybackState, WireSession, WireTimeline};

fn main() {
    let mut args = std::env::args().skip(1);
    let title = args.next().unwrap_or_else(|| "我不配".to_owned());
    let artist = args.next().unwrap_or_else(|| "周杰伦".to_owned());
    let session = WireSession {
        key: "smtc-1".into(),
        source_app_id: "KuGou.exe".into(),
        source_id: "kugou".into(),
        generation: 1,
        state: match std::env::args().nth(3).as_deref() {
            Some("paused") => WirePlaybackState::Paused,
            _ => WirePlaybackState::Playing,
        },
        title,
        artist,
        album: String::new(),
        caps: WireCapabilities {
            can_play: true,
            can_pause: true,
            can_previous: true,
            can_next: true,
        },
        timeline: WireTimeline::default(),
        artwork_available: false,
        recovering: false,
    };
    let mut clock = KugouClock::start();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(6) {
        if let Some(timeline) = clock.timeline_for(&session) {
            println!(
                "position_ms={} duration_ms={} updated_year={:?}",
                timeline.position_ms, timeline.duration_ms, timeline.updated_year
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
