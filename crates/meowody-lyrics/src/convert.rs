// SPDX-License-Identifier: GPL-3.0-only
//! §2.4 L3：繁简转换（opencc-jieba-rs + 后台线程 + 有界缓存）。
//!
//! # 需求（AC-L3）
//!
//! - 设置「繁体」时，简体歌词显示为繁体；设置「简体」时反向；
//! - **含假名的日文行原样显示，不做转换**；
//! - 转换在**后台**完成，未就绪时先显示原文，就绪后自动刷新（不阻塞 UI）。
//!
//! # 为什么是 `opencc-jieba-rs` 而不是 `opencc-rust`
//!
//! `opencc-rust` 是 C++ OpenCC 的 FFI 绑定（`build.rs` 要求 `OPENCC_LIB_DIRS` /
//! pkg-config 找到 `libopencc`），会引入外部 dll 并让构建依赖本机环境，
//! 直接违反 AC-NF1.4「单文件、无外部 dll」。
//!
//! # 缓存策略
//!
//! 需求要求「有界缓存」。这里用最朴素的 `HashMap + VecDeque` 做 FIFO 淘汰
//! （不引 `lru` crate）：歌词行是**短字符串且重复率高**（副歌反复出现），
//! FIFO 已经够用，而逐行转换的代价本身很低。
//!
//! 缓存上限 [`CACHE_CAPACITY`] = 512 条，约等于 20 首歌的全部行数。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(test)]
use meowody_core::SHORT_EDGE_EPX;

/// 转换方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChineseConversion {
    /// 不转换（默认）。
    #[default]
    None,
    /// 简体 → 繁体。
    Traditional,
    /// 繁体 → 简体。
    Simplified,
}

impl ChineseConversion {
    /// 从配置字符串解析（`none` / `traditional` / `simplified`）。
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "traditional" | "trad" | "t" => Self::Traditional,
            "simplified" | "simp" | "s" => Self::Simplified,
            _ => Self::None,
        }
    }

    /// 是否有实际转换动作。
    pub fn is_active(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// 缓存容量。
pub const CACHE_CAPACITY: usize = 512;

/// 繁简转换器（带缓存）。
///
/// `OpenCC` 的构造（加载词典）不便宜，所以用 [`OnceLock`] 全局共享一份。
pub struct ChineseConverter {
    /// 方向用 `RwLock` 而不是 `&mut self`：工作线程与主线程共用一个 `Arc`，
    /// 主线程要能在不拿 `&mut` 的情况下改方向（设置变更时）。
    direction: std::sync::RwLock<ChineseConversion>,
    cache: Mutex<Cache>,
}

/// 有界 FIFO 缓存。
struct Cache {
    map: HashMap<(ChineseConversion, String), String>,
    order: VecDeque<(ChineseConversion, String)>,
}

impl Cache {
    fn new() -> Self {
        Self {
            map: HashMap::with_capacity(CACHE_CAPACITY),
            order: VecDeque::with_capacity(CACHE_CAPACITY),
        }
    }

    fn get(&self, k: &(ChineseConversion, String)) -> Option<&String> {
        self.map.get(k)
    }

    fn insert(&mut self, k: (ChineseConversion, String), v: String) {
        if self.map.len() >= CACHE_CAPACITY
            && let Some(old) = self.order.pop_front()
        {
            self.map.remove(&old);
        }
        self.order.push_back(k.clone());
        self.map.insert(k, v);
    }
}

impl ChineseConverter {
    /// 按方向建一个转换器。
    pub fn new(direction: ChineseConversion) -> Self {
        Self {
            direction: std::sync::RwLock::new(direction),
            cache: Mutex::new(Cache::new()),
        }
    }

    /// 当前方向。
    pub fn direction(&self) -> ChineseConversion {
        self.direction.read().map(|d| *d).unwrap_or_default()
    }

    /// 换方向（清空缓存）。
    ///
    /// 取 `&self`（内部可变）：主线程与工作线程共用一个 `Arc<ChineseConverter>`，
    /// 设置变更时主线程不需要 `&mut`。
    pub fn set_direction(&self, direction: ChineseConversion) {
        let changed = {
            let mut d = match self.direction.write() {
                Ok(d) => d,
                Err(_) => return,
            };
            if *d == direction {
                false
            } else {
                *d = direction;
                true
            }
        };
        if changed && let Ok(mut c) = self.cache.lock() {
            c.map.clear();
            c.order.clear();
        }
    }

    /// 换方向（不要求 `&mut` 的别名，保持调用点的可读性）。
    pub fn replace_direction(&self, direction: ChineseConversion) {
        self.set_direction(direction);
    }

    /// 转换一行。
    ///
    /// **含假名的文本一律原样返回**（AC-L3 的末句：日文行不做转换）。
    /// 空文本、无转换方向时也原样返回。
    pub fn convert(&self, text: &str) -> String {
        let dir = self.direction();
        if !dir.is_active() || text.is_empty() {
            return text.to_string();
        }
        // 含假名 ⇒ 按日文处理，原样返回（AC-L3）。
        if super::multilingual::contains_kana(text) {
            return text.to_string();
        }

        let key = (dir, text.to_string());
        if let Ok(cache) = self.cache.lock()
            && let Some(hit) = cache.get(&key)
        {
            return hit.clone();
        }

        let converted = match opencc() {
            Some(cc) => match dir {
                ChineseConversion::Traditional => cc.s2t(text, false),
                ChineseConversion::Simplified => cc.t2s(text, false),
                ChineseConversion::None => text.to_string(),
            },
            None => text.to_string(),
        };

        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(key, converted.clone());
        }
        converted
    }

    /// 批量转换（保持顺序，逐行独立判断假名）。
    #[cfg(test)]
    pub fn convert_lines(&self, lines: &[String]) -> Vec<String> {
        lines.iter().map(|l| self.convert(l)).collect()
    }
}

impl std::fmt::Debug for ChineseConverter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChineseConverter")
            .field("direction", &self.direction())
            .finish_non_exhaustive()
    }
}

/// 全局共享的 `OpenCC` 实例（词典只加载一次）。
///
/// 构造失败（词典损坏等极端情况）时返回 `None`，调用方降级为「不转换」——
/// **不 panic，不阻塞**。
fn opencc() -> Option<&'static opencc_jieba_rs::OpenCC> {
    static INSTANCE: OnceLock<Option<opencc_jieba_rs::OpenCC>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| {
            // OpenCC::new() 在词典内部有问题时会 panic —— 兜住它，
            // 让「繁简转换不可用」变成功能降级而不是崩溃。
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(opencc_jieba_rs::OpenCC::new))
                .map_err(|_| {
                    tracing::warn!("繁简转换词典加载失败，将不做转换");
                })
                .ok()
        })
        .as_ref()
}

/// 后台转换任务：把一批行转换好后送回主线程。
///
/// 需求 AC-L3：「转换在后台完成，未就绪时先显示原文，就绪后自动刷新」。
/// 这里只提供**任务描述**，线程编排在 `worker` 里。
#[cfg(test)]
#[derive(Debug, Clone)]
pub struct ConvertJob {
    /// 要转换的行。
    pub lines: Vec<String>,
    /// 方向。
    pub direction: ChineseConversion,
}

#[cfg(test)]
impl ConvertJob {
    /// 是否值得起一个任务（无方向或全空时返回 `false`，省掉一次线程通信）。
    #[cfg(test)]
    pub fn is_worth_doing(&self) -> bool {
        self.direction.is_active() && self.lines.iter().any(|l| !l.is_empty())
    }
}

/// 共享的转换器句柄（`Arc` 包一层，UI 与后台线程共用）。
pub type SharedConverter = Arc<ChineseConverter>;

/// 建一个共享转换器。
pub fn shared(direction: ChineseConversion) -> SharedConverter {
    Arc::new(ChineseConverter::new(direction))
}

/// 歌词层自检：确认拿到了 `meowody-core` 的唯一定义。
#[cfg(test)]
pub fn convert_layer_ready() -> i32 {
    SHORT_EDGE_EPX
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- 方向解析 ----

    #[test]
    fn parses_direction_strings() {
        assert_eq!(ChineseConversion::parse("none"), ChineseConversion::None);
        assert_eq!(ChineseConversion::parse(""), ChineseConversion::None);
        assert_eq!(ChineseConversion::parse("Traditional"), ChineseConversion::Traditional);
        assert_eq!(ChineseConversion::parse(" simplified "), ChineseConversion::Simplified);
        assert_eq!(ChineseConversion::parse("unknown"), ChineseConversion::None);
    }

    #[test]
    fn is_active_reflects_direction() {
        assert!(!ChineseConversion::None.is_active());
        assert!(ChineseConversion::Traditional.is_active());
        assert!(ChineseConversion::Simplified.is_active());
    }

    // ---- 无转换 ----

    #[test]
    fn none_direction_returns_input_verbatim() {
        let c = ChineseConverter::new(ChineseConversion::None);
        assert_eq!(c.convert("汉字"), "汉字");
        assert_eq!(c.convert(""), "");
        assert_eq!(c.convert("hello"), "hello");
    }

    #[test]
    fn empty_text_is_safe() {
        for d in [
            ChineseConversion::None,
            ChineseConversion::Traditional,
            ChineseConversion::Simplified,
        ] {
            assert_eq!(ChineseConverter::new(d).convert(""), "");
        }
    }

    // ---- 假名豁免（AC-L3 末句）----

    /// **AC-L3 的核心**：含假名的日文行原样显示，不做转换。
    #[test]
    fn kana_lines_are_returned_verbatim() {
        let c = ChineseConverter::new(ChineseConversion::Traditional);
        let ja = "君のことが好きだと叫びたい";
        assert_eq!(c.convert(ja), ja, "含假名必须原样返回");
    }

    #[test]
    fn kana_check_happens_before_conversion() {
        let c = ChineseConverter::new(ChineseConversion::Simplified);
        let ja = "まだまだ（ドキドキ）";
        assert_eq!(c.convert(ja), ja);
    }

    // ---- 实际转换 ----

    /// 简体 → 繁体（这几个字是确定的映射，任何 OpenCC 词典都一致）。
    #[test]
    fn converts_simplified_to_traditional() {
        let c = ChineseConverter::new(ChineseConversion::Traditional);
        let out = c.convert("这个汉字转换测试");
        assert_ne!(out, "这个汉字转换测试", "繁简转换应改变文本");
        // 「这个」→「這個」、「汉字」→「漢字」
        assert!(out.contains('這'), "「这」应转为「這」，实际 {out}");
        assert!(out.contains('漢'), "「汉」应转为「漢」，实际 {out}");
    }

    /// 繁体 → 简体（反向）。
    #[test]
    fn converts_traditional_to_simplified() {
        let c = ChineseConverter::new(ChineseConversion::Simplified);
        let out = c.convert("這個漢字");
        assert!(out.contains('这'), "「這」应转为「这」，实际 {out}");
        assert!(out.contains('汉'), "「漢」应转为「汉」，实际 {out}");
    }

    /// 已经是目标字形时不应改动。
    #[test]
    fn idempotent_on_already_converted_text() {
        let c = ChineseConverter::new(ChineseConversion::Traditional);
        let once = c.convert("这个汉字");
        let twice = c.convert(&once);
        assert_eq!(once, twice, "转换应幂等");
    }

    /// 纯拉丁文本不受影响。
    #[test]
    fn latin_text_is_untouched() {
        let c = ChineseConverter::new(ChineseConversion::Traditional);
        assert_eq!(c.convert("hello world"), "hello world");
    }

    // ---- 缓存 ----

    #[test]
    fn cache_returns_same_result() {
        let c = ChineseConverter::new(ChineseConversion::Traditional);
        let a = c.convert("这个汉字");
        let b = c.convert("这个汉字");
        assert_eq!(a, b);
        // 缓存里应该有这一条
        let cache = c.cache.lock().unwrap();
        assert!(
            cache
                .get(&(ChineseConversion::Traditional, "这个汉字".to_string()))
                .is_some()
        );
    }

    /// 缓存必须有界：塞超过容量后条目数不超上限。
    #[test]
    fn cache_is_bounded() {
        let c = ChineseConverter::new(ChineseConversion::Traditional);
        for i in 0..(CACHE_CAPACITY + 100) {
            c.convert(&format!("测试{i}"));
        }
        let cache = c.cache.lock().unwrap();
        assert!(
            cache.map.len() <= CACHE_CAPACITY,
            "缓存条目 {} 超过上限 {CACHE_CAPACITY}",
            cache.map.len()
        );
        assert!(cache.order.len() <= CACHE_CAPACITY);
    }

    /// 换方向后旧缓存被清空（避免内存持续增长）。
    #[test]
    fn changing_direction_clears_cache() {
        let c = ChineseConverter::new(ChineseConversion::Traditional);
        c.convert("这个汉字");
        assert!(!c.cache.lock().unwrap().map.is_empty());
        c.set_direction(ChineseConversion::Simplified);
        assert!(c.cache.lock().unwrap().map.is_empty());
        assert_eq!(c.direction(), ChineseConversion::Simplified);
    }

    /// 设成同一个方向不清缓存（避免无谓抖动）。
    #[test]
    fn setting_same_direction_keeps_cache() {
        let c = ChineseConverter::new(ChineseConversion::Traditional);
        c.convert("这个汉字");
        let before = c.cache.lock().unwrap().map.len();
        c.set_direction(ChineseConversion::Traditional);
        assert_eq!(c.cache.lock().unwrap().map.len(), before);
    }

    // ---- 批量 ----

    #[test]
    fn convert_lines_preserves_order_and_kana_exemption() {
        let c = ChineseConverter::new(ChineseConversion::Traditional);
        let lines = vec!["这个汉字".to_string(), "君の歌".to_string(), "".to_string()];
        let out = c.convert_lines(&lines);
        assert_eq!(out.len(), 3);
        assert!(out[0].contains('這'));
        assert_eq!(out[1], "君の歌", "含假名原样");
        assert_eq!(out[2], "");
    }

    // ---- 任务描述 ----

    #[test]
    fn convert_job_worthiness() {
        let none = ConvertJob {
            lines: vec!["a".into()],
            direction: ChineseConversion::None,
        };
        assert!(!none.is_worth_doing());
        let empty = ConvertJob {
            lines: vec!["".into(), "".into()],
            direction: ChineseConversion::Traditional,
        };
        assert!(!empty.is_worth_doing());
        let ok = ConvertJob {
            lines: vec!["汉字".into()],
            direction: ChineseConversion::Traditional,
        };
        assert!(ok.is_worth_doing());
    }

    #[test]
    fn layer_ready_returns_core_value() {
        assert_eq!(convert_layer_ready(), SHORT_EDGE_EPX);
    }
}
