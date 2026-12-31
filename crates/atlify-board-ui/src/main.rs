#![cfg_attr(
    all(not(test), not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

extern crate gpui_kit as gpui;

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use gpui_kit::component::{Root, TitleBar};
use gpui_kit::*;

use atlify_board_ui::{AtlifyBoardApp, UiBackend, UiLaunchConfig, load_system_fonts};

// Statically embed every Lucide & window-control SVG via `include_bytes!` so debug and
// cross-compiled Windows binaries work standalone from any directory with zero external files.
gpui_kit::assets::icon_assets!(
    AtlifyBoardAssets,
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
        // atlify-board UI icons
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
    name = "atlify-board-ui",
    version,
    about = "Native GPUI desktop Inspector for atlify-board (pure Rust, zero browser/Node)"
)]
struct Args {
    /// Local atlify-board storage directory (defaults to `~/Library/Application Support/atlify-board` when
    /// launched from macOS `atlify-board.app`, or `./.atlify-board` when run from a writable terminal directory)
    #[arg(long, env = "ATLIFY_BOARD_STORAGE")]
    storage: Option<PathBuf>,

    /// Board name or ID
    #[arg(long, env = "ATLIFY_BOARD_ID")]
    board: Option<String>,

    /// Connect to a running atlify-board HTTP node URL
    #[arg(long, env = "ATLIFY_BOARD_URL")]
    url: Option<String>,

    /// Auth token for --url
    #[arg(long, env = "ATLIFY_BOARD_TOKEN")]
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

    PathBuf::from("./.atlify-board")
}

fn platform_app_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| {
            PathBuf::from(h)
                .join("Library")
                .join("Application Support")
                .join("atlify-board")
        })
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(|d| PathBuf::from(d).join("atlify-board"))
            .or_else(|| {
                std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(".atlify-board"))
            })
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            return Some(PathBuf::from(xdg).join("atlify-board"));
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/atlify-board"))
    }
}

fn open_atlify_board_window(
    rt: Arc<tokio::runtime::Runtime>,
    backend: UiBackend,
    initial_snapshot: Option<atlify_board_core::BoardSnapshot>,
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
        app_id: Some("atlify-board".into()),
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
            AtlifyBoardApp::new(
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
    const ATLIFY_BOARD_ICON_PNG: &[u8] = include_bytes!("../../../assets/atlify-board-icon.png");

    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    let Some(data_home) = data_home else {
        return;
    };

    let icon_dir = data_home.join("icons/hicolor/1024x1024/apps");
    let icon_path = icon_dir.join("atlify-board.png");
    if std::fs::create_dir_all(&icon_dir).is_ok()
        && (!icon_path.exists()
            || std::fs::metadata(&icon_path).map(|m| m.len()).unwrap_or(0)
                != ATLIFY_BOARD_ICON_PNG.len() as u64)
    {
        let _ = std::fs::write(&icon_path, ATLIFY_BOARD_ICON_PNG);
    }

    let apps_dir = data_home.join("applications");
    let desktop_path = apps_dir.join("atlify-board.desktop");
    let exe_str = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "atlify-board-ui".to_string());
    let icon_str = icon_path
        .to_str()
        .map(str::to_string)
        .unwrap_or_else(|| "atlify-board".to_string());
    let desktop_body = format!(
        "[Desktop Entry]\nType=Application\nName=atlify-board\nComment=Decentralized peer-to-peer collaborative workspace\nExec=\"{exe_str}\"\nIcon={icon_str}\nTerminal=false\nCategories=Development;Network;\nStartupWMClass=atlify-board\n"
    );
    if std::fs::create_dir_all(&apps_dir).is_ok() {
        let existing = std::fs::read_to_string(&desktop_path).unwrap_or_default();
        if existing != desktop_body {
            let _ = std::fs::write(&desktop_path, desktop_body);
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
        let u_cfg = atlify_board_updater::UpdateConfig::from_env(&storage, "ui");
        atlify_board_updater::mark_boot_healthy(&u_cfg, &exe);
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
            .expect("failed to connect atlify-board backend");
        let snap = backend.snapshot(backend.default_board()).await.ok();
        (backend, snap)
    });

    let win_title = cfg.title.clone().unwrap_or_else(|| {
        let board_name = initial_snapshot
            .as_ref()
            .map(|s| s.board.name.as_str())
            .unwrap_or("atlify-board");
        let handle = initial_snapshot
            .as_ref()
            .map(|s| s.me.handle.as_str())
            .unwrap_or("local");
        format!("atlify-board · {board_name} ({handle})")
    });

    let dark_flag = cfg.dark;
    let light_flag = args.light;
    let app = gpui_kit::application().with_assets(AtlifyBoardAssets);

    // On macOS, clicking the Dock icon after closing the window reopens it cleanly.
    let reopen_rt = rt.clone();
    let reopen_backend = backend.clone();
    let reopen_title = win_title.clone();
    app.on_reopen(move |cx| {
        if cx.windows().is_empty() {
            let snap = reopen_rt
                .block_on(reopen_backend.snapshot(reopen_backend.default_board()))
                .ok();
            open_atlify_board_window(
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
        atlify_board_ui::app::register_keybindings(cx);
        atlify_board_ui::app::install_app_menus(cx);

        open_atlify_board_window(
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
