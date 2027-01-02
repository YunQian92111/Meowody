// SPDX-License-Identifier: GPL-3.0-only
//! 配置读写（§8.7 / AC-4.7 / AC-6.5 / AC-NF7.4 / AC-MD2.4）。
//!
//! # 路径
//!
//! `%LOCALAPPDATA%\Meowody\config.toml`，由 `directories` 解析
//! （`ProjectDirs::from("", "", "Meowody")` 在 Windows 上给的就是
//! `C:\Users\<u>\AppData\Local\Meowody`）。**不写注册表**（§1.3）。
//!
//! # 为什么写盘要「临时文件 + 原子替换」
//!
//! 用户可能在设置窗口里连点、可能在我们写盘的同时断电。直接 `fs::write` 到目标路径
//! 会在「已截断、未写完」的瞬间留下一个半截 TOML，下次启动就解析失败、配置全丢。
//! 所以先写 `config.toml.tmp` 再 `fs::rename`。Windows 上 `std::fs::rename` 对应
//! `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`，会**原子替换**已存在的目标——不存在
//! 「先删后改」的窗口；rename 失败时临时文件保留、原文件不动，下次启动可重试。
//!
//! # 解析失败时的行为
//!
//! **绝不静默覆盖用户的文件**：解析失败 ⇒ 把原文件改名成 `config.toml.broken-<时间戳>`
//! 保留下来（用户能手改回来），然后用默认值继续跑，并记一条 error。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use meowody_core::Config;

/// 配置文件名。
const FILE_NAME: &str = "config.toml";
/// 写盘时的临时文件名。
const TMP_NAME: &str = "config.toml.tmp";
/// 解析失败时的备份前缀。
const BROKEN_PREFIX: &str = "config.toml.broken";

/// 配置读写结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadOutcome {
    /// 实际使用的配置（已迁移 + 已校验）。
    pub config: Config,
    /// 配置文件路径（诊断用；**不要写进日志**，见 AC-NF5.3）。
    pub path: PathBuf,
    /// 文件是否本来不存在（首次运行）。
    pub created: bool,
    /// 迁移结果。
    pub migration: meowody_core::Migration,
    /// 校验时做的修正（逐条记日志）。
    pub fixes: Vec<String>,
    /// 解析失败时的错误说明（`None` = 正常）。此时 `config` 是默认值。
    pub broken: Option<String>,
    /// 读取 I/O 失败（非 `NotFound`，如被杀软/同步盘瞬时独占）时的错误说明。
    /// 此时 `config` 是默认值，但**不备份、不覆盖**原文件：本会话按默认值运行即可，
    /// 等文件恢复可读后自然回到用户配置。`should_save()` 刻意不把它算进去。
    pub read_error: Option<String>,
}

impl LoadOutcome {
    /// 是否应该把配置写回盘（首次运行、迁移过、校验修过、解析失败）。
    ///
    /// 读取 I/O 失败（`read_error`）**不**触发写盘：文件只是暂时读不到，
    /// 用默认值跑一个会话没有损失，写盘反而会把用户文件覆盖成默认值（AC-6.5）。
    pub fn should_save(&self) -> bool {
        self.created || self.migration.needs_rewrite() || !self.fixes.is_empty() || self.broken.is_some()
    }
}

/// 配置路径解析错误。
#[derive(Debug, Clone)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "配置：{}", self.0)
    }
}

impl std::error::Error for ConfigError {}

/// 配置目录（`%LOCALAPPDATA%\Meowody`）。
///
/// # 为什么不用 `ProjectDirs::config_dir()`
///
/// 实测（M9 单测 `config_dir_ends_with_meowody` 抓住的）：
/// `directories 6.0.0` 的 `ProjectDirs::config_dir()` 在 Windows 上返回
/// **`C:\Users\<u>\AppData\Roaming\Meowody\config`**，是 **Roaming** 而不是
/// §8.7 规定的 **Local**。Roaming 会被域账户漫游到其他机器上（配置跟着人走，
/// 但目标显示器 DeviceID 是**本机**的，漫游过去就是错的）。
///
/// 所以这里改用 `BaseDirs::data_local_dir()`（Windows 上正是 `%LOCALAPPDATA%`）
/// 再拼 `Meowody`。`ProjectDirs` 的三段式在这里不适用——本产品没有组织名。
///
/// 解析失败时回退到「exe 所在目录\data」——极少数情况下
/// `LOCALAPPDATA` 缺失（服务账户、被裁剪的系统），那时宁可把配置放在可执行文件旁边，
/// 也不要直接崩。
pub fn config_dir() -> PathBuf {
    directories::BaseDirs::new()
        .map(|d| d.data_local_dir().join("Meowody"))
        .unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from("."))
                .join("data")
        })
}

/// 配置文件路径。
pub fn config_path() -> PathBuf {
    config_dir().join(FILE_NAME)
}

/// 读配置。
///
/// **任何失败都不返回 `Err`**：读不到就用默认值跑（媒体条本身还能工作），
/// 真正的坏消息放在 [`LoadOutcome`] 里让上层记日志。
pub fn load() -> LoadOutcome {
    load_from(&config_path())
}

/// 从指定路径读配置（单测用）。
pub fn load_from(path: &Path) -> LoadOutcome {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // 首次运行：默认值 + 标记要写盘。
            return LoadOutcome {
                config: Config::default(),
                path: path.to_path_buf(),
                created: true,
                migration: meowody_core::Migration::UpToDate,
                fixes: Vec::new(),
                broken: None,
                read_error: None,
            };
        }
        Err(e) => {
            // 读取 I/O 失败 ≠ 文件损坏：不备份、不置 `broken`（否则 `should_save()`
            // 会把用户文件覆盖成默认值），本会话用默认值跑即可（M-19）。
            return LoadOutcome {
                config: Config::default(),
                path: path.to_path_buf(),
                created: false,
                migration: meowody_core::Migration::UpToDate,
                fixes: Vec::new(),
                broken: None,
                read_error: Some(format!("读配置失败：{e}")),
            };
        }
    };

    // 去掉 BOM：`notepad` 另存为 UTF-8 会带 BOM，serde 会当成奇怪的键。
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);

    match toml::from_str::<Config>(raw) {
        Ok(mut config) => {
            let migration = config.migrate();
            let fixes = config.validate();
            LoadOutcome {
                config,
                path: path.to_path_buf(),
                created: false,
                migration,
                fixes,
                broken: None,
                read_error: None,
            }
        }
        Err(e) => {
            // 不覆盖用户文件：改名保留，让用户能手改回来。
            let backup = backup_broken(path);
            LoadOutcome {
                config: Config::default(),
                path: path.to_path_buf(),
                created: false,
                migration: meowody_core::Migration::UpToDate,
                fixes: Vec::new(),
                broken: Some(match backup {
                    Some(b) => format!("配置解析失败（{e}），原文件已保留为 {b}，本次按默认值运行"),
                    None => format!("配置解析失败（{e}），本次按默认值运行"),
                }),
                read_error: None,
            }
        }
    }
}

/// 把坏掉的配置文件改名保留，返回新文件名（不含目录）。
fn backup_broken(path: &Path) -> Option<String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let name = format!("{BROKEN_PREFIX}-{stamp}");
    let target = path.parent()?.join(&name);
    fs::rename(path, &target).ok()?;
    Some(name)
}

/// 写配置（临时文件 + 替换）。
pub fn save(config: &Config) -> Result<PathBuf, ConfigError> {
    save_to(&config_path(), config)
}

/// 写到指定路径（单测用）。
pub fn save_to(path: &Path, config: &Config) -> Result<PathBuf, ConfigError> {
    let dir = path
        .parent()
        .ok_or_else(|| ConfigError(format!("配置路径没有父目录：{}", path.display())))?;
    fs::create_dir_all(dir).map_err(|e| ConfigError(format!("建配置目录失败：{e}")))?;

    let text = toml::to_string_pretty(config).map_err(|e| ConfigError(format!("序列化配置失败：{e}")))?;

    let tmp = dir.join(TMP_NAME);
    fs::write(&tmp, text.as_bytes()).map_err(|e| ConfigError(format!("写临时配置失败：{e}")))?;

    // `std::fs::rename` 在 Windows 上是 `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`：
    // 会原子替换已存在的目标，不需要（也不允许）先删旧文件——否则「已删、未改名」
    // 的窗口里进程被杀/断电/rename 失败，用户配置就丢了（M-18）。
    // 失败时保留 tmp（诊断/重试用）并返回错误，原文件不动。
    fs::rename(&tmp, path).map_err(|e| ConfigError(format!("落盘配置失败：{e}")))?;
    Ok(path.to_path_buf())
}

/// 保存的默认节流间隔。
///
/// 用户在设置窗口里连点下拉框时，不每改一次就写一次盘（AC-NF1.6 的精神：
/// 不做无谓的周期动作）。真正的写盘由调用方在「改动后静默 1 秒」或「退出前」触发。
pub const SAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(1000);

#[cfg(test)]
mod tests {
    use super::*;
    use meowody_core::{
        CONFIG_VERSION, ConversionMode, SpectrumCaptureSource, SpectrumColorSource, SpectrumStyle, ThemeMode,
    };

    /// 每个单测一个独立的临时目录。
    fn tmp_dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("meowody-cfg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn config_dir_ends_with_meowody() {
        // `%LOCALAPPDATA%\Meowody`（§8.7）。不硬编码用户名。
        let d = config_dir();
        let last = d.file_name().and_then(|s| s.to_str()).unwrap_or("");
        assert_eq!(last, "Meowody", "配置目录应为 ...\\Meowody，实得 {}", d.display());
        // **必须是 Local，不是 Roaming**：Roaming 会把本机的 DeviceID 偏好漫游到别的机器。
        let s = d.to_string_lossy().to_ascii_lowercase();
        assert!(
            s.contains("\\appdata\\local\\"),
            "§8.7 要求 %LOCALAPPDATA%，实得 {}（ProjectDirs::config_dir 给的是 Roaming）",
            d.display()
        );
        assert!(!s.contains("\\appdata\\roaming\\"), "不能用 Roaming");
    }

    #[test]
    fn missing_file_is_created_with_defaults() {
        let dir = tmp_dir("missing");
        let p = dir.join(FILE_NAME);
        let out = load_from(&p);
        assert!(out.created, "文件不存在时应标记 created");
        assert_eq!(out.config, Config::default());
        assert!(out.broken.is_none());
        assert!(out.should_save(), "首次运行应写盘");

        // 写盘后立刻能读回来，且不再是 created。
        save_to(&p, &out.config).unwrap();
        let back = load_from(&p);
        assert!(!back.created);
        assert_eq!(back.config, out.config);
        assert!(!back.should_save(), "版本已是最新且无修正，不该反复写盘");
    }

    #[test]
    fn round_trip_preserves_every_field() {
        let dir = tmp_dir("roundtrip");
        let p = dir.join(FILE_NAME);
        // 每个字段都取**非默认值**，否则「往返一致」证明不了任何事。
        let c = Config {
            visible: false,
            target_device: r"\\?\DISPLAY#SKG2409#5&88874d&0&UID4352".into(),
            theme: ThemeMode::Light,
            spectrum: meowody_core::SpectrumConfig {
                enabled: false,
                band_count: 32,
                style: SpectrumStyle::Wave,
                height_percent: 75,
                sensitivity_percent: 80,
                sample_hz: 12,
                relative_gain: true,
                color_source: SpectrumColorSource::Cover,
                capture_source: SpectrumCaptureSource::AllApps,
            },
            lyrics: meowody_core::LyricsConfig {
                enabled: false,
                offline: true,
                conversion: ConversionMode::Traditional,
                text: meowody_core::LyricsTextConfig {
                    filter_credits: false,
                    filter_placeholders: false,
                    hide_kana_annotations: false,
                    hide_bracket_annotations: true,
                },
                karaoke: meowody_core::LyricsKaraokeConfig {
                    enabled: false,
                    feather_percent: 30,
                    lit_color: meowody_core::LyricColorPreset::WarmGold,
                    rest_color: meowody_core::LyricColorPreset::SkyBlue,
                    lit_opacity: 80,
                    rest_opacity: 40,
                },
                layout: meowody_core::LyricsLayoutConfig {
                    alignment: meowody_core::LyricAlignment::Right,
                    center_last_only: true,
                    animate_centering: false,
                },
                spacing: meowody_core::LyricsSpacingConfig {
                    preset: meowody_core::LyricSpacingPreset::Rich,
                    cover_spectrum_gap_epx: 5,
                    spectrum_lyrics_gap_epx: 3,
                    lyric_box_width_epx: 200,
                    next_line_offset_epx: 4,
                    cover_margin_epx: 4,
                    lyric_edge_fade_epx: 32,
                },
                motion: meowody_core::LyricsMotionConfig {
                    transition_enabled: false,
                    duration: meowody_core::LyricMotionDuration::Long,
                },
                cache_no_lyrics: false,
                hover_time: true,
                sources: meowody_core::LyricsSourcesConfig::default(),
                local: meowody_core::LyricsLocalConfig::default(),
                bilingual: meowody_core::LyricsBilingualConfig::default(),
                retry_budget: 0,
                pipeline_v2: true,
            },
            diagnostics: meowody_core::DiagnosticsConfig {
                enabled: false,
                to_log: false,
            },
            ..Config::default()
        };

        save_to(&p, &c).unwrap();
        let back = load_from(&p);
        assert!(back.broken.is_none(), "不该坏：{:?}", back.broken);
        assert_eq!(back.config, c, "往返必须逐字段一致");
    }

    #[test]
    fn saved_file_is_human_editable_toml() {
        // §1.3「人可读、可 diff、可手改」：必须是带节名的 TOML，不能是被压平的点号键。
        let dir = tmp_dir("human");
        let p = dir.join(FILE_NAME);
        save_to(&p, &Config::default()).unwrap();
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("version = "), "首行应是版本号：\n{text}");
        assert!(text.contains("[spectrum]"), "缺少节名：\n{text}");
        assert!(text.contains("[lyrics]"));
        assert!(text.contains("[diagnostics]"));
        assert!(text.contains("band_count = 14"));
        // 用户加注释后仍能读。
        let commented = format!("# 我的手改注释\n{text}");
        fs::write(&p, commented).unwrap();
        let back = load_from(&p);
        assert!(back.broken.is_none(), "带注释的文件必须能读：{:?}", back.broken);
    }

    #[test]
    fn utf8_bom_is_tolerated() {
        // notepad 另存为 UTF-8 会带 BOM；不能因此判成坏文件。
        let dir = tmp_dir("bom");
        let p = dir.join(FILE_NAME);
        let text = toml::to_string_pretty(&Config::default()).unwrap();
        fs::write(&p, format!("\u{feff}{text}")).unwrap();
        let out = load_from(&p);
        assert!(out.broken.is_none(), "BOM 不该导致解析失败：{:?}", out.broken);
        assert_eq!(out.config.version, CONFIG_VERSION);
    }

    #[test]
    fn broken_file_is_preserved_not_overwritten() {
        let dir = tmp_dir("broken");
        let p = dir.join(FILE_NAME);
        fs::write(&p, "this is = = not toml [[[").unwrap();
        let out = load_from(&p);
        assert!(out.broken.is_some(), "坏文件必须报出来");
        assert_eq!(out.config, Config::default(), "坏文件时用默认值跑");
        assert!(!p.exists(), "原文件应被改名移走，而不是留在原地被覆盖");
        // 备份还在，用户能改回来。
        let backups: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(BROKEN_PREFIX))
            .collect();
        assert_eq!(backups.len(), 1, "必须保留一份原始内容");
        let kept = fs::read_to_string(backups[0].path()).unwrap();
        assert!(kept.contains("not toml"), "备份内容必须是原文");
        assert!(out.broken.unwrap().contains("已保留为"));
    }

    /// M-18：save 必须能直接替换已存在的目标（Windows rename 原子替换），
    /// 不需要先删旧文件。
    #[test]
    fn save_replaces_existing_file_in_place() {
        let dir = tmp_dir("replace");
        let p = dir.join(FILE_NAME);
        save_to(&p, &Config::default()).unwrap();
        let next = Config {
            visible: false,
            ..Config::default()
        };
        save_to(&p, &next).unwrap();
        let back = load_from(&p);
        assert!(!back.config.visible, "第二次保存必须替换掉第一次的内容");
        assert!(back.broken.is_none());
        assert!(!back.should_save(), "正常替换后不该再触发写盘");
    }

    /// M-18：rename 失败（这里用「目标被只读」模拟 AV/索引器占用）时，
    /// 原文件必须原样保留、tmp 保留待重试——绝不能把用户文件删掉。
    #[test]
    fn save_failure_keeps_original_file_and_tmp() {
        let dir = tmp_dir("renamefail");
        let p = dir.join(FILE_NAME);
        save_to(&p, &Config::default()).unwrap();
        let original = fs::read_to_string(&p).unwrap();

        // 只读目标会让 MoveFileExW(REPLACE_EXISTING) 失败。
        let mut perm = fs::metadata(&p).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&p, perm).unwrap();

        let next = Config {
            visible: false,
            ..Config::default()
        };
        let result = save_to(&p, &next);

        assert!(result.is_err(), "只读目标应使落盘失败");
        let back = fs::read_to_string(&p).unwrap();
        assert_eq!(back, original, "失败后原文件必须原样保留");
        assert!(dir.join(TMP_NAME).exists(), "tmp 必须保留以便诊断/重试");

        // 恢复可写后重试应成功。
        clear_readonly(&p);
        save_to(&p, &next).unwrap();
        assert!(!load_from(&p).config.visible, "恢复后重试应成功");
    }

    /// 测试收尾：解除只读。`set_readonly(false)` 的 clippy 顾虑（Unix 世界可写）
    /// 不适用于本仓库的唯一目标平台 Windows；仅测试使用。
    #[cfg(test)]
    #[allow(clippy::permissions_set_readonly_false)]
    fn clear_readonly(p: &Path) {
        let Ok(meta) = fs::metadata(p) else {
            return;
        };
        let mut perm = meta.permissions();
        if perm.readonly() {
            perm.set_readonly(false);
            let _ = fs::set_permissions(p, perm);
        }
    }

    /// M-19：读取 I/O 失败（非 NotFound，如路径被目录占用/共享冲突）必须
    /// 与「解析失败」区分开：不备份、不覆盖、本会话用默认值，且不触发写盘。
    #[test]
    fn read_io_failure_uses_defaults_without_saving() {
        // 用目录冒充配置文件：read_to_string 会得到非 NotFound 的 I/O 错误。
        let dir = tmp_dir("readfail");
        let p = dir.join(FILE_NAME);
        fs::create_dir(&p).unwrap();
        let out = load_from(&p);
        assert!(out.read_error.is_some(), "读取失败必须记入 read_error");
        assert!(out.broken.is_none(), "读取失败不是解析失败，不能置 broken");
        assert_eq!(out.config, Config::default(), "本会话按默认值运行");
        assert!(!out.should_save(), "读取失败绝不能触发写盘（否则覆盖用户文件）");
        assert!(out.read_error.unwrap().contains("读配置失败"));
    }

    #[test]
    fn out_of_range_values_are_fixed_and_reported() {
        let dir = tmp_dir("clamp");
        let p = dir.join(FILE_NAME);
        fs::write(&p, "[spectrum]\nband_count = 99\n[lyrics]\noffline = true\n").unwrap();
        let out = load_from(&p);
        assert_eq!(out.config.spectrum.band_count, meowody_core::BAND_COUNT_MAX);
        assert!(!out.fixes.is_empty(), "夹取必须留下记录");
        assert!(out.fixes[0].contains("频谱柱数越界"));
        assert!(out.config.lyrics.offline, "其余字段不受影响");
        assert!(out.should_save(), "修过值就要写回，否则每次启动都重复夹取");
    }

    #[test]
    fn old_version_is_migrated_and_rewritten() {
        let dir = tmp_dir("migrate");
        let p = dir.join(FILE_NAME);
        // 没有 version 字段 = v0。
        fs::write(&p, "visible = false\n[spectrum]\nband_count = 20\n").unwrap();
        let out = load_from(&p);
        assert_eq!(out.config.version, CONFIG_VERSION);
        assert!(matches!(out.migration, meowody_core::Migration::Upgraded { .. }));
        assert!(out.should_save(), "迁移后要写回新版本号");
        assert!(!out.config.visible, "迁移不能改用户的值");
        assert_eq!(out.config.spectrum.band_count, 20);
    }

    #[test]
    fn newer_version_file_is_never_rewritten() {
        let dir = tmp_dir("newer");
        let p = dir.join(FILE_NAME);
        let text = format!("version = {}\nvisible = false\n", CONFIG_VERSION + 5);
        fs::write(&p, &text).unwrap();
        let out = load_from(&p);
        assert!(matches!(out.migration, meowody_core::Migration::Newer { .. }));
        assert!(!out.should_save(), "更新版本的文件绝不能重写");
        assert_eq!(fs::read_to_string(&p).unwrap(), text, "文件内容必须原样保留");
    }

    #[test]
    fn save_creates_missing_directories() {
        let dir = tmp_dir("mkdir").join("nested").join("deeper");
        let p = dir.join(FILE_NAME);
        assert!(!dir.exists());
        save_to(&p, &Config::default()).unwrap();
        assert!(p.exists());
    }

    #[test]
    fn no_temp_file_left_behind() {
        // 写盘成功后不能在目录里留下 `.tmp`（否则用户看到两个 config 会困惑）。
        let dir = tmp_dir("notmp");
        let p = dir.join(FILE_NAME);
        save_to(&p, &Config::default()).unwrap();
        save_to(&p, &Config::default()).unwrap(); // 覆盖写一次
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![FILE_NAME.to_string()],
            "目录里只该有 config.toml：{names:?}"
        );
    }

    #[test]
    fn overwrite_keeps_content_correct() {
        // 覆盖写（设置窗口改两次）后文件必须是第二次的内容，不能是拼接。
        let dir = tmp_dir("overwrite");
        let p = dir.join(FILE_NAME);
        let mut a = Config::default();
        a.spectrum.band_count = 9;
        save_to(&p, &a).unwrap();
        let mut b = Config::default();
        b.spectrum.band_count = 32;
        save_to(&p, &b).unwrap();
        let back = load_from(&p);
        assert_eq!(back.config.spectrum.band_count, 32);
        let text = fs::read_to_string(&p).unwrap();
        assert_eq!(
            text.matches("band_count").count(),
            1,
            "不能出现两份 band_count：\n{text}"
        );
    }
}
