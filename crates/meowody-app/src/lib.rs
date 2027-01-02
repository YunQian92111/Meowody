// SPDX-License-Identifier: GPL-3.0-only
//! meowody-app —— 组合根：事件总线、状态机、设置、诊断（M0 为空骨架）。
//!
//! M0 阶段这里只有一件事：走一遍全部子层的自检，用于证明 7 crate 的依赖方向在链接期成立，
//! 并证明每个子层领到的都是 `meowody-core` 里的**同一份**常量（没有谁自己另写一个 48 / 360）。
//! 真正的 `StateStore` / 事件总线 / 设置加载分别从 M3 起进入。

pub mod backdrop_view;
pub mod config;
pub mod cover_glow;
pub mod device_watch;
pub mod hotkeys;
pub mod logging;
// 批次 6：歌词海报（静水护罩 / hover 时间小字 / 无歌词兜底）——纯逻辑 + 网格构建。
pub mod lyric_poster;
// 歌词请求调度（FR-1 去抖 + 同曲重试退避）——纯状态机，供 session 与行为回归测试共用。
pub mod lyrics_schedule;
// 路线 C · S6：SMTC 多会话「播放来源」配置/菜单模型转换。
pub mod media_sources;
// 批次 6：无歌词结果的跨重启持久缓存（与 config.toml 同目录的 no-lyrics-cache.json）。
pub mod no_lyrics_cache;
// v2.1 B4 实验 E1：封面保亮度按压光（默认关，env 开关）。
pub mod press_glow;
pub mod recovery;
pub mod session;
pub mod smtc_worker_entry;
pub mod spectrum_view;

#[cfg(test)]
use meowody_core::SHORT_EDGE_EPX;

/// 子层自检结果：每个字段是**该层实际返回的值**（不是它「应该」返回的值）。
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerCheck {
    pub win: i32,
    pub render: i32,
    pub media: i32,
    pub audio: i32,
    pub lyrics: i32,
}

#[cfg(test)]
impl LayerCheck {
    /// 五个子层都返回 `meowody-core` 的 `SHORT_EDGE_EPX`。
    ///
    /// 这条检查的意义：只要有人在某个 crate 里另写一个 `const SHORT: i32 = 48;`
    /// 并且将来 M1 改基准，这里就会先红，而不是等真机上量出 1.5 倍误差才发现。
    pub fn is_ready(&self) -> bool {
        self.win == SHORT_EDGE_EPX
            && self.render == SHORT_EDGE_EPX
            && self.media == SHORT_EDGE_EPX
            && self.audio == SHORT_EDGE_EPX
            && self.lyrics == SHORT_EDGE_EPX
    }
}

/// 组合根自检：M0 只验证依赖图能编译、能链接、能跑通。
#[cfg(test)]
pub fn app_layer_ready() -> bool {
    check_layers().is_ready()
}

/// 逐层取回自检值（仅测试自检使用；生产入口不调用）。
#[cfg(test)]
pub fn check_layers() -> LayerCheck {
    LayerCheck {
        win: meowody_win::self_check_value(),
        render: meowody_render::render_layer_ready(),
        media: meowody_media::media_layer_ready(),
        audio: meowody_audio::audio_layer_ready(),
        lyrics: meowody_lyrics::lyrics_layer_ready(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowody_core::HOST_LEN_EPX;

    /// 7 crate 的 wiring 自检必须在 M0 就返回 true —— 这是「空壳能跑通」的最小证据。
    #[test]
    fn wiring_self_check_passes() {
        assert!(app_layer_ready(), "self-check failed: {:?}", check_layers());
    }

    /// 每一层领到的值必须与 `meowody-core` 的唯一定义一致。
    #[test]
    fn every_layer_uses_core_constants() {
        let c = check_layers();
        assert_eq!(c.win, SHORT_EDGE_EPX);
        assert_eq!(c.render, SHORT_EDGE_EPX);
        assert_eq!(c.media, SHORT_EDGE_EPX);
        assert_eq!(c.audio, SHORT_EDGE_EPX);
        assert_eq!(c.lyrics, SHORT_EDGE_EPX);
    }

    /// §5.2 的几何前提：host 长边（v0.4 起 480 Epx）一定大于短边（48 Epx）。
    ///
    /// v0.4 用户要求：长边从 360 拉到 480，为的是给「封面圆盘 + 频谱 +
    /// 歌词」腾出空间 —— 360 时歌词只剩 212 Epx，两行中文挤得很。
    #[test]
    fn host_is_longer_than_short_edge() {
        assert_eq!(HOST_LEN_EPX, 480, "v0.4 的长边");
        assert_eq!(SHORT_EDGE_EPX, 48, "厚度不变");
        assert_eq!(HOST_LEN_EPX - SHORT_EDGE_EPX, 432);
    }
}
