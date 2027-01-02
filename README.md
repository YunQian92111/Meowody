# Meowody

Meowody 是一个面向 Windows 11 的任务栏音乐媒体条：把正在播放的歌曲信息、封面、歌词和实时音频频谱直接显示在 Windows 任务栏中，并提供一个独立的设置窗口。

> 当前版本：**v2.8.0**（2027-01-02，歌词子系统升级；尚未发布，下方安装包链接仍指向最近正式版 v2.7.0）
> 许可证：[GNU General Public License v3.0 only](LICENSE)
> 平台：Windows 11 x64

**下载与获取**：[下载安装包（Meowody-2.7.0-setup.exe）](https://github.com/YunQian92111/Meowody/releases/download/v2.7.0/Meowody-2.7.0-setup.exe) · [独立可执行文件](https://github.com/YunQian92111/Meowody/releases/download/v2.7.0/meowody.exe) · [SHA256 校验值](https://github.com/YunQian92111/Meowody/releases/download/v2.7.0/SHA256SUMS.txt) · [全部版本](https://github.com/YunQian92111/Meowody/releases)

## 下载与获取

| 文件 | 说明 | 下载 |
| --- | --- | --- |
| `Meowody-2.7.0-setup.exe` | Inno Setup 安装包（推荐）；安装目录随附 `LICENSE`、`COPYRIGHT`、`THIRD-PARTY-NOTICES.md`、`LICENSES\` 与每个依赖的许可证文件 | [下载](https://github.com/YunQian92111/Meowody/releases/download/v2.7.0/Meowody-2.7.0-setup.exe) |
| `meowody.exe` | 独立可执行文件，无需安装 | [下载](https://github.com/YunQian92111/Meowody/releases/download/v2.7.0/meowody.exe) |
| `SHA256SUMS.txt` | 上述两个文件的 SHA256 校验值 | [下载](https://github.com/YunQian92111/Meowody/releases/download/v2.7.0/SHA256SUMS.txt) |

- [v2.7.0 Release 页面](https://github.com/YunQian92111/Meowody/releases/tag/v2.7.0) ｜ [最新版本](https://github.com/YunQian92111/Meowody/releases/latest) ｜ [全部历史版本](https://github.com/YunQian92111/Meowody/releases)
- 安装前请确认系统为 **Windows 11（64 位）**，具体要求见下方「系统要求」。也可按「构建」章节从源码自行编译。

## 功能

- **任务栏媒体条**：跟随系统任务栏显示歌曲标题、艺术家、封面与播放进度，适配多显示器与不同任务栏停靠方向；播放进度仅用于展示，不支持点击或拖拽跳转，避免误触改变播放位置。
- **逐字歌词**：统一解析引擎支持 LRC、QRC、KRC、YRC、SRT、ASS、TTML 与 Lyricify 行/音节格式，覆盖 UTF-8 / UTF-16 / GBK 等常见编码，提供真实词段/字形级进度、整行/逐字高亮、长行慢滚与逐格入场动画；无逐字源时不伪造逐字进度。
- **实时频谱**：通过 WASAPI loopback 捕获系统正在播放的音频，计算并绘制实时频谱。
- **系统媒体会话**：通过独立的 SMTC 工作子进程读取当前媒体信息、播放状态与时间线；子进程异常退出时由主进程退避重启并在连续失败时熔断，不拖垮任务栏界面。设置窗口的「播放来源」页可查看可用的媒体来源，支持「自动」「最近打开」「优先指定应用」三种选择方式；优先应用与手选来源通过下拉菜单选择，来源白名单通过勾选允许的应用设置；手选来源与策略会保存在本地配置中，重启后仍然生效。
- **歌词检索**：默认启用**网易云音乐 + QQ 音乐**两个在线源；**酷狗音乐 + 汽水音乐**已在设置页提供开关，默认关闭、可按需手动开启。多源仲裁结合艺术家硬匹配、版本防护与逐字优先，支持提前收口与渐进发布（先显示行级结果、随后原地升级逐字或更优结果）；可选配置本地歌词目录（支持伴随译文/音译与置信度证据）与失败退避缓存。歌词资源版权归原权利人所有。
- **外观与设置**：浅色 / 深色 / 自动主题，透明、磨砂与玻璃质感外观；独立设置窗口（基于 WebView2）。
- **隐私友好**：无遥测、无自动更新、无远程配置；需要的网络访问仅用于歌词检索。酷狗播放位置的精确同步会只读本机 `KuGou.exe` 进程内存（与 AF-Desktop commit `4551aff` 同源，不写内存、不注入、不读注册表或浏览器数据），仅用于取得真实播放位置与拖动进度条后的同步。

> 歌词说明：项目本身不内置任何歌词内容。在线歌词检索通过第三方公开接口获取，属于第三方服务；默认启用网易云音乐与 QQ 音乐，酷狗音乐与汽水音乐可在设置中手动开启（受第三方接口可用性与地区限制影响，可能返回空结果）。第三方接口可能变更、限流或不可用，本项目不保证检索结果长期可用；歌词及其相关内容的版权归原权利人所有，请遵守相应服务条款与版权规定。

## 系统要求

- Windows 11（64 位）。本项目仅针对 Windows 11 适配，未对 Windows 10 进行针对性适配。
- 支持 DirectX 12 的显卡（绘制层使用 wgpu 的 DX12 后端）。
- Microsoft Edge WebView2 Runtime（Windows 11 通常已自带；用于设置窗口）。

## 构建

需要安装：

- [Rust](https://rustup.rs/)（仓库通过 `rust-toolchain.toml` 固定为 **1.100.1**）
- Visual Studio 2022 的“使用 C++ 的桌面开发”工作负载（MSVC 与 Windows SDK）

在仓库根目录执行：

```powershell
# 编译 release（默认在 PATH 中寻找 MSVC；也可在 VS Developer PowerShell 中运行）
powershell -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1

# 格式化检查、clippy 与测试后再编译 release
powershell -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1 -Gate

# 清理构建目录
powershell -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1 -Clean
```

构建产物为 `target\release\meowody.exe`。构建完成后，脚本会自动调用 `tools\collect-licenses.ps1`，从 Cargo 依赖源码目录收集各依赖随附的 `LICENSE*` / `NOTICE*` / `COPYING*` 等文件，生成 `target\third-party-licenses\`（含索引 `INDEX.md`），供安装包随附。

### 生成安装包

安装 [Inno Setup 7](https://jrsoftware.org/isinfo.php)，先完成 release 构建（会同时生成 `target\third-party-licenses\`；若已单独构建过，也可先运行 `powershell -NoProfile -ExecutionPolicy Bypass -File tools\collect-licenses.ps1`），然后执行：

```powershell
ISCC.exe installer\meowody.iss
```

安装包输出到 `dist\Meowody-2.7.0-setup.exe`。安装目录中会随附 `LICENSE`、`COPYRIGHT`、`THIRD-PARTY-NOTICES.md`、`LICENSES\`（标准许可证全文）以及 `THIRD-PARTY-LICENSES\`（每个依赖包随附的许可证/声明文件与 `INDEX.md`）。不想自行构建的话，可直接使用上方「下载与获取」中已编译好的发布文件。

## 项目结构

| 路径 | 说明 |
| --- | --- |
| `crates/meowody` | 可执行文件入口与资源嵌入 |
| `crates/meowody-app` | 应用装配、会话控制、配置与业务编排 |
| `crates/meowody-core` | 与平台无关的数据模型和纯逻辑 |
| `crates/meowody-win` | Win32 平台层、任务栏集成、托盘、设置窗口与安装器相关逻辑 |
| `crates/meowody-render` | 基于 wgpu 的渲染与文字排版 |
| `crates/meowody-media` | SMTC 媒体会话读取 |
| `crates/meowody-audio` | WASAPI loopback 音频捕获与频谱计算 |
| `crates/meowody-lyrics` | LRC / QRC 歌词解析、搜索与转换 |
| `assets/` | 应用图标等随程序分发的资源 |
| `installer/` | Inno Setup 安装脚本 |
| `tools/` | 构建辅助脚本 |

程序运行时的配置、日志与歌词缓存保存在 `%LOCALAPPDATA%\Meowody`。卸载时默认保留用户数据，可在卸载向导中另行选择删除。

## 许可证

Meowody 以 **GNU General Public License v3.0 only** 发布，SPDX 标识为 `GPL-3.0-only`。这意味着它适用 GPL v3 的条款，但**不适用**“或任何更高版本”（or later）选项。许可证全文见 [LICENSE](LICENSE)，详细版权说明见 [COPYRIGHT](COPYRIGHT)。

你可以在 GPL-3.0 的条款下使用、修改、再分发本项目，包括收取费用或接受赞助；分发时须遵守 GPL-3.0 的源码提供、许可证与版权声明保留等要求。

第三方依赖的许可证与版权声明：完整依赖清单及各依赖随附的许可证/声明文件会在构建时自动收集；未随附独立文件的依赖在自动生成的索引中注明，并适用其声明的 SPDX 许可及 `LICENSES\` 中的标准文本。详见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) 与 [LICENSES](LICENSES)。

## 第三方与致谢

- **特别致谢 [AF-Desktop](https://github.com/af-desktop/AF-Desktop) 及其作者 AmorFate**：感谢 AF-Desktop 与旧版 AF Media Bar 在任务栏媒体条交互与界面设计上给予 Meowody 的启发，以及 AmorFate 的开源分享。AF-Desktop 的 Rust 版本采用 GPL-3.0-only；自 v2.7.0 起，Meowody 在 SMTC 子进程隔离、恢复策略、命名管道安全校验、封面限额与通用多会话来源目录等部分复用了 AF-Desktop commit `4551aff` 的代码；自 v2.8.0 起进一步复用/改编其歌词解析底座、编码与容器/QRC 变体解密、内容分类与双语、相似度/仲裁/取词生命周期、匿名在线源解析与纯视图渲染算法（GPL-3.0-only，版权归 AmorFate 及贡献者）。相关源文件保留 SPDX 标识与“源自/改编自”来源注释，具体清单见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)。Meowody 不是 AF-Desktop 的官方版本，与 AmorFate 不存在隶属、合作或背书关系。
- 歌词 LRC 状态机、QRC 标准 3DES 解密与 KRC 掩码移植自 [Lyricify-Lyrics-Helper](https://github.com/WXRIW/Lyricify-Lyrics-Helper)（Apache-2.0），其归属与 AF-Desktop 的 GPL-3.0-only 署名并存；两套 QRC 解密按「AF 变体优先 → 标准 3DES 回退」链并存。
- 其余 Rust 依赖及其许可证见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) 与 [LICENSES](LICENSES)。

## AI 辅助说明

本项目的部分代码、文档与发布准备工作借助 AI 编程工具完成。项目的 GPL-3.0-only 许可不受开发方式影响。
