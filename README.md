# Vogue

A minimal, frosted-glass Windows web browser written in Rust with Winit, Wry, and WebView2.

## Features

- Frameless translucent window with Windows rounded corners and persistent Acrylic blur
- Hover-reveal top bar with minimize, maximize, and close controls
- Collapsible vertical tab sidebar with frosted active tab pills
- Floating command bar (`Ctrl+L` or `Ctrl+K`) to search open tabs, history, favorites, or the web
- Settings modal with startup options, Memory Saver, search engine picker, and Privacy Report
- Built-in ad and tracker blocking powered by EasyList and EasyPrivacy filter lists
- Automatic tab sleeping for inactive background tabs (keeps tabs playing audio awake)
- Private (incognito) window mode with ephemeral session storage
- Rounded clipping for live web viewports

## Running

Requirements: Windows 10/11, Rust toolchain, and Microsoft Edge WebView2 runtime.

```powershell
cargo run
```

To use an isolated test profile:

```powershell
cargo run -- --profile dev-profile
```

To launch an incognito window:

```powershell
cargo run -- --private
```

## Shortcuts

- `Ctrl+L` / `Ctrl+K`: Open command bar
- `Ctrl+T`: New tab
- `Ctrl+W`: Close current tab
- `Ctrl+R`: Reload page
- `Ctrl+Shift+N`: New incognito window
- `Esc`: Close open menu, command bar, or modal

## Project Layout

- `src/main.rs`: Window setup, Acrylic backdrop, tabs, IPC, history, preferences, and Memory Saver
- `src/blocking.rs`: Ad and tracker blocking using the `adblock` crate and bundled filter lists
- `src/library.rs`: Favorites, reading list, and atomic JSON settings persistence
- `ui/chrome.html`: Sidebar, hover top bar, menu popover, command bar, and styling
- `ui/start.html`: Empty viewport watermark, command bar markup, and settings modal markup
- `filters/`: Bundled filter lists

## Tests

```powershell
cargo test
```
