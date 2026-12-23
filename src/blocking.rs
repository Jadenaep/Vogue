use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use adblock::{Engine, FilterSet, lists::ParseOptions, request::Request};
use ureq::{
    Agent,
    tls::{RootCerts, TlsConfig, TlsProvider},
};
use url::Url;
use webview2_com::{
    DOMContentLoadedEventHandler, ExecuteScriptCompletedHandler,
    Microsoft::Web::WebView2::Win32::*, WebResourceRequestedEventHandler, take_pwstr,
};
use windows_core::{HSTRING, Interface, PWSTR, w};
use wry::{WebView, WebViewExtWindows};

use crate::library::{read_settings, write_atomic, write_settings};

const LISTS: [(&str, &str); 2] = [
    ("easylist.txt", include_str!("../filters/easylist.txt")),
    (
        "easyprivacy.txt",
        include_str!("../filters/easyprivacy.txt"),
    ),
];

pub struct Protection {
    engine: RefCell<Engine>,
    paused_hosts: RefCell<HashSet<String>>,
    sources: PathBuf,
    exceptions: Option<PathBuf>,
    total_blocked: Cell<u64>,
}

impl Protection {
    pub fn new(sources: &Path, profile: &Path, private: bool) -> std::io::Result<Self> {
        let exceptions = (!private).then(|| profile.join("site-exceptions.json"));
        let paused_hosts = match &exceptions {
            Some(path) => read_settings(path)?,
            None => HashSet::new(),
        };
        Ok(Self {
            engine: RefCell::new(load_engine(sources)?),
            paused_hosts: RefCell::new(paused_hosts),
            sources: sources.to_owned(),
            exceptions,
            total_blocked: Cell::new(0),
        })
    }

    pub fn total_blocked(&self) -> u64 {
        self.total_blocked.get()
    }

    pub fn reload_lists(&self) -> std::io::Result<()> {
        *self.engine.borrow_mut() = load_engine(&self.sources)?;
        Ok(())
    }

    pub fn is_paused(&self, host: &str) -> bool {
        self.paused_hosts.borrow().contains(host)
    }

    pub fn toggle(&self, host: String) -> std::io::Result<()> {
        let mut paused = self.paused_hosts.borrow().clone();
        if !paused.remove(&host) {
            paused.insert(host);
        }
        if let Some(path) = &self.exceptions {
            write_settings(path, &paused)?;
        }
        *self.paused_hosts.borrow_mut() = paused;
        Ok(())
    }

    pub fn attach(
        self: &Rc<Self>,
        view: &WebView,
        page: Rc<RefCell<String>>,
        blocked: Rc<Cell<u32>>,
        on_block: impl Fn() + 'static,
    ) -> windows_core::Result<()> {
        let protection = Rc::clone(self);
        let environment = view.environment();
        // WebView2 controllers and their callbacks are confined to the UI thread.
        unsafe {
            let core = view.controller().CoreWebView2()?;
            let settings = core.Settings()?;
            settings.SetIsWebMessageEnabled(false)?;
            settings.SetAreHostObjectsAllowed(false)?;
            let cosmetics = protection.clone();
            core.cast::<ICoreWebView2_2>()?.add_DOMContentLoaded(
                &DOMContentLoadedEventHandler::create(Box::new(move |sender, _| {
                    if let Some(sender) = sender {
                        cosmetics.apply_cosmetics(&sender)?;
                    }
                    Ok(())
                })),
                &mut 0,
            )?;
            core.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
            core.add_WebResourceRequested(
                &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
                    args.ResourceContext(&mut context)?;
                    let Some(kind) = resource_kind(context) else {
                        return Ok(());
                    };
                    let page = page.borrow();
                    let Some(host) = host(&page) else {
                        return Ok(());
                    };
                    if protection.is_paused(&host) {
                        return Ok(());
                    }
                    let resource = args.Request()?;
                    let mut value = PWSTR::null();
                    resource.Uri(&mut value)?;
                    let uri = take_pwstr(value);
                    let mut value = PWSTR::null();
                    resource.Method(&mut value)?;
                    let method = take_pwstr(value);
                    let Ok(request) = Request::new(&uri, &page, kind, &method) else {
                        return Ok(());
                    };
                    if protection
                        .engine
                        .borrow()
                        .check_network_request(&request)
                        .should_block()
                    {
                        let response = environment.CreateWebResourceResponse(
                            None,
                            403,
                            w!("Blocked by Vogue"),
                            w!("Cache-Control: no-store\r\n"),
                        )?;
                        args.SetResponse(&response)?;
                        blocked.set(blocked.get().saturating_add(1));
                        protection
                            .total_blocked
                            .set(protection.total_blocked.get().saturating_add(1));
                        on_block();
                    }
                    Ok(())
                })),
                &mut 0,
            )?;
        }
        Ok(())
    }

    unsafe fn apply_cosmetics(&self, core: &ICoreWebView2) -> windows_core::Result<()> {
        let mut value = PWSTR::null();
        // WebView2 returns a COM-allocated address, which take_pwstr frees.
        unsafe { core.Source(&mut value)? };
        let address = take_pwstr(value);
        if host(&address).is_none_or(|domain| self.is_paused(&domain)) {
            return Ok(());
        }
        let selectors = self
            .engine
            .borrow()
            .url_cosmetic_resources(&address)
            .hide_selectors;
        if selectors.is_empty() {
            return Ok(());
        }
        let encoded_page = serde_json::json!(address);
        let encoded_selectors = serde_json::json!(selectors);
        let script = format!(
            r#"(() => {{
                if (location.href !== {encoded_page}) return;
                const sheet = new CSSStyleSheet();
                for (const selector of {encoded_selectors}) {{
                    if (/[{{}}]/.test(selector) || selector.trimStart().startsWith("@")) continue;
                    try {{ sheet.insertRule(selector + "{{display:none!important}}"); }} catch {{}}
                }}
                document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
            }})()"#
        );
        unsafe {
            core.ExecuteScript(
                &HSTRING::from(script),
                &ExecuteScriptCompletedHandler::create(Box::new(|status, _| status)),
            )
        }
    }
}

fn load_engine(directory: &Path) -> std::io::Result<Engine> {
    let mut filters = FilterSet::new(false);
    let options = ParseOptions::default();
    for (name, bundled) in LISTS {
        let cached = fs::read_to_string(directory.join("filters").join(name))
            .ok()
            .filter(|text| looks_like_list(text));
        filters.add_filter_list(cached.unwrap_or_else(|| bundled.to_owned()), options);
        match fs::read_to_string(directory.join(name)) {
            Ok(extra) => {
                filters.add_filter_list(extra, options);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Engine::new_with_filter_set(filters))
}

fn looks_like_list(text: &str) -> bool {
    text.starts_with("[Adblock Plus ") && text.lines().take(1000).count() == 1000
}

pub fn refresh_sources(directory: &Path) -> bool {
    const MAX_AGE: Duration = Duration::from_secs(4 * 24 * 60 * 60);
    let tls = TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    let agent: Agent = Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(16)))
        .https_only(true)
        .tls_config(tls)
        .build()
        .into();
    let mut changed = false;
    for (name, bundled) in LISTS {
        let destination = directory.join("filters").join(name);
        if destination
            .metadata()
            .and_then(|info| info.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age < MAX_AGE)
        {
            continue;
        }
        let result = (|| -> Result<bool, Box<dyn std::error::Error>> {
            let mut response = agent
                .get(&format!("https://easylist.to/easylist/{name}"))
                .call()?;
            let body = response
                .body_mut()
                .with_config()
                .limit(8 * 1024 * 1024)
                .read_to_string()?;
            if !looks_like_list(&body) {
                return Err("unexpected filter-list format".into());
            }
            let previous = fs::read_to_string(&destination)
                .ok()
                .filter(|text| looks_like_list(text));
            let different = previous.as_deref().unwrap_or(bundled) != body;
            write_atomic(&destination, body.as_bytes())?;
            Ok(different)
        })();
        match result {
            Ok(different) => changed |= different,
            Err(error) => eprintln!("Vogue could not refresh {name}: {error}"),
        }
    }
    changed
}

pub fn host(address: &str) -> Option<String> {
    let url = Url::parse(address).ok()?;
    url.host_str().map(str::to_owned)
}

fn resource_kind(context: COREWEBVIEW2_WEB_RESOURCE_CONTEXT) -> Option<&'static str> {
    Some(match context {
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => return None,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA => "media",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT => "font",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH => "xmlhttprequest",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING => "ping",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET => "websocket",
        _ => "other",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_with_bundled_lists_and_remembers_regular_exceptions() {
        let folder = tempfile::tempdir().unwrap();
        let input = Request::new(
            "https://securepubads.g.doubleclick.net/tag/js/gpt.js",
            "https://example.org/",
            "script",
            "GET",
        )
        .unwrap();
        let protection = Protection::new(folder.path(), folder.path(), false).unwrap();
        assert!(
            protection
                .engine
                .borrow()
                .check_network_request(&input)
                .should_block()
        );
        protection.toggle("example.org".into()).unwrap();
        assert!(
            Protection::new(folder.path(), folder.path(), false)
                .unwrap()
                .is_paused("example.org")
        );
        let private = Protection::new(folder.path(), folder.path(), true).unwrap();
        assert!(!private.is_paused("example.org"));
        private.toggle("another.example".into()).unwrap();
        assert!(private.is_paused("another.example"));
        assert!(!protection.is_paused("another.example"));
    }

    #[test]
    fn reads_site_specific_cosmetic_rules_from_local_list() {
        let folder = tempfile::tempdir().unwrap();
        fs::write(
            folder.path().join("easylist.txt"),
            "example.org##.fixture-ad\n",
        )
        .unwrap();
        let engine = load_engine(folder.path()).unwrap();
        assert!(
            engine
                .url_cosmetic_resources("https://example.org/")
                .hide_selectors
                .contains(".fixture-ad")
        );
        assert!(
            !engine
                .url_cosmetic_resources("https://example.com/")
                .hide_selectors
                .contains(".fixture-ad")
        );
    }
}
