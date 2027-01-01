//! Offline Slint UI screenshot preview generator for visual regression inspection.
//!
//! Renders every major UI surface (`SettingsWindow`, `SpeakHud`, `TranslateHud`,
//! `ChatboxPreview`) using `vrc-render`'s pure-CPU Slint software renderer—requiring
//! no GPU, display server, SteamVR, or API credentials—and writes standard PNG files
//! directly with zero external crate dependencies.
//!
//! # Usage
//! ```powershell
//! # Render all scenes to target/ui-preview/
//! cargo run -p vrc-render --example ui_preview
//!
//! # Render only specific groups or scene names (comma-separated)
//! cargo run -p vrc-render --example ui_preview -- --only settings
//! cargo run -p vrc-render --example ui_preview -- --only speak,translate
//! cargo run -p vrc-render --example ui_preview -- --only settings_models --size 720x520
//!
//! # Custom output directory or list available scenes
//! cargo run -p vrc-render --example ui_preview -- --out target/ui-preview
//! cargo run -p vrc-render --example ui_preview -- --list
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use vrc_render::{
    ChatboxPreviewHost, Color, HistoryRow, LocalModelRow, LocalRuntimeCardData, ManagedModelRow,
    ModelOptionRow, ModelUsageRow, ProviderListItem, SettingsWindowHost, SharedString,
    SpeakHudHost, SubtitleItem, TranslateHudHost, VecModel, VrcSlintPlatform,
};

/// Default output directory (already ignored by `.gitignore` under `/target/`).
const DEFAULT_OUT_DIR: &str = "target/ui-preview";

/// Dark VR-like backdrop RGB used when compositing translucent HUD surfaces.
const BACKDROP_RGB: [u8; 3] = [0x08, 0x0b, 0x12];

/// Parsed CLI options for the preview generator.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CliOptions {
    out_dir: PathBuf,
    only: Vec<String>,
    size_override: Option<(u32, u32)>,
    list_only: bool,
}

/// Static descriptor for a renderable UI preview scene.
#[derive(Debug, Clone, Copy)]
struct SceneSpec {
    name: &'static str,
    group: &'static str,
    default_w: u32,
    default_h: u32,
    description: &'static str,
}

const SCENES: &[SceneSpec] = &[
    SceneSpec {
        name: "settings_models",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 模型设置（已配置多服务商概览与场景选择）",
    },
    SceneSpec {
        name: "settings_models_quickstart",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 模型设置（首次使用阿里百炼 5 分钟快速引导）",
    },
    SceneSpec {
        name: "settings_models_cascade",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 模型设置（展开多服务商模型下拉框与级联模式）",
    },
    SceneSpec {
        name: "settings_model_manager_bailian",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 服务商与模型管理弹窗（阿里百炼置顶未配 Key 引导）",
    },
    SceneSpec {
        name: "settings_model_manager_thirdparty",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 服务商与模型管理弹窗（自定义服务商与添加模型表单）",
    },
    SceneSpec {
        name: "settings_local_models",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 本地模型管理弹窗（离线下载进度、硬件档位与引擎释放）",
    },
    SceneSpec {
        name: "settings_local_models_bottom",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 本地模型管理底部（完整展示 ASR 与翻译模型卡片）",
    },
    SceneSpec {
        name: "settings_audio",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 音频设置（麦克风列表、音频捕获源、静音检测滑块）",
    },
    SceneSpec {
        name: "settings_vr",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - VR 模式设置（窗口固定、虚拟键盘勾选、SteamVR 绑定）",
    },
    SceneSpec {
        name: "settings_vr_bottom",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - VR 模式设置底部（绑定设置、启动设置）",
    },
    SceneSpec {
        name: "settings_desktop",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 桌面模式设置（悬浮窗控制、快捷键、置顶与透明度）",
    },
    SceneSpec {
        name: "settings_desktop_bottom",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 桌面模式设置底部（快捷按键设置、启动设置）",
    },
    SceneSpec {
        name: "settings_about",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 关于（使用建议与意见反馈 QQ 群）",
    },
    SceneSpec {
        name: "settings_history",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 历史记录（微信气泡样式、顶部固定控制栏）",
    },
    SceneSpec {
        name: "settings_history_scrolled",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 历史记录（向下滚动后顶部控制栏保持固定）",
    },
    SceneSpec {
        name: "settings_usage_dialog",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - Token 消耗详情弹窗",
    },
    SceneSpec {
        name: "settings_usage_dialog_tip",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - Token 消耗详情弹窗（未计价模型悬停提示）",
    },
    SceneSpec {
        name: "settings_update_dialog",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 自动更新进度弹窗",
    },
    SceneSpec {
        name: "settings_update_dialog_elements",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 自动更新弹窗（有序列表、引用、链接、分隔线、代码块）",
    },
    SceneSpec {
        name: "settings_apikey_dialog",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 阿里云百炼 API Key 教程弹窗",
    },
    SceneSpec {
        name: "settings_config_tooltip",
        group: "settings",
        default_w: 840,
        default_h: 720,
        description: "控制台 - 侧栏「打开配置目录」悬停完整路径 Tooltip",
    },
    SceneSpec {
        name: "speak_desktop",
        group: "speak",
        default_w: 840,
        default_h: 350,
        description: "Speak 悬浮窗 - 桌面标准宽度（草稿编辑 + 实时译文 + 语言开关）",
    },
    SceneSpec {
        name: "speak_local_loading",
        group: "speak",
        default_w: 840,
        default_h: 350,
        description: "Speak 悬浮窗 - 本地模型加载中顶部提示条",
    },
    SceneSpec {
        name: "speak_narrow",
        group: "speak",
        default_w: 540,
        default_h: 350,
        description: "Speak 悬浮窗 - 窄窗口布局回归检查",
    },
    SceneSpec {
        name: "speak_error",
        group: "speak",
        default_w: 620,
        default_h: 380,
        description: "Speak 悬浮窗 - 底部详细报错横幅（权限/余额异常）",
    },
    SceneSpec {
        name: "speak_vr_keyboard",
        group: "speak",
        default_w: 840,
        default_h: 692,
        description: "Speak 悬浮窗 - VR 展开虚拟键盘与 IME 候选条",
    },
    SceneSpec {
        name: "translate_hud",
        group: "translate",
        default_w: 960,
        default_h: 540,
        description: "Translate 实时翻译字幕窗口（同传模式：多说话人 + 原文/译文）",
    },
    SceneSpec {
        name: "translate_hud_local_loading",
        group: "translate",
        default_w: 960,
        default_h: 540,
        description: "Translate 实时翻译字幕窗口 - 本地模型加载中顶部提示条",
    },
    SceneSpec {
        name: "translate_hud_cascade",
        group: "translate",
        default_w: 960,
        default_h: 540,
        description: "Translate 实时翻译字幕窗口（先转文字后翻译模式）",
    },
    SceneSpec {
        name: "translate_hud_multi",
        group: "translate",
        default_w: 960,
        default_h: 720,
        description: "Translate 实时翻译字幕窗口（多人说话人区分展示：S1-S4 彩色标签）",
    },
    SceneSpec {
        name: "translate_hud_tip2",
        group: "translate",
        default_w: 960,
        default_h: 540,
        description: "Translate 实时翻译字幕窗口（底部轮播第二条提示）",
    },
    SceneSpec {
        name: "translate_hud_error",
        group: "translate",
        default_w: 960,
        default_h: 540,
        description: "Translate 实时翻译字幕窗口（底部详细报错横幅）",
    },
    SceneSpec {
        name: "translate_hud_tall",
        group: "translate",
        default_w: 620,
        default_h: 960,
        description: "Translate 实时翻译字幕窗口（竖长窗口，自适应填满多条历史字幕）",
    },
    SceneSpec {
        name: "translate_hud_scrolled",
        group: "translate",
        default_w: 960,
        default_h: 540,
        description: "Translate 实时翻译字幕窗口（多条历史字幕向上滚动回看：滚动条 + 回到底部按钮）",
    },
    SceneSpec {
        name: "chatbox_preview",
        group: "chatbox",
        default_w: 420,
        default_h: 220,
        description: "VRChat Chatbox 头顶气泡模拟窗口",
    },
];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("参数错误: {msg}");
            print_usage();
            std::process::exit(2);
        }
    };

    if opts.list_only {
        println!("可用预览场景（可用 --only 按 group 或 name 逗号过滤）：");
        for s in SCENES {
            println!(
                "  {:<24} [{:<9}] {:>4}x{:<4}  {}",
                s.name, s.group, s.default_w, s.default_h, s.description
            );
        }
        return;
    }

    let selected = match select_scenes(&opts.only) {
        Ok(s) => s,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };

    fs::create_dir_all(&opts.out_dir).unwrap_or_else(|e| {
        eprintln!("无法创建输出目录 {}: {e}", opts.out_dir.display());
        std::process::exit(1);
    });

    let _ = VrcSlintPlatform::install();

    for scene in selected {
        let (w, h) = opts.size_override.unwrap_or((scene.default_w, scene.default_h));
        let rgba = render_scene(scene.name, w, h);
        let out_path = opts.out_dir.join(format!("{}.png", scene.name));
        write_png_composited(&out_path, w, h, &rgba, BACKDROP_RGB).unwrap_or_else(|e| {
            eprintln!("写入 {} 失败: {e}", out_path.display());
            std::process::exit(1);
        });
        println!("[ok] {} ({}x{}) -> {}", scene.name, w, h, out_path.display());
    }
}

fn print_usage() {
    eprintln!(
        "用法: cargo run -p vrc-render --example ui_preview -- [--out <DIR>] [--only <LIST>] [--size <WxH>] [--list]"
    );
}

/// Parses command-line flags into [`CliOptions`].
fn parse_args(args: &[String]) -> Result<CliOptions, String> {
    let mut opts = CliOptions {
        out_dir: PathBuf::from(DEFAULT_OUT_DIR),
        only: Vec::new(),
        size_override: None,
        list_only: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--list" | "-l" => {
                opts.list_only = true;
                i += 1;
            }
            "--out" | "-o" => {
                let val = args.get(i + 1).ok_or("--out 需要提供目录路径")?;
                opts.out_dir = PathBuf::from(val);
                i += 2;
            }
            "--only" => {
                let val = args.get(i + 1).ok_or("--only 需要提供逗号分隔的场景或分组名")?;
                for item in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    opts.only.push(item.to_ascii_lowercase());
                }
                i += 2;
            }
            "--size" => {
                let val = args.get(i + 1).ok_or("--size 需要提供 WxH 格式，例如 720x520")?;
                opts.size_override = Some(parse_size(val)?);
                i += 2;
            }
            "--help" | "-h" => {
                opts.list_only = true;
                i += 1;
            }
            other => return Err(format!("未知参数: {other}")),
        }
    }

    Ok(opts)
}

/// Parses a `WIDTHxHEIGHT` string (case-insensitive `x`) with non-zero bounds.
fn parse_size(raw: &str) -> Result<(u32, u32), String> {
    let lower = raw.trim().to_ascii_lowercase();
    let (w_str, h_str) = lower
        .split_once('x')
        .ok_or_else(|| format!("尺寸格式无效 `{raw}`，应为 WxH（如 840x720）"))?;
    let w: u32 = w_str
        .parse()
        .map_err(|_| format!("宽度不是有效正整数: `{w_str}`"))?;
    let h: u32 = h_str
        .parse()
        .map_err(|_| format!("高度不是有效正整数: `{h_str}`"))?;
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        return Err(format!("尺寸超出合理范围 (1..=4096): {w}x{h}"));
    }
    Ok((w, h))
}

/// Filters [`SCENES`] by exact scene name or group name (`--only`).
fn select_scenes(filters: &[String]) -> Result<Vec<SceneSpec>, String> {
    if filters.is_empty() {
        return Ok(SCENES.to_vec());
    }

    // Validate every filter matches at least one scene or group so typos fail loudly.
    for f in filters {
        let matched = SCENES.iter().any(|s| s.name == f || s.group == f);
        if !matched {
            return Err(format!(
                "未找到匹配的场景或分组 `{f}`，可运行 --list 查看所有可用名称"
            ));
        }
    }

    Ok(SCENES
        .iter()
        .copied()
        .filter(|s| filters.iter().any(|f| s.name == f || s.group == f))
        .collect())
}

/// Populates a `SettingsWindowHost` with realistic sample data for visual inspection.
fn build_populated_settings(w: u32, h: u32) -> SettingsWindowHost {
    let host = SettingsWindowHost::new(w, h).expect("create SettingsWindowHost");
    host.ui
        .set_config_path("C:\\Users\\demo\\AppData\\Roaming\\VRCMuteHelper\\config.json".into());
    host.ui.set_usage_session_text("0 tok (¥0.000)".into());
    host.ui.set_usage_today_text("15.2K tok (¥0.499)".into());
    host.ui.set_usage_month_text("121.0K tok (¥3.71)".into());

    host.ui.set_has_ready_asr(true);
    host.ui.set_asr_ready_text("3 可用".into());
    host.ui.set_translate_has_ready(true);
    host.ui.set_translate_ready_text("5 可用".into());
    host.ui.set_live_has_ready(true);
    host.ui.set_live_ready_text("1 可用".into());

    let asr_opts = Rc::new(VecModel::from(vec![
        ModelOptionRow {
            ref_id: "bailian::qwen-audio-3.1-asr-flash-streaming".into(),
            label: "qwen-audio-3.1-asr-flash-streaming".into(),
            provider_name: "阿里百炼".into(),
            badge: "流式".into(),
            description: "推荐 · ¥6/¥4.5 百万tok · 边说边出字".into(),
            ready: true,
        },
        ModelOptionRow {
            ref_id: "bailian::qwen-audio-3.1-asr-flash-message".into(),
            label: "qwen-audio-3.1-asr-flash-message".into(),
            provider_name: "阿里百炼".into(),
            badge: "流式".into(),
            description: "¥6/¥4.5 百万tok · 去口癖整文".into(),
            ready: true,
        },
        ModelOptionRow {
            ref_id: "groq-1::whisper-large-v3-turbo".into(),
            label: "whisper-large-v3-turbo".into(),
            provider_name: "Groq".into(),
            badge: "分句".into(),
            description: "Groq 极速 Whisper 多语种识别".into(),
            ready: true,
        },
    ]));
    host.ui.set_asr_model_options(asr_opts.into());

    let mt_opts = Rc::new(VecModel::from(vec![
        ModelOptionRow {
            ref_id: "bailian::deepseek-v4.1-flash".into(),
            label: "deepseek-v4.1-flash".into(),
            provider_name: "阿里百炼".into(),
            badge: "Chat".into(),
            description: "推荐 · 口语/二次元梗意译强 · ¥2/¥8(闲半价)".into(),
            ready: true,
        },
        ModelOptionRow {
            ref_id: "openai-1::gpt-4o-mini".into(),
            label: "gpt-4o-mini".into(),
            provider_name: "我的中转站".into(),
            badge: "Chat".into(),
            description: "OpenAI 兼容高速翻译模型".into(),
            ready: true,
        },
    ]));
    host.ui.set_translate_model_options(mt_opts.into());

    let live_opts = Rc::new(VecModel::from(vec![ModelOptionRow {
        ref_id: "bailian::qwen3.8-livetranslate-flash-realtime".into(),
        label: "qwen3.8-livetranslate-flash-realtime".into(),
        provider_name: "阿里百炼".into(),
        badge: "同传".into(),
        description: "端到端同传 · 支持说话人区分 · ¥40/¥100".into(),
        ready: true,
    }]));
    host.ui.set_live_model_options(live_opts.into());

    host.ui
        .set_speak_asr_ref("bailian::qwen-audio-3.1-asr-flash-streaming".into());
    host.ui
        .set_speak_asr_label("qwen-audio-3.1-asr-flash-streaming".into());
    host.ui.set_speak_asr_provider("阿里百炼".into());
    host.ui.set_speak_asr_ready(true);

    host.ui
        .set_speak_translate_ref("bailian::deepseek-v4.1-flash".into());
    host.ui
        .set_speak_translate_label("deepseek-v4.1-flash".into());
    host.ui.set_speak_translate_provider("阿里百炼".into());
    host.ui.set_speak_translate_ready(true);

    host.ui.set_translate_mode(0);
    host.ui
        .set_translate_live_ref("bailian::qwen3.8-livetranslate-flash-realtime".into());
    host.ui
        .set_translate_live_label("qwen3.8-livetranslate-flash-realtime".into());
    host.ui.set_translate_live_provider("阿里百炼".into());
    host.ui.set_translate_live_ready(true);

    host.ui
        .set_translate_cascade_asr_ref("groq-1::whisper-large-v3-turbo".into());
    host.ui
        .set_translate_cascade_asr_label("whisper-large-v3-turbo".into());
    host.ui.set_translate_cascade_asr_provider("Groq".into());
    host.ui.set_translate_cascade_asr_ready(true);

    host.ui
        .set_translate_cascade_mt_ref("openai-1::gpt-4o-mini".into());
    host.ui
        .set_translate_cascade_mt_label("gpt-4o-mini".into());
    host.ui
        .set_translate_cascade_mt_provider("我的中转站".into());
    host.ui.set_translate_cascade_mt_ready(true);
    host.ui.set_status_banner(
        "桌面模式已就绪：按 Alt + 1 开关 Speak 窗口、Alt + 2 开关 Translate 窗口（可在「桌面模式设置」修改）"
            .into(),
    );
    host.ui.set_status_banner_level(1);
    host.ui.set_desktop_mode_active(true);
    host.ui.set_steamvr_connected(true);
    host.ui.set_steamvr_auto_launch(true);
    host.ui.set_vr_keyboard_default_open(true);
    host.ui.set_binding_speak("左手摇杆 单击".into());
    host.ui.set_binding_translate("左手摇杆 双击".into());
    host.ui.set_binding_click("右手扳机".into());
    host.ui.set_binding_scroll("右手摇杆".into());
    let mics = Rc::new(VecModel::from(vec![
        SharedString::from("麦克风 (Steam Streaming Microphone)"),
        SharedString::from("麦克风 (Realtek High Definition Audio)"),
        SharedString::from("VoiceMeeter Out B1 (VB-Audio)"),
    ]));
    host.ui.set_mic_devices(mics.into());
    let outputs = Rc::new(VecModel::from(vec![
        SharedString::from("扬声器 (Steam Streaming Speakers)"),
        SharedString::from("耳机 (Realtek USB Audio)"),
    ]));
    host.ui.set_output_devices(outputs.into());
    host
}

/// Renders one named preview scene into a premultiplied RGBA8 pixel buffer.
fn render_scene(name: &str, w: u32, h: u32) -> Vec<u8> {
    match name {
        "settings_models" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(0);
            host.surface.render_if_needed().expect("render settings_models").to_vec()
        }
        "settings_models_quickstart" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(0);
            host.ui.set_has_ready_asr(false);
            host.ui.set_asr_ready_text("待配置".into());
            host.ui.set_translate_has_ready(false);
            host.ui.set_translate_ready_text("未配置".into());
            host.ui.set_live_has_ready(false);
            host.ui.set_live_ready_text("未配置".into());
            host.ui.set_speak_asr_provider("阿里百炼 · 待配Key".into());
            host.ui.set_speak_asr_ready(false);
            host.ui.set_speak_translate_provider("阿里百炼 · 待配Key".into());
            host.ui.set_speak_translate_ready(false);
            host.ui.set_translate_live_provider("阿里百炼 · 待配Key".into());
            host.ui.set_translate_live_ready(false);
            host.surface
                .render_if_needed()
                .expect("render settings_models_quickstart")
                .to_vec()
        }
        "settings_models_cascade" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(0);
            host.ui.set_speak_asr_dropdown_open(true);
            host.ui.set_translate_mode(1);
            host.surface
                .render_if_needed()
                .expect("render settings_models_cascade")
                .to_vec()
        }
        "settings_model_manager_bailian" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(0);
            host.ui.set_show_model_manager_dialog(true);
            let providers = Rc::new(VecModel::from(vec![
                ProviderListItem {
                    id: "bailian".into(),
                    name: "阿里百炼".into(),
                    is_bailian: true,
                    is_local: false,
                    ready: false,
                    enabled: true,
                    model_count: 7,
                    status_hint: "待填 Key".into(),
                },
                ProviderListItem {
                    id: "local".into(),
                    name: "本地模型".into(),
                    is_bailian: false,
                    is_local: true,
                    ready: false,
                    enabled: true,
                    model_count: 0,
                    status_hint: "未下载".into(),
                },
                ProviderListItem {
                    id: "openai-1".into(),
                    name: "我的中转站".into(),
                    is_bailian: false,
                    is_local: false,
                    ready: true,
                    enabled: true,
                    model_count: 2,
                    status_hint: "已就绪".into(),
                },
            ]));
            host.ui.set_mgr_providers(providers.into());
            host.ui.set_mgr_selected_provider_id("bailian".into());
            host.ui.set_mgr_provider_name("阿里百炼".into());
            host.ui.set_mgr_provider_is_bailian(true);
            host.ui.set_mgr_provider_ready(false);
            host.ui.set_mgr_provider_enabled(true);
            host.ui
                .set_mgr_provider_base_url("https://dashscope.aliyuncs.com/compatible-mode/v1".into());
            let models = Rc::new(VecModel::from(vec![
                ManagedModelRow {
                    model_id: "qwen-audio-3.1-asr-flash-streaming".into(),
                    model_name: "qwen-audio-3.1-asr-flash-streaming".into(),
                    display_name: "qwen-audio-3.1-asr-flash-streaming".into(),
                    capability: 0,
                    capability_label: "语音识别".into(),
                    protocol_id: "dashscope_asr_ws".into(),
                    protocol_label: "百炼流式 WS".into(),
                    description: "推荐 · ¥6/¥4.5 百万tok · 边说边出字".into(),
                    builtin: true,
                    endpoint_override: "wss://dashscope.aliyuncs.com/api-ws/v1/inference".into(),
                    disable_thinking: false,
                },
                ManagedModelRow {
                    model_id: "deepseek-v4.1-flash".into(),
                    model_name: "deepseek-v4.1-flash".into(),
                    display_name: "deepseek-v4.1-flash".into(),
                    capability: 1,
                    capability_label: "翻译".into(),
                    protocol_id: "openai_chat".into(),
                    protocol_label: "OpenAI Chat 兼容".into(),
                    description: "推荐 · 口语/二次元梗意译强 · ¥2/¥8(闲半价)".into(),
                    builtin: true,
                    endpoint_override: "".into(),
                    disable_thinking: true,
                },
                ManagedModelRow {
                    model_id: "qwen3.8-livetranslate-flash-realtime".into(),
                    model_name: "qwen3.8-livetranslate-flash-realtime".into(),
                    display_name: "qwen3.8-livetranslate-flash-realtime".into(),
                    capability: 2,
                    capability_label: "同传".into(),
                    protocol_id: "dashscope_live_translate".into(),
                    protocol_label: "百炼同传 WS".into(),
                    description: "端到端同传 · 支持说话人区分 · ¥40/¥100".into(),
                    builtin: true,
                    endpoint_override: "wss://dashscope.aliyuncs.com/api-ws/v1/realtime".into(),
                    disable_thinking: false,
                },
            ]));
            host.ui.set_mgr_models(models.into());
            host.surface
                .render_if_needed()
                .expect("render settings_model_manager_bailian")
                .to_vec()
        }
        "settings_local_models" | "settings_local_models_bottom" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_show_model_manager_dialog(true);
            let providers = Rc::new(VecModel::from(vec![
                ProviderListItem {
                    id: "bailian".into(),
                    name: "阿里百炼".into(),
                    is_bailian: true,
                    is_local: false,
                    ready: true,
                    enabled: true,
                    model_count: 7,
                    status_hint: "已就绪".into(),
                },
                ProviderListItem {
                    id: "local".into(),
                    name: "本地模型".into(),
                    is_bailian: false,
                    is_local: true,
                    ready: true,
                    enabled: true,
                    model_count: 1,
                    status_hint: "已就绪".into(),
                },
                ProviderListItem {
                    id: "openai-1".into(),
                    name: "我的中转站".into(),
                    is_bailian: false,
                    is_local: false,
                    ready: true,
                    enabled: true,
                    model_count: 2,
                    status_hint: "已就绪".into(),
                },
            ]));
            host.ui.set_mgr_providers(providers.into());
            host.ui.set_mgr_selected_provider_id("local".into());
            host.ui.set_mgr_provider_name("本地模型".into());
            host.ui.set_mgr_provider_is_bailian(false);
            host.ui.set_mgr_provider_is_local(true);
            host.ui.set_mgr_provider_ready(true);
            host.ui.set_local_llama_card(LocalRuntimeCardData {
                status_text: "翻译引擎：已就绪（待命，不占用内存与显存）".into(),
                running: false,
                installed: true,
                invalid: false,
                downloading: false,
                progress: 0.0,
                hint_text: "".into(),
            });
            host.ui.set_local_sherpa_card(LocalRuntimeCardData {
                status_text: "语音引擎：运行中（Fun-ASR-Nano (INT8) · 127.0.0.1:54321）".into(),
                running: true,
                installed: true,
                invalid: false,
                downloading: false,
                progress: 0.0,
                hint_text: "".into(),
            });
            host.ui.set_local_download_source(0);
            host.ui.set_local_hardware_profile(0);
            host.ui.set_local_asr_pseudo_streaming(true);
            host.ui.set_local_storage_dir("D:\\AI\\VRCMuteHelper\\local-models".into());
            let local_rows = Rc::new(VecModel::from(vec![
                LocalModelRow {
                    id: "sherpa-sensevoice-small-int8".into(),
                    display_name: "SenseVoice Small 极速版 (INT8)".into(),
                    capability: 0,
                    capability_label: "语音识别".into(),
                    size_text: "228 MB".into(),
                    hardware_hint: "纯 CPU 秒出".into(),
                    description: "中英日韩粤 5 语种极速识别，低配机首选".into(),
                    installed: true,
                    downloading: false,
                    progress: 0.0,
                    status_text: "".into(),
                },
                LocalModelRow {
                    id: "sherpa-funasr-nano-int8".into(),
                    display_name: "Fun-ASR-Nano (INT8)".into(),
                    capability: 0,
                    capability_label: "语音识别".into(),
                    size_text: "820 MB".into(),
                    hardware_hint: "纯 CPU 运行 · 中高配流畅".into(),
                    description: "次推荐 · 31 语种 + 中文方言口音，有一定抗背景噪音能力".into(),
                    installed: false,
                    downloading: true,
                    progress: 0.62,
                    status_text: "下载模型 [魔搭社区] 508.4 MB / 820.0 MB (62%) · 28.6 MB/s".into(),
                },
                LocalModelRow {
                    id: "sherpa-qwen3-asr-1.7b-int8".into(),
                    display_name: "Qwen3-ASR 1.7B (INT8)".into(),
                    capability: 0,
                    capability_label: "语音识别".into(),
                    size_text: "2.24 GB".into(),
                    hardware_hint: "纯 CPU 运行".into(),
                    description: "推荐 · 多语种旗舰高精度识别，抗背景噪音能力强，高配电脑建议尽量使用此模型".into(),
                    installed: true,
                    downloading: false,
                    progress: 0.0,
                    status_text: "".into(),
                },
                LocalModelRow {
                    id: "qwen3-1.7b-q4".into(),
                    display_name: "Qwen3 1.7B (Q4)".into(),
                    capability: 1,
                    capability_label: "翻译".into(),
                    size_text: "1.08 GB".into(),
                    hardware_hint: "CPU可跑，GPU秒出，但准确率比起在线大模型有一定差距".into(),
                    description: "中英日韩通用意译，自动关闭思考模式".into(),
                    installed: true,
                    downloading: false,
                    progress: 0.0,
                    status_text: "".into(),
                },
            ]));
            host.ui.set_local_models(local_rows.into());
            if name == "settings_local_models_bottom" {
                let _ = host.surface.render_if_needed();
                host.surface
                    .inject_pointer_scrolled(w as f32 * 0.65, h as f32 * 0.5, 0.0, -2000.0);
            }
            host.surface
                .render_if_needed()
                .expect("render settings_local_models")
                .to_vec()
        }
        "settings_model_manager_thirdparty" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(0);
            host.ui.set_show_model_manager_dialog(true);
            let providers = Rc::new(VecModel::from(vec![
                ProviderListItem {
                    id: "bailian".into(),
                    name: "阿里百炼".into(),
                    is_bailian: true,
                    is_local: false,
                    ready: true,
                    enabled: true,
                    model_count: 7,
                    status_hint: "已就绪".into(),
                },
                ProviderListItem {
                    id: "local".into(),
                    name: "本地模型".into(),
                    is_bailian: false,
                    is_local: true,
                    ready: false,
                    enabled: true,
                    model_count: 0,
                    status_hint: "未下载".into(),
                },
                ProviderListItem {
                    id: "openai-1".into(),
                    name: "我的中转站".into(),
                    is_bailian: false,
                    is_local: false,
                    ready: true,
                    enabled: true,
                    model_count: 2,
                    status_hint: "已就绪".into(),
                },
                ProviderListItem {
                    id: "groq-1".into(),
                    name: "Groq".into(),
                    is_bailian: false,
                    is_local: false,
                    ready: false,
                    enabled: true,
                    model_count: 1,
                    status_hint: "待填 Key".into(),
                },
            ]));
            host.ui.set_mgr_providers(providers.into());
            host.ui.set_mgr_selected_provider_id("openai-1".into());
            host.ui.set_mgr_provider_name("我的中转站".into());
            host.ui.set_mgr_provider_is_bailian(false);
            host.ui.set_mgr_provider_ready(true);
            host.ui.set_mgr_provider_enabled(true);
            host.ui
                .set_mgr_provider_base_url("https://relay.example.com/v1".into());
            host.ui.set_mgr_provider_api_key("sk-relay-demo-key".into());
            host.ui
                .set_mgr_probe_status("连接成功，获取到 8 个可用模型（可搜索过滤并点击选用）".into());
            host.ui.set_mgr_probe_status_level(1);
            host.ui.set_mgr_fetched_total_count(8);
            let fetched = Rc::new(VecModel::from(vec![
                SharedString::from("deepseek-chat"),
                SharedString::from("deepseek-reasoner"),
                SharedString::from("gemini-2.5-flash"),
                SharedString::from("gpt-4.1-mini"),
                SharedString::from("gpt-4o-mini"),
                SharedString::from("qwen3-32b"),
                SharedString::from("whisper-1"),
                SharedString::from("whisper-large-v3-turbo"),
            ]));
            host.ui.set_mgr_fetched_models(fetched.into());
            host.ui.set_mgr_editor_open(true);
            host.ui.set_mgr_editor_is_new(true);
            host.ui.set_mgr_editor_capability(0);
            host.ui.set_mgr_editor_protocol_id("openai_audio_http".into());
            host.ui.set_mgr_editor_protocol_hint(
                "兼容 /audio/transcriptions（OpenAI / Groq / 中转站），说完停顿后整句转写".into(),
            );
            host.ui.set_mgr_editor_model_name("whisper-1".into());
            host.ui.set_mgr_editor_description("OpenAI 兼容高准确语音识别".into());
            host.ui.set_mgr_detail_viewport_y(-300.0);
            let models = Rc::new(VecModel::from(vec![ManagedModelRow {
                model_id: "gpt-4o-mini".into(),
                model_name: "gpt-4o-mini".into(),
                display_name: "gpt-4o-mini".into(),
                capability: 1,
                capability_label: "翻译".into(),
                protocol_id: "openai_chat".into(),
                protocol_label: "OpenAI Chat 兼容".into(),
                description: "OpenAI 兼容高速翻译模型".into(),
                builtin: false,
                endpoint_override: "".into(),
                disable_thinking: false,
            }]));
            host.ui.set_mgr_models(models.into());
            host.surface
                .render_if_needed()
                .expect("render settings_model_manager_thirdparty")
                .to_vec()
        }
        "settings_audio" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(1);
            host.surface.render_if_needed().expect("render settings_audio").to_vec()
        }
        "settings_vr" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(2);
            host.surface.render_if_needed().expect("render settings_vr").to_vec()
        }
        "settings_vr_bottom" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(2);
            let _ = host.surface.render_if_needed();
            host.surface
                .inject_pointer_scrolled(w as f32 * 0.6, h as f32 * 0.5, 0.0, -2000.0);
            host.surface
                .render_if_needed()
                .expect("render settings_vr_bottom")
                .to_vec()
        }
        "settings_desktop" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(3);
            host.surface.render_if_needed().expect("render settings_desktop").to_vec()
        }
        "settings_desktop_bottom" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(3);
            let _ = host.surface.render_if_needed();
            host.surface
                .inject_pointer_scrolled(w as f32 * 0.6, h as f32 * 0.5, 0.0, -2000.0);
            host.surface
                .render_if_needed()
                .expect("render settings_desktop_bottom")
                .to_vec()
        }
        "settings_about" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(4);
            host.surface.render_if_needed().expect("render settings_about").to_vec()
        }
        "settings_history" | "settings_history_scrolled" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(5);
            host.ui.set_history_enabled(true);
            host.ui.set_history_retention_days(30);
            host.ui.set_history_filter_kind(0);
            host.ui.set_history_selected_date("2026-12-30".into());
            host.ui.set_history_can_prev_date(true);
            host.ui.set_history_can_next_date(false);
            host.ui
                .set_history_summary_text("2026-12-30 · 共 54 条（已显示 50 条）".into());
            host.ui.set_history_has_more(true);
            host.ui.set_history_remaining_count(4);
            let rows = Rc::new(VecModel::from(vec![
                HistoryRow {
                    time_text: "22:18:45".into(),
                    is_speak: true,
                    badge_text: "我".into(),
                    badge_color: Color::from_rgb_u8(56, 189, 248),
                    lang_text: "".into(),
                    primary_text: "好呀，那我们这就去那个新开的居酒屋世界吧！".into(),
                    secondary_text: "[EN] Sounds great, let's head to that new izakaya world!\n[JA] いいね、じゃあ新しくできた居酒屋ワールドに行こう！".into(),
                    copy_text: "好呀，那我们这就去那个新开的居酒屋世界吧！".into(),
                },
                HistoryRow {
                    time_text: "22:18:30".into(),
                    is_speak: false,
                    badge_text: "S1".into(),
                    badge_color: Color::from_rgb_u8(56, 189, 248),
                    lang_text: "JA".into(),
                    primary_text: "要不要去刚才说的那个新开的居酒屋世界看看？".into(),
                    secondary_text: "さっき話してた新しくできた居酒屋ワールド、行ってみない？".into(),
                    copy_text: "要不要去刚才说的那个新开的居酒屋世界看看？".into(),
                },
                HistoryRow {
                    time_text: "22:18:20".into(),
                    is_speak: false,
                    badge_text: "S4".into(),
                    badge_color: Color::from_rgb_u8(52, 211, 153),
                    lang_text: "ZH".into(),
                    primary_text: "走呀！".into(),
                    secondary_text: "".into(),
                    copy_text: "走呀！".into(),
                },
                HistoryRow {
                    time_text: "22:18:12".into(),
                    is_speak: false,
                    badge_text: "S2".into(),
                    badge_color: Color::from_rgb_u8(251, 146, 60),
                    lang_text: "EN".into(),
                    primary_text: "这个模型的光照效果太棒了，我拍张照留念，顺便看看这个世界里还有没有别的好看角落！".into(),
                    secondary_text: "The lighting on this avatar looks awesome, let me take a photo and see if there are other cool spots in this world!".into(),
                    copy_text: "这个模型的光照效果太棒了，我拍张照留念，顺便看看这个世界里还有没有别的好看角落！".into(),
                },
                HistoryRow {
                    time_text: "22:17:58".into(),
                    is_speak: true,
                    badge_text: "我".into(),
                    badge_color: Color::from_rgb_u8(56, 189, 248),
                    lang_text: "仅译文".into(),
                    primary_text: "谢谢，这个衣服是我周末刚改的颜色。".into(),
                    secondary_text: "Thanks! I just recolored the outfit over the weekend.".into(),
                    copy_text: "谢谢，这个衣服是我周末刚改的颜色。".into(),
                },
            ]));
            host.ui.set_history_rows(rows.into());
            if name == "settings_history_scrolled" {
                let _ = host.surface.render_if_needed();
                // Scroll inside the chat list area (below the pinned header) to verify header stays fixed.
                host.surface
                    .inject_pointer_scrolled(w as f32 * 0.6, h as f32 * 0.7, 0.0, -300.0);
            }
            host.surface
                .render_if_needed()
                .expect("render settings_history")
                .to_vec()
        }
        "settings_usage_dialog" | "settings_usage_dialog_tip" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(0);
            host.ui.set_show_usage_details_dialog(true);
            host.ui.set_usage_details_scope(1);
            host.ui
                .set_usage_detail_summary("共 5 个模型 · 31.1K tok · ¥0.084".into());
            let make_row = |model: &str,
                            input_text: &str,
                            output_text: &str,
                            total_text: &str,
                            cost_text: &str| {
                ModelUsageRow {
                    model: model.into(),
                    price_text: vrc_core::format_model_price_rate(model).into(),
                    price_tip_title: vrc_core::model_price_tooltip_title(model).into(),
                    price_tip: vrc_core::model_price_tooltip(model).into(),
                    input_text: input_text.into(),
                    output_text: output_text.into(),
                    total_text: total_text.into(),
                    cost_text: cost_text.into(),
                }
            };
            let rows = Rc::new(VecModel::from(vec![
                make_row(
                    "qwen-audio-3.1-asr-flash-streaming",
                    "10.5K",
                    "1.2K",
                    "11.7K",
                    "¥0.068",
                ),
                make_row("deepseek-v4.1-flash (闲时)", "2.1K", "438 tok", "2.5K", "¥0.0039"),
                make_row("deepseek-v4.1-flash", "2.1K", "1.4K", "3.5K", "¥0.015"),
                make_row("[DeepSeek官方] deepseek-flash", "8.0K", "889 tok", "8.9K", "--"),
                make_row("[本地模型] qwen3-1.7b-q4", "3.0K", "0 tok", "3.0K", "--"),
            ]));
            host.ui.set_usage_detail_rows(rows.into());
            if name == "settings_usage_dialog_tip" {
                let sample = "[DeepSeek官方] deepseek-flash";
                host.ui
                    .set_hovered_price_tip_title(vrc_core::model_price_tooltip_title(sample).into());
                host.ui
                    .set_hovered_price_tip(vrc_core::model_price_tooltip(sample).into());
                host.ui.set_hovered_price_tip_row(3);
                host.ui.set_hovered_price_tip_y(280.0);
            }
            host.surface
                .render_if_needed()
                .expect("render settings_usage_dialog")
                .to_vec()
        }
        "settings_update_dialog" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_update_available(true);
            host.ui.set_update_current_version("1.1.0".into());
            host.ui.set_update_latest_version("1.2.0".into());
            host.ui.set_update_progress(0.68);
            host.ui.set_update_status_text("正在下载更新包... 68% (8.4 MB / 12.3 MB)".into());
            host.ui.set_update_release_note_blocks(
                vrc_render::markdown::build_markdown_model(concat!(
                    "# v1.2.0\n\n",
                    "## 新增功能\n\n",
                    "- **多服务商模型管理与第三方 ASR 协议支持：**\n",
                    "  - 控制台「模型设置」新增 **管理服务商** 弹窗：保留阿里云百炼开箱即用的同时，支持接入 OpenAI 兼容中转站、DeepSeek、Groq、Deepgram 及自定义服务商。\n",
                    "  - 语音识别新增 **Deepgram 原生流式 WebSocket**（支持 Nova-3 多语种）与 OpenAI 兼容 `/audio/transcriptions` 分句转写协议。\n",
                    "    - 支持在「模型设置」按场景自由混搭服务商。\n",
                    "- **手动打字 / VR 键盘同步 VRChat 正在输入提示：**\n",
                    "  - 同步触发 VRChat `/chatbox/typing` 气泡；停手 5 秒后自动熄灭。\n\n",
                    "## 优化与修复\n\n",
                    "1. 锁定穿透状态下悬停「已锁」按钮即可直接解锁。\n",
                    "2. 完整更新日志见 [GitHub Releases](https://github.com/Remilia-Scarlet/VRCMuteHelper/releases)。\n\n",
                    "> 提示：升级会自动保留原有 `config.json` 与本地日志文件。\n",
                )),
            );
            host.ui.set_show_update_dialog(true);
            host.surface
                .render_if_needed()
                .expect("render settings_update_dialog")
                .to_vec()
        }
        "settings_update_dialog_elements" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_update_available(true);
            host.ui.set_update_ready(true);
            host.ui.set_update_current_version("1.1.0".into());
            host.ui.set_update_latest_version("1.2.0".into());
            host.ui.set_update_progress(1.0);
            host.ui.set_update_status_text("新版本已下载完成，点击即可覆盖更新并重启".into());
            host.ui.set_update_release_note_blocks(
                vrc_render::markdown::build_markdown_model(concat!(
                    "### 升级步骤与扩展语法\n\n",
                    "1. 支持 **加粗内嵌 `/audio/transcriptions` 代码**、*斜体* 与 ~~已废弃选项~~。\n",
                    "2. 完整发布说明请访问 [GitHub Releases](https://github.com/Remilia-Scarlet/VRCMuteHelper/releases)。\n\n",
                    "---\n\n",
                    "> 注意：旧版自定义模型配置会自动迁移至 `config.json`，无需重新填写。\n\n",
                    "```json\n",
                    "{\"protocol\": \"deepgram-ws\", \"model\": \"nova-3\"}\n",
                    "```\n",
                )),
            );
            host.ui.set_show_update_dialog(true);
            host.surface
                .render_if_needed()
                .expect("render settings_update_dialog_elements")
                .to_vec()
        }
        "settings_apikey_dialog" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_show_apikey_tutorial(true);
            host.surface
                .render_if_needed()
                .expect("render settings_apikey_dialog")
                .to_vec()
        }
        "settings_config_tooltip" => {
            let mut host = build_populated_settings(w, h);
            host.ui.set_active_tab(0);
            let _ = host.surface.render_if_needed();
            host.surface
                .inject_pointer_moved(94.0, (h as f32 - 32.0).max(10.0));
            host.surface
                .render_if_needed()
                .expect("render settings_config_tooltip")
                .to_vec()
        }
        "speak_desktop" | "speak_narrow" | "speak_local_loading" => {
            let mut host = SpeakHudHost::new(w, h).expect("create SpeakHudHost");
            host.ui.set_status_text(
                if name == "speak_local_loading" {
                    "监听中"
                } else {
                    "识别中"
                }
                .into(),
            );
            host.ui.set_status_level(1);
            host.ui
                .set_local_model_loading(name == "speak_local_loading");
            host.ui.set_mic_name("Steam Streaming Microphone".into());
            host.ui.set_vad_active(true);
            let bars = Rc::new(VecModel::from(vec![
                0.2_f32, 0.45, 0.8, 0.65, 0.9, 0.5, 0.35, 0.7, 0.85, 0.6, 0.4, 0.55, 0.3, 0.2,
            ]));
            host.ui.set_wave_bars(bars.into());
            host.ui.set_editable_mode(true);
            host.ui
                .set_draft_text("大家好，今天晚上一起去逛新的夜景世界吧！".into());
            host.ui
                .set_preview_translation_text("Hello everyone, let's visit the new night-view world tonight!".into());
            host.ui.set_char_count(20);
            host.ui.set_translate_en(true);
            host.ui.set_send_translation_only(true);
            host.ui.set_auto_send(name == "speak_narrow");
            host.ui.set_locked(name == "speak_narrow");
            host.ui.set_send_hotkey_hint("Enter".into());
            host.ui.set_clear_hotkey_hint("Backspace".into());
            host.surface.render_if_needed().expect("render speak_hud").to_vec()
        }
        "speak_error" => {
            let mut host = SpeakHudHost::new(w, h).expect("create SpeakHudHost");
            host.ui.set_status_text("权限/余额异常".into());
            host.ui.set_status_level(3);
            host.ui
                .set_error_detail("权限/余额异常（Arrearage）：Access denied, please make sure your account is in good standing and has sufficient balance.".into());
            host.ui.set_mic_name("耳机麦克风 (USB Audio)".into());
            host.ui.set_editable_mode(true);
            host.ui.set_editor_focused(true);
            host.ui.set_translate_ja(true);
            host.ui.set_send_hotkey_hint("Enter".into());
            host.ui.set_clear_hotkey_hint("Backspace".into());
            host.surface
                .render_if_needed()
                .expect("render speak_error")
                .to_vec()
        }
        "speak_vr_keyboard" => {
            let mut host = SpeakHudHost::new(w, h).expect("create SpeakHudHost");
            host.ui.set_vr_mode(true);
            host.ui.set_editable_mode(true);
            host.ui.set_vr_keyboard_open(true);
            host.ui.set_status_text("识别中".into());
            host.ui.set_status_level(1);
            host.ui.set_mic_name("Steam Streaming Microphone".into());
            host.ui.set_vad_active(true);
            let bars = Rc::new(VecModel::from(vec![
                0.2_f32, 0.45, 0.8, 0.65, 0.9, 0.5, 0.35, 0.7, 0.85, 0.6, 0.4, 0.55, 0.3, 0.2,
            ]));
            host.ui.set_wave_bars(bars.into());
            host.ui
                .set_draft_text("大家好，今天晚上一起去逛新的夜景世界".into());
            host.ui.set_preview_translation_text(
                "Hello everyone, let's visit the new night-view world tonight!".into(),
            );
            host.ui.set_translate_en(true);
            host.ui.set_send_translation_only(true);
            host.ui.set_vr_ime_badge("中".into());
            host.ui.set_vr_ime_native(true);
            host.ui.set_vr_ime_reading("ba".into());
            let cands = Rc::new(VecModel::from(vec![
                SharedString::from("1. 吧"),
                SharedString::from("2. 罢"),
                SharedString::from("3. 把"),
                SharedString::from("4. 巴"),
                SharedString::from("5. 霸"),
            ]));
            host.ui.set_vr_candidates(cands.into());
            host.ui.set_vr_candidate_selected(0);
            host.ui.set_vr_cand_has_next(true);
            host.ui.set_char_count(17);
            host.surface
                .render_if_needed()
                .expect("render speak_vr_keyboard")
                .to_vec()
        }
        "translate_hud"
        | "translate_hud_tip2"
        | "translate_hud_error"
        | "translate_hud_local_loading" => {
            let mut host = TranslateHudHost::new(w, h).expect("create TranslateHudHost");
            host.ui
                .set_local_model_loading(name == "translate_hud_local_loading");
            if name == "translate_hud_error" {
                host.ui.set_status_text("权限/余额异常".into());
                host.ui.set_status_level(3);
                host.ui.set_error_detail(
                    "权限/余额异常（Arrearage）：Access denied, please make sure your account is in good standing and has sufficient balance."
                        .into(),
                );
            } else {
                host.ui.set_status_text("实时同传中".into());
                host.ui.set_status_level(1);
            }
            host.ui.set_source_label("VRChat.exe".into());
            host.ui.set_sync_to_osc(false);
            if name == "translate_hud_tip2" {
                host.ui.set_footer_hint_index(1);
            }
            let items = Rc::new(VecModel::from(vec![
                SubtitleItem {
                    speaker_id: "S1".into(),
                    speaker_color: Color::from_rgb_u8(0x38, 0xbd, 0xf8),
                    source_lang: "JA".into(),
                    original_text: "こんばんは！このワールドすごく綺麗ですね。".into(),
                    translated_text: "晚上好！这个世界真的好漂亮啊。".into(),
                    is_final: true,
                },
                SubtitleItem {
                    speaker_id: "S2".into(),
                    speaker_color: Color::from_rgb_u8(0x34, 0xd3, 0x99),
                    source_lang: "EN".into(),
                    original_text: "Yeah, wait until you see the rooftop mirror area!".into(),
                    translated_text: "是啊，等会儿你去看看天台的镜子区！".into(),
                    is_final: true,
                },
                SubtitleItem {
                    speaker_id: "S1".into(),
                    speaker_color: Color::from_rgb_u8(0x38, 0xbd, 0xf8),
                    source_lang: "JA".into(),
                    original_text: "今から一緒に写真撮りましょうか…".into(),
                    translated_text: "现在要不要一起去拍张照呢…".into(),
                    is_final: false,
                },
            ]));
            host.ui.set_items(items.into());
            host.surface
                .render_if_needed()
                .expect("render translate_hud")
                .to_vec()
        }
        "translate_hud_cascade" => {
            let mut host = TranslateHudHost::new(w, h).expect("create TranslateHudHost");
            host.ui.set_status_text("识别中".into());
            host.ui.set_status_level(1);
            host.ui.set_source_label("VRChat.exe".into());
            host.ui.set_sync_to_osc(true);
            host.ui.set_footer_hint_index(1);
            let items = Rc::new(VecModel::from(vec![
                SubtitleItem {
                    speaker_id: "S1".into(),
                    speaker_color: Color::from_rgb_u8(0x38, 0xbd, 0xf8),
                    source_lang: "EN".into(),
                    original_text: "Anyone up for a round of Murder 4 after this?".into(),
                    translated_text: "待会儿有人想一起玩一局 Murder 4 吗？".into(),
                    is_final: true,
                },
                SubtitleItem {
                    speaker_id: "S1".into(),
                    speaker_color: Color::from_rgb_u8(0x38, 0xbd, 0xf8),
                    source_lang: "JA".into(),
                    original_text: "いいですね！でもちょっとだけアバター変えてきます。".into(),
                    translated_text: "好呀！不过我先去稍微换一下模型。".into(),
                    is_final: true,
                },
                SubtitleItem {
                    speaker_id: "S1".into(),
                    speaker_color: Color::from_rgb_u8(0x38, 0xbd, 0xf8),
                    source_lang: "KO".into(),
                    original_text: "저도 같이 갈게요, 잠깐만 기다려 주세요…".into(),
                    translated_text: "译文中…".into(),
                    is_final: false,
                },
            ]));
            host.ui.set_items(items.into());
            host.surface
                .render_if_needed()
                .expect("render translate_hud_cascade")
                .to_vec()
        }
        "translate_hud_multi" => {
            let mut host = TranslateHudHost::new(w, h).expect("create TranslateHudHost");
            host.ui.set_status_text("实时同传中".into());
            host.ui.set_status_level(1);
            host.ui.set_source_label("VRChat.exe".into());
            host.ui.set_sync_to_osc(true);
            host.ui.set_footer_hint_index(1);
            let items = Rc::new(VecModel::from(vec![
                SubtitleItem {
                    speaker_id: "S1".into(),
                    speaker_color: Color::from_rgb_u8(0x38, 0xbd, 0xf8),
                    source_lang: "EN".into(),
                    original_text: "Anyone up for a round of Murder 4 after this?".into(),
                    translated_text: "待会儿有人想一起玩一局 Murder 4 吗？".into(),
                    is_final: true,
                },
                SubtitleItem {
                    speaker_id: "S2".into(),
                    speaker_color: Color::from_rgb_u8(0xfb, 0x92, 0x3c),
                    source_lang: "JA".into(),
                    original_text: "いいですね！でもちょっとだけアバター変えてきます。".into(),
                    translated_text: "好呀！不过我先去稍微换一下模型。".into(),
                    is_final: true,
                },
                SubtitleItem {
                    speaker_id: "S3".into(),
                    speaker_color: Color::from_rgb_u8(0xa7, 0x8b, 0xfa),
                    source_lang: "KO".into(),
                    original_text: "저도 같이 갈게요! 거울 앞에서 잠깐만 기다려 주세요.".into(),
                    translated_text: "我也一起去！请在镜子前面稍等我一下。".into(),
                    is_final: true,
                },
                SubtitleItem {
                    speaker_id: "S1".into(),
                    speaker_color: Color::from_rgb_u8(0x38, 0xbd, 0xf8),
                    source_lang: "EN".into(),
                    original_text: "No rush, we'll open a Friends+ instance and drop a portal.".into(),
                    translated_text: "不着急，我们先开个好友房然后放个传送门。".into(),
                    is_final: true,
                },
                SubtitleItem {
                    speaker_id: "S4".into(),
                    speaker_color: Color::from_rgb_u8(0x34, 0xd3, 0x99),
                    source_lang: "JA".into(),
                    original_text: "あ、新しいワールドの夜景もすごく綺麗だったよ！".into(),
                    translated_text: "对了，新世界的夜景也超级漂亮哦！".into(),
                    is_final: true,
                },
                SubtitleItem {
                    speaker_id: "S2".into(),
                    speaker_color: Color::from_rgb_u8(0xfb, 0x92, 0x3c),
                    source_lang: "JA".into(),
                    original_text: "準備できたよ、今すぐポータルに入るね…".into(),
                    translated_text: "我准备好啦，马上进传送门…".into(),
                    is_final: false,
                },
            ]));
            host.ui.set_items(items.into());
            host.surface
                .render_if_needed()
                .expect("render translate_hud_multi")
                .to_vec()
        }
        "translate_hud_tall" | "translate_hud_scrolled" => {
            let mut host = TranslateHudHost::new(w, h).expect("create TranslateHudHost");
            host.ui.set_status_text("监听中(级联)".into());
            host.ui.set_status_level(1);
            host.ui.set_source_label("VRChat.exe".into());
            host.ui.set_sync_to_osc(true);
            let sample_pairs = [
                ("S1", (0x38, 0xbd, 0xf8), "ja", "こんばんは！今日は人が多いですね。", "晚上好！今天人好多啊。"),
                ("S2", (0xfb, 0x92, 0x3c), "en", "Yeah, the weekend lobby is always packed.", "是啊，周末大厅总是人山人海的。"),
                ("S1", (0x38, 0xbd, 0xf8), "ja", "このワールドの夜景、すごく綺麗だよね。", "这个世界的夜景真的好漂亮。"),
                ("S3", (0xa7, 0x8b, 0xfa), "ko", "저기 옥상에 거울도 있대요!", "听说那边天台上还有镜子呢！"),
                ("S1", (0x38, 0xbd, 0xf8), "ja", "本当？じゃあ今から上がってみようか。", "真的吗？那我们现在上去看看吧。"),
                ("S2", (0xfb, 0x92, 0x3c), "en", "Hold on, let me switch to a lighter avatar first.", "稍等，我先换个轻量一点的模型。"),
                ("S1", (0x38, 0xbd, 0xf8), "ja", "あ、そのアバター可愛い！どこで買ったの？", "啊，那个模型好可爱！在哪买的？"),
                ("S2", (0xfb, 0x92, 0x3c), "en", "Found it on Booth last night, it was on sale.", "昨晚在 Booth 上找到的，正好打折。"),
                ("S3", (0xa7, 0x8b, 0xfa), "ko", "다들 준비됐으면 사진 찍어요!", "大家都准备好的话就来拍张照吧！"),
                ("S1", (0x38, 0xbd, 0xf8), "ja", "オッケー、カメラ出すね！", "好嘞，我把相机拿出来！"),
            ];
            let items = Rc::new(VecModel::from(
                sample_pairs
                    .into_iter()
                    .map(|(spk, (r, g, b), lang, orig, trans)| SubtitleItem {
                        speaker_id: spk.into(),
                        speaker_color: Color::from_rgb_u8(r, g, b),
                        source_lang: lang.into(),
                        original_text: orig.into(),
                        translated_text: trans.into(),
                        is_final: true,
                    })
                    .collect::<Vec<_>>(),
            ));
            host.ui.set_items(items.into());
            if name == "translate_hud_scrolled" {
                let _ = host.surface.render_if_needed();
                host.surface
                    .inject_pointer_scrolled(400.0, 260.0, 0.0, 240.0);
            }
            host.surface
                .render_if_needed()
                .expect("render translate_hud_tall/scrolled")
                .to_vec()
        }
        "chatbox_preview" => {
            let mut host = ChatboxPreviewHost::new(w, h).expect("create ChatboxPreviewHost");
            host.ui.set_message_text(
                "大家好，今天晚上一起去逛新的夜景世界吧！\nHello everyone, let's visit the new night-view world tonight!"
                    .into(),
            );
            host.ui.set_char_count(78);
            host.ui.set_typing(false);
            host.surface
                .render_if_needed()
                .expect("render chatbox_preview")
                .to_vec()
        }
        other => panic!("unknown scene: {other}"),
    }
}

/// Composites a premultiplied RGBA8 buffer over `backdrop` and encodes a standard 24-bit RGB PNG.
fn write_png_composited(
    path: &Path,
    width: u32,
    height: u32,
    premul_rgba: &[u8],
    backdrop: [u8; 3],
) -> Result<(), String> {
    let png = encode_png_rgb_from_premul(width, height, premul_rgba, backdrop)?;
    fs::write(path, png).map_err(|e| format!("I/O error: {e}"))
}

/// Encodes premultiplied RGBA8 pixels composited onto `backdrop` as a valid RGB PNG byte stream.
///
/// Uses uncompressed (stored) zlib blocks so no external compression crate is required while
/// staying 100% compliant with RFC 1950 and the PNG specification.
fn encode_png_rgb_from_premul(
    width: u32,
    height: u32,
    premul_rgba: &[u8],
    backdrop: [u8; 3],
) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("image dimensions must be non-zero".into());
    }
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or("image size overflow")?;
    if premul_rgba.len() != expected_len {
        return Err(format!(
            "pixel buffer length mismatch: got {}, expected {expected_len}",
            premul_rgba.len()
        ));
    }

    // Build filtered scanlines (filter type 0 = None + RGB triplets per row).
    let row_bytes = 1 + (width as usize) * 3;
    let mut raw_scanlines = Vec::with_capacity(row_bytes * (height as usize));
    for y in 0..height as usize {
        raw_scanlines.push(0u8); // Filter type 0 (None)
        for x in 0..width as usize {
            let idx = (y * (width as usize) + x) * 4;
            let [r, g, b] = composite_premul_pixel(
                [
                    premul_rgba[idx],
                    premul_rgba[idx + 1],
                    premul_rgba[idx + 2],
                    premul_rgba[idx + 3],
                ],
                backdrop,
            );
            raw_scanlines.push(r);
            raw_scanlines.push(g);
            raw_scanlines.push(b);
        }
    }

    let zlib_data = wrap_zlib_stored(&raw_scanlines);

    let mut png = Vec::with_capacity(64 + zlib_data.len());
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 2; // color type: Truecolor RGB
    ihdr[10] = 0; // compression: deflate
    ihdr[11] = 0; // filter: adaptive
    ihdr[12] = 0; // interlace: none
    append_png_chunk(&mut png, *b"IHDR", &ihdr);
    append_png_chunk(&mut png, *b"IDAT", &zlib_data);
    append_png_chunk(&mut png, *b"IEND", &[]);
    Ok(png)
}

/// Composites one premultiplied RGBA8 pixel onto an opaque RGB backdrop.
fn composite_premul_pixel(premul: [u8; 4], backdrop: [u8; 3]) -> [u8; 3] {
    let inv_a = 255u16 - u16::from(premul[3]);
    let blend = |fg: u8, bg: u8| -> u8 {
        let out = u16::from(fg) + (u16::from(bg) * inv_a + 127) / 255;
        out.min(255) as u8
    };
    [
        blend(premul[0], backdrop[0]),
        blend(premul[1], backdrop[1]),
        blend(premul[2], backdrop[2]),
    ]
}

/// Wraps raw bytes in a valid RFC 1950 zlib stream using uncompressed DEFLATE stored blocks.
fn wrap_zlib_stored(data: &[u8]) -> Vec<u8> {
    const MAX_BLOCK: usize = 65_535;
    let block_count = data.len().div_ceil(MAX_BLOCK).max(1);
    let mut out = Vec::with_capacity(2 + data.len() + block_count * 5 + 4);

    // Zlib header: CMF=0x78 (deflate, 32K window), FLG=0x01 (FCHECK makes (CMF<<8|FLG)%31 == 0).
    out.push(0x78);
    out.push(0x01);

    let mut offset = 0;
    loop {
        let remaining = data.len() - offset;
        let chunk_len = remaining.min(MAX_BLOCK);
        let is_final = offset + chunk_len >= data.len();

        out.push(if is_final { 0x01 } else { 0x00 }); // BFINAL | BTYPE=00 (stored)
        let len_u16 = chunk_len as u16;
        out.extend_from_slice(&len_u16.to_le_bytes());
        out.extend_from_slice(&(!len_u16).to_le_bytes());
        out.extend_from_slice(&data[offset..offset + chunk_len]);

        offset += chunk_len;
        if is_final {
            break;
        }
    }

    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn append_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let crc = crc32_png(&chunk_type, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

fn crc32_png(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_handles_filters_size_and_output_dir() {
        let args: Vec<String> = vec![
            "--out",
            "custom/dir",
            "--only",
            "settings, Speak_Narrow",
            "--size",
            "720x520",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let opts = parse_args(&args).expect("parse valid args");
        assert_eq!(opts.out_dir, PathBuf::from("custom/dir"));
        assert_eq!(opts.only, vec!["settings", "speak_narrow"]);
        assert_eq!(opts.size_override, Some((720, 520)));
        assert!(!opts.list_only);
    }

    #[test]
    fn parse_size_and_scene_selection_reject_invalid_inputs() {
        assert!(parse_size("0x100").is_err());
        assert!(parse_size("800").is_err());
        assert!(parse_size("5000x500").is_err());
        assert_eq!(parse_size("840X720").unwrap(), (840, 720));

        assert!(select_scenes(&["nonexistent".into()]).is_err());
        let settings = select_scenes(&["settings".into()]).unwrap();
        assert!(settings.iter().all(|s| s.group == "settings"));
        assert!(settings.len() >= 5);
    }

    #[test]
    fn premul_compositing_handles_opaque_transparent_and_half_alpha() {
        assert_eq!(
            composite_premul_pixel([100, 150, 200, 255], [10, 20, 30]),
            [100, 150, 200]
        );
        assert_eq!(
            composite_premul_pixel([0, 0, 0, 0], [10, 20, 30]),
            [10, 20, 30]
        );
        // Half-alpha premultiplied white (128,128,128,128) over black (0,0,0) stays 128
        assert_eq!(
            composite_premul_pixel([128, 128, 128, 128], [0, 0, 0]),
            [128, 128, 128]
        );
    }

    #[test]
    fn png_encoder_produces_valid_signature_chunks_and_checksums() {
        // Known Adler-32 vector for "Wikipedia" is 0x11E60398
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        // Known PNG CRC32 for empty IEND chunk is 0xAE426082
        assert_eq!(crc32_png(b"IEND", &[]), 0xAE42_6082);

        assert!(encode_png_rgb_from_premul(0, 10, &[], BACKDROP_RGB).is_err());
        assert!(encode_png_rgb_from_premul(2, 2, &[0u8; 4], BACKDROP_RGB).is_err());

        // Multi-block zlib test (> 65535 raw scanline bytes: 200x120 => 72,120 bytes)
        let pixels = vec![0x80u8; 200 * 120 * 4];
        let png = encode_png_rgb_from_premul(200, 120, &pixels, BACKDROP_RGB).expect("encode png");
        assert_eq!(&png[0..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
        assert_eq!(&png[png.len() - 4..], &0xAE42_6082u32.to_be_bytes());
    }
}
