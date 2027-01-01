# Meowody

Meowody 是一个面向 Windows 的任务栏音乐媒体条：把正在播放的歌曲信息、封面、歌词和实时音频频谱直接显示在 Windows 任务栏中，并提供一个独立的设置窗口。

> 当前版本：**v2.6.1**（2027-01-01）
> 许可证：[GNU General Public License v3.0 only](LICENSE)

## 功能

- **任务栏媒体条**：跟随系统任务栏显示歌曲标题、艺术家、封面与播放进度，适配多显示器与不同任务栏停靠方向。
- **逐字歌词**：支持 LRC 与 QRC 歌词解析，提供整行/逐字高亮、换行与滚动动画。
- **实时频谱**：通过 WASAPI loopback 捕获系统正在播放的音频，计算并绘制实时频谱。
- **系统媒体会话**：通过 Windows SMTC（System Media Transport Controls）读取当前媒体信息与播放状态。
- **歌词检索**：支持在线歌词搜索、匹配与本地缓存（使用网易云音乐、QQ 音乐等公开接口；歌词资源版权归原权利人所有）。
- **外观与设置**：浅色 / 深色 / 自动主题，透明、磨砂与玻璃质感外观；独立设置窗口（基于 WebView2）。
- **隐私友好**：无遥测、无自动更新、无远程配置；需要的网络访问仅用于歌词检索。

## 系统要求

- Windows 10 1809（build 17763）或更高版本，64 位。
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

构建产物为 `target\release\meowody.exe`。

### 生成安装包

安装 [Inno Setup 7](https://jrsoftware.org/isinfo.php)，先完成 release 构建，然后执行：

```powershell
ISCC.exe installer\meowody.iss
```

安装包输出到 `dist\Meowody-2.6.1-setup.exe`。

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

## 第三方与致谢

- 产品交互与界面设计思路受到 **AF-Desktop / 旧版 AF Media Bar**（作者 AmorFate）的启发。AF-Desktop 的 Rust 版本采用 GPL-3.0-only。当前仓库不包含 AF-Desktop 的源代码，Meowody 也不是 AF-Desktop 的官方版本。
- 歌词解析与 QRC 解密实现参考/移植自 **Lyricify-Lyrics-Helper**（Apache-2.0）。
- 其余 Rust 依赖及其许可证见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) 与 [LICENSES](LICENSES)。

## AI 辅助声明

本项目的代码、文档与发布工作由作者主导，并在编写、审查与修改过程中使用了 AI 编程助手。作者对最终发布内容负责；AI 辅助不改变本项目的 GPL-3.0-only 许可。

## 贡献

欢迎通过 issue 与 pull request 反馈问题、改进代码。除非另有明确约定，提交的贡献按 GPL-3.0-only 授权。
