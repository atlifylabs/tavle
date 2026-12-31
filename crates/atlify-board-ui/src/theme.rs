use std::borrow::Cow;
use std::path::Path;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{
    App, Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, Hsla, SharedString, Window, px,
    rgb,
};

/// Geometric monochrome atlify-board peer-to-peer mesh logo (`assets/atlify-board-logo.svg`).
pub const ATLIFY_BOARD_LOGO_SVG: &[u8] = include_bytes!("../../../assets/atlify-board-logo.svg");

/// Exact Vercel Board visual theme tokens (`style.css`: "mono, quiet, one accent, hairlines only under headers")
/// paired with crisp desktop chrome tokens for native GPUI windows.
#[derive(Debug, Clone, Copy)]
pub struct BoardPalette {
    pub dark: bool,
    pub bg: Hsla,
    pub sidebar_bg: Hsla,
    pub titlebar_bg: Hsla,
    pub elevated: Hsla,
    pub bright: Hsla,
    pub dim: Hsla,
    pub muted: Hsla,
    pub faint: Hsla,
    pub hairline: Hsla,
    pub shade: Hsla,
    pub shade_hover: Hsla,
    pub accent: Hsla,
    pub label_on_accent: Hsla,
    pub red: Hsla,
    pub red_soft: Hsla,
    pub green: Hsla,
    pub green_soft: Hsla,
    pub amber: Hsla,
    pub blue: Hsla,
    pub blue_soft: Hsla,
    pub overlay: Hsla,
}

impl BoardPalette {
    pub fn light() -> Self {
        Self {
            dark: false,
            bg: rgb(0xfafafa).into(),
            sidebar_bg: rgb(0xf4f4f5).into(),
            titlebar_bg: rgb(0xf4f4f5).into(),
            elevated: rgb(0xffffff).into(),
            bright: rgb(0x09090b).into(),
            dim: rgb(0x27272a).into(),
            muted: rgb(0x64646c).into(),
            faint: rgb(0x909098).into(),
            hairline: rgb(0xe2e2e5).into(),
            shade: rgb(0xededf0).into(),
            shade_hover: rgb(0xe2e2e6).into(),
            accent: rgb(0x09090b).into(),
            label_on_accent: rgb(0xfafafa).into(),
            red: rgb(0xdc2626).into(),
            red_soft: Hsla {
                h: 0.0,
                s: 0.8,
                l: 0.5,
                a: 0.12,
            },
            green: rgb(0x16a34a).into(),
            green_soft: Hsla {
                h: 0.39,
                s: 0.72,
                l: 0.42,
                a: 0.14,
            },
            amber: rgb(0xd97706).into(),
            blue: rgb(0x2563eb).into(),
            blue_soft: Hsla {
                h: 0.61,
                s: 0.83,
                l: 0.53,
                a: 0.10,
            },
            overlay: Hsla {
                h: 0.0,
                s: 0.0,
                l: 0.0,
                a: 0.36,
            },
        }
    }

    pub fn dark() -> Self {
        Self {
            dark: true,
            bg: rgb(0x09090b).into(),
            sidebar_bg: rgb(0x111114).into(),
            titlebar_bg: rgb(0x111114).into(),
            elevated: rgb(0x16161a).into(),
            bright: rgb(0xfafafa).into(),
            dim: rgb(0xdedee2).into(),
            muted: rgb(0x909098).into(),
            faint: rgb(0x62626a).into(),
            hairline: rgb(0x242429).into(),
            shade: rgb(0x18181c).into(),
            shade_hover: rgb(0x222228).into(),
            accent: rgb(0xfafafa).into(),
            label_on_accent: rgb(0x09090b).into(),
            red: rgb(0xf87171).into(),
            red_soft: Hsla {
                h: 0.0,
                s: 0.85,
                l: 0.65,
                a: 0.16,
            },
            green: rgb(0x22c55e).into(),
            green_soft: Hsla {
                h: 0.39,
                s: 0.72,
                l: 0.45,
                a: 0.16,
            },
            amber: rgb(0xf59e0b).into(),
            blue: rgb(0x60a5fa).into(),
            blue_soft: Hsla {
                h: 0.60,
                s: 0.90,
                l: 0.65,
                a: 0.14,
            },
            overlay: Hsla {
                h: 0.0,
                s: 0.0,
                l: 0.0,
                a: 0.58,
            },
        }
    }

    pub fn for_mode(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }
}

/// Sync GPUI Component's global `Theme` (`colors`, `tokens`, `window_radius`, fonts) with our
/// Board palette so `TitleBar`, `WindowBorder`, `Resizable`, `Scrollbar`, `Input`, `Textarea`,
/// and `Button` feel completely cohesive and native.
pub fn apply_board_theme(
    dark: bool,
    mono_font: SharedString,
    window: Option<&mut Window>,
    cx: &mut App,
) {
    Theme::change(
        if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        },
        window,
        cx,
    );
    let p = BoardPalette::for_mode(dark);
    let theme = Theme::global_mut(cx);
    theme.font_family = mono_font.clone();
    theme.mono_font_family = mono_font;
    theme.font_size = px(13.0);
    theme.mono_font_size = px(13.0);
    theme.radius = px(6.0);
    theme.radius_lg = px(10.0);
    #[cfg(target_os = "linux")]
    {
        theme.window_radius = px(10.0);
    }
    #[cfg(not(target_os = "linux"))]
    {
        theme.window_radius = px(0.0);
    }

    let c = &mut theme.colors;
    c.background = p.bg;
    c.foreground = p.bright;
    c.border = p.hairline;
    c.window_border = p.hairline;
    c.title_bar = p.titlebar_bg;
    c.title_bar_border = p.hairline;
    c.sidebar = p.sidebar_bg;
    c.sidebar_border = p.hairline;
    c.sidebar_foreground = p.dim;
    c.sidebar_accent = p.shade;
    c.sidebar_accent_foreground = p.bright;
    c.muted = p.shade;
    c.muted_foreground = p.muted;
    c.secondary = p.shade;
    c.secondary_hover = p.shade_hover;
    c.secondary_active = p.hairline;
    c.secondary_foreground = p.bright;
    c.accent = p.shade;
    c.accent_foreground = p.bright;
    c.primary = p.accent;
    c.primary_hover = p.dim;
    c.primary_active = p.muted;
    c.primary_foreground = p.label_on_accent;
    c.popover = p.elevated;
    c.popover_foreground = p.bright;
    c.input = p.hairline;
    c.link = p.blue;
    c.link_hover = p.blue;
    c.link_active = p.blue;
    c.ring = p.muted;
    c.caret = p.bright;
    c.selection = if dark {
        Hsla {
            h: 0.60,
            s: 0.85,
            l: 0.60,
            a: 0.34,
        }
    } else {
        Hsla {
            h: 0.61,
            s: 0.85,
            l: 0.55,
            a: 0.24,
        }
    };
    c.danger = p.red;
    c.danger_hover = p.red;
    c.danger_active = p.red;
    c.danger_foreground = rgb(0xffffff).into();
    c.list = p.bg;
    c.list_hover = p.shade;
    c.list_active = p.shade_hover;
    c.list_active_border = p.hairline;
    c.scrollbar = gpui_kit::transparent_black();
    c.scrollbar_thumb = if dark {
        Hsla {
            h: 0.0,
            s: 0.0,
            l: 1.0,
            a: 0.22,
        }
    } else {
        Hsla {
            h: 0.0,
            s: 0.0,
            l: 0.0,
            a: 0.22,
        }
    };
    c.scrollbar_thumb_hover = if dark {
        Hsla {
            h: 0.0,
            s: 0.0,
            l: 1.0,
            a: 0.42,
        }
    } else {
        Hsla {
            h: 0.0,
            s: 0.0,
            l: 0.0,
            a: 0.40,
        }
    };
    c.drag_border = p.muted;
    c.overlay = p.overlay;

    theme.tokens = theme.colors.into();
}

/// Load system color emoji fonts (user-local `~/.local/share/fonts/NotoColorEmoji.ttf`,
/// system Linux `NotoColorEmoji.ttf`, or macOS `Apple Color Emoji.ttc`) into GPUI's text
/// system so emojis render in crisp full color everywhere without triggering COLRv1 mask
/// mismatches in `gpui_renderer_wgpu`'s `swash` rasterizer.
pub fn load_system_fonts(cx: &App) {
    if cfg!(test) || cfg!(target_os = "windows") || cfg!(target_os = "macos") {
        return;
    }

    let existing = cx.text_system().all_font_names();
    let already_has_color_emoji = existing.iter().any(|name| {
        let lower = name.to_ascii_lowercase();
        lower.contains("noto color emoji")
            || lower.contains("apple color emoji")
            || lower.contains("twemoji")
    });
    if already_has_color_emoji {
        return;
    }

    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(Path::new(&home).join(".local/share/fonts/NotoColorEmoji.ttf"));
        candidates.push(Path::new(&home).join(".fonts/NotoColorEmoji.ttf"));
    }
    for sys_path in [
        "/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf",
        "/usr/share/fonts/noto/NotoColorEmoji.ttf",
        "/usr/share/fonts/google-noto-emoji/NotoColorEmoji.ttf",
        "/System/Library/Fonts/Apple Color Emoji.ttc",
    ] {
        candidates.push(sys_path.into());
    }

    let mut fonts_to_add: Vec<Cow<'static, [u8]>> = Vec::new();
    for path in candidates {
        if path.is_file()
            && let Ok(bytes) = std::fs::read(&path)
        {
            fonts_to_add.push(Cow::Owned(bytes));
            break;
        }
    }

    if !fonts_to_add.is_empty()
        && let Err(err) = cx.text_system().add_fonts(fonts_to_add)
    {
        eprintln!("atlify-board-ui: failed to load fallback emoji font: {err}");
    }
}

/// Construct a GPUI [`Font`] with our monospace family and color-emoji fallback chain.
pub fn make_font(family: SharedString, fallbacks: FontFallbacks, weight: FontWeight) -> Font {
    Font {
        family,
        features: FontFeatures::default(),
        fallbacks: Some(fallbacks),
        weight,
        style: FontStyle::Normal,
    }
}

/// Build the `FontFallbacks` chain so emojis always resolve to a full-color bitmap/outline
/// emoji font (`Noto Color Emoji` / `Apple Color Emoji`) before generic text fallbacks.
pub fn emoji_font_fallbacks(cx: &App) -> FontFallbacks {
    let available = cx.text_system().all_font_names();
    #[cfg(target_os = "windows")]
    const CANDIDATES: &[&str] = &[
        "Segoe UI Emoji",
        "Segoe UI Symbol",
        "Noto Color Emoji",
        "Segoe UI",
    ];
    #[cfg(not(target_os = "windows"))]
    const CANDIDATES: &[&str] = &[
        "Apple Color Emoji",
        "Noto Color Emoji",
        "Twemoji Mozilla",
        "EmojiOne Color",
        "DejaVu Sans",
        "Ubuntu Sans",
    ];
    let mut fallbacks: Vec<String> = Vec::new();
    for cand in CANDIDATES {
        if let Some(exact) = available.iter().find(|n| n.eq_ignore_ascii_case(cand))
            && !fallbacks.iter().any(|f| f == exact)
        {
            fallbacks.push(exact.clone());
        }
    }
    if fallbacks.is_empty() {
        #[cfg(target_os = "windows")]
        {
            fallbacks.push("Segoe UI Emoji".to_string());
            fallbacks.push("Segoe UI Symbol".to_string());
        }
        #[cfg(target_os = "macos")]
        {
            fallbacks.push("Apple Color Emoji".to_string());
            fallbacks.push("Helvetica Neue".to_string());
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            fallbacks.push("Noto Color Emoji".to_string());
            fallbacks.push("DejaVu Sans".to_string());
        }
    }
    FontFallbacks::from_fonts(fallbacks)
}

/// Pick the crispest installed monospace font on the host OS (matching Vercel Board's Geist Mono aesthetic).
pub fn resolve_mono_font(cx: &App) -> SharedString {
    const PREFERRED: &[&str] = &[
        "Geist Mono",
        "JetBrains Mono",
        "Cascadia Mono",
        "Cascadia Code",
        "Ubuntu Sans Mono",
        "Noto Sans Mono",
        "SF Mono",
        "Menlo",
        "Consolas",
        "DejaVu Sans Mono",
        "Ubuntu Mono",
        "Noto Mono",
        "Liberation Mono",
        "Courier New",
    ];
    let available = cx.text_system().all_font_names();
    for candidate in PREFERRED {
        if available
            .iter()
            .any(|name| name.eq_ignore_ascii_case(candidate))
        {
            return (*candidate).into();
        }
    }
    if let Some(any_mono) = available
        .iter()
        .find(|n| n.to_ascii_lowercase().contains("mono"))
    {
        return any_mono.clone().into();
    }
    #[cfg(target_os = "macos")]
    {
        "Menlo".into()
    }
    #[cfg(target_os = "windows")]
    {
        "Consolas".into()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "DejaVu Sans Mono".into()
    }
}

/// Full palette of quick reactions available in the message hover picker.
pub const REACTION_PALETTE: [&str; 12] = [
    "👍", "🚀", "🔥", "✅", "👀", "🎉", "❤️", "🔐", "⚡", "🙏", "💡", "🐛",
];

/// Top 4 one-click reactions shown directly inside the floating hover toolbar.
pub const QUICK_HOVER_EMOJIS: [&str; 4] = ["👍", "🚀", "🔥", "✅"];

/// Compact relative timestamp matching Vercel Board (`now`, `2m`, `13m`, `3h`, `2d`).
pub fn relative_time(iso: &str) -> String {
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(iso) else {
        return "".into();
    };
    let secs = (chrono::Utc::now().timestamp() - dt.timestamp()).max(0);
    if secs < 45 {
        "now".into()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

/// Short HH:MM wall time for compact grouped message gutters & tooltips.
pub fn short_clock_time(iso: &str) -> String {
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(iso) else {
        return "".into();
    };
    dt.with_timezone(&chrono::Local).format("%H:%M").to_string()
}

/// Day divider label (`today`, `yesterday`, or `Dec 21`) matching Slack/Board feeds.
pub fn day_divider_label(iso: &str) -> String {
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(iso) else {
        return "today".into();
    };
    let local_date = dt.with_timezone(&chrono::Local).date_naive();
    let today = chrono::Local::now().date_naive();
    if local_date == today {
        "today".into()
    } else if local_date.succ_opt() == Some(today) {
        "yesterday".into()
    } else {
        local_date.format("%b %d").to_string()
    }
}

/// Whether two RFC3339 timestamps are within `max_secs` of each other (for message grouping).
pub fn within_seconds(a_iso: &str, b_iso: &str, max_secs: i64) -> bool {
    let (Ok(a), Ok(b)) = (
        chrono::DateTime::parse_from_rfc3339(a_iso),
        chrono::DateTime::parse_from_rfc3339(b_iso),
    ) else {
        return false;
    };
    (a.timestamp() - b.timestamp()).abs() <= max_secs
}

pub fn format_bytes(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b < 1024.0 {
        format!("{bytes} B")
    } else if b < 1024.0 * 1024.0 {
        format!("{:.1} KB", b / 1024.0)
    } else {
        format!("{:.1} MB", b / (1024.0 * 1024.0))
    }
}

/// Convert canonical reaction shortcodes back into crisp display glyphs.
pub fn display_emoji(code: &str) -> String {
    match code {
        "thumbs_up" | "+1" => "👍".into(),
        "thumbs_down" | "-1" => "👎".into(),
        "rocket" => "🚀".into(),
        "fire" => "🔥".into(),
        "eyes" => "👀".into(),
        "tada" => "🎉".into(),
        "white_check_mark" => "✅".into(),
        "closed_lock_with_key" => "🔐".into(),
        "heart" => "❤️".into(),
        "zap" => "⚡".into(),
        "pray" => "🙏".into(),
        "bulb" => "💡".into(),
        "bug" => "🐛".into(),
        other => other.to_string(),
    }
}

/// Abbreviate an Iroh endpoint ID for compact display in the sidebar brand subtitle.
pub fn short_id(id: &str) -> String {
    if id.len() <= 14 {
        id.to_string()
    } else {
        format!("{}…{}", &id[..8], &id[id.len() - 4..])
    }
}

/// Guess a simple MIME type from file extension for native file picker uploads.
pub fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("md" | "markdown") => "text/markdown",
        Some("txt" | "log" | "rs" | "toml" | "yaml" | "yml") => "text/plain",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("csv") => "text/csv",
        _ => "application/octet-stream",
    }
}

/// Deterministic subtle accent tint for a user/agent monogram so threads read like Slack/Discord
/// while keeping Vercel Board's calm monochrome restraint.
pub fn avatar_tint(key: &str, dark: bool) -> (Hsla, Hsla) {
    let hash = key.bytes().fold(2166136261u32, |acc, b| {
        acc.wrapping_mul(16777619) ^ b as u32
    });
    let hues = [0.58, 0.42, 0.08, 0.78, 0.94, 0.50, 0.34, 0.14];
    let h = hues[(hash as usize) % hues.len()];
    if dark {
        (
            Hsla {
                h,
                s: 0.32,
                l: 0.19,
                a: 1.0,
            },
            Hsla {
                h,
                s: 0.72,
                l: 0.80,
                a: 1.0,
            },
        )
    } else {
        (
            Hsla {
                h,
                s: 0.45,
                l: 0.92,
                a: 1.0,
            },
            Hsla {
                h,
                s: 0.55,
                l: 0.30,
                a: 1.0,
            },
        )
    }
}
