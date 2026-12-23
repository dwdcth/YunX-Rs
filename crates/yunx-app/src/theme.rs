use cpui::{Align, Color, IconName, Sizing, Style, Theme, Tone, Ui};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccentPreset {
    pub name: &'static str,
    pub seed: u32,
}

pub const ACCENT_PRESETS: &[AccentPreset] = &[
    AccentPreset {
        name: "云析蓝",
        seed: 0x3B63D6,
    },
    AccentPreset {
        name: "翡翠绿",
        seed: 0x0D9488,
    },
    AccentPreset {
        name: "星云紫",
        seed: 0x7C3AED,
    },
    AccentPreset {
        name: "珊瑚红",
        seed: 0xE11D48,
    },
    AccentPreset {
        name: "琥珀橙",
        seed: 0xD97706,
    },
    AccentPreset {
        name: "石墨灰",
        seed: 0x475569,
    },
];

pub fn build_theme(dark: bool, seed_rgb: u32, compact: bool) -> Theme {
    let accent = Color::hex(seed_rgb);
    let mut base = if dark {
        Theme {
            background: Color::hex(0x0E1117),
            surface: Color::hex(0x161B24),
            muted: Color::hex(0x1E2532),
            border: Color::hex(0x283142),
            border_strong: Color::hex(0x3B475E),
            foreground: Color::hex(0xE8ECF4),
            muted_foreground: Color::hex(0x94A3B8),
            success: Color::hex(0x22C55E),
            warning: Color::hex(0xF59E0B),
            danger: Color::hex(0xEF4444),
            radius_sm: 6.0,
            radius: 9.0,
            radius_lg: 13.0,
            control_height_sm: 28.0,
            control_height: 34.0,
            control_height_lg: 40.0,
            row_height: 38.0,
            ..Theme::dark().with_accent(accent)
        }
    } else {
        Theme {
            background: Color::hex(0xF4F6FB),
            surface: Color::hex(0xFFFFFF),
            muted: Color::hex(0xECEFF6),
            border: Color::hex(0xDCE1EC),
            border_strong: Color::hex(0xC2CBDC),
            foreground: Color::hex(0x141A26),
            muted_foreground: Color::hex(0x5B667A),
            success: Color::hex(0x16A34A),
            warning: Color::hex(0xD97706),
            danger: Color::hex(0xDC2626),
            radius_sm: 6.0,
            radius: 9.0,
            radius_lg: 13.0,
            control_height_sm: 28.0,
            control_height: 34.0,
            control_height_lg: 40.0,
            row_height: 38.0,
            ..Theme::light().with_accent(accent)
        }
    };
    if compact {
        base = base.compact();
    }
    base
}

/// Platform display metadata shared across Drive, Resolve, Download, and Login modals.
#[derive(Debug, Clone, Copy)]
pub struct PlatformMeta {
    pub key: &'static str,
    pub name: &'static str,
    pub short: &'static str,
    pub color: u32,
    pub hint: &'static str,
    pub has_password: bool,
    pub has_cdp: bool,
}

pub const CLOUD_PLATFORMS: &[PlatformMeta] = &[
    PlatformMeta {
        key: "quark",
        name: "夸克网盘",
        short: "夸克",
        color: 0x4F46E5,
        hint: "__pus; __puus",
        has_password: false,
        has_cdp: true,
    },
    PlatformMeta {
        key: "uc",
        name: "UC网盘",
        short: "UC",
        color: 0xF97316,
        hint: "__pus; __puus",
        has_password: false,
        has_cdp: true,
    },
    PlatformMeta {
        key: "xunlei",
        name: "迅雷云盘",
        short: "迅雷",
        color: 0x0EA5E9,
        hint: "localStorage credentials_... 或 access_token",
        has_password: true,
        has_cdp: true,
    },
    PlatformMeta {
        key: "baidu",
        name: "百度网盘",
        short: "百度",
        color: 0x2563EB,
        hint: "BDUSS=...",
        has_password: false,
        has_cdp: true,
    },
    PlatformMeta {
        key: "c139",
        name: "移动云盘",
        short: "139",
        color: 0x0D9488,
        hint: "authorization 或 Os_SSo_Sid; RMKEY",
        has_password: false,
        has_cdp: true,
    },
    PlatformMeta {
        key: "pan123",
        name: "123云盘",
        short: "123",
        color: 0x0284C7,
        hint: "支持账号密码登录",
        has_password: true,
        has_cdp: false,
    },
    PlatformMeta {
        key: "pan115",
        name: "115网盘",
        short: "115",
        color: 0x334155,
        hint: "UID=...; SEID=...",
        has_password: false,
        has_cdp: true,
    },
    PlatformMeta {
        key: "guangya",
        name: "光鸭云盘",
        short: "光鸭",
        color: 0xEAB308,
        hint: "支持账号密码登录",
        has_password: true,
        has_cdp: false,
    },
    PlatformMeta {
        key: "ilanzou",
        name: "蓝奏优享",
        short: "优享",
        color: 0x6366F1,
        hint: "支持账号密码登录",
        has_password: true,
        has_cdp: false,
    },
    PlatformMeta {
        key: "lanzou",
        name: "蓝奏云",
        short: "蓝奏",
        color: 0x06B6D4,
        hint: "ylogin=...; phpdisk_info=...",
        has_password: false,
        has_cdp: true,
    },
];

pub const VIDEO_PLATFORMS: &[(&str, &str, bool, &str)] = &[
    ("BILIBILI", "哔哩哔哩", true, "SESSDATA=..."),
    ("XHS", "小红书", true, "web_session=..."),
    ("PIXIV", "Pixiv", true, "PHPSESSID=..."),
    ("DOUYIN", "抖音（CDP 无头解析）", false, "无需登录，通过系统 Chromium 无头解析"),
    ("WEIBO", "微博", false, "匿名可直接解析"),
    ("KUAISHOU", "快手", false, "匿名可直接解析"),
    ("ACFUN", "AcFun", false, "匿名可直接解析"),
];

pub fn platform_display(key: &str) -> &'static str {
    let lower = key.to_ascii_lowercase();
    for p in CLOUD_PLATFORMS {
        if p.key == lower {
            return p.short;
        }
    }
    match lower.as_str() {
        "bilibili" => "B站",
        "xhs" => "小红书",
        "douyin" => "抖音",
        "weibo" => "微博",
        "kuaishou" => "快手",
        "acfun" => "AcFun",
        "pixiv" => "Pixiv",
        "github" => "GitHub",
        "browser" => "浏览器",
        "aria2" => "aria2",
        "ftp" => "FTP",
        "magnet" => "磁力",
        "ed2k" => "ed2k",
        _ => "通用",
    }
}

pub fn card_style(t: &Theme) -> Style {
    Style::column()
        .w_fill()
        .p(18)
        .gap(12)
        .bg(t.surface)
        .border(1, t.border)
        .rounded(t.radius_lg)
}

/// 统一弹窗标题栏（CPUI 0.4.3 的 Dialog 不内置关闭图标），按目标平台窗口习惯布局：
/// - macOS：关闭按钮在左上角（`[×] 标题`）；
/// - Windows / Linux：关闭按钮在右上角（`标题 … [×]`）。
/// 点击关闭图标会自动调用 `ui.close_dialog(dialog_key)` 并返回 `true`，调用方可顺手清理进行中状态。
pub fn dialog_header(ui: &mut Ui<'_>, title: &str, dialog_key: &str) -> bool {
    let mut closed = false;
    let close_on_left = cfg!(target_os = "macos");
    let mut row = ui.row().w_fill().items_center().gap(10);
    if !close_on_left {
        row = row.justify_between();
    }
    row.children(|ui| {
        if close_on_left {
            if ui
                .button("关闭")
                .icon(IconName::Close)
                .icon_only()
                .ghost()
                .small()
                .tooltip("关闭")
                .clicked()
            {
                ui.close_dialog(dialog_key);
                closed = true;
            }
            ui.text(title).text_size(17).font_semibold().truncate();
        } else {
            ui.text(title).text_size(17).font_semibold().truncate();
            if ui
                .button("关闭")
                .icon(IconName::Close)
                .icon_only()
                .ghost()
                .small()
                .tooltip("关闭")
                .clicked()
            {
                ui.close_dialog(dialog_key);
                closed = true;
            }
        }
    });
    closed
}

pub fn stat_card(ui: &mut Ui<'_>, icon: IconName, label: &str, value: &str, sub: &str, tone: Tone) {
    let t = ui.theme();
    let icon_color = match tone {
        Tone::Accent => t.accent,
        Tone::Success => t.success,
        Tone::Warning => t.warning,
        Tone::Danger => t.danger,
        Tone::Neutral => t.muted_foreground,
    };
    ui.container(
        Style::column()
            .w_fill()
            .p(14)
            .gap(6)
            .bg(t.surface)
            .border(1, t.border)
            .rounded(t.radius_lg),
    )
    .children(|ui| {
        ui.row().w_fill().items_center().justify_between().children(|ui| {
            ui.text(label).text_sm().muted();
            ui.container(
                Style::row()
                    .w(28)
                    .h(28)
                    .items_center()
                    .justify_center()
                    .bg(icon_color.alpha(0.12))
                    .rounded(8),
            )
            .children(|ui| {
                ui.icon(icon).size(15).text_color(icon_color);
            });
        });
        ui.text(value).text_size(20).font_bold().mono();
        if !sub.is_empty() {
            ui.text(sub).text_sm().muted().truncate();
        }
    });
}

pub fn page_header(ui: &mut Ui<'_>, title: &str, subtitle: &str, actions: impl FnOnce(&mut Ui<'_>)) {
    let t = ui.theme();
    let surface = t.surface;
    let border = t.border;
    ui.column().w_fill().bg(surface).children(|ui| {
        ui.row()
            .w_fill()
            .px(24)
            .py(15)
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text(title).text_size(20).font_bold();
                    ui.text(subtitle).text_sm().muted();
                });
                ui.row().gap(8).items_center().children(actions);
            });
        ui.container(Style::row().w_fill().h(1).bg(border))
            .children(|_| {});
    });
}

pub fn empty_state(ui: &mut Ui<'_>, icon: IconName, title: &str, desc: &str) {
    let t = ui.theme();
    ui.container(
        Style::column()
            .w_fill()
            .py(44)
            .px(20)
            .gap(10)
            .items_center()
            .justify_center(),
    )
    .children(|ui| {
        ui.container(
            Style::row()
                .w(52)
                .h(52)
                .items_center()
                .justify_center()
                .bg(t.accent.alpha(0.10))
                .rounded(999),
        )
        .children(|ui| {
            ui.icon(icon).size(24).text_color(t.accent);
        });
        ui.text(title).text_size(15).font_semibold();
        ui.text(desc).text_sm().muted().text_align(Align::Center);
    });
}

/// Custom vector brand badge drawn cleanly on CPU canvas.
pub fn brand_logo(ui: &mut Ui<'_>, size: f32) {
    ui.canvas(Sizing::Fixed(size), Sizing::Fixed(size)).paint(|p| {
        let (w, h) = p.size();
        let accent = p.theme().accent;
        let accent_fg = p.theme().accent_foreground;
        p.rounded(cpui::Rect::new(0.0, 0.0, w, h), w * 0.28, accent);
        // Subtle stylized cloud/arrow glyph using clean rounded shapes
        p.rounded(
            cpui::Rect::new(w * 0.22, h * 0.44, w * 0.56, h * 0.24),
            h * 0.12,
            accent_fg,
        );
        p.rounded(
            cpui::Rect::new(w * 0.34, h * 0.28, w * 0.32, h * 0.28),
            w * 0.16,
            accent_fg,
        );
        p.rounded(
            cpui::Rect::new(w * 0.45, h * 0.52, w * 0.10, h * 0.24),
            w * 0.05,
            accent,
        );
        p.rounded(
            cpui::Rect::new(w * 0.36, h * 0.68, w * 0.28, h * 0.09),
            w * 0.04,
            accent,
        );
    });
}

pub fn fmt_bytes(n: i64) -> String {
    if n <= 0 {
        return "0 B".to_string();
    }
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut idx = 0;
    while v >= 1024.0 && idx + 1 < UNITS.len() {
        v /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[idx])
    }
}

pub fn fmt_speed(bps: i64) -> String {
    if bps > 0 {
        format!("{}/s", fmt_bytes(bps))
    } else {
        "—".to_string()
    }
}

pub fn fmt_remain(ms: i64) -> String {
    if ms <= 0 {
        return "—".to_string();
    }
    let s = (ms + 500) / 1000;
    if s < 60 {
        format!("{s} 秒")
    } else if s < 3600 {
        format!("{} 分 {} 秒", s / 60, s % 60)
    } else {
        format!("{} 时 {} 分", s / 3600, (s % 3600) / 60)
    }
}

pub fn fmt_ts(secs: i64) -> String {
    if secs <= 0 {
        return "—".to_string();
    }
    let ts = if secs > 10_000_000_000 {
        secs / 1000
    } else {
        secs
    };
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "—".to_string())
}

pub fn load_app_icon() -> Option<cpui::Bitmap> {
    const ICON_BYTES: &[u8] = include_bytes!("../assets/appicon.png");
    let decoder = png::Decoder::new(std::io::Cursor::new(ICON_BYTES));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size().unwrap_or(0)];
    if buf.is_empty() {
        return None;
    }
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for chunk in bytes.chunks_exact(3) {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        _ => return None,
    };
    cpui::Bitmap::from_rgba(info.width, info.height, rgba)
}

pub fn fallback_tray_icon() -> cpui::Bitmap {
    let s = 32u32;
    let mut rgba = vec![0u8; (s * s * 4) as usize];
    for y in 0..s {
        for x in 0..s {
            let dx = (x as f32 - 15.5) / 14.0;
            let dy = (y as f32 - 15.5) / 14.0;
            if dx * dx + dy * dy <= 1.0 {
                let i = ((y * s + x) * 4) as usize;
                rgba[i] = 0x3B;
                rgba[i + 1] = 0x63;
                rgba[i + 2] = 0xD6;
                rgba[i + 3] = 255;
            }
        }
    }
    cpui::Bitmap::from_rgba(s, s, rgba).expect("valid fallback tray icon")
}
