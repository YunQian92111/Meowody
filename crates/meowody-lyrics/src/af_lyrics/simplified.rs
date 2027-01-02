// SPDX-License-Identifier: GPL-3.0-only
//! 繁简归一的适配层（Meowody 自写，**不移植** AF 的 `simplified.rs`）。
//!
//! 移植过来的 `content.rs`（AF-Desktop commit `4551aff`）在判断信息行时要先把
//! 文本归一到简体再与词表比对。这里直接复用本 crate 既有的
//! [`crate::convert::ChineseConverter`]（opencc-jieba-rs，含假名保护），
//! 不引入 AF 的静态词表实现。

use std::borrow::Cow;
use std::sync::OnceLock;

use crate::convert::{ChineseConversion, ChineseConverter};

fn converter() -> &'static ChineseConverter {
    static INSTANCE: OnceLock<ChineseConverter> = OnceLock::new();
    INSTANCE.get_or_init(|| ChineseConverter::new(ChineseConversion::Simplified))
}

/// 转简体；含假名的日文行原样保留（由 [`ChineseConverter::convert`] 保证）。
pub(crate) fn to_simplified(text: &str) -> Cow<'_, str> {
    Cow::Owned(converter().convert(text))
}
