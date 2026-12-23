mod blocking;
mod library;

use std::{
    cell::{Cell, RefCell},
    error::Error,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use blocking::{Protection, host};
use library::{Library, SavedPage, read_settings, write_settings};
use serde::{Deserialize, Serialize};
use url::Url;
use webview2_com::{
    HistoryChangedEventHandler,
    Microsoft::Web::WebView2::Win32::{ICoreWebView2_3, ICoreWebView2_8, ICoreWebView2_13},
    SourceChangedEventHandler, TrySuspendCompletedHandler,
};
use windows_core::{BOOL, Interface};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::{Window, WindowId},
};
use wry::{
    NewWindowResponse, Rect, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    WebViewExtWindows,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const CHROME_URL: &str = "https://vogue.chrome/";
const START_URL: &str = "about:blank";
const SIDEBAR_WIDTH: f64 = 240.0;
const RAIL_WIDTH: f64 = 56.0;
const VIEWPORT_INSET: f64 = 8.0;
const MAX_TABS: usize = 24;
const MAX_HISTORY: usize = 200;

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Command {
    Ready,
    NewTab,
    Select { id: u32 },
    Close { id: u32 },
    Navigate { input: String },
    Back,
    Forward,
    Reload,
    ToggleProtection,
    ToggleOverview,
    ToggleSettings,
    ToggleCommandBar,
    CloseCommandBar,
    ToggleSidebar,
    FocusAddress,
    SavePage { shelf: Shelf },
    RemovePage { shelf: Shelf, url: String },
    NewWindow,
    NewPrivateWindow,
    SetSleep { seconds: u64 },
    SetPreference { key: String, value: serde_json::Value },
    DragWindow,
    MinimizeWindow,
    ToggleMaximizeWindow,
    CloseWindow,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Shelf {
    Favorites,
    ReadingList,
}

impl Shelf {
    fn entries(self, library: &mut Library) -> &mut Vec<SavedPage> {
        match self {
            Self::Favorites => &mut library.favorites,
            Self::ReadingList => &mut library.reading_list,
        }
    }
}

enum Event {
    Command(Command),
    Refresh,
    OpenLink(String),
    ListsUpdated,
}

struct Tab {
    id: u32,
    view: WebView,
    title: Rc<RefCell<String>>,
    blocked: Rc<Cell<u32>>,
    idle_since: Instant,
    sleep_pending: Rc<Cell<bool>>,
}

#[derive(Serialize)]
struct TabLabel<'a> {
    id: u32,
    title: &'a str,
    url: &'a str,
    sleeping: bool,
}

#[derive(Clone, Deserialize, Serialize)]
struct HistoryEntry {
    title: String,
    url: String,
}

struct Browser {
    chrome: WebView,
    tabs: Vec<Tab>,
    window: Window,
    protection: Rc<Protection>,
    proxy: EventLoopProxy<Event>,
    refresh_pending: Rc<Cell<bool>>,
    next_id: u32,
    active: usize,
    overview: bool,
    settings: bool,
    command_bar: bool,
    sidebar_collapsed: bool,
    expanded: Cell<bool>,
    library: Library,
    history: Vec<HistoryEntry>,
    data: PathBuf,
    sources: PathBuf,
    private: bool,
    profile: Option<String>,
    prefs: Preferences,
    _private_data: Option<tempfile::TempDir>,
}

#[derive(Deserialize, Serialize, Default)]
#[serde(default)]
struct Session {
    urls: Vec<String>,
    active: usize,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
struct Preferences {
    sleep_seconds: u64,
    restore_tabs: bool,
    warn_before_quit: bool,
    app_icon: String,
    search_engine: String,
    show_watermark: bool,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            sleep_seconds: 300,
            restore_tabs: true,
            warn_before_quit: false,
            app_icon: "default".into(),
            search_engine: "brave".into(),
            show_watermark: true,
        }
    }
}

fn valid_sleep(seconds: u64) -> bool {
    matches!(seconds, 0 | 5 | 30 | 60 | 300 | 900)
}

#[repr(C)]
struct Margins {
    left: i32,
    right: i32,
    top: i32,
    bottom: i32,
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: isize,
        attr: u32,
        value: *const core::ffi::c_void,
        size: u32,
    ) -> i32;
    fn DwmExtendFrameIntoClientArea(hwnd: isize, margins: *const Margins) -> i32;
}

#[repr(C)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttribData {
    attrib: u32,
    pv_data: *mut core::ffi::c_void,
    cb_data: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleA(name: *const u8) -> isize;
    fn GetProcAddress(module: isize, proc_name: *const u8) -> Option<unsafe extern "system" fn()>;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateRoundRectRgn(x1: i32, y1: i32, x2: i32, y2: i32, w: i32, h: i32) -> isize;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetWindowLongW(hwnd: isize, index: i32) -> i32;
    fn SetWindowLongW(hwnd: isize, index: i32, new_long: i32) -> i32;
    fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: isize, index: i32, new_long: isize) -> isize;
    fn EnumChildWindows(
        hwnd_parent: isize,
        callback: unsafe extern "system" fn(isize, isize) -> i32,
        lparam: isize,
    ) -> i32;
    fn GetWindowRect(hwnd: isize, rect: *mut WinRect) -> i32;
    fn SetWindowRgn(hwnd: isize, hrgn: isize, redraw: i32) -> i32;
    fn CallWindowProcW(
        prev: isize,
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize;
    fn SetWindowPos(
        hwnd: isize,
        after: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
}

#[repr(C)]
struct WinRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

struct RoundParams {
    page_w: i32,
    page_h: i32,
    radius: i32,
}

unsafe extern "system" fn round_child_cb(hwnd: isize, lparam: isize) -> i32 {
    let params = unsafe { &*(lparam as *const RoundParams) };
    let mut r = WinRect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetWindowRect(hwnd, &raw mut r) } != 0 {
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        // Match the active web page WebView2 host window (within 2px tolerance).
        if (w - params.page_w).abs() <= 2 && (h - params.page_h).abs() <= 2 {
            let rgn = unsafe {
                CreateRoundRectRgn(0, 0, w + 1, h + 1, params.radius, params.radius)
            };
            if rgn != 0 {
                unsafe { SetWindowRgn(hwnd, rgn, 1) };
            }
        }
    }
    1
}

fn round_page_view(window: &Window, page: &Rect) {
    if let Ok(handle) = window.window_handle()
        && let RawWindowHandle::Win32(win32) = handle.as_raw()
    {
        let size = page.size.to_physical::<u32>(window.scale_factor());
        let radius = (24.0 * window.scale_factor()).round() as i32;
        let params = RoundParams {
            page_w: size.width as i32,
            page_h: size.height as i32,
            radius,
        };
        unsafe {
            EnumChildWindows(
                win32.hwnd.get(),
                round_child_cb,
                (&raw const params) as isize,
            );
        }
    }
}

static ORIG_WNDPROC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

unsafe extern "system" fn frameless_wndproc(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    const WM_NCCALCSIZE: u32 = 0x0083;
    const WM_NCACTIVATE: u32 = 0x0086;
    const WM_NCPAINT: u32 = 0x0085;
    let prev = ORIG_WNDPROC.load(std::sync::atomic::Ordering::Relaxed);
    match msg {
        // Claim the entire window rectangle as client area: removes the native titlebar
        // and native caption buttons completely while preserving DWM rounded corners & Acrylic.
        WM_NCCALCSIZE if wparam != 0 => 0,
        // Keep active-frame appearance and never repaint a classic titlebar on focus loss.
        WM_NCACTIVATE => {
            if prev != 0 {
                unsafe { CallWindowProcW(prev, hwnd, msg, 1, -1) }
            } else {
                1
            }
        }
        WM_NCPAINT => 0,
        _ => {
            if prev != 0 {
                unsafe { CallWindowProcW(prev, hwnd, msg, wparam, lparam) }
            } else {
                0
            }
        }
    }
}

fn apply_frosted_backdrop(hwnd: isize) {
    const GWL_STYLE: i32 = -16;
    const GWLP_WNDPROC: i32 = -4;
    const WS_CAPTION: i32 = 0x00C0_0000;
    const WS_SYSMENU: i32 = 0x0008_0000;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_ROUND: i32 = 2;
    const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
    const DWMSBT_TRANSIENTWINDOW: i32 = 3; // Acrylic frosted glass
    const DWMSBT_MAINWINDOW: i32 = 2; // Mica fallback
    unsafe {
        if ORIG_WNDPROC.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            let prev = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
            let proc_addr = frameless_wndproc as *const () as isize;
            if prev != 0 && prev != proc_addr {
                ORIG_WNDPROC.store(prev, std::sync::atomic::Ordering::Relaxed);
                SetWindowLongPtrW(hwnd, GWLP_WNDPROC, proc_addr);
            }
        }

        let style = GetWindowLongW(hwnd, GWL_STYLE);
        let new_style = style & !(WS_CAPTION | WS_SYSMENU);
        if new_style != style {
            SetWindowLongW(hwnd, GWL_STYLE, new_style);
        }
        SetWindowPos(
            hwnd,
            0,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
        );

        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            size_of::<i32>() as u32,
        );
        let round: i32 = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const round).cast(),
            size_of::<i32>() as u32,
        );
        let margins = Margins {
            left: -1,
            right: -1,
            top: -1,
            bottom: -1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &raw const margins);
        // Use SetWindowCompositionAttribute (ACCENT_ENABLE_ACRYLICBLURBEHIND) so the
        // frosted Acrylic blur stays translucent even when the window is unfocused.
        const WCA_ACCENT_POLICY: u32 = 19;
        const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;
        const DWMSBT_NONE: i32 = 1;
        let none: i32 = DWMSBT_NONE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&raw const none).cast(),
            size_of::<i32>() as u32,
        );
        let mut policy = AccentPolicy {
            accent_state: ACCENT_ENABLE_ACRYLICBLURBEHIND,
            accent_flags: 2,
            gradient_color: 0x2208_0808, // pure neutral obsidian tint (AABBGGRR)
            animation_id: 0,
        };
        let mut data = WindowCompositionAttribData {
            attrib: WCA_ACCENT_POLICY,
            pv_data: (&raw mut policy).cast(),
            cb_data: size_of::<AccentPolicy>(),
        };
        type SetWcaFn = unsafe extern "system" fn(isize, *mut WindowCompositionAttribData) -> i32;
        let user32 = GetModuleHandleA(c"user32.dll".as_ptr().cast());
        let set_wca = if user32 != 0 {
            GetProcAddress(user32, c"SetWindowCompositionAttribute".as_ptr().cast())
                .map(|ptr| core::mem::transmute::<unsafe extern "system" fn(), SetWcaFn>(ptr))
        } else {
            None
        };
        if !matches!(set_wca, Some(func) if func(hwnd, &raw mut data) != 0) {
            let acrylic: i32 = DWMSBT_TRANSIENTWINDOW;
            if DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                (&raw const acrylic).cast(),
                size_of::<i32>() as u32,
            ) != 0
            {
                let mica: i32 = DWMSBT_MAINWINDOW;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_SYSTEMBACKDROP_TYPE,
                    (&raw const mica).cast(),
                    size_of::<i32>() as u32,
                );
            }
        }
    }
}

impl Browser {
    fn new(
        event_loop: &ActiveEventLoop,
        proxy: EventLoopProxy<Event>,
        launch: &Launch,
    ) -> Result<Self> {
        let sources =
            PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is missing")?)
                .join("Vogue");
        let data = match &launch.profile {
            Some(id) => sources.join("profiles").join(format!("p-{id}")),
            None => sources.clone(),
        };
        let protection = Rc::new(Protection::new(&sources, &data, launch.private)?);
        let library = if launch.private {
            Library::default()
        } else {
            read_settings(&data.join("library.json"))?
        };
        let history: Vec<HistoryEntry> = if launch.private {
            Vec::new()
        } else {
            read_settings(&data.join("history.json")).unwrap_or_default()
        };
        let window = event_loop.create_window(
            Window::default_attributes()
                .with_title(if launch.private {
                    "Vogue Private"
                } else {
                    "Vogue"
                })
                .with_decorations(false)
                .with_transparent(true)
                .with_inner_size(LogicalSize::new(1240, 760))
                .with_min_inner_size(LogicalSize::new(560, 380))
                .with_visible(false),
        )?;
        if let Ok(handle) = window.window_handle()
            && let RawWindowHandle::Win32(win32) = handle.as_raw()
        {
            apply_frosted_backdrop(win32.hwnd.get());
        }
        let private_data = if launch.private {
            Some(tempfile::tempdir()?)
        } else {
            None
        };
        let web_data = private_data
            .as_ref()
            .map(|dir| dir.path().to_owned())
            .unwrap_or_else(|| data.join("WebView2"));
        let mut prefs = if launch.private {
            Preferences::default()
        } else {
            read_settings(&data.join("preferences.json")).unwrap_or_default()
        };
        if !valid_sleep(prefs.sleep_seconds) {
            prefs.sleep_seconds = 300;
        }
        let mut context = WebContext::new(Some(web_data));
        let chrome = WebViewBuilder::new_with_web_context(&mut context)
            .with_transparent(true)
            .with_https_scheme(true)
            .with_incognito(launch.private)
            .with_custom_protocol("vogue".into(), |_, request| {
                let builder = wry::http::Response::builder();
                match request.uri().path() {
                    "/" => builder
                        .header("Content-Type", "text/html; charset=utf-8")
                        .body(
                            include_str!("../ui/chrome.html")
                                .replace(
                                    "<!-- VOGUE_START_PAGE -->",
                                    include_str!("../ui/start.html"),
                                )
                                .into_bytes()
                                .into(),
                        )
                        .expect("valid bundled response"),

                    _ => builder
                        .status(404)
                        .body([].as_slice().into())
                        .expect("valid empty response"),
                }
            })
            .with_navigation_handler(|url| url == CHROME_URL)
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .with_ipc_handler({
                let proxy = proxy.clone();
                move |request| {
                    if request.uri() == CHROME_URL
                        && let Ok(command) = serde_json::from_str(request.body())
                    {
                        let _ = proxy.send_event(Event::Command(command));
                    }
                }
            })
            .with_devtools(false)
            .with_bounds(bounds(&window, false, false).0)
            .with_url(CHROME_URL)
            .build_as_child(&window)?;
        if launch.private {
            verify_private_view(&chrome)?;
        }
        Ok(Self {
            chrome,
            tabs: Vec::new(),
            window,
            protection,
            proxy,
            refresh_pending: Rc::new(Cell::new(false)),
            next_id: 1,
            active: 0,
            overview: false,
            settings: false,
            command_bar: false,
            sidebar_collapsed: false,
            expanded: Cell::new(false),
            library,
            history,
            data,
            sources,
            private: launch.private,
            profile: launch.profile.clone(),
            prefs,
            _private_data: private_data,
        })
    }

    fn check_filter_updates(&self) {
        if self.private {
            return;
        }
        let sources = self.sources.clone();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            if blocking::refresh_sources(&sources) {
                let _ = proxy.send_event(Event::ListsUpdated);
            }
        });
    }

    fn refresh_callback(&self) -> impl Fn() + Clone + use<> {
        let pending = self.refresh_pending.clone();
        let proxy = self.proxy.clone();
        move || {
            if !pending.replace(true) {
                let _ = proxy.send_event(Event::Refresh);
            }
        }
    }

    fn add_tab(&mut self, address: Option<&str>) -> Result<()> {
        if self.tabs.len() >= MAX_TABS {
            return Err(format!("Close a tab before opening another (limit: {MAX_TABS})").into());
        }
        let title = Rc::new(RefCell::new(String::new()));
        let page = Rc::new(RefCell::new(String::new()));
        let blocked = Rc::new(Cell::new(0u32));
        let refresh = self.refresh_callback();
        let view = WebViewBuilder::new()
            .with_environment(self.chrome.environment())
            .with_incognito(self.private)
            .with_visible(false)
            .with_focused(false)
            .with_bounds(bounds(&self.window, false, self.sidebar_collapsed).1)
            .with_navigation_handler({
                let page = page.clone();
                let blocked = blocked.clone();
                let refresh = refresh.clone();
                move |url| {
                    if url != "about:blank" && !is_web_address(&url) {
                        return false;
                    }
                    *page.borrow_mut() = url;
                    blocked.set(0);
                    refresh();
                    true
                }
            })
            .with_document_title_changed_handler({
                let title = title.clone();
                let refresh = refresh.clone();
                move |value| {
                    *title.borrow_mut() = value;
                    refresh();
                }
            })
            .with_new_window_req_handler({
                let proxy = self.proxy.clone();
                move |url, _| {
                    if is_web_address(&url) {
                        let _ = proxy.send_event(Event::OpenLink(url));
                    }
                    NewWindowResponse::Deny
                }
            })
            .build_as_child(&self.window)?;
        if self.private {
            verify_private_view(&view)?;
        }
        self.protection
            .attach(&view, page, blocked.clone(), refresh.clone())?;
        // These handlers run on the same UI thread that owns the WebView2 controller.
        unsafe {
            let core = view.controller().CoreWebView2()?;
            core.add_SourceChanged(
                &SourceChangedEventHandler::create({
                    let refresh = refresh.clone();
                    Box::new(move |_, _| {
                        refresh();
                        Ok(())
                    })
                }),
                &mut 0,
            )?;
            core.add_HistoryChanged(
                &HistoryChangedEventHandler::create(Box::new(move |_, _| {
                    refresh();
                    Ok(())
                })),
                &mut 0,
            )?;
        }
        view.load_url(address.unwrap_or(START_URL))?;
        let id = self.next_id;
        self.next_id += 1;
        self.tabs.push(Tab {
            id,
            view,
            title,
            blocked,
            idle_since: Instant::now(),
            sleep_pending: Rc::new(Cell::new(false)),
        });
        self.overview = false;
        self.settings = false;
        self.command_bar = false;
        self.select(self.tabs.len() - 1)?;
        if address.is_none() {
            self.chrome.focus()?;
            self.chrome.evaluate_script("window.focusAddress?.()")?;
        }
        Ok(())
    }

    fn select(&mut self, index: usize) -> Result<()> {
        if self.active != index {
            self.tabs[self.active].view.set_visible(false)?;
            self.tabs[self.active].idle_since = Instant::now();
        }
        self.active = index;
        self.tabs[index].idle_since = Instant::now();
        resume_view(&self.tabs[index].view)?;
        self.render()?;
        self.resize()?;
        self.tabs[index].view.set_visible(!self.expanded.get())?;
        Ok(())
    }

    fn resize(&self) -> Result<()> {
        let (chrome, page) = bounds(&self.window, self.expanded.get(), self.sidebar_collapsed);
        self.chrome.set_bounds(chrome)?;
        if let Some(tab) = self.tabs.get(self.active) {
            tab.view.set_bounds(page)?;
            if !self.expanded.get() {
                round_page_view(&self.window, &page);
            }
        }
        Ok(())
    }

    fn position(&self, id: u32) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == id)
    }

    fn close_tab(&mut self, index: usize) -> Result<()> {
        if self.tabs.len() == 1 {
            self.add_tab(None)?;
        }
        self.tabs.remove(index);
        if index < self.active {
            self.active -= 1;
        }
        self.active = self.active.min(self.tabs.len() - 1);
        self.select(self.active)
    }

    fn render(&self) -> Result<()> {
        let Some(tab) = self.tabs.get(self.active) else {
            return Ok(());
        };
        let titles: Vec<_> = self.tabs.iter().map(|tab| tab.title.borrow()).collect();
        let urls: Vec<_> = self
            .tabs
            .iter()
            .map(|tab| tab.view.url().unwrap_or_default())
            .collect();
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .zip(titles.iter().zip(&urls))
            .map(|(tab, (title, url))| TabLabel {
                id: tab.id,
                sleeping: is_sleeping(&tab.view),
                url: url.as_str(),
                title: if title.is_empty() {
                    "New Tab"
                } else {
                    title.as_str()
                },
            })
            .collect();
        let address = tab.view.url()?;
        let site = host(&address);
        let start = address.is_empty() || address == START_URL;
        let expanded = self.overview || self.settings || self.command_bar || start;
        if self.expanded.replace(expanded) != expanded {
            self.resize()?;
            tab.view.set_visible(!expanded)?;
            if !expanded {
                tab.view.focus()?;
            }
        }
        let paused = site
            .as_deref()
            .is_some_and(|site| self.protection.is_paused(site));
        let state = serde_json::json!({
            "tabs": tabs,
            "active": tab.id,
            "address": if site.is_some() { &address } else { "" },
            "back": tab.view.can_go_back()?,
            "forward": tab.view.can_go_forward()?,
            "blocked": tab.blocked.get(),
            "protectable": site.is_some(),
            "paused": paused,
            "overview": self.overview,
            "settings": self.settings,
            "commandBar": self.command_bar,
            "sidebarCollapsed": self.sidebar_collapsed,
            "start": start,
            "library": &self.library,
            "history": &self.history,
            "totalBlocked": self.protection.total_blocked(),
            "private": self.private,
            "sleepSeconds": self.prefs.sleep_seconds,
            "prefs": &self.prefs,
            "maximized": self.window.is_maximized(),
        });
        self.chrome
            .evaluate_script(&format!("window.renderBrowser?.({state})"))?;
        Ok(())
    }

    fn command(&mut self, command: Command) -> Result<()> {
        let tab = &self.tabs[self.active];
        match command {
            Command::Ready => self.render()?,
            Command::NewTab => {
                self.sidebar_collapsed = false;
                self.add_tab(None)?;
            }
            Command::ToggleSidebar => {
                self.sidebar_collapsed = !self.sidebar_collapsed;
                self.resize()?;
                self.render()?;
            }
            Command::FocusAddress => {
                self.sidebar_collapsed = false;
                self.resize()?;
                self.render()?;
                self.chrome.focus()?;
                self.chrome.evaluate_script("window.focusAddress?.()")?;
            }
            Command::Select { id } => {
                if let Some(index) = self.position(id) {
                    self.overview = false;
                    self.settings = false;
                    self.command_bar = false;
                    self.select(index)?;
                }
            }
            Command::Close { id } => {
                if let Some(index) = self.position(id) {
                    self.close_tab(index)?;
                }
            }
            Command::Navigate { input } => {
                if let Some(url) = address_or_search(&input, &self.prefs.search_engine)? {
                    self.overview = false;
                    self.settings = false;
                    self.command_bar = false;
                    self.record_history(&input, url.as_str());
                    self.select(self.active)?;
                    let view = &self.tabs[self.active].view;
                    view.load_url(url.as_str())?;
                }
            }
            Command::Back => tab.view.go_back()?,
            Command::Forward => tab.view.go_forward()?,
            Command::Reload => tab.view.reload()?,
            Command::ToggleProtection => {
                if let Some(site) = host(&tab.view.url()?) {
                    self.protection.toggle(site)?;
                    tab.view.reload()?;
                    self.render()?;
                }
            }
            Command::ToggleOverview => {
                self.overview = !self.overview;
                self.settings = false;
                self.command_bar = false;
                self.select(self.active)?;
                if self.overview {
                    self.chrome.focus()?;
                }
            }
            Command::ToggleSettings => {
                self.settings = !self.settings;
                self.overview = false;
                self.command_bar = false;
                self.select(self.active)?;
                if self.settings {
                    self.chrome.focus()?;
                }
            }
            Command::ToggleCommandBar => {
                self.command_bar = !self.command_bar;
                self.overview = false;
                self.settings = false;
                self.select(self.active)?;
                if self.command_bar {
                    self.chrome.focus()?;
                    self.chrome.evaluate_script("window.focusCommandBar?.()")?;
                }
            }
            Command::CloseCommandBar => {
                if self.command_bar {
                    self.command_bar = false;
                    self.select(self.active)?;
                }
            }
            Command::SavePage { shelf } => {
                let url = tab.view.url()?;
                if is_web_address(&url) {
                    let title = tab.title.borrow().clone();
                    let mut library = self.library.clone();
                    let pages = shelf.entries(&mut library);
                    if !pages.iter().any(|page| page.url == url) {
                        let title = if title.is_empty() { url.clone() } else { title };
                        pages.push(SavedPage { title, url });
                        self.save_library(library)?;
                    }
                }
            }
            Command::RemovePage { shelf, url } => {
                let mut library = self.library.clone();
                shelf.entries(&mut library).retain(|page| page.url != url);
                self.save_library(library)?;
            }
            Command::SetSleep { seconds } => {
                if valid_sleep(seconds) {
                    self.prefs.sleep_seconds = seconds;
                    self.save_prefs()?;
                    for tab in &mut self.tabs {
                        tab.idle_since = Instant::now();
                        if seconds == 0 {
                            resume_view(&tab.view)?;
                        }
                    }
                    self.render()?;
                }
            }
            Command::SetPreference { key, value } => {
                match key.as_str() {
                    "restore_tabs" => {
                        if let Some(v) = value.as_bool() {
                            self.prefs.restore_tabs = v;
                        }
                    }
                    "warn_before_quit" => {
                        if let Some(v) = value.as_bool() {
                            self.prefs.warn_before_quit = v;
                        }
                    }
                    "show_watermark" => {
                        if let Some(v) = value.as_bool() {
                            self.prefs.show_watermark = v;
                        }
                    }
                    "app_icon" => {
                        if let Some(v) = value.as_str() {
                            self.prefs.app_icon = v.to_owned();
                        }
                    }
                    "search_engine" => {
                        if let Some(v) = value.as_str()
                            && matches!(v, "brave" | "google" | "duckduckgo" | "bing")
                        {
                            self.prefs.search_engine = v.to_owned();
                        }
                    }
                    _ => {}
                }
                self.save_prefs()?;
                self.render()?;
            }
            Command::NewWindow => {
                let mut command = std::process::Command::new(std::env::current_exe()?);
                if let Some(profile) = &self.profile {
                    command.args(["--profile", profile]);
                }
                command.spawn()?;
            }
            Command::NewPrivateWindow => {
                let mut command = std::process::Command::new(std::env::current_exe()?);
                command.arg("--private");
                if let Some(profile) = &self.profile {
                    command.args(["--profile", profile]);
                }
                command.spawn()?;
            }
            Command::DragWindow => {
                let _ = self.window.drag_window();
            }
            Command::MinimizeWindow => {
                self.window.set_minimized(true);
            }
            Command::ToggleMaximizeWindow => {
                self.window.set_maximized(!self.window.is_maximized());
                self.resize()?;
                self.render()?;
            }
            Command::CloseWindow => {
                if !self.private {
                    let _ = self.save_session();
                }
                std::process::exit(0);
            }
        }
        Ok(())
    }

    fn sleep_idle_tabs(&mut self) {
        if self.prefs.sleep_seconds == 0 {
            return;
        }
        let delay = Duration::from_secs(self.prefs.sleep_seconds);
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            if index == self.active
                || tab.sleep_pending.get()
                || tab.idle_since.elapsed() < delay
                || is_sleeping(&tab.view)
            {
                continue;
            }
            // Update retry time even when the runtime declines a suspension.
            tab.idle_since = Instant::now();
            if let Err(error) = try_sleep(tab, self.proxy.clone()) {
                eprintln!("Vogue: tab sleep unavailable: {error}");
            }
        }
    }

    fn save_session(&self) -> Result<()> {
        if self.private {
            return Ok(());
        }
        let urls = self
            .tabs
            .iter()
            .map(|tab| tab.view.url())
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let urls = urls
            .into_iter()
            .map(|url| {
                if is_web_address(&url) {
                    url
                } else {
                    START_URL.to_owned()
                }
            })
            .collect();
        write_settings(
            &self.data.join("session.json"),
            &Session {
                urls,
                active: self.active,
            },
        )?;
        Ok(())
    }

    fn save_prefs(&self) -> Result<()> {
        if self.private {
            return Ok(());
        }
        write_settings(&self.data.join("preferences.json"), &self.prefs)?;
        Ok(())
    }

    fn record_history(&mut self, title: &str, url: &str) {
        if self.private || !is_web_address(url) {
            return;
        }
        self.history.retain(|entry| entry.url != url);
        self.history.insert(
            0,
            HistoryEntry {
                title: title.trim().to_owned(),
                url: url.to_owned(),
            },
        );
        self.history.truncate(MAX_HISTORY);
        let _ = write_settings(&self.data.join("history.json"), &self.history);
    }

    fn save_library(&mut self, library: Library) -> Result<()> {
        if self.private {
            return Ok(());
        }
        write_settings(&self.data.join("library.json"), &library)?;
        self.library = library;
        self.render()
    }
}

fn bounds(window: &Window, _expanded: bool, collapsed: bool) -> (Rect, Rect) {
    let size = window.inner_size();
    let scale = window.scale_factor();
    let logical_width = if collapsed { RAIL_WIDTH } else { SIDEBAR_WIDTH };
    let sidebar = ((logical_width * scale).round() as u32).min(size.width);
    let inset = ((VIEWPORT_INSET * scale).round() as u32).min(size.height / 4);
    let chrome = Rect {
        position: PhysicalPosition::new(0, 0).into(),
        size: PhysicalSize::new(size.width, size.height).into(),
    };
    let page_width = size.width.saturating_sub(sidebar + inset);
    let page_height = size.height.saturating_sub(inset * 2);
    let page = Rect {
        position: PhysicalPosition::new(sidebar as i32, inset as i32).into(),
        size: PhysicalSize::new(page_width, page_height).into(),
    };
    (chrome, page)
}

fn is_sleeping(view: &WebView) -> bool {
    unsafe {
        let mut value = BOOL(0);
        view.controller()
            .CoreWebView2()
            .and_then(|core| core.cast::<ICoreWebView2_3>())
            .and_then(|core| core.IsSuspended(&mut value))
            .is_ok()
            && value.as_bool()
    }
}

fn resume_view(view: &WebView) -> Result<()> {
    unsafe {
        if let Ok(core) = view.controller().CoreWebView2()?.cast::<ICoreWebView2_3>() {
            core.Resume()?;
        }
    }
    Ok(())
}

fn try_sleep(tab: &Tab, proxy: EventLoopProxy<Event>) -> Result<()> {
    unsafe {
        let core = tab.view.controller().CoreWebView2()?;
        let mut playing = BOOL(0);
        // Fail closed if media state is not available.
        core.cast::<ICoreWebView2_8>()?
            .IsDocumentPlayingAudio(&mut playing)?;
        if playing.as_bool() {
            return Ok(());
        }
        let sleep = core.cast::<ICoreWebView2_3>()?;
        let pending = tab.sleep_pending.clone();
        pending.set(true);
        let result = sleep.TrySuspend(&TrySuspendCompletedHandler::create(Box::new({
            let pending = pending.clone();
            move |_, _| {
                pending.set(false);
                let _ = proxy.send_event(Event::Refresh);
                Ok(())
            }
        })));
        if result.is_err() {
            pending.set(false);
        }
        result?;
    }
    Ok(())
}

fn verify_private_view(view: &WebView) -> Result<()> {
    let mut enabled = BOOL(0);
    // Query the active WebView2 profile to catch runtimes that fall back to a regular controller.
    unsafe {
        view.controller()
            .CoreWebView2()?
            .cast::<ICoreWebView2_13>()?
            .Profile()?
            .IsInPrivateModeEnabled(&mut enabled)?;
    }
    if !enabled.as_bool() {
        return Err("WebView2 could not open an InPrivate profile".into());
    }
    Ok(())
}

fn is_web_address(address: &str) -> bool {
    Url::parse(address).is_ok_and(|url| matches!(url.scheme(), "https" | "http") && url.has_host())
}

fn address_or_search(input: &str, engine: &str) -> Result<Option<Url>> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(None);
    }
    if is_web_address(input) {
        return Ok(Some(Url::parse(input)?));
    }
    if input.contains("://") {
        return Err("Enter an HTTP or HTTPS address".into());
    }
    let head = input.split('/').next().unwrap_or_default();
    let host_like = head.contains('.')
        || head.starts_with('[')
        || head == "localhost"
        || head.starts_with("localhost:");
    if host_like && !input.contains(char::is_whitespace) {
        let scheme = if head == "localhost" || head.starts_with("localhost:") {
            "http"
        } else {
            "https"
        };
        return Ok(Some(Url::parse(&format!("{scheme}://{input}"))?));
    }
    let base = match engine {
        "google" => "https://www.google.com/search",
        "duckduckgo" => "https://duckduckgo.com/",
        "bing" => "https://www.bing.com/search",
        _ => "https://search.brave.com/search",
    };
    let mut search = Url::parse(base)?;
    search.query_pairs_mut().append_pair("q", input);
    Ok(Some(search))
}

struct App {
    proxy: EventLoopProxy<Event>,
    browser: Option<Browser>,
    launch: Launch,
    failed: bool,
}

impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.browser.is_some() {
            return;
        }
        let startup = (|| -> Result<Browser> {
            let mut browser = Browser::new(event_loop, self.proxy.clone(), &self.launch)?;
            let address = self
                .launch
                .address
                .as_deref()
                .map(|a| address_or_search(a, &browser.prefs.search_engine))
                .transpose()?
                .flatten();
            if address.is_none() && !browser.private && browser.prefs.restore_tabs {
                let session: Session =
                    read_settings(&browser.data.join("session.json")).unwrap_or_default();
                for url in session
                    .urls
                    .iter()
                    .take(MAX_TABS)
                    .filter(|url| url.as_str() == START_URL || is_web_address(url))
                {
                    browser.add_tab(Some(url))?;
                }
                if !browser.tabs.is_empty() {
                    browser.select(session.active.min(browser.tabs.len() - 1))?;
                }
            }
            if browser.tabs.is_empty() {
                browser.add_tab(address.as_ref().map(Url::as_str))?;
            }
            browser.window.set_visible(true);
            browser.window.set_minimized(false);
            browser.window.focus_window();
            if let Ok(handle) = browser.window.window_handle()
                && let RawWindowHandle::Win32(win32) = handle.as_raw()
            {
                apply_frosted_backdrop(win32.hwnd.get());
            }
            browser.check_filter_updates();
            Ok(browser)
        })();
        match startup {
            Ok(browser) => self.browser = Some(browser),
            Err(error) => {
                eprintln!("Vogue could not start: {error}");
                self.failed = true;
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, event: Event) {
        let Some(browser) = &mut self.browser else {
            return;
        };
        let result = match event {
            Event::Command(command) => browser.command(command),
            Event::Refresh => {
                browser.refresh_pending.set(false);
                browser.render()
            }
            Event::OpenLink(url) => browser.add_tab(Some(&url)),
            Event::ListsUpdated => browser.protection.reload_lists().map_err(Into::into),
        };
        if let Err(error) = result {
            let message = error.to_string();
            eprintln!("Vogue: {message}");
            if let Ok(message) = serde_json::to_string(&message) {
                let _ = browser
                    .chrome
                    .evaluate_script(&format!("window.showError?.({message})"));
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(browser) = &mut self.browser {
            browser.sleep_idle_tabs();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_secs(2),
        ));
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                if let Some(browser) = &self.browser
                    && let Err(error) = browser.save_session()
                {
                    eprintln!("Vogue: session save: {error}");
                }
                event_loop.exit();
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(browser) = &self.browser
                    && let Err(error) = browser.resize()
                {
                    eprintln!("Vogue could not resize: {error}");
                }
            }
            _ => {}
        }
    }
}

struct Launch {
    address: Option<String>,
    profile: Option<String>,
    private: bool,
}

impl Launch {
    fn parse() -> Result<Self> {
        let mut launch = Self {
            address: None,
            profile: None,
            private: false,
        };
        let mut args = std::env::args().skip(1);
        while let Some(argument) = args.next() {
            match argument.as_str() {
                "--private" => launch.private = true,
                "--profile" => {
                    let id = args.next().ok_or("--profile requires a name")?;
                    if !valid_profile_name(&id) {
                        return Err("Profile names use 1 to 32 ASCII letters, numbers, hyphens or underscores".into());
                    }
                    launch.profile = Some(id);
                }
                _ if argument.starts_with('-') => {
                    return Err(format!("Unknown option {argument}").into());
                }
                _ if launch.address.is_some() => {
                    return Err("Only one startup address is supported".into());
                }
                _ => launch.address = Some(argument),
            }
        }
        Ok(launch)
    }
}

fn valid_profile_name(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn main() -> Result<()> {
    let launch = Launch::parse()?;
    let event_loop = EventLoop::<Event>::with_user_event().build()?;
    let mut app = App {
        proxy: event_loop.create_proxy(),
        browser: None,
        launch,
        failed: false,
    };
    event_loop.run_app(&mut app)?;
    if app.failed {
        return Err("browser startup failed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sleep_values_are_bounded() {
        assert!(valid_sleep(300));
        assert!(valid_sleep(0));
        assert!(!valid_sleep(u64::MAX));
    }
    #[test]
    fn session_rejects_non_web_navigation() {
        assert!(!is_web_address("file:///secret"));
        assert!(!is_web_address("javascript:alert(1)"));
        assert!(is_web_address("https://example.com/"));
    }
}
