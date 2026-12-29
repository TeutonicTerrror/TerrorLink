use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use gpui::{
    actions, div, img, linear_color_stop, linear_gradient, prelude::*, px, relative, Animation,
    AnimationExt, AnyElement, App, ClickEvent, Context, CursorStyle, Div, Entity, ExternalPaths,
    FocusHandle, Focusable, FontWeight, Image, ImageFormat, KeyBinding, ObjectFit,
    PathPromptOptions, ResizeEdge, ScrollHandle, SharedString, Task, Window,
};
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::client;
use crate::config::{self, Config};
use crate::events::{ClientEvent, ConnStatus, HostEvent};
use crate::platform::{self, Hotkey, KeyEvent, KeyHook, TrayAction};
use crate::protocol::{
    self, Attachment, ClientCommand, HostSettings, Message, ReplyRef, ServerEvent,
    MAX_ATTACHMENT_BYTES, MAX_HISTORY, MAX_USERNAME_LEN,
};
use crate::server::{self, ServerHandle};
use crate::theme::{self, glow, name_color, shadow_lg, shadow_md, shadow_sm, theme};
use crate::tunnel;
use crate::ui::icons::{icon, Icon};
use crate::ui::text_input::{Paste, Submit, TextInput};
use crate::ui::{
    avatar, button, card, icon_button, key_cap, progress_bar, section_label, small_button,
    status_dot, toggle_row, ButtonKind,
};
use crate::updater;

actions!(terrorlink, [CloseModal]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", CloseModal, None)]);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Chat,
    Host,
    Settings,
    Notes,
    Changelog,
    Gifs,
}

struct Gif {
    preview: Arc<Image>,
    url: String,
}

struct CachedImage {
    image: Arc<Image>,
    width: f32,
    height: f32,
}

#[derive(Default)]
struct OverlayState {
    enabled: bool,
    active: bool,
    buffer: String,
    select_all: bool,
    restore_hidden: bool,
}

#[derive(Default)]
struct KeyState {
    ctrl: bool,
    shift: bool,
    alt: bool,
    latched: HashSet<u32>,
}

struct Inputs {
    invite: Entity<TextInput>,
    username: Entity<TextInput>,
    composer: Entity<TextInput>,
    notes: Entity<TextInput>,
    gif_search: Entity<TextInput>,
    broadcast: Entity<TextInput>,
    port: Entity<TextInput>,
    hotkeys: Vec<Entity<TextInput>>,
    macro_keys: Vec<Entity<TextInput>>,
    macro_texts: Vec<Entity<TextInput>>,
}

const HOTKEY_LABELS: [(&str, &str); 6] = [
    (
        "Show / hide window",
        "A bare key is ignored while you type in a text box",
    ),
    (
        "Focus TerrorLink",
        if cfg!(target_os = "linux") {
            "Use when a full-screen app captures the pointer. Press again from an empty typing overlay to focus TerrorLink."
        } else {
            "Opens the overlay instead when overlay mode is on"
        },
    ),
    ("Host panel", ""),
    ("Settings", ""),
    ("Copy invite link", ""),
    ("Start / stop hosting", ""),
];

pub struct TerrorLinkApp {
    config: Config,
    runtime: Arc<Runtime>,
    hwnd: isize,
    focus: FocusHandle,
    host_tx: UnboundedSender<HostEvent>,
    client_tx: UnboundedSender<ClientCommand>,
    key_hook: Option<KeyHook>,
    portal_task: Option<tokio::task::JoinHandle<()>>,
    enabling_keyboard: bool,
    pending_focus: Option<u32>,
    tray: Option<platform::Tray>,
    status: ConnStatus,
    connected_to: String,
    messages: Vec<Message>,
    users: Vec<String>,
    host_settings: HostSettings,
    server: Option<ServerHandle>,
    tunnel_stop: Option<UnboundedSender<()>>,
    hosting: bool,
    invite: String,
    copy_invite_when_ready: bool,
    host_status: String,
    host_error: Option<String>,
    logs: Vec<String>,
    host_users: Vec<String>,
    cloudflared: Option<String>,
    download: Option<(f32, String)>,
    page: Page,
    pending_attachment: Option<Attachment>,
    replying_to: Option<ReplyRef>,
    gifs: Vec<Gif>,
    gif_status: Option<String>,
    gif_seq: u64,
    gif_query: String,
    update_ready: Option<String>,
    images: HashMap<String, Option<CachedImage>>,
    toast: Option<(SharedString, u64)>,
    toast_seq: u64,
    expanded_image: Option<(Arc<Image>, f32, f32)>,
    changelog: Option<Result<(String, String), String>>,
    settings_note: Option<String>,
    visible: bool,
    key_state: KeyState,
    last_macro: Instant,
    unread: u32,
    overlay: OverlayState,
    logo: Option<Arc<Image>>,
    scroll: ScrollHandle,
    inputs: Inputs,
    _tasks: Vec<Task<()>>,
}

impl TerrorLinkApp {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        config: Config,
        runtime: Arc<Runtime>,
    ) -> Self {
        let (host_tx, host_rx) = mpsc::unbounded_channel();
        let (client_event_tx, client_rx) = mpsc::unbounded_channel();
        let client_tx = client::spawn(&runtime, client_event_tx);
        let (key_tx, key_rx) = mpsc::unbounded_channel();
        let key_hook = platform::start_key_hook(key_tx);
        let (hotkey_tx, hotkey_rx) = mpsc::unbounded_channel();
        if key_hook.is_some() {
            platform::release_portal_shortcuts(&runtime);
        }
        let portal_task = if key_hook.is_none() {
            platform::start_shortcut_portal(
                &runtime,
                Hotkey::ALL
                    .into_iter()
                    .map(|hotkey| (hotkey, binding_for(&config, hotkey).to_string()))
                    .collect(),
                hotkey_tx,
            )
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let mut pointer_events = platform::init_window_manager(&runtime);
        let (tray_tx, tray_rx) = mpsc::unbounded_channel();
        platform::listen_for_second_launch(&runtime, tray_tx.clone());
        let tray =
            theme::render_logo_rgba(32).and_then(|rgba| platform::create_tray(rgba, 32, tray_tx));

        let mut config = config;
        while config.macros.len() < 5 {
            config.macros.push(Default::default());
        }
        config.macros.truncate(5);

        let hwnd = platform::hwnd_of(window);
        platform::round_corners(hwnd);
        window.set_window_title("TerrorLink");
        if config.always_on_top {
            platform::set_topmost(hwnd, true, true);
        }

        let inputs = {
            let mut text = |placeholder: &str, initial: String, max: usize, binding: bool| {
                let placeholder = placeholder.to_string();
                cx.new(|cx| {
                    let input = TextInput::new(window, cx, placeholder, initial).max_len(max);
                    if binding {
                        input.space_disables()
                    } else {
                        input
                    }
                })
            };
            let invite = text(
                "wss://your-room.trycloudflare.com",
                config.invite.clone(),
                512,
                false,
            );
            let username = text("username", config.username.clone(), MAX_USERNAME_LEN, false);
            let port = text("8080", config.port.to_string(), 5, false);
            let hotkeys = [
                config.toggle_key.clone(),
                config.focus_key.clone(),
                config.host_panel_key.clone(),
                config.settings_key.clone(),
                config.copy_invite_key.clone(),
                config.host_toggle_key.clone(),
            ]
            .into_iter()
            .map(|value| text("Control+H", value, 40, true))
            .collect();
            let macro_keys = config
                .macros
                .iter()
                .map(|m| text("key", m.key.clone(), 1, true))
                .collect();
            let macro_texts = config
                .macros
                .iter()
                .map(|m| {
                    text(
                        "Text sent when the key is pressed",
                        m.text.clone(),
                        500,
                        false,
                    )
                })
                .collect();
            let composer = cx.new(|cx| {
                TextInput::new(window, cx, "Message the room…", "")
                    .max_len(protocol::MAX_TEXT_LEN)
                    .bare()
                    .emoji()
                    .multiline()
                    .attach_paste()
                    .commands()
            });
            let broadcast = cx.new(|cx| {
                TextInput::new(window, cx, "Broadcast a host message…", "")
                    .max_len(protocol::MAX_TEXT_LEN)
                    .emoji()
            });
            let notes = cx.new(|cx| TextInput::new(window, cx, "Write anything…", "").notepad(14));
            let gif_search =
                cx.new(|cx| TextInput::new(window, cx, "Search GIPHY…", "").max_len(100));
            Inputs {
                notes,
                gif_search,
                invite,
                username,
                composer,
                broadcast,
                port,
                hotkeys,
                macro_keys,
                macro_texts,
            }
        };

        let mut tasks = vec![
            Self::listen(window, cx, client_rx, Self::on_client_event),
            Self::listen(window, cx, host_rx, Self::on_host_event),
            Self::listen(window, cx, key_rx, Self::on_key_event),
            Self::listen(window, cx, hotkey_rx, Self::on_portal_hotkey),
            Self::listen(window, cx, tray_rx, Self::on_tray),
        ];

        #[cfg(target_os = "linux")]
        tasks.push(cx.spawn_in(window, async move |_, cx| {
            while let Some(event) = pointer_events.recv().await {
                if cx.update(|window, cx| event.dispatch(window, cx)).is_err() {
                    break;
                }
            }
        }));

        let overlay = OverlayState {
            enabled: config.true_overlay,
            ..Default::default()
        };

        tasks.push(cx.spawn_in(window, async move |this, cx| {
            let mut was_foreground = true;
            while this.upgrade().is_some() {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                let applied = this.update_in(cx, |app, window, cx| {
                    let foreground = platform::is_foreground(hwnd, window);
                    if foreground != was_foreground {
                        if !foreground {
                            #[cfg(target_os = "linux")]
                            if app.visible && (app.config.always_on_top || app.overlay.active) {
                                platform::set_topmost(hwnd, true, true);
                            }
                            window.focus(&app.focus);
                        } else if app.visible {
                            app.set_unread(0);
                        }
                        cx.notify();
                    }
                    foreground
                });
                if let Ok(foreground) = applied {
                    was_foreground = foreground;
                }
            }
        }));

        tasks.push(cx.spawn(async move |this, cx| {
            let mut last_seen = String::new();
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(350))
                    .await;
                let Ok(()) = this.update(cx, |app, cx| {
                    let query = app
                        .input_text(&app.inputs.gif_search, cx)
                        .trim()
                        .to_string();
                    if query != last_seen {
                        last_seen = query;
                    } else if app.page == Page::Gifs && query != app.gif_query {
                        app.search_gifs(cx);
                    }
                }) else {
                    break;
                };
            }
        }));

        let this = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |app, cx| app.hide(window, cx)).ok();
            false
        });

        let mut app = Self {
            config,
            runtime,
            hwnd,
            focus: cx.focus_handle(),
            host_tx,
            client_tx,
            key_hook,
            portal_task,
            enabling_keyboard: false,
            pending_focus: None,
            tray,
            status: ConnStatus::Offline,
            connected_to: String::new(),
            messages: Vec::new(),
            users: Vec::new(),
            host_settings: HostSettings::default(),
            server: None,
            tunnel_stop: None,
            hosting: false,
            invite: String::new(),
            copy_invite_when_ready: false,
            host_status: "Idle".into(),
            host_error: None,
            logs: Vec::new(),
            host_users: Vec::new(),
            cloudflared: None,
            download: None,
            page: Page::Chat,
            pending_attachment: None,
            replying_to: None,
            gifs: Vec::new(),
            gif_status: None,
            gif_seq: 0,
            gif_query: String::new(),
            update_ready: None,
            images: HashMap::new(),
            toast: None,
            toast_seq: 0,
            expanded_image: None,
            changelog: None,
            settings_note: None,
            visible: true,
            key_state: KeyState::default(),
            last_macro: Instant::now(),
            unread: 0,
            overlay,
            logo: theme::logo_image(64),
            scroll: ScrollHandle::new(),
            inputs,
            _tasks: tasks,
        };
        if app.key_hook.is_none() {
            app.push_log("[warn] full global hotkeys need keyboard access");
            if platform::CAN_ENABLE_KEYBOARD_ACCESS {
                app.push_toast("Turn on global hotkeys in Settings", cx);
            }
        }
        if app.tray.is_none() {
            app.push_log("[warn] system tray unavailable");
        }
        app.watch_for_updates(cx);
        if app.config.start_hidden && app.tray.is_some() {
            app.hide(window, cx);
        } else {
            window.focus(&app.inputs.invite.focus_handle(cx));
        }
        app
    }

    fn listen<E: 'static>(
        window: &mut Window,
        cx: &mut Context<Self>,
        mut rx: UnboundedReceiver<E>,
        handler: fn(&mut Self, E, &mut Window, &mut Context<Self>),
    ) -> Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = rx.recv().await {
                let mut event = Some(event);
                for _ in 0..200 {
                    if this.upgrade().is_none() {
                        return;
                    }
                    let delivered = this.update_in(cx, |app, window, cx| {
                        if let Some(event) = event.take() {
                            handler(app, event, window, cx);
                        }
                        cx.notify();
                    });
                    if delivered.is_ok() {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(15))
                        .await;
                }
                if event.is_some() {
                    crate::config::append_log(
                        "dropped an event: the window stayed busy for 3 seconds",
                    );
                }
            }
        })
    }

    fn watch_for_updates(&mut self, cx: &mut Context<Self>) {
        if cfg!(debug_assertions) {
            return;
        }
        updater::remove_leftovers();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| loop {
            let result = runtime
                .spawn(updater::check_and_install())
                .await
                .unwrap_or_else(|_| Err("update check crashed".into()));
            let installed = matches!(result, Ok(Some(_)));
            let alive = this.update(cx, |app, cx| match result {
                Ok(Some(version)) => {
                    app.push_log(format!("[update] installed {version}"));
                    app.push_toast(
                        format!("TerrorLink {version} installed. Restart to apply it."),
                        cx,
                    );
                    app.update_ready = Some(version);
                }
                Ok(None) => {}
                Err(error) => app.push_log(format!("[update] {error}")),
            });
            if installed || alive.is_err() {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_secs(6 * 60 * 60))
                .await;
        })
        .detach();
    }

    fn restart_for_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_size(window);
        self.shutdown();
        if updater::restart() {
            cx.quit();
        } else {
            self.push_toast(
                "Could not restart. Reopen TerrorLink to finish updating.",
                cx,
            );
        }
    }

    fn enable_keyboard_access(&mut self, cx: &mut Context<Self>) {
        if self.enabling_keyboard {
            return;
        }
        self.enabling_keyboard = true;
        cx.notify();
        let request = self
            .runtime
            .spawn_blocking(|| platform::enable_keyboard_access().then(platform::retry_key_hook));
        cx.spawn(async move |this, cx| {
            let hook = request.await.ok().flatten().flatten();
            this.update(cx, |app, cx| {
                app.enabling_keyboard = false;
                match hook {
                    Some(hook) => {
                        if let Some(task) = app.portal_task.take() {
                            task.abort();
                        }
                        platform::release_portal_shortcuts(&app.runtime);
                        app.key_hook = Some(hook);
                        app.push_log("[hotkeys] keyboard access enabled");
                        app.push_toast("Global hotkeys are on", cx);
                    }
                    None => app.push_toast("Global hotkeys were not turned on", cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn push_toast(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.toast_seq += 1;
        let id = self.toast_seq;
        self.toast = Some((text.into(), id));
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            this.update(cx, |app, cx| {
                if app.toast.as_ref().map(|(_, current)| *current) == Some(id) {
                    app.toast = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn push_log(&mut self, line: impl Into<String>) {
        let line = line.into();
        config::append_log(&line);
        self.logs.push(line);
        if self.logs.len() > 300 {
            self.logs.remove(0);
        }
    }

    fn push_local(&mut self, text: impl Into<String>) {
        self.push_local_as("system", text);
    }

    fn push_local_as(&mut self, kind: &str, text: impl Into<String>) {
        let message = Message {
            id: uuid::Uuid::new_v4().to_string(),
            kind: kind.into(),
            from: "system".into(),
            text: text.into(),
            ts: protocol::now_ms(),
            ..Default::default()
        };
        self.upsert_message(message);
    }

    fn at_bottom(&self) -> bool {
        let offset = self.scroll.offset();
        let max = self.scroll.max_offset();
        -offset.y >= max.height - px(48.)
    }

    fn set_unread(&mut self, unread: u32) {
        let changed = unread.min(10) != self.unread.min(10);
        self.unread = unread;
        if changed {
            if let Some(tray) = &self.tray {
                tray.set_unread(unread);
            }
            platform::set_taskbar_unread(self.hwnd, unread);
        }
    }

    fn upsert_message(&mut self, message: Message) -> bool {
        let stick = self.at_bottom();
        let existing = self
            .messages
            .iter_mut()
            .find(|existing| !message.id.is_empty() && existing.id == message.id);
        let new = existing.is_none();
        if let Some(existing) = existing {
            self.images.remove(&message.id);
            *existing = message;
        } else {
            self.messages.push(message);
            while self.messages.len() > MAX_HISTORY {
                let removed = self.messages.remove(0);
                self.images.remove(&removed.id);
            }
        }
        if stick {
            self.scroll.scroll_to_bottom();
        }
        new
    }

    fn copy_text(&mut self, text: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_string()));
        platform::copy_to_system_clipboard(&self.runtime, text);
        self.push_toast("Copied to clipboard", cx);
    }

    fn room_label(&self) -> String {
        if self.connected_to.is_empty() {
            return "Not connected".into();
        }
        let with_scheme = if self.connected_to.contains("://") {
            self.connected_to.clone()
        } else {
            format!("wss://{}", self.connected_to)
        };
        url::Url::parse(&with_scheme)
            .ok()
            .and_then(|url| {
                url.host_str().map(|host| match url.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host.to_string(),
                })
            })
            .unwrap_or_else(|| self.connected_to.clone())
    }

    fn input_text(&self, input: &Entity<TextInput>, cx: &App) -> String {
        input.read(cx).text()
    }

    fn hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_size(window);
        self.overlay.active = false;
        self.overlay.buffer.clear();
        platform::set_key_capture(false);
        if self.tray.is_none() {
            window.minimize_window();
            return;
        }
        self.visible = false;
        platform::minimize_to_tray(self.hwnd, window);
        if let Some(tray) = &self.tray {
            tray.set_window_visible(false);
        }
        cx.notify();
    }

    fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = true;
        platform::show_window(self.hwnd, true, self.config.always_on_top);
        if let Some(tray) = &self.tray {
            tray.set_window_visible(true);
        }
        platform::activate_window(window);
        cx.notify();
    }

    fn toggle_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible && platform::window_visible(self.hwnd) {
            self.hide(window, cx);
        } else {
            self.show(window, cx);
        }
    }

    fn remember_size(&mut self, window: &Window) {
        let size = window.bounds().size;
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        if width > 200.0 && height > 150.0 {
            self.config.window_width = width;
            self.config.window_height = height;
        }
    }

    fn quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_size(window);
        self.shutdown();
        cx.quit();
    }

    fn shutdown(&mut self) {
        if let Some(stop) = self.tunnel_stop.take() {
            let _ = stop.send(());
        }
        if let Some(server) = self.server.take() {
            server.shutdown();
        }
        if let Some(hook) = self.key_hook.take() {
            hook.stop();
        }
        platform::set_key_capture(false);
        self.config.save();
    }

    fn set_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page == Page::Settings && page != Page::Settings {
            self.save_settings(cx);
        }
        self.page = page;
        cx.notify();
    }

    fn open_changelog(&mut self, cx: &mut Context<Self>) {
        self.set_page(Page::Changelog, cx);
        if matches!(self.changelog, Some(Ok(_))) {
            return;
        }
        self.changelog = None;
        let request = self.runtime.spawn(fetch_release_notes());
        cx.spawn(async move |this, cx| {
            let result = request
                .await
                .unwrap_or_else(|_| Err("Could not load the release notes.".into()));
            this.update(cx, |app, cx| {
                app.changelog = Some(result);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open_page(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.set_page(page, cx);
        if page == Page::Settings {
            self.settings_note = None;
        }
        if !self.visible || !platform::window_visible(self.hwnd) {
            self.show(window, cx);
        }
        cx.notify();
    }

    fn close_modal(&mut self, _: &CloseModal, window: &mut Window, cx: &mut Context<Self>) {
        if self.expanded_image.take().is_some() {
            cx.notify();
        } else if self.overlay.active {
            self.deactivate_overlay(window, cx);
        } else if self.page != Page::Chat {
            self.set_page(Page::Chat, cx);
        }
    }

    fn on_tray(&mut self, action: TrayAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            TrayAction::Click => self.show(window, cx),
            TrayAction::Toggle => self.toggle_window(window, cx),
            TrayAction::HostToggle => {
                if self.hosting {
                    self.stop_host(cx);
                } else {
                    self.start_host(cx);
                }
                self.open_page(Page::Host, window, cx);
            }
            TrayAction::Settings => self.open_page(Page::Settings, window, cx),
            TrayAction::Quit => self.quit(window, cx),
        }
    }

    fn on_client_event(&mut self, event: ClientEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ClientEvent::Status(status) => {
                let was_connected = self.status.connected();
                if status.connected() && !was_connected {
                    window.focus(&self.inputs.composer.focus_handle(cx));
                }
                self.status = status;
            }
            ClientEvent::Local(text) => {
                self.push_local(text);
            }
            ClientEvent::Server(event) => self.apply_server_event(*event, window, cx),
        }
    }

    fn apply_server_event(&mut self, event: ServerEvent, window: &Window, cx: &mut Context<Self>) {
        match event {
            ServerEvent::ServerVersion { .. } => {}
            ServerEvent::History { data } => {
                self.messages = data;
                self.images.clear();
                self.scroll.scroll_to_bottom();
            }
            ServerEvent::HostSettings { data } => self.host_settings = data,
            ServerEvent::Message { data } => {
                if data.from != self.config.username
                    && crate::ui::markdown::mentions(&data.text, &self.config.username)
                {
                    platform::play_mention_sound();
                }
                let theirs = data.from != self.config.username;
                let unseen = !(self.visible && platform::is_foreground(self.hwnd, window));
                if self.upsert_message(data) && theirs && unseen {
                    self.set_unread(self.unread + 1);
                }
            }
            ServerEvent::System { data } => {
                self.upsert_message(data);
            }
            ServerEvent::Users { data } => self.users = data,
            ServerEvent::Error { message } => self.push_local(message),
            ServerEvent::Pong { ts } => {
                let rtt = protocol::now_ms() - ts;
                self.push_toast(format!("Pong: {rtt} ms"), cx);
            }
            ServerEvent::Kicked { message } => {
                self.status = ConnStatus::Offline;
                let text = if message.is_empty() {
                    "You were kicked from the server.".to_string()
                } else {
                    message
                };
                self.push_toast(text.clone(), cx);
                self.push_local(text);
            }
        }
    }

    fn on_host_event(&mut self, event: HostEvent, _window: &mut Window, cx: &mut Context<Self>) {
        match event {
            HostEvent::Status(status) => {
                self.push_log(format!("[host] {status}"));
                if self.hosting {
                    self.host_status = status;
                }
            }
            HostEvent::Log(line) => self.push_log(line),
            HostEvent::Users(users) => self.host_users = users,
            HostEvent::Invite(url) => {
                self.invite = url.clone();
                self.host_error = None;
                self.download = None;
                self.push_log(format!("[host] invite ready: {url}"));
                if std::mem::take(&mut self.copy_invite_when_ready) {
                    self.copy_text(&url, cx);
                } else {
                    self.push_toast("Invite link ready", cx);
                }
            }
            HostEvent::Cloudflared { version, path } => {
                self.cloudflared = Some(version.clone());
                self.download = None;
                self.push_log(format!("[host] cloudflared {version} ({path})"));
            }
            HostEvent::Download { fraction, label } => {
                self.download = if fraction >= 1.0 {
                    None
                } else {
                    Some((fraction, label))
                };
            }
            HostEvent::Notice(text) => self.push_toast(text, cx),
            HostEvent::Error(error) => {
                self.host_error = Some(error.clone());
                self.push_log(format!("[error] {error}"));
            }
            HostEvent::Stopped(reason) => {
                self.push_log(format!("[error] {reason}"));
                if self.hosting {
                    self.stop_host(cx);
                    self.host_status = "Stopped".into();
                }
                self.host_error = Some(reason.clone());
                if self.page != Page::Host {
                    self.push_toast(reason, cx);
                }
            }
        }
    }

    fn on_key_event(&mut self, event: KeyEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.key_state.ctrl = event.ctrl;
        self.key_state.shift = event.shift;
        self.key_state.alt = event.alt;
        if !event.down {
            self.key_state.latched.remove(&event.vk);
            if self.pending_focus == Some(event.vk) {
                self.pending_focus = None;
                if self.status.connected() {
                    self.set_page(Page::Chat, cx);
                    window.focus(&self.inputs.composer.focus_handle(cx));
                }
            }
            return;
        }
        if self.key_state.latched.insert(event.vk) || self.overlay.active {
            let focused = self.visible && platform::is_foreground(self.hwnd, window);
            self.on_key(event.vk, focused, window, cx);
        }
    }

    fn on_portal_hotkey(&mut self, hotkey: Hotkey, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.visible && platform::is_foreground(self.hwnd, window);
        self.run_hotkey(hotkey, focused, window, cx);
    }

    fn on_key(&mut self, vk: u32, focused: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (ctrl, shift, alt) = (
            self.key_state.ctrl,
            self.key_state.shift,
            self.key_state.alt,
        );
        let fires = |binding: &str| {
            (!focused || binding_has_modifier(binding))
                && binding_matches(binding, vk, ctrl, shift, alt)
        };

        if self.overlay.enabled && self.overlay.active {
            #[cfg(target_os = "linux")]
            if fires(&self.config.focus_key) {
                // A second press requests real focus when the game owns the pointer.
                // Keep an unmodified focus key available for typing in the strip.
                if binding_has_modifier(&self.config.focus_key) || self.overlay.buffer.is_empty() {
                    self.focus_chat(window, cx);
                    return;
                }
            }
            if fires(&self.config.copy_invite_key) {
                self.run_hotkey(Hotkey::CopyInvite, focused, window, cx);
            } else {
                self.overlay_key(vk, window, cx);
            }
            return;
        }

        let typing = focused && window.focused(cx).is_some_and(|f| f != self.focus);
        let toggle = &self.config.toggle_key;
        if (!typing || binding_has_modifier(toggle))
            && binding_matches(toggle, vk, ctrl, shift, alt)
        {
            self.run_hotkey(Hotkey::Toggle, focused, window, cx);
            return;
        }
        if !typing && binding_matches(&self.config.focus_key, vk, ctrl, shift, alt) {
            if focused {
                if self.status.connected() {
                    self.pending_focus = Some(vk);
                } else {
                    self.run_hotkey(Hotkey::Focus, focused, window, cx);
                }
            } else {
                self.run_hotkey(Hotkey::Focus, focused, window, cx);
            }
            return;
        }
        let fired = [
            Hotkey::HostPanel,
            Hotkey::Settings,
            Hotkey::CopyInvite,
            Hotkey::HostToggle,
        ]
        .into_iter()
        .find(|hotkey| fires(binding_for(&self.config, *hotkey)));
        if let Some(hotkey) = fired {
            self.run_hotkey(hotkey, focused, window, cx);
            return;
        }
        let macros_allowed = if focused {
            !typing
        } else {
            self.config.macros_unfocused
        };
        if macros_allowed && !ctrl && !alt {
            if let Some(text) = self.macro_text(vk) {
                if !self.status.connected() {
                    self.push_toast("Join a room to send macros", cx);
                } else if self.last_macro.elapsed() > Duration::from_millis(1500) {
                    self.last_macro = Instant::now();
                    let _ = self.client_tx.send(ClientCommand::Send {
                        text,
                        attachment: None,
                        reply_to: None,
                    });
                }
            }
        }
    }

    fn run_hotkey(
        &mut self,
        hotkey: Hotkey,
        focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match hotkey {
            Hotkey::Toggle => self.toggle_window(window, cx),
            Hotkey::Focus => {
                #[cfg(target_os = "linux")]
                if self.overlay.active {
                    self.focus_chat(window, cx);
                    return;
                }
                let connected = self.status.connected();
                let shown = self.visible
                    && platform::window_visible(self.hwnd)
                    && !platform::is_minimized(self.hwnd);
                if !shown && !self.config.focus_when_hidden {
                    return;
                }
                if connected && !focused && self.overlay.enabled && self.key_hook.is_some() {
                    self.activate_overlay(cx);
                } else {
                    self.focus_chat(window, cx);
                }
            }
            Hotkey::HostPanel => {
                let page = if focused && self.page == Page::Host {
                    Page::Chat
                } else {
                    Page::Host
                };
                self.open_page(page, window, cx);
            }
            Hotkey::Settings => {
                let page = if focused && self.page == Page::Settings {
                    Page::Chat
                } else {
                    Page::Settings
                };
                self.open_page(page, window, cx);
            }
            Hotkey::CopyInvite => {
                let invite = self.invite.clone();
                if invite.is_empty() && self.hosting {
                    self.copy_invite_when_ready = true;
                    self.push_toast("The invite will copy when it’s ready", cx);
                } else if invite.is_empty() {
                    self.push_toast("No invite link yet. Start hosting first.", cx);
                } else {
                    self.copy_text(&invite, cx);
                }
            }
            Hotkey::HostToggle => {
                if self.hosting {
                    self.stop_host(cx);
                    self.push_toast("Hosting stopped", cx);
                } else {
                    self.start_host(cx);
                    self.push_toast("Hosting started", cx);
                }
            }
        }
    }

    fn focus_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(target_os = "linux")]
        if self.overlay.active {
            self.deactivate_overlay(window, cx);
        }
        if !self.visible || !platform::is_foreground(self.hwnd, window) {
            self.show(window, cx);
        }
        #[cfg(not(target_os = "linux"))]
        self.set_page(Page::Chat, cx);
        if self.page == Page::Chat {
            let input = if self.status.connected() {
                &self.inputs.composer
            } else {
                &self.inputs.invite
            };
            window.focus(&input.focus_handle(cx));
        }
    }

    fn overlay_key(&mut self, vk: u32, window: &mut Window, cx: &mut Context<Self>) {
        let (ctrl, shift, alt) = (
            self.key_state.ctrl,
            self.key_state.shift,
            self.key_state.alt,
        );
        if vk == 27 || binding_matches(&self.config.toggle_key, vk, ctrl, shift, alt) {
            self.deactivate_overlay(window, cx);
            return;
        }
        if vk == 13 {
            let text = self.overlay.buffer.trim().to_string();
            if !text.is_empty() {
                if !self.status.connected() {
                    self.push_toast("Not connected", cx);
                    return;
                }
                let _ = self.client_tx.send(ClientCommand::Send {
                    text,
                    attachment: None,
                    reply_to: None,
                });
            }
            self.deactivate_overlay(window, cx);
            return;
        }
        if vk == 8 {
            if self.overlay.select_all || ctrl {
                self.overlay.buffer.clear();
                self.overlay.select_all = false;
            } else {
                self.overlay.buffer.pop();
            }
            return;
        }
        if ctrl && vk == 65 {
            self.overlay.select_all = true;
            return;
        }
        if ctrl && vk == 86 {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                if self.overlay.select_all {
                    self.overlay.buffer.clear();
                    self.overlay.select_all = false;
                }
                self.overlay
                    .buffer
                    .push_str(&text.replace(['\r', '\n'], " "));
            }
            return;
        }
        if ctrl || alt {
            return;
        }
        if let Some(base) = vk_char(vk) {
            if self.overlay.select_all {
                self.overlay.buffer.clear();
                self.overlay.select_all = false;
            }
            let character = if shift { shift_char(base) } else { base };
            self.overlay.buffer.push(character);
        }
    }

    fn macro_text(&self, vk: u32) -> Option<String> {
        let key = vk_char(vk)?.to_ascii_lowercase().to_string();
        self.config
            .macros
            .iter()
            .find(|entry| {
                let configured = entry.key.trim().to_ascii_lowercase();
                configured.len() == 1 && configured == key && !entry.text.trim().is_empty()
            })
            .map(|entry| entry.text.clone())
    }

    fn activate_overlay(&mut self, cx: &mut Context<Self>) {
        if !self.overlay.enabled {
            return;
        }
        self.overlay.restore_hidden = !self.visible || !platform::window_visible(self.hwnd);
        self.overlay.active = true;
        self.overlay.buffer.clear();
        self.overlay.select_all = false;
        platform::set_key_capture(true);
        platform::show_window(self.hwnd, false, true);
        self.visible = true;
        cx.notify();
    }

    fn deactivate_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let restore_hidden = self.overlay.restore_hidden;
        self.overlay.active = false;
        self.overlay.buffer.clear();
        self.overlay.select_all = false;
        self.overlay.restore_hidden = false;
        platform::set_key_capture(false);
        if restore_hidden {
            self.hide(window, cx);
        } else {
            platform::set_topmost(self.hwnd, self.config.always_on_top, true);
        }
        cx.notify();
    }

    fn start_host(&mut self, cx: &mut Context<Self>) {
        if self.hosting {
            return;
        }
        self.hosting = true;
        self.host_error = None;
        self.invite.clear();
        self.copy_invite_when_ready = false;
        self.host_users.clear();
        self.logs.clear();
        self.download = None;
        self.host_status = "Starting…".into();
        if let Some(tray) = &self.tray {
            tray.set_hosting(true);
        }
        let settings = HostSettings {
            allow_embeds: self.config.allow_embeds,
            allow_attachments: self.config.allow_attachments,
            chat_filter: self.config.chat_filter,
        };
        self.host_settings = settings.clone();
        self.server = Some(server::start(
            &self.runtime,
            self.config.port,
            settings,
            self.host_tx.clone(),
        ));
        self.tunnel_stop = Some(tunnel::start(
            &self.runtime,
            self.config.port,
            self.host_tx.clone(),
        ));
        self.push_log(format!("[host] starting on port {}", self.config.port));
        cx.notify();
    }

    fn stop_host(&mut self, cx: &mut Context<Self>) {
        if !self.hosting {
            return;
        }
        if let Some(stop) = self.tunnel_stop.take() {
            let _ = stop.send(());
        }
        if let Some(server) = self.server.take() {
            server.shutdown();
        }
        self.hosting = false;
        self.invite.clear();
        self.copy_invite_when_ready = false;
        self.host_users.clear();
        self.download = None;
        self.host_status = "Stopped".into();
        if let Some(tray) = &self.tray {
            tray.set_hosting(false);
        }
        self.push_log("[host] stopped");
        cx.notify();
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = self.input_text(&self.inputs.invite, cx).trim().to_string();
        let username = self
            .input_text(&self.inputs.username, cx)
            .trim()
            .to_string();
        if url.is_empty() {
            self.push_toast("Paste an invite link first", cx);
            window.focus(&self.inputs.invite.focus_handle(cx));
            return;
        }
        if username.is_empty() {
            self.push_toast("Choose a username", cx);
            window.focus(&self.inputs.username.focus_handle(cx));
            return;
        }
        self.config.username = username.clone();
        self.config.invite = url.clone();
        self.config.save();
        self.connected_to = url.clone();
        self.messages.clear();
        self.images.clear();
        self.users.clear();
        self.status = ConnStatus::Connecting;
        let _ = self
            .client_tx
            .send(ClientCommand::Connect { url, username });
        self.page = Page::Chat;
        cx.notify();
    }

    fn join_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let local = format!("ws://127.0.0.1:{}", self.config.port);
        self.inputs
            .invite
            .update(cx, |input, cx| input.set_text(local, cx));
        if self.input_text(&self.inputs.username, cx).trim().is_empty() {
            self.inputs
                .username
                .update(cx, |input, cx| input.set_text("host", cx));
        }
        self.connect(window, cx);
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        let _ = self.client_tx.send(ClientCommand::Disconnect);
        let was_connected = self.status.connected();
        self.status = ConnStatus::Offline;
        self.users.clear();
        if was_connected {
            self.push_local("You left the room");
        }
        cx.notify();
    }

    fn handle_command(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let trimmed = text.trim();
        let (name, rest) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        match name {
            "/8ball" => {
                if rest.trim().is_empty() {
                    self.push_toast("Usage: /8ball <question>", cx);
                } else if !self.status.connected() {
                    self.push_toast("Connect before asking the 8-ball", cx);
                } else {
                    let _ = self.client_tx.send(ClientCommand::EightBall {
                        question: rest.trim().to_string(),
                    });
                }
            }
            "/ping" if rest.is_empty() => {
                if self.status.connected() {
                    let _ = self.client_tx.send(ClientCommand::Ping);
                } else {
                    self.push_toast("Connect before pinging", cx);
                }
            }
            "/help" if rest.is_empty() => self.push_local_as(
                "result",
                "📖 Commands\n\
                 - `/8ball <question>` ask the magic 8-ball\n\
                 - `/coinflip [message]` flip a coin, optionally for something (`/flip` works too)\n\
                 - `/ping` check your latency\n\
                 - `/notes` open your temporary notes\n\
                 - `/help` show this list",
            ),
            "/coinflip" | "/flip" => {
                if self.status.connected() {
                    let _ = self.client_tx.send(ClientCommand::Coinflip {
                        message: rest.trim().to_string(),
                    });
                } else {
                    self.push_toast("Connect before flipping a coin", cx);
                }
            }
            "/notes" if rest.is_empty() => self.set_page(Page::Notes, cx),
            _ => return false,
        }
        true
    }

    fn send_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self
            .input_text(&self.inputs.composer, cx)
            .trim()
            .to_string();
        if text.is_empty() && self.pending_attachment.is_none() {
            return;
        }
        if text.starts_with('/')
            && self.pending_attachment.is_none()
            && self.handle_command(&text, cx)
        {
            self.inputs.composer.update(cx, |input, cx| input.clear(cx));
            if self.page == Page::Notes {
                window.focus(&self.inputs.notes.focus_handle(cx));
            }
            return;
        }
        if !self.status.connected() {
            self.push_toast("Not connected", cx);
            return;
        }
        let attachment = self.pending_attachment.take();
        let reply_to = self.replying_to.take().map(|reply| reply.id);
        self.inputs.composer.update(cx, |input, cx| input.clear(cx));
        let _ = self.client_tx.send(ClientCommand::Send {
            text,
            attachment,
            reply_to,
        });
        self.scroll.scroll_to_bottom();
        window.focus(&self.inputs.composer.focus_handle(cx));
        cx.notify();
    }

    fn send_broadcast(&mut self, cx: &mut Context<Self>) {
        let text = self
            .input_text(&self.inputs.broadcast, cx)
            .trim()
            .to_string();
        if text.is_empty() {
            return;
        }
        match &self.server {
            Some(server) => {
                server.send_system(&text);
                self.inputs
                    .broadcast
                    .update(cx, |input, cx| input.clear(cx));
            }
            None => self.push_toast("Start hosting to broadcast", cx),
        }
    }

    fn pick_file(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Attach".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await {
                if let Some(path) = paths.into_iter().next() {
                    this.update(cx, |app, cx| app.attach_path(path, cx)).ok();
                }
            }
        })
        .detach();
    }

    fn attach_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let too_big = std::fs::metadata(&path)
            .map(|metadata| metadata.len() as usize > MAX_ATTACHMENT_BYTES)
            .unwrap_or(false);
        if too_big {
            self.push_toast("Files must be 20 MB or smaller", cx);
            return;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            self.push_toast("Could not read that file", cx);
            return;
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "attachment".into());
        self.attach_bytes(name, bytes, cx);
    }

    fn paste_attachment(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(not(target_os = "linux"))]
        self.apply_paste(platform::read_clipboard_attachment(), cx);
        #[cfg(target_os = "linux")]
        {
            let read = self.runtime.spawn_blocking(crate::linux_clipboard::read);
            cx.spawn_in(_window, async move |this, cx| {
                let attachment = read.await.ok().flatten();
                this.update_in(cx, |app, window, cx| {
                    if attachment.is_none() {
                        if let Some(item) = cx.read_from_clipboard() {
                            for entry in item.entries() {
                                if let gpui::ClipboardEntry::Image(image) = entry {
                                    app.apply_paste(
                                        crate::linux_clipboard::decode(
                                            image.format.mime_type(),
                                            image.bytes.clone(),
                                        ),
                                        cx,
                                    );
                                    return;
                                }
                            }
                            if let Some(text) = item.text() {
                                app.inputs
                                    .composer
                                    .update(cx, |input, cx| input.paste_text(&text, window, cx));
                                return;
                            }
                        }
                    }
                    app.apply_paste(attachment, cx);
                })
                .ok();
            })
            .detach();
        }
    }

    fn apply_paste(
        &mut self,
        attachment: Option<platform::ClipboardAttachment>,
        cx: &mut Context<Self>,
    ) {
        match attachment {
            #[cfg(target_os = "linux")]
            Some(platform::ClipboardAttachment::Image(ext, bytes)) => {
                self.attach_bytes(
                    format!(
                        "pasted-{}.{ext}",
                        chrono::Local::now().format("%Y%m%d-%H%M%S")
                    ),
                    bytes,
                    cx,
                );
            }
            Some(platform::ClipboardAttachment::Files(paths)) => {
                if let Some(path) = paths.into_iter().next() {
                    self.attach_path(path, cx);
                }
            }
            Some(platform::ClipboardAttachment::Png(bytes)) => {
                let name = format!(
                    "pasted-{}.png",
                    chrono::Local::now().format("%Y%m%d-%H%M%S")
                );
                self.attach_bytes(name, bytes, cx);
            }
            None => self.push_toast("Nothing on the clipboard to attach", cx),
        }
    }

    fn open_gifs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_page(Page::Gifs, cx);
        window.focus(&self.inputs.gif_search.focus_handle(cx));
        if self.gifs.is_empty() {
            self.search_gifs(cx);
        }
    }

    fn search_gifs(&mut self, cx: &mut Context<Self>) {
        self.gif_seq += 1;
        let seq = self.gif_seq;
        let query = self
            .input_text(&self.inputs.gif_search, cx)
            .trim()
            .to_string();
        self.gif_query = query.clone();
        self.gif_status = Some("Loading GIFs…".into());
        cx.notify();
        let request = self.runtime.spawn(fetch_gifs(query));
        cx.spawn(async move |this, cx| {
            let result = request
                .await
                .unwrap_or_else(|_| Err("GIF search failed.".into()));
            this.update(cx, |app, cx| {
                if app.gif_seq != seq {
                    return;
                }
                match result {
                    Ok(found) => {
                        app.gif_status = found.is_empty().then(|| "No GIFs found.".into());
                        app.gifs = found
                            .into_iter()
                            .map(|(preview, url)| Gif {
                                preview: Arc::new(Image::from_bytes(ImageFormat::Gif, preview)),
                                url,
                            })
                            .collect();
                    }
                    Err(error) => {
                        app.gifs.clear();
                        app.gif_status = Some(error);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn send_gif(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        let request = self.runtime.spawn(download_gif(url));
        cx.spawn_in(window, async move |this, cx| {
            let result = request
                .await
                .unwrap_or_else(|_| Err("Could not download that GIF".into()));
            this.update_in(cx, |app, window, cx| match result {
                Ok(bytes) => {
                    app.attach_bytes("giphy.gif".into(), bytes, cx);
                    app.set_page(Page::Chat, cx);
                    app.send_input(window, cx);
                }
                Err(error) => app.push_toast(error, cx),
            })
            .ok();
        })
        .detach();
    }

    fn attach_bytes(&mut self, name: String, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            self.push_toast("Files must be 20 MB or smaller", cx);
            return;
        }
        let extension = std::path::Path::new(&name)
            .extension()
            .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let (kind, mime) = match extension.as_str() {
            "png" => ("image", "image/png"),
            "jpg" | "jpeg" => ("image", "image/jpeg"),
            "webp" => ("image", "image/webp"),
            "gif" => ("gif", "image/gif"),
            _ => ("file", "application/octet-stream"),
        };
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        self.pending_attachment = Some(Attachment {
            kind: kind.into(),
            name: Some(name),
            data: Some(format!("data:{mime};base64,{encoded}")),
            mime: Some(mime.into()),
            url: None,
        });
        cx.notify();
    }

    fn save_attachment(&mut self, attachment: &Attachment, cx: &mut Context<Self>) {
        let directory = dirs::download_dir().unwrap_or_else(|| PathBuf::from("."));
        match write_attachment(attachment, directory) {
            Ok(path) => self.push_toast(format!("Saved to {}", path.display()), cx),
            Err(error) => self.push_toast(error, cx),
        }
    }

    fn play_attachment(&mut self, attachment: &Attachment, cx: &mut Context<Self>) {
        let played = write_attachment(attachment, std::env::temp_dir().join("TerrorLink"))
            .and_then(|path| {
                if !is_video(&path.to_string_lossy()) {
                    return Err("Not a video file".into());
                }
                open::that(&path).map_err(|error| format!("Could not open the video: {error}"))
            });
        if let Err(error) = played {
            self.push_toast(error, cx);
        }
    }

    fn ensure_images(&mut self) -> bool {
        let mut budget = 4;
        for message in self.messages.iter().rev() {
            if message.attachment.is_none() || self.images.contains_key(&message.id) {
                continue;
            }
            if budget == 0 {
                return true;
            }
            budget -= 1;
            let decoded = message.attachment.as_ref().and_then(decode_image);
            self.images.insert(message.id.clone(), decoded);
        }
        false
    }

    fn set_room_setting(&mut self, update: impl FnOnce(&mut HostSettings), cx: &mut Context<Self>) {
        let mut settings = self.host_settings.clone();
        update(&mut settings);
        if let Some(server) = &self.server {
            server.set_settings(settings.clone());
        }
        self.config.allow_embeds = settings.allow_embeds;
        self.config.allow_attachments = settings.allow_attachments;
        self.config.chat_filter = settings.chat_filter;
        self.host_settings = settings;
        self.config.save();
        cx.notify();
    }

    fn save_settings(&mut self, cx: &mut Context<Self>) {
        let read = |input: &Entity<TextInput>| input.read(cx).text().trim().to_string();
        let hotkeys: Vec<String> = self.inputs.hotkeys.iter().map(read).collect();
        let macros: Vec<(String, String)> = self
            .inputs
            .macro_keys
            .iter()
            .zip(&self.inputs.macro_texts)
            .map(|(key, text)| (read(key), text.read(cx).text()))
            .collect();
        let port = read(&self.inputs.port);

        self.config.toggle_key = hotkeys[0].clone();
        self.config.focus_key = hotkeys[1].clone();
        self.config.host_panel_key = hotkeys[2].clone();
        self.config.settings_key = hotkeys[3].clone();
        self.config.copy_invite_key = hotkeys[4].clone();
        self.config.host_toggle_key = hotkeys[5].clone();
        for (entry, (key, text)) in self.config.macros.iter_mut().zip(macros) {
            entry.key = key;
            entry.text = text;
        }
        let mut note = "Settings saved".to_string();
        match port.parse::<u16>() {
            Ok(port) if port >= 1024 => self.config.port = port,
            _ => note = "Saved, but the port must be 1024 to 65535".into(),
        }
        let port_text = self.config.port.to_string();
        self.inputs
            .port
            .update(cx, |input, cx| input.set_text(port_text, cx));
        self.config.username = self
            .input_text(&self.inputs.username, cx)
            .trim()
            .to_string();
        self.config.invite = self.input_text(&self.inputs.invite, cx).trim().to_string();
        self.config.save();
        if self.hosting {
            note.push_str(". New port applies next time you host");
        }
        self.settings_note = Some(note);
        cx.notify();
    }

    fn set_always_on_top(&mut self, on: bool, cx: &mut Context<Self>) {
        self.config.always_on_top = on;
        platform::set_topmost(self.hwnd, on, true);
        self.config.save();
        cx.notify();
    }

    fn set_overlay_mode(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.config.true_overlay = on;
        self.overlay.enabled = on;
        if !on && self.overlay.active {
            self.deactivate_overlay(window, cx);
        }
        self.config.save();
        cx.notify();
    }
}

impl Focusable for TerrorLinkApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TerrorLinkApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = self.render_window(window, cx);
        div()
            .relative()
            .size_full()
            .child(content)
            .children(resize_handles(window))
    }
}

fn frameless() -> bool {
    cfg!(target_os = "linux")
}

fn resize_handles(window: &Window) -> Vec<Div> {
    if !frameless() || window.is_maximized() {
        return Vec::new();
    }
    let edge = px(6.);
    [
        (ResizeEdge::Top, CursorStyle::ResizeUpDown),
        (ResizeEdge::Bottom, CursorStyle::ResizeUpDown),
        (ResizeEdge::Left, CursorStyle::ResizeLeftRight),
        (ResizeEdge::Right, CursorStyle::ResizeLeftRight),
        (ResizeEdge::TopLeft, CursorStyle::ResizeUpLeftDownRight),
        (ResizeEdge::BottomRight, CursorStyle::ResizeUpLeftDownRight),
        (ResizeEdge::TopRight, CursorStyle::ResizeUpRightDownLeft),
        (ResizeEdge::BottomLeft, CursorStyle::ResizeUpRightDownLeft),
    ]
    .into_iter()
    .map(|(side, cursor)| {
        let handle = div().absolute().cursor(cursor).on_mouse_down(
            gpui::MouseButton::Left,
            move |_, window, cx| {
                window.start_window_resize(side);
                cx.stop_propagation();
            },
        );
        match side {
            ResizeEdge::Top => handle.top_0().left(edge).right(edge).h(edge),
            ResizeEdge::Bottom => handle.bottom_0().left(edge).right(edge).h(edge),
            ResizeEdge::Left => handle.left_0().top(edge).bottom(edge).w(edge),
            ResizeEdge::Right => handle.right_0().top(edge).bottom(edge).w(edge),
            ResizeEdge::TopLeft => handle.top_0().left_0().size(edge),
            ResizeEdge::TopRight => handle.top_0().right_0().size(edge),
            ResizeEdge::BottomLeft => handle.bottom_0().left_0().size(edge),
            ResizeEdge::BottomRight => handle.bottom_0().right_0().size(edge),
        }
    })
    .collect()
}

impl TerrorLinkApp {
    fn render_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = theme();
        if self.ensure_images() {
            cx.notify();
        }
        let root = div()
            .id("root")
            .key_context("TerrorLink")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::close_modal))
            .on_action(cx.listener(|this, _: &Paste, window, cx| this.paste_attachment(window, cx)))
            .on_action(
                cx.listener(|this, _: &crate::ui::text_input::Escape, window, cx| {
                    this.close_modal(&CloseModal, window, cx)
                }),
            )
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .when(frameless() && !window.is_maximized(), |d| {
                d.rounded(px(10.)).border_1().border_color(t.border)
            })
            .bg(linear_gradient(
                170.,
                linear_color_stop(t.bg_raised.opacity(self.config.opacity), 0.),
                linear_color_stop(t.bg.opacity(self.config.opacity), 0.55),
            ))
            .font_family("Segoe UI")
            .text_size(px(12.5))
            .text_color(t.text)
            .child(
                div()
                    .absolute()
                    .top(px(-70.))
                    .left(px(30.))
                    .w(px(220.))
                    .h(px(60.))
                    .rounded_full()
                    .shadow(glow(t.primary.opacity(0.28), 90.)),
            );

        if self.overlay.active {
            return root.child(self.render_overlay()).into_any_element();
        }

        let header = self.render_header(window, cx).into_any_element();
        let body = self.render_body(window, cx).into_any_element();
        let modal =
            (self.page != Page::Chat).then(|| self.render_modal(window, cx).into_any_element());
        root.on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
            if let Some(path) = paths.paths().first() {
                this.attach_path(path.clone(), cx);
            }
        }))
        .child(header)
        .child(body)
        .children(modal)
        .when_some(self.expanded_image.clone(), |d, (image, w, h)| {
            d.child(render_image_viewer(image, w, h, window, cx))
        })
        .when_some(self.toast.clone(), |d, (text, id)| {
            d.child(render_toast(text, id))
        })
        .into_any_element()
    }
}

impl TerrorLinkApp {
    fn render_header(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        let (status_color, pulse) = match &self.status {
            ConnStatus::Connected => (t.success, true),
            ConnStatus::Connecting | ConnStatus::Reconnecting(_) => (t.warning, false),
            ConnStatus::Failed(_) => (t.danger, false),
            ConnStatus::Offline => (t.text_faint, false),
        };
        let subtitle = if self.status.connected() {
            let online = self.users.len().max(1);
            format!("{} · {online} online", self.room_label())
        } else {
            self.status.label()
        };

        let hwnd = self.hwnd;
        let drag = div()
            .flex()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .items_center()
            .gap(px(9.))
            .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                platform::begin_drag(hwnd, window);
                cx.stop_propagation();
            })
            .when_some(self.logo.clone(), |d, logo| {
                d.child(
                    div()
                        .flex_none()
                        .size(px(26.))
                        .rounded(px(7.))
                        .shadow(glow(t.primary.opacity(0.45), 10.))
                        .child(img(logo).size(px(26.)).rounded(px(7.))),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w(px(0.))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(5.))
                            .line_height(px(16.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("TerrorLink"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(t.text_faint)
                                    .child(concat!("v", env!("CARGO_PKG_VERSION"))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .min_w(px(0.))
                            .child(status_dot(status_color, pulse))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.))
                                    .line_height(px(14.))
                                    .text_color(if matches!(self.status, ConnStatus::Failed(_)) {
                                        t.danger
                                    } else {
                                        t.text_muted
                                    })
                                    .child(subtitle),
                            ),
                    ),
            );

        let controls = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .when(self.update_ready.is_some(), |d| {
                d.child(
                    small_button(
                        "restart-update",
                        "Restart to update",
                        Some(Icon::Refresh),
                        false,
                    )
                    .on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| this.restart_for_update(window, cx),
                    )),
                )
            })
            .child(
                div()
                    .id("kofi")
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(28.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme().surface_hover))
                    .child(img(kofi_logo()).w(px(18.)).h(px(15.)))
                    .on_click(|_, _, cx| cx.open_url("https://ko-fi.com/teutonic")),
            )
            .when(self.status.connected(), |d| {
                d.child(
                    icon_button("leave", Icon::LogOut, false, true)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.disconnect(cx))),
                )
            })
            .child(
                div()
                    .relative()
                    .child(
                        icon_button("host", Icon::Broadcast, self.page == Page::Host, false)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                let page = if this.page == Page::Host {
                                    Page::Chat
                                } else {
                                    Page::Host
                                };
                                this.open_page(page, window, cx);
                            })),
                    )
                    .when(self.hosting, |d| {
                        d.child(
                            div()
                                .absolute()
                                .top(px(4.))
                                .right(px(4.))
                                .size(px(6.))
                                .rounded_full()
                                .bg(t.success)
                                .border_1()
                                .border_color(t.bg_raised),
                        )
                    }),
            )
            .child(
                icon_button(
                    "settings",
                    Icon::Settings,
                    self.page == Page::Settings,
                    false,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    let page = if this.page == Page::Settings {
                        Page::Chat
                    } else {
                        Page::Settings
                    };
                    this.open_page(page, window, cx);
                })),
            )
            .child(div().w(px(1.)).h(px(16.)).mx(px(4.)).bg(t.border))
            .child(
                icon_button("minimize", Icon::Minimize, false, false).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.hide(window, cx)),
                ),
            )
            .child(
                icon_button("close", Icon::Close, false, true).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.hide(window, cx)),
                ),
            );

        div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(46.))
            .pl(px(12.))
            .pr(px(8.))
            .gap(px(8.))
            .border_b_1()
            .border_color(t.divider)
            .child(drag)
            .child(controls)
    }

    fn render_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !matches!(
            self.status,
            ConnStatus::Connected | ConnStatus::Reconnecting(_)
        ) {
            return div()
                .id("connect-screen")
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .items_center()
                .justify_center()
                .overflow_y_scroll()
                .px(px(20.))
                .py(px(12.))
                .child(self.render_connect(cx))
                .into_any_element();
        }
        let body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .gap(px(8.))
            .p(px(10.));
        body.child(self.render_messages(cx))
            .child(self.render_composer(window, cx))
            .into_any_element()
    }

    fn render_connect(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        let busy = matches!(
            self.status,
            ConnStatus::Connecting | ConnStatus::Reconnecting(_)
        );
        let failure = match &self.status {
            ConnStatus::Failed(reason) => Some(reason.clone()),
            _ => None,
        };
        let divider = || div().flex_1().h(px(1.)).bg(t.border);
        div()
            .flex()
            .flex_none()
            .flex_col()
            .gap(px(8.))
            .w_full()
            .max_w(px(360.))
            .on_action(cx.listener(|this, _: &Submit, window, cx| this.connect(window, cx)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(2.))
                    .pb(px(4.))
                    .when_some(self.logo.clone(), |d, logo| {
                        d.child(
                            div()
                                .mb(px(6.))
                                .size(px(38.))
                                .rounded(px(10.))
                                .shadow(glow(t.primary.opacity(0.5), 18.))
                                .child(img(logo).size(px(38.)).rounded(px(10.))),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Join a room"),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(t.text_muted)
                            .child("Paste the invite link your host shared"),
                    ),
            )
            .child(self.inputs.invite.clone())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(self.inputs.username.clone()),
                    )
                    .child(if busy {
                        button("connect", "Cancel", ButtonKind::Secondary, None).on_click(
                            cx.listener(|this, _: &ClickEvent, _, cx| this.disconnect(cx)),
                        )
                    } else {
                        button("connect", "Connect", ButtonKind::Primary, Some(Icon::Plug))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.connect(window, cx)
                            }))
                    }),
            )
            .child(match failure {
                Some(reason) => div()
                    .px(px(8.))
                    .py(px(5.))
                    .rounded(px(7.))
                    .bg(t.danger_soft)
                    .text_size(px(11.))
                    .text_color(t.danger)
                    .child(reason),
                None => div()
                    .text_center()
                    .text_size(px(11.))
                    .text_color(t.text_faint)
                    .when(busy, |d| d.child("Connecting…")),
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(10.5))
                    .text_color(t.text_faint)
                    .child(divider())
                    .child("or")
                    .child(divider()),
            )
            .child(
                button(
                    "host-instead",
                    "Host your own room",
                    ButtonKind::Secondary,
                    Some(Icon::Broadcast),
                )
                .w_full()
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.open_page(Page::Host, window, cx)
                })),
            )
    }

    fn render_messages(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        let own_name = self.config.username.clone();
        let mut rows: Vec<AnyElement> = Vec::with_capacity(self.messages.len());
        for (index, message) in self.messages.iter().enumerate() {
            let prev = index.checked_sub(1).and_then(|i| self.messages.get(i));
            let next = self.messages.get(index + 1);
            rows.push(self.render_message(index, message, prev, next, &own_name, cx));
        }

        let empty = rows.is_empty();
        let (title, hint) = if self.status.connected() {
            ("No messages yet", "Say hello to the room")
        } else {
            (
                "You're not in a room",
                "Join with an invite link, or host your own",
            )
        };
        div()
            .id("messages")
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .rounded(px(12.))
            .bg(t.input_bg.opacity(self.config.chat_opacity))
            .border_1()
            .border_color(t.divider)
            .px(px(10.))
            .py(px(8.))
            .when(empty, |d| {
                d.items_center().justify_center().child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(34.))
                                .rounded_full()
                                .bg(t.accent_soft)
                                .border_1()
                                .border_color(t.border_strong)
                                .child(icon(Icon::Link, 16., t.accent)),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(t.text_muted)
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(t.text_faint)
                                .child(hint),
                        ),
                )
            })
            .children(rows)
    }

    fn render_message(
        &self,
        index: usize,
        message: &Message,
        prev: Option<&Message>,
        next: Option<&Message>,
        own_name: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme();
        if message.kind == "result" {
            let (title, body) = message
                .text
                .split_once('\n')
                .unwrap_or((message.text.as_str(), ""));
            return div()
                .flex()
                .justify_center()
                .py(px(4.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .min_w(px(180.))
                        .max_w(relative(0.85))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(12.))
                        .bg(t.accent_soft)
                        .border_1()
                        .border_color(t.border_strong)
                        .shadow(shadow_sm())
                        .text_size(px(12.5))
                        .line_height(px(17.))
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.accent_strong)
                                .child(title.to_string()),
                        )
                        .child(crate::ui::markdown::render(body, t.surface_active)),
                )
                .into_any_element();
        }
        if message.kind == "system" {
            return div()
                .flex()
                .justify_center()
                .py(px(4.))
                .child(
                    div()
                        .max_w(relative(0.9))
                        .px(px(10.))
                        .py(px(2.))
                        .rounded_full()
                        .bg(t.surface)
                        .border_1()
                        .border_color(t.divider)
                        .text_size(px(10.5))
                        .text_color(t.text_muted)
                        .child(message.text.clone()),
                )
                .into_any_element();
        }

        let standalone = |m: &Message| m.kind == "system" || m.kind == "result";
        let same_group = |a: &Message, b: &Message| {
            !standalone(a)
                && !standalone(b)
                && a.from == b.from
                && (b.ts - a.ts).abs() < 5 * 60 * 1000
        };
        let first = prev.map(|p| !same_group(p, message)).unwrap_or(true);
        let last = next.map(|n| !same_group(message, n)).unwrap_or(true);
        let own = message.from == own_name;
        let mentioned = !own && crate::ui::markdown::mentions(&message.text, own_name);
        let time = format_time(message.ts);

        let attachment = message.attachment.clone().map(|attachment| {
            match self.images.get(&message.id).and_then(Option::as_ref) {
                Some(image) => {
                    let scale = (230.0 / image.width).min(170.0 / image.height).min(1.0);
                    let full = (image.image.clone(), image.width, image.height);
                    div()
                        .id(SharedString::from(format!("image-{}", message.id)))
                        .when(self.config.image_expand, |d| {
                            d.cursor_pointer().on_click(cx.listener(
                                move |this, _: &ClickEvent, _, cx| {
                                    this.expanded_image = Some(full.clone());
                                    cx.notify();
                                },
                            ))
                        })
                        .child(
                            img(image.image.clone())
                                .id("img")
                                .w(px(image.width * scale))
                                .h(px(image.height * scale))
                                .rounded(px(8.)),
                        )
                        .into_any_element()
                }
                None => {
                    let name = attachment
                        .name
                        .clone()
                        .unwrap_or_else(|| "attachment".into());
                    let id = SharedString::from(format!("save-{index}"));
                    let play = (attachment.data.is_some() && is_video(&name)).then(|| {
                        let attachment = attachment.clone();
                        small_button(
                            SharedString::from(format!("play-{index}")),
                            "Play",
                            None,
                            true,
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _, cx| {
                                this.play_attachment(&attachment, cx)
                            },
                        ))
                    });
                    let action = if attachment.data.is_some() {
                        small_button(id, "Save", Some(Icon::Download), false)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.save_attachment(&attachment, cx)
                            }))
                            .into_any_element()
                    } else if let Some(url) = attachment.url.clone() {
                        small_button(id, "Open", None, false)
                            .on_click(move |_, _, cx| cx.open_url(&url))
                            .into_any_element()
                    } else {
                        div().into_any_element()
                    };
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(7.))
                        .py(px(5.))
                        .rounded(px(8.))
                        .bg(gpui::black().opacity(0.25))
                        .border_1()
                        .border_color(t.border)
                        .child(icon(Icon::Paperclip, 12., t.text_muted))
                        .child(
                            div()
                                .truncate()
                                .max_w(px(160.))
                                .text_size(px(11.5))
                                .child(name),
                        )
                        .children(play)
                        .child(action)
                        .into_any_element()
                }
            }
        });

        let has_text = !message.text.is_empty();
        let bubble_opacity = self.config.bubble_opacity;
        let bubble = div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .max_w(relative(0.8))
            .px(px(10.))
            .py(px(6.))
            .rounded(px(14.))
            .text_size(px(12.5))
            .line_height(px(17.))
            .map(|d| {
                if own {
                    d.bg(linear_gradient(
                        150.,
                        linear_color_stop(t.primary_hover.opacity(bubble_opacity), 0.),
                        linear_color_stop(t.primary_deep.opacity(bubble_opacity), 1.),
                    ))
                    .text_color(t.on_primary)
                    .shadow(glow(t.primary.opacity(0.25), 8.))
                    .when(last, |d| d.rounded_br(px(4.)))
                    .when(!first, |d| d.rounded_tr(px(6.)))
                } else {
                    d.bg(if mentioned {
                        t.accent_soft
                    } else {
                        t.bubble_other
                    }
                    .opacity(bubble_opacity))
                        .border_1()
                        .border_color(if mentioned { t.accent } else { t.border })
                        .shadow(shadow_sm())
                        .when(last, |d| d.rounded_bl(px(4.)))
                        .when(!first, |d| d.rounded_tl(px(6.)))
                }
            })
            .when_some(message.reply_to.clone(), |d, reply| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .px(px(7.))
                        .py(px(3.))
                        .rounded(px(6.))
                        .border_l_2()
                        .border_color(name_color(&reply.from))
                        .bg(gpui::black().opacity(0.22))
                        .text_size(px(11.))
                        .line_height(px(14.))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(name_color(&reply.from))
                                .child(reply.from.clone()),
                        )
                        .child(
                            div()
                                .max_w(px(260.))
                                .truncate()
                                .opacity(0.8)
                                .child(reply.preview.clone()),
                        ),
                )
            })
            .when_some(attachment, |d, a| d.child(a))
            .when(has_text, |d| {
                let code_bg = if own {
                    gpui::black().opacity(0.25)
                } else {
                    t.surface_active
                };
                d.child(crate::ui::markdown::render(&message.text, code_bg))
            });

        let header = first.then(|| {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .pb(px(2.))
                .when(own, |d| d.justify_end())
                .when(!own, |d| d.pl(px(26.)))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(name_color(&message.from))
                        .child(message.from.clone()),
                )
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(t.text_faint)
                        .child(time.clone()),
                )
        });

        let group = SharedString::from(format!("message-{index}"));
        let reply_ref = ReplyRef {
            id: message.id.clone(),
            from: message.from.clone(),
            preview: protocol::reply_preview(message),
        };
        let reply_button = icon_button(
            SharedString::from(format!("reply-{index}")),
            Icon::Reply,
            false,
            false,
        )
        .invisible()
        .group_hover(group.clone(), |style| style.visible())
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            this.replying_to = Some(reply_ref.clone());
            window.focus(&this.inputs.composer.focus_handle(cx));
            cx.notify();
        }));

        let deletable = own
            && matches!(message.kind.as_str(), "text" | "attachment")
            && message.text != protocol::DELETED_TEXT;
        let delete_button = deletable.then(|| {
            let id = message.id.clone();
            icon_button(
                SharedString::from(format!("delete-{index}")),
                Icon::Trash,
                false,
                true,
            )
            .invisible()
            .group_hover(group.clone(), |style| style.visible())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, _| {
                let _ = this
                    .client_tx
                    .send(ClientCommand::Delete { id: id.clone() });
            }))
        });

        let row = if own {
            div()
                .group(group)
                .flex()
                .items_center()
                .justify_end()
                .gap(px(4.))
                .children(delete_button)
                .child(reply_button)
                .child(bubble)
        } else {
            div()
                .group(group)
                .flex()
                .items_end()
                .gap(px(6.))
                .child(if last {
                    avatar(&message.from, 20.).into_any_element()
                } else {
                    div().w(px(20.)).flex_none().into_any_element()
                })
                .child(bubble)
                .child(reply_button)
        };

        div()
            .flex()
            .flex_col()
            .pt(px(if first { 8. } else { 2. }))
            .children(header)
            .child(row)
            .into_any_element()
    }

    fn render_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        let focused =
            self.inputs.composer.focus_handle(cx).is_focused(window) && window.is_window_active();
        let enabled = self.status.connected();
        div()
            .flex()
            .flex_none()
            .flex_col()
            .gap(px(6.))
            .when_some(self.replying_to.clone(), |d, reply| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(9.))
                        .bg(t.accent_soft)
                        .border_1()
                        .border_color(t.border_strong)
                        .child(icon(Icon::Reply, 12., t.accent_strong))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(11.5))
                                .child(format!("Replying to {}: {}", reply.from, reply.preview)),
                        )
                        .child(
                            small_button("cancel-reply", "Cancel", Some(Icon::Close), true)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.replying_to = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when_some(self.pending_attachment.clone(), |d, attachment| {
                let name = attachment.name.unwrap_or_else(|| "attachment".into());
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(9.))
                        .bg(t.accent_soft)
                        .border_1()
                        .border_color(t.border_strong)
                        .child(icon(Icon::Paperclip, 12., t.accent_strong))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(11.5))
                                .child(name),
                        )
                        .child(
                            small_button("remove-attachment", "Remove", Some(Icon::Close), true)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.pending_attachment = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(4.))
                    .p(px(4.))
                    .rounded(px(12.))
                    .bg(t.surface)
                    .border_1()
                    .border_color(if focused { t.accent } else { t.border })
                    .shadow(if focused {
                        theme::focus_ring()
                    } else {
                        shadow_sm()
                    })
                    .on_action(
                        cx.listener(|this, _: &Submit, window, cx| this.send_input(window, cx)),
                    )
                    .child(
                        icon_button("attach", Icon::Paperclip, false, false).on_click(cx.listener(
                            |this, event: &ClickEvent, window, cx| {
                                if event.modifiers().shift {
                                    this.open_gifs(window, cx);
                                } else {
                                    this.pick_file(cx);
                                }
                            },
                        )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(self.inputs.composer.clone()),
                    )
                    .child(
                        div()
                            .id("send")
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .size(px(30.))
                            .rounded(px(8.))
                            .cursor_pointer()
                            .map(|d| {
                                if enabled {
                                    d.bg(linear_gradient(
                                        160.,
                                        linear_color_stop(t.primary_hover, 0.),
                                        linear_color_stop(t.primary_deep, 1.),
                                    ))
                                    .shadow(glow(t.primary.opacity(0.4), 10.))
                                    .hover(|s| s.opacity(0.9))
                                } else {
                                    d.bg(t.surface_active)
                                }
                            })
                            .active(|s| s.opacity(0.8))
                            .child(icon(
                                Icon::Send,
                                15.,
                                if enabled { t.on_primary } else { t.text_faint },
                            ))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.send_input(window, cx)
                            })),
                    ),
            )
    }

    fn render_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        let viewport = window.viewport_size();
        let width = (f32::from(viewport.width) - 24.0).min(460.0);
        let height = (f32::from(viewport.height) - 24.0).min(560.0);
        let (title, subtitle, badge) = match self.page {
            Page::Host => (
                "Host a room",
                "Share a temporary invite link from this PC",
                Icon::Broadcast,
            ),
            Page::Notes => (
                "Temporary Notes",
                "Kept until you quit TerrorLink",
                Icon::Notes,
            ),
            Page::Changelog => ("Changelog", "What's new in TerrorLink", Icon::Refresh),
            Page::Gifs => (
                "GIFs",
                "Powered by GIPHY · click one to send it",
                Icon::Paperclip,
            ),
            _ => (
                "Settings",
                "Hotkeys, macros and app behaviour",
                Icon::Settings,
            ),
        };
        let content: AnyElement = match self.page {
            Page::Host => self.render_host(cx).into_any_element(),
            Page::Notes => self.render_notes(cx).into_any_element(),
            Page::Gifs => self.render_gifs(cx).into_any_element(),
            Page::Changelog => div()
                .text_size(px(12.))
                .line_height(px(19.))
                .map(|d| match &self.changelog {
                    None => d.text_color(t.text_faint).child("Loading release notes…"),
                    Some(Err(error)) => d.text_color(t.text_faint).child(error.clone()),
                    Some(Ok((title, body))) => d
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title.clone()),
                        )
                        .child(div().my(px(6.)).h(px(1.)).bg(t.divider))
                        .child(crate::ui::markdown::render(body, t.surface_active)),
                })
                .into_any_element(),
            _ => self.render_settings(cx).into_any_element(),
        };
        div()
            .id("scrim")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(t.scrim.opacity(self.config.opacity))
            .occlude()
            .child(
                div()
                    .id("modal")
                    .flex()
                    .flex_col()
                    .w(px(width))
                    .max_h(px(height))
                    .rounded(px(14.))
                    .bg(t.bg_raised.opacity(self.config.opacity))
                    .border_1()
                    .border_color(t.border_strong)
                    .shadow(shadow_lg())
                    .overflow_hidden()
                    .on_mouse_down_out(cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
                        this.set_page(Page::Chat, cx)
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(10.))
                            .px(px(12.))
                            .py(px(10.))
                            .border_b_1()
                            .border_color(t.divider)
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .justify_center()
                                    .size(px(30.))
                                    .rounded(px(8.))
                                    .bg(t.accent_soft)
                                    .border_1()
                                    .border_color(t.border_strong)
                                    .child(icon(badge, 15., t.accent_strong)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(t.text_faint)
                                            .child(subtitle),
                                    ),
                            )
                            .child(
                                icon_button("modal-close", Icon::Close, false, false).on_click(
                                    cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.set_page(Page::Chat, cx)
                                    }),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .id("modal-scroll")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .p(px(12.))
                            .child(content),
                    ),
            )
    }

    fn render_host(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        let hosting = self.hosting;
        let waiting = hosting
            && self.invite.is_empty()
            && self.download.is_none()
            && self.host_error.is_none();
        let status_card = card()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(status_dot(
                        if hosting { t.success } else { t.text_faint },
                        hosting,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(if hosting {
                                "Hosting"
                            } else {
                                "Not hosting"
                            }))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.))
                                    .text_color(t.text_muted)
                                    .child(self.host_status.clone()),
                            ),
                    )
                    .child(if hosting {
                        button("host-toggle", "Stop", ButtonKind::Danger, None)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.stop_host(cx)))
                    } else {
                        button(
                            "host-toggle",
                            "Start hosting",
                            ButtonKind::Primary,
                            Some(Icon::Broadcast),
                        )
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.start_host(cx)))
                    }),
            )
            .when_some(self.host_error.clone(), |d, error| {
                d.child(
                    div()
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(7.))
                        .bg(t.danger_soft)
                        .text_size(px(11.))
                        .text_color(t.danger)
                        .child(error),
                )
            })
            .when_some(self.download.clone(), |d, (fraction, label)| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .text_size(px(11.))
                                .text_color(t.text_muted)
                                .child(label)
                                .child(format!("{:.0}%", fraction * 100.0)),
                        )
                        .child(progress_bar(fraction)),
                )
            })
            .when(waiting, |d| {
                d.child(div().text_size(px(11.)).text_color(t.text_faint).child(
                    "Opening a Cloudflare tunnel. The invite link appears here in a few seconds.",
                ))
            })
            .when(!self.invite.is_empty(), |d| {
                let invite = self.invite.clone();
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .p(px(8.))
                        .rounded(px(9.))
                        .bg(t.input_bg)
                        .border_1()
                        .border_color(t.border_strong)
                        .child(
                            div()
                                .text_size(px(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.text_faint)
                                .child("INVITE LINK"),
                        )
                        .child(
                            div()
                                .font_family("Consolas")
                                .text_size(px(11.5))
                                .text_color(t.accent_strong)
                                .child(invite.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(6.))
                                .child(
                                    button(
                                        "copy-invite",
                                        "Copy link",
                                        ButtonKind::Primary,
                                        Some(Icon::Copy),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _: &ClickEvent, _, cx| {
                                            this.copy_text(&invite, cx)
                                        },
                                    )),
                                )
                                .child(
                                    button(
                                        "join-local",
                                        "Join my room",
                                        ButtonKind::Secondary,
                                        None,
                                    )
                                    .on_click(cx.listener(
                                        |this, _: &ClickEvent, window, cx| {
                                            this.join_local(window, cx)
                                        },
                                    )),
                                ),
                        ),
                )
            });

        let settings = self.host_settings.clone();
        let room_card = card()
            .gap(px(2.))
            .child(
                toggle_row(
                    "allow-embeds",
                    "Embeds",
                    Some("Let links show previews"),
                    settings.allow_embeds,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.set_room_setting(|s| s.allow_embeds = !s.allow_embeds, cx)
                })),
            )
            .child(
                toggle_row(
                    "allow-attachments",
                    "Attachments",
                    Some("Allow images and files up to 20 MB"),
                    settings.allow_attachments,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.set_room_setting(|s| s.allow_attachments = !s.allow_attachments, cx)
                })),
            )
            .child(
                toggle_row(
                    "chat-filter",
                    "Profanity filter",
                    Some("Mask common swear words"),
                    settings.chat_filter,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.set_room_setting(|s| s.chat_filter = !s.chat_filter, cx)
                })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .pt(px(6.))
                    .on_action(cx.listener(|this, _: &Submit, _, cx| this.send_broadcast(cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(self.inputs.broadcast.clone()),
                    )
                    .child(
                        button("broadcast", "Send", ButtonKind::Secondary, Some(Icon::Send))
                            .on_click(
                                cx.listener(|this, _: &ClickEvent, _, cx| this.send_broadcast(cx)),
                            ),
                    ),
            );

        let server = self.server.clone();
        let users_card = card().gap(px(4.)).map(|d| {
            if self.host_users.is_empty() {
                d.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(t.text_faint)
                        .child(if hosting {
                            "Nobody has joined yet"
                        } else {
                            "Start hosting to see who joins"
                        }),
                )
            } else {
                d.children(self.host_users.iter().enumerate().map(|(i, name)| {
                    let server = server.clone();
                    let kick_name = name.clone();
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(avatar(name, 22.))
                        .child(div().flex_1().min_w(px(0.)).truncate().child(name.clone()))
                        .child(
                            small_button(
                                SharedString::from(format!("kick-{i}")),
                                "Kick",
                                None,
                                true,
                            )
                            .on_click(move |_, _, _| {
                                if let Some(server) = &server {
                                    server.kick(&kick_name);
                                }
                            }),
                        )
                }))
            }
        });

        let log_lines: Vec<AnyElement> = if self.logs.is_empty() {
            vec![div()
                .text_color(t.text_faint)
                .child("No log entries")
                .into_any_element()]
        } else {
            self.logs
                .iter()
                .map(|line| {
                    let color = if line.starts_with("[error]") {
                        t.danger
                    } else if line.starts_with("[warn]") {
                        t.warning
                    } else if line.contains("ready") {
                        t.success
                    } else {
                        t.text_muted
                    };
                    div()
                        .text_color(color)
                        .child(line.clone())
                        .into_any_element()
                })
                .collect()
        };

        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(status_card)
            .child(section_label("Room"))
            .child(room_card)
            .child(section_label(format!("People · {}", self.host_users.len())))
            .child(users_card)
            .child(
                div()
                    .flex()
                    .items_end()
                    .justify_between()
                    .child(section_label("Log"))
                    .child(
                        div()
                            .flex()
                            .gap(px(4.))
                            .child(
                                small_button(
                                    "update-cloudflared",
                                    "Update cloudflared",
                                    Some(Icon::Refresh),
                                    false,
                                )
                                .on_click(cx.listener(
                                    |this, _: &ClickEvent, _, _| {
                                        tunnel::check_update(&this.runtime, this.host_tx.clone())
                                    },
                                )),
                            )
                            .child(
                                small_button("clear-log", "Clear", Some(Icon::Trash), false)
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.logs.clear();
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("host-log")
                    .flex()
                    .flex_col()
                    .max_h(px(110.))
                    .overflow_y_scroll()
                    .p(px(8.))
                    .rounded(px(9.))
                    .bg(t.input_bg)
                    .border_1()
                    .border_color(t.border)
                    .font_family("Consolas")
                    .text_size(px(10.5))
                    .line_height(px(15.))
                    .children(log_lines),
            )
    }

    fn render_gifs(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .on_action(cx.listener(|this, _: &Submit, _, cx| this.search_gifs(cx)))
            .child(self.inputs.gif_search.clone())
            .when_some(self.gif_status.clone(), |d, status| {
                d.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(t.text_faint)
                        .child(status),
                )
            })
            .child(
                div()
                    .grid()
                    .grid_cols(3)
                    .gap(px(6.))
                    .children(self.gifs.iter().map(|gif| {
                        let url = gif.url.clone();
                        div()
                            .id(SharedString::from(url.clone()))
                            .w_full()
                            .h(px(100.))
                            .rounded(px(8.))
                            .overflow_hidden()
                            .bg(t.surface)
                            .border_1()
                            .border_color(t.border)
                            .cursor_pointer()
                            .hover(|s| s.border_color(t.accent))
                            .child(
                                img(gif.preview.clone())
                                    .id("img")
                                    .size_full()
                                    .object_fit(ObjectFit::Cover),
                            )
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.send_gif(url.clone(), window, cx)
                            }))
                    })),
            )
    }

    fn render_notes(&mut self, _cx: &mut Context<Self>) -> impl IntoElement {
        self.inputs.notes.clone()
    }

    fn opacity_row(
        id: &'static str,
        label: &'static str,
        hint: &'static str,
        current: f32,
        levels: &[f32],
        set: fn(&mut Config, f32),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme();
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .py(px(4.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .child(div().text_size(px(12.)).child(label))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(t.text_faint)
                            .child(hint),
                    ),
            )
            .children(levels.iter().copied().map(|level| {
                let percent = (level * 100.0).round() as u32;
                let selected = (current - level).abs() < 0.01;
                small_button(
                    SharedString::from(format!("{id}-{percent}")),
                    format!("{percent}%"),
                    None,
                    false,
                )
                .when(selected, |d| {
                    d.bg(t.accent_soft)
                        .border_color(t.accent)
                        .text_color(t.accent_strong)
                })
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    set(&mut this.config, level);
                    this.config.save();
                    cx.notify();
                }))
            }))
    }

    fn render_settings(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        let hotkeys = card()
            .gap(px(4.))
            .children(HOTKEY_LABELS.iter().enumerate().map(|(i, (label, hint))| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .child(div().text_size(px(12.)).child(*label))
                            .when(!hint.is_empty(), |d| {
                                d.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(t.text_faint)
                                        .child(*hint),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w(px(150.))
                            .flex_none()
                            .child(self.inputs.hotkeys[i].clone()),
                    )
            }));

        let macros = card()
            .gap(px(5.))
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(t.text_faint)
                    .child("Press the key while no text box is focused to send the text."),
            )
            .child(
                toggle_row(
                    "macros-unfocused",
                    "Work while TerrorLink is unfocused",
                    Some("Also send macros while you're in another app"),
                    self.config.macros_unfocused,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.config.macros_unfocused = !this.config.macros_unfocused;
                    this.config.save();
                    cx.notify();
                })),
            )
            .children((0..self.inputs.macro_keys.len()).map(|i| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .w(px(84.))
                            .flex_none()
                            .child(self.inputs.macro_keys[i].clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(self.inputs.macro_texts[i].clone()),
                    )
            }));

        let config = &self.config;
        let app_card = card()
            .gap(px(2.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .pb(px(4.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .child(div().text_size(px(12.)).child("Hosting port"))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(t.text_faint)
                                    .child("Local port the chat server listens on"),
                            ),
                    )
                    .child(div().w(px(80.)).flex_none().child(self.inputs.port.clone())),
            )
            .child(
                toggle_row(
                    "start-hidden",
                    "Start hidden in the tray",
                    Some("Launch straight to the system tray"),
                    config.start_hidden,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.config.start_hidden = !this.config.start_hidden;
                    this.config.save();
                    cx.notify();
                })),
            )
            .child(Self::opacity_row(
                "window-opacity",
                "Window opacity",
                "Lower it to see what's behind the window",
                config.opacity,
                &[1.0, 0.85, 0.7, 0.55, 0.4],
                |config, level| config.opacity = level,
                cx,
            ))
            .child(Self::opacity_row(
                "chat-opacity",
                "Chat background",
                "Opacity of the message area behind the bubbles",
                config.chat_opacity,
                &[1.0, 0.7, 0.4, 0.2, 0.0],
                |config, level| config.chat_opacity = level,
                cx,
            ))
            .child(Self::opacity_row(
                "bubble-opacity",
                "Message bubbles",
                "Opacity of the message bubbles themselves",
                config.bubble_opacity,
                &[1.0, 0.7, 0.4, 0.2, 0.0],
                |config, level| config.bubble_opacity = level,
                cx,
            ))
            .child(
                toggle_row(
                    "image-expand",
                    "Click images to expand",
                    Some("Open chat images full-window on click"),
                    config.image_expand,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.config.image_expand = !this.config.image_expand;
                    this.config.save();
                    cx.notify();
                })),
            )
            .child(
                toggle_row("always-on-top", "Always on top", Some("Keep the window above other apps"), config.always_on_top)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        let on = !this.config.always_on_top;
                        this.set_always_on_top(on, cx)
                    })),
            )
            .child(
                toggle_row(
                    "focus-when-hidden",
                    "Focus key works while hidden",
                    Some("Let the focus key bring back a hidden or minimised window (and the overlay)"),
                    config.focus_when_hidden,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.config.focus_when_hidden = !this.config.focus_when_hidden;
                    this.config.save();
                    cx.notify();
                })),
            )
            .child(
                toggle_row(
                    "overlay-mode",
                    "Overlay mode",
                    Some("The focus hotkey opens a type-anywhere strip"),
                    config.true_overlay,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    let on = !this.config.true_overlay;
                    this.set_overlay_mode(on, window, cx)
                })),
            );

        let cloudflared = card().child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .child(div().text_size(px(12.)).child("cloudflared"))
                        .child(div().text_size(px(10.5)).text_color(t.text_faint).child(
                            match &self.cloudflared {
                                Some(version) => format!("Installed: {version}"),
                                None => {
                                    "Downloaded automatically the first time you host".to_string()
                                }
                            },
                        )),
                )
                .child(
                    small_button(
                        "check-updates",
                        "Check for updates",
                        Some(Icon::Refresh),
                        false,
                    )
                    .on_click(cx.listener(|this, _: &ClickEvent, _, _| {
                        tunnel::check_update(&this.runtime, this.host_tx.clone())
                    })),
                ),
        );

        let about = card().child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .when_some(self.logo.clone(), |d, logo| {
                    d.child(img(logo).size(px(28.)).rounded(px(7.)))
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("TerrorLink {}", env!("CARGO_PKG_VERSION"))),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(10.5))
                                .text_color(t.text_faint)
                                .child(format!(
                                    "GPL-3.0-or-later · Logs: {}",
                                    config::log_path().display()
                                )),
                        ),
                )
                .child(
                    small_button("changelog", "Changelog", None, false).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.open_changelog(cx)),
                    ),
                )
                .child(
                    small_button("project-page", "Project page", None, false).on_click(
                        |_, _, cx| cx.open_url("https://github.com/TeutonicTerrror/TerrorLink"),
                    ),
                ),
        );

        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .on_action(cx.listener(|this, _: &Submit, _, cx| this.save_settings(cx)))
            .child(section_label("Hotkeys"))
            .when(
                platform::CAN_ENABLE_KEYBOARD_ACCESS && self.key_hook.is_none(),
                |d| {
                    d.child(
                        card()
                            .gap(px(6.))
                            .child(div().text_size(px(12.)).child("Global hotkeys are off"))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(t.text_faint)
                                    .child("TerrorLink needs to read your keyboard to catch hotkeys, macros and overlay typing while you're in other apps. You'll be asked for your password once."),
                            )
                            .child(
                                small_button(
                                    "enable-keyboard",
                                    if self.enabling_keyboard {
                                        "Waiting for permission..."
                                    } else {
                                        "Turn on global hotkeys"
                                    },
                                    Some(Icon::Check),
                                    false,
                                )
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.enable_keyboard_access(cx)
                                })),
                            ),
                    )
                },
            )
            .child(hotkeys)
            .child(section_label("Text macros"))
            .child(macros)
            .child(section_label("Application"))
            .child(app_card)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .pt(px(4.))
                    .child(
                        button(
                            "save-settings",
                            "Save changes",
                            ButtonKind::Primary,
                            Some(Icon::Check),
                        )
                        .on_click(
                            cx.listener(|this, _: &ClickEvent, _, cx| this.save_settings(cx)),
                        ),
                    )
                    .child(
                        button("quit", "Quit TerrorLink", ButtonKind::Ghost, None).on_click(
                            cx.listener(|this, _: &ClickEvent, window, cx| this.quit(window, cx)),
                        ),
                    )
                    .when_some(self.settings_note.clone(), |d, note| {
                        d.child(
                            div()
                                .flex()
                                .flex_1()
                                .min_w(px(0.))
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(11.))
                                .text_color(t.success)
                                .child(icon(Icon::Check, 12., t.success))
                                .child(div().truncate().child(note)),
                        )
                    }),
            )
            .child(section_label("Tunnel"))
            .child(cloudflared)
            .child(section_label("About"))
            .child(about)
    }

    fn render_overlay(&self) -> impl IntoElement {
        let t = theme();
        let empty = self.overlay.buffer.is_empty();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .justify_center()
            .gap(px(8.))
            .p(px(16.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .when_some(self.logo.clone(), |d, logo| {
                        d.child(img(logo).size(px(20.)).rounded(px(5.)))
                    })
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("TerrorLink"))
                    .child(
                        div()
                            .px(px(6.))
                            .rounded(px(5.))
                            .bg(t.accent_soft)
                            .border_1()
                            .border_color(t.border_strong)
                            .text_size(px(9.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.accent_strong)
                            .child("OVERLAY"),
                    )
                    .child(div().flex_1())
                    .child(div().text_size(px(11.)).text_color(t.text_faint).child(
                        if self.status.connected() {
                            self.room_label()
                        } else {
                            "Not connected".into()
                        },
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .min_h(px(52.))
                    .px(px(14.))
                    .py(px(10.))
                    .rounded(px(12.))
                    .bg(t.input_bg)
                    .border_1()
                    .border_color(t.accent)
                    .shadow(glow(t.primary.opacity(0.45), 16.))
                    .text_size(px(16.))
                    .map(|d| {
                        if empty {
                            d.text_color(t.text_faint).child("Start typing…")
                        } else if self.overlay.select_all {
                            d.child(
                                div()
                                    .bg(t.accent_ring)
                                    .rounded(px(3.))
                                    .child(self.overlay.buffer.clone()),
                            )
                        } else {
                            d.child(self.overlay.buffer.clone())
                                .child(div().w(px(2.)).h(px(18.)).ml(px(1.)).bg(t.accent_strong))
                        }
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(11.))
                    .text_color(t.text_faint)
                    .child(key_cap("Enter"))
                    .child("send")
                    .child(div().w(px(8.)))
                    .child(key_cap("Esc"))
                    .child("cancel"),
            )
    }
}

fn render_image_viewer(
    image: Arc<Image>,
    width: f32,
    height: f32,
    window: &mut Window,
    cx: &mut Context<TerrorLinkApp>,
) -> impl IntoElement {
    let viewport = window.viewport_size();
    let max_w = f32::from(viewport.width) - 40.0;
    let max_h = f32::from(viewport.height) - 40.0;
    let scale = (max_w / width).min(max_h / height).min(1.0);
    div()
        .id("image-viewer")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme().scrim)
        .occlude()
        .cursor_pointer()
        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
            this.expanded_image = None;
            cx.notify();
        }))
        .child(
            img(image)
                .id("img")
                .w(px(width * scale))
                .h(px(height * scale))
                .rounded(px(10.))
                .shadow(shadow_lg()),
        )
}

fn render_toast(text: SharedString, id: u64) -> impl IntoElement {
    let t = theme();
    div()
        .absolute()
        .bottom(px(62.))
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .px(px(16.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.))
                .max_w(px(420.))
                .min_w(px(0.))
                .px(px(12.))
                .py(px(6.))
                .rounded(px(10.))
                .bg(t.surface_hover)
                .border_1()
                .border_color(t.border_strong)
                .shadow(shadow_md())
                .text_size(px(11.5))
                .child(div().flex_none().size(px(6.)).rounded_full().bg(t.accent))
                .child(div().min_w(px(0.)).child(text))
                .with_animation(
                    SharedString::from(format!("toast-{id}")),
                    Animation::new(Duration::from_millis(160)).with_easing(gpui::ease_out_quint()),
                    |el, delta| el.opacity(delta),
                ),
        )
}

fn kofi_logo() -> Arc<Image> {
    static LOGO: std::sync::OnceLock<Arc<Image>> = std::sync::OnceLock::new();
    LOGO.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Svg,
            include_bytes!("../assets/kofi_symbol.svg").to_vec(),
        ))
    })
    .clone()
}

const GIPHY_KEY: &str = "wilSMsUOT0wMPTB7koMsFvrehaAwdDFw";

async fn fetch_gifs(query: String) -> Result<Vec<(Vec<u8>, String)>, String> {
    let endpoint = if query.is_empty() {
        "trending"
    } else {
        "search"
    };
    let mut url = url::Url::parse(&format!("https://api.giphy.com/v1/gifs/{endpoint}"))
        .map_err(|_| "Could not build the GIPHY request.".to_string())?;
    url.query_pairs_mut()
        .append_pair("api_key", GIPHY_KEY)
        .append_pair("limit", "24")
        .append_pair("rating", "pg-13");
    if !query.is_empty() {
        url.query_pairs_mut().append_pair("q", &query);
    }
    let client = giphy_client();
    let response = client
        .get(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| "Could not reach GIPHY. Check your connection.".to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "GIPHY returned an error ({}).",
            response.status().as_u16()
        ));
    }
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|_| "GIPHY sent a response TerrorLink could not read.".to_string())?;
    let picks = gif_urls(&body);
    let previews = futures_util::future::join_all(picks.iter().map(|(preview, _)| {
        let client = client.clone();
        async move {
            let response = client
                .get(preview)
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .ok()?;
            let bytes = response.error_for_status().ok()?.bytes().await.ok()?;
            (bytes.len() <= 4 * 1024 * 1024).then(|| bytes.to_vec())
        }
    }))
    .await;
    Ok(previews
        .into_iter()
        .zip(picks)
        .filter_map(|(preview, (_, full))| Some((preview?, full)))
        .collect())
}

fn gif_urls(body: &serde_json::Value) -> Vec<(String, String)> {
    let url =
        |images: &serde_json::Value, name: &str| images[name]["url"].as_str().map(str::to_string);
    body["data"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let images = &item["images"];
                    let preview = url(images, "fixed_height_small")
                        .or_else(|| url(images, "fixed_height"))?;
                    let full = url(images, "downsized").or_else(|| url(images, "original"))?;
                    Some((preview, full))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn giphy_client() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(format!("TerrorLink/{}", env!("CARGO_PKG_VERSION")))
                .build()
                .unwrap_or_default()
        })
        .clone()
}

async fn download_gif(url: String) -> Result<Vec<u8>, String> {
    let bytes = giphy_client()
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|_| "Could not download that GIF".to_string())?
        .bytes()
        .await
        .map_err(|_| "Could not download that GIF".to_string())?;
    Ok(bytes.to_vec())
}

async fn fetch_release_notes() -> Result<(String, String), String> {
    let version = env!("CARGO_PKG_VERSION");
    let url =
        format!("https://api.github.com/repos/TeutonicTerrror/TerrorLink/releases/tags/{version}");
    let response = reqwest::Client::new()
        .get(url)
        .header("User-Agent", format!("TerrorLink/{version}"))
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| "Could not reach GitHub. Check your connection and try again.".to_string())?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(format!("No release notes for v{version} yet."));
    }
    if !response.status().is_success() {
        return Err(format!(
            "GitHub returned an error ({}).",
            response.status().as_u16()
        ));
    }
    let release: serde_json::Value = response
        .json()
        .await
        .map_err(|_| "GitHub sent release notes TerrorLink could not read.".to_string())?;
    let name = release["name"]
        .as_str()
        .filter(|n| !n.is_empty())
        .unwrap_or(version);
    let date = release["published_at"]
        .as_str()
        .and_then(|d| d.get(..10))
        .unwrap_or_default();
    let title = if date.is_empty() {
        format!("v{name}")
    } else {
        format!("v{name} · {date}")
    };
    let body = release["body"]
        .as_str()
        .unwrap_or("No release notes available.")
        .replace("\r\n", "\n");
    Ok((title, body))
}

fn format_time(ts: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ts)
        .single()
        .map(|time| time.format("%H:%M").to_string())
        .unwrap_or_default()
}

fn is_video(name: &str) -> bool {
    let extension = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        extension.as_str(),
        "mp4" | "m4v" | "mov" | "webm" | "mkv" | "avi" | "wmv"
    )
}

fn write_attachment(attachment: &Attachment, directory: PathBuf) -> Result<PathBuf, String> {
    let (_, payload) = attachment
        .data
        .as_ref()
        .and_then(|data| data.split_once(','))
        .ok_or("Could not decode attachment")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .map_err(|_| "Could not decode attachment")?;
    let name = attachment
        .name
        .clone()
        .unwrap_or_else(|| "attachment.bin".into());
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = if safe.trim().is_empty() {
        "attachment.bin".to_string()
    } else {
        safe
    };
    let path = directory.join(safe);
    std::fs::create_dir_all(&directory)
        .and_then(|_| std::fs::write(&path, &bytes))
        .map_err(|error| format!("Save failed: {error}"))?;
    Ok(path)
}

fn image_too_big(width: u32, height: u32) -> bool {
    width == 0
        || height == 0
        || width > 8000
        || height > 8000
        || width as u64 * height as u64 > 40_000_000
}

fn decode_image(attachment: &Attachment) -> Option<CachedImage> {
    let data = attachment.data.as_ref()?;
    let (meta, payload) = data.split_once(',')?;
    let mime = attachment.mime.clone().unwrap_or_else(|| meta.to_string());
    let format = if attachment.kind == "gif" || mime.contains("gif") {
        ImageFormat::Gif
    } else if mime.contains("png") {
        ImageFormat::Png
    } else if mime.contains("jpeg") || mime.contains("jpg") {
        ImageFormat::Jpeg
    } else if mime.contains("webp") {
        ImageFormat::Webp
    } else {
        return None;
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .ok()?;
    let (width, height) = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    if image_too_big(width, height) {
        return None;
    }
    Some(CachedImage {
        image: Arc::new(Image::from_bytes(format, bytes)),
        width: width as f32,
        height: height as f32,
    })
}

fn binding_matches(binding: &str, vk: u32, ctrl: bool, shift: bool, alt: bool) -> bool {
    let mut parts: Vec<&str> = binding
        .split('+')
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .collect();
    if binding.trim_end().ends_with("++") || binding.trim() == "+" {
        parts.push("+");
    }
    let Some(key) = parts.pop() else {
        return false;
    };
    let mut need = (false, false, false);
    for part in parts {
        match part.to_ascii_lowercase().as_str() {
            "control" | "ctrl" => need.0 = true,
            "shift" => need.1 = true,
            "alt" => need.2 = true,
            _ => {}
        }
    }
    if need != (ctrl, shift, alt) {
        return false;
    }
    let mut chars = key.chars();
    if let (Some(first), None) = (chars.next(), chars.next()) {
        let wanted = first.to_ascii_lowercase();
        return vk_char(vk)
            .map(|found| found.to_ascii_lowercase() == wanted)
            .unwrap_or(false);
    }
    match key.to_ascii_lowercase().as_str() {
        "space" => vk == 32,
        "tab" => vk == 9,
        "enter" | "return" => vk == 13,
        "escape" | "esc" => vk == 27,
        "backspace" => vk == 8,
        "delete" | "del" => vk == 46,
        "insert" | "ins" => vk == 45,
        "home" => vk == 36,
        "end" => vk == 35,
        "pageup" => vk == 33,
        "pagedown" => vk == 34,
        "up" => vk == 38,
        "down" => vk == 40,
        "left" => vk == 37,
        "right" => vk == 39,
        other => other
            .strip_prefix('f')
            .and_then(|n| n.parse::<u32>().ok())
            .map(|n| (1..=24).contains(&n) && vk == 111 + n)
            .unwrap_or(false),
    }
}

fn binding_for(config: &Config, hotkey: Hotkey) -> &str {
    match hotkey {
        Hotkey::Toggle => &config.toggle_key,
        Hotkey::Focus => &config.focus_key,
        Hotkey::HostPanel => &config.host_panel_key,
        Hotkey::Settings => &config.settings_key,
        Hotkey::CopyInvite => &config.copy_invite_key,
        Hotkey::HostToggle => &config.host_toggle_key,
    }
}

fn binding_has_modifier(binding: &str) -> bool {
    binding
        .split('+')
        .map(|part| part.trim().to_ascii_lowercase())
        .any(|part| matches!(part.as_str(), "control" | "ctrl" | "shift" | "alt"))
}

fn vk_char(vk: u32) -> Option<char> {
    match vk {
        32 => Some(' '),
        48..=57 => char::from_u32(vk),
        65..=90 => char::from_u32(vk).map(|c| c.to_ascii_lowercase()),
        96..=105 => char::from_u32(48 + (vk - 96)),
        106 => Some('*'),
        107 => Some('+'),
        109 => Some('-'),
        110 => Some('.'),
        111 => Some('/'),
        186 => Some(';'),
        187 => Some('='),
        188 => Some(','),
        189 => Some('-'),
        190 => Some('.'),
        191 => Some('/'),
        192 => Some('`'),
        219 => Some('['),
        220 => Some('\\'),
        221 => Some(']'),
        222 => Some('\''),
        _ => None,
    }
}

fn shift_char(base: char) -> char {
    match base {
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        '-' => '_',
        '=' => '+',
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        ';' => ':',
        '\'' => '"',
        ',' => '<',
        '.' => '>',
        '/' => '?',
        '`' => '~',
        other => other.to_ascii_uppercase(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn oversized_images_are_rejected() {
        assert!(!super::image_too_big(1920, 1080));
        assert!(super::image_too_big(0, 10));
        assert!(super::image_too_big(40000, 40000));
        assert!(super::image_too_big(7000, 7000));
        assert!(super::image_too_big(u32::MAX, u32::MAX));
    }

    #[test]
    fn only_video_extensions_are_playable() {
        assert!(super::is_video("clip.MP4"));
        assert!(!super::is_video("clip.mp4.exe"));
        assert!(!super::is_video("mp4"));
    }

    #[test]
    fn gif_urls_reads_giphy_shape() {
        let body = serde_json::json!({"data": [
            {"images": {
                "fixed_height_small": {"url": "https://x/small.gif"},
                "downsized": {"url": "https://x/down.gif"},
                "original": {"url": "https://x/orig.gif"}
            }},
            {"images": {
                "fixed_height": {"url": "https://x/fixed.gif"},
                "original": {"url": "https://x/orig2.gif"}
            }},
            {"images": {}}
        ]});
        assert_eq!(
            super::gif_urls(&body),
            vec![
                (
                    "https://x/small.gif".to_string(),
                    "https://x/down.gif".to_string()
                ),
                (
                    "https://x/fixed.gif".to_string(),
                    "https://x/orig2.gif".to_string()
                ),
            ]
        );
    }
}
