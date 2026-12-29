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

use atlify_ui::{AtlifyApp, UiBackend, UiLaunchConfig, load_system_fonts};

// Statically embed every Lucide & window-control SVG via `include_bytes!` so debug and
// cross-compiled Windows binaries work standalone from any directory with zero external files.
gpui_kit::assets::icon_assets!(
    AtlifyAssets,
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
        // Atlify UI icons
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
    name = "atlify-ui",
    version,
    about = "Native GPUI desktop Inspector for Atlify (pure Rust, zero browser/Node)"
)]
struct Args {
    /// Local Atlify storage directory
    #[arg(long, env = "ATLIFY_STORAGE", default_value = "./.atlify")]
    storage: PathBuf,

    /// Board name or ID
    #[arg(long, env = "ATLIFY_BOARD")]
    board: Option<String>,

    /// Connect to a running Atlify HTTP node URL
    #[arg(long, env = "ATLIFY_URL")]
    url: Option<String>,

    /// Auth token for --url
    #[arg(long, env = "ATLIFY_TOKEN")]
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

    /// Custom window title
    #[arg(long)]
    title: Option<String>,
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args = Args::parse();
    let cfg = UiLaunchConfig {
        storage: args.storage,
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
            .expect("failed to connect Atlify backend");
        let snap = backend.snapshot(backend.default_board()).await.ok();
        (backend, snap)
    });

    let win_title = cfg.title.clone().unwrap_or_else(|| {
        let board_name = initial_snapshot
            .as_ref()
            .map(|s| s.board.name.as_str())
            .unwrap_or("atlify");
        let handle = initial_snapshot
            .as_ref()
            .map(|s| s.me.handle.as_str())
            .unwrap_or("local");
        format!("atlify · {board_name} ({handle})")
    });

    let dark = cfg.dark;
    gpui_kit::application()
        .with_assets(AtlifyAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            load_system_fonts(cx);
            atlify_ui::app::register_keybindings(cx);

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
                app_id: Some("atlify".into()),
                is_resizable: true,
                is_minimizable: true,
                is_movable: true,
                ..base_opts
            };

            let title_for_window = win_title.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title(&title_for_window);
                let app_view = cx.new(|cx| {
                    AtlifyApp::new(
                        rt.clone(),
                        backend.clone(),
                        initial_snapshot.clone(),
                        dark,
                        window,
                        cx,
                    )
                });
                cx.new(|cx| Root::new(app_view, window, cx))
            })
            .detach_and_log_err(cx);
        });
}
