# Meowody 第三方组件与致谢说明

Meowody 本身以 GNU General Public License v3.0 only（`GPL-3.0-only`）发布。本文件汇总项目中使用的第三方组件、参考实现与致谢信息；各第三方组件仍适用其各自的许可证。

## 1. 设计启发与代码复用

特别感谢 **AF-Desktop** 及其前代 **AF Media Bar**（作者 AmorFate）在任务栏媒体条交互与界面设计上给予 Meowody 的启发，以及 AmorFate 的开源分享：

- AF-Desktop（Rust 版本）：<https://github.com/af-desktop/AF-Desktop>，GPL-3.0-only。
- 旧版 AF Media Bar：MIT License。

Meowody 不是 AF-Desktop 的官方版本，与 AmorFate 不存在隶属、合作或背书关系。

### 1.1 AF-Desktop 代码复用（GPL-3.0-only，commit `4551aff`）

自 v2.7.0 起，Meowody 的 SMTC 子进程隔离、可靠性增强与通用多会话来源选择部分复用/改编了 AF-Desktop commit `4551aff` 的源码。AF-Desktop 的版权归 AmorFate 及贡献者所有，按 GPL-3.0-only 许可使用；Meowody 的修改同样以 GPL-3.0-only 发布。原始 AF-Desktop 的 `.rs` 文件未含 SPDX 头，本仓库中直接改编的每个文件均在顶部补充了 `SPDX-License-Identifier: GPL-3.0-only` 与“改编自 af-desktop/AF-Desktop commit `4551aff`”的来源注释，未改标为纯 YunQian 版权：

- `crates/meowody-media/src/recovery.rs`：改编自 `crates/af-media/src/smtc_recovery.rs` 的 `RecoveryPolicy`（60 秒滑动窗口、5 次熔断、30 秒半开探测、200/1000/3000/10000ms 退避）；时间源改为调用方传入单调毫秒。
- `crates/meowody-media/src/diagnostic_gate.rs`：改编自 `apps/af-runtime/src/media/independent.rs` 中的 `DiagnosticGate`（同阶段 60 秒限频与恢复补记）。
- `crates/meowody-media/src/smtc_protocol.rs`：改编自 `apps/af-runtime/src/smtc_protocol.rs` 的 13 字节帧头、长度限额与请求/响应/事件模型；改为同步 `std` I/O 并加入 Meowody 的 `WireSession`、`generation` 与诊断事件。
- `crates/meowody-media/src/smtc_ipc.rs`：改编自 `crates/af-wire/src/security.rs` 与 `apps/af-runtime/src/smtc.rs` 的登录 SID、SDDL 安全描述符、命名管道创建/连接与对端 PID/SID 校验；改为 `windows` 同步封装的 `FILE_FLAG_OVERLAPPED` I/O。
- `crates/meowody-media/src/smtc_worker.rs`：改编自 `apps/af-runtime/src/smtc_worker.rs` 与 `apps/af-runtime/src/winrt.rs` 的子进程骨架、父进程看门、MTA apartment、异步取消守卫、捕获版本双检、`last_good` 回退、缩略图流关闭/短读校验与 512px JPEG 压缩流水线；通用多会话枚举（`GetSessions()` 最多 64 个会话、目录 revision 与 track revision 双检）改编自同文件 `capture_sessions` 一带的实现。
- `crates/meowody-media/src/smtc_client.rs`：改编自 `apps/af-runtime/src/smtc.rs` 的 JobObject 托管、看门退避/熔断、独立读帧线程、请求超时与诊断限频，并使用通用多会话目录决定当前来源；主进程保留 Meowody 的封面缓存与残影状态机。
- `crates/meowody-media/src/directory.rs`：改编自 `crates/af-media/src/lib.rs` 的 `Candidate`、`Policy`、`SelectionMode`、`Observation`、`Selection` 与 `Directory`（自动优先正在播放、最近会话优先、偏好应用、白名单、缺失来源 3 秒宽限与 key 迁移）；已剥离 netease/kugou 等播放器专用别名与浏览器名单，改为任何来源通用的归一化规则。
- `crates/meowody-media/src/smtc.rs`：`normalize_timeline`、`source_id` 与 15 秒外推封顶分别改编自 `apps/af-runtime/src/smtc.rs`、`crates/af-media/src/lib.rs` 与 `apps/af-host/src/native/media.rs`；`ArtworkTracker` 为 Meowody 既有实现。
- `crates/meowody-media/src/artwork.rs`：封面解码的 `image::Limits` 限额思路参考 `apps/af-runtime/src/smtc_worker.rs` 的 `MAX_ARTWORK_DECODE_DIM`/`MAX_ARTWORK_DECODE_ALLOC` 设置；仅采用限额思路，输出仍保持 Meowody 的 RGBA8 透明通道。

上述复用不改变 Lyricify-Lyrics-Helper（Apache-2.0）在第 2 节的归属，也不代表 Meowody 与 AmorFate 存在隶属、合作或背书关系。

### 1.2 歌词子系统代码复用（GPL-3.0-only，commit `4551aff`，v2.8.0 起）

自 v2.8.0 起，歌词子系统的解析底座、在线源纯解析、仲裁调度与纯视图算法复用/改编自 AF-Desktop commit `4551aff` 的 `crates/af-lyrics`、`apps/af-runtime/src/lyrics`、`crates/af-contract/src/lyrics.rs`、`apps/af-cli/src/lyrics/retrieval_replay.rs` 与 `crates/af-widgets/src/lyric_view.rs`。AF-Desktop 的版权归 AmorFate 及贡献者所有，按 GPL-3.0-only 许可使用；Meowody 的修改同样以 GPL-3.0-only 发布。每个复用/改编文件顶部均补有 `// SPDX-License-Identifier: GPL-3.0-only` 与“源自/改编自 af-desktop/AF-Desktop commit `4551aff` 的 <原路径>”注释，未改标为纯 YunQian 版权。已剥离 AF 的代理池、`crate::http`/tokio 服务宿主、自动更新、诊断包导出、进程内存读取、LRCLIB、Apple Music 译名二轮解析与 GPU 特效管线；保留 Meowody 的艺术家硬匹配、网易云三级端点链、竖排/渐隐/柔罩/海报兜底与「无逐字源不伪造」口径。

**实际复用/改编 AF 文件清单（Meowody 路径 ← AF-Desktop 原路径，均位于 commit `4551aff`）：**

统一歌词纯逻辑库（`crates/meowody-lyrics/src/af_lyrics/` ← `crates/af-lyrics/src/`）：
- `mod.rs` ← `lib.rs`（限额与 `ParseError`、文档模型、伴随译文 500ms 容差；未移植 `lrclib.rs`、`netease.rs`、`simplified.rs`，其中简体归一改用 Meowody 既有的 opencc-jieba-rs 适配器 `af_lyrics/simplified.rs`）
- `encoding.rs`、`html.rs`、`container.rs`、`container/qrc_cipher.rs`、`timed.rs`、`subtitles.rs`、`ttml.rs`、`bilingual.rs`、`content.rs`、`base64.rs`、`similarity.rs`、`online_metadata.rs`、`retrieval.rs`、`retrieval/tests.rs`、`arbitration.rs`、`local.rs`、`local/scoring.rs`、`local/tests.rs`、`qqmusic.rs`、`kugou.rs`、`kugou/tests.rs`、`soda.rs`、`soda/tests.rs`（同名文件一一对应）

在线源匿名端点适配与取词编排（`crates/meowody-lyrics/src/`）：
- `online/qqmusic.rs` ← `apps/af-runtime/src/lyrics/qqmusic.rs`（搜索 2s / 逐字 2.5s / songmid 回退 1.25s / 罗马音 6s 上限与匿名 GetSession 20 分钟缓存，改接 reqwest 与 Ticket 取消）
- `online/kugou.rs` ← `apps/af-runtime/src/lyrics/kugou.rs`（搜索 2s、候选与 KRC 下载各 1.35s）
- `online/soda.rs` ← `apps/af-runtime/src/lyrics/soda.rs`（搜索 2s、详情 2.5s）
- `pipeline.rs` ← `apps/af-runtime/src/lyrics/coordinator.rs`（提前收口、逐字优先、1.5s 竞速窗口、ProvisionalSink 渐进发布、本地兜底的纯编排逻辑；不改 Meowody 状态机）
- `worker.rs`、`lrc.rs`、`line_filter.rs` 中新增/改编部分 ← `crates/af-lyrics/src/retrieval.rs`、`lib.rs`、`content.rs`（词段模型、取消票据、2→30s 退避/10 次上限、64 条/4MiB 有词 LRU、update_provisional、信息行词表与头尾推断）
- `document.rs` ← `crates/af-lyrics/src/lib.rs`（AF 文档模型到 Meowody `Lyrics` 的桥接与内容五态分类）
- `diagnostics.rs` ← `crates/af-contract/src/lyrics.rs`（`Snapshot` / `Target` / `State` / `SourceTestResult` 契约与本地诊断渲染）
- `retrieval_replay.rs` ← `apps/af-cli/src/lyrics/retrieval_replay.rs`（JSON fixture 确定性回放，提供 `src/fixtures/replay/*.json` 回归样本）

歌词视图纯算法（`crates/meowody-render/`）：
- `src/lyric_view.rs` ← `crates/af-widgets/src/lyric_view.rs`（弹簧积分另参考 `crates/af-motion/src/lib.rs`，对比度公式参考 `crates/af-skin/src/hct.rs`；词段/字形进度、长行慢滚、4 轴微动效、按需唤醒、对比度 ≥4.5、矮槽三级压缩，改为纯函数、不依赖 GPUI/AF 类型）
- `src/text.rs`、`src/vertical.rs` 中新增/改编部分 ← 同文件的词段进度接入、自动对比度与矮槽布局辅助

上述复用不改变第 2 节 Lyricify-Lyrics-Helper（Apache-2.0）的归属，两套署名并存。

### 1.3 酷狗播放时钟代码复用（GPL-3.0-only，commit `4551aff`，v2.8.0 增强）

为修正酷狗音乐在任务栏歌词与进度上的不同步（酷狗 SMTC `TimelineProperties` 在本机恒报 0），经用户明确授权放开「不读进程内存」限制（仅限酷狗播放位置同步），整体移植/改编了 AF-Desktop commit `4551aff` 的酷狗只读播放时钟。所有 Win32 调用均为只读（`ReadProcessMemory` / `VirtualQueryEx` / Toolhelp 模块枚举），不写进程内存、不注入、不读注册表或浏览器数据。文件头均保留 SPDX 与来源注释，原版权归 AmorFate 及贡献者所有：

- `crates/meowody-media/src/kugou/adapter.rs` ← `apps/af-runtime/src/kugou.rs`（PE 构建指纹布局、双读一致校验、私有内存时长扫描、签名回退；按本机酷狗 `20.1.75.28047` 适配了主进程单例根指针校验与 `kgplayer.dll + 0x3949f8` 的 f64 秒进度读取）
- `crates/meowody-media/src/kugou/media_kugou.rs` ← `apps/af-runtime/src/media/kugou.rs`（酷狗独立读数与 SMTC 优先合并）
- `crates/meowody-media/src/kugou/independent.rs` ← `apps/af-runtime/src/media/independent.rs`（`SmtcFirstMerge`、`ProcessIdentity`、`Continuity` 合并状态机）
- `crates/meowody-media/src/kugou/process_reader.rs` ← `apps/af-runtime/src/process_reader.rs`（只读句柄与模块快照）
- `crates/meowody-media/src/kugou/process_info.rs` ← `apps/af-runtime/src/process_info.rs`（进程枚举与 PE 指纹辅助）
- `crates/meowody-media/src/kugou/media_worker.rs` ← `apps/af-runtime/src/media_worker.rs`（100ms 单任务轮询，改为 `std::thread` 实现）
- `crates/meowody-media/src/kugou/kugou_sig.rs` ← `crates/af-media/src/kugou_sig.rs`（酷狗 x64 PE32+ 模块内存布局签名解析）
- `crates/meowody-media/src/kugou/contract_media.rs` ← `crates/af-contract/src/media.rs`（`MediaSession` / `Timeline` / `Playback` / `Track` 等数据结构）

## 2. 参考实现

### Lyricify-Lyrics-Helper（Apache-2.0）

`crates/meowody-lyrics/src/lrc.rs` 中的 LRC 逐字符解析状态机，以及 `crates/meowody-lyrics/src/qrc.rs` 中的 QRC 解密实现，移植/参考自 [WXRIW/Lyricify-Lyrics-Helper](https://github.com/WXRIW/Lyricify-Lyrics-Helper) 的 `Parsers/LrcParser.cs`、`Helpers/OffsetHelper.cs` 与 `Decrypter.cs`。该项目采用 Apache License 2.0；许可证全文见 [LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt)。相关源文件已保留原项目的归属说明。

### 歌词来源

在线歌词搜索功能通过公开接口访问第三方歌词服务：默认启用网易云音乐与 QQ 音乐；酷狗音乐与汽水音乐已适配，默认关闭、可在设置中手动开启。这些服务的名称、歌词内容与相关数据的权利归各自权利人所有；本项目不声称对这些内容拥有任何权利。第三方接口可能变更、限流或不可用（酷狗/汽水等匿名端点在特定网络环境下可能返回空响应），本项目不保证检索结果长期可用。项目本身不内置任何歌词内容。

## 3. Rust 依赖组件

以下列表由 `cargo metadata` 生成，覆盖当前 `Cargo.lock` 解析出的全部第三方依赖（不包括 Meowody 自身的 workspace crates）。每个依赖的版权归其各自作者所有，并按其声明的许可证使用。

### 3.1 许可证文件收集与随附分发

- 构建时由 `tools/collect-licenses.ps1`（`tools/build.ps1` 会自动调用）通过 `cargo metadata` 遍历全部 Cargo registry 依赖，收集各依赖源码包根目录下的 `LICENSE*`、`LICENCE*`、`NOTICE*`、`COPYING*`、`COPYRIGHT*`、`UNLICENSE*` 等许可证/声明文件，输出到 `target/third-party-licenses/`，并生成逐包索引 `INDEX.md`。
- 安装包会将该目录整体安装到 `{app}\THIRD-PARTY-LICENSES\`；如果目录缺失，Inno Setup 编译会失败，避免发布缺少依赖许可证的安装包。
- 当前 379 个依赖中，358 个包随源码附带许可证/声明文件（共 667 个文件）；其余 21 个包未随附独立文件（`block2`、`dispatch2`、`harfrust`、`jni`、`jni-macros`、`jni-sys-macros`、`libappindicator-sys`、`objc2`、`objc2-app-kit`、`objc2-core-foundation`、`objc2-core-graphics`、`objc2-encode`、`objc2-foundation`、`profiling`、`rustls-platform-verifier-android`、`uiautomation`、`uiautomation_derive`、`valuable`、`webview2-com`、`webview2-com-macros`、`webview2-com-sys`）。这些包按各自 `Cargo.toml` 声明的 SPDX 许可证使用，具体清单由构建时生成的 `INDEX.md` 记录。
- 项目已随附所有实际出现的许可证的标准全文：
  - Apache License 2.0：[LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt)（含 LLVM exception 的文本另见 [LICENSES/LLVM-exception.txt](LICENSES/LLVM-exception.txt)）
  - MIT：[LICENSES/MIT.txt](LICENSES/MIT.txt)
  - ISC：[LICENSES/ISC.txt](LICENSES/ISC.txt)
  - Zlib：[LICENSES/Zlib.txt](LICENSES/Zlib.txt)
  - BSD-2-Clause：[LICENSES/BSD-2-Clause.txt](LICENSES/BSD-2-Clause.txt)
  - BSD-3-Clause：[LICENSES/BSD-3-Clause.txt](LICENSES/BSD-3-Clause.txt)
  - Unlicense：[LICENSES/Unlicense.txt](LICENSES/Unlicense.txt)
  - 0BSD：[LICENSES/0BSD.txt](LICENSES/0BSD.txt)
  - Unicode-3.0：[LICENSES/Unicode-3.0.txt](LICENSES/Unicode-3.0.txt)
  - MPL-2.0：[LICENSES/MPL-2.0.txt](LICENSES/MPL-2.0.txt)（`option-ext`）
  - CDLA-Permissive-2.0：[LICENSES/CDLA-Permissive-2.0.txt](LICENSES/CDLA-Permissive-2.0.txt)（`webpki-root-certs`）
- 同时提供多种许可证选项的依赖，Meowody 按 `license` 字段所列的任一适用许可证使用；完整 SPDX 表达式列在下表中。

| 组件 | 版本 | 许可证（SPDX） |
| --- | --- | --- |
| `adler2` | 2.0.1 | 0BSD OR MIT OR Apache-2.0 |
| `aho-corasick` | 1.1.5 | Unlicense OR MIT |
| `allocator-api2` | 0.2.22 | MIT OR Apache-2.0 |
| `arrayvec` | 0.7.9 | MIT OR Apache-2.0 |
| `async-compression` | 0.4.54 | MIT OR Apache-2.0 |
| `atk` | 0.19.0 | MIT |
| `atk-sys` | 0.19.0 | MIT |
| `atomic-waker` | 1.1.2 | Apache-2.0 OR MIT |
| `autocfg` | 1.5.1 | Apache-2.0 OR MIT |
| `base64` | 0.23.1 | MIT OR Apache-2.0 |
| `bit-set` | 0.10.0 | Apache-2.0 OR MIT |
| `bit-vec` | 0.9.1 | Apache-2.0 OR MIT |
| `bitflags` | 2.13.2 | MIT OR Apache-2.0 |
| `block2` | 0.6.2 | MIT |
| `bumpalo` | 3.20.4 | MIT OR Apache-2.0 |
| `bytecount` | 0.6.9 | Apache-2.0/MIT |
| `bytemuck` | 1.25.2 | Zlib OR Apache-2.0 OR MIT |
| `bytemuck_derive` | 1.12.1 | Zlib OR Apache-2.0 OR MIT |
| `byteorder-lite` | 0.1.0 | Unlicense OR MIT |
| `bytes` | 1.12.2 | MIT |
| `cairo-rs` | 0.22.11 | MIT |
| `cairo-sys-rs` | 0.22.9 | MIT |
| `cc` | 1.12.0 | MIT OR Apache-2.0 |
| `cfg_aliases` | 0.2.2 | MIT |
| `cfg-expr` | 0.20.11 | MIT OR Apache-2.0 |
| `cfg-if` | 1.0.5 | MIT OR Apache-2.0 |
| `cipher` | 0.5.2 | MIT OR Apache-2.0 |
| `codespan-reporting` | 0.13.1 | Apache-2.0 |
| `combine` | 4.6.9 | MIT |
| `compression-codecs` | 0.4.49 | MIT OR Apache-2.0 |
| `compression-core` | 0.4.34 | MIT OR Apache-2.0 |
| `core_detect` | 1.0.0 | MIT/Apache-2.0 |
| `core_maths` | 0.1.1 | MIT |
| `core-foundation` | 0.10.1 | MIT OR Apache-2.0 |
| `core-foundation-sys` | 0.8.7 | MIT OR Apache-2.0 |
| `cosmic-text` | 0.19.0 | MIT OR Apache-2.0 |
| `crc32fast` | 1.5.6 | MIT OR Apache-2.0 |
| `crossbeam-channel` | 0.5.17 | MIT OR Apache-2.0 |
| `crossbeam-deque` | 0.8.8 | MIT OR Apache-2.0 |
| `crossbeam-epoch` | 0.9.21 | MIT OR Apache-2.0 |
| `crossbeam-utils` | 0.8.23 | MIT OR Apache-2.0 |
| `crunchy` | 0.2.4 | MIT |
| `crypto-common` | 0.2.2 | MIT OR Apache-2.0 |
| `deranged` | 0.5.9 | MIT OR Apache-2.0 |
| `des` | 0.9.0 | MIT OR Apache-2.0 |
| `directories` | 6.0.0 | MIT OR Apache-2.0 |
| `dirs` | 7.0.0 | MIT OR Apache-2.0 |
| `dirs-sys` | 0.5.0 | MIT OR Apache-2.0 |
| `dispatch2` | 0.3.1 | Zlib OR Apache-2.0 OR MIT |
| `displaydoc` | 0.2.7 | MIT OR Apache-2.0 |
| `document-features` | 0.2.12 | MIT OR Apache-2.0 |
| `dpi` | 0.1.2 | Apache-2.0 AND MIT |
| `either` | 1.19.0 | MIT OR Apache-2.0 |
| `encoding_rs` | 0.8.44 | (Apache-2.0 OR MIT) AND BSD-3-Clause |
| `equivalent` | 1.0.3 | Apache-2.0 OR MIT |
| `etagere` | 0.3.1 | MIT OR Apache-2.0 |
| `euclid` | 0.22.14 | MIT OR Apache-2.0 |
| `fdeflate` | 0.3.7 | MIT OR Apache-2.0 |
| `field-offset` | 0.3.6 | MIT OR Apache-2.0 |
| `find-msvc-tools` | 0.1.16 | MIT OR Apache-2.0 |
| `flate2` | 1.1.11 | MIT OR Apache-2.0 |
| `fnv` | 1.0.7 | Apache-2.0 / MIT |
| `foldhash` | 0.2.0 | Zlib |
| `font-types` | 0.11.3 | MIT OR Apache-2.0 |
| `font-types` | 0.12.7 | MIT OR Apache-2.0 |
| `fontconfig-parser` | 0.5.8 | MIT |
| `fontdb` | 0.23.0 | MIT |
| `form_urlencoded` | 1.2.3 | MIT OR Apache-2.0 |
| `futures-channel` | 0.3.34 | MIT OR Apache-2.0 |
| `futures-core` | 0.3.34 | MIT OR Apache-2.0 |
| `futures-executor` | 0.3.34 | MIT OR Apache-2.0 |
| `futures-io` | 0.3.34 | MIT OR Apache-2.0 |
| `futures-macro` | 0.3.34 | MIT OR Apache-2.0 |
| `futures-sink` | 0.3.34 | MIT OR Apache-2.0 |
| `futures-task` | 0.3.34 | MIT OR Apache-2.0 |
| `futures-util` | 0.3.34 | MIT OR Apache-2.0 |
| `gdk` | 0.19.0 | MIT |
| `gdk-pixbuf` | 0.22.11 | MIT |
| `gdk-pixbuf-sys` | 0.22.9 | MIT |
| `gdk-sys` | 0.19.0 | MIT |
| `getrandom` | 0.2.17 | MIT OR Apache-2.0 |
| `gio` | 0.22.11 | MIT |
| `gio-sys` | 0.22.11 | MIT |
| `glib` | 0.22.11 | MIT |
| `glib-macros` | 0.22.11 | MIT |
| `glib-sys` | 0.22.11 | MIT |
| `glyphon` | 0.12.0 | MIT OR Apache-2.0 OR Zlib |
| `gobject-sys` | 0.22.9 | MIT |
| `gpu-allocator` | 0.28.0 | MIT OR Apache-2.0 |
| `gtk` | 0.19.0 | MIT |
| `gtk-sys` | 0.19.0 | MIT |
| `gtk3-macros` | 0.19.0 | MIT |
| `h2` | 0.4.21 | MIT |
| `half` | 2.7.1 | MIT OR Apache-2.0 |
| `harfrust` | 0.5.2 | MIT |
| `hashbrown` | 0.16.1 | MIT OR Apache-2.0 |
| `hashbrown` | 0.17.2 | MIT OR Apache-2.0 |
| `heck` | 0.5.0 | MIT OR Apache-2.0 |
| `http` | 1.6.0 | MIT OR Apache-2.0 |
| `http-body` | 1.1.0 | MIT |
| `http-body-util` | 0.1.5 | MIT |
| `httparse` | 1.10.1 | MIT OR Apache-2.0 |
| `hybrid-array` | 0.4.16 | MIT OR Apache-2.0 |
| `hyper` | 1.13.0 | MIT |
| `hyper-rustls` | 0.27.10 | Apache-2.0 OR ISC OR MIT |
| `hyper-util` | 0.1.21 | MIT |
| `icu_collections` | 2.4.0 | Unicode-3.0 |
| `icu_locale_core` | 2.4.0 | Unicode-3.0 |
| `icu_normalizer` | 2.4.0 | Unicode-3.0 |
| `icu_normalizer_data` | 2.4.0 | Unicode-3.0 |
| `icu_properties` | 2.4.0 | Unicode-3.0 |
| `icu_properties_data` | 2.4.0 | Unicode-3.0 |
| `icu_provider` | 2.4.0 | Unicode-3.0 |
| `idna` | 1.1.0 | MIT OR Apache-2.0 |
| `idna_adapter` | 1.2.2 | Apache-2.0 OR MIT |
| `image` | 0.25.10 | MIT OR Apache-2.0 |
| `image-webp` | 0.2.5 | MIT OR Apache-2.0 |
| `indexmap` | 2.14.2 | Apache-2.0 OR MIT |
| `inout` | 0.2.6 | MIT OR Apache-2.0 |
| `ipnet` | 2.12.3 | MIT OR Apache-2.0 |
| `itoa` | 1.0.19 | MIT OR Apache-2.0 |
| `jni` | 0.22.4 | MIT OR Apache-2.0 |
| `jni-macros` | 0.22.4 | MIT OR Apache-2.0 |
| `jni-sys` | 0.4.1 | MIT OR Apache-2.0 |
| `jni-sys-macros` | 0.4.1 | MIT OR Apache-2.0 |
| `js-sys` | 0.3.107 | MIT OR Apache-2.0 |
| `keyboard-types` | 0.8.3 | MIT OR Apache-2.0 |
| `lazy_static` | 1.5.1 | MIT OR Apache-2.0 |
| `libappindicator` | 0.10.0 | Apache-2.0 OR MIT |
| `libappindicator-sys` | 0.10.0 | Apache-2.0 OR MIT |
| `libc` | 0.2.191 | MIT OR Apache-2.0 |
| `libloading` | 0.8.9 | ISC |
| `libloading` | 0.9.1 | ISC |
| `libm` | 0.2.16 | MIT |
| `libredox` | 0.1.25 | MIT |
| `linebender_resource_handle` | 0.1.1 | Apache-2.0 OR MIT |
| `litemap` | 0.8.3 | Unicode-3.0 |
| `litrs` | 1.1.0 | MIT OR Apache-2.0 |
| `lock_api` | 0.4.14 | MIT OR Apache-2.0 |
| `log` | 0.4.35 | MIT OR Apache-2.0 |
| `lru` | 0.16.4 | MIT |
| `matchers` | 0.2.0 | MIT |
| `memchr` | 2.8.3 | Unlicense OR MIT |
| `memmap2` | 0.9.12 | MIT OR Apache-2.0 |
| `memoffset` | 0.9.1 | MIT |
| `mime` | 0.3.18 | MIT OR Apache-2.0 |
| `miniz_oxide` | 0.8.9 | MIT OR Zlib OR Apache-2.0 |
| `miniz_oxide` | 0.9.1 | MIT OR Zlib OR Apache-2.0 |
| `mio` | 1.2.5 | MIT |
| `moxcms` | 0.8.1 | BSD-3-Clause OR Apache-2.0 |
| `muda` | 0.22.0 | Apache-2.0 OR MIT |
| `multiversion_no_op` | 1.0.0 | Apache-2.0 OR MIT |
| `naga` | 30.0.2 | MIT OR Apache-2.0 |
| `naga-types` | 30.0.2 | MIT OR Apache-2.0 |
| `nu-ansi-term` | 0.50.3 | MIT |
| `num-complex` | 0.4.6 | MIT OR Apache-2.0 |
| `num-conv` | 0.2.2 | MIT OR Apache-2.0 |
| `num-integer` | 0.1.47 | MIT OR Apache-2.0 |
| `num-traits` | 0.2.19 | MIT OR Apache-2.0 |
| `objc2` | 0.6.5 | MIT |
| `objc2-app-kit` | 0.3.2 | Zlib OR Apache-2.0 OR MIT |
| `objc2-core-foundation` | 0.3.2 | Zlib OR Apache-2.0 OR MIT |
| `objc2-core-graphics` | 0.3.2 | Zlib OR Apache-2.0 OR MIT |
| `objc2-encode` | 4.1.0 | MIT |
| `objc2-foundation` | 0.3.2 | MIT |
| `once_cell` | 1.21.4 | MIT OR Apache-2.0 |
| `opencc-jieba-rs` | 0.9.0 | MIT |
| `openssl-probe` | 0.2.2 | MIT OR Apache-2.0 |
| `option-ext` | 0.2.0 | MPL-2.0 |
| `ordered-float` | 5.5.1 | MIT |
| `pango` | 0.22.9 | MIT |
| `pango-sys` | 0.22.11 | MIT |
| `parking_lot` | 0.12.5 | MIT OR Apache-2.0 |
| `parking_lot_core` | 0.9.12 | MIT OR Apache-2.0 |
| `percent-encoding` | 2.3.2 | MIT OR Apache-2.0 |
| `pin-project-lite` | 0.2.19 | Apache-2.0 OR MIT |
| `pkg-config` | 0.3.34 | MIT OR Apache-2.0 |
| `png` | 0.18.1 | MIT OR Apache-2.0 |
| `pollster` | 1.0.3 | MIT OR Apache-2.0 |
| `portable-atomic` | 1.15.0 | Apache-2.0 OR MIT |
| `portable-atomic-util` | 0.2.8 | Apache-2.0 OR MIT |
| `potential_utf` | 0.1.6 | Unicode-3.0 |
| `powerfmt` | 0.2.1 | MIT OR Apache-2.0 |
| `presser` | 0.3.1 | MIT OR Apache-2.0 |
| `primal-check` | 0.3.4 | MIT OR Apache-2.0 |
| `proc-macro-crate` | 3.5.0 | MIT OR Apache-2.0 |
| `proc-macro2` | 1.0.107 | MIT OR Apache-2.0 |
| `profiling` | 1.0.18 | MIT OR Apache-2.0 |
| `pxfm` | 0.1.30 | BSD-3-Clause OR Apache-2.0 |
| `quick-error` | 2.0.1 | MIT/Apache-2.0 |
| `quote` | 1.0.47 | MIT OR Apache-2.0 |
| `range-alloc` | 0.1.5 | MIT OR Apache-2.0 |
| `rangemap` | 1.9.0 | MIT/Apache-2.0 |
| `raw-window-handle` | 0.6.2 | MIT OR Apache-2.0 OR Zlib |
| `rayon` | 1.10.0 | MIT OR Apache-2.0 |
| `rayon-core` | 1.12.1 | MIT OR Apache-2.0 |
| `read-fonts` | 0.37.0 | MIT OR Apache-2.0 |
| `read-fonts` | 0.41.0 | MIT OR Apache-2.0 |
| `realfft` | 3.5.1 | MIT |
| `redox_syscall` | 0.5.18 | MIT |
| `redox_users` | 0.5.3 | MIT |
| `regex` | 1.13.2 | MIT OR Apache-2.0 |
| `regex-automata` | 0.4.19 | MIT OR Apache-2.0 |
| `regex-syntax` | 0.8.12 | MIT OR Apache-2.0 |
| `renderdoc-sys` | 1.1.0 | MIT OR Apache-2.0 |
| `reqwest` | 0.13.5 | MIT OR Apache-2.0 |
| `ring` | 0.17.14 | Apache-2.0 AND ISC |
| `ringbuf` | 0.6.0 | MIT OR Apache-2.0 |
| `roxmltree` | 0.20.0 | MIT OR Apache-2.0 |
| `rustc_version` | 0.4.1 | MIT OR Apache-2.0 |
| `rustc-hash` | 1.1.0 | Apache-2.0/MIT |
| `rustc-hash` | 2.1.3 | Apache-2.0 OR MIT |
| `rustfft` | 6.4.1 | MIT OR Apache-2.0 |
| `rustls` | 0.23.48 | Apache-2.0 OR ISC OR MIT |
| `rustls-native-certs` | 0.8.5 | Apache-2.0 OR ISC OR MIT |
| `rustls-pki-types` | 1.16.0 | MIT OR Apache-2.0 |
| `rustls-platform-verifier` | 0.7.1 | MIT OR Apache-2.0 |
| `rustls-platform-verifier-android` | 0.2.0 | MIT OR Apache-2.0 |
| `rustls-webpki` | 0.103.17 | ISC |
| `rustversion` | 1.0.23 | MIT OR Apache-2.0 |
| `same-file` | 1.0.6 | Unlicense/MIT |
| `schannel` | 0.1.30 | MIT |
| `scopeguard` | 1.2.0 | MIT OR Apache-2.0 |
| `security-framework` | 3.7.0 | MIT OR Apache-2.0 |
| `security-framework-sys` | 2.17.0 | MIT OR Apache-2.0 |
| `self_cell` | 1.3.0 | Apache-2.0 OR GPL-2.0-only |
| `semver` | 1.0.28 | MIT OR Apache-2.0 |
| `serde` | 1.0.230 | MIT OR Apache-2.0 |
| `serde_core` | 1.0.230 | MIT OR Apache-2.0 |
| `serde_derive` | 1.0.230 | MIT OR Apache-2.0 |
| `serde_json` | 1.0.158 | MIT OR Apache-2.0 |
| `serde_spanned` | 1.1.3 | MIT OR Apache-2.0 |
| `sharded-slab` | 0.1.7 | MIT |
| `shlex` | 2.0.1 | MIT OR Apache-2.0 |
| `simd_cesu8` | 1.2.0 | Apache-2.0 OR MIT |
| `simd-adler32` | 0.3.10 | MIT |
| `simdutf8` | 0.1.5 | MIT OR Apache-2.0 |
| `skrifa` | 0.40.0 | MIT OR Apache-2.0 |
| `skrifa` | 0.44.0 | MIT OR Apache-2.0 |
| `slab` | 0.4.12 | MIT |
| `slotmap` | 1.1.1 | Zlib |
| `smallvec` | 1.16.6 | MIT OR Apache-2.0 |
| `smol_str` | 0.3.7 | MIT OR Apache-2.0 |
| `socket2` | 0.6.5 | MIT OR Apache-2.0 |
| `stable_deref_trait` | 1.2.1 | MIT OR Apache-2.0 |
| `static_assertions` | 1.1.0 | MIT OR Apache-2.0 |
| `strength_reduce` | 0.2.4 | MIT OR Apache-2.0 |
| `subtle` | 2.6.1 | BSD-3-Clause |
| `swash` | 0.2.10 | Apache-2.0 OR MIT |
| `symlink` | 0.1.0 | MIT/Apache-2.0 |
| `syn` | 2.0.119 | MIT OR Apache-2.0 |
| `syn` | 3.0.10 | MIT OR Apache-2.0 |
| `sync_wrapper` | 1.0.2 | Apache-2.0 |
| `synstructure` | 0.14.0 | MIT |
| `sys-locale` | 0.3.2 | MIT OR Apache-2.0 |
| `system-deps` | 9.0.1 | MIT OR Apache-2.0 |
| `target-lexicon` | 0.13.5 | Apache-2.0 WITH LLVM-exception |
| `thiserror` | 2.0.21 | MIT OR Apache-2.0 |
| `thiserror-impl` | 2.0.21 | MIT OR Apache-2.0 |
| `thread_local` | 1.1.10 | MIT OR Apache-2.0 |
| `time` | 0.3.55 | MIT OR Apache-2.0 |
| `time-core` | 0.1.9 | MIT OR Apache-2.0 |
| `time-macros` | 0.2.32 | MIT OR Apache-2.0 |
| `tinystr` | 0.8.5 | Unicode-3.0 |
| `tinyvec` | 1.13.3 | Zlib OR Apache-2.0 OR MIT |
| `tokio` | 1.54.1 | MIT |
| `tokio-rustls` | 0.26.6 | MIT OR Apache-2.0 |
| `tokio-util` | 0.7.20 | MIT |
| `toml` | 0.9.12+spec-1.1.0 | MIT OR Apache-2.0 |
| `toml` | 1.2.3+spec-1.1.0 | MIT OR Apache-2.0 |
| `toml_datetime` | 0.7.5+spec-1.1.0 | MIT OR Apache-2.0 |
| `toml_datetime` | 1.1.3+spec-1.1.0 | MIT OR Apache-2.0 |
| `toml_edit` | 0.25.21+spec-1.1.0 | MIT OR Apache-2.0 |
| `toml_parser` | 1.1.7+spec-1.1.0 | MIT OR Apache-2.0 |
| `toml_writer` | 1.2.0+spec-1.1.0 | MIT OR Apache-2.0 |
| `tower` | 0.5.3 | MIT |
| `tower-http` | 0.6.11 | MIT |
| `tower-layer` | 0.3.3 | MIT |
| `tower-service` | 0.3.3 | MIT |
| `tracing` | 0.1.44 | MIT |
| `tracing-appender` | 0.2.5 | MIT |
| `tracing-attributes` | 0.1.31 | MIT |
| `tracing-core` | 0.1.36 | MIT |
| `tracing-log` | 0.2.0 | MIT |
| `tracing-subscriber` | 0.3.23 | MIT |
| `transpose` | 0.2.3 | MIT OR Apache-2.0 |
| `tray-icon` | 0.27.0 | MIT OR Apache-2.0 |
| `try-lock` | 0.2.5 | MIT |
| `ttf-parser` | 0.25.1 | MIT OR Apache-2.0 |
| `typenum` | 1.20.1 | MIT OR Apache-2.0 |
| `uiautomation` | 0.25.3 | Apache-2.0 |
| `uiautomation_derive` | 0.7.11 | Apache-2.0 |
| `unicode-bidi` | 0.3.18 | MIT OR Apache-2.0 |
| `unicode-ident` | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 |
| `unicode-linebreak` | 0.1.5 | Apache-2.0 |
| `unicode-script` | 0.5.9 | MIT OR Apache-2.0 |
| `unicode-segmentation` | 1.13.3 | MIT OR Apache-2.0 |
| `unicode-width` | 0.2.3 | MIT OR Apache-2.0 |
| `untrusted` | 0.9.0 | ISC |
| `url` | 2.5.9 | MIT OR Apache-2.0 |
| `utf_types` | 1.0.0 | Apache-2.0 OR MIT |
| `utf8_iter` | 1.1.0 | Apache-2.0 OR MIT |
| `valuable` | 0.1.1 | MIT |
| `version_check` | 0.9.5 | MIT/Apache-2.0 |
| `version-compare` | 0.2.1 | MIT |
| `walkdir` | 2.5.1 | Unlicense/MIT |
| `want` | 0.3.2 | MIT |
| `wasapi` | 0.28.0 | MIT |
| `wasi` | 0.11.1+wasi-snapshot-preview1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT |
| `wasm-bindgen` | 0.2.130 | MIT OR Apache-2.0 |
| `wasm-bindgen-futures` | 0.4.80 | MIT OR Apache-2.0 |
| `wasm-bindgen-macro` | 0.2.130 | MIT OR Apache-2.0 |
| `wasm-bindgen-macro-support` | 0.2.130 | MIT OR Apache-2.0 |
| `wasm-bindgen-shared` | 0.2.130 | MIT OR Apache-2.0 |
| `web-sys` | 0.3.107 | MIT OR Apache-2.0 |
| `webpki-root-certs` | 1.0.12 | CDLA-Permissive-2.0 |
| `webview2-com` | 0.38.2 | MIT |
| `webview2-com-macros` | 0.8.1 | MIT |
| `webview2-com-sys` | 0.38.2 | MIT |
| `wgpu` | 30.0.2 | MIT OR Apache-2.0 |
| `wgpu-core` | 30.0.2 | MIT OR Apache-2.0 |
| `wgpu-core-deps-windows-linux-android` | 30.0.2 | MIT OR Apache-2.0 |
| `wgpu-hal` | 30.0.2 | MIT OR Apache-2.0 |
| `wgpu-naga-bridge` | 30.0.2 | MIT OR Apache-2.0 |
| `wgpu-types` | 30.0.2 | MIT OR Apache-2.0 |
| `winapi-util` | 0.1.11 | Unlicense OR MIT |
| `windows` | 0.61.3 | MIT OR Apache-2.0 |
| `windows` | 0.62.2 | MIT OR Apache-2.0 |
| `windows_aarch64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_aarch64_msvc` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_i686_gnu` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_i686_gnullvm` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_i686_msvc` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_x86_64_gnu` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_x86_64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_x86_64_msvc` | 0.52.6 | MIT OR Apache-2.0 |
| `windows-collections` | 0.2.0 | MIT OR Apache-2.0 |
| `windows-collections` | 0.3.2 | MIT OR Apache-2.0 |
| `windows-core` | 0.61.2 | MIT OR Apache-2.0 |
| `windows-core` | 0.62.2 | MIT OR Apache-2.0 |
| `windows-future` | 0.2.1 | MIT OR Apache-2.0 |
| `windows-future` | 0.3.2 | MIT OR Apache-2.0 |
| `windows-implement` | 0.60.2 | MIT OR Apache-2.0 |
| `windows-interface` | 0.59.3 | MIT OR Apache-2.0 |
| `windows-link` | 0.1.3 | MIT OR Apache-2.0 |
| `windows-link` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-link` | 0.2.1 | MIT OR Apache-2.0 |
| `windows-numerics` | 0.2.0 | MIT OR Apache-2.0 |
| `windows-numerics` | 0.3.1 | MIT OR Apache-2.0 |
| `windows-result` | 0.3.4 | MIT OR Apache-2.0 |
| `windows-result` | 0.4.1 | MIT OR Apache-2.0 |
| `windows-strings` | 0.4.2 | MIT OR Apache-2.0 |
| `windows-strings` | 0.5.1 | MIT OR Apache-2.0 |
| `windows-sys` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-sys` | 0.52.0 | MIT OR Apache-2.0 |
| `windows-sys` | 0.61.2 | MIT OR Apache-2.0 |
| `windows-targets` | 0.52.6 | MIT OR Apache-2.0 |
| `windows-threading` | 0.1.0 | MIT OR Apache-2.0 |
| `windows-threading` | 0.2.1 | MIT OR Apache-2.0 |
| `winnow` | 0.7.15 | MIT |
| `winnow` | 1.0.5 | MIT |
| `winresource` | 0.1.34 | MIT |
| `writeable` | 0.6.4 | Unicode-3.0 |
| `yazi` | 0.2.2 | Apache-2.0 OR MIT |
| `yoke` | 0.8.4 | Unicode-3.0 |
| `yoke-derive` | 0.8.4 | Unicode-3.0 |
| `zeno` | 0.3.3 | Apache-2.0 OR MIT |
| `zerocopy` | 0.8.66 | BSD-2-Clause OR Apache-2.0 OR MIT |
| `zerocopy-derive` | 0.8.66 | BSD-2-Clause OR Apache-2.0 OR MIT |
| `zerofrom` | 0.1.8 | Unicode-3.0 |
| `zerofrom-derive` | 0.1.8 | Unicode-3.0 |
| `zeroize` | 1.9.2 | Apache-2.0 OR MIT |
| `zerotrie` | 0.2.5 | Unicode-3.0 |
| `zerovec` | 0.11.9 | Unicode-3.0 |
| `zerovec-derive` | 0.11.7 | Unicode-3.0 |
| `zlib-rs` | 0.6.9 | Zlib |
| `zmij` | 1.0.23 | MIT |
| `zune-core` | 0.5.4 | MIT OR Apache-2.0 OR Zlib |
| `zune-jpeg` | 0.5.15 | MIT OR Apache-2.0 OR Zlib |

> 本表生成日期：2027-01-01；数据来源：`cargo metadata --offline --locked`（共 379 个 Cargo registry 依赖）。
