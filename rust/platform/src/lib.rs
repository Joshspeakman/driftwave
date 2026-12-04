//! Driftwave's system integration (stage 4 of the rebuild), kept out of `rust/app` so the app only
//! wires it up:
//! - [`context_menu`]: native right-click menus (Classic's), and the one reader of native menu choices;
//! - [`layers`]: a theme's scene as Core Animation layers beneath the UI (macOS);
//! - [`media`]: Now Playing and media keys (all three platforms, through souvlaki);
//! - [`notify`]: new-track notifications (macOS, and an installed copy on Windows);
//! - [`reopen`]: a Dock click while the window is hidden shows it again (macOS);
//! - [`system`]: the person's own short-time format, and another app's saved settings (macOS);
//! - [`single`]: one running copy per flavour, and `--quit` / `--show` handed to it (macOS, Linux);
//! - [`tray`]: the menu bar / notification-area icon and its menu;
//! - [`winapp`]: Windows' app id and the Start-menu shortcut that carries it.

pub mod context_menu;
pub mod layers;
pub mod media;
pub mod notify;
pub mod reopen;
pub mod single;
pub mod system;
pub mod tray;
/// THROWAWAY trial: libVLC video in the window (never merged).
pub mod video_spike;
#[cfg(windows)]
pub mod winapp;
