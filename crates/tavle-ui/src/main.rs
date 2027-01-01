#![cfg_attr(
    all(not(test), not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

extern crate gpui_kit as gpui;

use std::path::PathBuf;
use std::sync::Arc;
use tavle_storage::storage_path;

use clap::Parser;
use gpui_kit::component::{Root, TitleBar};
use gpui_kit::*;

use tavle_ui::{TavleApp, UiBackend, UiLaunchConfig, load_system_fonts};

// Statically embed every Lucide & window-control SVG via `include_bytes!` so debug and
// cross-compiled Windows binaries work standalone from any directory with zero external files.
gpui_kit::assets::icon_assets!(
    TavleAssets,
    [
        // Window & component controls
        WindowClose,
        WindowMaximize,
        WindowMinimize,
        WindowRestore,
        Close,
        Check,
        ChevronDown,
        ChevronLeft,
        ChevronRight,
        ChevronUp,
        ChevronsUpDown,
        CircleAlert,
        CircleCheck,
        CircleX,
        Eye,
        EyeOff,
        Info,
        Loader,
        LoaderCircle,
        TriangleAlert,
        // Tavle UI icons
        ArrowDown,
        ArrowUp,
        Bell,
        BellOff,
        Clock,
        Command,
        Copy,
        CornerUpLeft,
        Download,
        FileText,
        Hash,
        Inbox,
        KeyRound,
        Link,
        ListTodo,
        Lock,
        MessageSquare,
        Moon,
        PanelLeftClose,
        PanelLeftOpen,
        Paperclip,
        Pencil,
        Plus,
        RefreshCw,
        Search,
        Settings,
        Square,
        Sun,
        Tag,
        Trash,
        Users,
        Wifi,
        X,
        Zap,
    ]
);

#[derive(Parser)]
#[command(
    name = "tavle-ui",
    version,
    about = "Native GPUI desktop Inspector for Tavle (pure Rust, zero browser/Node)"
)]
struct Args {
    /// Local Tavle storage directory. Existing installations retain their storage path.
    #[arg(long, env = tavle_core::env_key("TAVLE_STORAGE", "ATLIFY_BOARD_STORAGE"), hide_env_values = true)]
    storage: Option<PathBuf>,

    /// Board name or ID
    #[arg(long, env = tavle_core::env_key("TAVLE_ID", "ATLIFY_BOARD_ID"), hide_env_values = true)]
    board: Option<String>,

    /// Connect to a running Tavle HTTP node URL
    #[arg(long, env = tavle_core::env_key("TAVLE_URL", "ATLIFY_BOARD_URL"), hide_env_values = true)]
    url: Option<String>,

    /// Auth token for --url
    #[arg(long, env = tavle_core::env_key("TAVLE_TOKEN", "ATLIFY_BOARD_TOKEN"), hide_env_values = true)]
    token: Option<String>,

    /// Human handle (used when initializing new storage)
    #[arg(long)]
    handle: Option<String>,

    /// Disable P2P networking when opening storage directly
    #[arg(long)]
    no_network: bool,

    /// Start in dark mode
    #[arg(long)]
    dark: bool,

    /// Start in light mode (overrides macOS/OS dark appearance auto-detection)
    #[arg(long, conflicts_with = "dark")]
    light: bool,

    /// Custom window title
    #[arg(long)]
    title: Option<String>,
}

/// Resolve the default storage directory safely across macOS `.app` bundle launches
/// (where Finder sets cwd to read-only `/`), Windows Explorer launches, and terminal runs.
fn resolve_storage_dir(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }

    let launched_from_macos_bundle = cfg!(target_os = "macos")
        && std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().contains(".app/Contents/MacOS"))
            .unwrap_or(false);

    let cwd_is_root = std::env::current_dir()
        .ok()
        .map(|d| d.parent().is_none())
        .unwrap_or(true);

    if (launched_from_macos_bundle || cwd_is_root)
        && let Some(app_dir) = platform_app_data_dir()
    {
        return app_dir;
    }

    tavle_storage::default_storage_dir()
}

fn platform_app_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| {
            storage_path(
                &PathBuf::from(h).join("Library/Application Support"),
                "Tavle",
                "atlify-board",
            )
        })
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(|d| storage_path(&PathBuf::from(d), "Tavle", "atlify-board"))
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|h| storage_path(&PathBuf::from(h), ".tavle", ".atlify-board"))
            })
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            return Some(storage_path(&PathBuf::from(xdg), "tavle", "atlify-board"));
        }
        std::env::var_os("HOME").map(|h| {
            storage_path(
                &PathBuf::from(h).join(".local/share"),
                "tavle",
                "atlify-board",
            )
        })
    }
}

fn open_tavle_window(
    rt: Arc<tokio::runtime::Runtime>,
    backend: UiBackend,
    initial_snapshot: Option<tavle_core::BoardSnapshot>,
    win_title: String,
    dark_flag: bool,
    light_flag: bool,
    cx: &mut App,
) {
    let bounds = Bounds::centered(None, size(px(1280.), px(840.)), cx);
    let base_opts = TitleBar::window_options();
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(780.), px(520.))),
        window_background: if cfg!(target_os = "linux") {
            WindowBackgroundAppearance::Transparent
        } else {
            WindowBackgroundAppearance::Opaque
        },
        window_decorations: if cfg!(target_os = "linux") {
            Some(WindowDecorations::Client)
        } else {
            None
        },
        titlebar: Some(TitlebarOptions {
            // Vertically center macOS traffic lights inside our 46px TitleBar.
            traffic_light_position: Some(point(px(12.0), px(16.0))),
            ..TitleBar::title_bar_options()
        }),
        app_id: Some("tavle".into()),
        is_resizable: true,
        is_minimizable: true,
        is_movable: true,
        ..base_opts
    };

    gpui_kit::open_window(options, cx, move |window, cx| {
        window.set_window_title(&win_title);
        let resolved_dark = if dark_flag {
            true
        } else if light_flag {
            false
        } else {
            matches!(
                window.appearance(),
                WindowAppearance::Dark | WindowAppearance::VibrantDark
            )
        };
        let app_view = cx.new(|cx| {
            TavleApp::new(
                rt.clone(),
                backend.clone(),
                initial_snapshot.clone(),
                resolved_dark,
                window,
                cx,
            )
        });
        cx.new(|cx| Root::new(app_view, window, cx))
    })
    .detach_and_log_err(cx);
}

#[cfg(target_os = "linux")]
fn ensure_linux_desktop_entry() {
    const TAVLE_ICON_PNG: &[u8] = include_bytes!("../../../assets/tavle-icon.png");

    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    let Some(data_home) = data_home else {
        return;
    };

    let icon_dir = data_home.join("icons/hicolor/1024x1024/apps");
    let icon_path = icon_dir.join("tavle.png");
    if std::fs::create_dir_all(&icon_dir).is_ok()
        && std::fs::read(&icon_path).as_deref().ok() != Some(TAVLE_ICON_PNG)
    {
        let _ = std::fs::write(&icon_path, TAVLE_ICON_PNG);
    }

    let apps_dir = data_home.join("applications");
    let desktop_path = apps_dir.join("tavle.desktop");
    let exe_str = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "tavle-ui".to_string());
    let icon_str = icon_path
        .to_str()
        .map(str::to_string)
        .unwrap_or_else(|| "tavle".to_string());
    let desktop_body = format!(
        "[Desktop Entry]\nType=Application\nName=Tavle\nComment=Decentralized peer-to-peer collaborative workspace\nExec=\"{exe_str}\"\nIcon={icon_str}\nTerminal=false\nCategories=Development;Network;\nStartupWMClass=tavle\n"
    );
    if std::fs::create_dir_all(&apps_dir).is_ok() {
        let existing = std::fs::read_to_string(&desktop_path).unwrap_or_default();
        if existing != desktop_body && std::fs::write(&desktop_path, &desktop_body).is_err() {
            return;
        }
        // Retire only a launcher generated by this executable. Keep user shortcuts intact.
        let legacy = apps_dir.join("atlify-board.desktop");
        if let Ok(body) = std::fs::read_to_string(&legacy)
            && body.lines().any(|line| line == "Name=atlify-board")
            && body
                .lines()
                .any(|line| line == format!("Exec=\"{exe_str}\""))
            && body
                .lines()
                .any(|line| line == "StartupWMClass=atlify-board")
        {
            let _ = std::fs::remove_file(legacy);
        }
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    #[cfg(target_os = "linux")]
    ensure_linux_desktop_entry();

    // Filter out macOS LaunchServices `-psn_*` process serial number arguments when launched from Finder.
    let filtered_args =
        std::env::args_os().filter(|a| a.to_str().map(|s| !s.starts_with("-psn_")).unwrap_or(true));
    let args = Args::parse_from(filtered_args);
    let storage = resolve_storage_dir(args.storage);
    if let Ok(exe) = std::env::current_exe() {
        let u_cfg = tavle_updater::UpdateConfig::from_env(&storage, "ui");
        tavle_updater::mark_boot_healthy(&u_cfg, &exe);
    }
    let cfg = UiLaunchConfig {
        storage,
        board: args.board,
        url: args.url,
        token: args.token,
        handle: args.handle,
        network: !args.no_network,
        dark: args.dark,
        title: args.title,
    };

    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_stack_size(8 * 1024 * 1024)
            .build()
            .expect("tokio runtime"),
    );

    let (backend, initial_snapshot) = rt.block_on(async {
        let backend = UiBackend::connect(&cfg)
            .await
            .expect("failed to connect Tavle backend");
        let snap = backend.snapshot(backend.default_board()).await.ok();
        (backend, snap)
    });

    let win_title = cfg.title.clone().unwrap_or_else(|| {
        let board_name = initial_snapshot
            .as_ref()
            .map(|s| s.board.name.as_str())
            .unwrap_or("Local board");
        let handle = initial_snapshot
            .as_ref()
            .map(|s| s.me.handle.as_str())
            .unwrap_or("local");
        format!("Tavle · {board_name} ({handle})")
    });

    let dark_flag = cfg.dark;
    let light_flag = args.light;
    let app = gpui_kit::application().with_assets(TavleAssets);

    // On macOS, clicking the Dock icon after closing the window reopens it cleanly.
    let reopen_rt = rt.clone();
    let reopen_backend = backend.clone();
    let reopen_title = win_title.clone();
    app.on_reopen(move |cx| {
        if cx.windows().is_empty() {
            let snap = reopen_rt
                .block_on(reopen_backend.snapshot(reopen_backend.default_board()))
                .ok();
            open_tavle_window(
                reopen_rt.clone(),
                reopen_backend.clone(),
                snap,
                reopen_title.clone(),
                dark_flag,
                light_flag,
                cx,
            );
        }
        cx.activate(true);
    });

    app.run(move |cx| {
        gpui_kit::init(cx);
        load_system_fonts(cx);
        atlify_gpui::install_theme(dark_flag, cx);
        tavle_ui::app::register_keybindings(cx);
        tavle_ui::app::install_app_menus(cx);

        open_tavle_window(
            rt.clone(),
            backend.clone(),
            initial_snapshot.clone(),
            win_title.clone(),
            dark_flag,
            light_flag,
            cx,
        );
        cx.activate(true);
    });
}
