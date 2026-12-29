use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::thread;

use tokio::sync::mpsc::UnboundedSender;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[derive(Clone, Copy, Debug)]
pub struct KeyEvent {
    pub vk: u32,
    pub down: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

pub struct KeyHook {
    #[cfg_attr(not(windows), allow(dead_code))]
    thread_id: u32,
}

impl KeyHook {
    pub fn stop(&self) {
        #[cfg(target_os = "linux")]
        evdev::set_capture(false);
        #[cfg(windows)]
        unsafe {
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

static HOOK_SENDER: OnceLock<UnboundedSender<KeyEvent>> = OnceLock::new();

static CAPTURE_KEYS: AtomicBool = AtomicBool::new(false);

pub fn set_key_capture(capture: bool) {
    CAPTURE_KEYS.store(capture, Ordering::SeqCst);
    #[cfg(target_os = "linux")]
    evdev::set_capture(capture);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hotkey {
    Toggle,
    Focus,
    HostPanel,
    Settings,
    CopyInvite,
    HostToggle,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl Hotkey {
    pub const ALL: [Hotkey; 6] = [
        Hotkey::Toggle,
        Hotkey::Focus,
        Hotkey::HostPanel,
        Hotkey::Settings,
        Hotkey::CopyInvite,
        Hotkey::HostToggle,
    ];

    fn id(self) -> &'static str {
        match self {
            Hotkey::Toggle => "toggle",
            Hotkey::Focus => "focus",
            Hotkey::HostPanel => "host-panel",
            Hotkey::Settings => "settings",
            Hotkey::CopyInvite => "copy-invite",
            Hotkey::HostToggle => "host-toggle",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Hotkey::Toggle => "Show or hide TerrorLink",
            Hotkey::Focus => "Focus the TerrorLink composer",
            Hotkey::HostPanel => "Open the host panel",
            Hotkey::Settings => "Open settings",
            Hotkey::CopyInvite => "Copy the invite link",
            Hotkey::HostToggle => "Start or stop hosting",
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn is_modifier(vk: u32) -> bool {
    matches!(vk, 16 | 17 | 18 | 91 | 92 | 160..=165)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn apply_modifier(mods: u8, vk: u32, down: bool) -> u8 {
    if !(160..=165).contains(&vk) {
        return mods;
    }
    let bit = 1 << (vk - 160);
    if down {
        mods | bit
    } else {
        mods & !bit
    }
}

#[cfg(windows)]
mod hook {
    use super::{apply_modifier, is_modifier, KeyEvent, CAPTURE_KEYS, HOOK_SENDER};
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::mpsc::Sender;
    use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, SetWindowsHookExW, TranslateMessage,
        UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_INJECTED, MSG,
        WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    static MODIFIERS: AtomicU8 = AtomicU8::new(0);

    unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let message = wparam.0 as u32;
            let down = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
            let up = message == WM_KEYUP || message == WM_SYSKEYUP;
            if down || up {
                if let Some(sender) = HOOK_SENDER.get() {
                    let mods = apply_modifier(MODIFIERS.load(Ordering::SeqCst), info.vkCode, down);
                    MODIFIERS.store(mods, Ordering::SeqCst);
                    let _ = sender.send(KeyEvent {
                        vk: info.vkCode,
                        down,
                        ctrl: mods & 0b0000_1100 != 0,
                        shift: mods & 0b0000_0011 != 0,
                        alt: mods & 0b0011_0000 != 0 || info.flags.0 & LLKHF_ALTDOWN.0 != 0,
                    });
                }
                let injected = info.flags.0 & LLKHF_INJECTED.0 != 0;
                if CAPTURE_KEYS.load(Ordering::SeqCst) && !injected && !is_modifier(info.vkCode) {
                    return LRESULT(1);
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }

    pub fn run(ready: Sender<Option<u32>>) {
        unsafe {
            let module: Option<HINSTANCE> = GetModuleHandleW(None).ok().map(|m| m.into());
            let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) {
                Ok(hook) => hook,
                Err(error) => {
                    crate::config::append_log(&format!("keyboard hook failed: {error}"));
                    let _ = ready.send(None);
                    return;
                }
            };
            let _ = ready.send(Some(GetCurrentThreadId()));
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            let _ = UnhookWindowsHookEx(hook);
        }
    }
}

#[cfg(target_os = "linux")]
mod evdev {
    use super::{apply_modifier, KeyEvent, CAPTURE_KEYS, HOOK_SENDER};
    use std::collections::HashSet;
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};

    const EVIOCGRAB: u64 = 0x4004_4590;
    const EVIOCGBIT_KEY: u64 = (2 << 30) | (96 << 16) | (0x45 << 8) | 0x21;
    const EV_KEY: u16 = 1;

    struct Keyboard {
        file: File,
        held: AtomicUsize,
        grabbed: AtomicBool,
    }

    impl Keyboard {
        fn set_grab(&self, grab: bool) {
            if self.grabbed.swap(grab, Ordering::SeqCst) != grab {
                unsafe {
                    libc::ioctl(self.file.as_raw_fd(), EVIOCGRAB as _, grab as libc::c_int);
                }
            }
        }

        fn sync_grab(&self) {
            let capture = CAPTURE_KEYS.load(Ordering::SeqCst);
            if !capture {
                self.set_grab(false);
            } else if self.held.load(Ordering::SeqCst) == 0 {
                self.set_grab(true);
            }
        }
    }

    static KEYBOARDS: OnceLock<Vec<Arc<Keyboard>>> = OnceLock::new();
    static MODIFIERS: AtomicU8 = AtomicU8::new(0);

    pub fn set_capture(_capture: bool) {
        for keyboard in KEYBOARDS.get().into_iter().flatten() {
            keyboard.sync_grab();
        }
    }

    fn is_keyboard(file: &File) -> bool {
        let mut bits = [0u8; 96];
        let read = unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGBIT_KEY as _, bits.as_mut_ptr()) };
        let has = |code: usize| bits[code / 8] >> (code % 8) & 1 == 1;
        read > 0 && [28, 30, 44, 57].into_iter().all(has)
    }

    pub fn start() -> bool {
        let keyboards: Vec<Arc<Keyboard>> = std::fs::read_dir("/dev/input")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("event"))
            .filter_map(|entry| File::open(entry.path()).ok())
            .filter(is_keyboard)
            .map(|file| {
                Arc::new(Keyboard {
                    file,
                    held: AtomicUsize::new(0),
                    grabbed: AtomicBool::new(false),
                })
            })
            .collect();
        if keyboards.is_empty() || KEYBOARDS.set(keyboards.clone()).is_err() {
            return false;
        }
        for keyboard in keyboards {
            let _ = std::thread::Builder::new()
                .name("terrorlink-evdev".into())
                .spawn(move || read(keyboard));
        }
        true
    }

    fn read(keyboard: Arc<Keyboard>) {
        let mut held = HashSet::new();
        let mut buffer = [0u8; std::mem::size_of::<libc::input_event>()];
        while (&keyboard.file).read_exact(&mut buffer).is_ok() {
            let event: libc::input_event =
                unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast()) };
            if event.type_ != EV_KEY {
                continue;
            }
            let down = event.value != 0;
            if down {
                held.insert(event.code);
            } else {
                held.remove(&event.code);
            }
            keyboard.held.store(held.len(), Ordering::SeqCst);
            if let (Some(vk), Some(sender)) = (vk_from_evdev(event.code), HOOK_SENDER.get()) {
                let mods = apply_modifier(MODIFIERS.load(Ordering::SeqCst), vk, down);
                MODIFIERS.store(mods, Ordering::SeqCst);
                let _ = sender.send(KeyEvent {
                    vk,
                    down,
                    ctrl: mods & 0b0000_1100 != 0,
                    shift: mods & 0b0000_0011 != 0,
                    alt: mods & 0b0011_0000 != 0,
                });
            }
            keyboard.sync_grab();
        }
        keyboard.set_grab(false);
    }

    pub(super) fn vk_from_evdev(code: u16) -> Option<u32> {
        let row = |start: u16, keys: &str| {
            code.checked_sub(start)
                .and_then(|i| keys.as_bytes().get(i as usize))
                .map(|&key| key as u32)
        };
        let vk = match code {
            1 => 27,
            2..=10 => 47 + code as u32,
            11 => 48,
            12 => 189,
            13 => 187,
            14 => 8,
            15 => 9,
            16..=25 => row(16, "QWERTYUIOP")?,
            26 => 219,
            27 => 221,
            28 | 96 => 13,
            29 => 162,
            30..=38 => row(30, "ASDFGHJKL")?,
            39 => 186,
            40 => 222,
            41 => 192,
            42 => 160,
            43 => 220,
            44..=50 => row(44, "ZXCVBNM")?,
            51 => 188,
            52 => 190,
            53 => 191,
            54 => 161,
            55 => 106,
            56 => 164,
            57 => 32,
            58 => 20,
            59..=68 => 53 + code as u32,
            69 => 144,
            70 => 145,
            71 => 103,
            72 => 104,
            73 => 105,
            74 => 109,
            75 => 100,
            76 => 101,
            77 => 102,
            78 => 107,
            79 => 97,
            80 => 98,
            81 => 99,
            82 => 96,
            83 => 110,
            86 => 226,
            87 => 122,
            88 => 123,
            97 => 163,
            98 => 111,
            100 => 165,
            102 => 36,
            103 => 38,
            104 => 33,
            105 => 37,
            106 => 39,
            107 => 35,
            108 => 40,
            109 => 34,
            110 => 45,
            111 => 46,
            125 => 91,
            126 => 92,
            183..=194 => code as u32 - 59,
            _ => return None,
        };
        Some(vk)
    }
}

#[cfg(target_os = "linux")]
mod portal {
    use super::Hotkey;
    use futures_util::StreamExt;
    use std::collections::HashMap;
    use tokio::sync::mpsc::UnboundedSender;
    use zbus::zvariant::{ObjectPath, OwnedValue, Value};
    use zbus::{Connection, MatchRule, MessageStream};

    pub const APP_ID: &str = "io.github.TeutonicTerrror.TerrorLink";
    const DESTINATION: &str = "org.freedesktop.portal.Desktop";
    const PATH: &str = "/org/freedesktop/portal/desktop";
    const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";

    pub fn trigger(binding: &str) -> Option<String> {
        let mut parts: Vec<&str> = binding
            .split('+')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        if binding.trim_end().ends_with("++") || binding.trim() == "+" {
            parts.push("+");
        }
        let key = parts.pop()?;
        let mut modifiers = Vec::new();
        for part in parts {
            match part.to_ascii_lowercase().as_str() {
                "control" | "ctrl" => modifiers.push("CTRL"),
                "shift" => modifiers.push("SHIFT"),
                "alt" => modifiers.push("ALT"),
                _ => return None,
            }
        }
        if modifiers.is_empty() {
            return None;
        }
        let lower = key.to_ascii_lowercase();
        let mut chars = lower.chars();
        let name = match (chars.next()?, chars.next()) {
            (c, None) if c.is_ascii_alphanumeric() => c.to_string(),
            (c, None) => match c {
                '/' => "slash",
                '[' => "bracketleft",
                ']' => "bracketright",
                '.' => "period",
                ',' => "comma",
                ';' => "semicolon",
                '\'' => "apostrophe",
                '-' => "minus",
                '=' => "equal",
                '+' => "plus",
                '`' => "grave",
                '\\' => "backslash",
                _ => return None,
            }
            .to_string(),
            _ => match lower.as_str() {
                "space" => "space".to_string(),
                "tab" => "Tab".to_string(),
                "enter" | "return" => "Return".to_string(),
                "escape" | "esc" => "Escape".to_string(),
                "backspace" => "BackSpace".to_string(),
                "delete" | "del" => "Delete".to_string(),
                "insert" | "ins" => "Insert".to_string(),
                "home" => "Home".to_string(),
                "end" => "End".to_string(),
                "pageup" => "Page_Up".to_string(),
                "pagedown" => "Page_Down".to_string(),
                "up" => "Up".to_string(),
                "down" => "Down".to_string(),
                "left" => "Left".to_string(),
                "right" => "Right".to_string(),
                other => {
                    let n: u32 = other.strip_prefix('f')?.parse().ok()?;
                    if !(1..=24).contains(&n) {
                        return None;
                    }
                    format!("F{n}")
                }
            },
        };
        modifiers.push(&name);
        Some(modifiers.join("+"))
    }

    async fn request<B>(
        connection: &Connection,
        sender: &str,
        token: &str,
        method: &str,
        body: &B,
    ) -> zbus::Result<()>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let path = format!("{PATH}/request/{sender}/{token}");
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.portal.Request")?
            .member("Response")?
            .path(path.as_str())?
            .build();
        let mut responses = MessageStream::for_match_rule(rule, connection, Some(1)).await?;
        connection
            .call_method(Some(DESTINATION), PATH, Some(SHORTCUTS), method, body)
            .await?;
        let message = responses
            .next()
            .await
            .ok_or_else(|| zbus::Error::Failure(format!("{method} got no response")))??;
        let (code, _): (u32, HashMap<String, OwnedValue>) = message.body().deserialize()?;
        if code != 0 {
            return Err(zbus::Error::Failure(format!("{method} was declined")));
        }
        Ok(())
    }

    pub async fn release() -> zbus::Result<()> {
        let connection = zbus::connection::Builder::session()?.build().await?;
        for hotkey in Hotkey::ALL {
            let _ = connection
                .call_method(
                    Some("org.kde.kglobalaccel"),
                    "/kglobalaccel",
                    Some("org.kde.KGlobalAccel"),
                    "unregister",
                    &(APP_ID, hotkey.id()),
                )
                .await;
        }
        Ok(())
    }

    pub async fn run(
        bindings: Vec<(Hotkey, String)>,
        sender: UnboundedSender<Hotkey>,
    ) -> zbus::Result<()> {
        let connection = zbus::connection::Builder::session()?.build().await?;
        connection
            .call_method(
                Some(DESTINATION),
                PATH,
                Some("org.freedesktop.host.portal.Registry"),
                "Register",
                &(APP_ID, HashMap::<&str, Value>::new()),
            )
            .await?;
        let name = connection
            .unique_name()
            .map(|name| name.trim_start_matches(':').replace('.', "_"))
            .unwrap_or_default();
        let session_token = format!("terrorlink{}", std::process::id());
        let session = format!("{PATH}/session/{name}/{session_token}");

        let create = HashMap::from([
            ("handle_token", Value::from("terrorlink_create")),
            ("session_handle_token", Value::from(session_token.as_str())),
        ]);
        request(
            &connection,
            &name,
            "terrorlink_create",
            "CreateSession",
            &(create,),
        )
        .await?;

        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(SHORTCUTS)?
            .member("Activated")?
            .build();
        let mut activated = MessageStream::for_match_rule(rule, &connection, None).await?;

        let shortcuts: Vec<(&str, HashMap<&str, Value>)> = bindings
            .iter()
            .map(|(hotkey, binding)| {
                let mut info = HashMap::from([("description", Value::from(hotkey.description()))]);
                if let Some(trigger) = trigger(binding) {
                    info.insert("preferred_trigger", Value::from(trigger));
                }
                (hotkey.id(), info)
            })
            .collect();
        let bind = HashMap::from([("handle_token", Value::from("terrorlink_bind"))]);
        let session_path = ObjectPath::try_from(session.as_str())?;
        request(
            &connection,
            &name,
            "terrorlink_bind",
            "BindShortcuts",
            &(session_path, shortcuts, "", bind),
        )
        .await?;
        crate::config::append_log("[hotkeys] desktop portal shortcuts bound");

        while let Some(Ok(message)) = activated.next().await {
            let Ok((_, id, _, _)) =
                message
                    .body()
                    .deserialize::<(ObjectPath, String, u64, HashMap<String, OwnedValue>)>()
            else {
                continue;
            };
            if let Some(hotkey) = Hotkey::ALL.into_iter().find(|hotkey| hotkey.id() == id) {
                if sender.send(hotkey).is_err() {
                    break;
                }
            }
        }
        Ok(())
    }
}

pub fn start_shortcut_portal(
    runtime: &tokio::runtime::Runtime,
    bindings: Vec<(Hotkey, String)>,
    sender: UnboundedSender<Hotkey>,
) -> Option<tokio::task::JoinHandle<()>> {
    #[cfg(target_os = "linux")]
    {
        Some(runtime.spawn(async move {
            if let Err(error) = portal::run(bindings, sender).await {
                crate::config::append_log(&format!("global shortcuts portal failed: {error}"));
            }
        }))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (runtime, bindings, sender);
        None
    }
}

pub fn release_portal_shortcuts(runtime: &tokio::runtime::Runtime) {
    #[cfg(target_os = "linux")]
    runtime.spawn(async {
        let _ = portal::release().await;
    });
    #[cfg(not(target_os = "linux"))]
    let _ = runtime;
}

pub const CAN_ENABLE_KEYBOARD_ACCESS: bool = cfg!(target_os = "linux");

pub fn enable_keyboard_access() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};
        const RULE: &str = "SUBSYSTEM==\"input\", KERNEL==\"event*\", ENV{ID_INPUT_KEYBOARD}==\"1\", TAG+=\"uaccess\"\n";
        const SCRIPT: &str = "cat > /etc/udev/rules.d/70-terrorlink-keyboard.rules && udevadm control --reload && udevadm trigger --subsystem-match=input --action=change && udevadm settle";
        let Ok(mut child) = Command::new("pkexec")
            .args(["/bin/sh", "-c", SCRIPT])
            .stdin(Stdio::piped())
            .spawn()
        else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(RULE.as_bytes());
        }
        child.wait().is_ok_and(|status| status.success())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub fn retry_key_hook() -> Option<KeyHook> {
    #[cfg(target_os = "linux")]
    {
        evdev::start().then_some(KeyHook { thread_id: 0 })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub fn integrate_desktop() {
    #[cfg(target_os = "linux")]
    {
        let Some(data) = dirs::data_dir() else {
            return;
        };
        let Some(exe) = std::env::var_os("APPIMAGE")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_exe().ok())
        else {
            return;
        };
        let template =
            include_str!("../packaging/linux/io.github.TeutonicTerrror.TerrorLink.desktop");
        let entry = template
            .lines()
            .map(|line| {
                if line.starts_with("Exec=") {
                    format!("Exec=\"{}\" %U", exe.display())
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let desktop = data.join("applications").join(format!("{APP_ID}.desktop"));
        if std::fs::read_to_string(&desktop).ok().as_deref() != Some(entry.as_str()) {
            let _ = std::fs::create_dir_all(data.join("applications"));
            let _ = std::fs::write(&desktop, entry);
        }
        let icon = data.join("icons/hicolor/256x256/apps/terrorlink.png");
        if !icon.exists() {
            if let Some(rgba) = crate::theme::render_logo_rgba(256) {
                if let Some(image) = image::RgbaImage::from_raw(256, 256, rgba) {
                    let _ = std::fs::create_dir_all(icon.parent().unwrap_or(&data));
                    let _ = image.save_with_format(&icon, image::ImageFormat::Png);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub const APP_ID: &str = portal::APP_ID;

pub fn start_key_hook(sender: UnboundedSender<KeyEvent>) -> Option<KeyHook> {
    if HOOK_SENDER.set(sender).is_err() {
        return None;
    }
    #[cfg(target_os = "linux")]
    if evdev::start() {
        return Some(KeyHook { thread_id: 0 });
    }
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Option<u32>>();
    thread::Builder::new()
        .name("terrorlink-keyhook".into())
        .spawn(move || {
            #[cfg(windows)]
            hook::run(ready_tx);
            #[cfg(not(windows))]
            let _ = ready_tx.send(None);
        })
        .ok()?;
    let thread_id = ready_rx.recv().ok()??;
    Some(KeyHook { thread_id })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    Click,
    Toggle,
    HostToggle,
    Settings,
    Quit,
}

pub struct TrayState {
    icon_rgba: Vec<u8>,
    size: u32,
    tray: TrayIcon,
    host_item: MenuItem,
    toggle_item: MenuItem,
}

impl TrayState {
    pub fn set_hosting(&self, hosting: bool) {
        self.host_item.set_text(if hosting {
            "Stop hosting"
        } else {
            "Start hosting"
        });
        let _ = self.tray.set_tooltip(Some(if hosting {
            "TerrorLink - hosting"
        } else {
            "TerrorLink"
        }));
    }

    pub fn set_unread(&self, count: u32) {
        let mut rgba = self.icon_rgba.clone();
        if count > 0 {
            let (badge, size) = (unread_badge(count), self.size as usize);
            for (i, pixel) in badge
                .as_chunks::<4>()
                .0
                .iter()
                .enumerate()
                .filter(|(_, pixel)| pixel[3] > 0)
            {
                let (x, y) = (size - BADGE + i % BADGE, size - BADGE + i / BADGE);
                rgba[(y * size + x) * 4..][..4].copy_from_slice(pixel);
            }
        }
        if let Ok(icon) = Icon::from_rgba(rgba, self.size, self.size) {
            let _ = self.tray.set_icon(Some(icon));
        }
    }

    pub fn set_window_visible(&self, visible: bool) {
        self.toggle_item.set_text(if visible {
            "Hide TerrorLink"
        } else {
            "Show TerrorLink"
        });
    }
}

#[cfg(not(target_os = "linux"))]
pub type Tray = TrayState;

#[cfg(not(target_os = "linux"))]
pub fn create_tray(
    icon_rgba: Vec<u8>,
    size: u32,
    actions: UnboundedSender<TrayAction>,
) -> Option<Tray> {
    build_tray(icon_rgba, size, actions)
}

#[cfg(target_os = "linux")]
type TrayCommand = Box<dyn FnOnce(&TrayState) + Send>;

#[cfg(target_os = "linux")]
pub struct Tray {
    commands: std::sync::mpsc::Sender<TrayCommand>,
}

#[cfg(target_os = "linux")]
impl Tray {
    fn run(&self, command: impl FnOnce(&TrayState) + Send + 'static) {
        let _ = self.commands.send(Box::new(command));
    }

    pub fn set_hosting(&self, hosting: bool) {
        self.run(move |tray| tray.set_hosting(hosting));
    }

    pub fn set_unread(&self, count: u32) {
        self.run(move |tray| tray.set_unread(count));
    }

    pub fn set_window_visible(&self, visible: bool) {
        self.run(move |tray| tray.set_window_visible(visible));
    }
}

#[cfg(target_os = "linux")]
pub fn create_tray(
    icon_rgba: Vec<u8>,
    size: u32,
    actions: UnboundedSender<TrayAction>,
) -> Option<Tray> {
    let (commands, inbox) = std::sync::mpsc::channel::<TrayCommand>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
    thread::Builder::new()
        .name("terrorlink-tray".into())
        .spawn(move || {
            if gtk::init().is_err() {
                let _ = ready_tx.send(false);
                return;
            }
            let Some(tray) = build_tray(icon_rgba, size, actions) else {
                let _ = ready_tx.send(false);
                return;
            };
            let _ = ready_tx.send(true);
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || loop {
                match inbox.try_recv() {
                    Ok(command) => command(&tray),
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        return gtk::glib::ControlFlow::Continue
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        gtk::main_quit();
                        return gtk::glib::ControlFlow::Break;
                    }
                }
            });
            gtk::main();
        })
        .ok()?;
    ready_rx
        .recv()
        .unwrap_or(false)
        .then_some(Tray { commands })
}

fn build_tray(
    icon_rgba: Vec<u8>,
    size: u32,
    actions: UnboundedSender<TrayAction>,
) -> Option<TrayState> {
    let menu = Menu::new();
    let toggle = MenuItem::with_id("toggle", "Hide TerrorLink", true, None);
    let host = MenuItem::with_id("host", "Start hosting", true, None);
    let settings = MenuItem::with_id("settings", "Settings", true, None);
    let quit = MenuItem::with_id("quit", "Quit TerrorLink", true, None);
    let _ = menu.append(&toggle);
    let _ = menu.append(&host);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&settings);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&quit);

    let menu_actions = actions.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let action = match event.id.0.as_str() {
            "toggle" => TrayAction::Toggle,
            "host" => TrayAction::HostToggle,
            "settings" => TrayAction::Settings,
            "quit" => TrayAction::Quit,
            _ => return,
        };
        let _ = menu_actions.send(action);
    }));
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            let _ = actions.send(TrayAction::Click);
        }
    }));

    if (size as usize) < BADGE {
        return None;
    }
    let icon = Icon::from_rgba(icon_rgba.clone(), size, size).ok()?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("TerrorLink")
        .with_icon(icon)
        .with_menu_on_left_click(false)
        .build()
        .ok()?;
    Some(TrayState {
        icon_rgba,
        size,
        tray,
        host_item: host,
        toggle_item: toggle,
    })
}

const BADGE: usize = 20;

fn unread_badge(count: u32) -> Vec<u8> {
    const GLYPHS: [u16; 10] = [
        0b010_110_010_010_111,
        0b111_001_111_100_111,
        0b111_001_111_001_111,
        0b101_101_111_001_001,
        0b111_100_111_001_111,
        0b111_100_111_101_111,
        0b111_001_010_010_010,
        0b111_101_111_101_111,
        0b111_101_111_001_111,
        0b000_010_111_010_000,
    ];
    let mut rgba = vec![0u8; BADGE * BADGE * 4];
    for (i, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (dx, dy) = ((i % BADGE) as i32 * 2 - 19, (i / BADGE) as i32 * 2 - 19);
        if dx * dx + dy * dy <= 400 {
            pixel.copy_from_slice(&[229, 57, 53, 255]);
        }
    }
    let glyphs: &[usize] = if count > 9 {
        &[8, 9]
    } else {
        &[count.max(1) as usize - 1]
    };
    let left = (BADGE - (glyphs.len() * 8 - 2)) / 2;
    for (n, glyph) in glyphs.iter().enumerate() {
        for bit in (0..15).filter(|bit| GLYPHS[*glyph] >> (14 - bit) & 1 == 1) {
            for sub in 0..4 {
                let (x, y) = (
                    left + n * 8 + bit % 3 * 2 + sub % 2,
                    5 + bit / 3 * 2 + sub / 2,
                );
                rgba[(y * BADGE + x) * 4..][..4].copy_from_slice(&[255; 4]);
            }
        }
    }
    rgba
}

pub fn set_taskbar_unread(raw: isize, count: u32) {
    #[cfg(windows)]
    unsafe {
        use windows::core::w;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
        use windows::Win32::UI::Shell::{ITaskbarList3, TaskbarList};
        use windows::Win32::UI::WindowsAndMessaging::{CreateIcon, DestroyIcon, HICON};
        let Ok(taskbar) =
            CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
        else {
            return;
        };
        let _ = taskbar.HrInit();
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        let icon = (count > 0)
            .then(|| {
                let mut bgra = unread_badge(count);
                bgra.as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .for_each(|pixel| pixel.swap(0, 2));
                let mask = vec![0u8; BADGE.div_ceil(16) * 2 * BADGE];
                CreateIcon(
                    None,
                    BADGE as i32,
                    BADGE as i32,
                    1,
                    32,
                    mask.as_ptr(),
                    bgra.as_ptr(),
                )
                .ok()
            })
            .flatten();
        let _ = taskbar.SetOverlayIcon(
            hwnd,
            icon.unwrap_or(HICON::default()),
            w!("Unread messages"),
        );
        if let Some(icon) = icon {
            let _ = DestroyIcon(icon);
        }
    }
    #[cfg(not(windows))]
    let _ = (raw, count);
}

pub fn claim_single_instance(wait: bool) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::core::w;
        use windows::Win32::Foundation::{
            GetLastError, ERROR_ALREADY_EXISTS, WAIT_ABANDONED, WAIT_OBJECT_0,
        };
        use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        let Ok(mutex) = CreateMutexW(None, true, w!("Local\\TerrorLink-single-instance")) else {
            return true;
        };
        if GetLastError() != ERROR_ALREADY_EXISTS {
            return true;
        }
        wait && matches!(
            WaitForSingleObject(mutex, 15_000),
            WAIT_OBJECT_0 | WAIT_ABANDONED
        )
    }
    #[cfg(not(windows))]
    {
        let path = crate::config::app_dir().join("instance.lock");
        let _ = std::fs::create_dir_all(crate::config::app_dir());
        let Ok(file) = std::fs::File::create(&path) else {
            return true;
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            match file.try_lock() {
                Ok(()) => {
                    std::mem::forget(file);
                    return true;
                }
                Err(std::fs::TryLockError::WouldBlock)
                    if wait && std::time::Instant::now() < deadline =>
                {
                    thread::sleep(std::time::Duration::from_millis(250));
                }
                Err(std::fs::TryLockError::WouldBlock) => return false,
                Err(std::fs::TryLockError::Error(_)) => return true,
            }
        }
    }
}

pub fn show_already_running() {
    #[cfg(windows)]
    unsafe {
        use windows::core::w;
        use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};
        use windows::Win32::UI::WindowsAndMessaging::{
            AllowSetForegroundWindow, MessageBoxW, ASFW_ANY, MB_ICONINFORMATION, MB_OK,
        };
        if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\TerrorLink-show")) {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            if SetEvent(event).is_ok() {
                return;
            }
        }
        MessageBoxW(
            None,
            w!("TerrorLink is already running. Look for its icon in the system tray."),
            w!("TerrorLink"),
            MB_OK | MB_ICONINFORMATION,
        );
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        let socket = crate::config::app_dir().join("instance.sock");
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket) {
            let _ = stream.write_all(b"show");
        }
    }
}

pub fn listen_for_second_launch(
    runtime: &tokio::runtime::Runtime,
    actions: UnboundedSender<TrayAction>,
) {
    #[cfg(windows)]
    unsafe {
        use windows::core::w;
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
        let Ok(event) = CreateEventW(None, false, false, w!("Local\\TerrorLink-show")) else {
            return;
        };
        let event = event.0 as isize;
        runtime.spawn_blocking(move || {
            let event = windows::Win32::Foundation::HANDLE(event as *mut core::ffi::c_void);
            while WaitForSingleObject(event, INFINITE) == WAIT_OBJECT_0 {
                if actions.send(TrayAction::Click).is_err() {
                    break;
                }
            }
        });
    }
    #[cfg(unix)]
    {
        let socket = crate::config::app_dir().join("instance.sock");
        let _ = std::fs::remove_file(&socket);
        let Ok(listener) = std::os::unix::net::UnixListener::bind(&socket) else {
            return;
        };
        runtime.spawn_blocking(move || {
            for stream in listener.incoming() {
                if stream.is_err() || actions.send(TrayAction::Click).is_err() {
                    break;
                }
            }
        });
    }
}

pub fn hwnd_of(window: &gpui::Window) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
        #[cfg(target_os = "linux")]
        Ok(RawWindowHandle::Xcb(handle)) => handle.window.get() as isize,
        #[cfg(target_os = "linux")]
        Ok(RawWindowHandle::Xlib(handle)) => handle.window as isize,
        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
        _ => 0,
    }
}

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        DWM_WINDOW_CORNER_PREFERENCE,
    };
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        keybd_event, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_MENU,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        SetForegroundWindow, SetWindowPos, ShowWindow, HWND_NOTOPMOST, HWND_TOPMOST,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_RESTORE, SW_SHOWNOACTIVATE,
    };

    fn hwnd(raw: isize) -> HWND {
        HWND(raw as *mut core::ffi::c_void)
    }

    pub fn hide(raw: isize) {
        if raw == 0 {
            return;
        }
        unsafe {
            let _ = ShowWindow(hwnd(raw), SW_HIDE);
        }
    }

    pub fn show(raw: isize, activate: bool, topmost: bool) {
        if raw == 0 {
            return;
        }
        let h = hwnd(raw);
        unsafe {
            if activate {
                let _ = ShowWindow(h, SW_RESTORE);
            } else {
                let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            }
            set_topmost(raw, topmost, !activate);
            if activate {
                let foreground = GetForegroundWindow();
                let foreground_thread = GetWindowThreadProcessId(foreground, None);
                let own_thread = GetCurrentThreadId();
                let attached = foreground_thread != 0
                    && foreground_thread != own_thread
                    && AttachThreadInput(own_thread, foreground_thread, true).as_bool();
                let _ = BringWindowToTop(h);
                let _ = SetForegroundWindow(h);
                if attached {
                    let _ = AttachThreadInput(own_thread, foreground_thread, false);
                }
                if GetForegroundWindow() != h {
                    keybd_event(VK_MENU.0 as u8, 0, KEYBD_EVENT_FLAGS(0), 0);
                    let _ = SetForegroundWindow(h);
                    keybd_event(VK_MENU.0 as u8, 0, KEYEVENTF_KEYUP, 0);
                }
            }
        }
    }

    pub fn set_topmost(raw: isize, topmost: bool, no_activate: bool) {
        if raw == 0 {
            return;
        }
        let mut flags = SWP_NOMOVE | SWP_NOSIZE;
        if no_activate {
            flags |= SWP_NOACTIVATE;
        }
        unsafe {
            let _ = SetWindowPos(
                hwnd(raw),
                Some(if topmost {
                    HWND_TOPMOST
                } else {
                    HWND_NOTOPMOST
                }),
                0,
                0,
                0,
                0,
                flags,
            );
        }
    }

    pub fn begin_drag(raw: isize) {
        if raw == 0 {
            return;
        }
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SC_MOVE, WM_SYSCOMMAND};
        const HTCAPTION: usize = 2;
        unsafe {
            let _ = ReleaseCapture();
            let _ = PostMessageW(
                Some(hwnd(raw)),
                WM_SYSCOMMAND,
                WPARAM(SC_MOVE as usize | HTCAPTION),
                LPARAM(0),
            );
        }
    }

    pub fn is_minimized(raw: isize) -> bool {
        raw != 0 && unsafe { IsIconic(hwnd(raw)) }.as_bool()
    }

    pub fn is_foreground(raw: isize) -> bool {
        raw != 0 && unsafe { GetForegroundWindow() } == hwnd(raw)
    }

    pub fn is_visible(raw: isize) -> bool {
        raw != 0 && unsafe { IsWindowVisible(hwnd(raw)).as_bool() }
    }

    pub fn round_corners(raw: isize) {
        if raw == 0 {
            return;
        }
        let preference: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd(raw),
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &preference as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            );
        }
    }
}

#[cfg(windows)]
pub fn is_foreground(raw: isize, _window: &gpui::Window) -> bool {
    win::is_foreground(raw)
}

#[cfg(windows)]
pub use win::{
    is_minimized, is_visible as window_visible, round_corners, set_topmost, show as show_window,
};

#[cfg(windows)]
pub fn begin_drag(raw: isize, _window: &mut gpui::Window) {
    win::begin_drag(raw);
}

#[cfg(windows)]
pub fn minimize_to_tray(raw: isize, _window: &mut gpui::Window) {
    win::hide(raw);
}

#[cfg(not(windows))]
pub fn begin_drag(_raw: isize, window: &mut gpui::Window) {
    #[cfg(target_os = "linux")]
    if crate::kwin_input::request_drag() {
        return;
    }
    window.start_window_move();
}

#[cfg(not(windows))]
pub fn minimize_to_tray(_raw: isize, window: &mut gpui::Window) {
    window.minimize_window();
    #[cfg(target_os = "linux")]
    kwin::window(
        "w.skipTaskbar = true; w.skipSwitcher = true; w.minimized = true;",
        false,
    );
}

#[cfg(target_os = "linux")]
mod kwin {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;
    use std::time::Duration;
    use tokio::sync::mpsc::{self, UnboundedSender};

    static QUEUE: OnceLock<UnboundedSender<(String, bool)>> = OnceLock::new();
    static AVAILABLE: AtomicBool = AtomicBool::new(false);

    pub fn available() -> bool {
        AVAILABLE.load(Ordering::SeqCst)
    }

    pub fn window(action: &str, topmost: bool) {
        if let Some(queue) = QUEUE.get() {
            let _ = queue.send((
                format!(
                "for (const w of workspace.windowList()) {{ if (w.pid === {}) {{ {action} }} }}",
                std::process::id()
            ),
                topmost,
            ));
        }
    }

    pub fn init(
        runtime: &tokio::runtime::Runtime,
        events: UnboundedSender<crate::kwin_input::Event>,
    ) {
        let (queue, mut scripts) = mpsc::unbounded_channel::<(String, bool)>();
        if QUEUE.set(queue).is_err() {
            return;
        }
        runtime.spawn(async move {
            let Ok(builder) = zbus::connection::Builder::session() else {
                return;
            };
            let Ok(connection) = builder.build().await else {
                return;
            };
            let owner = connection
                .call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "GetNameOwner",
                    &("org.kde.KWin",),
                )
                .await
                .ok()
                .and_then(|reply| reply.body().deserialize::<String>().ok());
            let Some(owner) = owner else {
                return;
            };
            AVAILABLE.store(true, Ordering::SeqCst);
            let input = crate::kwin_input::Input {
                owner,
                events,
                runtime: tokio::runtime::Handle::current(),
            };
            let input_available = match connection.object_server().at("/TerrorLink", input).await {
                Ok(registered) => registered,
                Err(error) => {
                    crate::config::append_log(&format!("KWin input service unavailable: {error}"));
                    false
                }
            };
            tokio::time::sleep(Duration::from_millis(800)).await;
            let directory = std::env::var_os("XDG_RUNTIME_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let path = directory.join(format!("terrorlink-kwin-{}.js", std::process::id()));
            let mut count = 0u64;
            let mut overlay_started = false;
            while let Some((script, topmost)) = scripts.recv().await {
                count += 1;
                let name = format!("terrorlink-{}-{count}", std::process::id());
                if tokio::fs::write(&path, script).await.is_err() {
                    continue;
                }
                let _ = run(&connection, &path, &name, false).await;
                if topmost && input_available && !overlay_started {
                    overlay_started = true;
                    tokio::spawn(keep_loading_overlay(connection.clone()));
                }
            }
            let _ = tokio::fs::remove_file(&path).await;
        });
    }

    const EFFECTS: &str = "org.kde.kwin.Effects";

    async fn effect_call(
        connection: &zbus::Connection,
        method: &str,
        name: &str,
    ) -> zbus::Result<zbus::Message> {
        connection
            .call_method(
                Some("org.kde.KWin"),
                "/Effects",
                Some(EFFECTS),
                method,
                &(name,),
            )
            .await
    }

    async fn keep_loading_overlay(connection: zbus::Connection) {
        unload_leftover_effects(&connection).await;
        let mut logged = false;
        while let Err(error) = load_overlay(&connection).await {
            if !logged {
                crate::config::append_log(&format!("KWin overlay unavailable, retrying: {error}"));
                logged = true;
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    }

    // Only one TerrorLink runs at a time, so any effect loaded before this
    // process adds its own belongs to a run that crashed or never cleaned up.
    async fn unload_leftover_effects(connection: &zbus::Connection) {
        let Ok(reply) = connection
            .call_method(
                Some("org.kde.KWin"),
                "/Effects",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(EFFECTS, "loadedEffects"),
            )
            .await
        else {
            return;
        };
        let body = reply.body();
        let Ok(value) = body.deserialize::<zbus::zvariant::Value>() else {
            return;
        };
        let names = Vec::<String>::try_from(value).unwrap_or_default();
        for name in names.iter().filter(|name| name.starts_with("terrorlink_")) {
            let _ = effect_call(connection, "unloadEffect", name).await;
        }
    }

    // KWin discovers scripted effects in the user's data directory. Load a
    // disabled-by-default package for this process and immediately remove it.
    async fn load_overlay(connection: &zbus::Connection) -> anyhow::Result<()> {
        let root = dirs::data_dir()
            .ok_or_else(|| anyhow::anyhow!("missing data directory"))?
            .join("kwin/effects");
        tokio::fs::create_dir_all(&root).await?;
        let id = format!("terrorlink_{}", uuid::Uuid::new_v4().simple());
        let package = tempfile::Builder::new()
            .prefix(&id)
            .rand_bytes(0)
            .tempdir_in(root)?;
        let code = package.path().join("contents/code");
        tokio::fs::create_dir_all(&code).await?;
        let metadata = serde_json::json!({
            "KPackageStructure": "KWin/Effect",
            "KPlugin": {"Id": id, "Name": "TerrorLink overlay", "EnabledByDefault": false},
            "X-Plasma-API": "javascript"
        });
        tokio::fs::write(package.path().join("metadata.json"), metadata.to_string()).await?;
        let script = format!(
            "const targetPid = {};\n{}",
            std::process::id(),
            include_str!("kwin_overlay.js")
        );
        tokio::fs::write(code.join("main.js"), script).await?;
        let bus = connection
            .unique_name()
            .ok_or_else(|| anyhow::anyhow!("missing bus name"))?;
        let input = include_str!("kwin_input.qml")
            .replace("TARGET_PID", &std::process::id().to_string())
            .replace("BUS_NAME", bus.as_str())
            .replace("SCRIPT_NAME", &id);
        let path = package.path().join("input.qml");
        tokio::fs::write(&path, input).await?;
        // KWin can take a while to notice a new package, mostly after login.
        let mut attempts = 0;
        while !effect_call(connection, "loadEffect", &id)
            .await?
            .body()
            .deserialize::<bool>()?
        {
            attempts += 1;
            if attempts == 30 {
                anyhow::bail!("KWin declined the overlay effect");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        // Catch input only once the chat is painted above the application.
        if let Err(error) = run(connection, &path, &id, true).await {
            unload_leftover_effects(connection).await;
            return Err(error.into());
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires an active KWin session"]
    async fn kwin_pointer_round_trip() -> anyhow::Result<()> {
        let connection = zbus::Connection::session().await?;
        let owner = connection
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetNameOwner",
                &("org.kde.KWin",),
            )
            .await?
            .body()
            .deserialize()?;
        let (events, mut rx) = mpsc::unbounded_channel();
        connection
            .object_server()
            .at(
                "/TerrorLink",
                crate::kwin_input::Input {
                    owner,
                    events,
                    runtime: tokio::runtime::Handle::current(),
                },
            )
            .await?;
        let name = format!("tl_probe_{}", uuid::Uuid::new_v4().simple());
        // No real window can match. Send a synthetic event only to this test.
        let probe = include_str!("kwin_input.qml")
            .replace("TARGET_PID", "-777")
            .replace("BUS_NAME", connection.unique_name().unwrap().as_str())
            .replace("SCRIPT_NAME", &name)
            .replace(
                "anchors.fill: parent",
                r#"anchors.fill: parent
                Component.onCompleted: {
                    const frame = Qt.rect(100, 200, 480, 360)
                    for (const x of [0, 240, 479]) {
                        for (const y of [0, 180, 359]) {
                            const edges = edgesAt(x, y, 480, 360)
                            const r = resizedFrame(frame, edges, 20, 15)
                            if (r.x !== (x === 0 ? 120 : 100) || r.y !== (y === 0 ? 215 : 200) ||
                                r.width !== (x === 0 ? 460 : x === 479 ? 500 : 480) ||
                                r.height !== (y === 0 ? 345 : y === 359 ? 375 : 360)) return
                        }
                    }
                    const min = resizedFrame(frame, edgesAt(1, 1, 480, 360), 999, 999)
                    if (min.x !== 160 || min.y !== 240 || min.width !== 420 || min.height !== 320) return
                    serial = 6
                    deliver("down", 25, 35, Qt.LeftButton, 0, 0)
                }"#,
            )
            .replace(
                "area.confirmDrag(result[0], area.pressedButtons)",
                r#"{
                    if (!result[0]) {
                        if (area.serial === 6) {
                            area.deliver("up", 25, 35, Qt.LeftButton, 0, 0)
                            area.serial = 7
                            area.deliver("down", 10, 15, Qt.LeftButton, 0, 0)
                        }
                        return
                    }
                    area.confirmDrag(result[0], Qt.LeftButton)
                    if (!area.dragging) return
                    const target = { x: 0, y: 0, width: 480, height: 360 }
                    area.grabOffset = Qt.point(10, 15)
                    area.latest = Qt.point(130, 90)
                    area.moveTarget(target)
                    area.stopDrag()
                    area.confirmDrag(result[0], Qt.LeftButton)
                    if (!area.dragging)
                        area.deliver("up", target.frameGeometry.x, target.frameGeometry.y, Qt.LeftButton, 0, 0)
                }"#,
            );
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("probe.qml");
        tokio::fs::write(&path, probe).await?;
        run(&connection, &path, &name, true).await?;
        let events = tokio::time::timeout(Duration::from_secs(2), async {
            let mut click = rx.recv().await?;
            click.drag_reply.take()?.send(false).ok()?;
            let release = rx.recv().await?;
            assert!(matches!((click.input, release.input),
                (gpui::PlatformInput::MouseDown(down), gpui::PlatformInput::MouseUp(up))
                if down.position == gpui::point(gpui::px(25.), gpui::px(35.))
                && up.position == down.position));
            let mut down = rx.recv().await?;
            down.drag_reply.take()?.send(true).ok()?;
            Some((down.input, rx.recv().await?.input))
        })
        .await;
        connection
            .call_method(
                Some("org.kde.KWin"),
                "/Scripting",
                Some("org.kde.kwin.Scripting"),
                "unloadScript",
                &(name.as_str(),),
            )
            .await?;
        assert!(
            matches!(events?, Some((gpui::PlatformInput::MouseDown(down), gpui::PlatformInput::MouseUp(up)))
            if down.position == gpui::point(gpui::px(10.), gpui::px(15.))
            && up.position == gpui::point(gpui::px(120.), gpui::px(75.)))
        );
        Ok(())
    }

    async fn run(
        connection: &zbus::Connection,
        path: &std::path::Path,
        name: &str,
        declarative: bool,
    ) -> zbus::Result<()> {
        let path = path.to_string_lossy();
        let id: i32 = connection
            .call_method(
                Some("org.kde.KWin"),
                "/Scripting",
                Some("org.kde.kwin.Scripting"),
                if declarative {
                    "loadDeclarativeScript"
                } else {
                    "loadScript"
                },
                &(path.as_ref(), name),
            )
            .await?
            .body()
            .deserialize()?;
        if id >= 0 {
            let result = connection
                .call_method(
                    Some("org.kde.KWin"),
                    format!("/Scripting/Script{id}").as_str(),
                    Some("org.kde.kwin.Script"),
                    "run",
                    &(),
                )
                .await;
            if declarative && result.is_ok() {
                // The input script unloads itself when the chat window closes.
                return Ok(());
            }
            result?;
        }
        connection
            .call_method(
                Some("org.kde.KWin"),
                "/Scripting",
                Some("org.kde.kwin.Scripting"),
                "unloadScript",
                &(name,),
            )
            .await?;
        Ok(())
    }
}

pub fn copy_to_system_clipboard(runtime: &tokio::runtime::Runtime, text: &str) {
    #[cfg(target_os = "linux")]
    {
        let text = text.to_string();
        runtime.spawn(async move {
            let klipper = async {
                let connection = zbus::connection::Builder::session()?.build().await?;
                connection
                    .call_method(
                        Some("org.kde.klipper"),
                        "/klipper",
                        Some("org.kde.klipper.klipper"),
                        "setClipboardContents",
                        &(text.as_str(),),
                    )
                    .await?;
                Ok::<(), zbus::Error>(())
            }
            .await;
            if klipper.is_err() {
                use wl_clipboard_rs::copy::{MimeType, Options, Source};
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(error) =
                        Options::new().copy(Source::Bytes(text.into_bytes().into()), MimeType::Text)
                    {
                        crate::config::append_log(&format!(
                            "Wayland clipboard copy failed: {error}"
                        ));
                    }
                })
                .await;
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (runtime, text);
}

#[cfg(target_os = "linux")]
pub fn init_window_manager(
    runtime: &tokio::runtime::Runtime,
) -> tokio::sync::mpsc::UnboundedReceiver<crate::kwin_input::Event> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    kwin::init(runtime, tx);
    rx
}

#[cfg(target_os = "linux")]
pub fn focus_window_for_typing() {
    kwin::window("if (!w.minimized) workspace.activeWindow = w;", false);
}

pub fn activate_window(window: &mut gpui::Window) {
    #[cfg(target_os = "linux")]
    if kwin::available() {
        return;
    }
    window.activate_window();
}

#[cfg(target_os = "linux")]
fn x11_topmost(raw: isize, on: bool) -> anyhow::Result<()> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        ClientMessageEvent, ConfigureWindowAux, ConnectionExt, EventMask, StackMode,
    };
    if raw == 0 {
        return Ok(());
    }
    let window = raw as u32;
    let (conn, _) = x11rb::connect(None)?;
    let root = conn.get_geometry(window)?.reply()?.root;
    let state = conn.intern_atom(false, b"_NET_WM_STATE")?.reply()?.atom;
    let above = conn
        .intern_atom(false, b"_NET_WM_STATE_ABOVE")?
        .reply()?
        .atom;
    let event = ClientMessageEvent::new(32, window, state, [u32::from(on), above, 0, 1, 0]);
    conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        event,
    )?;
    if on {
        conn.configure_window(
            window,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        )?;
    }
    conn.flush()?;
    Ok(())
}

#[cfg(not(windows))]
pub fn show_window(_raw: isize, activate: bool, topmost: bool) {
    #[cfg(target_os = "linux")]
    let _ = x11_topmost(_raw, topmost);
    #[cfg(target_os = "linux")]
    kwin::window(&format!(
        "w.skipTaskbar = false; w.skipSwitcher = false; w.minimized = false; w.keepAbove = {topmost}; if (w.keepAbove && workspace.raiseWindow) workspace.raiseWindow(w);{}",
        if activate { " workspace.activeWindow = w;" } else { "" }
    ), topmost);
    #[cfg(not(target_os = "linux"))]
    let _ = (activate, topmost);
}
#[cfg(not(windows))]
pub fn set_topmost(_raw: isize, topmost: bool, _no_activate: bool) {
    #[cfg(target_os = "linux")]
    {
        let _ = x11_topmost(_raw, topmost);
        kwin::window(&format!("w.keepAbove = {topmost}; if (w.keepAbove && !w.minimized && workspace.raiseWindow) workspace.raiseWindow(w);"), topmost);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = topmost;
}
#[cfg(not(windows))]
pub fn window_visible(_raw: isize) -> bool {
    true
}
#[cfg(not(windows))]
pub fn round_corners(_raw: isize) {}
#[cfg(not(windows))]
pub fn is_minimized(_raw: isize) -> bool {
    false
}
#[cfg(not(windows))]
pub fn is_foreground(_raw: isize, window: &gpui::Window) -> bool {
    window.is_window_active()
}

#[cfg_attr(not(windows), allow(dead_code))]
pub enum ClipboardAttachment {
    Files(Vec<std::path::PathBuf>),
    Png(Vec<u8>),
    #[cfg(target_os = "linux")]
    Image(String, Vec<u8>),
}

#[cfg(windows)]
mod clipboard {
    use super::ClipboardAttachment;
    use windows::core::w;
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    fn png_format() -> u32 {
        unsafe { RegisterClipboardFormatW(w!("PNG")) }
    }

    fn available(format: u32) -> bool {
        format != 0 && unsafe { IsClipboardFormatAvailable(format) }.is_ok()
    }

    pub fn has_attachment() -> bool {
        available(CF_HDROP.0 as u32)
            || (!available(CF_UNICODETEXT.0 as u32)
                && (available(png_format()) || available(CF_DIB.0 as u32)))
    }

    fn bytes(format: u32) -> Option<Vec<u8>> {
        unsafe {
            let global = HGLOBAL(GetClipboardData(format).ok()?.0);
            let size = GlobalSize(global);
            let ptr = GlobalLock(global) as *const u8;
            if ptr.is_null() {
                return None;
            }
            let data = std::slice::from_raw_parts(ptr, size).to_vec();
            let _ = GlobalUnlock(global);
            Some(data)
        }
    }

    fn files() -> Option<Vec<std::path::PathBuf>> {
        unsafe {
            let hdrop = HDROP(GetClipboardData(CF_HDROP.0 as u32).ok()?.0);
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            let paths = (0..count)
                .filter_map(|index| {
                    let len = DragQueryFileW(hdrop, index, None) as usize;
                    let mut buffer = vec![0u16; len + 1];
                    let written = DragQueryFileW(hdrop, index, Some(&mut buffer)) as usize;
                    (written > 0).then(|| String::from_utf16_lossy(&buffer[..written]).into())
                })
                .collect::<Vec<_>>();
            (!paths.is_empty()).then_some(paths)
        }
    }

    pub fn read_attachment() -> Option<ClipboardAttachment> {
        unsafe { OpenClipboard(None) }.ok()?;
        let result = if available(CF_HDROP.0 as u32) {
            files().map(ClipboardAttachment::Files)
        } else if available(png_format()) {
            bytes(png_format()).map(ClipboardAttachment::Png)
        } else {
            bytes(CF_DIB.0 as u32)
                .and_then(|dib| super::dib_to_png(&dib))
                .map(ClipboardAttachment::Png)
        };
        unsafe {
            let _ = CloseClipboard();
        }
        result
    }
}

#[cfg(windows)]
pub use clipboard::{
    has_attachment as clipboard_has_attachment, read_attachment as read_clipboard_attachment,
};

#[cfg(not(any(windows, target_os = "linux")))]
pub fn clipboard_has_attachment() -> bool {
    false
}
#[cfg(not(any(windows, target_os = "linux")))]
pub fn read_clipboard_attachment() -> Option<ClipboardAttachment> {
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let read_u32 = |at: usize| Some(u32::from_le_bytes(dib.get(at..at + 4)?.try_into().ok()?));
    let header_size = read_u32(0)?;
    let bit_count = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?);
    let compression = read_u32(16)?;
    let colors_used = read_u32(32)?;
    let palette = if colors_used > 0 {
        colors_used
    } else if bit_count <= 8 {
        1 << bit_count
    } else {
        0
    };
    let masks = if compression == 3 && header_size == 40 {
        12
    } else {
        0
    };
    let offset = 14 + header_size + masks + palette * 4;
    let mut bmp = Vec::with_capacity(dib.len() + 14);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&((dib.len() + 14) as u32).to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    let decoded = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp).ok()?;
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(decoded.to_rgb8())
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(png)
}

pub fn play_mention_sound() {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
        static WAV: OnceLock<Vec<u8>> = OnceLock::new();
        let wav = WAV.get_or_init(chime);
        unsafe {
            let _ = PlaySoundW(
                PCWSTR(wav.as_ptr() as *const u16),
                None,
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn chime() -> Vec<u8> {
    const RATE: u32 = 22050;
    let mut samples: Vec<i16> = Vec::new();
    for (freq, ms) in [(880.0f32, 90u32), (1318.5, 170)] {
        let n = RATE * ms / 1000;
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            let fade = (i.min(n - i) as f32 / 60.0).min(1.0);
            let env = (-t * 14.0).exp() * fade;
            let wave = (t * freq * std::f32::consts::TAU).sin();
            samples.push((wave * env * 0.3 * i16::MAX as f32) as i16);
        }
    }
    let data_len = samples.len() as u32 * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn modifiers_track_each_side() {
        let held = super::apply_modifier(0, 162, true);
        let held = super::apply_modifier(held, 163, true);
        let held = super::apply_modifier(held, 162, false);
        assert_eq!(held & 0b1100, 0b1000, "right ctrl still down");
        assert_eq!(
            super::apply_modifier(held, 65, true),
            held,
            "letters change nothing"
        );
        assert_eq!(super::apply_modifier(held, 163, false), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn evdev_codes_map_to_virtual_keys() {
        let vk = super::evdev::vk_from_evdev;
        assert_eq!(vk(30), Some(65));
        assert_eq!(vk(50), Some(77));
        assert_eq!(vk(2), Some(49));
        assert_eq!(vk(11), Some(48));
        assert_eq!(vk(59), Some(112));
        assert_eq!(vk(88), Some(123));
        assert_eq!(vk(183), Some(124));
        assert_eq!(vk(53), Some(191));
        assert_eq!(vk(29), Some(162));
        assert_eq!(vk(0), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bindings_become_portal_triggers() {
        let trigger = super::portal::trigger;
        assert_eq!(trigger("Control+H").as_deref(), Some("CTRL+h"));
        assert_eq!(trigger("Control+Shift+S").as_deref(), Some("CTRL+SHIFT+s"));
        assert_eq!(trigger("Alt+F5").as_deref(), Some("ALT+F5"));
        assert_eq!(trigger("Control+/").as_deref(), Some("CTRL+slash"));
        assert_eq!(trigger("/"), None);
        assert_eq!(trigger("]"), None);
    }

    #[test]
    fn unread_badge_draws_a_disc_with_digits() {
        let pixel =
            |badge: &[u8], x: usize, y: usize| badge[(y * super::BADGE + x) * 4..][..4].to_vec();
        let one = super::unread_badge(1);
        assert_eq!(pixel(&one, 0, 0), [0; 4]);
        assert_eq!(pixel(&one, 3, 10), [229, 57, 53, 255]);
        assert_eq!(pixel(&one, 9, 5), [255; 4]);
        let many = super::unread_badge(250);
        assert_eq!(many, super::unread_badge(10));
        assert_ne!(many, super::unread_badge(9));
    }

    #[test]
    fn dib_converts_to_png() {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&2i32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&[0; 24]);
        dib.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
        let png = super::dib_to_png(&dib).expect("png");
        let image = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!(image.dimensions(), (2, 1));
        assert_eq!(image.get_pixel(0, 0).0, [255, 0, 0]);
        assert_eq!(image.get_pixel(1, 0).0, [0, 255, 0]);
    }

    #[test]
    fn chime_is_a_well_formed_wav() {
        let wav = super::chime();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        let riff = u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize;
        let data = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
        assert_eq!(riff + 8, wav.len());
        assert_eq!(data + 44, wav.len());
    }
}
