use crate::setup::{self, SettingsTab};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{
    Icon, TitleBar,
    button::{Button, ButtonVariants as _},
    h_resizable,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    resizable_panel,
    scroll::ScrollableElement as _,
    window_corner_radii,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use tavle_core::{
    BoardSnapshot, PostInput, ReplyInput, TaskCreateInput, actor_monogram, display_actor,
    effective_task_state,
};
use tavle_storage::fold::{FoldedAttachment, FoldedMessage};

use crate::backend::UiBackend;
use crate::rich_text::{link_target, render_rich_text};
use crate::theme::{
    BoardPalette, QUICK_HOVER_EMOJIS, REACTION_PALETTE, TAVLE_LOGO_SVG, apply_board_theme,
    avatar_tint, day_divider_label, display_emoji, emoji_font_fallbacks, format_bytes, guess_mime,
    make_font, relative_time, resolve_mono_font, short_clock_time, short_id, within_seconds,
};

fn lucide(name: Lucide) -> Icon {
    Icon::empty().path(name.path())
}

fn tavle_logo() -> Icon {
    Icon::empty().data(TAVLE_LOGO_SVG)
}

fn format_acting_as(profile: Option<&str>, handle: &str) -> String {
    match profile {
        Some(p) if !p.is_empty() => format!("{p} via {handle}"),
        _ => handle.to_string(),
    }
}

fn extract_attachments(
    msg: &FoldedMessage,
    all_attachments: &[FoldedAttachment],
) -> Vec<(String, String, i64)> {
    msg.attachments
        .iter()
        .filter_map(|v| {
            let id = v
                .get("id")
                .and_then(|x| x.as_str())
                .or_else(|| v.as_str())?
                .to_string();
            let catalog = all_attachments.iter().find(|a| a.id == id);
            let name = v
                .get("name")
                .and_then(|x| x.as_str())
                .map(str::to_string)
                .or_else(|| catalog.map(|a| a.name.clone()))
                .unwrap_or_else(|| id.clone());
            let size = v
                .get("size")
                .and_then(|x| x.as_i64())
                .or_else(|| catalog.map(|a| a.size))
                .unwrap_or(0);
            Some((id, name, size))
        })
        .collect()
}

gpui_kit::actions!(
    tavle,
    [
        QuickJump,
        ToggleSidebar,
        ToggleTheme,
        SyncNow,
        EscapeAction,
        QuitApp,
    ]
);

/// Register global desktop keyboard shortcuts (Slack / Discord / Zed ergonomic defaults).
pub fn register_keybindings(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-k", QuickJump, None),
        KeyBinding::new("cmd-k", QuickJump, None),
        KeyBinding::new("ctrl-b", ToggleSidebar, None),
        KeyBinding::new("cmd-b", ToggleSidebar, None),
        KeyBinding::new("ctrl-shift-l", ToggleTheme, None),
        KeyBinding::new("cmd-shift-l", ToggleTheme, None),
        KeyBinding::new("ctrl-r", SyncNow, None),
        KeyBinding::new("cmd-r", SyncNow, None),
        KeyBinding::new("escape", EscapeAction, None),
        KeyBinding::new("ctrl-q", QuitApp, None),
        KeyBinding::new("cmd-q", QuitApp, None),
    ]);
}

/// Install the native application menu bar (especially macOS App / Edit / View menus)
/// and global quit action so `⌘Q` works even when no window is open.
pub fn install_app_menus(cx: &mut App) {
    use gpui_kit::component::input as kit_input;

    cx.on_action(|_: &QuitApp, cx| {
        cx.quit();
    });

    cx.set_menus([
        Menu::new("Tavle").items([
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Quit Tavle", QuitApp),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", kit_input::Undo, OsAction::Undo),
            MenuItem::os_action("Redo", kit_input::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", kit_input::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", kit_input::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", kit_input::Paste, OsAction::Paste),
            MenuItem::os_action("Select All", kit_input::SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Quick Switcher", QuickJump),
            MenuItem::action("Toggle Sidebar", ToggleSidebar),
            MenuItem::action("Toggle Light / Dark Theme", ToggleTheme),
            MenuItem::separator(),
            MenuItem::action("Sync Peers Now", SyncNow),
        ]),
    ]);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveView {
    Activity,
    Channel(String),
    DirectMessage(String),
    Tasks,
    Inbox,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxTab {
    Unread,
    All,
}

impl InboxTab {
    fn label(self) -> &'static str {
        match self {
            Self::Unread => "unread",
            Self::All => "all",
        }
    }

    const ALL: [InboxTab; 2] = [Self::Unread, Self::All];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskTab {
    Open,
    Ready,
    Claimed,
    Completed,
    Closed,
    All,
}

impl TaskTab {
    fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Ready => "ready",
            Self::Claimed => "claimed",
            Self::Completed => "completed",
            Self::Closed => "canceled / failed",
            Self::All => "all",
        }
    }

    fn matches(self, state: &str) -> bool {
        match self {
            Self::All => true,
            Self::Open => matches!(state, "waiting" | "ready" | "claimed" | "blocked"),
            Self::Ready => state == "ready",
            Self::Claimed => state == "claimed",
            Self::Completed => state == "completed",
            Self::Closed => matches!(state, "canceled" | "failed"),
        }
    }

    const ALL: [TaskTab; 6] = [
        Self::Open,
        Self::Ready,
        Self::Claimed,
        Self::Completed,
        Self::Closed,
        Self::All,
    ];
}

#[derive(Debug, Clone)]
enum QuickJumpAction {
    View(ActiveView),
    Thread(String),
    SwitchBoard(String),
    ToggleTheme,
    ToggleSidebar,
    SyncNow,
    CreateInvite,
    ManageAgents,
}

#[derive(Debug, Clone)]
struct QuickJumpItem {
    id: String,
    icon: Lucide,
    title: String,
    subtitle: String,
    action: QuickJumpAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MentionTarget {
    Composer,
    Reply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MentionTrigger {
    Actor,
    Channel,
}

#[derive(Debug, Clone)]
struct MentionPopup {
    target: MentionTarget,
    trigger: MentionTrigger,
    start_byte: usize,
    query: String,
    selected: usize,
}

#[derive(Debug, Clone)]
struct MentionCandidate {
    insert_text: String,
    display: String,
    subtitle: String,
    is_agent: bool,
    is_channel: bool,
}

/// Detect an active trailing `@query` or `#query` token at the end of a composer string.
fn detect_mention_token(text: &str) -> Option<(MentionTrigger, usize, String)> {
    // Only consider the trailing word (since whitespace ends a mention token).
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        if ch.is_whitespace() {
            break;
        }
        start = idx;
    }
    let token = &text[start..];
    let mut chars = token.chars();
    let first = chars.next()?;
    let trigger = match first {
        '@' => MentionTrigger::Actor,
        '#' => MentionTrigger::Channel,
        _ => return None,
    };
    let query = chars.as_str();
    if query
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/' | '.'))
    {
        Some((trigger, start, query.to_string()))
    } else {
        None
    }
}

pub struct TavleApp {
    rt: Arc<tokio::runtime::Runtime>,
    backend: UiBackend,
    active_board: String,
    snapshot: Option<BoardSnapshot>,
    dm_snapshot: Option<BoardSnapshot>,
    view: ActiveView,
    previous_view: ActiveView,
    task_tab: TaskTab,
    task_channel_filter: Option<String>,
    inbox_tab: InboxTab,
    open_thread: Option<String>,
    feed_scroll: ScrollHandle,
    thread_scroll: ScrollHandle,
    pending_feed_scroll_bottom: bool,
    pending_thread_scroll_bottom: bool,
    feed_scroll_passes: u8,
    thread_scroll_passes: u8,
    tasks_scroll: ScrollHandle,
    inbox_scroll: ScrollHandle,
    sidebar_collapsed: bool,
    dark_mode: bool,
    mono_font: SharedString,
    font_fallbacks: FontFallbacks,
    focus_handle: FocusHandle,

    // Active agent/profile switcher (`None` = human, `Some("agy/architect")` = "agy/architect via alice")
    active_profile: Option<String>,
    profile_picker_open: bool,

    // Inline UI states
    search_open: bool,
    board_switcher_open: bool,
    quick_jump_open: bool,
    quick_jump_idx: usize,
    shortcuts_open: bool,
    mention_popup: Option<MentionPopup>,
    last_completed_mention_text: Option<String>,
    last_link_click_at: Option<Instant>,
    new_channel_open: bool,
    react_picker_msg: Option<String>,
    hovered_msg_row: Option<String>,
    hovered_msg_toolbar: Option<String>,
    hovered_reaction: Option<String>,
    editing_msg: Option<String>,
    staged_composer_files: Vec<PathBuf>,
    staged_reply_files: Vec<PathBuf>,
    toast: Option<(String, bool)>,
    generated_invite: Option<String>,
    settings_tab: SettingsTab,
    agent_created: Option<String>,
    agent_checkins: HashMap<String, std::time::SystemTime>,
    grant_target_pubkey: Option<String>,
    grant_role: &'static str,
    delegate_role: &'static str,
    join_blind: bool,
    live_connected: bool,
    staged_update: Option<tavle_updater::StagedUpdate>,
    update_applying: bool,

    // Per-channel & per-DM unread tracking (path/dm_id -> seen message count)
    seen_channel_counts: HashMap<String, i64>,
    seen_dm_counts: HashMap<String, i64>,
    last_typing_ping: Option<Instant>,

    // GPUI Kit input states
    composer_input: Entity<TextareaState>,
    reply_input: Entity<TextareaState>,
    search_input: Entity<InputState>,
    quick_jump_input: Entity<InputState>,
    edit_msg_input: Entity<InputState>,
    new_channel_input: Entity<InputState>,
    join_ticket_input: Entity<InputState>,
    new_board_input: Entity<InputState>,
    task_text_input: Entity<InputState>,
    grant_channel_input: Entity<InputState>,
    delegate_profile_input: Entity<InputState>,
    delegate_channel_input: Entity<InputState>,

    _subscriptions: Vec<Subscription>,
}

impl TavleApp {
    pub fn new(
        rt: Arc<tokio::runtime::Runtime>,
        backend: UiBackend,
        initial_snapshot: Option<BoardSnapshot>,
        dark_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(rt, backend, initial_snapshot, dark_mode, true, window, cx)
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        rt: Arc<tokio::runtime::Runtime>,
        backend: UiBackend,
        initial_snapshot: Option<BoardSnapshot>,
        dark_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(rt, backend, initial_snapshot, dark_mode, false, window, cx)
    }

    fn new_inner(
        rt: Arc<tokio::runtime::Runtime>,
        backend: UiBackend,
        initial_snapshot: Option<BoardSnapshot>,
        dark_mode: bool,
        start_live_loop: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mono_font = resolve_mono_font(cx);
        let font_fallbacks = emoji_font_fallbacks(cx);
        apply_board_theme(dark_mode, mono_font.clone(), Some(window), cx);

        let active_board = initial_snapshot
            .as_ref()
            .map(|s| s.board.board_id.clone())
            .unwrap_or_else(|| backend.default_board().to_string());

        let mut seen_channel_counts = HashMap::new();
        let mut seen_dm_counts = HashMap::new();
        if let Some(snap) = &initial_snapshot {
            for ch in &snap.channels {
                seen_channel_counts
                    .insert(ch.path.clone(), channel_chat_message_count(snap, &ch.path));
            }
            for dm in &snap.direct_messages {
                seen_dm_counts.insert(dm.board_id.clone(), dm.message_count);
            }
        }

        let focus_handle = cx.focus_handle();

        let composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Write a message... (Enter to send, Shift+Enter for newline)")
                .auto_grow(2, 6)
        });
        let reply_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Reply to thread... (Enter to send)")
                .auto_grow(2, 6)
        });
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter messages, authors, #channels...")
        });
        let quick_jump_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Jump to #channel, view, message, or action...")
        });
        let edit_msg_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Edit message..."));
        let new_channel_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("channel-name"));
        let join_ticket_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Paste the invitation or ticket"));
        let new_board_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("new-board-name"));
        let task_text_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Add a new task... (Enter to create in #work)")
        });
        let grant_channel_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("* or engineering or work/")
                .default_value("*")
        });
        let delegate_profile_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Name, e.g. reviewer"));
        let delegate_channel_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("All channels or #name"));

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(
            &composer_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { shift: false, .. } => {
                    if this
                        .mention_popup
                        .as_ref()
                        .is_some_and(|p| p.target == MentionTarget::Composer)
                        && this.accept_mention(window, cx)
                    {
                        return;
                    }
                    this.submit_composer(window, cx);
                }
                InputEvent::Change => {
                    this.update_mention_popup(MentionTarget::Composer, cx);
                }
                _ => {}
            },
        ));
        subs.push(cx.subscribe_in(
            &reply_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { shift: false, .. } => {
                    if this
                        .mention_popup
                        .as_ref()
                        .is_some_and(|p| p.target == MentionTarget::Reply)
                        && this.accept_mention(window, cx)
                    {
                        return;
                    }
                    this.submit_reply(window, cx);
                }
                InputEvent::Change => {
                    this.maybe_broadcast_typing(cx);
                    this.update_mention_popup(MentionTarget::Reply, cx);
                }
                _ => {}
            },
        ));
        subs.push(cx.subscribe_in(
            &edit_msg_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_edit_message(window, cx);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &new_channel_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_new_channel(window, cx);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &search_input,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        ));
        // Quick jump live filter + Enter executes highlighted match
        subs.push(cx.subscribe_in(
            &quick_jump_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.quick_jump_idx = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let items = this.quick_jump_items(cx);
                    let idx = this.quick_jump_idx.min(items.len().saturating_sub(1));
                    if let Some(item) = items.into_iter().nth(idx) {
                        this.execute_quick_jump(item.action, window, cx);
                    }
                }
                _ => {}
            },
        ));
        // App-wide capture-level hotkeys (Ctrl+K, Ctrl+P, Ctrl+F, Ctrl+B, Ctrl+1..4, Ctrl+,, Alt+Up/Down, Ctrl+/, Escape, etc.)
        // Using `intercept_keystrokes` guarantees hotkeys work seamlessly even when an Input/Textarea has focus
        // (preventing GPUI Input's built-in Emacs Ctrl+F/Ctrl+B/Ctrl+K bindings from hijacking them).
        let weak_self = cx.weak_entity();
        let target_window = window.window_handle();
        subs.push(cx.intercept_keystrokes(move |ev, win, app| {
            if win.window_handle() != target_window {
                return;
            }
            let handled = weak_self
                .update(app, |this, cx| {
                    this.handle_global_keystroke(&ev.keystroke, win, cx)
                })
                .unwrap_or(false);
            if handled {
                app.stop_propagation();
            }
        }));
        subs.push(cx.subscribe_in(
            &task_text_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_quick_task(window, cx);
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &join_ticket_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_join_ticket(window, cx);
                }
            },
        ));
        let mut app = Self {
            rt,
            backend,
            active_board,
            snapshot: initial_snapshot,
            dm_snapshot: None,
            view: ActiveView::Activity,
            previous_view: ActiveView::Activity,
            task_tab: TaskTab::Open,
            task_channel_filter: None,
            inbox_tab: InboxTab::Unread,
            open_thread: None,
            feed_scroll: ScrollHandle::new(),
            thread_scroll: ScrollHandle::new(),
            pending_feed_scroll_bottom: false,
            pending_thread_scroll_bottom: false,
            feed_scroll_passes: 2,
            thread_scroll_passes: 0,
            tasks_scroll: ScrollHandle::new(),
            inbox_scroll: ScrollHandle::new(),
            sidebar_collapsed: false,
            dark_mode,
            mono_font,
            font_fallbacks,
            focus_handle,
            active_profile: None,
            profile_picker_open: false,
            search_open: false,
            board_switcher_open: false,
            quick_jump_open: false,
            quick_jump_idx: 0,
            shortcuts_open: false,
            mention_popup: None,
            last_completed_mention_text: None,
            last_link_click_at: None,
            new_channel_open: false,
            react_picker_msg: None,
            hovered_msg_row: None,
            hovered_msg_toolbar: None,
            hovered_reaction: None,
            editing_msg: None,
            staged_composer_files: Vec::new(),
            staged_reply_files: Vec::new(),
            toast: None,
            generated_invite: None,
            settings_tab: SettingsTab::Boards,
            agent_created: None,
            agent_checkins: HashMap::new(),
            grant_target_pubkey: None,
            grant_role: "contributor",
            delegate_role: "contributor",
            join_blind: false,
            live_connected: true,
            staged_update: None,
            update_applying: false,
            seen_channel_counts,
            seen_dm_counts,
            last_typing_ping: None,
            composer_input,
            reply_input,
            search_input,
            quick_jump_input,
            edit_msg_input,
            new_channel_input,
            join_ticket_input,
            new_board_input,
            task_text_input,
            grant_channel_input,
            delegate_profile_input,
            delegate_channel_input,
            _subscriptions: subs,
        };

        // Start chronological chat feed at the latest messages
        app.feed_scroll.scroll_to_bottom();

        if start_live_loop {
            app.start_live_refresh_loop(cx);
            app.start_background_updater(cx);
        }
        app
    }

    fn update_config(&self) -> tavle_updater::UpdateConfig {
        let seed = self
            .snapshot
            .as_ref()
            .map(|s| s.me.pubkey.clone())
            .unwrap_or_else(|| "ui".into());
        tavle_updater::UpdateConfig::from_env(self.backend.storage_dir(), seed)
    }

    fn start_background_updater(&mut self, cx: &mut Context<Self>) {
        let u_cfg = self.update_config();
        if let Some(staged) = tavle_updater::load_ready_staged_update(&u_cfg) {
            self.staged_update = Some(staged);
        }
        if tavle_updater::auto_update_disabled() {
            return;
        }
        let rt = self.rt.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<tavle_updater::StagedUpdate>();
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(15)).await;
            let mut interval = tokio::time::interval(Duration::from_secs(4 * 3600));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let Ok(exe) = std::env::current_exe() else {
                    break;
                };
                match tavle_updater::check_and_stage_background(&u_cfg, &exe).await {
                    Ok(Some(staged)) => {
                        let _ = tx.send(staged);
                        break;
                    }
                    Ok(None) => {}
                    Err(_err) => {}
                }
            }
        });
        cx.spawn(async move |this, cx| {
            while let Some(staged) = rx.recv().await {
                if this
                    .update(cx, |app, cx| {
                        app.staged_update = Some(staged);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply_update_and_relaunch(&mut self, cx: &mut Context<Self>) {
        let Some(staged) = self.staged_update.clone() else {
            return;
        };
        if self.update_applying {
            return;
        }
        self.update_applying = true;
        cx.notify();

        let u_cfg = self.update_config();
        match tavle_updater::apply_ready_staged_update(&u_cfg, &staged) {
            Ok(outcome) => {
                // Relaunch the updated desktop app (passing original CLI args) then exit cleanly.
                let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
                match outcome.layout {
                    tavle_updater::InstallLayout::MacOsAppBundle { ref app_dir } => {
                        let _ = std::process::Command::new("open")
                            .arg("-n")
                            .arg(app_dir)
                            .arg("--args")
                            .args(&args)
                            .spawn();
                    }
                    tavle_updater::InstallLayout::BinDir { .. } => {
                        let relaunch_exe = outcome.layout.binary_path("tavle-ui");
                        let _ = std::process::Command::new(relaunch_exe).args(&args).spawn();
                    }
                }
                self.staged_update = None;
                cx.quit();
            }
            Err(err) => {
                self.update_applying = false;
                self.set_toast(format!("Update failed: {err}"), true, cx);
            }
        }
    }

    fn apply_staged_update_silently(&mut self) {
        if let Some(staged) = self.staged_update.take() {
            let u_cfg = self.update_config();
            let _ = tavle_updater::apply_ready_staged_update(&u_cfg, &staged);
        }
    }

    fn start_live_refresh_loop(&mut self, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        if let UiBackend::Embedded { engine, .. } = &backend {
            let mut sub = engine.subscribe();
            let tx_push = tx.clone();
            rt.spawn(async move {
                while sub.recv().await.is_ok() {
                    if tx_push.send(()).is_err() {
                        break;
                    }
                }
            });
        }
        let poll_interval = if backend.is_embedded() {
            Duration::from_secs(4)
        } else {
            Duration::from_millis(1200)
        };
        rt.spawn(async move {
            let mut tick = tokio::time::interval(poll_interval);
            loop {
                tick.tick().await;
                if tx.send(()).is_err() {
                    break;
                }
            }
        });

        cx.spawn(async move |this, cx| {
            while rx.recv().await.is_some() {
                while rx.try_recv().is_ok() {}
                let Ok((board_ref, dm_ref)) = this.read_with(cx, |app, _| {
                    let dm = match &app.view {
                        ActiveView::DirectMessage(id) => Some(id.clone()),
                        _ => None,
                    };
                    (app.active_board.clone(), dm)
                }) else {
                    break;
                };
                let backend_c = backend.clone();
                let (snap_tx, snap_rx) = tokio::sync::oneshot::channel();
                rt.spawn(async move {
                    let main_res = backend_c.snapshot(&board_ref).await;
                    let dm_res = match dm_ref {
                        Some(ref id) => backend_c.snapshot(id).await.ok(),
                        None => None,
                    };
                    let _ = snap_tx.send((board_ref, main_res, dm_res));
                });
                if let Ok((requested, res, dm_opt)) = snap_rx.await {
                    let _ = this.update(cx, |app, cx| match res {
                        _ if app.active_board != requested => {}
                        Ok(snap) => {
                            app.apply_snapshot(snap);
                            if let Some(dm_s) = dm_opt {
                                app.apply_dm_snapshot(dm_s);
                            }
                            app.live_connected = true;
                            cx.notify();
                        }
                        Err(_) => {
                            app.live_connected = false;
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }

    fn effective_board(&self) -> String {
        match &self.view {
            ActiveView::DirectMessage(id) => id.clone(),
            _ => self.active_board.clone(),
        }
    }

    fn active_feed_snapshot(&self) -> Option<&BoardSnapshot> {
        match &self.view {
            ActiveView::DirectMessage(id) => self
                .dm_snapshot
                .as_ref()
                .filter(|s| s.board.board_id == *id),
            _ => self.snapshot.as_ref(),
        }
    }

    fn apply_dm_snapshot(&mut self, snap: BoardSnapshot) {
        let old_count = self
            .dm_snapshot
            .as_ref()
            .filter(|prev| prev.board.board_id == snap.board.board_id)
            .map(|prev| prev.messages.iter().filter(|m| !m.deleted).count())
            .unwrap_or(0);
        let new_count = snap.messages.iter().filter(|m| !m.deleted).count();
        let should_scroll_feed = self.pending_feed_scroll_bottom
            || (new_count > old_count && is_scroll_near_bottom(&self.feed_scroll));
        if should_scroll_feed {
            self.pending_feed_scroll_bottom = false;
            self.feed_scroll_passes = 2;
            self.feed_scroll.scroll_to_bottom();
        }
        self.seen_dm_counts
            .insert(snap.board.board_id.clone(), new_count as i64);
        self.dm_snapshot = Some(snap);
    }

    fn apply_snapshot(&mut self, snap: BoardSnapshot) {
        let prev_snap = self
            .snapshot
            .as_ref()
            .filter(|prev| prev.board.board_id == snap.board.board_id);

        if let Some(tid) = self.open_thread.as_deref() {
            let old_replies = prev_snap.map(|s| thread_reply_count(s, tid)).unwrap_or(0);
            let new_replies = thread_reply_count(&snap, tid);
            let old_typers = prev_snap
                .map(|s| s.typing.iter().filter(|t| t.thread == tid).count())
                .unwrap_or(0);
            let new_typers = snap.typing.iter().filter(|t| t.thread == tid).count();
            let grew = new_replies > old_replies || new_typers > old_typers;
            if self.pending_thread_scroll_bottom
                || (grew && is_scroll_near_bottom(&self.thread_scroll))
            {
                self.pending_thread_scroll_bottom = false;
                self.thread_scroll_passes = 2;
                self.thread_scroll.scroll_to_bottom();
            }
        }

        let old_feed = prev_snap
            .map(|s| self.active_feed_root_count(s))
            .unwrap_or(0);
        let new_feed = self.active_feed_root_count(&snap);
        if self.pending_feed_scroll_bottom
            || (new_feed > old_feed && is_scroll_near_bottom(&self.feed_scroll))
        {
            self.pending_feed_scroll_bottom = false;
            self.feed_scroll_passes = 2;
            self.feed_scroll.scroll_to_bottom();
        }

        if let ActiveView::Channel(active_ch) = &self.view {
            let count = channel_chat_message_count(&snap, active_ch);
            self.seen_channel_counts.insert(active_ch.clone(), count);
        } else if self.view == ActiveView::Activity {
            for ch in &snap.channels {
                let count = channel_chat_message_count(&snap, &ch.path);
                self.seen_channel_counts
                    .entry(ch.path.clone())
                    .or_insert(count);
            }
        }
        if let ActiveView::DirectMessage(active_dm) = &self.view
            && let Some(dm) = snap
                .direct_messages
                .iter()
                .find(|d| &d.board_id == active_dm)
        {
            self.seen_dm_counts
                .insert(active_dm.clone(), dm.message_count);
        }
        self.agent_checkins.clear();
        for policy in &snap.agent_policies {
            let path = tavle_storage::listener_stamp(
                &self.backend.storage_dir(),
                &snap.board.board_id,
                &policy.profile,
            );
            if let Ok(time) = std::fs::metadata(path).and_then(|m| m.modified()) {
                self.agent_checkins
                    .insert(policy.profile.to_ascii_lowercase(), time);
            }
        }
        self.snapshot = Some(snap);
    }

    fn active_feed_root_count(&self, snap: &BoardSnapshot) -> usize {
        match &self.view {
            ActiveView::Activity => snap
                .messages
                .iter()
                .filter(|m| !m.deleted && m.re.is_none() && m.task.is_none())
                .count(),
            ActiveView::Channel(ch) => snap
                .messages
                .iter()
                .filter(|m| !m.deleted && m.re.is_none() && m.task.is_none() && m.channel == *ch)
                .count(),
            _ => 0,
        }
    }

    fn request_thread_scroll_to_bottom(&mut self) {
        self.pending_thread_scroll_bottom = false;
        self.thread_scroll_passes = 2;
        self.thread_scroll.scroll_to_bottom();
    }

    fn request_feed_scroll_to_bottom(&mut self) {
        self.pending_feed_scroll_bottom = false;
        self.feed_scroll_passes = 2;
        self.feed_scroll.scroll_to_bottom();
    }

    pub fn refresh_now(&self, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.active_board.clone();
        let dm_ref = match &self.view {
            ActiveView::DirectMessage(id) => Some(id.clone()),
            _ => None,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let main_res = backend.snapshot(&board).await;
            let dm_res = match dm_ref {
                Some(ref id) => backend.snapshot(id).await.ok(),
                None => None,
            };
            let _ = tx.send((board, main_res, dm_res));
        });
        cx.spawn(async move |this, cx| {
            if let Ok((requested, Ok(snap), dm_opt)) = rx.await {
                let _ = this.update(cx, |app, cx| {
                    if app.active_board != requested {
                        return;
                    }
                    app.apply_snapshot(snap);
                    if let Some(dm_s) = dm_opt {
                        app.apply_dm_snapshot(dm_s);
                    }
                    app.live_connected = true;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn set_toast(&mut self, msg: impl Into<String>, is_err: bool, cx: &mut Context<Self>) {
        self.toast = Some((msg.into(), is_err));
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            let _ = this.update(cx, |app, cx| {
                app.toast = None;
                cx.notify();
            });
        })
        .detach();
    }

    pub fn set_view(&mut self, view: ActiveView, cx: &mut Context<Self>) {
        let switching_board_context = matches!(
            (&self.view, &view),
            (ActiveView::DirectMessage(a), ActiveView::DirectMessage(b)) if a != b
        ) || (matches!(self.view, ActiveView::DirectMessage(_))
            != matches!(view, ActiveView::DirectMessage(_)));

        if let ActiveView::Channel(ref ch_name) = view
            && let Some(snap) = &self.snapshot
        {
            self.seen_channel_counts
                .insert(ch_name.clone(), channel_chat_message_count(snap, ch_name));
        }
        let open_dm_id = if let ActiveView::DirectMessage(ref dm_id) = view {
            if let Some(snap) = &self.snapshot
                && let Some(dm) = snap.direct_messages.iter().find(|d| &d.board_id == dm_id)
            {
                self.seen_dm_counts.insert(dm_id.clone(), dm.message_count);
            }
            Some(dm_id.clone())
        } else {
            None
        };
        if switching_board_context {
            self.open_thread = None;
        }
        if self.view != ActiveView::Settings && view == ActiveView::Settings {
            self.previous_view = self.view.clone();
        } else if view != ActiveView::Settings {
            self.previous_view = view.clone();
        }
        self.view = view.clone();
        self.hovered_msg_row = None;
        self.hovered_msg_toolbar = None;
        self.hovered_reaction = None;
        self.react_picker_msg = None;
        match view {
            ActiveView::Activity | ActiveView::Channel(_) | ActiveView::DirectMessage(_) => {
                self.request_feed_scroll_to_bottom();
                if open_dm_id.is_some() {
                    self.pending_feed_scroll_bottom = true;
                }
            }
            ActiveView::Tasks => {
                self.tasks_scroll.set_offset(point(px(0.0), px(0.0)));
            }
            ActiveView::Inbox => {
                self.inbox_scroll.set_offset(point(px(0.0), px(0.0)));
            }
            ActiveView::Settings => {}
        }
        cx.notify();
        if open_dm_id.is_some() {
            self.refresh_now(cx);
        }
    }

    fn show_settings(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.settings_tab = tab;
        self.board_switcher_open = false;
        self.profile_picker_open = false;
        self.quick_jump_open = false;
        self.open_thread = None;
        self.search_open = false;
        self.set_view(ActiveView::Settings, cx);
    }

    pub fn toggle_settings(&mut self, cx: &mut Context<Self>) {
        self.board_switcher_open = false;
        self.quick_jump_open = false;
        self.shortcuts_open = false;
        if self.view == ActiveView::Settings {
            let prev = if self.previous_view == ActiveView::Settings {
                ActiveView::Activity
            } else {
                self.previous_view.clone()
            };
            self.set_view(prev, cx);
        } else {
            self.show_settings(self.settings_tab, cx);
        }
    }

    pub fn open_peer_dm_chat(
        &mut self,
        pubkey: String,
        handle: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let label = handle.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = backend.open_peer_dm(&pubkey, Some(&handle)).await;
            let _ = tx.send(res);
        });
        let composer = self.composer_input.clone();
        let win_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(board) => {
                        app.set_view(ActiveView::DirectMessage(board.board_id), cx);
                        app.set_toast(format!("E2EE DM ready with @{label}"), false, cx);
                        let _ = win_handle.update(cx, |_, window, cx| {
                            composer.update(cx, |s, cx| s.focus(window, cx));
                        });
                    }
                    Err(e) => app.set_toast(format!("Open DM failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    pub fn open_agent_dm_chat(
        &mut self,
        profile: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let label = profile.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = backend.open_agent_dm(&profile).await;
            let _ = tx.send(res);
        });
        let composer = self.composer_input.clone();
        let win_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(board) => {
                        app.set_view(ActiveView::DirectMessage(board.board_id), cx);
                        app.set_toast(format!("Local E2EE DM with {label}"), false, cx);
                        let _ = win_handle.update(cx, |_, window, cx| {
                            composer.update(cx, |s, cx| s.focus(window, cx));
                        });
                    }
                    Err(e) => app.set_toast(format!("Open agent DM failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    pub fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dark_mode = !self.dark_mode;
        apply_board_theme(self.dark_mode, self.mono_font.clone(), Some(window), cx);
        cx.notify();
    }

    pub fn toggle_quick_jump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.quick_jump_open = !self.quick_jump_open;
        self.quick_jump_idx = 0;
        if self.quick_jump_open {
            self.board_switcher_open = false;
            self.shortcuts_open = false;
            self.quick_jump_input.update(cx, |s, cx| {
                s.clean(window, cx);
                s.focus(window, cx);
            });
        }
        cx.notify();
    }

    pub fn toggle_board_switcher(&mut self, cx: &mut Context<Self>) {
        self.board_switcher_open = !self.board_switcher_open;
        if self.board_switcher_open {
            self.quick_jump_open = false;
            self.shortcuts_open = false;
        }
        cx.notify();
    }

    pub fn toggle_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.shortcuts_open = !self.shortcuts_open;
        if self.shortcuts_open {
            self.board_switcher_open = false;
            self.quick_jump_open = false;
        }
        cx.notify();
    }

    pub fn open_filter_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.board_switcher_open = false;
        self.quick_jump_open = false;
        self.shortcuts_open = false;
        if matches!(self.view, ActiveView::Settings) {
            self.view = ActiveView::Activity;
        }
        self.search_open = true;
        self.search_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.board_switcher_open = false;
        self.quick_jump_open = false;
        self.shortcuts_open = false;
        if !matches!(
            self.view,
            ActiveView::Channel(_) | ActiveView::DirectMessage(_)
        ) {
            let default_ch = self
                .snapshot
                .as_ref()
                .and_then(|s| {
                    s.channels
                        .iter()
                        .find(|c| c.path == "general")
                        .or_else(|| s.channels.first())
                        .map(|c| c.path.clone())
                })
                .unwrap_or_else(|| "general".to_string());
            self.set_view(ActiveView::Channel(default_ch), cx);
        }
        self.composer_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub fn cycle_channel(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(snap) = &self.snapshot else {
            return;
        };
        if snap.channels.is_empty() {
            return;
        }
        let len = snap.channels.len() as isize;
        let current_idx = match &self.view {
            ActiveView::Channel(ch) => snap
                .channels
                .iter()
                .position(|c| &c.path == ch)
                .map(|i| i as isize),
            _ => None,
        };
        let next_idx = match current_idx {
            Some(i) => (i + delta).rem_euclid(len) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    (len - 1) as usize
                }
            }
        };
        let next_name = snap.channels[next_idx].path.clone();
        self.set_view(ActiveView::Channel(next_name), cx);
    }

    /// Global capture-phase desktop hotkey dispatcher (`Ctrl+K`, `Ctrl+P`, `Ctrl+F`, `Ctrl+B`,
    /// `Ctrl+1..4`, `Ctrl+,`, `Ctrl+N`, `Ctrl+R`, `Ctrl+Shift+L`, `Alt+Up/Down`, `Ctrl+[/]`,
    /// `Ctrl+/`, `Ctrl+W`, `Ctrl+Q`, `Escape`, and arrow/tab navigation inside Quick Switcher).
    pub fn handle_global_keystroke(
        &mut self,
        ks: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = ks.key.as_str();
        let m = ks.modifiers;
        let cmd = m.control || m.platform;

        // 0. @mention / #channel autocomplete popup active: intercept Up/Down/Tab/Enter/Escape cleanly
        if self.mention_popup.is_some() && !cmd && !m.alt {
            let count = self.mention_candidates(cx).len();
            if key == "escape" {
                self.mention_popup = None;
                cx.notify();
                return true;
            }
            if count > 0 {
                if key == "down" {
                    if let Some(p) = self.mention_popup.as_mut() {
                        p.selected = (p.selected + 1) % count;
                    }
                    cx.notify();
                    return true;
                }
                if key == "up" {
                    if let Some(p) = self.mention_popup.as_mut() {
                        p.selected = if p.selected == 0 {
                            count - 1
                        } else {
                            p.selected - 1
                        };
                    }
                    cx.notify();
                    return true;
                }
                if (key == "tab" || (key == "enter" && !m.shift)) && self.accept_mention(window, cx)
                {
                    return true;
                }
            }
        }

        // 1. Quick Switcher active: handle Up/Down/Tab/Escape smoothly
        if self.quick_jump_open {
            if key == "escape" {
                self.quick_jump_open = false;
                cx.notify();
                return true;
            }
            if key == "down" || (key == "tab" && !m.shift) || (cmd && key == "j") {
                let len = self.quick_jump_items(cx).len();
                if len > 0 {
                    self.quick_jump_idx = (self.quick_jump_idx + 1) % len;
                    cx.notify();
                }
                return true;
            }
            if key == "up" || (key == "tab" && m.shift) {
                let len = self.quick_jump_items(cx).len();
                if len > 0 {
                    self.quick_jump_idx = if self.quick_jump_idx == 0 {
                        len - 1
                    } else {
                        self.quick_jump_idx - 1
                    };
                    cx.notify();
                }
                return true;
            }
            if cmd && !m.alt && (key == "k" || key == "p") {
                self.quick_jump_open = false;
                cx.notify();
                return true;
            }
            return false;
        }

        // 2. Escape dismisses any active modal, inline editor, picker, filter bar, or thread pane
        if key == "escape" && !cmd && !m.alt {
            if self.has_dismissible_state() {
                self.handle_escape(window, cx);
                return true;
            }
            return false;
        }

        // 3. F1 toggles Keyboard Shortcuts help
        if key == "f1" && !cmd && !m.alt {
            self.shortcuts_open = !self.shortcuts_open;
            cx.notify();
            return true;
        }

        // 4. Alt+Down / Alt+Up cycles channels (Slack & Discord muscle memory!)
        if m.alt && !cmd && !m.shift {
            match key {
                "down" => {
                    self.cycle_channel(1, cx);
                    return true;
                }
                "up" => {
                    self.cycle_channel(-1, cx);
                    return true;
                }
                _ => {}
            }
        }

        // 5. Primary modifier shortcuts (Ctrl on Linux/Windows, Cmd on macOS)
        if cmd && !m.alt {
            if m.shift {
                match key {
                    "l" | "L" | "d" | "D" => {
                        self.toggle_theme(window, cx);
                        return true;
                    }
                    "p" | "P" => {
                        self.toggle_quick_jump(window, cx);
                        return true;
                    }
                    _ => {}
                }
            } else {
                match key {
                    "k" | "p" => {
                        self.toggle_quick_jump(window, cx);
                        return true;
                    }
                    "f" => {
                        self.open_filter_search(window, cx);
                        return true;
                    }
                    "b" => {
                        self.sidebar_collapsed = !self.sidebar_collapsed;
                        cx.notify();
                        return true;
                    }
                    "r" => {
                        self.trigger_sync(cx);
                        return true;
                    }
                    "n" => {
                        self.focus_composer(window, cx);
                        return true;
                    }
                    "1" => {
                        self.set_view(ActiveView::Activity, cx);
                        return true;
                    }
                    "2" => {
                        self.set_view(ActiveView::Tasks, cx);
                        return true;
                    }
                    "3" => {
                        self.set_view(ActiveView::Inbox, cx);
                        return true;
                    }
                    "4" | "," => {
                        self.toggle_settings(cx);
                        return true;
                    }
                    "]" => {
                        self.cycle_channel(1, cx);
                        return true;
                    }
                    "[" => {
                        self.cycle_channel(-1, cx);
                        return true;
                    }
                    "/" => {
                        self.toggle_shortcuts(cx);
                        return true;
                    }
                    "w" => {
                        if self.open_thread.is_some() {
                            self.open_thread = None;
                            cx.notify();
                        } else {
                            window.remove_window();
                        }
                        return true;
                    }
                    "q" => {
                        cx.quit();
                        return true;
                    }
                    _ => {}
                }
            }
        }

        false
    }

    fn has_dismissible_state(&self) -> bool {
        self.mention_popup.is_some()
            || self.board_switcher_open
            || self.shortcuts_open
            || self.quick_jump_open
            || self.editing_msg.is_some()
            || self.react_picker_msg.is_some()
            || self.profile_picker_open
            || self.new_channel_open
            || self.search_open
            || self.open_thread.is_some()
    }

    fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mention_popup.is_some() {
            self.mention_popup = None;
        } else if self.board_switcher_open {
            self.board_switcher_open = false;
        } else if self.shortcuts_open {
            self.shortcuts_open = false;
        } else if self.quick_jump_open {
            self.quick_jump_open = false;
        } else if self.editing_msg.is_some() {
            self.editing_msg = None;
        } else if self.react_picker_msg.is_some() {
            self.react_picker_msg = None;
        } else if self.profile_picker_open {
            self.profile_picker_open = false;
        } else if self.new_channel_open {
            self.new_channel_open = false;
        } else if self.search_open {
            self.search_open = false;
            self.search_input.update(cx, |s, cx| s.clean(window, cx));
        } else if self.open_thread.is_some() {
            self.open_thread = None;
        }
        cx.notify();
    }

    fn open_thread_and_focus(
        &mut self,
        msg_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_thread = Some(msg_id);
        self.request_thread_scroll_to_bottom();
        self.reply_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    fn start_editing_message(
        &mut self,
        msg_id: String,
        current_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing_msg.as_deref() == Some(msg_id.as_str()) {
            self.editing_msg = None;
            cx.notify();
            return;
        }
        self.editing_msg = Some(msg_id);
        self.react_picker_msg = None;
        self.edit_msg_input.update(cx, |s, cx| {
            s.set_value(current_text, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    fn submit_edit_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(msg_id) = self.editing_msg.take() else {
            return;
        };
        let new_text = self.edit_msg_input.read(cx).value().trim().to_string();
        self.edit_msg_input.update(cx, |s, cx| s.clean(window, cx));
        if new_text.is_empty() {
            cx.notify();
            return;
        }
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let profile = self.active_profile.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(
                backend
                    .edit_message(&board, &msg_id, new_text, profile.as_deref())
                    .await,
            );
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(()) => {
                        app.set_toast("Message updated", false, cx);
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Edit failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn trigger_remove_label(&self, msg_id: String, key: String, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let profile = self.active_profile.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(
                backend
                    .remove_label(&board, &msg_id, key, profile.as_deref())
                    .await,
            );
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(()) => app.refresh_now(cx),
                    Err(e) => app.set_toast(format!("Remove label failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn trigger_delete_message(&self, msg_id: String, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(backend.delete_message(&board, &msg_id).await);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(()) => {
                        app.set_toast("Message deleted", false, cx);
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Delete failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn pick_attachments(&mut self, for_reply: bool, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach files (encrypted over iroh-blobs)".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |app, cx| {
                    let target = if for_reply {
                        &mut app.staged_reply_files
                    } else {
                        &mut app.staged_composer_files
                    };
                    for p in paths {
                        if !target.contains(&p) {
                            target.push(p);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn maybe_broadcast_typing(&mut self, cx: &App) {
        let Some(thread_id) = self.open_thread.clone() else {
            return;
        };
        let is_empty = self.reply_input.read(cx).value().trim().is_empty();
        if is_empty {
            // If user deleted everything or cleared the reply box on send, clear typing immediately.
            if self.last_typing_ping.take().is_some() {
                self.clear_typing_for_thread(thread_id);
            }
            return;
        }
        if let Some(last) = self.last_typing_ping
            && last.elapsed() < Duration::from_secs(4)
        {
            return;
        }
        self.last_typing_ping = Some(Instant::now());
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let profile = self.active_profile.clone();
        rt.spawn(async move {
            let _ = backend
                .set_typing(&board, &thread_id, Some("typing"), profile.as_deref())
                .await;
        });
    }

    fn clear_typing_for_thread(&mut self, thread_id: String) {
        self.last_typing_ping = None;
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let profile = self.active_profile.clone();
        rt.spawn(async move {
            let _ = backend
                .set_typing(&board, &thread_id, Some(""), profile.as_deref())
                .await;
        });
    }

    fn update_mention_popup(&mut self, target: MentionTarget, cx: &mut Context<Self>) {
        let text = match target {
            MentionTarget::Composer => self.composer_input.read(cx).value().to_string(),
            MentionTarget::Reply => self.reply_input.read(cx).value().to_string(),
        };
        if self.last_completed_mention_text.as_deref() == Some(text.as_str()) {
            self.last_completed_mention_text = None;
            return;
        }
        self.last_completed_mention_text = None;
        if let Some((trigger, start_byte, query)) = detect_mention_token(&text) {
            let prev_selected = self
                .mention_popup
                .as_ref()
                .filter(|p| p.target == target && p.trigger == trigger && p.query == query)
                .map(|p| p.selected)
                .unwrap_or(0);
            self.mention_popup = Some(MentionPopup {
                target,
                trigger,
                start_byte,
                query,
                selected: prev_selected,
            });
            let count = self.mention_candidates(cx).len();
            if count == 0 {
                self.mention_popup = None;
            } else if let Some(p) = self.mention_popup.as_mut() {
                p.selected = p.selected.min(count - 1);
            }
        } else if self
            .mention_popup
            .as_ref()
            .is_some_and(|p| p.target == target)
        {
            self.mention_popup = None;
        }
        cx.notify();
    }

    fn mention_candidates(&self, _cx: &App) -> Vec<MentionCandidate> {
        let Some(popup) = &self.mention_popup else {
            return Vec::new();
        };
        let q = popup.query.to_ascii_lowercase();
        let mut out = Vec::new();

        match popup.trigger {
            MentionTrigger::Actor => {
                let mut seen = std::collections::HashSet::<String>::new();
                let mut push_actor =
                    |handle: &str, display: &str, subtitle: &str, is_agent: bool| {
                        let key = handle.to_ascii_lowercase();
                        if !seen.insert(key.clone()) {
                            return;
                        }
                        if q.is_empty()
                            || key.contains(&q)
                            || display.to_ascii_lowercase().contains(&q)
                            || subtitle.to_ascii_lowercase().contains(&q)
                        {
                            out.push(MentionCandidate {
                                insert_text: format!("@{handle}"),
                                display: format!("@{handle}"),
                                subtitle: subtitle.to_string(),
                                is_agent,
                                is_channel: false,
                            });
                        }
                    };

                push_actor("here", "here", "Notify active peers & agents", false);

                if let Some(snap) = &self.snapshot {
                    let creator_pk = snap.board.creator_pubkey.as_str();
                    // 1. Human board members first (accurate creator/member role)
                    for m in &snap.members {
                        if m.get("revoked").and_then(|v| v.as_bool()).unwrap_or(false) {
                            continue;
                        }
                        let handle = m.get("handle").and_then(|v| v.as_str()).unwrap_or("");
                        let pk = m.get("pubkey").and_then(|v| v.as_str()).unwrap_or("");
                        if handle.is_empty() {
                            continue;
                        }
                        let role = if pk.eq_ignore_ascii_case(creator_pk) {
                            if pk.eq_ignore_ascii_case(&snap.me.pubkey) {
                                "You · board creator"
                            } else {
                                "Board creator"
                            }
                        } else if pk.eq_ignore_ascii_case(&snap.me.pubkey) {
                            "You · member"
                        } else {
                            "Board member"
                        };
                        push_actor(handle, handle, role, false);
                    }
                    push_actor(
                        &snap.me.handle,
                        &snap.me.handle,
                        "You (local identity)",
                        false,
                    );

                    // 2. Delegated agents across the board (owner-qualified whenever a name clashes!)
                    let revoked_pks = tavle_core::revoked_member_pubkeys(&snap.members);
                    let mut agent_entries: Vec<(String, String, String, String)> = Vec::new();
                    let mut seen_agent_keys = std::collections::HashSet::<String>::new();
                    for a in &snap.actors {
                        if tavle_core::is_actor_revoked(a, &revoked_pks) {
                            continue;
                        }
                        let via = a
                            .via
                            .as_ref()
                            .and_then(|v| v.get("name").or_else(|| v.get("handle")))
                            .and_then(|v| v.as_str());
                        let is_agent = a.kind == "agent" || via.is_some();
                        if !is_agent || a.id.ends_with("+agy") {
                            continue;
                        }
                        let short_name = a.name.trim_start_matches('@').trim();
                        if short_name.is_empty() {
                            continue;
                        }
                        let owner = via.unwrap_or("peer").trim();
                        let qualified = if a.handle.contains('/') && !a.handle.is_empty() {
                            a.handle.trim_start_matches('@').to_string()
                        } else {
                            format!("{owner}/{short_name}")
                        };
                        let dedup_key = format!(
                            "{}::{}",
                            owner.to_ascii_lowercase(),
                            short_name.to_ascii_lowercase()
                        );
                        if seen_agent_keys.insert(dedup_key) {
                            agent_entries.push((
                                short_name.to_string(),
                                owner.to_string(),
                                qualified,
                                format!("agent via {owner}"),
                            ));
                        }
                    }
                    // Also include newly delegated local agent DMs owned by this node
                    for dm in &snap.direct_messages {
                        if dm.kind == "agent" {
                            let short_name = dm.target_id.trim();
                            if short_name.is_empty() {
                                continue;
                            }
                            let owner = snap.me.handle.as_str();
                            let dedup_key = format!(
                                "{}::{}",
                                owner.to_ascii_lowercase(),
                                short_name.to_ascii_lowercase()
                            );
                            if seen_agent_keys.insert(dedup_key) {
                                agent_entries.push((
                                    short_name.to_string(),
                                    owner.to_string(),
                                    format!("{owner}/{short_name}"),
                                    format!("agent via {owner}"),
                                ));
                            }
                        }
                    }

                    // Count how many distinct peers host each short agent name to detect clashes
                    let mut name_counts: HashMap<String, usize> = HashMap::new();
                    for (short_name, _, _, _) in &agent_entries {
                        *name_counts
                            .entry(short_name.to_ascii_lowercase())
                            .or_insert(0) += 1;
                    }
                    for (short_name, _owner, qualified, subtitle) in agent_entries {
                        let clashes = name_counts
                            .get(&short_name.to_ascii_lowercase())
                            .copied()
                            .unwrap_or(0)
                            > 1;
                        let mention_handle = if clashes {
                            qualified.as_str()
                        } else {
                            short_name.as_str()
                        };
                        let display_match = format!("{short_name} {qualified}");
                        push_actor(mention_handle, &display_match, &subtitle, true);
                    }
                }
            }
            MentionTrigger::Channel => {
                if let Some(snap) = &self.snapshot {
                    for ch in &snap.channels {
                        if q.is_empty() || ch.path.to_ascii_lowercase().contains(&q) {
                            out.push(MentionCandidate {
                                insert_text: format!("#{}", ch.path),
                                display: format!("#{}", ch.path),
                                subtitle: format!("{} messages", ch.message_count),
                                is_agent: false,
                                is_channel: true,
                            });
                        }
                    }
                }
            }
        }
        out.truncate(8);
        out
    }

    fn accept_mention_index(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let candidates = self.mention_candidates(cx);
        let Some(chosen) = candidates.get(index).cloned() else {
            self.mention_popup = None;
            cx.notify();
            return false;
        };
        let Some(popup) = self.mention_popup.take() else {
            return false;
        };
        let input = match popup.target {
            MentionTarget::Composer => &self.composer_input,
            MentionTarget::Reply => &self.reply_input,
        };
        let current = input.read(cx).value().to_string();
        let prefix = current.get(..popup.start_byte).unwrap_or(&current);
        let updated = format!("{prefix}{}", chosen.insert_text);
        let end_line = updated.matches('\n').count() as u32;
        let end_col = updated
            .rsplit('\n')
            .next()
            .map(|l| l.chars().count() as u32)
            .unwrap_or(0);
        self.last_completed_mention_text = Some(updated.clone());
        input.update(cx, |s, cx| {
            s.set_value(updated, window, cx);
            s.set_cursor_position(
                gpui_kit::component::input::Position::new(end_line, end_col),
                window,
                cx,
            );
        });
        cx.notify();
        true
    }

    pub fn handle_tavle_link(
        &mut self,
        raw_url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.last_link_click_at = Some(Instant::now());
        let url = raw_url.trim();

        let target = link_target(url).unwrap_or_default();
        if let Some(ch) = target.strip_prefix("channel/") {
            let clean = ch.trim().trim_start_matches('#').to_string();
            if !clean.is_empty() {
                self.set_view(ActiveView::Channel(clean), cx);
            }
            return;
        }

        if let Some(msg_id) = target.strip_prefix("msg/") {
            let clean_id = msg_id.trim().trim_start_matches('#');
            if let Some(snap) = &self.snapshot
                && let Some(found) = snap
                    .messages
                    .iter()
                    .find(|m| m.msg_id == clean_id || m.msg_id.starts_with(clean_id))
            {
                let root_id = found.re.clone().unwrap_or_else(|| found.msg_id.clone());
                let is_task_target = found.task.is_some()
                    || snap
                        .messages
                        .iter()
                        .any(|m| m.msg_id == root_id && m.task.is_some());
                if is_task_target {
                    if self.view != ActiveView::Tasks {
                        self.set_view(ActiveView::Tasks, cx);
                    }
                } else {
                    let ch = found.channel.clone();
                    if !matches!(&self.view, ActiveView::Channel(cur) if cur == &ch)
                        && !matches!(self.view, ActiveView::Activity)
                    {
                        self.set_view(ActiveView::Channel(ch), cx);
                    }
                }
                self.open_thread_and_focus(root_id, window, cx);
                return;
            }
            if let Some(dm) = &self.dm_snapshot
                && let Some(found) = dm
                    .messages
                    .iter()
                    .find(|m| m.msg_id == clean_id || m.msg_id.starts_with(clean_id))
            {
                let root_id = found.re.clone().unwrap_or_else(|| found.msg_id.clone());
                self.open_thread_and_focus(root_id, window, cx);
                return;
            }
            self.set_toast(
                format!("Message {clean_id} not found on this board"),
                true,
                cx,
            );
            return;
        }

        if let Some(raw_target) = target.strip_prefix("mention/") {
            let target = raw_target.trim().trim_start_matches('@');
            let target_low = target.to_ascii_lowercase();
            let Some(snap) = self.snapshot.clone() else {
                return;
            };

            // 1. Clicking yourself
            if snap.me.handle.eq_ignore_ascii_case(target) {
                self.set_toast(format!("That's you (@{})", snap.me.handle), false, cx);
                return;
            }

            // 2. Clicking a human peer member -> open 1-to-1 E2EE peer DM!
            for m in &snap.members {
                if m.get("revoked").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                if let (Some(pk), Some(handle)) = (
                    m.get("pubkey").and_then(|v| v.as_str()),
                    m.get("handle").and_then(|v| v.as_str()),
                ) && handle.eq_ignore_ascii_case(target)
                {
                    self.open_peer_dm_chat(pk.to_string(), handle.to_string(), window, cx);
                    return;
                }
            }

            // 3. Clicking a local agent owned by THIS node -> open local private E2EE agent DM!
            let my_prefix = format!("{}/", snap.me.handle.to_ascii_lowercase());
            let stripped_mine = target_low
                .strip_prefix(&my_prefix)
                .map(|_| target[my_prefix.len()..].to_string());
            for dm in &snap.direct_messages {
                if dm.kind == "agent" {
                    let dm_low = dm.target_id.to_ascii_lowercase();
                    if dm_low == target_low
                        || stripped_mine
                            .as_deref()
                            .is_some_and(|s| s.eq_ignore_ascii_case(&dm.target_id))
                    {
                        self.set_view(ActiveView::DirectMessage(dm.board_id.clone()), cx);
                        return;
                    }
                }
            }
            let revoked_pks = tavle_core::revoked_member_pubkeys(&snap.members);
            for a in &snap.actors {
                if tavle_core::is_actor_revoked(a, &revoked_pks) {
                    continue;
                }
                if a.id
                    .split_once('+')
                    .is_some_and(|(_, p)| !p.eq_ignore_ascii_case(&a.name))
                {
                    continue;
                }
                let via_id = a
                    .via
                    .as_ref()
                    .and_then(|v| v.get("id"))
                    .and_then(|v| v.as_str());
                let via_handle = a
                    .via
                    .as_ref()
                    .and_then(|v| v.get("handle").or_else(|| v.get("name")))
                    .and_then(|v| v.as_str());
                if a.handle.eq_ignore_ascii_case(target) || a.name.eq_ignore_ascii_case(target) {
                    if via_id == Some(snap.me.principal.as_str()) {
                        self.open_agent_dm_chat(a.name.clone(), window, cx);
                        return;
                    } else if let Some(owner) = via_handle {
                        self.set_toast(
                            format!(
                                "@{} runs on @{owner}'s node — @mention in a channel or DM @{owner}",
                                a.handle
                            ),
                            false,
                            cx,
                        );
                        return;
                    }
                }
            }

            self.set_toast(
                format!("No member or local agent found for @{target}"),
                false,
                cx,
            );
            return;
        }

        if url.starts_with("http://") || url.starts_with("https://") {
            cx.open_url(url);
        }
    }

    fn accept_mention(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(idx) = self.mention_popup.as_ref().map(|p| p.selected) else {
            return false;
        };
        self.accept_mention_index(idx, window, cx)
    }

    fn render_mention_popup(
        &self,
        target: MentionTarget,
        p: BoardPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let popup = self.mention_popup.as_ref()?;
        if popup.target != target {
            return None;
        }
        let candidates = self.mention_candidates(cx);
        if candidates.is_empty() {
            return None;
        }
        let heading = match popup.trigger {
            MentionTrigger::Actor => "MENTION PERSON OR AGENT · ↑↓ · Tab/Enter",
            MentionTrigger::Channel => "LINK CHANNEL · ↑↓ · Tab/Enter",
        };
        let selected_idx = popup.selected.min(candidates.len().saturating_sub(1));

        Some(
            div()
                .id(match target {
                    MentionTarget::Composer => "mention-popup-composer",
                    MentionTarget::Reply => "mention-popup-reply",
                })
                .mb(px(6.0))
                .rounded(px(9.0))
                .bg(p.elevated)
                .border_1()
                .border_color(p.hairline)
                .shadow_md()
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(10.0))
                        .py(px(5.0))
                        .border_b_1()
                        .border_color(p.hairline)
                        .text_size(px(9.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.faint)
                        .child(heading),
                )
                .child(div().p(px(4.0)).flex().flex_col().gap(px(2.0)).children(
                    candidates.into_iter().enumerate().map(|(ix, item)| {
                        let is_sel = ix == selected_idx;
                        let (av_bg, av_fg) = avatar_tint(&item.display, p.dark);
                        let mono = actor_monogram(item.display.trim_start_matches(['@', '#']));
                        div()
                            .id(SharedString::from(format!("ment-{ix}-{}", item.display)))
                            .cursor_pointer()
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(if is_sel { p.shade } else { transparent_black() })
                            .hover(|s| s.bg(p.shade_hover))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    window.prevent_default();
                                    cx.stop_propagation();
                                    this.accept_mention_index(ix, window, cx);
                                }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(7.0))
                                    .min_w_0()
                                    .child(if item.is_channel {
                                        div()
                                            .w(px(20.0))
                                            .h(px(20.0))
                                            .rounded(px(5.0))
                                            .bg(p.shade)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                lucide(Lucide::Hash)
                                                    .size(px(11.0))
                                                    .text_color(p.muted),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .w(px(20.0))
                                            .h(px(20.0))
                                            .rounded(px(5.0))
                                            .bg(av_bg)
                                            .text_color(av_fg)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::BOLD)
                                            .child(mono)
                                            .into_any_element()
                                    })
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.bright)
                                            .child(item.display),
                                    )
                                    .when(item.is_agent, |el| {
                                        el.child(
                                            div()
                                                .px(px(4.5))
                                                .py(px(0.5))
                                                .rounded(px(4.0))
                                                .bg(p.blue_soft)
                                                .text_color(p.blue)
                                                .text_size(px(9.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child("AGENT"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(item.subtitle),
                            )
                    }),
                ))
                .into_any_element(),
        )
    }

    fn current_composer_channel(&self) -> String {
        if let ActiveView::DirectMessage(_) = &self.view {
            return "dm".into();
        }
        if let ActiveView::Channel(ch) = &self.view {
            return ch.clone();
        }
        self.snapshot
            .as_ref()
            .and_then(|s| {
                s.channels
                    .iter()
                    .find(|c| c.path == "general")
                    .or_else(|| s.channels.first())
                    .map(|c| c.path.clone())
            })
            .unwrap_or_else(|| "general".into())
    }

    fn submit_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mention_popup = None;
        let text = self.composer_input.read(cx).value().trim().to_string();
        let files = std::mem::take(&mut self.staged_composer_files);
        if text.is_empty() && files.is_empty() {
            return;
        }
        let body = if text.is_empty() {
            format!("Attached {} file(s)", files.len())
        } else {
            text
        };
        let channel = self.current_composer_channel();
        let labels = BTreeMap::new();
        let profile = self.active_profile.clone();

        self.composer_input.update(cx, |s, cx| s.clean(window, cx));
        cx.notify();

        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let mut attachment_ids = Vec::new();
            for path in files {
                match tokio::fs::read(&path).await {
                    Ok(bytes) => {
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("attachment.bin")
                            .to_string();
                        let mime = guess_mime(&path).to_string();
                        match backend
                            .upload_attachment(&board, bytes, name, mime, profile.as_deref())
                            .await
                        {
                            Ok(id) => attachment_ids.push(id),
                            Err(e) => {
                                let _ = tx.send(Err(e));
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(tavle_core::CoreError::Internal(format!(
                            "read attachment {}: {e}",
                            path.display()
                        ))));
                        return;
                    }
                }
            }
            let res = backend
                .post(
                    &board,
                    PostInput {
                        channel,
                        text: body,
                        labels,
                        attachments: attachment_ids,
                        profile,
                        client_id: None,
                    },
                )
                .await;
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(_) => {
                        app.pending_feed_scroll_bottom = true;
                        app.feed_scroll_passes = 2;
                        app.feed_scroll.scroll_to_bottom();
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Send failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn submit_reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mention_popup = None;
        let Some(root_id) = self.open_thread.clone() else {
            return;
        };
        let text = self.reply_input.read(cx).value().trim().to_string();
        let files = std::mem::take(&mut self.staged_reply_files);
        if text.is_empty() && files.is_empty() {
            return;
        }
        let body = if text.is_empty() {
            format!("Attached {} file(s)", files.len())
        } else {
            text
        };
        let profile = self.active_profile.clone();
        // Reset typing state BEFORE cleaning the textarea so `InputEvent::Change` cannot re-ping typing,
        // and immediately purge our own typing entry from the cached snapshot for instant UI feedback.
        self.last_typing_ping = None;
        if let Some(snap) = self.snapshot.as_mut() {
            let my_principal = snap.me.principal.clone();
            let active_id = match &profile {
                Some(p) if !p.is_empty() => format!("{my_principal}+{p}"),
                _ => my_principal.clone(),
            };
            snap.typing.retain(|t| {
                !(t.thread == root_id
                    && t.actor
                        .get("id")
                        .and_then(|v| v.as_str())
                        .is_some_and(|id| id == active_id || id == my_principal))
            });
        }
        self.reply_input.update(cx, |s, cx| s.clean(window, cx));
        cx.notify();

        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let mut attachment_ids = Vec::new();
            for path in files {
                match tokio::fs::read(&path).await {
                    Ok(bytes) => {
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("attachment.bin")
                            .to_string();
                        let mime = guess_mime(&path).to_string();
                        match backend
                            .upload_attachment(&board, bytes, name, mime, profile.as_deref())
                            .await
                        {
                            Ok(id) => attachment_ids.push(id),
                            Err(e) => {
                                let _ = tx.send(Err(e));
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(tavle_core::CoreError::Internal(format!(
                            "read attachment {}: {e}",
                            path.display()
                        ))));
                        return;
                    }
                }
            }
            let clear_thread = root_id.clone();
            let clear_profile = profile.clone();
            let res = backend
                .reply(
                    &board,
                    ReplyInput {
                        re: root_id,
                        text: body,
                        labels: BTreeMap::new(),
                        attachments: attachment_ids,
                        profile,
                    },
                )
                .await;
            // Ensure remote HTTP daemon clears typing immediately too
            let _ = backend
                .set_typing(&board, &clear_thread, Some(""), clear_profile.as_deref())
                .await;
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(_) => {
                        app.pending_thread_scroll_bottom = true;
                        app.thread_scroll_passes = 2;
                        app.thread_scroll.scroll_to_bottom();
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Reply failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn submit_new_channel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .new_channel_input
            .read(cx)
            .value()
            .trim()
            .trim_start_matches('#')
            .to_string();
        if name.is_empty() {
            self.new_channel_open = false;
            cx.notify();
            return;
        }
        self.new_channel_input
            .update(cx, |s, cx| s.clean(window, cx));
        self.new_channel_open = false;
        let ch_name = name.clone();
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.active_board.clone();
        let profile = self.active_profile.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(
                backend
                    .create_channel(&board, &ch_name, profile.as_deref())
                    .await,
            );
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(()) => {
                        app.set_view(ActiveView::Channel(name), cx);
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Channel error: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn submit_quick_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.task_text_input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        let channel = self.task_channel_filter.clone().unwrap_or_else(|| {
            self.snapshot
                .as_ref()
                .and_then(|s| {
                    s.channels
                        .iter()
                        .find(|c| c.path == "work")
                        .or_else(|| s.channels.first())
                        .map(|c| c.path.clone())
                })
                .unwrap_or_else(|| "work".to_string())
        });
        let profile = self.active_profile.clone();
        self.task_text_input.update(cx, |s, cx| s.clean(window, cx));

        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.active_board.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = backend
                .create_task(
                    &board,
                    TaskCreateInput {
                        channel,
                        text,
                        labels: BTreeMap::new(),
                        attachments: vec![],
                        needs: vec![],
                        assigned_for: None,
                        profile,
                        claim: false,
                        lease_s: None,
                    },
                )
                .await;
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(id) => {
                        app.open_thread = Some(id);
                        app.pending_thread_scroll_bottom = true;
                        app.thread_scroll_passes = 2;
                        app.thread_scroll.scroll_to_bottom();
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Task error: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn trigger_reaction(&self, msg_id: String, emoji: String, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let profile = self.active_profile.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(
                backend
                    .toggle_reaction(&board, &msg_id, &emoji, profile.as_deref())
                    .await,
            );
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(()) => {
                        app.react_picker_msg = None;
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("React failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn trigger_task_action(
        &self,
        task_id: String,
        action: &'static str,
        note: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let profile = self.active_profile.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = if action == "complete_direct" {
                match backend
                    .task_action(&board, &task_id, "claim", None, profile.as_deref())
                    .await
                {
                    Ok(()) => {
                        backend
                            .task_action(&board, &task_id, "complete", note, profile.as_deref())
                            .await
                    }
                    Err(e) => Err(e),
                }
            } else {
                backend
                    .task_action(&board, &task_id, action, note, profile.as_deref())
                    .await
            };
            let _ = tx.send(res);
        });
        let label = if action == "complete_direct" {
            "completed"
        } else {
            action
        };
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(()) => {
                        app.set_toast(format!("Task {label}"), false, cx);
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Task {label} failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn trigger_sync(&self, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(backend.sync(&board).await);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(n) => {
                        app.set_toast(format!("Synced with {n} peer(s)"), false, cx);
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Sync failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn trigger_invite(&self, with_steps: bool, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.active_board.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let requested_board = board.clone();
        rt.spawn(async move {
            let _ = tx.send(backend.create_invite(&board).await);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(_) if app.active_board != requested_board => {}
                    Ok(ticket) if setup::ticket_in(&ticket).is_some() => {
                        let text = if with_steps {
                            setup::invitation(&ticket)
                        } else {
                            ticket.clone()
                        };
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        app.generated_invite = Some(ticket);
                        app.set_toast(
                            if with_steps {
                                "Private invitation and steps copied"
                            } else {
                                "Private ticket copied"
                            },
                            false,
                            cx,
                        );
                    }
                    Ok(_) => app.set_toast("No usable ticket returned. Try again.", true, cx),
                    Err(e) => app.set_toast(format!("Invite failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn submit_join_ticket(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ticket = self.join_ticket_input.read(cx).value().trim().to_string();
        let Some(ticket) = setup::ticket_in(&ticket).map(str::to_owned) else {
            self.set_toast("Paste a single Tavle invitation or ab1_ ticket.", true, cx);
            return;
        };
        let blind = self.join_blind;
        self.join_ticket_input
            .update(cx, |s, cx| s.clean(window, cx));
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(backend.join_ticket(&ticket, blind).await);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(board) => {
                        app.switch_board(board.board_id.clone(), cx);
                        app.set_toast(
                            format!(
                                "Joined {}. Open Settings > Agents to connect an agent.",
                                board.name
                            ),
                            false,
                            cx,
                        );
                    }
                    Err(e) => app.set_toast(format!("Join failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn submit_new_board(&mut self, private: bool, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_board_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        self.new_board_input.update(cx, |s, cx| s.clean(window, cx));
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(backend.create_board(&name, private).await);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(board) => {
                        app.switch_board(board.board_id.clone(), cx);
                        app.set_toast(
                            format!(
                                "Created {}. Open Settings > Agents to connect an agent.",
                                board.name
                            ),
                            false,
                            cx,
                        );
                    }
                    Err(e) => app.set_toast(format!("Create board failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn trigger_download_attachment(&self, att_id: String, name: String, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = backend.download_attachment(&board, &att_id).await;
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(bytes) => {
                        let dir = std::env::temp_dir().join("tavle-downloads");
                        let _ = std::fs::create_dir_all(&dir);
                        let cleaned: String = name
                            .chars()
                            .map(|c| {
                                if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
                                    || c.is_control()
                                {
                                    '_'
                                } else {
                                    c
                                }
                            })
                            .collect();
                        let trimmed = cleaned.trim_matches(|c| c == '.' || c == ' ');
                        let safe_name = if trimmed.is_empty() {
                            "attachment".to_string()
                        } else {
                            trimmed.to_string()
                        };
                        let out = dir.join(&safe_name);
                        match std::fs::write(&out, &bytes) {
                            Ok(()) => {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    out.display().to_string(),
                                ));
                                app.set_toast(
                                    format!(
                                        "Saved {} ({}) · path copied",
                                        safe_name,
                                        format_bytes(bytes.len() as i64)
                                    ),
                                    false,
                                    cx,
                                );
                            }
                            Err(e) => app.set_toast(format!("Write failed: {e}"), true, cx),
                        }
                    }
                    Err(e) => app.set_toast(format!("Download failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn trigger_follow_toggle(&self, target: String, following: bool, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.effective_board();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = if following {
                backend.unfollow(&board, &target).await
            } else {
                backend.follow(&board, &target).await
            };
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(())) = rx.await {
                let _ = this.update(cx, |app, cx| app.refresh_now(cx));
            }
        })
        .detach();
    }

    fn trigger_mark_read(&mut self, thread_id: String, read: bool, cx: &mut Context<Self>) {
        // Optimistic update so marking an item read immediately removes it from Unread!
        if let Some(snap) = &mut self.snapshot {
            for item in &mut snap.inbox {
                if item.thread_id == thread_id {
                    item.unread = !read;
                }
            }
            cx.notify();
        }
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.active_board.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(backend.mark_read(&board, &thread_id, read).await);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(())) = rx.await {
                let _ = this.update(cx, |app, cx| app.refresh_now(cx));
            }
        })
        .detach();
    }

    fn trigger_mark_all_read(&mut self, cx: &mut Context<Self>) {
        let unread_ids: Vec<String> = self
            .snapshot
            .as_mut()
            .map(|snap| {
                let mut ids = Vec::new();
                for item in &mut snap.inbox {
                    if item.unread {
                        ids.push(item.thread_id.clone());
                        item.unread = false;
                    }
                }
                ids
            })
            .unwrap_or_default();
        if unread_ids.is_empty() {
            return;
        }
        cx.notify();
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.active_board.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            for tid in unread_ids {
                let _ = backend.mark_read(&board, &tid, true).await;
            }
            let _ = tx.send(());
        });
        cx.spawn(async move |this, cx| {
            if rx.await.is_ok() {
                let _ = this.update(cx, |app, cx| {
                    app.set_toast("All notifications marked read", false, cx);
                    app.refresh_now(cx);
                });
            }
        })
        .detach();
    }

    fn submit_create_grant(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_ch = self
            .grant_channel_input
            .read(cx)
            .value()
            .trim()
            .trim_start_matches('#')
            .to_string();
        let channel_pat = if raw_ch.is_empty() {
            "*".to_string()
        } else {
            raw_ch
        };
        let principals = match &self.grant_target_pubkey {
            Some(pk) => vec![serde_json::json!({ "kind": "user", "userId": pk })],
            None => vec![serde_json::json!({ "kind": "all-users" })],
        };
        let perm_val = match self.grant_role {
            "read-only" => serde_json::json!(["read"]),
            "manage" => serde_json::json!("all"),
            "deny" => serde_json::json!("none"),
            _ => serde_json::json!(["read", "post", "react", "label"]),
        };
        let mut can = BTreeMap::new();
        can.insert(channel_pat.clone(), perm_val);
        let role_label = self.grant_role;

        self.grant_channel_input
            .update(cx, |s, cx| s.set_value("*".to_string(), window, cx));

        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.active_board.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(backend.create_grant(&board, principals, can, None).await);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(gid) => {
                        app.set_toast(
                            format!("Signed ACL grant {gid} ({channel_pat} → {role_label})"),
                            false,
                            cx,
                        );
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Grant failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn trigger_revoke_grant(&self, grant_id: String, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.active_board.clone();
        let gid_msg = grant_id.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(backend.revoke_grant(&board, &grant_id, None).await);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(()) => {
                        app.set_toast(format!("Revoked grant {gid_msg}"), false, cx);
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Revoke grant failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn trigger_revoke_member(&self, pubkey: String, handle: String, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let board = self.active_board.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _ = tx.send(backend.revoke_member(&board, &pubkey).await);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(epoch) => {
                        app.set_toast(
                            format!("Revoked @{handle} · rotated board key to epoch {epoch}"),
                            false,
                            cx,
                        );
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Revoke member failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn update_agent_policy(
        &mut self,
        profile: String,
        role: Option<String>,
        can: Option<BTreeMap<String, Vec<String>>>,
        paused: bool,
        cx: &mut Context<Self>,
    ) {
        let board_id = self
            .snapshot
            .as_ref()
            .map(|s| s.board.board_id.clone())
            .unwrap_or_else(|| self.active_board.clone());
        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let prof_label = profile.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = backend
                .set_agent_policy(&board_id, profile, role, can, paused)
                .await;
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(pol) => {
                        let scope_desc = if pol.paused {
                            "paused".to_string()
                        } else {
                            let scopes: Vec<String> = pol
                                .can
                                .keys()
                                .map(|k| {
                                    if k == "*" {
                                        "all channels".into()
                                    } else {
                                        format!("#{k}")
                                    }
                                })
                                .collect();
                            format!("{} ({})", pol.role, scopes.join(", "))
                        };
                        app.set_toast(format!("Updated {prof_label} → {scope_desc}"), false, cx);
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Role update failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn toggle_agent_channel_scope(
        &mut self,
        profile: String,
        channel: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let existing = self.snapshot.as_ref().and_then(|s| {
            s.agent_policies
                .iter()
                .find(|p| p.profile.eq_ignore_ascii_case(&profile))
                .cloned()
        });
        let role = existing
            .as_ref()
            .filter(|p| !p.paused && p.role != "paused")
            .map(|p| p.role.clone())
            .unwrap_or_else(|| "contributor".into());
        let perms = tavle_core::role_to_permissions(&role);
        let mut next_can = BTreeMap::new();
        match channel {
            None => {
                next_can.insert("*".to_string(), perms);
            }
            Some(ch) => {
                let mut cur_chs: Vec<String> = existing
                    .as_ref()
                    .map(|p| {
                        p.can
                            .keys()
                            .filter(|k| k.as_str() != "*")
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(pos) = cur_chs.iter().position(|c| c == &ch) {
                    cur_chs.remove(pos);
                } else {
                    cur_chs.push(ch);
                }
                if cur_chs.is_empty() {
                    next_can.insert("*".to_string(), perms);
                } else {
                    for c in cur_chs {
                        next_can.insert(c, perms.clone());
                    }
                }
            }
        }
        self.update_agent_policy(profile, Some(role), Some(next_can), false, cx);
    }

    fn submit_issue_delegation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let profile = self
            .delegate_profile_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if !setup::valid_profile(&profile) {
            self.set_toast(
                "Use letters, numbers, dashes or underscores, e.g. team/reviewer.",
                true,
                cx,
            );
            return;
        }
        let raw_ch = self
            .delegate_channel_input
            .read(cx)
            .value()
            .trim()
            .trim_start_matches('#')
            .to_string();
        let channel_pat = if raw_ch.is_empty() {
            "*".to_string()
        } else {
            raw_ch
        };
        let perms: Vec<String> = match self.delegate_role {
            "read-only" => vec!["read".into()],
            "manage" => vec!["all".into()],
            _ => vec!["read".into(), "post".into(), "react".into(), "label".into()],
        };
        let mut can = BTreeMap::new();
        can.insert(channel_pat, perms);
        let board_id = self
            .snapshot
            .as_ref()
            .map(|s| s.board.board_id.clone())
            .unwrap_or_else(|| self.active_board.clone());
        if self.snapshot.as_ref().is_some_and(|snap| {
            snap.agent_policies
                .iter()
                .any(|pol| pol.profile.eq_ignore_ascii_case(&profile))
        }) {
            self.set_toast(
                "This profile already exists. Change its access below.",
                true,
                cx,
            );
            return;
        }
        let requested_board = self.active_board.clone();
        let prof_label = profile.clone();

        self.delegate_profile_input
            .update(cx, |s, cx| s.clean(window, cx));

        let rt = self.rt.clone();
        let backend = self.backend.clone();
        let prof_for_dm = profile.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let tok_res = backend
                .issue_delegation(profile, can, Some(board_id), Some(86_400 * 7))
                .await;
            if tok_res.is_ok() {
                // Also spin up the agent's local private E2EE DM immediately so it appears in
                // DIRECT MESSAGES and can be chatted with live right away.
                let _ = backend.open_agent_dm(&prof_for_dm).await;
            }
            let _ = tx.send(tok_res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |app, cx| match res {
                    Ok(_) if app.active_board != requested_board => {}
                    Ok(_) => {
                        app.agent_created = Some(prof_label.clone());
                        app.delegate_role = "contributor";
                        app.set_toast(
                            format!("{prof_label} created. Copy its brief to connect your agent."),
                            false,
                            cx,
                        );
                        app.refresh_now(cx);
                    }
                    Err(e) => app.set_toast(format!("Delegation failed: {e}"), true, cx),
                });
            }
        })
        .detach();
    }

    fn quick_jump_items(&self, cx: &App) -> Vec<QuickJumpItem> {
        let query = self
            .quick_jump_input
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();
        let matches = |text: &str| query.is_empty() || text.to_ascii_lowercase().contains(&query);

        let mut items = Vec::new();
        for (icon, title, sub, view) in [
            (
                Lucide::Zap,
                "Activity",
                "All channels feed",
                ActiveView::Activity,
            ),
            (
                Lucide::ListTodo,
                "Tasks",
                "Distributed task DAG & leases",
                ActiveView::Tasks,
            ),
            (
                Lucide::Inbox,
                "Inbox",
                "Mentions & followed threads",
                ActiveView::Inbox,
            ),
            (
                Lucide::Settings,
                "Settings",
                "Invites, boards, identity & sync",
                ActiveView::Settings,
            ),
        ] {
            if matches(title) || matches(sub) {
                items.push(QuickJumpItem {
                    id: format!("view-{title}"),
                    icon,
                    title: title.into(),
                    subtitle: sub.into(),
                    action: QuickJumpAction::View(view),
                });
            }
        }

        if let Some(snap) = &self.snapshot {
            for ch in &snap.channels {
                let label = format!("#{}", ch.path);
                if matches(&label) {
                    items.push(QuickJumpItem {
                        id: format!("ch-{}", ch.path),
                        icon: Lucide::Hash,
                        title: label,
                        subtitle: format!("{} messages", ch.message_count),
                        action: QuickJumpAction::View(ActiveView::Channel(ch.path.clone())),
                    });
                }
            }
            for dm in &snap.direct_messages {
                let label = format!("DM · {}", dm.label);
                if matches(&label) || matches(&dm.subtitle) {
                    items.push(QuickJumpItem {
                        id: format!("dm-{}", dm.board_id),
                        icon: Lucide::Lock,
                        title: label,
                        subtitle: dm.subtitle.clone(),
                        action: QuickJumpAction::View(ActiveView::DirectMessage(
                            dm.board_id.clone(),
                        )),
                    });
                }
            }
            for b in &snap.boards {
                if b.board_id == snap.board.board_id {
                    continue;
                }
                let label = format!("Board · {}", b.name);
                if matches(&label) || matches(&b.name) {
                    items.push(QuickJumpItem {
                        id: format!("brd-{}", b.board_id),
                        icon: if b.private {
                            Lucide::Lock
                        } else {
                            Lucide::Hash
                        },
                        title: label,
                        subtitle: "Switch workspace board".into(),
                        action: QuickJumpAction::SwitchBoard(b.board_id.clone()),
                    });
                }
            }
        }

        for (id, icon, title, sub, action) in [
            (
                "act-sync",
                Lucide::RefreshCw,
                "Sync peers now",
                if cfg!(target_os = "macos") {
                    "Run Iroh anti-entropy reconciliation (⌘R)"
                } else {
                    "Run Iroh anti-entropy reconciliation (Ctrl+R)"
                },
                QuickJumpAction::SyncNow,
            ),
            (
                "act-invite",
                Lucide::KeyRound,
                "Invite someone or join a board",
                "Create an invitation or paste a ticket",
                QuickJumpAction::CreateInvite,
            ),
            (
                "act-agents",
                Lucide::Zap,
                "Add or manage agents",
                "Set permissions, copy a brief or reconnect a listener",
                QuickJumpAction::ManageAgents,
            ),
            (
                "act-theme",
                if self.dark_mode {
                    Lucide::Sun
                } else {
                    Lucide::Moon
                },
                if self.dark_mode {
                    "Switch to Light theme"
                } else {
                    "Switch to Dark theme"
                },
                if cfg!(target_os = "macos") {
                    "⌘⇧L"
                } else {
                    "Ctrl+Shift+L"
                },
                QuickJumpAction::ToggleTheme,
            ),
            (
                "act-sidebar",
                Lucide::PanelLeftClose,
                "Toggle sidebar",
                if cfg!(target_os = "macos") {
                    "⌘B"
                } else {
                    "Ctrl+B"
                },
                QuickJumpAction::ToggleSidebar,
            ),
        ] {
            if matches(title) || matches(sub) {
                items.push(QuickJumpItem {
                    id: id.into(),
                    icon,
                    title: title.into(),
                    subtitle: sub.into(),
                    action,
                });
            }
        }

        if let Some(snap) = &self.snapshot
            && !query.is_empty()
        {
            for m in snap
                .messages
                .iter()
                .rev()
                .filter(|m| !m.deleted)
                .filter(|m| {
                    let actor = display_actor(&m.by_actor, &snap.actors);
                    matches(&m.text)
                        || matches(&m.channel)
                        || matches(&actor)
                        || matches(&m.msg_id)
                        || ["tavle", "atlify-board", "at"]
                            .iter()
                            .any(|scheme| matches(&format!("{scheme}://msg/{}", m.msg_id)))
                        || m.labels.iter().any(|(k, v)| matches(k) || matches(v))
                })
                .take(8)
            {
                let root_id = m.re.clone().unwrap_or_else(|| m.msg_id.clone());
                let preview: String = m.text.chars().take(68).collect();
                let actor = display_actor(&m.by_actor, &snap.actors);
                items.push(QuickJumpItem {
                    id: format!("msg-{}", m.msg_id),
                    icon: Lucide::MessageSquare,
                    title: preview,
                    subtitle: format!(
                        "#{} · {} · {}",
                        m.channel,
                        actor,
                        relative_time(&m.created_at)
                    ),
                    action: QuickJumpAction::Thread(root_id),
                });
            }
        }

        items
    }

    fn switch_board(&mut self, board_id: String, cx: &mut Context<Self>) {
        self.board_switcher_open = false;
        self.generated_invite = None;
        self.agent_created = None;
        self.agent_checkins.clear();
        self.snapshot = None;
        self.join_blind = false;
        self.active_profile = None;
        self.settings_tab = SettingsTab::Boards;
        self.active_board = board_id;
        self.open_thread = None;
        self.dm_snapshot = None;
        self.hovered_msg_row = None;
        self.hovered_msg_toolbar = None;
        self.hovered_reaction = None;
        self.react_picker_msg = None;
        self.view = ActiveView::Activity;
        self.previous_view = ActiveView::Activity;
        self.feed_scroll.scroll_to_bottom();
        cx.notify();
        self.refresh_now(cx);
    }

    fn execute_quick_jump(
        &mut self,
        action: QuickJumpAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quick_jump_open = false;
        match action {
            QuickJumpAction::View(v) => self.set_view(v, cx),
            QuickJumpAction::Thread(id) => self.open_thread_and_focus(id, window, cx),
            QuickJumpAction::SwitchBoard(bid) => self.switch_board(bid, cx),
            QuickJumpAction::ToggleTheme => self.toggle_theme(window, cx),
            QuickJumpAction::ToggleSidebar => {
                self.sidebar_collapsed = !self.sidebar_collapsed;
                cx.notify();
            }
            QuickJumpAction::SyncNow => self.trigger_sync(cx),
            QuickJumpAction::CreateInvite => self.show_settings(SettingsTab::Boards, cx),
            QuickJumpAction::ManageAgents => self.show_settings(SettingsTab::Agents, cx),
        }
    }

    // =========================================================================
    // RENDERING
    // =========================================================================

    fn render_titlebar(&self, p: BoardPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let board_name = self
            .snapshot
            .as_ref()
            .map(|s| s.board.name.clone())
            .unwrap_or_else(|| self.active_board.clone());
        let is_private = self
            .snapshot
            .as_ref()
            .map(|s| s.board.private)
            .unwrap_or(false);
        let peer_count = self.snapshot.as_ref().map(|s| s.peers.len()).unwrap_or(0);
        let collapsed = self.sidebar_collapsed;

        TitleBar::new()
            .h(px(46.0))
            .bg(p.titlebar_bg)
            .border_color(p.hairline)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pt(px(5.0))
                    .pb(px(3.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .pr(px(10.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .flex_shrink_0()
                            .child(
                                div()
                                    .id("tb-toggle-sidebar")
                                    .occlude()
                                    .cursor_pointer()
                                    .w(px(30.0))
                                    .h(px(30.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(p.muted)
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            window.prevent_default();
                                            cx.stop_propagation();
                                            this.sidebar_collapsed = !this.sidebar_collapsed;
                                            cx.notify();
                                        }),
                                    )
                                    .child(
                                        lucide(if collapsed {
                                            Lucide::PanelLeftOpen
                                        } else {
                                            Lucide::PanelLeftClose
                                        })
                                        .size(px(14.5)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(tavle_logo().size(px(18.0)).text_color(p.bright))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.bright)
                                            .child("Tavle"),
                                    )
                                    .child(div().text_size(px(12.0)).text_color(p.faint).child("/"))
                                    .child(
                                        div()
                                            .id("tb-board-switcher")
                                            .occlude()
                                            .cursor_pointer()
                                            .h(px(28.0))
                                            .px(px(8.0))
                                            .rounded(px(6.0))
                                            .bg(if self.board_switcher_open {
                                                p.shade
                                            } else {
                                                transparent_black()
                                            })
                                            .hover(|s| s.bg(p.shade_hover))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.0))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, window, cx| {
                                                    window.prevent_default();
                                                    cx.stop_propagation();
                                                    this.toggle_board_switcher(cx);
                                                }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.bright)
                                                    .child(board_name),
                                            )
                                            .when(is_private, |el| {
                                                el.child(
                                                    lucide(Lucide::Lock)
                                                        .size(px(11.0))
                                                        .text_color(p.muted),
                                                )
                                            })
                                            .child(
                                                lucide(Lucide::ChevronDown)
                                                    .size(px(12.0))
                                                    .text_color(p.muted),
                                            ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("tb-quick-jump")
                            .occlude()
                            .cursor_pointer()
                            .flex_1()
                            .max_w(px(440.0))
                            .h(px(30.0))
                            .px(px(12.0))
                            .rounded(px(7.0))
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.hairline)
                            .hover(|s| s.border_color(p.muted).bg(p.elevated))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    window.prevent_default();
                                    cx.stop_propagation();
                                    this.toggle_quick_jump(window, cx);
                                }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .min_w_0()
                                    .child(
                                        lucide(Lucide::Search).size(px(12.5)).text_color(p.faint),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.muted)
                                            .truncate()
                                            .child("Search channels, messages, actions..."),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(p.shade)
                                    .text_size(px(10.0))
                                    .text_color(p.muted)
                                    .child(if cfg!(target_os = "macos") {
                                        "⌘K / P"
                                    } else {
                                        "Ctrl+K / P"
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .flex_shrink_0()
                            .when_some(self.staged_update.clone(), |el, staged| {
                                let applying = self.update_applying;
                                el.child(
                                    div()
                                        .id("tb-update-ready")
                                        .occlude()
                                        .cursor_pointer()
                                        .h(px(28.0))
                                        .px(px(10.0))
                                        .rounded(px(99.0))
                                        .bg(p.blue_soft)
                                        .hover(|s| s.opacity(0.85))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.0))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                window.prevent_default();
                                                cx.stop_propagation();
                                                this.apply_update_and_relaunch(cx);
                                            }),
                                        )
                                        .child(
                                            lucide(Lucide::ArrowUp)
                                                .size(px(11.5))
                                                .text_color(p.blue),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.blue)
                                                .child(if applying {
                                                    "Updating...".to_string()
                                                } else {
                                                    format!("v{} · Restart", staged.version)
                                                }),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .id("tb-p2p-sync")
                                    .occlude()
                                    .cursor_pointer()
                                    .h(px(28.0))
                                    .px(px(10.0))
                                    .rounded(px(99.0))
                                    .bg(if self.live_connected {
                                        p.green_soft
                                    } else {
                                        p.red_soft
                                    })
                                    .hover(|s| s.opacity(0.85))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            window.prevent_default();
                                            cx.stop_propagation();
                                            this.trigger_sync(cx);
                                        }),
                                    )
                                    .child(
                                        div()
                                            .w(px(6.0))
                                            .h(px(6.0))
                                            .rounded(px(99.0))
                                            .bg(if self.live_connected { p.green } else { p.red }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if self.live_connected {
                                                p.green
                                            } else {
                                                p.red
                                            })
                                            .child(if peer_count == 0 {
                                                "local".to_string()
                                            } else if peer_count == 1 {
                                                "1 peer".to_string()
                                            } else {
                                                format!("{peer_count} peers")
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("tb-shortcuts")
                                    .occlude()
                                    .cursor_pointer()
                                    .w(px(30.0))
                                    .h(px(30.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(if self.shortcuts_open {
                                        p.bright
                                    } else {
                                        p.muted
                                    })
                                    .bg(if self.shortcuts_open {
                                        p.shade
                                    } else {
                                        transparent_black()
                                    })
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            window.prevent_default();
                                            cx.stop_propagation();
                                            this.toggle_shortcuts(cx);
                                        }),
                                    )
                                    .child(lucide(Lucide::Command).size(px(13.5))),
                            )
                            .child(
                                div()
                                    .id("tb-settings")
                                    .occlude()
                                    .cursor_pointer()
                                    .w(px(30.0))
                                    .h(px(30.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(if self.view == ActiveView::Settings {
                                        p.bright
                                    } else {
                                        p.muted
                                    })
                                    .bg(if self.view == ActiveView::Settings {
                                        p.shade
                                    } else {
                                        transparent_black()
                                    })
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            window.prevent_default();
                                            cx.stop_propagation();
                                            this.board_switcher_open = false;
                                            this.quick_jump_open = false;
                                            this.shortcuts_open = false;
                                            this.toggle_settings(cx);
                                        }),
                                    )
                                    .child(lucide(Lucide::Settings).size(px(14.0))),
                            )
                            .child(
                                div()
                                    .id("tb-theme")
                                    .occlude()
                                    .cursor_pointer()
                                    .w(px(30.0))
                                    .h(px(30.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(p.muted)
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            window.prevent_default();
                                            cx.stop_propagation();
                                            this.toggle_theme(window, cx);
                                        }),
                                    )
                                    .child(
                                        lucide(if self.dark_mode {
                                            Lucide::Sun
                                        } else {
                                            Lucide::Moon
                                        })
                                        .size(px(14.0)),
                                    ),
                            ),
                    ),
            )
    }

    fn render_sidebar(&self, p: BoardPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = self.snapshot.as_ref();
        let subtitle = self.backend.subtitle();
        let me_handle = snap
            .map(|s| s.me.handle.clone())
            .unwrap_or_else(|| "local".into());
        let now_ms = chrono::Utc::now().timestamp_millis();
        let open_tasks = snap
            .map(|s| {
                s.messages
                    .iter()
                    .filter(|m| !m.deleted)
                    .filter_map(|m| effective_task_state(m, now_ms))
                    .filter(|st| TaskTab::Open.matches(st))
                    .count()
            })
            .unwrap_or(0);
        let unread_inbox = snap
            .map(|s| s.inbox.iter().filter(|i| i.unread).count())
            .unwrap_or(0);
        let channels = snap.map(|s| s.channels.clone()).unwrap_or_default();
        let direct_messages = snap.map(|s| s.direct_messages.clone()).unwrap_or_default();
        let my_pk_lower = snap
            .map(|s| s.me.pubkey.to_ascii_lowercase())
            .unwrap_or_default();
        let existing_dm_targets: std::collections::HashSet<String> = direct_messages
            .iter()
            .map(|d| format!("{}:{}", d.kind, d.target_id.to_ascii_lowercase()))
            .collect();
        // Quick 1-click DM targets for board peers not yet started
        let quick_peer_dms: Vec<(String, String)> = snap
            .map(|s| {
                s.members
                    .iter()
                    .filter(|m| !m.get("revoked").and_then(|v| v.as_bool()).unwrap_or(false))
                    .filter_map(|m| {
                        let pk = m.get("pubkey")?.as_str()?.to_ascii_lowercase();
                        let h = m.get("handle")?.as_str()?.to_string();
                        if pk == my_pk_lower || existing_dm_targets.contains(&format!("peer:{pk}"))
                        {
                            return None;
                        }
                        Some((pk, h))
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Quick 1-click local private DM targets ONLY for agents delegated by THIS node (never another peer's agents!)
        let quick_agent_dms: Vec<String> = snap
            .map(|s| {
                let mut seen = std::collections::BTreeSet::new();
                for a in &s.actors {
                    if a.id.ends_with("+agy") {
                        continue;
                    }
                    let owned_by_me = a
                        .via
                        .as_ref()
                        .and_then(|v| v.get("id"))
                        .and_then(|v| v.as_str())
                        == Some(s.me.principal.as_str());
                    if !owned_by_me {
                        continue;
                    }
                    let prof = a.name.trim();
                    if !prof.is_empty()
                        && !existing_dm_targets
                            .contains(&format!("agent:{}", prof.to_ascii_lowercase()))
                    {
                        seen.insert(prof.to_string());
                    }
                }
                seen.into_iter().collect()
            })
            .unwrap_or_default();

        let local_agents = snap
            .into_iter()
            .flat_map(|s| &s.agent_policies)
            .filter(|policy| !policy.paused);
        let mut total = 0usize;
        let mut checked_in = 0usize;
        for agent in local_agents {
            total += 1;
            if self
                .agent_checkins
                .get(&agent.profile.to_ascii_lowercase())
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age < setup::CHECKIN_WINDOW)
            {
                checked_in += 1;
            }
        }
        let nav_item = |id: &'static str,
                        icon: Lucide,
                        label: &'static str,
                        active: bool,
                        badge: Option<usize>,
                        badge_accent: bool,
                        view: ActiveView,
                        cx: &mut Context<Self>| {
            div()
                .id(id)
                .cursor_pointer()
                .h(px(33.0))
                .px(px(10.0))
                .rounded(px(7.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .bg(if active { p.shade } else { transparent_black() })
                .text_color(if active { p.bright } else { p.muted })
                .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_view(view.clone(), cx);
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(lucide(icon).size(px(14.0)))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .child(label),
                        ),
                )
                .when_some(badge.filter(|&n| n > 0), |el, n| {
                    el.child(
                        div()
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded(px(99.0))
                            .bg(if badge_accent {
                                p.accent
                            } else {
                                p.shade_hover
                            })
                            .text_color(if badge_accent {
                                p.label_on_accent
                            } else {
                                p.bright
                            })
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(n.to_string()),
                    )
                })
        };

        let acting_label = format_acting_as(self.active_profile.as_deref(), &me_handle);
        let mono_key = self.active_profile.as_deref().unwrap_or(&me_handle);
        let monogram = actor_monogram(mono_key);
        let (av_bg, av_fg) = avatar_tint(mono_key, p.dark);
        let am_creator = snap
            .map(|s| s.me.pubkey.eq_ignore_ascii_case(&s.board.creator_pubkey))
            .unwrap_or(false);
        let my_pubkey_short = snap
            .map(|s| short_id(&s.me.pubkey))
            .unwrap_or_else(|| "local".into());
        let my_pubkey_copy = snap.map(|s| s.me.pubkey.clone()).unwrap_or_default();
        let my_local_agents: Vec<String> = snap
            .map(|s| {
                let mut seen = std::collections::BTreeSet::new();
                s.actors
                    .iter()
                    .filter(|a| {
                        !a.id.ends_with("+agy")
                            && a.via
                                .as_ref()
                                .and_then(|v| v.get("id"))
                                .and_then(|v| v.as_str())
                                == Some(s.me.principal.as_str())
                    })
                    .filter_map(|a| {
                        if seen.insert(a.name.clone()) {
                            Some(a.name.clone())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        div()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .bg(p.sidebar_bg)
            .flex()
            .flex_col()
            .min_h_0()
            .child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .border_b_1()
                    .border_color(p.hairline)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .truncate()
                            .child(subtitle),
                    )
                    .child(
                        div()
                            .id("sb-quick-invite")
                            .cursor_pointer()
                            .h(px(28.0))
                            .px(px(10.0))
                            .rounded(px(6.0))
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.hairline)
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.dim)
                            .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_settings(SettingsTab::Boards, cx);
                            }))
                            .child(lucide(Lucide::KeyRound).size(px(11.5)))
                            .child("Invite"),
                    ),
            )
            .child(
                div()
                    .id("sidebar-scroll")
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .pl(px(8.0))
                    .pr(px(12.0))
                    .py(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(nav_item(
                        "nav-activity",
                        Lucide::Zap,
                        "Activity",
                        self.view == ActiveView::Activity,
                        None,
                        false,
                        ActiveView::Activity,
                        cx,
                    ))
                    .child(nav_item(
                        "nav-tasks",
                        Lucide::ListTodo,
                        "Tasks",
                        self.view == ActiveView::Tasks,
                        Some(open_tasks),
                        false,
                        ActiveView::Tasks,
                        cx,
                    ))
                    .child(nav_item(
                        "nav-inbox",
                        Lucide::Inbox,
                        "Inbox",
                        self.view == ActiveView::Inbox,
                        Some(unread_inbox),
                        true,
                        ActiveView::Inbox,
                        cx,
                    ))
                    .child(
                        div()
                            .id("nav-agents")
                            .cursor_pointer()
                            .h(px(33.))
                            .px(px(10.))
                            .rounded(px(7.))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .text_color(p.muted)
                            .when(
                                self.view == ActiveView::Settings
                                    && self.settings_tab == SettingsTab::Agents,
                                |el| el.bg(p.shade).text_color(p.bright),
                            )
                            .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_settings(SettingsTab::Agents, cx)
                            }))
                            .child(lucide(Lucide::Users).size(px(14.)))
                            .child(div().flex_1().text_size(px(13.)).child("Agents"))
                            .when(total > 0, |el| {
                                el.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(if checked_in < total {
                                            p.amber
                                        } else {
                                            p.green
                                        })
                                        .child(format!("{checked_in}/{total} recent")),
                                )
                            }),
                    )
                    .child(
                        div()
                            .mt(px(14.0))
                            .mb(px(4.0))
                            .px(px(9.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.faint)
                                    .child("CHANNELS"),
                            )
                            .child(
                                div()
                                    .id("btn-add-channel")
                                    .cursor_pointer()
                                    .w(px(20.0))
                                    .h(px(20.0))
                                    .rounded(px(4.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(p.muted)
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.new_channel_open = !this.new_channel_open;
                                        if this.new_channel_open {
                                            this.new_channel_input
                                                .update(cx, |s, cx| s.focus(window, cx));
                                        }
                                        cx.notify();
                                    }))
                                    .child(lucide(Lucide::Plus).size(px(13.0))),
                            ),
                    )
                    .when(self.new_channel_open, |el| {
                        el.child(
                            div()
                                .px(px(4.0))
                                .mb(px(8.0))
                                .cursor_text()
                                .child(Input::new(&self.new_channel_input)),
                        )
                    })
                    .children(channels.into_iter().map(|ch| {
                        let active = self.view == ActiveView::Channel(ch.path.clone());
                        let name = ch.path.clone();
                        let chat_count = snap
                            .map(|s| channel_chat_message_count(s, &ch.path))
                            .unwrap_or(0);
                        let seen = self
                            .seen_channel_counts
                            .get(&ch.path)
                            .copied()
                            .unwrap_or(chat_count);
                        let unread_delta = if active {
                            0
                        } else {
                            (chat_count - seen).max(0)
                        };
                        let has_unread = unread_delta > 0;

                        div()
                            .id(SharedString::from(format!("ch-nav-{}", ch.path)))
                            .cursor_pointer()
                            .h(px(32.0))
                            .px(px(10.0))
                            .rounded(px(7.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .bg(if active { p.shade } else { transparent_black() })
                            .text_color(if active || has_unread {
                                p.bright
                            } else {
                                p.muted
                            })
                            .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_view(ActiveView::Channel(name.clone()), cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .min_w_0()
                                    .child(lucide(Lucide::Hash).size(px(12.5)).text_color(
                                        if active || has_unread {
                                            p.bright
                                        } else {
                                            p.faint
                                        },
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(if active || has_unread {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .truncate()
                                            .child(ch.path.clone()),
                                    ),
                            )
                            .child(if has_unread {
                                div()
                                    .px(px(5.5))
                                    .py(px(1.0))
                                    .rounded(px(99.0))
                                    .bg(p.accent)
                                    .text_color(p.label_on_accent)
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(unread_delta.to_string())
                                    .into_any_element()
                            } else {
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.faint)
                                    .when(chat_count > 0, |e| e.child(chat_count.to_string()))
                                    .into_any_element()
                            })
                    }))
                    .child(
                        div()
                            .mt(px(16.0))
                            .mb(px(4.0))
                            .px(px(9.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.faint)
                                            .child("DIRECT MESSAGES"),
                                    )
                                    .child(lucide(Lucide::Lock).size(px(10.0)).text_color(p.faint)),
                            ),
                    )
                    .children(direct_messages.into_iter().map(|dm| {
                        let active = self.view == ActiveView::DirectMessage(dm.board_id.clone());
                        let bid = dm.board_id.clone();
                        let seen = self.seen_dm_counts.get(&dm.board_id).copied().unwrap_or(0);
                        let unread_delta = if active {
                            0
                        } else {
                            (dm.message_count - seen).max(0)
                        };
                        let has_unread = unread_delta > 0;
                        let is_agent = dm.kind == "agent";
                        let (dm_bg, dm_fg) = avatar_tint(&dm.label, p.dark);
                        let dm_mono = actor_monogram(&dm.label);

                        div()
                            .id(SharedString::from(format!("dm-nav-{}", dm.board_id)))
                            .cursor_pointer()
                            .h(px(32.0))
                            .px(px(10.0))
                            .rounded(px(7.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .bg(if active { p.shade } else { transparent_black() })
                            .text_color(if active || has_unread {
                                p.bright
                            } else {
                                p.muted
                            })
                            .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_view(ActiveView::DirectMessage(bid.clone()), cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(7.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .rounded(px(5.0))
                                            .bg(dm_bg)
                                            .text_color(dm_fg)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(9.5))
                                            .font_weight(FontWeight::BOLD)
                                            .flex_shrink_0()
                                            .child(dm_mono),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(if active || has_unread {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .truncate()
                                            .child(dm.label.clone()),
                                    )
                                    .when(is_agent, |el| {
                                        el.child(
                                            div()
                                                .px(px(4.5))
                                                .py(px(0.5))
                                                .rounded(px(4.0))
                                                .bg(p.blue_soft)
                                                .text_color(p.blue)
                                                .text_size(px(8.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .flex_shrink_0()
                                                .child("AI"),
                                        )
                                    }),
                            )
                            .child(if has_unread {
                                div()
                                    .px(px(5.5))
                                    .py(px(1.0))
                                    .rounded(px(99.0))
                                    .bg(p.accent)
                                    .text_color(p.label_on_accent)
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(unread_delta.to_string())
                                    .into_any_element()
                            } else {
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.faint)
                                    .when(dm.message_count > 0, |e| {
                                        e.child(dm.message_count.to_string())
                                    })
                                    .into_any_element()
                            })
                    }))
                    .children(quick_peer_dms.into_iter().map(|(pk, handle)| {
                        let (dm_bg, dm_fg) = avatar_tint(&handle, p.dark);
                        let dm_mono = actor_monogram(&handle);
                        let pk_open = pk.clone();
                        let h_open = handle.clone();
                        div()
                            .id(SharedString::from(format!("dm-start-peer-{pk}")))
                            .cursor_pointer()
                            .h(px(32.0))
                            .px(px(10.0))
                            .rounded(px(7.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .text_color(p.muted)
                            .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_peer_dm_chat(pk_open.clone(), h_open.clone(), window, cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(7.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .rounded(px(5.0))
                                            .bg(dm_bg)
                                            .text_color(dm_fg)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(9.5))
                                            .font_weight(FontWeight::BOLD)
                                            .flex_shrink_0()
                                            .child(dm_mono),
                                    )
                                    .child(div().text_size(px(12.5)).truncate().child(handle)),
                            )
                            .child(lucide(Lucide::Lock).size(px(10.5)).text_color(p.faint))
                    }))
                    .children(quick_agent_dms.into_iter().map(|prof| {
                        let (dm_bg, dm_fg) = avatar_tint(&prof, p.dark);
                        let dm_mono = actor_monogram(&prof);
                        let prof_open = prof.clone();
                        div()
                            .id(SharedString::from(format!("dm-start-ag-{prof}")))
                            .cursor_pointer()
                            .h(px(32.0))
                            .px(px(10.0))
                            .rounded(px(7.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .text_color(p.muted)
                            .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_agent_dm_chat(prof_open.clone(), window, cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(7.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .rounded(px(5.0))
                                            .bg(dm_bg)
                                            .text_color(dm_fg)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(9.5))
                                            .font_weight(FontWeight::BOLD)
                                            .flex_shrink_0()
                                            .child(dm_mono),
                                    )
                                    .child(div().text_size(px(12.5)).truncate().child(prof)),
                            )
                            .child(
                                div()
                                    .px(px(4.5))
                                    .py(px(0.5))
                                    .rounded(px(4.0))
                                    .bg(p.blue_soft)
                                    .text_color(p.blue)
                                    .text_size(px(8.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .flex_shrink_0()
                                    .child("AI"),
                            )
                    })),
            )
            .child(
                div()
                    .p(px(8.0))
                    .border_t_1()
                    .border_color(p.hairline)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .when(self.profile_picker_open, |el| {
                        let copy_pk = my_pubkey_copy.clone();
                        el.child(
                            div()
                                .p(px(10.0))
                                .rounded(px(8.0))
                                .bg(p.bg)
                                .border_1()
                                .border_color(p.hairline)
                                .flex()
                                .flex_col()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.muted)
                                                .child("ACCOUNT"),
                                        )
                                        .child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(1.5))
                                                .rounded(px(99.0))
                                                .bg(if am_creator { p.blue_soft } else { p.shade })
                                                .text_color(if am_creator { p.blue } else { p.dim })
                                                .text_size(px(9.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(if am_creator {
                                                    "CREATOR"
                                                } else {
                                                    "MEMBER"
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("sb-copy-my-pk")
                                        .cursor_pointer()
                                        .px(px(8.0))
                                        .py(px(5.0))
                                        .rounded(px(6.0))
                                        .bg(p.shade)
                                        .hover(|s| s.bg(p.shade_hover))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .text_size(px(10.5))
                                        .text_color(p.dim)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_pk.clone(),
                                            ));
                                            this.set_toast("Public key copied", false, cx);
                                        }))
                                        .child(my_pubkey_short.clone())
                                        .child(
                                            lucide(Lucide::Copy).size(px(11.0)).text_color(p.muted),
                                        ),
                                )
                                .when(!my_local_agents.is_empty(), |box_el| {
                                    box_el.child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(4.0))
                                            .child(
                                                div()
                                                    .text_size(px(9.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.faint)
                                                    .child("LOCAL AGENTS"),
                                            )
                                            .children(my_local_agents.iter().map(|ag| {
                                                div()
                                                    .px(px(7.0))
                                                    .py(px(4.0))
                                                    .rounded(px(5.0))
                                                    .bg(p.shade)
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_between()
                                                    .text_size(px(10.5))
                                                    .child(
                                                        div()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(p.bright)
                                                            .child(ag.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(9.5))
                                                            .text_color(p.blue)
                                                            .child("via you"),
                                                    )
                                            })),
                                    )
                                })
                                .child(
                                    div()
                                        .id("sb-open-access-settings")
                                        .cursor_pointer()
                                        .h(px(30.0))
                                        .px(px(8.0))
                                        .rounded(px(6.0))
                                        .bg(p.shade)
                                        .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.dim)
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.profile_picker_open = false;
                                            this.show_settings(SettingsTab::Agents, cx);
                                        }))
                                        .child("Manage agents")
                                        .child(lucide(Lucide::ChevronRight).size(px(12.5))),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id("profile-switcher-btn")
                            .cursor_pointer()
                            .px(px(8.0))
                            .py(px(6.0))
                            .rounded(px(6.0))
                            .hover(|s| s.bg(p.shade_hover))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.profile_picker_open = !this.profile_picker_open;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .w(px(26.0))
                                            .h(px(26.0))
                                            .rounded(px(6.0))
                                            .bg(av_bg)
                                            .text_color(av_fg)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::BOLD)
                                            .flex_shrink_0()
                                            .child(monogram),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.bright)
                                                    .truncate()
                                                    .child(acting_label),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(if self.active_profile.is_some() {
                                                        p.amber
                                                    } else {
                                                        p.muted
                                                    })
                                                    .child(if self.active_profile.is_some() {
                                                        "testing agent profile (click to reset)"
                                                    } else if am_creator {
                                                        "board creator · Ed25519"
                                                    } else {
                                                        "board member · Ed25519"
                                                    }),
                                            ),
                                    ),
                            )
                            .child(
                                lucide(Lucide::ChevronsUpDown)
                                    .size(px(13.0))
                                    .text_color(p.faint),
                            ),
                    ),
            )
    }

    fn render_center_header(&self, p: BoardPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let (icon, title, subtitle) = match &self.view {
            ActiveView::Activity => {
                let n = self
                    .snapshot
                    .as_ref()
                    .map(|s| {
                        let task_roots = task_root_ids(s);
                        s.messages
                            .iter()
                            .filter(|m| !m.deleted && !is_task_message(m, &task_roots))
                            .count()
                    })
                    .unwrap_or(0);
                (
                    Lucide::Zap,
                    "Activity".to_string(),
                    format!("all channels stream · {n} messages"),
                )
            }
            ActiveView::Channel(ch) => {
                let n = self
                    .snapshot
                    .as_ref()
                    .map(|s| {
                        s.messages
                            .iter()
                            .filter(|m| {
                                !m.deleted && m.channel == *ch && m.re.is_none() && m.task.is_none()
                            })
                            .count()
                    })
                    .unwrap_or(0);
                (Lucide::Hash, ch.clone(), format!("{n} threads"))
            }
            ActiveView::DirectMessage(dm_id) => {
                let summary = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.direct_messages.iter().find(|d| d.board_id == *dm_id));
                let title = summary
                    .map(|d| d.label.clone())
                    .unwrap_or_else(|| "direct message".to_string());
                let sub = summary
                    .map(|d| d.subtitle.clone())
                    .unwrap_or_else(|| "E2EE · private".to_string());
                (Lucide::Lock, title, sub)
            }
            ActiveView::Tasks => {
                let (open_n, done_n) = self
                    .snapshot
                    .as_ref()
                    .map(|s| {
                        let states: Vec<String> = s
                            .messages
                            .iter()
                            .filter(|m| !m.deleted)
                            .filter_map(|m| effective_task_state(m, now_ms))
                            .collect();
                        let open = states.iter().filter(|st| TaskTab::Open.matches(st)).count();
                        let done = states
                            .iter()
                            .filter(|st| st.as_str() == "completed")
                            .count();
                        (open, done)
                    })
                    .unwrap_or((0, 0));
                (
                    Lucide::ListTodo,
                    "Tasks".to_string(),
                    format!("{open_n} open · {done_n} completed"),
                )
            }
            ActiveView::Inbox => {
                let n = self
                    .snapshot
                    .as_ref()
                    .map(|s| s.inbox.iter().filter(|i| i.unread).count())
                    .unwrap_or(0);
                (
                    Lucide::Inbox,
                    "Inbox".to_string(),
                    if n == 0 {
                        "mentions & notifications · all caught up".to_string()
                    } else {
                        format!("mentions & notifications · {n} unread")
                    },
                )
            }
            ActiveView::Settings => (
                Lucide::Settings,
                "Settings".to_string(),
                self.snapshot
                    .as_ref()
                    .map(|s| s.board.name.clone())
                    .unwrap_or_default(),
            ),
        };
        let is_chat_view = matches!(
            self.view,
            ActiveView::Activity | ActiveView::Channel(_) | ActiveView::DirectMessage(_)
        );
        let is_list_view = matches!(self.view, ActiveView::Tasks | ActiveView::Inbox);
        let channel_open_tasks: Option<(String, usize)> = match &self.view {
            ActiveView::Channel(ch) => {
                let cnt = self
                    .snapshot
                    .as_ref()
                    .map(|s| {
                        s.messages
                            .iter()
                            .filter(|m| !m.deleted && m.channel == *ch)
                            .filter_map(|m| effective_task_state(m, now_ms))
                            .filter(|st| TaskTab::Open.matches(st))
                            .count()
                    })
                    .unwrap_or(0);
                (cnt > 0).then(|| (ch.clone(), cnt))
            }
            _ => None,
        };

        div()
            .h(px(50.0))
            .px(px(20.0))
            .border_b_1()
            .border_color(p.hairline)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .flex_shrink_0()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .min_w_0()
                    .child(lucide(icon).size(px(15.0)).text_color(p.muted))
                    .child(
                        div()
                            .text_size(px(14.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.bright)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(if matches!(self.view, ActiveView::DirectMessage(_)) {
                                p.green
                            } else {
                                p.faint
                            })
                            .truncate()
                            .child(format!("· {subtitle}")),
                    ),
            )
            .when(!matches!(self.view, ActiveView::Settings), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .flex_shrink_0()
                        .when_some(channel_open_tasks, |row, (ch_name, open_cnt)| {
                            row.child(
                                div()
                                    .id("hdr-channel-tasks")
                                    .cursor_pointer()
                                    .h(px(28.0))
                                    .px(px(10.0))
                                    .rounded(px(99.0))
                                    .bg(p.shade)
                                    .text_color(p.muted)
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.task_channel_filter = Some(ch_name.clone());
                                        this.task_tab = TaskTab::Open;
                                        this.set_view(ActiveView::Tasks, cx);
                                    }))
                                    .child(lucide(Lucide::ListTodo).size(px(12.5)))
                                    .child(div().text_size(px(11.5)).child(if open_cnt == 1 {
                                        "1 task".to_string()
                                    } else {
                                        format!("{open_cnt} tasks")
                                    })),
                            )
                        })
                        .when(is_chat_view, |row| {
                            row.child(
                                div()
                                    .id("hdr-scroll-bottom")
                                    .cursor_pointer()
                                    .h(px(32.0))
                                    .px(px(10.0))
                                    .rounded(px(7.0))
                                    .text_color(p.muted)
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.feed_scroll.scroll_to_bottom();
                                        cx.notify();
                                    }))
                                    .child(lucide(Lucide::ArrowDown).size(px(13.0)))
                                    .child(div().text_size(px(12.0)).child("latest")),
                            )
                        })
                        .when(is_list_view, |row| {
                            row.child(
                                div()
                                    .id("hdr-scroll-top")
                                    .cursor_pointer()
                                    .h(px(32.0))
                                    .px(px(10.0))
                                    .rounded(px(7.0))
                                    .text_color(p.muted)
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        match this.view {
                                            ActiveView::Tasks => this
                                                .tasks_scroll
                                                .set_offset(point(px(0.0), px(0.0))),
                                            ActiveView::Inbox => this
                                                .inbox_scroll
                                                .set_offset(point(px(0.0), px(0.0))),
                                            _ => {}
                                        }
                                        cx.notify();
                                    }))
                                    .child(lucide(Lucide::ArrowUp).size(px(13.0)))
                                    .child(div().text_size(px(12.0)).child("top")),
                            )
                        })
                        .child(
                            div()
                                .id("hdr-filter")
                                .cursor_pointer()
                                .h(px(32.0))
                                .px(px(11.0))
                                .rounded(px(7.0))
                                .bg(if self.search_open {
                                    p.shade
                                } else {
                                    transparent_black()
                                })
                                .text_color(if self.search_open { p.bright } else { p.muted })
                                .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.search_open = !this.search_open;
                                    if this.search_open {
                                        this.search_input.update(cx, |s, cx| s.focus(window, cx));
                                    } else {
                                        this.search_input.update(cx, |s, cx| s.clean(window, cx));
                                    }
                                    cx.notify();
                                }))
                                .child(lucide(Lucide::Search).size(px(13.0)))
                                .child(div().text_size(px(12.0)).child("filter")),
                        ),
                )
            })
    }

    fn render_shared_filter_bar(
        &self,
        p: BoardPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .px(px(18.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(p.hairline)
            .bg(p.sidebar_bg)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .flex_shrink_0()
            .child(
                div()
                    .flex_1()
                    .cursor_text()
                    .child(Input::new(&self.search_input)),
            )
            .child(
                div()
                    .id("close-filter-bar")
                    .cursor_pointer()
                    .w(px(30.0))
                    .h(px(30.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(p.muted)
                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.search_open = false;
                        this.search_input.update(cx, |s, cx| s.clean(window, cx));
                        cx.notify();
                    }))
                    .child(lucide(Lucide::X).size(px(14.0))),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_message_row(
        &self,
        msg: &FoldedMessage,
        snap: &BoardSnapshot,
        p: BoardPalette,
        reply_count: usize,
        last_reply_at: Option<&str>,
        show_channel: bool,
        in_thread_pane: bool,
        compact_grouped: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let msg_id = msg.msg_id.clone();
        let root_id = msg.re.clone().unwrap_or_else(|| msg.msg_id.clone());
        let actor_label = display_actor(&msg.by_actor, &snap.actors);
        let monogram = actor_monogram(&actor_label);
        let (av_bg, av_fg) = avatar_tint(&actor_label, p.dark);
        let is_selected = !in_thread_pane && self.open_thread.as_deref() == Some(&root_id);
        let row_key = format!("{}-{}", if in_thread_pane { "t" } else { "f" }, msg.msg_id);
        let picker_open = self.react_picker_msg.as_deref() == Some(row_key.as_str());
        let is_editing = self.editing_msg.as_deref() == Some(&msg_id);
        let my_principal = snap.me.principal.as_str();
        let my_handle = snap.me.handle.as_str();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let task_state = effective_task_state(msg, now_ms);
        let attachments = extract_attachments(msg, &snap.attachments);

        let mut react_counts: BTreeMap<String, (usize, bool, Vec<String>)> = BTreeMap::new();
        for (emoji, actors) in &msg.reactions {
            if !actors.is_empty() {
                let mine = actors.iter().any(|a| {
                    a == my_principal
                        || a.starts_with(&format!("{my_principal}+"))
                        || a.eq_ignore_ascii_case(my_handle)
                });
                let mut names = Vec::with_capacity(actors.len());
                for a in actors {
                    let label = if a == my_principal || a.eq_ignore_ascii_case(my_handle) {
                        format!("{my_handle} (you)")
                    } else {
                        display_actor(a, &snap.actors)
                    };
                    if !names.contains(&label) {
                        names.push(label);
                    }
                }
                react_counts.insert(emoji.clone(), (actors.len(), mine, names));
            }
        }

        let group_name = SharedString::from(format!("mg-{row_key}"));
        let row_id = SharedString::from(format!("msg-row-{row_key}"));
        let keep_toolbar_visible = picker_open;
        let show_toolbar = !is_editing
            && (keep_toolbar_visible
                || self.hovered_msg_row.as_deref() == Some(row_key.as_str())
                || self.hovered_msg_toolbar.as_deref() == Some(row_key.as_str()));

        let click_root = root_id.clone();
        let reply_root = root_id.clone();
        let edit_id = msg_id.clone();
        let edit_text = msg.text.clone();
        let copy_text = msg.text.clone();
        let copy_link = format!("tavle://msg/{msg_id}");
        let delete_id = msg_id.clone();
        let can_modify = msg.by_principal.eq_ignore_ascii_case(my_principal);
        let picker_id = row_key.clone();
        let row_hover_key = row_key.clone();
        let tb_hover_key = row_key.clone();

        // Slack / Discord pattern: float the action bar straddling the TOP border edge of the
        // hovered row (`top: -16px`), cleanly above message body text, and paint via `deferred`
        // so it always renders above adjacent rows with zero clipping and zero flicker.
        let quick_emojis: &[&str] = if in_thread_pane {
            &["👍", "✅"]
        } else {
            &QUICK_HOVER_EMOJIS[..3]
        };

        let hover_toolbar = div()
            .id(SharedString::from(format!("htb-{row_key}")))
            .absolute()
            .top(if compact_grouped {
                px(-18.0)
            } else {
                px(-15.0)
            })
            .right(px(14.0))
            .px(px(5.0))
            .py(px(3.0))
            .rounded(px(8.0))
            .bg(p.elevated)
            .border_1()
            .border_color(p.hairline)
            .shadow_md()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    if this.hovered_msg_toolbar.as_deref() != Some(tb_hover_key.as_str()) {
                        this.hovered_msg_toolbar = Some(tb_hover_key.clone());
                        cx.notify();
                    }
                } else if this.hovered_msg_toolbar.as_deref() == Some(tb_hover_key.as_str()) {
                    this.hovered_msg_toolbar = None;
                    cx.notify();
                }
            }))
            .on_click(|_, _, cx| cx.stop_propagation())
            .children(quick_emojis.iter().map(|&em| {
                let mid = msg_id.clone();
                let em_s = em.to_string();
                div()
                    .id(SharedString::from(format!("qem-{row_key}-{em_s}")))
                    .cursor_pointer()
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(p.shade_hover))
                    .text_size(px(13.5))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.trigger_reaction(mid.clone(), em_s.clone(), cx);
                    }))
                    .child(em)
            }))
            .child(
                div()
                    .id(SharedString::from(format!("more-em-{row_key}")))
                    .cursor_pointer()
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(if picker_open { p.bright } else { p.muted })
                    .bg(if picker_open {
                        p.shade
                    } else {
                        transparent_black()
                    })
                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if this.react_picker_msg.as_deref() == Some(&picker_id) {
                            this.react_picker_msg = None;
                        } else {
                            this.react_picker_msg = Some(picker_id.clone());
                        }
                        cx.notify();
                    }))
                    .child(lucide(Lucide::Plus).size(px(13.5))),
            )
            .child(div().w(px(1.0)).h(px(15.0)).mx(px(2.0)).bg(p.hairline))
            .when(!in_thread_pane, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("act-reply-{row_key}")))
                        .cursor_pointer()
                        .w(px(26.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(p.muted)
                        .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_thread_and_focus(reply_root.clone(), window, cx);
                        }))
                        .child(lucide(Lucide::MessageSquare).size(px(13.0))),
                )
            })
            .when(can_modify, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("act-edit-{row_key}")))
                        .cursor_pointer()
                        .w(px(26.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(p.muted)
                        .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.start_editing_message(
                                edit_id.clone(),
                                edit_text.clone(),
                                window,
                                cx,
                            );
                        }))
                        .child(lucide(Lucide::Pencil).size(px(13.0))),
                )
            })
            .child(
                div()
                    .id(SharedString::from(format!("act-link-{row_key}")))
                    .cursor_pointer()
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(p.muted)
                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_link.clone()));
                        this.set_toast("Copied message link", false, cx);
                    }))
                    .child(lucide(Lucide::Link).size(px(13.0))),
            )
            .child(
                div()
                    .id(SharedString::from(format!("act-copy-{row_key}")))
                    .cursor_pointer()
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(p.muted)
                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                        this.set_toast("Copied message text", false, cx);
                    }))
                    .child(lucide(Lucide::Copy).size(px(13.0))),
            )
            .when(can_modify, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("act-del-{row_key}")))
                        .cursor_pointer()
                        .w(px(26.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(p.muted)
                        .hover(|s| s.bg(p.red_soft).text_color(p.red))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.trigger_delete_message(delete_id.clone(), cx);
                        }))
                        .child(lucide(Lucide::Trash).size(px(13.0))),
                )
            });

        // Zero-layout-shift floating emoji picker popover anchored below the hover toolbar.
        let floating_picker = picker_open.then(|| {
            let close_key = row_key.clone();
            div()
                .id(SharedString::from(format!("pick-pop-{close_key}")))
                .absolute()
                .top(px(20.0))
                .right(px(14.0))
                .w(px(228.0))
                .p(px(8.0))
                .rounded(px(10.0))
                .bg(p.elevated)
                .border_1()
                .border_color(p.hairline)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .px(px(4.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.faint)
                                .child("REACTIONS"),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("pick-close-{close_key}")))
                                .cursor_pointer()
                                .w(px(20.0))
                                .h(px(20.0))
                                .rounded(px(4.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(p.muted)
                                .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.react_picker_msg = None;
                                    cx.notify();
                                }))
                                .child(lucide(Lucide::X).size(px(11.5))),
                        ),
                )
                .child(div().flex().flex_row().flex_wrap().gap(px(3.0)).children(
                    REACTION_PALETTE.iter().map(|&em| {
                        let mid = msg_id.clone();
                        let em_s = em.to_string();
                        div()
                            .id(SharedString::from(format!("pick-{row_key}-{em_s}")))
                            .cursor_pointer()
                            .w(px(32.0))
                            .h(px(32.0))
                            .rounded(px(7.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(p.shade_hover))
                            .text_size(px(16.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.trigger_reaction(mid.clone(), em_s.clone(), cx);
                            }))
                            .child(em)
                    }),
                ))
        });

        div()
            .id(row_id)
            .group(group_name.clone())
            .relative()
            .w_full()
            .min_w_0()
            .pl(if in_thread_pane { px(16.0) } else { px(18.0) })
            .pr(if in_thread_pane { px(16.0) } else { px(18.0) })
            .pt(if compact_grouped { px(4.0) } else { px(11.0) })
            .pb(if compact_grouped { px(4.0) } else { px(10.0) })
            .bg(if is_selected {
                p.shade
            } else {
                transparent_black()
            })
            .hover(|s| s.bg(p.shade))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    if this.hovered_msg_row.as_deref() != Some(row_hover_key.as_str()) {
                        this.hovered_msg_row = Some(row_hover_key.clone());
                        cx.notify();
                    }
                } else if this.hovered_msg_row.as_deref() == Some(row_hover_key.as_str()) {
                    this.hovered_msg_row = None;
                    cx.notify();
                }
            }))
            .when(!in_thread_pane && !is_editing, |el| {
                el.cursor_pointer().on_click(cx.listener(
                    move |this, event: &ClickEvent, window, cx| {
                        // Do not hijack inline #channel / @mention / message link clicks
                        if this
                            .last_link_click_at
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
                        {
                            return;
                        }
                        // Do not hijack drag-to-select or double-click word selection in message text
                        if gpui_kit::base::TextSelection::has_selection(window, cx) {
                            return;
                        }
                        if let ClickEvent::Mouse(m) = event
                            && (m.down.click_count >= 2
                                || (m.down.position - m.up.position).magnitude() > 4.0)
                        {
                            return;
                        }
                        this.react_picker_msg = None;
                        this.open_thread = Some(click_root.clone());
                        this.request_thread_scroll_to_bottom();
                        cx.notify();
                    },
                ))
            })
            .flex()
            .flex_row()
            .items_start()
            .gap(px(12.0))
            .child(if compact_grouped {
                div()
                    .w(px(30.0))
                    .pt(px(3.0))
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .child(
                        div()
                            .invisible()
                            .group_hover(group_name.clone(), |s| s.visible())
                            .text_size(px(10.0))
                            .text_color(p.faint)
                            .child(short_clock_time(&msg.created_at)),
                    )
            } else {
                div()
                    .w(px(30.0))
                    .h(px(30.0))
                    .mt(px(1.0))
                    .rounded(px(7.0))
                    .bg(av_bg)
                    .text_color(av_fg)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::BOLD)
                    .flex_shrink_0()
                    .child(monogram)
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .w_full()
                    .overflow_x_hidden()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .when(!compact_grouped, |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_baseline()
                                .flex_wrap()
                                .gap(px(7.0))
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.bright)
                                        .child(actor_label),
                                )
                                .when(msg.by_profile.is_some(), |h| {
                                    h.child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(1.5))
                                            .rounded(px(4.0))
                                            .bg(p.blue_soft)
                                            .text_color(p.blue)
                                            .text_size(px(9.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child("AGENT"),
                                    )
                                })
                                .when(show_channel, |h| {
                                    let ch = msg.channel.clone();
                                    h.child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "mch-{}-{}",
                                                msg.msg_id, ch
                                            )))
                                            .cursor_pointer()
                                            .text_size(px(11.5))
                                            .text_color(p.muted)
                                            .hover(|s| s.text_color(p.bright))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.set_view(ActiveView::Channel(ch.clone()), cx);
                                            }))
                                            .child(format!("#{}", msg.channel)),
                                    )
                                })
                                .when_some(task_state, |h, st| {
                                    let (bg, fg) = task_badge_colors(&st, p);
                                    h.child(
                                        div()
                                            .px(px(7.0))
                                            .py(px(1.5))
                                            .rounded(px(99.0))
                                            .bg(bg)
                                            .text_color(fg)
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(format!("task · {st}")),
                                    )
                                })
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(p.faint)
                                        .child(relative_time(&msg.created_at)),
                                )
                                .when(msg.edited_at.is_some(), |h| {
                                    h.child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(p.faint)
                                            .child("(edited)"),
                                    )
                                }),
                        )
                    })
                    .child(if is_editing {
                        div()
                            .id(SharedString::from(format!("edit-wrap-{row_key}")))
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .my(px(4.0))
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(div().cursor_text().child(Input::new(&self.edit_msg_input)))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        Button::new("save-edit-btn")
                                            .primary()
                                            .h(px(30.0))
                                            .px(px(14.0))
                                            .cursor_pointer()
                                            .label("Save (Enter)")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_edit_message(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("cancel-edit-btn")
                                            .ghost()
                                            .h(px(30.0))
                                            .px(px(12.0))
                                            .cursor_pointer()
                                            .label("Cancel (Esc)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.editing_msg = None;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .into_any_element()
                    } else {
                        let tv_id = SharedString::from(format!("tv-{row_key}"));
                        let weak_app = cx.entity().downgrade();
                        render_rich_text(tv_id, &msg.text, p, false, move |url, _, window, cx| {
                            let url_s = url.to_string();
                            let _ = weak_app.update(cx, |app, cx| {
                                app.handle_tavle_link(&url_s, window, cx);
                            });
                        })
                    })
                    .when(msg.labels.keys().any(|k| !k.starts_with("board.")), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(6.0))
                                .mt(px(3.0))
                                .children(
                                    msg.labels
                                        .iter()
                                        .filter(|(k, _)| !k.starts_with("board."))
                                        .map(|(k, v)| {
                                            let mid = msg_id.clone();
                                            let key_rm = k.clone();
                                            div()
                                                .id(SharedString::from(format!(
                                                    "lbl-{row_key}-{k}"
                                                )))
                                                .cursor_pointer()
                                                .px(px(8.0))
                                                .py(px(3.0))
                                                .rounded(px(5.0))
                                                .bg(p.shade)
                                                .border_1()
                                                .border_color(p.hairline)
                                                .hover(|s| s.border_color(p.muted))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(4.0))
                                                .text_size(px(11.0))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.trigger_remove_label(
                                                        mid.clone(),
                                                        key_rm.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child(
                                                    div()
                                                        .text_color(p.muted)
                                                        .child(format!("{k}=")),
                                                )
                                                .child(div().text_color(p.bright).child(v.clone()))
                                                .child(
                                                    lucide(Lucide::X)
                                                        .size(px(10.0))
                                                        .text_color(p.faint),
                                                )
                                        }),
                                ),
                        )
                    })
                    .when(!attachments.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(6.0))
                                .mt(px(3.0))
                                .children(attachments.into_iter().map(
                                    |(att_id, att_name, size)| {
                                        let dl_id = att_id.clone();
                                        let dl_name = att_name.clone();
                                        div()
                                            .id(SharedString::from(format!(
                                                "att-{row_key}-{att_id}"
                                            )))
                                            .cursor_pointer()
                                            .px(px(11.0))
                                            .py(px(6.0))
                                            .rounded(px(7.0))
                                            .bg(p.elevated)
                                            .border_1()
                                            .border_color(p.hairline)
                                            .hover(|s| s.bg(p.shade_hover).border_color(p.muted))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(7.0))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.trigger_download_attachment(
                                                    dl_id.clone(),
                                                    dl_name.clone(),
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                lucide(Lucide::FileText)
                                                    .size(px(13.5))
                                                    .text_color(p.muted),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.bright)
                                                    .child(att_name),
                                            )
                                            .when(size > 0, |e| {
                                                e.child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .text_color(p.faint)
                                                        .child(format_bytes(size)),
                                                )
                                            })
                                            .child(
                                                lucide(Lucide::Download)
                                                    .size(px(12.0))
                                                    .text_color(p.muted),
                                            )
                                    },
                                )),
                        )
                    })
                    .when(!react_counts.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .mt(px(4.0))
                                .children(react_counts.into_iter().map(
                                    |(emoji, (count, mine, names))| {
                                        let mid = msg_id.clone();
                                        let em_toggle = emoji.clone();
                                        let glyph = display_emoji(&emoji);
                                        let glyph_tip = glyph.clone();
                                        let rx_key = format!("{row_key}:{emoji}");
                                        let rx_hover_key = rx_key.clone();
                                        let is_rx_hovered = self.hovered_reaction.as_deref()
                                            == Some(rx_key.as_str());
                                        let reactors_text = names.join(", ");
                                        div()
                                            .relative()
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "rx-{row_key}-{emoji}"
                                                    )))
                                                    .cursor_pointer()
                                                    .h(px(27.0))
                                                    .px(px(9.0))
                                                    .rounded(px(99.0))
                                                    .bg(if mine { p.blue_soft } else { p.shade })
                                                    .border_1()
                                                    .border_color(if mine {
                                                        p.blue
                                                    } else {
                                                        p.hairline
                                                    })
                                                    .hover(|s| s.bg(p.shade_hover))
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.0))
                                                    .on_hover(cx.listener(
                                                        move |this, hovered: &bool, _, cx| {
                                                            if *hovered {
                                                                if this.hovered_reaction.as_deref()
                                                                    != Some(rx_hover_key.as_str())
                                                                {
                                                                    this.hovered_reaction =
                                                                        Some(rx_hover_key.clone());
                                                                    cx.notify();
                                                                }
                                                            } else if this
                                                                .hovered_reaction
                                                                .as_deref()
                                                                == Some(rx_hover_key.as_str())
                                                            {
                                                                this.hovered_reaction = None;
                                                                cx.notify();
                                                            }
                                                        },
                                                    ))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.trigger_reaction(
                                                            mid.clone(),
                                                            em_toggle.clone(),
                                                            cx,
                                                        );
                                                    }))
                                                    .child(div().text_size(px(13.5)).child(glyph))
                                                    .child(
                                                        div()
                                                            .text_size(px(11.0))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(if mine {
                                                                p.blue
                                                            } else {
                                                                p.dim
                                                            })
                                                            .child(count.to_string()),
                                                    ),
                                            )
                                            .when(is_rx_hovered, |wrap| {
                                                wrap.child(
                                                    deferred(
                                                        div()
                                                            .absolute()
                                                            .bottom(px(33.0))
                                                            .left_0()
                                                            .occlude()
                                                            .px(px(10.0))
                                                            .py(px(6.0))
                                                            .rounded(px(8.0))
                                                            .bg(p.elevated)
                                                            .border_1()
                                                            .border_color(p.hairline)
                                                            .shadow_md()
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .gap(px(6.0))
                                                            .whitespace_nowrap()
                                                            .child(
                                                                div()
                                                                    .text_size(px(13.0))
                                                                    .child(glyph_tip),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(11.5))
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .text_color(p.bright)
                                                                    .child(reactors_text),
                                                            ),
                                                    )
                                                    .with_priority(3),
                                                )
                                            })
                                    },
                                )),
                        )
                    })
                    .when(!in_thread_pane && reply_count > 0, |el| {
                        let open_id = root_id.clone();
                        let reply_word = if reply_count == 1 { "reply" } else { "replies" };
                        let tail = last_reply_at
                            .map(|t| format!(" · last {}", relative_time(t)))
                            .unwrap_or_default();
                        el.child(
                            div()
                                .id(SharedString::from(format!("thr-pill-{open_id}")))
                                .mt(px(4.0))
                                .cursor_pointer()
                                .px(px(10.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .hover(|s| s.bg(p.elevated))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.open_thread_and_focus(open_id.clone(), window, cx);
                                }))
                                .child(
                                    lucide(Lucide::CornerUpLeft)
                                        .size(px(12.5))
                                        .text_color(p.blue),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.blue)
                                        .child(format!("{reply_count} {reply_word}")),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(p.faint)
                                        .child(format!("{tail} · open thread →")),
                                ),
                        )
                    }),
            )
            .when(show_toolbar, |el| {
                el.child(deferred(hover_toolbar).with_priority(1))
            })
            .when_some(floating_picker, |el, picker| {
                el.child(deferred(picker).with_priority(2))
            })
            .into_any_element()
    }

    fn render_feed_view(&self, p: BoardPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dm_view = matches!(self.view, ActiveView::DirectMessage(_));
        let dm_summary = match &self.view {
            ActiveView::DirectMessage(dm_id) => self
                .snapshot
                .as_ref()
                .and_then(|s| s.direct_messages.iter().find(|d| d.board_id == *dm_id))
                .cloned(),
            _ => None,
        };
        let Some(snap) = self.active_feed_snapshot() else {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(p.muted)
                .child(if is_dm_view {
                    "Opening end-to-end encrypted direct message..."
                } else {
                    "Connecting to Tavle engine..."
                })
                .into_any_element();
        };

        let query = if self.search_open {
            self.search_input
                .read(cx)
                .value()
                .trim()
                .to_ascii_lowercase()
        } else {
            String::new()
        };

        let mut reply_counts: HashMap<&str, usize> = HashMap::new();
        let mut last_reply_at: HashMap<&str, &str> = HashMap::new();
        for m in &snap.messages {
            if !m.deleted
                && let Some(pid) = m.re.as_deref()
            {
                *reply_counts.entry(pid).or_insert(0) += 1;
                last_reply_at.insert(pid, m.created_at.as_str());
            }
        }

        let show_channel = matches!(self.view, ActiveView::Activity);
        let filter_channel = match &self.view {
            ActiveView::Channel(ch) => Some(ch.as_str()),
            _ => None,
        };

        let mut roots: Vec<&FoldedMessage> = snap
            .messages
            .iter()
            .filter(|m| !m.deleted && m.re.is_none() && m.task.is_none())
            .filter(|m| filter_channel.map(|ch| m.channel == ch).unwrap_or(true))
            .filter(|m| {
                if query.is_empty() {
                    return true;
                }
                let actor = display_actor(&m.by_actor, &snap.actors);
                m.text.to_ascii_lowercase().contains(&query)
                    || m.channel.to_ascii_lowercase().contains(&query)
                    || actor.to_ascii_lowercase().contains(&query)
                    || m.labels.iter().any(|(k, v)| {
                        k.to_ascii_lowercase().contains(&query)
                            || v.to_ascii_lowercase().contains(&query)
                    })
            })
            .collect();

        roots.sort_by(|a, b| a.created_at.cmp(&b.created_at));

        let mut feed_elements: Vec<AnyElement> = Vec::new();
        let mut last_day: Option<String> = None;
        let mut prev_msg: Option<&FoldedMessage> = None;

        for m in roots {
            let day = day_divider_label(&m.created_at);
            if last_day.as_deref() != Some(day.as_str()) {
                feed_elements.push(
                    div()
                        .px(px(18.0))
                        .py(px(10.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(div().flex_1().h(px(1.0)).bg(p.hairline))
                        .child(
                            div()
                                .px(px(8.0))
                                .py(px(2.0))
                                .rounded(px(99.0))
                                .border_1()
                                .border_color(p.hairline)
                                .bg(p.bg)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.muted)
                                .child(day.clone()),
                        )
                        .child(div().flex_1().h(px(1.0)).bg(p.hairline))
                        .into_any_element(),
                );
                last_day = Some(day);
                prev_msg = None;
            }

            let compact_grouped = prev_msg.is_some_and(|prev| {
                prev.by_actor == m.by_actor
                    && prev.channel == m.channel
                    && m.task.is_none()
                    && prev.task.is_none()
                    && within_seconds(&prev.created_at, &m.created_at, 300)
            });

            let rc = reply_counts.get(m.msg_id.as_str()).copied().unwrap_or(0);
            let lra = last_reply_at.get(m.msg_id.as_str()).copied();
            feed_elements.push(self.render_message_row(
                m,
                snap,
                p,
                rc,
                lra,
                show_channel,
                false,
                compact_grouped,
                cx,
            ));
            prev_msg = Some(m);
        }

        let target_ch = self.current_composer_channel();
        let show_composer = !matches!(self.view, ActiveView::Activity);
        let feed_dist_from_bottom = self.feed_scroll.max_offset().y + self.feed_scroll.offset().y;
        let show_jump_bottom =
            self.feed_scroll.max_offset().y > px(40.0) && feed_dist_from_bottom > px(80.0);

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .relative()
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .child(
                        div()
                            .id("feed-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.feed_scroll)
                            .pt(px(22.0))
                            .pb(px(16.0))
                            .pr(px(14.0))
                            .flex()
                            .flex_col()
                            .when(feed_elements.is_empty(), |el| {
                                if query.is_empty() && matches!(self.view, ActiveView::Activity) {
                                    return el.child(self.render_welcome(p,cx));
                                }
                                el.child(
                                    div()
                                        .py(px(56.0))
                                        .px(px(24.0))
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(tavle_logo().size(px(32.0)).text_color(p.faint))
                                        .child(div().text_size(px(13.0)).text_color(p.muted).child(
                                            if !query.is_empty() {
                                                format!("No messages matching \"{query}\"")
                                            } else if let Some(ref dm) = dm_summary {
                                                format!(
                                                    "Private end-to-end encrypted DM with {} ({}) — only visible here",
                                                    dm.label, dm.subtitle
                                                )
                                            } else if !show_composer {
                                                "No activity yet — select a channel to start a conversation"
                                                    .to_string()
                                            } else {
                                                format!("No messages in #{target_ch} yet — say hello below")
                                            },
                                        )),
                                )
                            })
                            .children(feed_elements),
                    )
                    .vertical_scrollbar(&self.feed_scroll)
                    .when(show_jump_bottom, |el| {
                        el.child(
                            div()
                                .id("feed-jump-latest")
                                .occlude()
                                .cursor_pointer()
                                .absolute()
                                .bottom(px(12.0))
                                .right(px(20.0))
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(99.0))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.hairline)
                                .shadow_md()
                                .hover(|s| s.bg(p.shade_hover).border_color(p.muted))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.bright)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.feed_scroll.scroll_to_bottom();
                                    cx.notify();
                                }))
                                .child(lucide(Lucide::ArrowDown).size(px(12.5)))
                                .child("Jump to latest"),
                        )
                    }),
            )
            .when(show_composer, |feed| {
                feed.child(
                    div()
                        .px(px(18.0))
                        .pb(px(16.0))
                        .pt(px(8.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .when_some(
                            self.render_mention_popup(MentionTarget::Composer, p, cx),
                            |el, popup| el.child(popup),
                        )
                        .child(
                            div()
                                .rounded(px(12.0))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.hairline)
                                .p(px(14.0))
                                .flex()
                                .flex_col()
                                .gap(px(10.0))
                                .when(!self.staged_composer_files.is_empty(), |el| {
                                    el.child(div().flex().flex_row().flex_wrap().gap(px(6.0)).children(
                                        self.staged_composer_files.iter().enumerate().map(
                                            |(idx, path)| {
                                                let name = path
                                                    .file_name()
                                                    .and_then(|n| n.to_str())
                                                    .unwrap_or("file")
                                                    .to_string();
                                                div()
                                                    .id(SharedString::from(format!("staged-c-{idx}")))
                                                    .cursor_pointer()
                                                    .px(px(10.0))
                                                    .py(px(5.0))
                                                    .rounded(px(6.0))
                                                    .bg(p.shade)
                                                    .border_1()
                                                    .border_color(p.hairline)
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .text_size(px(11.5))
                                                    .text_color(p.bright)
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if idx < this.staged_composer_files.len() {
                                                            this.staged_composer_files.remove(idx);
                                                            cx.notify();
                                                        }
                                                    }))
                                                    .child(
                                                        lucide(Lucide::Paperclip)
                                                            .size(px(11.5))
                                                            .text_color(p.muted),
                                                    )
                                                    .child(name)
                                                    .child(
                                                        lucide(Lucide::X)
                                                            .size(px(10.5))
                                                            .text_color(p.faint),
                                                    )
                                            },
                                        ),
                                    ))
                                })
                                .child(
                                    div().cursor_text().child(
                                        Textarea::new(&self.composer_input)
                                            .px(px(12.0))
                                            .py(px(10.0)),
                                    ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(10.0))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(
                                                    div()
                                                        .id("cmp-attach")
                                                        .cursor_pointer()
                                                        .h(px(30.0))
                                                        .px(px(10.0))
                                                        .rounded(px(7.0))
                                                        .text_color(p.muted)
                                                        .hover(|s| {
                                                            s.bg(p.shade_hover).text_color(p.bright)
                                                        })
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap(px(6.0))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.pick_attachments(false, cx);
                                                        }))
                                                        .child(lucide(Lucide::Paperclip).size(px(13.5)))
                                                        .child(
                                                            div().text_size(px(11.5)).child("attach"),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(10.0))
                                                .when(is_dm_view, |el| {
                                                    el.child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .gap(px(4.0))
                                                            .text_size(px(11.0))
                                                            .text_color(p.green)
                                                            .child(lucide(Lucide::Lock).size(px(11.0)))
                                                            .child("E2EE"),
                                                    )
                                                })
                                                .child(
                                                    Button::new("composer-send")
                                                        .primary()
                                                        .h(px(32.0))
                                                        .px(px(16.0))
                                                        .cursor_pointer()
                                                        .label("Send")
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.submit_composer(window, cx);
                                                            },
                                                        )),
                                                ),
                                        ),
                                ),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_tasks_view(&self, p: BoardPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(snap) = &self.snapshot else {
            return div().flex_1().into_any_element();
        };
        let query = if self.search_open {
            self.search_input
                .read(cx)
                .value()
                .trim()
                .to_ascii_lowercase()
        } else {
            String::new()
        };
        let now_ms = chrono::Utc::now().timestamp_millis();

        let all_tasks: Vec<(&FoldedMessage, String)> = snap
            .messages
            .iter()
            .filter(|m| !m.deleted)
            .filter(|m| {
                self.task_channel_filter
                    .as_deref()
                    .is_none_or(|ch| m.channel == ch)
            })
            .filter_map(|m| effective_task_state(m, now_ms).map(|st| (m, st)))
            .collect();

        let channel_choices: Vec<String> = {
            let mut set = std::collections::BTreeSet::<String>::new();
            for ch in &snap.channels {
                set.insert(ch.path.clone());
            }
            for m in &snap.messages {
                if !m.deleted && m.task.is_some() {
                    set.insert(m.channel.clone());
                }
            }
            set.into_iter().collect()
        };
        let active_ch_filter = self.task_channel_filter.clone();
        let quick_task_btn_label = match &active_ch_filter {
            Some(ch) => format!("Add to #{ch}"),
            None => "Add task".to_string(),
        };

        let tasks: Vec<(FoldedMessage, String)> = all_tasks
            .iter()
            .filter(|(_, st)| self.task_tab.matches(st))
            .filter(|(m, st)| {
                let assigned = m
                    .task
                    .as_ref()
                    .and_then(|t| t.assigned_for.as_deref())
                    .unwrap_or("");
                query.is_empty()
                    || m.text.to_ascii_lowercase().contains(&query)
                    || m.channel.to_ascii_lowercase().contains(&query)
                    || st.to_ascii_lowercase().contains(&query)
                    || assigned.to_ascii_lowercase().contains(&query)
            })
            .map(|(m, st)| ((*m).clone(), st.clone()))
            .collect();

        let show_tasks_top = -self.tasks_scroll.offset().y > px(80.0);

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(18.0))
                    .border_b_1()
                    .border_color(p.hairline)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .children(TaskTab::ALL.into_iter().map(|tab| {
                        let active = self.task_tab == tab;
                        let count = all_tasks.iter().filter(|(_, st)| tab.matches(st)).count();
                        div()
                            .id(SharedString::from(format!("task-tab-{}", tab.label())))
                            .cursor_pointer()
                            .px(px(10.0))
                            .py(px(10.0))
                            .border_b_2()
                            .border_color(if active {
                                p.bright
                            } else {
                                transparent_black()
                            })
                            .text_color(if active { p.bright } else { p.muted })
                            .hover(|s| s.text_color(p.bright))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.task_tab = tab;
                                this.tasks_scroll.set_offset(point(px(0.0), px(0.0)));
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .child(tab.label()),
                            )
                            .when(count > 0, |el| {
                                el.child(
                                    div()
                                        .px(px(5.0))
                                        .rounded(px(99.0))
                                        .bg(p.shade)
                                        .text_size(px(10.0))
                                        .text_color(p.muted)
                                        .child(count.to_string()),
                                )
                            })
                    })),
            )
            .when(!channel_choices.is_empty(), |el| {
                el.child(
                    div()
                        .px(px(18.0))
                        .py(px(7.0))
                        .border_b_1()
                        .border_color(p.hairline)
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_wrap()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id("task-ch-all")
                                .cursor_pointer()
                                .px(px(8.0))
                                .py(px(2.5))
                                .rounded(px(99.0))
                                .bg(if active_ch_filter.is_none() {
                                    p.accent
                                } else {
                                    p.shade
                                })
                                .text_color(if active_ch_filter.is_none() {
                                    p.label_on_accent
                                } else {
                                    p.muted
                                })
                                .text_size(px(11.0))
                                .font_weight(if active_ch_filter.is_none() {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.task_channel_filter = None;
                                    this.tasks_scroll.set_offset(point(px(0.0), px(0.0)));
                                    cx.notify();
                                }))
                                .child("all channels"),
                        )
                        .children(channel_choices.into_iter().map(|ch_name| {
                            let is_active = active_ch_filter.as_deref() == Some(ch_name.as_str());
                            let ch_click = ch_name.clone();
                            div()
                                .id(SharedString::from(format!("task-ch-{ch_name}")))
                                .cursor_pointer()
                                .px(px(8.0))
                                .py(px(2.5))
                                .rounded(px(99.0))
                                .bg(if is_active { p.accent } else { p.shade })
                                .text_color(if is_active {
                                    p.label_on_accent
                                } else {
                                    p.muted
                                })
                                .hover(|s| {
                                    if is_active {
                                        s
                                    } else {
                                        s.bg(p.shade_hover).text_color(p.bright)
                                    }
                                })
                                .text_size(px(11.0))
                                .font_weight(if is_active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.task_channel_filter = Some(ch_click.clone());
                                    this.tasks_scroll.set_offset(point(px(0.0), px(0.0)));
                                    cx.notify();
                                }))
                                .child(format!("#{ch_name}"))
                        })),
                )
            })
            .child(
                div()
                    .px(px(18.0))
                    .py(px(12.0))
                    .border_b_1()
                    .border_color(p.hairline)
                    .bg(p.sidebar_bg)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_1()
                            .cursor_text()
                            .child(Input::new(&self.task_text_input)),
                    )
                    .child(
                        Button::new("quick-create-task")
                            .primary()
                            .h(px(34.0))
                            .px(px(16.0))
                            .cursor_pointer()
                            .label(quick_task_btn_label)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_quick_task(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .child(
                        div()
                            .id("tasks-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.tasks_scroll)
                            .pr(px(14.0))
                            .py(px(6.0))
                            .flex()
                            .flex_col()
                            .when(tasks.is_empty(), |el| {
                                el.child(
                                    div()
                                        .py(px(48.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(13.0))
                                        .text_color(p.muted)
                                        .child(if !query.is_empty() {
                                            format!("No tasks matching \"{query}\"")
                                        } else {
                                            "No tasks in this tab".to_string()
                                        }),
                                )
                            })
                            .children(tasks.into_iter().map(|(m, state)| {
                                let tid = m.msg_id.clone();
                                let tid_toggle = m.msg_id.clone();
                                let tid_claim = m.msg_id.clone();
                                let tid_done = m.msg_id.clone();
                                let tid_release = m.msg_id.clone();
                                let tid_cancel = m.msg_id.clone();
                                let tid_unblock = m.msg_id.clone();
                                let tid_reopen = m.msg_id.clone();
                                let toggle_action: Option<&'static str> = match state.as_str() {
                                    "ready" => Some("complete_direct"),
                                    "claimed" => Some("complete"),
                                    "completed" | "canceled" | "failed" => Some("reopen"),
                                    _ => None,
                                };
                                let selected = self.open_thread.as_deref() == Some(tid.as_str());
                                let (st_bg, st_fg) = task_badge_colors(&state, p);
                                let icon = task_state_icon(&state);
                                let assigned_for = m
                                    .task
                                    .as_ref()
                                    .and_then(|t| t.assigned_for.clone());
                                let task_result = m
                                    .task
                                    .as_ref()
                                    .and_then(|t| t.result.clone());
                                let claimed_by = m
                                    .task
                                    .as_ref()
                                    .and_then(|t| t.claim.as_ref())
                                    .map(|c| display_actor(&c.actor, &snap.actors));
                                let needs_len = m.task.as_ref().map(|t| t.needs.len()).unwrap_or(0);

                                div()
                                    .id(SharedString::from(format!("trow-{}", m.msg_id)))
                                    .cursor_pointer()
                                    .px(px(18.0))
                                    .py(px(11.0))
                                    .border_b_1()
                                    .border_color(p.hairline)
                                    .bg(if selected {
                                        p.shade
                                    } else {
                                        transparent_black()
                                    })
                                    .hover(|s| s.bg(p.shade))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_thread = Some(tid.clone());
                                        this.request_thread_scroll_to_bottom();
                                        cx.notify();
                                    }))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_row()
                                            .items_start()
                                            .gap(px(10.0))
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "tchk-{}",
                                                        m.msg_id
                                                    )))
                                                    .cursor_pointer()
                                                    .w(px(24.0))
                                                    .h(px(24.0))
                                                    .rounded(px(6.0))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .hover(|s| s.bg(p.shade_hover))
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            if let Some(act) = toggle_action {
                                                                this.trigger_task_action(
                                                                    tid_toggle.clone(),
                                                                    act,
                                                                    None,
                                                                    cx,
                                                                );
                                                            }
                                                        },
                                                    ))
                                                    .child(
                                                        lucide(icon)
                                                            .size(px(15.5))
                                                            .text_color(st_fg),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(4.0))
                                                    .child(
                                                        div()
                                                            .text_size(px(13.0))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(if state == "completed" {
                                                                p.muted
                                                            } else {
                                                                p.bright
                                                            })
                                                            .child(m.text.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .flex_wrap()
                                                            .items_center()
                                                            .gap(px(8.0))
                                                            .child(
                                                                div()
                                                                    .px(px(6.0))
                                                                    .py(px(1.0))
                                                                    .rounded(px(99.0))
                                                                    .bg(st_bg)
                                                                    .text_color(st_fg)
                                                                    .text_size(px(10.0))
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .child(state.clone()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(11.0))
                                                                    .text_color(p.muted)
                                                                    .child(format!(
                                                                        "#{}",
                                                                        m.channel
                                                                    )),
                                                            )
                                                            .when_some(assigned_for, |el, who| {
                                                                el.child(
                                                                    div()
                                                                        .px(px(6.0))
                                                                        .py(px(1.0))
                                                                        .rounded(px(99.0))
                                                                        .bg(p.blue_soft)
                                                                        .text_color(p.blue)
                                                                        .text_size(px(10.0))
                                                                        .font_weight(
                                                                            FontWeight::MEDIUM,
                                                                        )
                                                                        .child(format!(
                                                                            "→ @{who}"
                                                                        )),
                                                                )
                                                            })
                                                            .when_some(claimed_by, |el, by| {
                                                                el.child(
                                                                    div()
                                                                        .text_size(px(11.0))
                                                                        .text_color(p.dim)
                                                                        .child(format!(
                                                                            "claimed by {by}"
                                                                        )),
                                                                )
                                                            })
                                                            .when(needs_len > 0, |el| {
                                                                el.child(
                                                                    div()
                                                                        .text_size(px(10.5))
                                                                        .text_color(p.faint)
                                                                        .child(format!(
                                                                            "needs {needs_len} dep(s)"
                                                                        )),
                                                                )
                                                            })
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.5))
                                                                    .text_color(p.faint)
                                                                    .child(relative_time(
                                                                        &m.created_at,
                                                                    )),
                                                            ),
                                                    )
                                                    .when_some(task_result, |col, res| {
                                                        col.child(
                                                            div()
                                                                .text_size(px(11.0))
                                                                .text_color(p.green)
                                                                .truncate()
                                                                .child(format!("✓ {res}")),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .flex_shrink_0()
                                            .when(state == "ready", |el| {
                                                el.child(
                                                    Button::new(SharedString::from(format!(
                                                        "tclaim-{}",
                                                        m.msg_id
                                                    )))
                                                    .h(px(30.0))
                                                    .px(px(11.0))
                                                    .cursor_pointer()
                                                    .label("Claim")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.trigger_task_action(
                                                                tid_claim.clone(),
                                                                "claim",
                                                                None,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "tdone-r-{}",
                                                        m.msg_id
                                                    )))
                                                    .primary()
                                                    .h(px(30.0))
                                                    .px(px(11.0))
                                                    .cursor_pointer()
                                                    .label("Done")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.trigger_task_action(
                                                                tid_done.clone(),
                                                                "complete_direct",
                                                                None,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "tcancel-r-{}",
                                                        m.msg_id
                                                    )))
                                                    .ghost()
                                                    .h(px(30.0))
                                                    .px(px(9.0))
                                                    .cursor_pointer()
                                                    .label("Cancel")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.trigger_task_action(
                                                                tid_cancel.clone(),
                                                                "cancel",
                                                                None,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                            })
                                            .when(state == "claimed", |el| {
                                                let tid_c2 = m.msg_id.clone();
                                                el.child(
                                                    Button::new(SharedString::from(format!(
                                                        "tdone-{}",
                                                        m.msg_id
                                                    )))
                                                    .primary()
                                                    .h(px(30.0))
                                                    .px(px(12.0))
                                                    .cursor_pointer()
                                                    .label("Complete")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.trigger_task_action(
                                                                tid_c2.clone(),
                                                                "complete",
                                                                None,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "trel-{}",
                                                        m.msg_id
                                                    )))
                                                    .ghost()
                                                    .h(px(30.0))
                                                    .px(px(10.0))
                                                    .cursor_pointer()
                                                    .label("Release")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.trigger_task_action(
                                                                tid_release.clone(),
                                                                "release",
                                                                None,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                            })
                                            .when(state == "blocked", |el| {
                                                el.child(
                                                    Button::new(SharedString::from(format!(
                                                        "tunblk-{}",
                                                        m.msg_id
                                                    )))
                                                    .h(px(30.0))
                                                    .px(px(11.0))
                                                    .cursor_pointer()
                                                    .label("Unblock")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.trigger_task_action(
                                                                tid_unblock.clone(),
                                                                "unblock",
                                                                None,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                            })
                                            .when(
                                                matches!(
                                                    state.as_str(),
                                                    "completed" | "canceled" | "failed"
                                                ),
                                                |el| {
                                                    el.child(
                                                        Button::new(SharedString::from(format!(
                                                            "treopen-{}",
                                                            m.msg_id
                                                        )))
                                                        .ghost()
                                                        .h(px(30.0))
                                                        .px(px(11.0))
                                                        .cursor_pointer()
                                                        .label("Reopen")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.trigger_task_action(
                                                                    tid_reopen.clone(),
                                                                    "reopen",
                                                                    None,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                },
                                            ),
                                    )
                            })),
                    )
                    .vertical_scrollbar(&self.tasks_scroll)
                    .when(show_tasks_top, |el| {
                        el.child(
                            div()
                                .id("tasks-back-top")
                                .occlude()
                                .cursor_pointer()
                                .absolute()
                                .bottom(px(12.0))
                                .right(px(20.0))
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(99.0))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.hairline)
                                .shadow_md()
                                .hover(|s| s.bg(p.shade_hover).border_color(p.muted))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.bright)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.tasks_scroll.set_offset(point(px(0.0), px(0.0)));
                                    cx.notify();
                                }))
                                .child(lucide(Lucide::ArrowUp).size(px(12.5)))
                                .child("Back to top"),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_inbox_view(&self, p: BoardPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(snap) = &self.snapshot else {
            return div().flex_1().into_any_element();
        };
        let query = if self.search_open {
            self.search_input
                .read(cx)
                .value()
                .trim()
                .to_ascii_lowercase()
        } else {
            String::new()
        };
        let total_count = snap.inbox.len();
        let unread_count = snap.inbox.iter().filter(|i| i.unread).count();

        let items: Vec<_> = snap
            .inbox
            .iter()
            .filter(|i| match self.inbox_tab {
                InboxTab::Unread => i.unread,
                InboxTab::All => true,
            })
            .filter(|i| {
                query.is_empty()
                    || i.latest_text.to_ascii_lowercase().contains(&query)
                    || i.latest_by.to_ascii_lowercase().contains(&query)
                    || i.channel.to_ascii_lowercase().contains(&query)
                    || i.reason.to_ascii_lowercase().contains(&query)
            })
            .cloned()
            .collect();

        let show_inbox_top = -self.inbox_scroll.offset().y > px(80.0);

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(18.0))
                    .border_b_1()
                    .border_color(p.hairline)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .children(InboxTab::ALL.into_iter().map(|tab| {
                                let active = self.inbox_tab == tab;
                                let count = match tab {
                                    InboxTab::Unread => unread_count,
                                    InboxTab::All => total_count,
                                };
                                div()
                                    .id(SharedString::from(format!("inbox-tab-{}", tab.label())))
                                    .cursor_pointer()
                                    .px(px(10.0))
                                    .py(px(10.0))
                                    .border_b_2()
                                    .border_color(if active {
                                        p.bright
                                    } else {
                                        transparent_black()
                                    })
                                    .text_color(if active { p.bright } else { p.muted })
                                    .hover(|s| s.text_color(p.bright))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.inbox_tab = tab;
                                        this.inbox_scroll.set_offset(point(px(0.0), px(0.0)));
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(if active {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .child(tab.label()),
                                    )
                                    .when(count > 0, |el| {
                                        el.child(
                                            div()
                                                .px(px(5.5))
                                                .rounded(px(99.0))
                                                .bg(if tab == InboxTab::Unread {
                                                    p.accent
                                                } else {
                                                    p.shade
                                                })
                                                .text_size(px(10.0))
                                                .text_color(if tab == InboxTab::Unread {
                                                    p.label_on_accent
                                                } else {
                                                    p.muted
                                                })
                                                .child(count.to_string()),
                                        )
                                    })
                            })),
                    )
                    .when(unread_count > 0, |bar| {
                        bar.child(
                            Button::new("inb-mark-all-read")
                                .ghost()
                                .h(px(28.0))
                                .px(px(10.0))
                                .cursor_pointer()
                                .label("Mark all read")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_mark_all_read(cx);
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .child(
                        div()
                            .id("inbox-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.inbox_scroll)
                            .pr(px(14.0))
                            .py(px(6.0))
                            .flex()
                            .flex_col()
                            .when(items.is_empty(), |el| {
                                el.child(
                                    div()
                                        .py(px(56.0))
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            lucide(if !query.is_empty() {
                                                Lucide::Search
                                            } else if self.inbox_tab == InboxTab::Unread {
                                                Lucide::CircleCheck
                                            } else {
                                                Lucide::Inbox
                                            })
                                            .size(px(24.0))
                                            .text_color(
                                                if query.is_empty()
                                                    && self.inbox_tab == InboxTab::Unread
                                                {
                                                    p.green
                                                } else {
                                                    p.faint
                                                },
                                            ),
                                        )
                                        .child(div().text_size(px(13.0)).text_color(p.muted).child(
                                            if !query.is_empty() {
                                                format!("No notifications matching \"{query}\"")
                                            } else if self.inbox_tab == InboxTab::Unread {
                                                "All caught up — no unread mentions or notifications"
                                                    .to_string()
                                            } else {
                                                "No mentions or followed threads yet".to_string()
                                            },
                                        )),
                                )
                            })
                            .children(items.into_iter().map(|item| {
                                let tid = item.thread_id.clone();
                                let tid_mark = item.thread_id.clone();
                                let is_unread = item.unread;
                                div()
                                    .id(SharedString::from(format!("inb-{}", item.thread_id)))
                                    .cursor_pointer()
                                    .px(px(18.0))
                                    .py(px(11.0))
                                    .border_b_1()
                                    .border_color(p.hairline)
                                    .hover(|s| s.bg(p.shade))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_thread_and_focus(tid.clone(), window, cx);
                                        if is_unread {
                                            this.trigger_mark_read(tid.clone(), true, cx);
                                        }
                                    }))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_row()
                                            .items_start()
                                            .gap(px(10.0))
                                            .child(
                                                div()
                                                    .mt(px(5.0))
                                                    .w(px(7.0))
                                                    .h(px(7.0))
                                                    .rounded(px(99.0))
                                                    .bg(if is_unread {
                                                        p.blue
                                                    } else {
                                                        transparent_black()
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(3.0))
                                                    .child(
                                                        div()
                                                            .text_size(px(13.0))
                                                            .font_weight(if is_unread {
                                                                FontWeight::SEMIBOLD
                                                            } else {
                                                                FontWeight::NORMAL
                                                            })
                                                            .text_color(if is_unread {
                                                                p.bright
                                                            } else {
                                                                p.dim
                                                            })
                                                            .child(item.latest_text.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(p.muted)
                                                            .child(format!(
                                                                "{} · #{} · {} · {}",
                                                                item.latest_by,
                                                                item.channel,
                                                                item.reason,
                                                                relative_time(&item.updated_at)
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "inb-mk-{}",
                                            item.thread_id
                                        )))
                                        .ghost()
                                        .h(px(30.0))
                                        .px(px(12.0))
                                        .cursor_pointer()
                                        .label(if is_unread {
                                            "Mark read"
                                        } else {
                                            "Mark unread"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.trigger_mark_read(
                                                tid_mark.clone(),
                                                is_unread,
                                                cx,
                                            );
                                        })),
                                    )
                            })),
                    )
                    .vertical_scrollbar(&self.inbox_scroll)
                    .when(show_inbox_top, |el| {
                        el.child(
                            div()
                                .id("inbox-back-top")
                                .occlude()
                                .cursor_pointer()
                                .absolute()
                                .bottom(px(12.0))
                                .right(px(20.0))
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(99.0))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.hairline)
                                .shadow_md()
                                .hover(|s| s.bg(p.shade_hover).border_color(p.muted))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.bright)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.inbox_scroll.set_offset(point(px(0.0), px(0.0)));
                                    cx.notify();
                                }))
                                .child(lucide(Lucide::ArrowUp).size(px(12.5)))
                                .child("Back to top"),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_welcome(&self, p: BoardPalette, cx: &mut Context<Self>) -> AnyElement {
        let name = self
            .snapshot
            .as_ref()
            .map(|s| s.board.name.as_str())
            .unwrap_or("your board");
        div()
            .flex()
            .flex_col()
            .items_center()
            .px(px(24.))
            .py(px(48.))
            .gap(px(12.))
            .child(tavle_logo().size(px(44.)).text_color(p.bright))
            .child(
                div()
                    .text_size(px(22.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.bright)
                    .child(format!("Welcome to {name}")),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(p.dim)
                    .child("Use channels for conversations and tasks. Invite people and agents when you’re ready."),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_center()
                    .gap(px(8.0))
                    .mt(px(8.))
                    .child(
                        Button::new("welcome-channel").primary().label("Start a conversation")
                        .on_click(cx.listener(|this,_,window,cx| {
                            if let Some(first) = this.snapshot.as_ref().and_then(|s| s.channels.first()) {
                                this.set_view(ActiveView::Channel(first.path.clone()),cx);
                                this.composer_input.update(cx, |s,cx| s.focus(window,cx));
                            } else {
                                this.sidebar_collapsed=false;
                                this.new_channel_open=true;
                                this.new_channel_input.update(cx, |s,cx| {
                                    s.set_value("general",window,cx);
                                    s.focus(window,cx);
                                });
                                this.set_toast("Name your first channel and press Enter.",false,cx);
                            }
                        })))
                .child(Button::new("welcome-invite").label("Invite or join")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_settings(SettingsTab::Boards, cx)
                            })),
                    )
                    .child(Button::new("welcome-agent").label("Add an agent").on_click(
                        cx.listener(|this, _, _, cx| this.show_settings(SettingsTab::Agents, cx)),
                    )),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.muted)
                    .child("A friend can add their own agent after joining."),
            )
            .into_any_element()
    }

    fn render_settings_view(&self, p: BoardPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(snap) = &self.snapshot else {
            return div().flex_1().into_any_element();
        };
        let ep_id = snap
            .me
            .endpoint_id
            .clone()
            .unwrap_or_else(|| "local-only".into());
        let ep_copy = ep_id.clone();

        let creator_pk = snap.board.creator_pubkey.clone();
        let member_handle_by_pk = |pk: &str| -> String {
            snap.members
                .iter()
                .find(|m| {
                    m.get("pubkey")
                        .and_then(|v| v.as_str())
                        .is_some_and(|mpk| mpk.eq_ignore_ascii_case(pk))
                })
                .and_then(|m| m.get("handle").and_then(|v| v.as_str()))
                .map(str::to_string)
                .unwrap_or_else(|| short_id(pk))
        };
        let creator_handle = member_handle_by_pk(&creator_pk);
        let my_pubkey = snap.me.pubkey.clone();

        let mut board_channel_names: Vec<String> = snap
            .channels
            .iter()
            .map(|c| c.path.clone())
            .filter(|c| c != "dm")
            .collect();
        board_channel_names.sort();
        board_channel_names.dedup();

        // Active delegated agents across the board + locally created agent DMs + saved policies
        struct AgentDisplayRow {
            profile: String,
            via: String,
            is_mine: bool,
            role: String,
            paused: bool,
            can: Option<BTreeMap<String, Vec<String>>>,
            summary: String,
            has_pinned_policy: bool,
        }
        let mut delegated_agents: Vec<AgentDisplayRow> = Vec::new();
        {
            let mut seen = std::collections::BTreeSet::new();
            let build_row = |profile: String,
                             via: String,
                             is_mine: bool,
                             actor_del_can: Option<BTreeMap<String, Vec<String>>>|
             -> AgentDisplayRow {
                if is_mine
                    && let Some(pol) = snap
                        .agent_policies
                        .iter()
                        .find(|x| x.profile.eq_ignore_ascii_case(&profile))
                {
                    return AgentDisplayRow {
                        profile,
                        via,
                        is_mine: true,
                        role: pol.role.clone(),
                        paused: pol.paused,
                        can: Some(pol.can.clone()),
                        summary: tavle_core::describe_agent_capabilities(&pol.can, pol.paused),
                        has_pinned_policy: true,
                    };
                }
                if let Some(dc) = actor_del_can {
                    let paused = dc.is_empty();
                    let role = tavle_core::classify_role_from_can(&dc, paused);
                    let summary = tavle_core::describe_agent_capabilities(&dc, paused);
                    return AgentDisplayRow {
                        profile,
                        via,
                        is_mine,
                        role,
                        paused,
                        can: Some(dc),
                        summary,
                        has_pinned_policy: false,
                    };
                }
                let summary = if is_mine {
                    format!(
                        "inherits @{via}'s full permissions · pick a role below to enforce cryptographic limits"
                    )
                } else {
                    format!("inherits @{via}'s board permissions · managed on @{via}'s node")
                };
                AgentDisplayRow {
                    profile,
                    via,
                    is_mine,
                    role: "unrestricted".into(),
                    paused: false,
                    can: None,
                    summary,
                    has_pinned_policy: false,
                }
            };

            let revoked_pks = tavle_core::revoked_member_pubkeys(&snap.members);
            for a in &snap.actors {
                if tavle_core::is_actor_revoked(a, &revoked_pks) {
                    continue;
                }
                if a.id
                    .split_once('+')
                    .is_some_and(|(_, p)| !p.eq_ignore_ascii_case(&a.name))
                {
                    continue;
                }
                let Some(via) = &a.via else { continue };
                let via_name = via
                    .get("name")
                    .or_else(|| via.get("handle"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("peer")
                    .to_string();
                let via_is_me =
                    via.get("id").and_then(|v| v.as_str()) == Some(snap.me.principal.as_str());
                let key = format!(
                    "{}@{}",
                    a.name.to_ascii_lowercase(),
                    via_name.to_ascii_lowercase()
                );
                if seen.insert(key) {
                    delegated_agents.push(build_row(
                        a.name.clone(),
                        via_name,
                        via_is_me,
                        a.delegation_can.clone(),
                    ));
                }
            }
            for dm in &snap.direct_messages {
                if dm.kind == "agent" {
                    let key = format!(
                        "{}@{}",
                        dm.target_id.to_ascii_lowercase(),
                        snap.me.handle.to_ascii_lowercase()
                    );
                    if seen.insert(key) {
                        delegated_agents.push(build_row(
                            dm.target_id.clone(),
                            snap.me.handle.clone(),
                            true,
                            None,
                        ));
                    }
                }
            }
            for pol in &snap.agent_policies {
                let key = format!(
                    "{}@{}",
                    pol.profile.to_ascii_lowercase(),
                    snap.me.handle.to_ascii_lowercase()
                );
                if seen.insert(key) {
                    delegated_agents.push(build_row(
                        pol.profile.clone(),
                        snap.me.handle.clone(),
                        true,
                        None,
                    ));
                }
            }
        }
        delegated_agents.sort_by(|a, b| {
            b.is_mine
                .cmp(&a.is_mine)
                .then(a.via.cmp(&b.via))
                .then(a.profile.cmp(&b.profile))
        });

        // Member options for the ACL Grant builder
        let member_choices: Vec<(Option<String>, String)> = {
            let mut v = vec![(None, "All members".to_string())];
            for m in &snap.members {
                if m.get("revoked").and_then(|x| x.as_bool()).unwrap_or(false) {
                    continue;
                }
                if let (Some(pk), Some(h)) = (
                    m.get("pubkey").and_then(|x| x.as_str()),
                    m.get("handle").and_then(|x| x.as_str()),
                ) {
                    v.push((Some(pk.to_string()), format!("@{h}")));
                }
            }
            v
        };

        let section_card = |title: &'static str, icon: Lucide| {
            div()
                .flex_shrink_0()
                .rounded(px(10.0))
                .bg(p.elevated)
                .border_1()
                .border_color(p.hairline)
                .p(px(18.0))
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .child(lucide(icon).size(px(14.0)).text_color(p.muted))
                        .child(
                            div()
                                .text_size(px(15.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.bright)
                                .child(title),
                        ),
                )
        };

        let copy = |text: &'static str| div().text_size(px(13.0)).text_color(p.dim).child(text);
        let heading = |text: &'static str| {
            div()
                .text_size(px(14.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.bright)
                .child(text)
        };
        let panel = div()
            .flex()
            .flex_col()
            .min_w_0()
            .w_full()
            .max_w(px(820.0))
            .gap(px(16.0))
            .pb(px(36.0));
        let panel = match self.settings_tab {
            SettingsTab::Connection => panel
                .child(section_card("Appearance", Lucide::Settings).child(
                    div().flex().items_center().justify_between()
                        .child(copy("Desktop theme"))
                        .child(Button::new("settings-theme").label(if self.dark_mode {"Switch to light"} else {"Switch to dark"})
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_theme(window,cx))))
                ))
            .child(
                section_card("Identity and connection", Lucide::Wifi)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .text_size(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_between()
                                    .child(div().text_color(p.muted).child("Human identity"))
                                    .child(
                                        div()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.bright)
                                            .child(snap.me.handle.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_between()
                                    .child(div().text_color(p.muted).child("Active board"))
                                    .child(div().text_color(p.bright).child(format!(
                                        "{} ({})",
                                        snap.board.name,
                                        if snap.board.private {
                                            "private E2EE"
                                        } else {
                                            "public"
                                        }
                                    ))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(div().text_color(p.muted).child("Iroh Endpoint ID"))
                                    .child(
                                        div()
                                            .id("copy-ep-id")
                                            .cursor_pointer()
                                            .px(px(8.0))
                                            .py(px(3.0))
                                            .rounded(px(5.0))
                                            .bg(p.shade)
                                            .hover(|s| s.bg(p.shade_hover))
                                            .text_size(px(11.5))
                                            .text_color(p.bright)
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    ep_copy.clone(),
                                                ));
                                                this.set_toast("Endpoint ID copied", false, cx);
                                            }))
                                            .child(short_id(&ep_id))
                                            .child(
                                                lucide(Lucide::Copy)
                                                    .size(px(11.0))
                                                    .text_color(p.muted),
                                            ),
                                    ),
                            ),
                    )
                    .child(div().h(px(1.0)).bg(p.hairline))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.muted)
                                    .child(format!("CONNECTED PEERS ({})", snap.peers.len())),
                            )
                            .child(
                                Button::new("set-sync-now")
                                    .h(px(30.0))
                                    .px(px(12.0))
                                    .cursor_pointer()
                                    .label("Sync now")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_sync(cx);
                                    })),
                            ),
                    )
                    .child(if snap.peers.is_empty() {
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted)
                            .child("No peers connected. Open Boards & invites to bring someone in.")
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .children(snap.peers.iter().map(|peer| {
                                let addr_hint = peer
                                    .direct_addrs
                                    .first()
                                    .cloned()
                                    .or_else(|| peer.relay_url.clone())
                                    .unwrap_or_else(|| "iroh quic".into());
                                div()
                                    .px(px(10.0))
                                    .py(px(7.0))
                                    .rounded(px(6.0))
                                    .bg(p.shade)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .w(px(7.0))
                                                    .h(px(7.0))
                                                    .rounded(px(99.0))
                                                    .bg(p.green),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.bright)
                                                    .child(short_id(&peer.endpoint_id)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(p.muted)
                                            .child(addr_hint),
                                    )
                            }))
                            .into_any_element()
                    }),
            )
,
            SettingsTab::Boards => panel
                .child(section_card("Invite someone", Lucide::KeyRound)
                    .child(div().text_size(px(13.0)).text_color(p.dim).child(format!(
                        "Invite a person to {}. They join on their own device, then add their own agent. Send the invitation privately.", snap.board.name)))
                    .child(div().flex().flex_wrap().gap(px(8.0))
                        .child(Button::new("invite-with-steps").primary().label("Copy invitation")
                            .on_click(cx.listener(|this, _, _, cx| this.trigger_invite(true, cx))))
                        .child(Button::new("invite-ticket").label("Copy ticket only")
                            .on_click(cx.listener(|this, _, _, cx| this.trigger_invite(false, cx))))
                    )
                    .when(self.generated_invite.is_some(), |card| card.child(
                        div().text_size(px(12.)).text_color(p.green).child("Copied. Share it only with the person you want to join.")
                    ))
                )
                .child(section_card("Join a board", Lucide::Plus)
                    .child(copy("Paste the message you received or its ab1_ ticket. Your existing boards stay available."))
                    .child(div().flex().items_center().gap(px(10.))
                        .child(div().min_w_0().flex_1().cursor_text().child(Input::new(&self.join_ticket_input)))
                        .child(Button::new("set-join-btn").primary().label(if self.join_blind {"Join as replica"} else {"Join"})
                            .on_click(cx.listener(|this, _, window, cx| this.submit_join_ticket(window,cx))))
                    )
                    .child(div().id("join-blind-toggle").cursor_pointer().flex().items_center().gap(px(8.))
                        .text_size(px(12.)).text_color(if self.join_blind {p.amber} else {p.muted})
                        .on_click(cx.listener(|this, _, _, cx| {this.join_blind = !this.join_blind;cx.notify();}))
                        .child(if self.join_blind {"✓  Replica only. Click to join as a member instead."} else {"□  Store a blind replica only (advanced)"}))
                )
                .child(section_card("Create a board", Lucide::Plus)
                    .child(copy("Choose private for an invite-only workspace."))
                    .child(div().flex().items_center().gap(px(8.)).flex_wrap()
                        .child(div().min_w(px(140.)).flex_1().cursor_text().child(Input::new(&self.new_board_input)))
                        .child(Button::new("new-brd-priv").label("Create private")
                            .on_click(cx.listener(|this, _, window,cx|this.submit_new_board(true,window,cx))))
                        .child(Button::new("new-brd-pub").ghost().label("Create public")
                            .on_click(cx.listener(|this, _, window,cx|this.submit_new_board(false,window,cx))))
                    )
                ),
            SettingsTab::Members => panel
            .child(
                section_card("Board members", Lucide::Lock)
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted)
                            .child("People join with their own identity. Their agents are limited by that person’s access and the role assigned on their device."),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(px(11.5))
                            .child(
                                div()
                                    .px(px(9.0))
                                    .py(px(4.0))
                                    .rounded(px(6.0))
                                    .bg(p.blue_soft)
                                    .text_color(p.blue)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(format!(
                                        "Creator: @{creator_handle} ({})",
                                        short_id(&creator_pk)
                                    )),
                            )
                            .child(
                                div()
                                    .px(px(9.0))
                                    .py(px(4.0))
                                    .rounded(px(6.0))
                                    .bg(p.shade)
                                    .text_color(p.dim)
                                    .child(if snap.board.private {
                                        format!(
                                            "E2EE Epoch {} · {}",
                                            snap.board.current_epoch, snap.board.revocation_policy
                                        )
                                    } else {
                                        format!("Public · {}", snap.board.revocation_policy)
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .children(snap.members.iter().enumerate().map(|(ix, m)| {
                                let pk = m
                                    .get("pubkey")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let handle = m
                                    .get("handle")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("peer")
                                    .to_string();
                                let revoked = m
                                    .get("revoked")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                let invited_by = m
                                    .get("invitedBy")
                                    .and_then(|v| v.as_str())
                                    .map(member_handle_by_pk);
                                let is_creator = pk.eq_ignore_ascii_case(&creator_pk);
                                let is_me = pk.eq_ignore_ascii_case(&my_pubkey);
                                let caps = m
                                    .get("can")
                                    .and_then(|v| v.as_object())
                                    .map(|obj| {
                                        obj.iter()
                                            .map(|(k, v)| format!("{k}: {}", format_perm_val(v)))
                                            .collect::<Vec<_>>()
                                            .join(" · ")
                                    })
                                    .unwrap_or_else(|| "*: all".into());
                                let (av_bg, av_fg) = avatar_tint(&handle, p.dark);
                                let mono = actor_monogram(&handle);
                                let pk_copy = pk.clone();
                                let pk_revoke = pk.clone();
                                let h_revoke = handle.clone();

                                div()
                                    .px(px(12.0))
                                    .py(px(10.0))
                                    .rounded(px(8.0))
                                    .bg(p.shade)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(10.0))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .w(px(28.0))
                                                    .h(px(28.0))
                                                    .rounded(px(7.0))
                                                    .bg(av_bg)
                                                    .text_color(av_fg)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_size(px(11.0))
                                                    .font_weight(FontWeight::BOLD)
                                                    .flex_shrink_0()
                                                    .child(mono),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(2.0))
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .flex_wrap()
                                                            .gap(px(6.0))
                                                            .child(
                                                                div()
                                                                    .text_size(px(12.5))
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(p.bright)
                                                                    .child(if is_me {
                                                                        format!("{handle} (you)")
                                                                    } else {
                                                                        handle.clone()
                                                                    }),
                                                            )
                                                            .child(
                                                                div()
                                                                    .px(px(6.0))
                                                                    .py(px(1.5))
                                                                    .rounded(px(99.0))
                                                                    .bg(if revoked {
                                                                        p.red_soft
                                                                    } else if is_creator {
                                                                        p.blue_soft
                                                                    } else {
                                                                        p.green_soft
                                                                    })
                                                                    .text_color(if revoked {
                                                                        p.red
                                                                    } else if is_creator {
                                                                        p.blue
                                                                    } else {
                                                                        p.green
                                                                    })
                                                                    .text_size(px(9.5))
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .child(if revoked {
                                                                        "REVOKED"
                                                                    } else if is_creator {
                                                                        "CREATOR"
                                                                    } else {
                                                                        "MEMBER"
                                                                    }),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(p.muted)
                                                            .child(match invited_by {
                                                                Some(inv) => format!(
                                                                    "invited by @{inv} · {caps}"
                                                                ),
                                                                None => {
                                                                    format!("genesis · {caps}")
                                                                }
                                                            }),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "mem-cp-{ix}"
                                                    )))
                                                    .cursor_pointer()
                                                    .h(px(28.0))
                                                    .px(px(8.0))
                                                    .rounded(px(6.0))
                                                    .bg(p.bg)
                                                    .border_1()
                                                    .border_color(p.hairline)
                                                    .hover(|s| s.bg(p.shade_hover))
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.0))
                                                    .text_size(px(10.5))
                                                    .text_color(p.dim)
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.write_to_clipboard(
                                                            ClipboardItem::new_string(
                                                                pk_copy.clone(),
                                                            ),
                                                        );
                                                        this.set_toast(
                                                            "Member public key copied",
                                                            false,
                                                            cx,
                                                        );
                                                    }))
                                                    .child(short_id(&pk))
                                                    .child(
                                                        lucide(Lucide::Copy)
                                                            .size(px(10.5))
                                                            .text_color(p.muted),
                                                    ),
                                            )
                                            .when(!revoked && !is_creator && !is_me, |el| {
                                                el.child(
                                                    Button::new(SharedString::from(format!(
                                                        "rev-mem-{ix}"
                                                    )))
                                                    .danger()
                                                    .h(px(28.0))
                                                    .px(px(10.0))
                                                    .cursor_pointer()
                                                    .label("Revoke")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.trigger_revoke_member(
                                                                pk_revoke.clone(),
                                                                h_revoke.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                            }),
                                    )
                            })),
                    )
                    .child(div().h(px(1.0)).bg(p.hairline))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.muted)
                            .child("ACCESS RULES"),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted)
                            .child("Every peer validates these signed DAG grants before accepting events. Specific channel & user rules override wildcards."),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .children(snap.grants.iter().enumerate().map(|(ix, g)| {
                                let who = format_grant_principals(&g.principals, &snap.members);
                                let rules: Vec<String> = g
                                    .can
                                    .iter()
                                    .map(|(ch, val)| {
                                        let ch_disp = if ch == "*" {
                                            "* (all channels)".to_string()
                                        } else {
                                            format!("#{ch}")
                                        };
                                        format!("{ch_disp} → {}", format_perm_val(val))
                                    })
                                    .collect();
                                let gid_rev = g.id.clone();

                                div()
                                    .px(px(12.0))
                                    .py(px(9.0))
                                    .rounded(px(8.0))
                                    .bg(p.shade)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(3.0))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(7.0))
                                                    .child(
                                                        div()
                                                            .px(px(6.0))
                                                            .py(px(1.0))
                                                            .rounded(px(4.0))
                                                            .bg(p.bg)
                                                            .text_size(px(10.0))
                                                            .text_color(p.muted)
                                                            .child(short_id(&g.id)),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(12.0))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(p.bright)
                                                            .child(who),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(p.dim)
                                                    .child(rules.join(" · ")),
                                            ),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("rev-grt-{ix}")))
                                            .ghost()
                                            .h(px(28.0))
                                            .px(px(10.0))
                                            .cursor_pointer()
                                            .label("Revoke")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.trigger_revoke_grant(gid_rev.clone(), cx);
                                            })),
                                    )
                            })),
                    )
                    .child(div().h(px(1.0)).bg(p.hairline))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.bright)
                                    .child("Add an access rule"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(p.muted)
                                            .child("Target:"),
                                    )
                                    .children(member_choices.into_iter().enumerate().map(
                                        |(ix, (pk_opt, label))| {
                                            let selected = self.grant_target_pubkey == pk_opt;
                                            div()
                                                .id(SharedString::from(format!("grt-tgt-{ix}")))
                                                .cursor_pointer()
                                                .px(px(10.0))
                                                .py(px(5.0))
                                                .rounded(px(6.0))
                                                .bg(if selected { p.accent } else { p.shade })
                                                .text_color(if selected {
                                                    p.label_on_accent
                                                } else {
                                                    p.dim
                                                })
                                                .hover(|s| {
                                                    if selected {
                                                        s
                                                    } else {
                                                        s.bg(p.shade_hover).text_color(p.bright)
                                                    }
                                                })
                                                .text_size(px(11.0))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.grant_target_pubkey = pk_opt.clone();
                                                    cx.notify();
                                                }))
                                                .child(label)
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(p.muted)
                                            .child("Access:"),
                                    )
                                    .children(
                                        [
                                            ("read-only", "read-only"),
                                            ("contributor", "contributor (post/react/label)"),
                                            ("manage", "full / manage"),
                                            ("deny", "deny"),
                                        ]
                                        .into_iter()
                                        .map(|(role_key, role_label)| {
                                            let selected = self.grant_role == role_key;
                                            div()
                                                .id(SharedString::from(format!(
                                                    "grt-role-{role_key}"
                                                )))
                                                .cursor_pointer()
                                                .px(px(10.0))
                                                .py(px(5.0))
                                                .rounded(px(6.0))
                                                .bg(if selected { p.accent } else { p.shade })
                                                .text_color(if selected {
                                                    p.label_on_accent
                                                } else {
                                                    p.dim
                                                })
                                                .hover(|s| {
                                                    if selected {
                                                        s
                                                    } else {
                                                        s.bg(p.shade_hover).text_color(p.bright)
                                                    }
                                                })
                                                .text_size(px(11.0))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.grant_role = role_key;
                                                    cx.notify();
                                                }))
                                                .child(role_label)
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(p.muted)
                                            .child("Channel:"),
                                    )
                                    .children(
                                        std::iter::once("*".to_string())
                                            .chain(board_channel_names.iter().cloned())
                                            .enumerate()
                                            .map(|(cix, ch)| {
                                                let ch_fill = ch.clone();
                                                let ch_lbl = if ch == "*" {
                                                    "All (*)".to_string()
                                                } else {
                                                    format!("#{ch}")
                                                };
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "grt-ch-{cix}"
                                                    )))
                                                    .cursor_pointer()
                                                    .px(px(8.0))
                                                    .py(px(3.5))
                                                    .rounded(px(5.0))
                                                    .bg(p.shade)
                                                    .text_color(p.dim)
                                                    .hover(|s| {
                                                        s.bg(p.shade_hover).text_color(p.bright)
                                                    })
                                                    .text_size(px(10.5))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.grant_channel_input.update(
                                                                cx,
                                                                |s, cx| {
                                                                    s.set_value(
                                                                        ch_fill.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            );
                                                        },
                                                    ))
                                                    .child(ch_lbl)
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .cursor_text()
                                            .child(Input::new(&self.grant_channel_input)),
                                    )
                                    .child(
                                        Button::new("set-add-grant")
                                            .primary()
                                            .h(px(34.0))
                                            .px(px(16.0))
                                            .cursor_pointer()
                                            .label("Add signed rule")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_create_grant(window, cx);
                                            })),
                                    ),
                            ),
                    ),
            )
,
            SettingsTab::Agents => panel
                .child(section_card("Add an agent on this device", Lucide::Zap)
                    .child(copy("Choose a role for your agent. For a friend’s agent, invite the friend first."))
.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.0))
                                    .children(
                                        [
                                            ("read-only", "Read only"),
                                            ("contributor", "Contributor"),
                                            ("manage", "Manager"),
                                        ]
                                        .into_iter()
                                        .map(|(rk, rl)| {
                                            let selected = self.delegate_role == rk;
                                            div()
                                                .id(SharedString::from(format!("del-role-{rk}")))
                                                .cursor_pointer()
                                                .px(px(10.0))
                                                .py(px(5.0))
                                                .rounded(px(6.0))
                                                .bg(if selected { p.accent } else { p.shade })
                                                .text_color(if selected {
                                                    p.label_on_accent
                                                } else {
                                                    p.dim
                                                })
                                                .hover(|s| {
                                                    if selected {
                                                        s
                                                    } else {
                                                        s.bg(p.shade_hover).text_color(p.bright)
                                                    }
                                                })
                                                .text_size(px(11.0))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.delegate_role = rk;
                                                    cx.notify();
                                                }))
                                                .child(rl)
                                        }),
                                    ),
                            )
                            .child(copy(match self.delegate_role {
                                "read-only" => "Can read and listen. Cannot send messages.",
                                "manage" => "Can manage members, access rules and channels. Use only for trusted administrators.",
                                _ => "Can post, reply, react and work on tasks. Cannot administer the board.",
                            }))
                            .child(heading("Agent name and channel"))
                            .child(copy("Leave the channel blank for access to all channels. Access lasts seven days."))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .flex_wrap().gap(px(10.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .cursor_text()
                                            .child(Input::new(&self.delegate_profile_input)),
                                    )
                                    .child(
                                        div()
                                            .w(px(188.0))
                                            .cursor_text()
                                            .child(Input::new(&self.delegate_channel_input)),
                                    )
                                    .child(
                                        Button::new("set-issue-del")
                                            .primary()
                                            .h(px(34.0))
                                            .px(px(16.0))
                                            .cursor_pointer()
                                            .label("Add agent")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_issue_delegation(window, cx);
                                            })),
                                    ),
                            )

                )
                .child(section_card("Connect the agent", Lucide::MessageSquare)
                    .child(copy("Copy the brief into your local agent session. Keep the session and Tavle running, then send an @mention to test it."))
                    .child(copy("Check-ins show when a local listener last polled. A reply confirms the agent acted."))
                    .when_some(self.agent_created.clone(), |card, name| {
                        card.child(Button::new("copy-created").primary().label(format!("Copy brief for {name}"))
                            .on_click(cx.listener(move |this,_,_,cx|{
                                let brief=this.backend.agent_cli_snippet(&this.active_board,&name);
                                cx.write_to_clipboard(ClipboardItem::new_string(brief));
                                this.set_toast("Brief copied. Paste it into the local agent session.",false,cx);
                            })))
                    })
                )
                .child(section_card("Agents on this board",Lucide::Zap)
                    .child(if delegated_agents.is_empty() {
                        div()
                            .text_size(px(12.0))
                            .text_color(p.muted)
                            .child("Your agents will appear here after you add them.")
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .children(delegated_agents.into_iter().enumerate().map(|(ix, row_ag)| {
                                let dm_prof = row_ag.profile.clone();
                                let cli_prof = row_ag.profile.clone();
                                let is_mine = row_ag.is_mine;
 let last_check = self.agent_checkins.get(&row_ag.profile.to_ascii_lowercase()).and_then(|t|t.elapsed().ok());
                                    let expired = is_mine && snap.agent_policies.iter()
     .find(|pol|pol.profile.eq_ignore_ascii_case(&row_ag.profile))
     .and_then(|pol|pol.expires_at_ms)
     .is_some_and(|end|end <= chrono::Utc::now().timestamp_millis() as u64);
 let watch_profile = row_ag.profile.clone();
                                let is_paused = row_ag.paused || row_ag.role == "paused";
                                let (badge_bg, badge_fg, badge_text) = match row_ag.role.as_str() {
                                    "read-only" => (
                                        p.amber.opacity(0.16),
                                        p.amber,
                                        "READ-ONLY".to_string(),
                                    ),
                                    "contributor" => (
                                        p.green_soft,
                                        p.green,
                                        "CONTRIBUTOR".to_string(),
                                    ),
                                    "manage" => (p.blue_soft, p.blue, "MANAGE".to_string()),
                                    "paused" => (p.red_soft, p.red, "PAUSED".to_string()),
                                    _ => (
                                        p.bg,
                                        p.muted,
                                        format!("INHERITS @{}", row_ag.via.to_uppercase()),
                                    ),
                                };
                                let active_all_channels = row_ag
                                    .can
                                    .as_ref()
                                    .map(|m| m.contains_key("*") || m.is_empty())
                                    .unwrap_or(true);
                                let selected_channels: std::collections::BTreeSet<String> = row_ag
                                    .can
                                    .as_ref()
                                    .map(|m| m.keys().cloned().collect())
                                    .unwrap_or_default();
                                let ch_list_for_row = board_channel_names.clone();
                                let prof_all_ch = row_ag.profile.clone();

                                div()
                                    .px(px(12.0))
                                    .py(px(10.0))
                                    .rounded(px(8.0))
                                    .bg(p.shade)
                                    .border_1()
                                    .border_color(if is_paused {
                                        p.red.opacity(0.35)
                                    } else {
                                        p.hairline
                                    })
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .gap(px(7.0))
                                                    .child(
                                                        div()
                                                            .px(px(6.0))
                                                            .py(px(1.5))
                                                            .rounded(px(4.0))
                                                            .bg(p.blue_soft)
                                                            .text_color(p.blue)
                                                            .text_size(px(9.5))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .child("AGENT"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(12.5))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(p.bright)
                                                            .child(row_ag.profile.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .px(px(7.0))
                                                            .py(px(1.5))
                                                            .rounded(px(99.0))
                                                            .bg(badge_bg)
                                                            .text_color(badge_fg)
                                                            .text_size(px(9.5))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .child(badge_text),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(p.muted)
                                                            .child(format!("via @{}", row_ag.via)),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .when(is_mine, |row| {
                                                        row.child(
                                                            Button::new(SharedString::from(format!(
                                                                "ag-cli-{ix}"
                                                            )))
                                                            .ghost()
                                                            .h(px(26.0))
                                                            .px(px(9.0))
                                                            .cursor_pointer()
                                                            .label("Copy brief")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    let snippet = this
                                                                        .backend
                                                                        .agent_cli_snippet(
                                                                            &this.active_board,
                                                                            &cli_prof,
                                                                        );
                                                                    cx.write_to_clipboard(
                                                                        ClipboardItem::new_string(
                                                                            snippet,
                                                                        ),
                                                                    );
                                                                    this.set_toast(
                                                                        format!(
                                                                            "Copied instructions for {cli_prof}"
                                                                        ),
                                                                        false,
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                        )
                                                        .child(
                                                            Button::new(SharedString::from(format!(
                                                                "ag-dm-{ix}"
                                                            )))
                                                            .ghost()
                                                            .h(px(26.0))
                                                            .px(px(9.0))
                                                            .cursor_pointer()
                                                            .label("Open DM")
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.open_agent_dm_chat(
                                                                        dm_prof.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                        )
                                                    })
                                                    .when(!is_mine, |row| {
                                                        row.child(
                                                            div()
                                                                .text_size(px(10.5))
                                                                .text_color(p.muted)
                                                                .child("@mention in channels"),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(if is_paused { p.red } else { p.dim })
                                            .child(row_ag.summary.clone()),
                                    )
                                     .when(is_mine, |card| {
     let (label,color) = match last_check {
         _ if is_paused => ("Writes paused".to_string(),p.amber),
         _ if expired => ("Access expired. Choose a role to renew.".to_string(),p.amber),
         Some(age) if age < setup::CHECKIN_WINDOW => ("Checked for work in the last 35 seconds".to_string(),p.green),
         Some(age) => (format!("Last check {}s ago. Restart the listener if needed.",age.as_secs()),p.amber),
         None => ("No local check-in yet. Give the brief to your agent.".to_string(),p.muted)
     };
     card.child(div().flex().flex_wrap().items_center().justify_between().gap(px(6.))
       .child(div().text_size(px(11.5)).text_color(color).child(label))
       .child(Button::new(SharedString::from(format!("copy-watch-{ix}"))).ghost().label("Copy listener")
           .on_click(cx.listener(move |this,_,_,cx|{
            let prefix=setup::agent_command(&this.backend.storage_dir(),&this.active_board,&watch_profile);
            cx.write_to_clipboard(ClipboardItem::new_string(format!("{prefix} {}",setup::WATCH)));
            this.set_toast("Listener copied. Run it instead of a second wait loop.",false,cx);
           }))))
   })
.when(is_mine, |card| {
                                        let cur_role = row_ag.role.clone();
                                        let prof_roles = row_ag.profile.clone();
                                        let has_pinned = row_ag.has_pinned_policy;
                                        card.child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(5.0))
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(p.muted)
                                                        .mr(px(2.0))
                                                        .child("Role:"),
                                                )
                                                .children(
                                                    [
                                                        ("read-only", "read-only"),
                                                        ("contributor", "contributor"),
                                                        ("manage", "manage"),
                                                        ("paused", "paused"),
                                                    ]
                                                    .into_iter()
                                                    .map(|(rk, rl)| {
                                                        let active = has_pinned && cur_role == rk;
                                                        let p_click = prof_roles.clone();
                                                        let is_pause_btn = rk == "paused";
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "ag-{ix}-role-{rk}"
                                                            )))
                                                            .cursor_pointer()
                                                            .px(px(9.0))
                                                            .py(px(3.5))
                                                            .rounded(px(5.0))
                                                            .bg(if active {
                                                                if is_pause_btn {
                                                                    p.red
                                                                } else {
                                                                    p.accent
                                                                }
                                                            } else {
                                                                p.bg
                                                            })
                                                            .border_1()
                                                            .border_color(if active {
                                                                if is_pause_btn {
                                                                    p.red
                                                                } else {
                                                                    p.accent
                                                                }
                                                            } else {
                                                                p.hairline
                                                            })
                                                            .text_color(if active {
                                                                p.label_on_accent
                                                            } else if is_pause_btn {
                                                                p.red
                                                            } else {
                                                                p.dim
                                                            })
                                                            .hover(|s| {
                                                                if active {
                                                                    s
                                                                } else {
                                                                    s.bg(p.shade_hover)
                                                                        .text_color(p.bright)
                                                                }
                                                            })
                                                            .text_size(px(10.5))
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.update_agent_policy(
                                                                        p_click.clone(),
                                                                        Some(rk.to_string()),
                                                                        None,
                                                                        is_pause_btn,
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(rl)
                                                    }),
                                                ),
                                        )
                                        .when(!is_paused, |card| {
                                            card.child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .gap(px(5.0))
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(p.muted)
                                                            .mr(px(2.0))
                                                            .child("Channels:"),
                                                    )
                                                    .child(
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "ag-{ix}-ch-all"
                                                            )))
                                                            .cursor_pointer()
                                                            .px(px(8.0))
                                                            .py(px(3.0))
                                                            .rounded(px(5.0))
                                                            .bg(if active_all_channels {
                                                                p.blue_soft
                                                            } else {
                                                                p.bg
                                                            })
                                                            .border_1()
                                                            .border_color(if active_all_channels {
                                                                p.blue.opacity(0.45)
                                                            } else {
                                                                p.hairline
                                                            })
                                                            .text_color(if active_all_channels {
                                                                p.blue
                                                            } else {
                                                                p.dim
                                                            })
                                                            .hover(|s| {
                                                                if active_all_channels {
                                                                    s
                                                                } else {
                                                                    s.bg(p.shade_hover)
                                                                        .text_color(p.bright)
                                                                }
                                                            })
                                                            .text_size(px(10.5))
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.toggle_agent_channel_scope(
                                                                        prof_all_ch.clone(),
                                                                        None,
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("All (*)"),
                                                    )
                                                    .children(
                                                        ch_list_for_row.into_iter().enumerate().map(
                                                            |(cix, ch)| {
                                                                let ch_sel = !active_all_channels
                                                                    && selected_channels
                                                                        .contains(&ch);
                                                                let prof_ch =
                                                                    row_ag.profile.clone();
                                                                let ch_click = ch.clone();
                                                                div()
                                                                    .id(SharedString::from(
                                                                        format!("ag-{ix}-ch-{cix}"),
                                                                    ))
                                                                    .cursor_pointer()
                                                                    .px(px(8.0))
                                                                    .py(px(3.0))
                                                                    .rounded(px(5.0))
                                                                    .bg(if ch_sel {
                                                                        p.blue_soft
                                                                    } else {
                                                                        p.bg
                                                                    })
                                                                    .border_1()
                                                                    .border_color(if ch_sel {
                                                                        p.blue.opacity(0.45)
                                                                    } else {
                                                                        p.hairline
                                                                    })
                                                                    .text_color(if ch_sel {
                                                                        p.blue
                                                                    } else {
                                                                        p.dim
                                                                    })
                                                                    .hover(|s| {
                                                                        if ch_sel {
                                                                            s
                                                                        } else {
                                                                            s.bg(p.shade_hover)
                                                                                .text_color(
                                                                                    p.bright,
                                                                                )
                                                                        }
                                                                    })
                                                                    .text_size(px(10.5))
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.toggle_agent_channel_scope(
                                                                                prof_ch.clone(),
                                                                                Some(ch_click.clone()),
                                                                                cx,
                                                                            );
                                                                        },
                                                                    ))
                                                                    .child(format!("#{ch}"))
                                                            },
                                                        ),
                                                    ),
                                            )
                                        })
                                    })
                            }))
                            .into_any_element()
                    })

                ),
        };
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .flex_wrap()
                    .gap(px(4.0))
                    .px(px(20.0))
                    .py(px(10.0))
                    .border_b_1()
                    .border_color(p.hairline)
                    .children(
                        SettingsTab::ALL
                            .into_iter()
                            .enumerate()
                            .map(|(i, (tab, label))| {
                                let current = self.settings_tab == tab;
                                div()
                                    .id(("settings-tab", i))
                                    .px(px(12.))
                                    .py(px(7.))
                                    .rounded(px(6.))
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if current { p.bright } else { p.muted })
                                    .when(current, |el| el.bg(p.shade))
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.show_settings(tab, cx)
                                    }))
                                    .child(label)
                            }),
                    ),
            )
            .child(
                div()
                    .id(("settings-page", self.settings_tab as usize))
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .px(px(20.0))
                    .py(px(18.0))
                    .child(panel),
            )
            .into_any_element()
    }

    fn render_thread_pane(
        &self,
        root_id: &str,
        p: BoardPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(snap) = self.active_feed_snapshot() else {
            return div().size_full().into_any_element();
        };
        let Some(root_msg) = snap.messages.iter().find(|m| m.msg_id == root_id) else {
            return div()
                .size_full()
                .bg(p.bg)
                .flex()
                .items_center()
                .justify_center()
                .text_color(p.muted)
                .child("Thread not found")
                .into_any_element();
        };

        let mut replies: Vec<&FoldedMessage> = snap
            .messages
            .iter()
            .filter(|m| !m.deleted && m.re.as_deref() == Some(root_id))
            .collect();
        replies.sort_by(|a, b| a.created_at.cmp(&b.created_at));

        let now_ms = chrono::Utc::now().timestamp_millis();
        let task_state = effective_task_state(root_msg, now_ms);
        let is_following = snap.inbox_state.followed_threads.contains(root_id);
        let follow_target = root_id.to_string();

        let my_principal = snap.me.principal.as_str();
        let my_handle = snap.me.handle.as_str();
        let my_active_actor = match &self.active_profile {
            Some(prof) if !prof.is_empty() => format!("{my_principal}+{prof}"),
            _ => my_principal.to_string(),
        };

        let typers: Vec<String> = snap
            .typing
            .iter()
            .filter(|t| t.thread == root_id && t.expires_at_ms > now_ms)
            .filter(|t| {
                // Never show our own typing indicator to ourselves (Slack / Discord behavior).
                let actor_id = t.actor.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let actor_handle = t.actor.get("handle").and_then(|v| v.as_str()).unwrap_or("");
                let has_via = t.actor.get("via").is_some_and(|v| !v.is_null());
                if actor_id == my_active_actor {
                    return false;
                }
                if self.active_profile.is_none()
                    && (actor_id == my_principal
                        || (!has_via && actor_handle.eq_ignore_ascii_case(my_handle)))
                {
                    return false;
                }
                true
            })
            .map(|t| {
                let name = t
                    .actor
                    .get("name")
                    .or_else(|| t.actor.get("handle"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("someone");
                if let Some(via) = t
                    .actor
                    .get("via")
                    .and_then(|v| v.get("name").or_else(|| v.get("handle")))
                    .and_then(|v| v.as_str())
                {
                    format!("{name} via {via}")
                } else {
                    name.to_string()
                }
            })
            .collect();

        let mut reply_elements: Vec<AnyElement> = Vec::new();
        let mut prev: Option<&FoldedMessage> = None;
        for r in &replies {
            let grouped = prev.is_some_and(|p_msg| {
                p_msg.by_actor == r.by_actor
                    && within_seconds(&p_msg.created_at, &r.created_at, 300)
            });
            reply_elements
                .push(self.render_message_row(r, snap, p, 0, None, false, true, grouped, cx));
            prev = Some(r);
        }

        div()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .bg(p.bg)
            .flex()
            .flex_col()
            .min_h_0()
            .child(
                div()
                    .h(px(50.0))
                    .px(px(16.0))
                    .border_b_1()
                    .border_color(p.hairline)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .min_w_0()
                            .child(
                                lucide(if task_state.is_some() {
                                    Lucide::ListTodo
                                } else {
                                    Lucide::MessageSquare
                                })
                                .size(px(14.5))
                                .text_color(p.muted),
                            )
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.bright)
                                    .child(if task_state.is_some() {
                                        "task"
                                    } else {
                                        "thread"
                                    }),
                            )
                            .child(
                                div()
                                    .px(px(7.0))
                                    .py(px(2.5))
                                    .rounded(px(5.0))
                                    .bg(p.shade)
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child(format!("#{}", root_msg.channel)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id("thr-follow-btn")
                                    .cursor_pointer()
                                    .h(px(30.0))
                                    .px(px(10.0))
                                    .rounded(px(7.0))
                                    .bg(if is_following {
                                        p.shade
                                    } else {
                                        transparent_black()
                                    })
                                    .text_color(if is_following { p.bright } else { p.muted })
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.trigger_follow_toggle(
                                            follow_target.clone(),
                                            is_following,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        lucide(if is_following {
                                            Lucide::Bell
                                        } else {
                                            Lucide::BellOff
                                        })
                                        .size(px(12.5)),
                                    )
                                    .child(div().text_size(px(11.5)).child(if is_following {
                                        "following"
                                    } else {
                                        "follow"
                                    })),
                            )
                            .child(
                                div()
                                    .id("thr-scroll-bottom")
                                    .cursor_pointer()
                                    .w(px(30.0))
                                    .h(px(30.0))
                                    .rounded(px(7.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(p.muted)
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.request_thread_scroll_to_bottom();
                                        cx.notify();
                                    }))
                                    .child(lucide(Lucide::ArrowDown).size(px(14.0))),
                            )
                            .child(
                                div()
                                    .id("thr-close-btn")
                                    .cursor_pointer()
                                    .w(px(30.0))
                                    .h(px(30.0))
                                    .rounded(px(7.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(p.muted)
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_thread = None;
                                        this.hovered_msg_row = None;
                                        this.hovered_msg_toolbar = None;
                                        this.react_picker_msg = None;
                                        cx.notify();
                                    }))
                                    .child(lucide(Lucide::X).size(px(14.5))),
                            ),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .child(
                        div()
                            .id("thread-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.thread_scroll)
                            .pt(px(22.0))
                            .pb(px(12.0))
                            .pr(px(16.0))
                            .flex()
                            .flex_col()
                            .when_some(task_state, |el, state| {
                                let tid = root_msg.msg_id.clone();
                                let (st_bg, st_fg) = task_badge_colors(&state, p);
                                let assigned_for =
                                    root_msg.task.as_ref().and_then(|t| t.assigned_for.clone());
                                let task_result =
                                    root_msg.task.as_ref().and_then(|t| t.result.clone());
                                let claimed_by = root_msg
                                    .task
                                    .as_ref()
                                    .and_then(|t| t.claim.as_ref())
                                    .map(|c| display_actor(&c.actor, &snap.actors));
                                let needs = root_msg
                                    .task
                                    .as_ref()
                                    .map(|t| t.needs.clone())
                                    .unwrap_or_default();

                                // Build 1-click assignee pills from board members + board agents
                                let mut assignees: Vec<Option<String>> = vec![None];
                                let mut seen_asgn = std::collections::HashSet::<String>::new();
                                for m in &snap.members {
                                    if m.get("revoked").and_then(|v| v.as_bool()).unwrap_or(false) {
                                        continue;
                                    }
                                    if let Some(h) = m.get("handle").and_then(|v| v.as_str())
                                        && seen_asgn.insert(h.to_ascii_lowercase())
                                    {
                                        assignees.push(Some(h.to_string()));
                                    }
                                }
                                let revoked_pks = tavle_core::revoked_member_pubkeys(&snap.members);
                                for a in &snap.actors {
                                    if a.id.ends_with("+agy")
                                        || a.via.is_none()
                                        || tavle_core::is_actor_revoked(a, &revoked_pks)
                                    {
                                        continue;
                                    }
                                    let q = if a.handle.contains('/') {
                                        a.handle.clone()
                                    } else {
                                        a.name.clone()
                                    };
                                    if !q.is_empty() && seen_asgn.insert(q.to_ascii_lowercase()) {
                                        assignees.push(Some(q));
                                    }
                                }

                                let mut actions: Vec<(&'static str, &'static str, bool)> =
                                    Vec::new();
                                match state.as_str() {
                                    "ready" => {
                                        actions.push(("Done", "complete_direct", true));
                                        actions.push(("Claim", "claim", false));
                                        actions.push(("Block", "block", false));
                                        actions.push(("Cancel", "cancel", false));
                                    }
                                    "claimed" => {
                                        actions.push(("Complete", "complete", true));
                                        actions.push(("Release", "release", false));
                                        actions.push(("Fail", "fail", false));
                                        actions.push(("Block", "block", false));
                                    }
                                    "blocked" => {
                                        actions.push(("Unblock", "unblock", true));
                                        actions.push(("Cancel", "cancel", false));
                                    }
                                    "completed" | "failed" | "canceled" => {
                                        actions.push(("Reopen", "reopen", false));
                                    }
                                    _ => {
                                        actions.push(("Cancel", "cancel", false));
                                    }
                                }

                                el.child(
                                    div()
                                        .mx(px(14.0))
                                        .mb(px(8.0))
                                        .p(px(12.0))
                                        .rounded(px(8.0))
                                        .bg(p.elevated)
                                        .border_1()
                                        .border_color(p.hairline)
                                        .flex()
                                        .flex_col()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(6.0))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap(px(6.0))
                                                        .child(
                                                            div()
                                                                .px(px(8.0))
                                                                .py(px(2.0))
                                                                .rounded(px(99.0))
                                                                .bg(st_bg)
                                                                .text_color(st_fg)
                                                                .text_size(px(11.0))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .child(state),
                                                        )
                                                        .when_some(
                                                            assigned_for.clone(),
                                                            |row, who| {
                                                                row.child(
                                                                    div()
                                                                        .px(px(7.0))
                                                                        .py(px(2.0))
                                                                        .rounded(px(99.0))
                                                                        .bg(p.blue_soft)
                                                                        .text_color(p.blue)
                                                                        .text_size(px(10.5))
                                                                        .font_weight(
                                                                            FontWeight::MEDIUM,
                                                                        )
                                                                        .child(format!(
                                                                            "assigned → @{who}"
                                                                        )),
                                                                )
                                                            },
                                                        ),
                                                )
                                                .when_some(claimed_by, |h, by| {
                                                    h.child(
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(p.muted)
                                                            .child(format!("claimed by {by}")),
                                                    )
                                                }),
                                        )
                                        .when_some(task_result, |c, res| {
                                            c.child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(p.green)
                                                    .child(format!("✓ {res}")),
                                            )
                                        })
                                        .when(!needs.is_empty(), |c| {
                                            c.child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(p.muted)
                                                    .child(format!(
                                                        "depends on: {}",
                                                        needs.join(", ")
                                                    )),
                                            )
                                        })
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(5.0))
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .text_color(p.faint)
                                                        .mr(px(2.0))
                                                        .child("Assign:"),
                                                )
                                                .children(assignees.into_iter().enumerate().map(
                                                    |(aix, target)| {
                                                        let is_selected = match (
                                                            assigned_for.as_deref(),
                                                            target.as_deref(),
                                                        ) {
                                                            (None, None) => true,
                                                            (Some(a), Some(b)) => {
                                                                a.eq_ignore_ascii_case(b)
                                                            }
                                                            _ => false,
                                                        };
                                                        let pill_label = match &target {
                                                            Some(t) => format!("@{t}"),
                                                            None => "unassigned".to_string(),
                                                        };
                                                        let tid_asgn = tid.clone();
                                                        let target_arg = target.clone();
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "tasgn-{tid_asgn}-{aix}"
                                                            )))
                                                            .cursor_pointer()
                                                            .px(px(8.0))
                                                            .py(px(3.0))
                                                            .rounded(px(99.0))
                                                            .bg(if is_selected {
                                                                p.accent
                                                            } else {
                                                                p.shade
                                                            })
                                                            .text_color(if is_selected {
                                                                p.label_on_accent
                                                            } else {
                                                                p.dim
                                                            })
                                                            .hover(|s| {
                                                                if is_selected {
                                                                    s
                                                                } else {
                                                                    s.bg(p.shade_hover)
                                                                        .text_color(p.bright)
                                                                }
                                                            })
                                                            .text_size(px(10.5))
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.trigger_task_action(
                                                                        tid_asgn.clone(),
                                                                        "assign",
                                                                        target_arg.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(pill_label)
                                                    },
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .flex_wrap()
                                                .gap(px(8.0))
                                                .children(actions.into_iter().map(
                                                    |(label, act, primary)| {
                                                        let tid_a = tid.clone();
                                                        let btn = Button::new(SharedString::from(
                                                            format!("ta-{act}-{tid_a}"),
                                                        ))
                                                        .h(px(30.0))
                                                        .px(px(12.0))
                                                        .cursor_pointer()
                                                        .label(label)
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.trigger_task_action(
                                                                    tid_a.clone(),
                                                                    act,
                                                                    None,
                                                                    cx,
                                                                );
                                                            },
                                                        ));
                                                        if primary { btn.primary() } else { btn }
                                                    },
                                                )),
                                        ),
                                )
                            })
                            .child(self.render_message_row(
                                root_msg, snap, p, 0, None, false, true, false, cx,
                            ))
                            .child(
                                div()
                                    .px(px(18.0))
                                    .py(px(8.0))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.muted)
                                            .child(if replies.len() == 1 {
                                                "1 reply".to_string()
                                            } else {
                                                format!("{} replies", replies.len())
                                            }),
                                    )
                                    .child(div().flex_1().h(px(1.0)).bg(p.hairline)),
                            )
                            .children(reply_elements),
                    )
                    .vertical_scrollbar(&self.thread_scroll)
                    .when(
                        self.thread_scroll.max_offset().y > px(40.0)
                            && (self.thread_scroll.max_offset().y + self.thread_scroll.offset().y)
                                > px(80.0),
                        |el| {
                            el.child(
                                div()
                                    .id("thread-jump-latest")
                                    .occlude()
                                    .cursor_pointer()
                                    .absolute()
                                    .bottom(px(12.0))
                                    .right(px(20.0))
                                    .px(px(12.0))
                                    .py(px(6.0))
                                    .rounded(px(99.0))
                                    .bg(p.elevated)
                                    .border_1()
                                    .border_color(p.hairline)
                                    .shadow_md()
                                    .hover(|s| s.bg(p.shade_hover).border_color(p.muted))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.bright)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.request_thread_scroll_to_bottom();
                                        cx.notify();
                                    }))
                                    .child(lucide(Lucide::ArrowDown).size(px(12.5)))
                                    .child("Jump to latest"),
                            )
                        },
                    ),
            )
            .when(!typers.is_empty(), |el| {
                let verb = if typers.len() == 1 {
                    "is typing..."
                } else {
                    "are typing..."
                };
                el.child(
                    div()
                        .px(px(16.0))
                        .py(px(5.0))
                        .text_size(px(11.5))
                        .text_color(p.muted)
                        .child(format!("{} {verb}", typers.join(", "))),
                )
            })
            .child(
                div()
                    .px(px(16.0))
                    .pb(px(16.0))
                    .pt(px(8.0))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .when_some(
                        self.render_mention_popup(MentionTarget::Reply, p, cx),
                        |el, popup| el.child(popup),
                    )
                    .child(
                        div()
                            .rounded(px(12.0))
                            .bg(p.elevated)
                            .border_1()
                            .border_color(p.hairline)
                            .p(px(14.0))
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .when(!self.staged_reply_files.is_empty(), |el| {
                                el.child(div().flex().flex_row().flex_wrap().gap(px(6.0)).children(
                                    self.staged_reply_files.iter().enumerate().map(
                                        |(idx, path)| {
                                            let name = path
                                                .file_name()
                                                .and_then(|n| n.to_str())
                                                .unwrap_or("file")
                                                .to_string();
                                            div()
                                                .id(SharedString::from(format!("staged-r-{idx}")))
                                                .cursor_pointer()
                                                .px(px(9.0))
                                                .py(px(4.5))
                                                .rounded(px(6.0))
                                                .bg(p.shade)
                                                .border_1()
                                                .border_color(p.hairline)
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.0))
                                                .text_size(px(11.5))
                                                .text_color(p.bright)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if idx < this.staged_reply_files.len() {
                                                        this.staged_reply_files.remove(idx);
                                                        cx.notify();
                                                    }
                                                }))
                                                .child(name)
                                                .child(
                                                    lucide(Lucide::X)
                                                        .size(px(10.5))
                                                        .text_color(p.faint),
                                                )
                                        },
                                    ),
                                ))
                            })
                            .child(
                                div().cursor_text().child(
                                    Textarea::new(&self.reply_input).px(px(12.0)).py(px(10.0)),
                                ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .id("reply-attach")
                                            .cursor_pointer()
                                            .h(px(30.0))
                                            .px(px(10.0))
                                            .rounded(px(7.0))
                                            .text_color(p.muted)
                                            .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.pick_attachments(true, cx);
                                            }))
                                            .child(lucide(Lucide::Paperclip).size(px(13.0)))
                                            .child(div().text_size(px(11.5)).child("attach")),
                                    )
                                    .child(
                                        Button::new("reply-send-btn")
                                            .primary()
                                            .h(px(32.0))
                                            .px(px(16.0))
                                            .cursor_pointer()
                                            .label("Reply")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_reply(window, cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_board_switcher_menu(&self, p: BoardPalette, cx: &mut Context<Self>) -> AnyElement {
        let boards = self
            .snapshot
            .as_ref()
            .map(|s| s.boards.clone())
            .unwrap_or_default();
        let active_id = self
            .snapshot
            .as_ref()
            .map(|s| s.board.board_id.clone())
            .unwrap_or_else(|| self.active_board.clone());

        div()
            .id("board-switcher-backdrop")
            .occlude()
            .absolute()
            .top(px(46.0))
            .left_0()
            .right_0()
            .bottom_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.board_switcher_open = false;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("board-switcher-menu")
                    .occlude()
                    .absolute()
                    .top(px(4.0))
                    .left(px(118.0))
                    .w(px(268.0))
                    .rounded(px(10.0))
                    .bg(p.elevated)
                    .border_1()
                    .border_color(p.hairline)
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .px(px(12.0))
                            .py(px(8.0))
                            .border_b_1()
                            .border_color(p.hairline)
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.faint)
                            .child("SWITCH BOARD"),
                    )
                    .child(div().p(px(6.0)).flex().flex_col().gap(px(2.0)).children(
                        boards.into_iter().map(|b| {
                            let is_active = b.board_id == active_id;
                            let bid = b.board_id.clone();
                            div()
                                .id(SharedString::from(format!("tb-brd-opt-{}", b.board_id)))
                                .cursor_pointer()
                                .px(px(10.0))
                                .py(px(8.0))
                                .rounded(px(7.0))
                                .bg(if is_active {
                                    p.shade
                                } else {
                                    transparent_black()
                                })
                                .hover(|s| s.bg(p.shade_hover))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, window, cx| {
                                        window.prevent_default();
                                        cx.stop_propagation();
                                        this.switch_board(bid.clone(), cx);
                                    }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .min_w_0()
                                        .child(
                                            lucide(if b.private {
                                                Lucide::Lock
                                            } else {
                                                Lucide::Hash
                                            })
                                            .size(px(13.0))
                                            .text_color(if is_active { p.bright } else { p.muted }),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .text_size(px(12.5))
                                                        .font_weight(if is_active {
                                                            FontWeight::SEMIBOLD
                                                        } else {
                                                            FontWeight::MEDIUM
                                                        })
                                                        .text_color(p.bright)
                                                        .truncate()
                                                        .child(b.name),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(10.0))
                                                        .text_color(p.faint)
                                                        .child(if b.private {
                                                            format!(
                                                                "private E2EE · {}",
                                                                short_id(&b.board_id)
                                                            )
                                                        } else {
                                                            format!(
                                                                "public · {}",
                                                                short_id(&b.board_id)
                                                            )
                                                        }),
                                                ),
                                        ),
                                )
                                .when(is_active, |el| {
                                    el.child(
                                        lucide(Lucide::Check).size(px(14.0)).text_color(p.green),
                                    )
                                })
                        }),
                    ))
                    .child(
                        div()
                            .p(px(6.0))
                            .border_t_1()
                            .border_color(p.hairline)
                            .child(
                                div()
                                    .id("tb-brd-manage")
                                    .cursor_pointer()
                                    .px(px(10.0))
                                    .py(px(7.0))
                                    .rounded(px(7.0))
                                    .text_color(p.muted)
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(7.0))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            window.prevent_default();
                                            cx.stop_propagation();
                                            this.board_switcher_open = false;
                                            this.show_settings(SettingsTab::Boards, cx);
                                        }),
                                    )
                                    .child(lucide(Lucide::Plus).size(px(13.0)))
                                    .child("Create or join board..."),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_quick_jump_modal(&self, p: BoardPalette, cx: &mut Context<Self>) -> AnyElement {
        let items = self.quick_jump_items(cx);

        div()
            .id("quick-jump-backdrop")
            .occlude()
            .absolute()
            .top(px(46.0))
            .left_0()
            .right_0()
            .bottom_0()
            .bg(p.overlay)
            .flex()
            .justify_center()
            .items_start()
            .pt(px(42.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.quick_jump_open = false;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("quick-jump-card")
                    .occlude()
                    .w(px(560.0))
                    .max_h(px(460.0))
                    .rounded(px(12.0))
                    .bg(p.elevated)
                    .border_1()
                    .border_color(p.hairline)
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .px(px(16.0))
                            .py(px(14.0))
                            .border_b_1()
                            .border_color(p.hairline)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .child(tavle_logo().size(px(16.0)).text_color(p.muted))
                            .child(
                                div()
                                    .flex_1()
                                    .cursor_text()
                                    .child(Input::new(&self.quick_jump_input)),
                            )
                            .child(
                                div()
                                    .px(px(7.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(p.shade)
                                    .text_size(px(10.0))
                                    .text_color(p.muted)
                                    .child("ESC"),
                            ),
                    )
                    .child(
                        div()
                            .id("qj-list")
                            .flex_1()
                            .w_full()
                            .min_w_0()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .pl(px(8.0))
                            .pr(px(14.0))
                            .py(px(8.0))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .when(items.is_empty(), |el| {
                                el.child(
                                    div()
                                        .py(px(28.0))
                                        .flex()
                                        .justify_center()
                                        .text_size(px(12.5))
                                        .text_color(p.muted)
                                        .child("No matches"),
                                )
                            })
                            .children(items.into_iter().enumerate().map(|(ix, item)| {
                                let act = item.action.clone();
                                let selected = ix == self.quick_jump_idx;
                                div()
                                    .id(SharedString::from(format!("qji-{}", item.id)))
                                    .cursor_pointer()
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .rounded(px(7.0))
                                    .bg(if selected {
                                        p.shade
                                    } else {
                                        transparent_black()
                                    })
                                    .hover(|s| s.bg(p.shade_hover))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(10.0))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.execute_quick_jump(act.clone(), window, cx);
                                    }))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(10.0))
                                            .min_w_0()
                                            .child(
                                                lucide(item.icon)
                                                    .size(px(14.0))
                                                    .text_color(p.muted),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.bright)
                                                    .truncate()
                                                    .child(item.title),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(p.faint)
                                            .flex_shrink_0()
                                            .child(item.subtitle),
                                    )
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_shortcuts_modal(&self, p: BoardPalette, cx: &mut Context<Self>) -> AnyElement {
        #[cfg(target_os = "macos")]
        const SHORTCUTS: &[(&str, &str)] = &[
            ("⌘K / ⌘P", "Quick switcher & command palette"),
            ("⌘F", "Filter messages in current view"),
            ("⌘N", "Focus message composer"),
            ("⌘B", "Toggle left sidebar"),
            (
                "⌘1 / 2 / 3 / 4",
                "Jump to Activity / Tasks / Inbox / Settings",
            ),
            ("⌘,", "Open Settings"),
            ("⌥↑ / ⌥↓  or  ⌘[ / ]", "Previous / Next channel"),
            ("⌘R", "Force Iroh P2P sync & refresh"),
            ("⌘⇧L", "Toggle Light / Dark theme"),
            ("⌘/  or  F1", "Show / hide keyboard shortcuts"),
            ("Enter / Shift+Enter", "Send message / insert newline"),
            ("Escape", "Close modal, edit, filter, or thread pane"),
            ("⌘W / ⌘Q", "Close thread or window / Quit"),
        ];
        #[cfg(not(target_os = "macos"))]
        const SHORTCUTS: &[(&str, &str)] = &[
            ("Ctrl+K / Ctrl+P", "Quick switcher & command palette"),
            ("Ctrl+F", "Filter messages in current view"),
            ("Ctrl+N", "Focus message composer"),
            ("Ctrl+B", "Toggle left sidebar"),
            (
                "Ctrl+1 / 2 / 3 / 4",
                "Jump to Activity / Tasks / Inbox / Settings",
            ),
            ("Ctrl+,", "Open Settings"),
            ("Alt+↑ / Alt+↓  or  Ctrl+[ / ]", "Previous / Next channel"),
            ("Ctrl+R", "Force Iroh P2P sync & refresh"),
            ("Ctrl+Shift+L", "Toggle Light / Dark theme"),
            ("Ctrl+/  or  F1", "Show / hide keyboard shortcuts"),
            ("Enter / Shift+Enter", "Send message / insert newline"),
            ("Escape", "Close modal, edit, filter, or thread pane"),
            ("Ctrl+W / Ctrl+Q", "Close thread or window / Quit"),
        ];

        div()
            .id("shortcuts-backdrop")
            .occlude()
            .absolute()
            .top(px(46.0))
            .left_0()
            .right_0()
            .bottom_0()
            .bg(p.overlay)
            .flex()
            .justify_center()
            .items_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.shortcuts_open = false;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("shortcuts-card")
                    .occlude()
                    .w(px(520.0))
                    .rounded(px(12.0))
                    .bg(p.elevated)
                    .border_1()
                    .border_color(p.hairline)
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .px(px(16.0))
                            .py(px(12.0))
                            .border_b_1()
                            .border_color(p.hairline)
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(tavle_logo().size(px(16.0)).text_color(p.bright))
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.bright)
                                            .child("Keyboard Shortcuts"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("close-shortcuts")
                                    .cursor_pointer()
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .rounded(px(5.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(p.muted)
                                    .hover(|s| s.bg(p.shade_hover).text_color(p.bright))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.shortcuts_open = false;
                                        cx.notify();
                                    }))
                                    .child(lucide(Lucide::X).size(px(13.0))),
                            ),
                    )
                    .child(div().p(px(12.0)).flex().flex_col().gap(px(6.0)).children(
                        SHORTCUTS.iter().map(|(keys, desc)| {
                            div()
                                .px(px(6.0))
                                .py(px(4.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(12.0))
                                .child(div().text_size(px(12.0)).text_color(p.dim).child(*desc))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(7.0))
                                        .py(px(2.0))
                                        .rounded(px(5.0))
                                        .bg(p.shade)
                                        .border_1()
                                        .border_color(p.hairline)
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.bright)
                                        .child(*keys),
                                )
                        }),
                    )),
            )
            .into_any_element()
    }
}

fn format_perm_val(val: &serde_json::Value) -> String {
    if let Some(s) = val.as_str() {
        return match s {
            "all" => "all (manage)".to_string(),
            "none" => "deny".to_string(),
            other => other.to_string(),
        };
    }
    if let Some(arr) = val.as_array() {
        let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
        if items.is_empty() {
            return "none".to_string();
        }
        return items.join(", ");
    }
    val.to_string()
}

fn format_grant_principals(
    principals: &[serde_json::Value],
    members: &[serde_json::Value],
) -> String {
    principals
        .iter()
        .map(|p| {
            let kind = p.get("kind").and_then(|v| v.as_str()).unwrap_or("unknown");
            match kind {
                "all-users" => "All members".to_string(),
                "everyone" => "Everyone".to_string(),
                "all-apps" => "All apps".to_string(),
                "all-projects" => "All projects".to_string(),
                "user" => {
                    let uid = p.get("userId").and_then(|v| v.as_str()).unwrap_or("");
                    let handle = members
                        .iter()
                        .find(|m| {
                            m.get("pubkey")
                                .and_then(|v| v.as_str())
                                .is_some_and(|pk| pk.eq_ignore_ascii_case(uid))
                        })
                        .and_then(|m| m.get("handle").and_then(|v| v.as_str()));
                    match handle {
                        Some(h) => format!("@{h}"),
                        None => short_id(uid),
                    }
                }
                other => other.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn task_badge_colors(state: &str, p: BoardPalette) -> (Hsla, Hsla) {
    match state {
        "ready" => (p.green_soft, p.green),
        "claimed" => (p.blue_soft, p.blue),
        "completed" => (p.shade, p.muted),
        "failed" | "blocked" | "canceled" => (p.red_soft, p.red),
        _ => (p.shade, p.amber),
    }
}

fn task_state_icon(state: &str) -> Lucide {
    match state {
        "completed" => Lucide::CircleCheck,
        "claimed" => Lucide::Zap,
        "waiting" => Lucide::Clock,
        "failed" | "blocked" => Lucide::CircleAlert,
        _ => Lucide::Square,
    }
}

fn task_root_ids(snap: &BoardSnapshot) -> std::collections::HashSet<&str> {
    snap.messages
        .iter()
        .filter(|m| !m.deleted && m.task.is_some())
        .map(|m| m.msg_id.as_str())
        .collect()
}

fn is_task_message(m: &FoldedMessage, task_roots: &std::collections::HashSet<&str>) -> bool {
    m.task.is_some() || m.re.as_deref().is_some_and(|re| task_roots.contains(re))
}

fn is_scroll_near_bottom(handle: &ScrollHandle) -> bool {
    let max_y = handle.max_offset().y;
    if max_y <= px(4.0) {
        return true;
    }
    (max_y + handle.offset().y) <= px(80.0)
}

fn thread_reply_count(snap: &BoardSnapshot, root_id: &str) -> usize {
    snap.messages
        .iter()
        .filter(|m| !m.deleted && m.re.as_deref() == Some(root_id))
        .count()
}

fn channel_chat_message_count(snap: &BoardSnapshot, channel: &str) -> i64 {
    let task_roots = task_root_ids(snap);
    snap.messages
        .iter()
        .filter(|m| !m.deleted && m.channel == channel && !is_task_message(m, &task_roots))
        .count() as i64
}

impl Render for TavleApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(windows)]
        atlify_gpui::apply_window_icon(window, self.dark_mode);
        if self.feed_scroll_passes > 0 {
            self.feed_scroll.scroll_to_bottom();
            self.feed_scroll_passes -= 1;
            if self.feed_scroll_passes > 0 {
                let entity = cx.entity().downgrade();
                window.on_next_frame(move |_, cx| {
                    let _ = entity.update(cx, |_, cx| cx.notify());
                });
            }
        }
        if self.thread_scroll_passes > 0 && self.open_thread.is_some() {
            self.thread_scroll.scroll_to_bottom();
            self.thread_scroll_passes -= 1;
            if self.thread_scroll_passes > 0 {
                let entity = cx.entity().downgrade();
                window.on_next_frame(move |_, cx| {
                    let _ = entity.update(cx, |_, cx| cx.notify());
                });
            }
        }

        let p = BoardPalette::for_mode(self.dark_mode);
        let radii = window_corner_radii(window, cx);
        let thread_open = self.open_thread.clone();
        let root_font = make_font(
            atlify_gpui::FONT_FAMILY.into(),
            self.font_fallbacks.clone(),
            FontWeight::NORMAL,
        );

        let center_body: AnyElement = match &self.view {
            ActiveView::Activity | ActiveView::Channel(_) | ActiveView::DirectMessage(_) => {
                self.render_feed_view(p, cx).into_any_element()
            }
            ActiveView::Tasks => self.render_tasks_view(p, cx).into_any_element(),
            ActiveView::Inbox => self.render_inbox_view(p, cx).into_any_element(),
            ActiveView::Settings => self.render_settings_view(p, cx).into_any_element(),
        };

        let main_split = h_resizable("workspace-split")
            .child(
                resizable_panel()
                    .size(px(240.0))
                    .size_range(px(180.0)..px(360.0))
                    .visible(!self.sidebar_collapsed)
                    .child(self.render_sidebar(p, cx)),
            )
            .child(
                resizable_panel().size_range(px(360.0)..px(4000.0)).child(
                    div()
                        .size_full()
                        .min_w_0()
                        .overflow_hidden()
                        .bg(p.bg)
                        .flex()
                        .flex_col()
                        .min_h_0()
                        .child(self.render_center_header(p, cx))
                        .when(
                            self.search_open && !matches!(self.view, ActiveView::Settings),
                            |col| col.child(self.render_shared_filter_bar(p, cx)),
                        )
                        .child(center_body),
                ),
            )
            .child(
                resizable_panel()
                    .size(px(440.0))
                    .size_range(px(340.0)..px(680.0))
                    .visible(thread_open.is_some())
                    .child(if let Some(ref tid) = thread_open {
                        self.render_thread_pane(tid, p, cx)
                    } else {
                        div().size_full().into_any_element()
                    }),
            );

        div()
            .id("tavle-root")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &QuickJump, window, cx| {
                this.toggle_quick_jump(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.sidebar_collapsed = !this.sidebar_collapsed;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleTheme, window, cx| {
                this.toggle_theme(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SyncNow, _, cx| {
                this.trigger_sync(cx);
            }))
            .on_action(cx.listener(|this, _: &EscapeAction, window, cx| {
                this.handle_escape(window, cx);
            }))
            .on_action(cx.listener(|this, _: &QuitApp, _, cx| {
                this.apply_staged_update_silently();
                cx.quit();
            }))
            .relative()
            .size_full()
            .overflow_hidden()
            .rounded_tl(radii.top_left)
            .rounded_tr(radii.top_right)
            .rounded_bl(radii.bottom_left)
            .rounded_br(radii.bottom_right)
            .bg(p.bg)
            .text_color(p.bright)
            .font(root_font)
            .flex()
            .flex_col()
            .child(self.render_titlebar(p, cx))
            .child(div().flex_1().min_h_0().w_full().child(main_split))
            .when(self.board_switcher_open, |el| {
                el.child(self.render_board_switcher_menu(p, cx))
            })
            .when(self.quick_jump_open, |el| {
                el.child(self.render_quick_jump_modal(p, cx))
            })
            .when(self.shortcuts_open, |el| {
                el.child(self.render_shortcuts_modal(p, cx))
            })
            .when_some(self.toast.clone(), |el, (msg, is_err)| {
                el.child(
                    div()
                        .absolute()
                        .bottom(px(18.0))
                        .right(px(18.0))
                        .px(px(12.0))
                        .py(px(8.0))
                        .rounded(px(8.0))
                        .bg(if is_err { p.red } else { p.accent })
                        .text_color(if is_err {
                            rgb(0xffffff).into()
                        } else {
                            p.label_on_accent
                        })
                        .shadow_md()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .child(msg),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::component::Root;
    use gpui_kit::{AppContext as _, TestAppContext};
    use tavle_core::{BoardEngine, NodeConfig, PostInput, TaskCreateInput};

    use super::{ActiveView, TavleApp};
    use crate::backend::UiBackend;

    // GPUI's deterministic scheduler requires even the wake of a UI task to
    // originate on the test thread. Drive the fixture's Tokio work there too.
    fn fixture_runtime() -> Arc<tokio::runtime::Runtime> {
        Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
        )
    }

    #[gpui_kit::test]
    async fn gpui_inspector_renders_native_chrome_quick_jump_and_views(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let rt = fixture_runtime();

        let (backend, snap, root_msg_id, task_msg_id) = rt.block_on(async {
            let mut cfg = NodeConfig::local_only(dir.path());
            cfg.handle = Some("alice".into());
            cfg.default_board = Some("engineering".into());
            let engine = BoardEngine::open(cfg).await.unwrap();
            let post = engine
                .post(
                    "engineering",
                    PostInput {
                        channel: "general".into(),
                        text: "Hello **native** GPUI with `code` & 🚀🔥".into(),
                        labels: Default::default(),
                        attachments: vec![],
                        profile: Some("agy/architect".into()),
                        client_id: None,
                    },
                )
                .await
                .unwrap();
            let _ = engine
                .set_typing("engineering", &post.msg_id, Some("typing".into()), None)
                .await
                .unwrap();
            assert_eq!(engine.list_typing("engineering").await.unwrap().len(), 1);
            let _ = engine
                .reply(
                    "engineering",
                    tavle_core::ReplyInput {
                        re: post.msg_id.clone(),
                        text: "Long thread reply to verify wrapping, scrollbar gutter clearance, and automatic typing-clear on send without ever overflowing horizontally off-screen.".into(),
                        labels: Default::default(),
                        attachments: vec![],
                        profile: None,
                    },
                )
                .await
                .unwrap();
            // Typing indicator must be cleared automatically on send!
            assert!(engine.list_typing("engineering").await.unwrap().is_empty());

            let _ = engine
                .toggle_reaction("engineering", &post.msg_id, "🚀", None)
                .await
                .unwrap();
            let task_msg = engine
                .create_task(
                    "engineering",
                    TaskCreateInput {
                        channel: "work".into(),
                        text: "Ship native GPUI desktop polish".into(),
                        labels: Default::default(),
                        attachments: vec![],
                        needs: vec![],
                        assigned_for: None,
                        profile: None,
                        claim: false,
                        lease_s: None,
                    },
                )
                .await
                .unwrap();
            // Internal board.task label must be protected from manual label deletion!
            assert!(
                engine
                    .set_labels(
                        "engineering",
                        &task_msg.msg_id,
                        Default::default(),
                        vec!["board.task".into()],
                        None,
                    )
                    .await
                    .is_err()
            );
            // Verify task assignment + complete + reopen lifecycle
            let assigned = engine
                .assign_task(
                    "engineering",
                    &task_msg.msg_id,
                    Some("alice/agy/architect".into()),
                    Some("agy/pm"),
                )
                .await
                .unwrap();
            assert_eq!(
                assigned.task.as_ref().and_then(|t| t.assigned_for.as_deref()),
                Some("alice/agy/architect")
            );
            let _ = engine
                .claim_task("engineering", &task_msg.msg_id, Some(60), Some("agy/architect"))
                .await
                .unwrap();
            let done = engine
                .complete_task(
                    "engineering",
                    &task_msg.msg_id,
                    Some("Polished".into()),
                    Some("agy/architect"),
                )
                .await
                .unwrap();
            assert_eq!(done.task.as_ref().map(|t| t.state.as_str()), Some("completed"));
            let reopened = engine
                .reopen_task("engineering", &task_msg.msg_id, None)
                .await
                .unwrap();
            assert_eq!(reopened.task.as_ref().map(|t| t.state.as_str()), Some("ready"));
            let snap = engine.board_snapshot("engineering").await.unwrap();
            (
                UiBackend::from_engine(engine, "engineering"),
                snap,
                post.msg_id,
                task_msg.msg_id,
            )
        });

        cx.update(|cx| {
            gpui_kit::init(cx);
            super::register_keybindings(cx);
        });

        let app_handle = std::rc::Rc::new(std::cell::RefCell::new(None));
        let app_slot = app_handle.clone();
        let view_rt = rt.clone();
        let (_window, vcx) = cx.add_window_view(move |window, cx| {
            let view = cx
                .new(|cx| TavleApp::new_for_test(view_rt, backend, Some(snap), false, window, cx));
            *app_slot.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });

        let app_entity = app_handle.borrow().clone().unwrap();

        for view in [
            ActiveView::Activity,
            ActiveView::Channel("general".into()),
            ActiveView::Tasks,
            ActiveView::Inbox,
            ActiveView::Settings,
        ] {
            vcx.update(|window, cx| {
                app_entity.update(cx, |app, cx| {
                    app.set_view(view.clone(), cx);
                });
                window.refresh();
            });
        }

        vcx.update(|window, cx| {
            app_entity.update(cx, |app, cx| {
                app.open_thread_and_focus(root_msg_id.clone(), window, cx);
                app.react_picker_msg = Some(format!("f-{root_msg_id}"));
                app.hovered_msg_row = Some(format!("f-{root_msg_id}"));
                window.refresh();
                app.react_picker_msg = None;
                app.hovered_msg_row = None;
                app.start_editing_message(root_msg_id.clone(), "Edited text".into(), window, cx);
                // Verify Ctrl+P opens Quick Jump, Down cycles selection, Escape closes it
                let ctrl_p = gpui_kit::Keystroke::parse("ctrl-p").unwrap();
                assert!(app.handle_global_keystroke(&ctrl_p, window, cx));
                assert!(app.quick_jump_open);
                let down = gpui_kit::Keystroke::parse("down").unwrap();
                assert!(app.handle_global_keystroke(&down, window, cx));
                assert_eq!(app.quick_jump_idx, 1);
                let esc = gpui_kit::Keystroke::parse("escape").unwrap();
                assert!(app.handle_global_keystroke(&esc, window, cx));
                assert!(!app.quick_jump_open);
                // Verify Ctrl+F opens in-view filter bar
                let ctrl_f = gpui_kit::Keystroke::parse("ctrl-f").unwrap();
                assert!(app.handle_global_keystroke(&ctrl_f, window, cx));
                assert!(app.search_open);
                // Verify Ctrl+2 jumps to Tasks, Ctrl+Shift+L toggles dark theme, Ctrl+/ opens shortcuts
                let ctrl_2 = gpui_kit::Keystroke::parse("ctrl-2").unwrap();
                assert!(app.handle_global_keystroke(&ctrl_2, window, cx));
                assert_eq!(app.view, ActiveView::Tasks);
                let ctrl_shift_l = gpui_kit::Keystroke::parse("ctrl-shift-l").unwrap();
                assert!(app.handle_global_keystroke(&ctrl_shift_l, window, cx));
                assert!(app.dark_mode);
                let ctrl_slash = gpui_kit::Keystroke::parse("ctrl-/").unwrap();
                assert!(app.handle_global_keystroke(&ctrl_slash, window, cx));
                assert!(app.shortcuts_open);
                app.handle_escape(window, cx);
                assert!(!app.shortcuts_open);
                // Verify @mention and #channel autocomplete popup + Tab completion
                app.composer_input.update(cx, |s, cx| {
                    s.set_value("hey @agy".to_string(), window, cx);
                });
                app.update_mention_popup(super::MentionTarget::Composer, cx);
                assert!(app.mention_popup.is_some());
                let cands = app.mention_candidates(cx);
                assert!(cands.iter().any(|c| c.display == "@agy/architect"));
                let tab = gpui_kit::Keystroke::parse("tab").unwrap();
                assert!(app.handle_global_keystroke(&tab, window, cx));
                assert!(app.mention_popup.is_none());
                let completed = app.composer_input.read(cx).value().to_string();
                assert_eq!(completed, "hey @agy/architect");
                assert!(!completed.ends_with(' '));
                assert_eq!(app.composer_input.read(cx).cursor(), completed.len());
                // Verify clickable #channel and message/task permalink navigation
                app.handle_tavle_link("tavle://channel/work", window, cx);
                assert_eq!(app.view, ActiveView::Channel("work".into()));
                app.open_thread = None;
                app.handle_tavle_link(&format!("tavle://msg/{root_msg_id}"), window, cx);
                assert_eq!(app.view, ActiveView::Channel("general".into()));
                assert_eq!(app.open_thread.as_deref(), Some(root_msg_id.as_str()));
                // Task permalink routes to dedicated Tasks view instead of channel chat
                app.open_thread = None;
                app.handle_tavle_link(&format!("tavle://msg/{task_msg_id}"), window, cx);
                assert_eq!(app.view, ActiveView::Tasks);
                assert_eq!(app.open_thread.as_deref(), Some(task_msg_id.as_str()));
                // Tasks are excluded from chat channel message counts
                if let Some(s) = &app.snapshot {
                    assert_eq!(super::channel_chat_message_count(s, "work"), 0);
                    assert_eq!(super::channel_chat_message_count(s, "general"), 2);
                }
                // Verify modal toggles open on 1st call and close cleanly on 2nd call
                app.toggle_board_switcher(cx);
                assert!(app.board_switcher_open);
                app.toggle_board_switcher(cx);
                assert!(!app.board_switcher_open);

                app.toggle_shortcuts(cx);
                assert!(app.shortcuts_open);
                app.toggle_shortcuts(cx);
                assert!(!app.shortcuts_open);

                app.toggle_quick_jump(window, cx);
                assert!(app.quick_jump_open);
                app.toggle_quick_jump(window, cx);
                assert!(!app.quick_jump_open);

                app.set_view(ActiveView::Channel("general".into()), cx);
                app.toggle_settings(cx);
                assert_eq!(app.view, ActiveView::Settings);
                app.toggle_settings(cx);
                assert_eq!(app.view, ActiveView::Channel("general".into()));

                // Verify @mention name-clash disambiguation when two peers host the same agent name
                if let Some(ref mut snap_mut) = app.snapshot {
                    snap_mut.actors.push(tavle_storage::fold::FoldedActor {
                        id: "atlify-board:user:bobpk+agy/architect".into(),
                        kind: "agent".into(),
                        handle: "bob/agy/architect".into(),
                        name: "agy/architect".into(),
                        avatar: None,
                        via: Some(serde_json::json!({
                            "id": "atlify-board:user:bobpk",
                            "name": "bob",
                            "handle": "bob",
                        })),
                        platform: None,
                        person: None,
                        host: false,
                        verified: true,
                        delegation_can: None,
                    });
                }
                app.composer_input.update(cx, |s, cx| {
                    s.set_value("ping @arch".to_string(), window, cx);
                });
                app.update_mention_popup(super::MentionTarget::Composer, cx);
                let clash_cands = app.mention_candidates(cx);
                assert!(
                    clash_cands
                        .iter()
                        .any(|c| c.display == "@alice/agy/architect")
                );
                assert!(
                    clash_cands
                        .iter()
                        .any(|c| c.display == "@bob/agy/architect")
                );

                // Verify Inbox defaults to Unread, Ctrl+F stays on Inbox, and marking read immediately clears it
                app.set_view(ActiveView::Inbox, cx);
                assert_eq!(app.inbox_tab, super::InboxTab::Unread);
                app.search_open = false;
                let ctrl_f_inb = gpui_kit::Keystroke::parse("ctrl-f").unwrap();
                assert!(app.handle_global_keystroke(&ctrl_f_inb, window, cx));
                assert_eq!(app.view, ActiveView::Inbox);
                assert!(app.search_open);
                if let Some(first_unread) = app.snapshot.as_ref().and_then(|s| {
                    s.inbox
                        .iter()
                        .find(|i| i.unread)
                        .map(|i| i.thread_id.clone())
                }) {
                    app.trigger_mark_read(first_unread.clone(), true, cx);
                    assert!(
                        !app.snapshot
                            .as_ref()
                            .unwrap()
                            .inbox
                            .iter()
                            .find(|i| i.thread_id == first_unread)
                            .unwrap()
                            .unread
                    );
                }

                // Verify TitleBar board switcher menu opens and switches boards cleanly
                app.toggle_board_switcher(cx);
                window.refresh();
                app.switch_board("default".into(), cx);
                assert!(!app.board_switcher_open);
                assert_eq!(app.active_board, "default");
            });
            window.refresh();
        });
        // Drain the snapshot requested by switch_board before dropping the window.
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
        assert_eq!(
            vcx.read(|cx| app_entity.read(cx).active_board.clone()),
            "default"
        );
    }

    #[gpui_kit::test]
    async fn thread_drawer_auto_scrolls_to_bottom_on_open_and_on_new_replies(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let rt = fixture_runtime();

        let (engine, snap, root_msg_id) = rt.block_on(async {
            let mut cfg = NodeConfig::local_only(dir.path());
            cfg.handle = Some("alice".into());
            cfg.default_board = Some("engineering".into());
            let engine = BoardEngine::open(cfg).await.unwrap();
            let post = engine
                .post(
                    "engineering",
                    PostInput {
                        channel: "general".into(),
                        text: "Long thread root".into(),
                        labels: Default::default(),
                        attachments: vec![],
                        profile: None,
                        client_id: None,
                    },
                )
                .await
                .unwrap();
            for i in 1..=28 {
                let _ = engine
                    .reply(
                        "engineering",
                        tavle_core::ReplyInput {
                            re: post.msg_id.clone(),
                            text: format!(
                                "Reply #{i}: verifying sticky bottom auto-scroll inside thread drawer"
                            ),
                            labels: Default::default(),
                            attachments: vec![],
                            profile: None,
                        },
                    )
                    .await
                    .unwrap();
            }
            let snap = engine.board_snapshot("engineering").await.unwrap();
            (engine, snap, post.msg_id)
        });

        let backend = UiBackend::from_engine(engine.clone(), "engineering");
        cx.update(|cx| {
            gpui_kit::init(cx);
            super::register_keybindings(cx);
        });

        let app_handle = std::rc::Rc::new(std::cell::RefCell::new(None));
        let app_slot = app_handle.clone();
        let view_rt = rt.clone();
        let (_window, vcx) = cx.add_window_view(move |window, cx| {
            let view = cx
                .new(|cx| TavleApp::new_for_test(view_rt, backend, Some(snap), false, window, cx));
            *app_slot.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });

        let app_entity = app_handle.borrow().clone().unwrap();

        // 1. Opening a long thread must scroll all the way to the bottom
        vcx.update(|window, cx| {
            app_entity.update(cx, |app, cx| {
                app.open_thread_and_focus(root_msg_id.clone(), window, cx);
            });
            window.refresh();
        });
        vcx.update(|window, _| {
            window.refresh();
        });
        let (max_before, off_before) = vcx.read(|cx| {
            let app = app_entity.read(cx);
            (
                app.thread_scroll.max_offset().y,
                app.thread_scroll.offset().y,
            )
        });
        assert!(
            max_before > gpui_kit::px(100.0),
            "expected overflowing thread drawer, got max_offset={max_before:?}"
        );
        assert!(
            (max_before + off_before) <= gpui_kit::px(2.0),
            "thread must auto-scroll to bottom on open: max={max_before:?}, offset={off_before:?}"
        );

        // 2. Incoming reply while pinned at bottom must auto-scroll to the new bottom
        let snap_after_reply = {
            let eng = engine.clone();
            let rid = root_msg_id.clone();
            rt.block_on(async move {
                let _ = eng
                    .reply(
                        "engineering",
                        tavle_core::ReplyInput {
                            re: rid,
                            text: "Brand new reply #29 arriving while pinned at bottom".into(),
                            labels: Default::default(),
                            attachments: vec![],
                            profile: None,
                        },
                    )
                    .await
                    .unwrap();
                eng.board_snapshot("engineering").await.unwrap()
            })
        };
        vcx.update(|window, cx| {
            app_entity.update(cx, |app, cx| {
                app.apply_snapshot(snap_after_reply);
                cx.notify();
            });
            window.refresh();
        });
        vcx.update(|window, _| {
            window.refresh();
        });
        let (max_after, off_after) = vcx.read(|cx| {
            let app = app_entity.read(cx);
            (
                app.thread_scroll.max_offset().y,
                app.thread_scroll.offset().y,
            )
        });
        assert!(max_after > max_before);
        assert!(
            (max_after + off_after) <= gpui_kit::px(2.0),
            "thread must stay pinned to bottom on incoming reply: max={max_after:?}, offset={off_after:?}"
        );

        // 3. If the user manually scrolls up to the top, an incoming reply must NOT yank them down
        let snap_scrolled_up = {
            let eng = engine.clone();
            let rid = root_msg_id.clone();
            rt.block_on(async move {
                let _ = eng
                    .reply(
                        "engineering",
                        tavle_core::ReplyInput {
                            re: rid,
                            text: "Reply #30 arriving while user scrolled up".into(),
                            labels: Default::default(),
                            attachments: vec![],
                            profile: None,
                        },
                    )
                    .await
                    .unwrap();
                eng.board_snapshot("engineering").await.unwrap()
            })
        };
        vcx.update(|window, cx| {
            app_entity.update(cx, |app, cx| {
                app.thread_scroll
                    .set_offset(gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(0.0)));
                app.apply_snapshot(snap_scrolled_up);
                cx.notify();
            });
            window.refresh();
        });
        let off_top = vcx.read(|cx| app_entity.read(cx).thread_scroll.offset().y);
        assert!(
            off_top.abs() <= gpui_kit::px(2.0),
            "incoming reply should not yank user down when scrolled up: offset={off_top:?}"
        );
    }
}
