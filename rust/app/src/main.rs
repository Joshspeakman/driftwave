//! Driftwave: one app, one window, two looks. Full is the familiar Driftwave (library, discover, search, settings,
//! the player card); Classic is an homage to the stacked players of the Winamp years, which you swap into and out of
//! like a mini player. The same engine plays throughout.
//!
//! Until the switch-over (docs/RUST-SCOPE.md, phase 5) this app keeps its own data folder, `DriftwaveRust`, apart
//! from the Driftwave app people use today. On its first launch it copies that app's station list (reading it, never
//! writing). Test runs (any flag below, or SHORTWAVE_TEST=1) use `DriftwaveRustTestRun`, stay silent unless
//! `-audible`, and never save settings.
//!
//! Light by design: one timer at 24 a second. The big visualizer draws on every tick; the marquee and the mini
//! spectrum on every other. Behind other windows everything runs at half that; minimised, or stopped once the picture
//! has settled, nothing draws at all. Visualizers draw within a pixel budget and the UI scales them smoothly.
//!
//! Flags: -layout full|classic, -page <page>, -playURL <url>, -muted, -audible, -theme <id>, -vis <id>, -library <file>,
//! -swapAt <s>[,<s>…], -still, -search <text>, -details <n>, -double, -shade, -noVis,
//! -noList, -alwaysActive (keep moving while behind other windows, for measuring), -screenshot <file.bmp>,
//! -screenshotDelay <s>, -quitAfter <s>, -quitOnClose (Settings' "Quit when closed" on), -closeAt <s> (the window's
//! close button, pressed then).
// A Windows app, not a console program: however it's opened (Start menu, Explorer, a debug build) it has no terminal
// window beside it. Logs still reach a redirected stderr, as the test scripts use; a debug build run from a terminal
// (cargo run) also writes them to that terminal (`attach_parent_console`).
#![cfg_attr(windows, windows_subsystem = "windows")]

/// macOS: see `mimalloc` in Cargo.toml.
#[cfg(target_os = "macos")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod bg;
mod classic_menu;
mod covers;
mod decor;
mod editor;
mod effects;
mod eggs;
mod finding;
mod full_menu;
mod integration;
mod look;
mod media;
mod paint;
mod migrate;
mod played;
mod update;
mod scene;
mod fullpal;
mod palette;
mod resources;
mod rim;

use driftwave_audio::{Engine, EngineConfig, Event, PlayState};
use driftwave_core::radio_browser::USER_AGENT;
use driftwave_core::recording::{RecorderConfig, RecorderEvent, RecordingState};
use driftwave_core::station::{sorted_by, Station, StationSorting};
use driftwave_core::storage::{library_file, AppPaths};
use driftwave_core::theme::{load_folder, Color, Theme};
use driftwave_vis::{visualizers, VisHost};
use serde_json::{json, Value};
use slint::winit_030::{winit, WinitWindowAccessor};
use slint::{ComponentHandle, Model, ModelRc, SharedPixelBuffer, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

slint::include_modules!();

thread_local! {
    /// The app, for work finished on other threads (covers) to reach on the UI thread.
    static APP: RefCell<Option<Weak<RefCell<App>>>> = const { RefCell::new(None) };
}

/// The Full layout's window size by default.
const FULL_SIZE: (f32, f32) = (1180.0, 760.0);

const FLAGS: [&str; 19] = ["muted", "audible", "double", "shade", "noVis", "noList", "logLevels", "help", "alwaysActive", "inactive", "mediaControls", "tray", "still", "noValve", "customize", "giphy", "installUpdate", "fonts", "quitOnClose"];
/// The window's width at the normal size, and its station list's height (in units) by default.
const DEFAULT_WIDTH: f32 = 412.0;
const DEFAULT_LIST_UNITS: f32 = 110.0;

fn log(s: &str) {
    if std::env::var_os("SHORTWAVE_LOG").is_some() || std::env::var_os("DRIFTWAVE_LOG").is_some() {
        eprintln!("[driftwave] {s}");
    }
}

struct Args {
    values: HashMap<String, String>,
    flags: Vec<String>,
}

impl Args {
    fn parse() -> Args {
        let raw: Vec<String> = std::env::args().skip(1).collect();
        let (mut values, mut flags) = (HashMap::new(), Vec::new());
        let mut i = 0;
        while i < raw.len() {
            let k = raw[i].trim_start_matches('-').to_string();
            if FLAGS.contains(&k.as_str()) {
                flags.push(k);
                i += 1;
            } else if i + 1 < raw.len() {
                values.insert(k, raw[i + 1].clone());
                i += 2;
            } else {
                i += 1;
            }
        }
        Args { values, flags }
    }
    fn flag(&self, k: &str) -> bool {
        self.flags.iter().any(|f| f == k)
    }
    fn get(&self, k: &str) -> Option<&str> {
        self.values.get(k).map(|s| s.as_str())
    }
    fn num(&self, k: &str) -> Option<f64> {
        self.get(k).and_then(|v| v.parse().ok())
    }
    fn test_run(&self) -> bool {
        !self.values.is_empty() || !self.flags.is_empty() || std::env::var_os("SHORTWAVE_TEST").is_some()
    }
}

fn to_slint(c: Color) -> slint::Color {
    slint::Color::from_argb_u8(c.a, c.r, c.g, c.b)
}

/// The built-in themes (see `resources::find` for where they're looked for).
fn built_in_themes() -> Vec<Theme> {
    let Some(dir) = resources::find("themes", "night-market.json") else {
        log("no themes folder found");
        return Vec::new();
    };
    log(&format!("themes from {}", dir.display()));
    let mut t = load_folder(&dir, true);
    t.sort_by_key(|a| a.name.to_lowercase());
    t
}

struct Player {
    engine: Option<(Engine, Receiver<Event>)>,
    /// The station playing (or last played), from the library, Discover or Search.
    current: Option<Station>,
    /// Its place in the library, if it's there.
    station: Option<usize>,
    started: Option<Instant>,
    stopped: Option<Instant>,
    title: String,
    state: String,
    playing: bool,
    loading: bool,
    /// REC is on: new streams record every track.
    armed: bool,
    /// The recorder is writing a track right now.
    writing: bool,
}

/// A visualizer slot whose size waits for a drag to settle before the picture is rebuilt.
struct Slot {
    host: VisHost,
    pending: Option<((usize, usize), Instant)>,
    scale: f32,
}

impl Slot {
    fn track(&mut self, w: usize, h: usize, scale: f32, now: Instant) {
        let want = (w.max(1), h.max(1));
        match self.pending {
            Some((size, since)) if size == want => {
                if now - since > Duration::from_millis(250) {
                    self.host.set_slot(want.0, want.1, scale);
                    self.scale = scale;
                    self.pending = None;
                }
            }
            _ => {
                if self.pending.is_none() && self.slot() == want && self.scale == scale {
                    return;
                }
                self.pending = Some((want, now));
            }
        }
    }
    fn slot(&self) -> (usize, usize) {
        self.host.slot_size()
    }
}

/// A change to the window's size the clock has worked out, applied once the app is no longer borrowed (see
/// `App::size_window`): a new size (the top left stays put), or on macOS a whole new frame (rim.rs).
#[derive(Clone, Copy)]
enum Reshape {
    Size(f32, f32),
    Frame(rim::Frame),
}

struct App {
    ui: slint::Weak<MainWindow>,
    args: Args,
    paths: AppPaths,
    settings: Value,
    stations: Vec<Station>,
    themes: Vec<Theme>,
    player: Player,
    mini: Slot,
    big: Slot,
    vis_ids: Vec<&'static str>,
    last: Instant,
    started: Instant,
    marquee: String,
    marquee_dt: f32,
    mini_dt: f32,
    /// The station list's height in units, kept while it's hidden.
    list_units: f32,
    /// macOS: Classic being resized from an edge or corner (see `follow_grip`).
    grip: Option<rim::Grip>,
    /// Set while the clock ticks: the window's new size waits in `pending` for the clock's timer to apply once the
    /// app is no longer borrowed (see `size_window`).
    in_tick: bool,
    pending: Option<Reshape>,
    /// The tallest Classic may be on the screen it's on, and when that was last read (see `max_window_height`).
    screen_max: Option<f32>,
    screen_read: Option<Instant>,
    /// Your own music: the library, its playlists, and the file playing (media.rs).
    media: media::MediaState,
    /// With DRIFTWAVE_LOG: milliseconds in the mini and big visualizers and in handing their pictures over.
    profile: [f64; 4],
    profile_since: Instant,
    /// Adaptive quality: a running average of the big visualizer's milliseconds a frame, and its pixel budget. A
    /// slow machine gets a smaller picture (scaled up smoothly) instead of a heavier load.
    big_ms: f64,
    budget: usize,
    ticks: u32,
    frame: u64,
    covers: covers::Covers,
    find: finding::Finding,
    look: look::Look,
    decor: decor::Decor,
    eggs: eggs::Eggs,
    /// Your own background, and its playing GIF and GIPHY search.
    bg: Option<bg::Picture>,
    bg_state: bg::State,
    /// The songs heard, and their recordings.
    played: played::Tracks,
    /// The station card just right-clicked in the Full layout (its list and place), for the menu.
    menu_card: Option<(String, i32)>,
    /// Newer releases, and installing one.
    updates: update::Updates,
    /// The Full layout's cover cards and played songs, updated in place.
    cards: Rc<VecModel<StationCard>>,
    tracks: Rc<VecModel<TrackRow>>,
    sorting: StationSorting,
    /// The Full layout's window size, kept while Classic is showing.
    full_size: (f32, f32),
    /// The theme's one-colour screen for Classic's visualizers (visTint): brightness to colour, 256 entries.
    vis_tint: Option<Vec<[u8; 3]>>,
    /// Light or dark for Default: "system", "light" or "dark"; and the theme chosen (None: Default).
    appearance: String,
    theme_id: Option<String>,
    system_dark: bool,
}

/// From a visualizer's brightness to a one-colour screen's: dark to bright, lifted a little so faint trails show.
fn tint_table(back: Color, ink: Color) -> Vec<[u8; 3]> {
    (0..256)
        .map(|i| {
            let t = (i as f32 / 255.0).powf(0.8);
            let m = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
            [m(back.r, ink.r), m(back.g, ink.g), m(back.b, ink.b)]
        })
        .collect()
}

/// A visualizer frame for the UI, through the theme's tint if it has one.
fn vis_image(px: &[u8], w: usize, h: usize, tint: Option<&[[u8; 3]]>) -> slint::Image {
    let mut buf = SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(px, w as u32, h as u32);
    if let Some(table) = tint {
        for p in buf.make_mut_bytes().as_chunks_mut::<4>().0 {
            // Rec. 709 brightness, in integers.
            let l = ((p[0] as u32 * 54 + p[1] as u32 * 183 + p[2] as u32 * 19) >> 8) as usize;
            let c = table[l.min(255)];
            p[..3].copy_from_slice(&c);
        }
    }
    slint::Image::from_rgba8(buf)
}

/// "Artist - Title" as (title, artist); a title without the separator is all title.
fn split_title(t: &str) -> (String, String) {
    match t.split_once(" - ") {
        Some((artist, title)) if !artist.trim().is_empty() && !title.trim().is_empty() => (title.trim().to_string(), artist.trim().to_string()),
        _ => (t.to_string(), String::new()),
    }
}

fn to_slint_full(c: Color) -> slint::Color {
    slint::Color::from_argb_u8(c.a, c.r, c.g, c.b)
}

impl App {
    fn setting_str(&self, k: &str) -> Option<String> {
        self.settings.get(k).and_then(|v| v.as_str()).map(String::from)
    }

    fn recording_dir(&self) -> PathBuf {
        self.paths.recording().join(std::process::id().to_string())
    }

    fn save_settings(&self) {
        // Test runs start from their flags every time: they never save (one run's -shade mustn't shade the next).
        if self.args.test_run() {
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            let mut s = self.settings.clone();
            let size = ui.window().size().to_logical(ui.window().scale_factor());
            let classic = ui.get_layout() == "classic";
            s["layout"] = json!(ui.get_layout().to_string());
            s["visualizer"] = json!(self.big.host.id());
            s["showVisualizer"] = json!(ui.get_show_vis());
            s["showList"] = json!(ui.get_show_list());
            let full = if classic || ui.get_is_maximized() { self.full_size } else { (size.width, size.height) };
            s["fullWidth"] = json!(full.0);
            s["fullHeight"] = json!(full.1);
            s["showPlayer"] = json!(ui.get_show_player());
            s["appearance"] = json!(self.appearance);
            s["sorting"] = json!(self.sorting.raw_value());
            if classic {
                s["width"] = json!(size.width);
            }
            s["listUnits"] = json!(self.list_units);
            s["shaded"] = json!(ui.get_shaded());
            s["volume"] = json!(ui.get_volume());
            s["onTop"] = json!(ui.get_on_top());
            s["record"] = json!(self.player.armed);
            let _ = std::fs::create_dir_all(&self.paths.support);
            let _ = std::fs::write(self.paths.support.join("settings.json"), serde_json::to_vec_pretty(&s).unwrap_or_default());
        }
    }

    /// Whether Default should be dark: the person's choice, or the system's.
    fn default_dark(&self) -> bool {
        match self.appearance.as_str() {
            "light" => false,
            "dark" => true,
            _ => self.system_dark,
        }
    }

    fn apply_theme(&mut self, id: Option<String>) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.theme_id = id.clone();
        let theme = id.as_ref().and_then(|id| self.themes.iter().find(|t| &t.id == id));
        let dark = self.default_dark();
        self.vis_tint = theme.and_then(|t| t.effects.get("visTint")).map(|o| {
            let c = |k: &str, d: Color| o.get(k).and_then(Value::as_str).and_then(Color::parse).unwrap_or(d);
            tint_table(c("back", Color { a: 255, r: 0, g: 0, b: 0 }), c("ink", Color { a: 255, r: 255, g: 255, b: 255 }))
        });
        // The Full layout.
        let f = fullpal::full(theme, dark);
        let th = ui.global::<Th>();
        th.set_background(to_slint_full(f.background));
        th.set_pane(to_slint_full(f.pane));
        th.set_surface(to_slint_full(f.surface));
        th.set_card(to_slint_full(f.card));
        th.set_card_stroke(to_slint_full(f.card_stroke));
        th.set_control(to_slint_full(f.control));
        th.set_control_stroke(to_slint_full(f.control_stroke));
        th.set_subtle(to_slint_full(f.subtle));
        th.set_divider(to_slint_full(f.divider));
        th.set_text(to_slint_full(f.text));
        th.set_text2(to_slint_full(f.text2));
        th.set_text3(to_slint_full(f.text3));
        th.set_card_text(to_slint_full(f.card_text));
        th.set_card_text2(to_slint_full(f.card_text2));
        th.set_pane_text(to_slint_full(f.pane_text));
        th.set_title_text(to_slint_full(f.title_text));
        th.set_control_text(to_slint_full(f.control_text));
        th.set_accent(to_slint_full(f.accent));
        th.set_accent_text(to_slint_full(f.accent_text));
        th.set_on_accent(to_slint_full(f.on_accent));
        th.set_dialog(to_slint_full(f.dialog));
        let ui_font = if cfg!(target_os = "macos") { "Helvetica Neue" } else { "Segoe UI" };
        th.set_body_font(theme.and_then(|t| t.fonts.body.clone()).unwrap_or(ui_font.into()).into());
        th.set_title_font(theme.and_then(|t| t.fonts.title.clone()).unwrap_or(ui_font.into()).into());
        th.set_title_size(theme.and_then(|t| t.fonts.title_size).unwrap_or(28.0) as f32);
        th.set_title_weight(match theme.and_then(|t| t.fonts.title_weight.clone()).as_deref() {
            Some("Bold") | Some("bold") => 700,
            Some("Black") | Some("black") => 900,
            Some("Normal") | Some("normal") | Some("Regular") => 400,
            _ => 600,
        });
        th.set_radius_card(theme.and_then(|t| t.corners.card).unwrap_or(8.0) as f32);
        th.set_radius_control(theme.and_then(|t| t.corners.control).unwrap_or(4.0) as f32);
        let cover = theme.and_then(|t| t.corners.cover).unwrap_or(0.07);
        th.set_radius_cover((if cover <= 1.0 { cover * 148.0 } else { cover }) as f32);
        let mut swatches = vec![{
            let d = fullpal::default(dark);
            Swatch { id: "default".into(), name: "Default".into(), back: to_slint_full(d.background), card: to_slint_full(d.card), accent: to_slint_full(d.accent), text: to_slint_full(d.text), on: theme.is_none() }
        }];
        swatches.extend(self.themes.iter().map(|t| {
            let p = fullpal::full(Some(t), dark);
            Swatch { id: t.id.clone().into(), name: t.name.clone().into(), back: to_slint_full(p.background), card: to_slint_full(p.card), accent: to_slint_full(p.accent), text: to_slint_full(p.text), on: Some(&t.id) == id.as_ref() }
        }));
        ui.set_swatches(ModelRc::new(VecModel::from(swatches)));
        ui.set_appearance(self.appearance.clone().into());
        // The Classic layout.
        let p = palette::classic(theme, dark);
        let g = ui.global::<Pal>();
        g.set_face(to_slint(p.face));
        g.set_bevel_light(to_slint(p.bevel_light));
        g.set_bevel_dark(to_slint(p.bevel_dark));
        g.set_title_a(to_slint(p.title_a));
        g.set_title_b(to_slint(p.title_b));
        g.set_title_text(to_slint(p.title_text));
        g.set_lcd_back(to_slint(p.lcd_back));
        g.set_lcd_lit(to_slint(p.lcd_lit));
        g.set_lcd_ghost(to_slint(p.lcd_ghost));
        g.set_button(to_slint(p.button));
        g.set_glyph(to_slint(p.glyph));
        g.set_glyph_on(to_slint(p.glyph_on));
        g.set_label(to_slint(p.label));
        g.set_groove(to_slint(p.groove));
        g.set_fill_low(to_slint(p.fill_low));
        g.set_fill_high(to_slint(p.fill_high));
        g.set_list_back(to_slint(p.list_back));
        g.set_list_text(to_slint(p.list_text));
        g.set_list_playing(to_slint(p.list_playing));
        g.set_list_selected_back(to_slint(p.list_selected_back));
        g.set_list_selected_text(to_slint(p.list_selected_text));
        g.set_glow(to_slint(p.glow));
        g.set_see(p.see);
        self.look.classic_see = p.see;
        let fallback_body = if cfg!(target_os = "macos") { "Helvetica Neue" } else { "Segoe UI" };
        let fallback_lcd = if cfg!(target_os = "macos") { "Menlo" } else { "Consolas" };
        g.set_body_font(theme.and_then(|t| t.fonts.body.clone()).unwrap_or(fallback_body.into()).into());
        let lcd = theme.and_then(|t| t.fonts.lcd.clone()).unwrap_or(fallback_lcd.into());
        let pixel_face = matches!(lcd.as_str(), "VT323" | "Press Start 2P");
        g.set_lcd_small_font(if pixel_face { "Share Tech Mono".into() } else { lcd.clone().into() });
        g.set_lcd_font(lcd.into());
        let mut choices = vec![Choice { id: "default".into(), name: "Default".into(), on: theme.is_none() }];
        choices.extend(self.themes.iter().map(|t| Choice { id: t.id.clone().into(), name: t.name.clone().into(), on: Some(&t.id) == id.as_ref() }));
        ui.set_themes(ModelRc::new(VecModel::from(choices)));
        self.settings["theme"] = json!(id.clone().unwrap_or_else(|| "default".into()));
        let owned = id.as_ref().and_then(|id| self.themes.iter().find(|t| &t.id == id)).cloned();
        self.apply_look(owned.as_ref(), &f, ui_font);
        self.show_editor();
        log(&format!("theme {}", id.unwrap_or_else(|| "default".into())));
    }

    fn refresh_list(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let rows: Vec<StationRow> = self
            .stations
            .iter()
            .map(|s| StationRow {
                name: s.name.clone().into(),
                detail: {
                    let codec = s.codec.to_uppercase();
                    match (codec.is_empty(), s.bitrate > 0) {
                        (false, true) => format!("{codec} {}", s.bitrate),
                        (false, false) => codec,
                        (true, true) => format!("{} kbps", s.bitrate),
                        _ => String::new(),
                    }
                }
                .into(),
                playing: self.player.engine.is_some() && self.player.current.as_ref().is_some_and(|c| c.id == s.id),
            })
            .collect();
        ui.set_list_summary(format!("{} STATION{}", self.stations.len(), if self.stations.len() == 1 { "" } else { "S" }).into());
        ui.set_stations(ModelRc::new(VecModel::from(rows)));
        let cards: Vec<StationCard> = self.stations.iter().enumerate().map(|(i, s)| self.card(i, s)).collect();
        self.cards.set_vec(cards);
        ui.set_sort_name(self.sorting.title().into());
    }

    fn card(&self, _i: usize, s: &Station) -> StationCard {
        self.card_for(s)
    }

    /// Asks for every station's cover (each once).
    fn want_covers(&mut self) {
        for s in self.stations.clone() {
            self.want_cover(&s);
        }
    }

    /// A cover arrived from a worker: show it on the station's card, and on the player if it's playing.
    fn cover_arrived(&mut self, key: String, picture: Option<SharedPixelBuffer<slint::Rgba8Pixel>>) {
        let Some(picture) = picture else { return };
        self.covers.images.insert(key.clone(), slint::Image::from_rgba8(picture));
        for (i, s) in self.stations.clone().iter().enumerate() {
            if s.id == key && i < self.cards.row_count() {
                self.cards.set_row_data(i, self.card(i, s));
            }
        }
        if self.find.discover.iter().chain(self.find.results.iter()).any(|s| s.id == key) {
            self.refresh_found();
        }
        if self.find.details.as_ref().is_some_and(|d| d.id == key) {
            self.show_details();
        }
        self.show_now_playing_cover();
    }

    fn show_now_playing_cover(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let Some(s) = self.player.current.as_ref() else { return };
        let (c1, c2) = covers::tile_colours(&s.name);
        ui.set_cover_c1(c1);
        ui.set_cover_c2(c2);
        match self.covers.get(&s.id) {
            Some(img) => {
                ui.set_cover_small(covers::is_small(&img));
                ui.set_cover(img);
                ui.set_has_cover(true);
            }
            None => ui.set_has_cover(false),
        }
    }

    /// Sorts the library the next way, keeping the playing and selected stations.
    fn cycle_sort(&mut self) {
        let all = StationSorting::ALL;
        let i = all.iter().position(|&x| x == self.sorting).unwrap_or(0);
        self.sorting = all[(i + 1) % all.len()];
        self.resort();
        self.save_settings();
    }

    fn resort(&mut self) {
        let playing = self.player.current.as_ref().map(|s| s.id.clone());
        let selected = self.ui.upgrade().and_then(|u| usize::try_from(u.get_selected()).ok()).and_then(|i| self.stations.get(i)).map(|s| s.id.clone());
        self.stations = sorted_by(&self.stations, self.sorting, true);
        self.player.station = playing.and_then(|id| self.stations.iter().position(|s| s.id == id));
        if let Some(ui) = self.ui.upgrade() {
            ui.set_selected(selected.and_then(|id| self.stations.iter().position(|s| s.id == id)).map(|i| i as i32).unwrap_or(-1));
        }
        self.refresh_list();
    }

    /// Swaps between the Full and Classic looks. The engine carries on playing.
    fn set_layout(&mut self, layout: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_layout() == layout {
            return;
        }
        let scale = ui.window().scale_factor();
        if layout == "classic" {
            if !ui.get_is_maximized() {
                let size = ui.window().size().to_logical(scale);
                self.full_size = (size.width, size.height);
            }
            ui.window().with_winit_window(|w: &winit::window::Window| w.set_maximized(false));
            ui.set_layout("classic".into());
            let width = self.settings.get("width").and_then(Value::as_f64).map(|v| v as f32).unwrap_or(DEFAULT_WIDTH).clamp(220.0, 1100.0);
            // Sized from the width it's going to have (the window still reports the Full size until it resizes).
            ui.window().set_size(slint::LogicalSize::new(width, self.classic_height(&ui, width)));
        } else {
            ui.set_layout("full".into());
            ui.window().set_size(slint::LogicalSize::new(self.full_size.0, self.full_size.1));
        }
        log(&format!("layout {layout}"));
        self.save_settings();
    }

    /// Plays the library's station at `index`.
    fn play(&mut self, index: usize) {
        let Some(station) = self.stations.get(index).cloned() else { return };
        self.play_station(station);
    }

    /// Plays any station: from the library, Discover or Search.
    fn play_station(&mut self, station: Station) {
        let index = self.stations.iter().position(|s| s.id == station.id);
        self.stop();
        self.media_left();
        let silent = self.args.test_run() && !self.args.flag("audible");
        let config = EngineConfig {
            silent,
            user_agent: USER_AGENT.to_string(),
            // Nothing touches the disk unless REC is on.
            recorder: RecorderConfig { mode: self.record_mode(), minimum_duration: self.min_secs(), maximum_duration: self.max_secs() },
            recording_dir: self.recording_dir(),
            track_dir: self.track_dir(),
            station_name: station.name.clone(),
            probe_playlists: station.is_local,
            start_seconds: None,
            fixed_buffer: false,
        };
        log(&format!("play {} silent={silent} record={}", station.name, self.player.armed));
        let (engine, events) = Engine::play(&station.stream_url, config);
        if let Some(ui) = self.ui.upgrade() {
            engine.set_volume(ui.get_volume());
            ui.set_kbps(station.bitrate.max(0));
            // Blank until the engine reports the stream's own format (Event::Format).
            ui.set_khz(0);
            ui.set_stereo(false);
            ui.set_mono(false);
            ui.set_station(station.name.clone().into());
            if let Some(i) = index {
                ui.set_selected(i as i32);
            }
        }
        engine.set_muted(self.args.flag("muted"));
        self.player.engine = Some((engine, events));
        self.player.station = index;
        self.player.current = Some(station.clone());
        self.player.started = None;
        self.player.stopped = None;
        self.player.title.clear();
        self.player.loading = true;
        self.player.playing = false;
        self.player.writing = false;
        self.player.state = "CONNECTING".into();
        self.settings["lastStation"] = json!(station.id);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_song("".into());
            ui.set_artist("".into());
        }
        self.want_cover(&station);
        self.show_now_playing_cover();
        self.update_marquee();
        self.refresh_list();
        self.refresh_found();
    }

    fn stop(&mut self) {
        if let Some((engine, _)) = self.player.engine.take() {
            engine.stop();
            self.player.stopped = Some(Instant::now());
        }
        // What was recording won't finish (the songs recorded stay, to be saved, until Driftwave quits).
        self.played_stream_stopped();
        self.media_stopped();
        self.player.playing = false;
        self.player.loading = false;
        self.player.writing = false;
        self.player.started = None;
        self.player.state = "STOPPED".into();
        self.update_marquee();
        self.refresh_list();
        self.refresh_found();
    }

    fn update_marquee(&mut self) {
        let station = self.player.current.as_ref().map(|s| s.name.clone());
        self.marquee = match (station, self.player.title.is_empty()) {
            (Some(s), false) => format!("{}  ***  {}", self.player.title, s),
            (Some(s), true) => format!("{s}  ***  {}", self.player.state),
            (None, _) if self.media.source == "library" => "DRIFTWAVE  ***  DOUBLE-CLICK A SONG TO PLAY".into(),
            (None, _) => "DRIFTWAVE  ***  DOUBLE-CLICK A STATION TO PLAY".into(),
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_marquee(self.marquee.clone().into());
        }
    }

    /// Classic's height at `width`: the player and visualizer (fixed, in units) and the list's remembered height.
    fn classic_height(&self, ui: &MainWindow, width: f32) -> f32 {
        let u = width / 275.0;
        let shaded = ui.get_shaded();
        let units = if shaded { 13.0 } else { 102.0 }
            + if ui.get_show_vis() && !shaded { 104.0 } else { 0.0 }
            + if ui.get_show_list() && !shaded { self.list_units } else { 0.0 };
        units * u
    }

    /// Classic's resize on macOS, from any edge or corner: the window's frame is the frame it had when pressed,
    /// changed by how far the pointer has gone since, read from the system (rim.rs). Each step stands alone, so the
    /// window can't run ahead of the pointer (adding up the travel past a grip that moves with the corner did, until
    /// the pointer was left outside the window), and once the button is up the drag ends even if the window never
    /// heard the release. Slint then still holds the grip pressed, which would turn every later mouse move into a
    /// resize and swallow clicks: it's let go.
    fn follow_grip(&mut self, ui: &MainWindow) {
        let Some(mut grip) = self.grip else { return };
        match driftwave_platform::system::pointer() {
            Some((at, true)) => {
                if let Some(actual) = window_frame(ui) {
                    grip.learn(actual);
                    self.grip = Some(grip);
                }
                let max = self.max_window_height(ui);
                let frame = rim::resized_frame(&grip, (at.0 - grip.from.0, at.1 - grip.from.1), classic_units(ui), max);
                if rim::differs(frame, grip.last) {
                    if let Some(g) = &mut self.grip {
                        g.last = frame;
                    }
                    self.frame_window(ui, frame);
                }
            }
            _ => {
                self.grip = None;
                if ui.get_grip_held() {
                    log("classic grip: released outside the window");
                    ui.window().dispatch_event(slint::platform::WindowEvent::PointerExited);
                }
            }
        }
    }

    /// Keeps the window's height right for the panels shown: the player and visualizer are fixed, the list takes
    /// what the person gave it (and keeps it while hidden). Never taller than the screen: a window whose bottom is
    /// out of reach can't be shrunk from there.
    fn fit_window(&mut self, ui: &MainWindow, panels_changed: bool) {
        let size = self.window_size(ui);
        let u = size.width / 275.0;
        // In units, so they hold for a size the clock has given the window and not yet applied.
        let units = classic_units(ui);
        let fixed = units.fixed * u;
        let want = match units.min_list {
            Some(min) => {
                let min_list = min * u;
                let want = if panels_changed {
                    fixed + self.list_units * u
                } else {
                    let list = size.height - fixed;
                    if list < min_list - 0.5 {
                        fixed + min_list
                    } else {
                        self.list_units = list / u;
                        size.height
                    }
                };
                match self.max_window_height(ui) {
                    Some(max) => want.min(max.max(fixed + min_list)),
                    None => want,
                }
            }
            None => fixed,
        };
        if (want - size.height).abs() > 0.5 {
            self.size_window(ui, size.width, want);
        }
    }

    /// The tallest Classic may be: the usable height of the screen it's on (on macOS, without the menu bar and the
    /// Dock; elsewhere most of the screen, leaving room for a taskbar), read at most once a second.
    fn max_window_height(&mut self, ui: &MainWindow) -> Option<f32> {
        if self.screen_read.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            self.screen_read = Some(Instant::now());
            self.screen_max = screen_area(ui).map(|area| area.3 as f32).or_else(|| {
                ui.window()
                    .with_winit_window(|w: &winit::window::Window| {
                        w.current_monitor().map(|m| m.size().to_logical::<f64>(m.scale_factor()).height as f32 * 0.92)
                    })
                    .flatten()
            });
        }
        self.screen_max
    }

    /// The window's size, or the size the clock has just given it and not yet applied.
    fn window_size(&self, ui: &MainWindow) -> slint::LogicalSize {
        match self.pending {
            Some(Reshape::Size(width, height)) => slint::LogicalSize::new(width, height),
            Some(Reshape::Frame((_, _, width, height))) => slint::LogicalSize::new(width as f32, height as f32),
            None => ui.window().size().to_logical(ui.window().scale_factor()),
        }
    }

    /// Resizes the window, except while the clock ticks: then the size waits for the clock's timer, which applies it
    /// once the app is no longer borrowed. The clock can run from the display's own callback, outside winit's event
    /// handling, and there a resize is handled on the spot: Slint passes on a mouse move it was holding (the grip's,
    /// mid-drag), and the grip's handler borrowing the app while the tick still held it was a panic inside an
    /// AppKit notification, which aborts the program.
    fn size_window(&mut self, ui: &MainWindow, width: f32, height: f32) {
        if self.in_tick {
            self.pending = Some(match self.pending {
                // A frame from the rim already waiting: keep its top where it is.
                Some(Reshape::Frame((x, y, _, h))) => Reshape::Frame((x, y + h - height as f64, width as f64, height as f64)),
                _ => Reshape::Size(width, height),
            });
        } else {
            ui.window().set_size(slint::LogicalSize::new(width, height));
        }
    }

    /// Moves and resizes the window in one step (macOS), on the same terms as `size_window`.
    fn frame_window(&mut self, ui: &MainWindow, frame: rim::Frame) {
        if self.in_tick {
            self.pending = Some(Reshape::Frame(frame));
        } else {
            apply_frame(ui, frame);
        }
    }

    /// One tick of the clock: engine events, the time, the marquee, the meters and the visualizers.
    fn tick(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let now = Instant::now();
        let dt = (now - self.last).as_secs_f32().min(0.25);
        self.last = now;
        self.frame += 1;
        let classic = ui.get_layout() == "classic";
        if classic {
            self.follow_grip(&ui);
            self.fit_window(&ui, false);
        }
        // macOS: Classic resizes from its grip, so the window isn't resizable by the system there. Otherwise its
        // corner resize zone, bigger than the edges, takes clicks on the close button 12 pt from the corner.
        // Checked every tick: Slint sets it again from the size limits whenever those change.
        if cfg!(target_os = "macos") {
            ui.window().with_winit_window(|w: &winit::window::Window| {
                if w.is_resizable() == classic {
                    w.set_resizable(!classic);
                }
            });
        }
        // Default follows the system's light or dark, checked every couple of seconds.
        if self.frame.is_multiple_of(48) {
            if let Some(dark) = ui.window().with_winit_window(|w: &winit::window::Window| w.theme().map(|t| t == winit::window::Theme::Dark)).flatten() {
                if dark != self.system_dark {
                    self.system_dark = dark;
                    if self.appearance == "system" {
                        let id = self.theme_id.clone();
                        self.apply_theme(id);
                    }
                }
            }
            ui.set_is_maximized(ui.window().with_winit_window(|w: &winit::window::Window| w.is_maximized()).unwrap_or(false));
        }
        // Engine events.
        let mut events = Vec::new();
        if let Some((_, rx)) = &self.player.engine {
            while let Ok(e) = rx.try_recv() {
                events.push(e);
            }
        }
        let mut marquee_changed = false;
        // A file's end or failure moves the queue on, once the events are read.
        let (mut file_ended, mut file_failed) = (false, false);
        for e in events {
            match e {
                Event::Ended => file_ended = true,
                Event::State(PlayState::Loading) => {
                    self.player.loading = true;
                    self.player.state = "BUFFERING".into();
                    marquee_changed = true;
                }
                Event::State(PlayState::Playing) => {
                    self.player.playing = true;
                    self.player.loading = false;
                    self.player.state = "PLAYING".into();
                    self.player.started.get_or_insert(now);
                    marquee_changed = true;
                    log("state playing");
                }
                Event::State(PlayState::Failed(why)) => {
                    self.player.playing = false;
                    self.player.loading = false;
                    self.player.state = "FAILED".into();
                    self.player.title = why;
                    self.player.stopped = Some(now);
                    marquee_changed = true;
                    file_failed = self.media.track.is_some();
                }
                Event::NowPlaying { title, .. } => {
                    log(&format!("now playing \"{title}\""));
                    let (song, artist) = split_title(&title);
                    ui.set_song(song.into());
                    ui.set_artist(artist.into());
                    self.heard(&title);
                    self.player.title = title;
                    marquee_changed = true;
                }
                Event::Recorder(RecorderEvent::Started { id, title, state, file }) => {
                    self.player.writing = state == RecordingState::Recording;
                    self.recorder_started(id, title, state, file);
                }
                Event::Recorder(RecorderEvent::Finished { id, state, .. }) => {
                    self.player.writing = false;
                    self.recorder_finished(id, state);
                }
                Event::Saved(p) => self.engine_saved(Ok(p)),
                Event::SaveFailed(e) => self.engine_saved(Err(e)),
                Event::Format(f) => {
                    // The stream's own format, as decoded (HE-AAC reports its full rate and its stereo).
                    if let Some(ui) = self.ui.upgrade() {
                        ui.set_khz((f.rate / 1000) as i32);
                        ui.set_stereo(f.channels >= 2);
                        ui.set_mono(f.channels == 1);
                        if let Some(k) = f.kbps {
                            ui.set_kbps(k as i32);
                        }
                    }
                }
                Event::Connected { .. } | Event::Info(_) => {}
            }
        }
        if marquee_changed {
            self.update_marquee();
        }
        if file_ended {
            self.media_ended();
        } else if file_failed {
            self.media_failed();
        }
        self.tick_media(&ui, now);
        // Time: listening time (for a file, the place in it), or the clock.
        if ui.get_clock_mode() {
            use chrono::Timelike;
            let local = chrono::Local::now();
            ui.set_minutes(local.hour() as i32);
            ui.set_seconds(local.minute() as i32);
        } else {
            let t = match self.media_position() {
                Some(at) => at as u64,
                None => self.player.started.map(|s| (now - s).as_secs()).unwrap_or(0),
            };
            ui.set_minutes(((t / 60) % 100) as i32);
            ui.set_seconds((t % 60) as i32);
        }
        ui.set_playing(self.player.playing);
        ui.set_loading(self.player.loading);
        ui.set_status(self.player.state.clone().into());
        ui.set_record_armed(self.player.armed);
        ui.set_recording(self.player.writing && self.player.playing);

        // The Full layout: the theme's scene (painted when needed; what moves only while in front).
        // Closed to the menu bar (hidden): nothing to draw at all.
        let shown = ui.window().is_visible() && !ui.window().is_minimized();
        self.note_shown(shown);
        if !classic && shown {
            let focused = !self.args.flag("inactive")
                && (self.args.flag("alwaysActive") || ui.window().with_winit_window(|w: &winit::window::Window| w.has_focus()).unwrap_or(true));
            self.tick_look(&ui, now, dt, focused);
            self.tick_decor(&ui, dt, focused);
            self.tick_eggs(&ui);
        } else if classic {
            // (Hidden in Full: the scene just waits, so it's there the moment the window shows again.)
            self.park_look(&ui);
        }
        if classic && shown {
            self.tick_classic_look(&ui, now);
        }
        // Minimised, shaded or in the Full layout: nothing else moves but the clock.
        if !shown || ui.get_shaded() || !classic {
            return;
        }
        // Behind other windows the moving parts keep going, at half the rate.
        let focused = !self.args.flag("inactive")
            && (self.args.flag("alwaysActive") || ui.window().with_winit_window(|w: &winit::window::Window| w.has_focus()).unwrap_or(true));
        ui.set_active(focused);
        let step = if focused { 1 } else { 2 };
        // Stopped: once the picture has faded to rest (2 s), stop drawing it.
        let settled = !self.player.playing && self.player.stopped.is_none_or(|s| now - s > Duration::from_secs(2));
        self.marquee_dt += dt;
        self.mini_dt += dt;
        let big_on = ui.get_show_vis();
        let big_tick = big_on && self.frame.is_multiple_of(step);
        let small_tick = self.frame.is_multiple_of(if big_on { 2 * step } else { step });

        // The marquee: a steady pace, wrapping seamlessly (resting once stopped).
        if self.frame.is_multiple_of(2 * step) && !settled {
            let u = ui.get_u();
            let span = ui.get_marquee_width() + 24.0 * u;
            if span > 24.0 * u + 1.0 {
                ui.set_marquee_offset((ui.get_marquee_offset() + 16.0 * u * self.marquee_dt) % span);
            }
            self.marquee_dt = 0.0;
            // The buffer gauge eases towards the engine's figure.
            // Full at twice the cushion playing waits for (it grows after dropouts), and never less than 12 s.
            let target = self.player.engine.as_ref().map(|(e, _)| (e.buffered_seconds() / (2.0 * e.buffer_target()).max(12.0)).clamp(0.0, 1.0) as f32).unwrap_or(0.0);
            let shown = ui.get_buffer();
            let next = shown + (target - shown) * driftwave_vis::analysis::ease(dt * 2.0, 0.3);
            if (next - shown).abs() > 0.004 {
                ui.set_buffer(next);
            }
        }
        if settled || !(small_tick || big_tick) {
            return;
        }
        // Real audio for the visualizers: what's playing, before volume and mute.
        let (samples, channels, rate) = match &self.player.engine {
            Some((engine, _)) if self.player.playing => engine.scope(2048),
            _ => (vec![0.0; 4096], 2, 44100),
        };
        let scale = ui.window().scale_factor();
        let t = (now - self.started).as_secs_f64();
        let t0 = Instant::now();
        let mut handover = 0.0;
        if small_tick {
            let (w, h) = ((ui.get_mini_width() * scale) as usize, (ui.get_mini_height() * scale) as usize);
            self.mini.track(w, h, scale, now);
            let (dw, dh) = self.mini.host.size();
            let px = self.mini.host.frame(&samples, channels, rate, t, self.mini_dt);
            let h0 = Instant::now();
            ui.set_vis_mini(vis_image(px, dw, dh, self.vis_tint.as_deref()));
            handover += (Instant::now() - h0).as_secs_f64();
            self.mini_dt = 0.0;
        }
        let t1 = Instant::now();
        if big_tick {
            let (w, h) = ((ui.get_big_width() * scale) as usize, (ui.get_big_height() * scale) as usize);
            self.big.track(w, h, scale, now);
            let (dw, dh) = self.big.host.size();
            let b0 = Instant::now();
            let px = self.big.host.frame(&samples, channels, rate, t, dt * step as f32);
            let h0 = Instant::now();
            self.big_ms += ((h0 - b0).as_secs_f64() * 1000.0 - self.big_ms) * 0.05;
            ui.set_vis_big(vis_image(px, dw, dh, self.vis_tint.as_deref()));
            handover += (Instant::now() - h0).as_secs_f64();
        }
        let t2 = Instant::now();
        // Adaptive quality, checked every couple of seconds: keep the big visualizer near a millisecond a frame. Not
        // in the first seconds (starting up is slow for everything), and the budget comes back as soon as the larger
        // picture would fit in the millisecond again (its cost follows its pixels).
        if big_tick && self.frame.is_multiple_of(48) && self.started.elapsed() > Duration::from_secs(5) {
            let budget = if self.big_ms > 1.25 && self.budget > 12_000 {
                (self.budget as f64 * 0.75) as usize
            } else if self.big_ms * 1.25 < 1.0 && self.budget < driftwave_vis::host::PIXEL_BUDGET {
                ((self.budget as f64 * 1.25) as usize).min(driftwave_vis::host::PIXEL_BUDGET)
            } else {
                self.budget
            };
            if budget != self.budget {
                log(&format!("visualizer budget {} -> {budget} pixels ({:.2} ms a frame)", self.budget, self.big_ms));
                self.budget = budget;
                self.big.host.set_budget(budget);
            }
        }
        self.profile[0] += (t1 - t0).as_secs_f64();
        self.profile[1] += (t2 - t1).as_secs_f64();
        self.profile[2] += handover;
        self.ticks += 1;
        if self.ticks == 120 {
            let ms = |v: f64| v * 1000.0 / 120.0;
            log(&format!(
                "tick ms: mini {:.2} ({}x{}), big {:.2} ({}x{}), handover {:.2}; {:.1} drawing ticks a second; budget {}",
                ms(self.profile[0]),
                self.mini.host.size().0,
                self.mini.host.size().1,
                ms(self.profile[1]),
                self.big.host.size().0,
                self.big.host.size().1,
                ms(self.profile[2]),
                120.0 / (now - self.profile_since).as_secs_f64().max(1e-3),
                self.budget
            ));
            self.profile = [0.0; 4];
            self.profile_since = now;
            self.ticks = 0;
        }
    }

    fn cycle_vis(&mut self, step: i32) {
        let n = self.vis_ids.len() as i32;
        let cur = self.vis_ids.iter().position(|&v| v == self.big.host.id()).unwrap_or(0) as i32;
        let next = self.vis_ids[((cur + step).rem_euclid(n)) as usize];
        self.big.host.set_visualizer(next);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_vis_name(visualizers::by_id(next).map(|v| v.name()).unwrap_or("").into());
        }
        log(&format!("visualizer {next}"));
    }
}

/// Classic's panels and its list's minimum in units (a 275th of the width), from the layout as it is now.
fn classic_units(ui: &MainWindow) -> rim::Units {
    let u = (ui.window().size().to_logical(ui.window().scale_factor()).width / 275.0).max(0.01);
    let list = ui.get_show_list() && !ui.get_shaded();
    rim::Units { fixed: ui.get_fixed_h() / u, min_list: list.then(|| ui.get_min_list_h() / u) }
}

/// The window's content view on macOS, for the frame helpers in `driftwave_platform::system`.
fn ns_view(ui: &MainWindow) -> Option<*mut std::ffi::c_void> {
    ui.window()
        .with_winit_window(|w: &winit::window::Window| {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            match w.window_handle().ok()?.as_raw() {
                RawWindowHandle::AppKit(h) => Some(h.ns_view.as_ptr()),
                _ => None,
            }
        })
        .flatten()
}

fn apply_frame(ui: &MainWindow, frame: rim::Frame) {
    if let Some(view) = ns_view(ui) {
        // SAFETY: the content view of our own live window, on the main thread (Slint's callbacks and timers run there).
        unsafe { driftwave_platform::system::set_window_frame(view, frame) };
    }
}

/// The window's frame on macOS (rim.rs's space).
fn window_frame(ui: &MainWindow) -> Option<rim::Frame> {
    // SAFETY: as in `apply_frame`.
    ns_view(ui).and_then(|view| unsafe { driftwave_platform::system::window_frame(view) })
}

/// The part of the window's screen that windows may use, on macOS (rim.rs's space).
fn screen_area(ui: &MainWindow) -> Option<rim::Frame> {
    // SAFETY: as in `apply_frame`.
    ns_view(ui).and_then(|view| unsafe { driftwave_platform::system::screen_area(view) })
}

/// The large size: half as big again, or as much as fits on the screen.
fn large_width(ui: &MainWindow, fixed_units: f32) -> f32 {
    let screen = ui
        .window()
        .with_winit_window(|w: &winit::window::Window| {
            w.current_monitor().map(|m| {
                let size = m.size().to_logical::<f64>(m.scale_factor());
                (size.width as f32, size.height as f32)
            })
        })
        .flatten();
    let want = DEFAULT_WIDTH * 1.5;
    match screen {
        // The whole stack (player, visualizer, a list) within 88% of the screen's height.
        Some((w, h)) => want.min(h * 0.88 / (fixed_units + DEFAULT_LIST_UNITS) * 275.0).min(w * 0.9).max(DEFAULT_WIDTH),
        None => want,
    }
}

/// The colour logo, small, for tray icons that aren't templates (Windows, Linux).
fn tray_icon() -> (Vec<u8>, u32, u32) {
    let png = include_bytes!("../../../assets/icons/driftwave.png");
    match image::load_from_memory(png) {
        Ok(img) => {
            let img = image::imageops::resize(&img.to_rgba8(), 32, 32, image::imageops::FilterType::Lanczos3);
            (img.into_raw(), 32, 32)
        }
        Err(_) => (vec![255; 32 * 32 * 4], 32, 32),
    }
}

fn save_bmp(path: &str, buf: &SharedPixelBuffer<slint::Rgba8Pixel>) -> std::io::Result<()> {
    let (w, h) = (buf.width() as usize, buf.height() as usize);
    let mut out = Vec::with_capacity(54 + w * h * 4);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + w * h * 4) as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(-(h as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for p in buf.as_slice() {
        out.extend_from_slice(&[p.b, p.g, p.r, 255]);
    }
    std::fs::write(path, out)
}

/// Windows debug builds: a GUI-subsystem exe gets no console, so when one is started from a terminal its logs would go
/// nowhere. Borrow the terminal it was started from, if any. Opened from Explorer there is none and nothing appears.
/// Handles that are already set (stderr redirected to a file by the test scripts) are left as they are.
#[cfg(all(windows, debug_assertions))]
fn attach_parent_console() {
    use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn main() -> Result<(), slint::PlatformError> {
    #[cfg(all(windows, debug_assertions))]
    attach_parent_console();
    // The software renderer: measured at under half the CPU of the GPU one for this window (it redraws only what
    // changed) and 40 MB instead of 100. SLINT_BACKEND still overrides it.
    if std::env::var_os("SLINT_BACKEND").is_none() {
        let _ = slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into()).select();
    }
    // Install.ps1 and uninstall.ps1: make the Start-menu shortcut (with the app id), or forget the app.
    #[cfg(windows)]
    {
        let raw: Vec<String> = std::env::args().collect();
        if let Some(i) = raw.iter().position(|a| a == "--create-shortcut") {
            let (Some(lnk), Ok(exe)) = (raw.get(i + 1), std::env::current_exe()) else { std::process::exit(2) };
            let icon = exe.parent().map(|d| d.join("driftwave.ico")).filter(|p| p.exists());
            match driftwave_platform::winapp::create_shortcut(Path::new(lnk), &exe, icon.as_deref()) {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("couldn't make the shortcut: {e}");
                    std::process::exit(1);
                }
            }
        }
        if raw.iter().any(|a| a == "--unregister") {
            std::process::exit(0);
        }
    }
    let args = Args::parse();
    let test = args.test_run();
    #[cfg(windows)]
    if !test && driftwave_platform::winapp::installed() {
        driftwave_platform::winapp::set_app_id();
    }
    let folder = if test { "DriftwaveRustTestRun" } else { "DriftwaveRust" };
    // One copy per data folder: opening Driftwave again (or `driftwave --quit`) is handed to the copy that's
    // running. Test runs skip this so they can run side by side.
    let listener = if test {
        None
    } else {
        match integration::claim(folder) {
            Some(l) => Some(l),
            None => {
                log(&format!("another copy is running; handed it \"{}\"", integration::message_from_args()));
                return Ok(());
            }
        }
    };
    let paths = AppPaths::for_app(folder);
    let _ = std::fs::create_dir_all(&paths.support);
    log(&format!("launch testRun={test} folder={}", paths.support.display()));
    let settings: Value = if test {
        // Test runs start from nothing, plus the settings their flags give (scripts/recording-test; -fullWidth and
        // -fullHeight size the Full window).
        let mut s = json!({});
        for k in ["recordingMode", "trackDirectory"] {
            if let Some(v) = args.get(k) {
                s[k] = json!(v);
            }
        }
        for k in ["recordingMinimumDuration", "recordingMaximumDuration", "pastTracksCount", "fullWidth", "fullHeight"] {
            if let Some(v) = args.num(k) {
                s[k] = json!(v as i64);
            }
        }
        if args.flag("quitOnClose") {
            s["quitOnClose"] = json!(true);
        }
        s
    } else {
        let mine = paths.support.join("settings.json");
        match std::fs::read(&mine) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|_| json!({})),
            // The first launch: the C# Driftwave's settings, themes and background, if it was used here (on the
            // Mac, the Swift Shortwave's settings).
            Err(_) => match migrate::from_csharp(&paths).or_else(migrate::from_swift) {
                Some(s) => {
                    let _ = std::fs::write(&mine, serde_json::to_vec_pretty(&s).unwrap_or_default());
                    s
                }
                None => json!({}),
            },
        }
    };

    // Stations: a test run's from -library (read only) or a single -playURL; otherwise our own list, first copied
    // from the Driftwave app's (read, never written).
    let mut stations = if let Some(lib) = args.get("library") {
        library_file::load(Path::new(lib))
    } else if test {
        Vec::new()
    } else {
        if !paths.library().exists() {
            if let Some(theirs) = migrate::their_library() {
                let _ = std::fs::create_dir_all(&paths.support);
                let _ = std::fs::copy(&theirs, paths.library());
                log(&format!("copied the station list from {}", theirs.display()));
            }
        }
        library_file::load(&paths.library())
    };
    if let Some(url) = args.get("playURL") {
        stations.insert(0, Station::new("test-url", "Test Stream", url));
    }
    // Your own music (media.rs): a test run starts with none, and keeps what it's given in memory.
    let media = media::MediaState::new(
        if test { Default::default() } else { driftwave_core::media::MediaLibrary::load(&paths.media()) },
        settings.get("source").and_then(Value::as_str).filter(|_| !test).unwrap_or("radio").to_string(),
        settings.get("mediaList").and_then(Value::as_str).filter(|p| !p.is_empty() && !test).map(PathBuf::from),
    );

    let ui = MainWindow::new()?;
    let vis_ids: Vec<&'static str> = visualizers::all().iter().map(|v| v.id()).collect();
    let vis_id = args.get("vis").map(String::from).or_else(|| settings.get("visualizer").and_then(|v| v.as_str()).map(String::from)).unwrap_or_else(|| "liquid".into());
    let mut themes = built_in_themes();
    // Your own themes (a test run starts with none: its copies are kept in memory).
    if !test {
        themes.extend(load_folder(&paths.themes(), false));
    }
    let list_units = settings.get("listUnits").and_then(Value::as_f64).map(|v| v as f32).unwrap_or(DEFAULT_LIST_UNITS).max(62.0);
    let cache_dir = paths.favicons();
    let sorting_raw = settings.get("sorting").and_then(Value::as_str).map(String::from);
    // Test runs: -appearance light|dark|system.
    let appearance = args.get("appearance").map(String::from).unwrap_or_else(|| settings.get("appearance").and_then(Value::as_str).unwrap_or("system").to_string());
    let full_size = (
        settings.get("fullWidth").and_then(Value::as_f64).map(|v| v as f32).unwrap_or(FULL_SIZE.0).max(760.0),
        settings.get("fullHeight").and_then(Value::as_f64).map(|v| v as f32).unwrap_or(FULL_SIZE.1).max(520.0),
    );
    let app = Rc::new(RefCell::new(App {
        ui: ui.as_weak(),
        mini: Slot { host: VisHost::with_budget("peak-meter", 120, 22, 1.0, 12_000), pending: None, scale: 1.0 },
        big: Slot { host: VisHost::new(&vis_id, 394, 125, 1.0), pending: None, scale: 1.0 },
        args,
        paths,
        settings,
        stations,
        themes,
        player: Player {
            engine: None,
            current: None,
            station: None,
            started: None,
            stopped: None,
            title: String::new(),
            state: "STOPPED".into(),
            playing: false,
            loading: false,
            armed: false,
            writing: false,
        },
        vis_ids,
        last: Instant::now(),
        started: Instant::now(),
        marquee: String::new(),
        marquee_dt: 0.0,
        mini_dt: 0.0,
        list_units,
        grip: None,
        in_tick: false,
        pending: None,
        screen_max: None,
        screen_read: None,
        media,
        profile: [0.0; 4],
        profile_since: Instant::now(),
        big_ms: 0.0,
        budget: driftwave_vis::host::PIXEL_BUDGET,
        ticks: 0,
        frame: 0,
        covers: covers::Covers::new(cache_dir, |key, picture| {
            let _ = slint::invoke_from_event_loop(move || {
                APP.with(|a| {
                    if let Some(app) = a.borrow().as_ref().and_then(|w| w.upgrade()) {
                        app.borrow_mut().cover_arrived(key, picture);
                    }
                });
            });
        }),
        find: finding::Finding::default(),
        played: played::Tracks::default(),
        menu_card: None,
        vis_tint: None,
        updates: update::Updates::default(),
        look: look::Look::default(),
        decor: decor::Decor::default(),
        eggs: eggs::Eggs::default(),
        bg: None,
        bg_state: bg::State::default(),
        cards: Rc::new(VecModel::default()),
        tracks: Rc::new(VecModel::default()),
        sorting: StationSorting::from_raw_value(sorting_raw.as_deref().unwrap_or("name")).unwrap_or(StationSorting::ALL[0]),
        full_size,
        appearance,
        theme_id: None,
        system_dark: true,
    }));
    {
        // Scenes move unless asked to hold still (-still, or "sceneMotion": false).
        let still = {
            let mut a = app.borrow_mut();
            let still = a.args.flag("still") || a.settings.get("sceneMotion").and_then(Value::as_bool) == Some(false);
            a.look.still = still;
            still
        };
        ui.global::<Scenery>().set_motion_on(!still);
        let w = app.clone();
        ui.global::<Scenery>().on_motion_chosen(move |on| w.borrow_mut().choose_motion(on));
        // Your own background.
        let b = ui.global::<Bg>();
        let w = app.clone();
        b.on_choose_file(move || w.borrow_mut().choose_background());
        let w = app.clone();
        b.on_remove(move || w.borrow_mut().remove_background());
        let w = app.clone();
        b.on_dim_changed(move |d| w.borrow_mut().set_background_dim(d));
        let w = app.clone();
        b.on_open_search(move || w.borrow_mut().open_giphy());
        let w = app.clone();
        b.on_search(move |q| w.borrow_mut().giphy_search(&q));
        let w = app.clone();
        b.on_pick(move |i| w.borrow_mut().giphy_pick(i as usize));
        let w = app.clone();
        b.on_key_changed(move |k| w.borrow_mut().set_giphy_key(&k));
        b.set_builtin_key(option_env!("DRIFTWAVE_GIPHY_KEY").is_some_and(|k| !k.is_empty()));
        {
            let mut a = app.borrow_mut();
            let key = a.settings.get("giphyKey").and_then(Value::as_str).unwrap_or("").to_string();
            b.set_key(key.into());
            // Test runs: -background <file> imports a picture or GIF (into the test folder) and uses it.
            match a.args.get("background").map(std::path::PathBuf::from) {
                Some(file) => a.use_background_file(file),
                None => a.load_background(),
            }
        }
        let w = app.clone();
        let weak = ui.as_weak();
        ui.window().on_winit_window_event(move |window, event| {
            match event {
                winit::event::WindowEvent::CursorMoved { position, .. } => {
                    let p = position.to_logical::<f32>(window.scale_factor() as f64);
                    if let Ok(mut a) = w.try_borrow_mut() {
                        a.look.pointer = Some((p.x, p.y));
                        a.egg_input();
                    }
                }
                // Easter eggs: keys anywhere, clicks on scene items (the UI still gets both).
                winit::event::WindowEvent::KeyboardInput { event, .. } if event.state == winit::event::ElementState::Pressed && !event.repeat => {
                    let full = weak.upgrade().is_some_and(|u| u.get_layout() == "full");
                    let typing = weak.upgrade().is_some_and(|u| u.global::<Dir>().get_typing());
                    if let (true, Ok(mut a)) = (full, w.try_borrow_mut()) {
                        a.egg_key(&event.logical_key, typing);
                    }
                }
                // Classic: right-click anywhere for its menu (opened just after this event: it runs its own loop).
                winit::event::WindowEvent::MouseInput { state: winit::event::ElementState::Pressed, button: winit::event::MouseButton::Right, .. } => {
                    let layout = weak.upgrade().map(|u| u.get_layout().to_string()).unwrap_or_default();
                    let app = w.clone();
                    if layout == "classic" {
                        let at = w.try_borrow().ok().and_then(|a| a.look.pointer);
                        slint::Timer::single_shot(Duration::from_millis(1), move || classic_menu::open(&app, at));
                    } else {
                        // The Full layout: a station card under the pointer tells the menu which (it hears the
                        // click before this timer runs).
                        slint::Timer::single_shot(Duration::from_millis(1), move || full_menu::open(&app));
                    }
                }
                winit::event::WindowEvent::MouseInput { state: winit::event::ElementState::Pressed, button: winit::event::MouseButton::Left, .. } => {
                    let full = weak.upgrade().is_some_and(|u| u.get_layout() == "full");
                    if let (true, Ok(mut a)) = (full, w.try_borrow_mut()) {
                        if let Some(at) = a.look.pointer {
                            a.egg_click(at);
                        }
                    }
                }
                winit::event::WindowEvent::CursorLeft { .. } => {
                    if let Ok(mut a) = w.try_borrow_mut() {
                        a.look.pointer = None;
                    }
                }
                // Songs, folders and playlists dragged in (media.rs): one event a file.
                winit::event::WindowEvent::HoveredFile(_) => {
                    if let Ok(mut a) = w.try_borrow_mut() {
                        a.media_hover(true);
                    }
                }
                winit::event::WindowEvent::HoveredFileCancelled => {
                    if let Ok(mut a) = w.try_borrow_mut() {
                        a.media_hover(false);
                    }
                }
                winit::event::WindowEvent::DroppedFile(path) => {
                    if let Ok(mut a) = w.try_borrow_mut() {
                        a.media_dropped(path.clone());
                    }
                }
                _ => {}
            }
            slint::winit_030::EventResult::Propagate
        });
    }
    APP.with(|a| *a.borrow_mut() = Some(Rc::downgrade(&app)));
    media::wire(&app, &ui);
    app.borrow_mut().media_begin();
    ui.set_cards(ModelRc::from(app.borrow().cards.clone()));
    ui.set_tracks(ModelRc::from(app.borrow().tracks.clone()));
    // Temporary recordings left by a copy that didn't quit cleanly (only one copy runs per data folder).
    if !test {
        let _ = std::fs::remove_dir_all(app.borrow().paths.recording());
    }

    {
        let mut a = app.borrow_mut();
        let s = a.settings.clone();
        ui.set_shaded(a.args.flag("shade") || s.get("shaded").and_then(Value::as_bool).unwrap_or(false));
        ui.set_show_vis(!a.args.flag("noVis") && s.get("showVisualizer").and_then(Value::as_bool).unwrap_or(true));
        ui.set_show_list(!a.args.flag("noList") && s.get("showList").and_then(Value::as_bool).unwrap_or(true));
        ui.set_volume(s.get("volume").and_then(Value::as_f64).unwrap_or(0.8) as f32);
        ui.set_vis_name(visualizers::by_id(a.big.host.id()).map(|v| v.name()).unwrap_or("").into());
        ui.set_version(env!("CARGO_PKG_VERSION").into());
        a.player.armed = a.record_armed_setting();
        a.show_prefs();
        a.show_updates();
        a.show_classic_text();
        let width = if let Some(w) = a.args.num("width") {
            w as f32
        } else if a.args.flag("double") {
            large_width(&ui, 206.0)
        } else {
            s.get("width").and_then(Value::as_f64).map(|v| v as f32).unwrap_or(DEFAULT_WIDTH).clamp(220.0, 1100.0)
        };
        ui.set_show_player(s.get("showPlayer").and_then(Value::as_bool).unwrap_or(true));
        let layout = a.args.get("layout").map(String::from).or_else(|| s.get("layout").and_then(Value::as_str).map(String::from)).unwrap_or_else(|| "full".into());
        if let Some(page) = a.args.get("page") {
            ui.set_page(page.into());
        }
        if layout == "classic" {
            ui.set_layout("classic".into());
            // The height follows from the width and the panels (fit_window): start with the width only.
            ui.window().set_size(slint::LogicalSize::new(width, 300.0));
        } else {
            ui.set_layout("full".into());
            ui.window().set_size(slint::LogicalSize::new(a.full_size.0, a.full_size.1));
        }
    }
    let theme_id = {
        let a = app.borrow();
        a.args.get("theme").map(String::from).or_else(|| a.setting_str("theme"))
    };
    app.borrow_mut().apply_theme(theme_id.filter(|t| t != "default"));
    app.borrow_mut().resort();
    app.borrow_mut().want_covers();
    app.borrow_mut().update_marquee();
    if ui.get_layout() == "classic" {
        app.borrow_mut().fit_window(&ui, true);
    }

    // Callbacks.
    let weak = ui.as_weak();
    ui.on_drag(move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().with_winit_window(|w: &winit::window::Window| {
                let _ = w.drag_window();
            });
        }
    });
    let (a, weak) = (app.clone(), ui.as_weak());
    ui.on_resize_by(move |dx, dy| {
        if let Some(ui) = weak.upgrade() {
            // A move handed over in the middle of a resize can find the app busy: the clock follows the grip anyway.
            let Ok(mut app) = a.try_borrow_mut() else { return };
            if app.grip.is_some() {
                app.follow_grip(&ui);
                return;
            }
            drop(app);
            // Where the system can't say where the pointer is: by the mouse's travel past the grip.
            let size = ui.window().size().to_logical(ui.window().scale_factor());
            // Width scales the whole window (220–1100 as in the .slint); height goes to the list, and the
            // tick's fit_window keeps it within what the panels need.
            let width = (size.width + dx).clamp(220.0, 1100.0);
            let height = (size.height + dy).max(1.0);
            if (width - size.width).abs() >= 0.5 || (height - size.height).abs() >= 0.5 {
                ui.window().set_size(slint::LogicalSize::new(width, height));
            }
        }
    });
    let a = app.clone();
    ui.on_panels_changed(move || {
        let mut app = a.borrow_mut();
        if let Some(ui) = app.ui.upgrade() {
            app.fit_window(&ui, true);
        }
    });
    let weak = ui.as_weak();
    ui.on_minimize(move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().set_minimized(true);
        }
    });
    // Closing the window (its close button, or Alt+F4): into the menu bar / notification area when there is one and
    // Settings' "Quit when closed" is off, else quit.
    let tray_up = Rc::new(std::cell::Cell::new(false));
    let (a, weak, up) = (app.clone(), ui.as_weak(), tray_up.clone());
    ui.on_quit(move || {
        if let Some(ui) = weak.upgrade() {
            played::close_window(&a, &ui, up.get());
        }
    });
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        if let Some(ui) = weak.upgrade() {
            ui.invoke_quit();
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
    let a = app.clone();
    ui.on_play(move || {
        let mut app = a.borrow_mut();
        if app.media_transport() {
            app.media_play();
            return;
        }
        if app.player.engine.is_some() {
            return;
        }
        let selected = app.ui.upgrade().map(|u| u.get_selected()).and_then(|i| usize::try_from(i).ok()).and_then(|i| app.stations.get(i).cloned());
        // The station last played (a file from the library isn't one, though it stands in as one while it plays).
        let last = app.player.current.clone().filter(|s| !s.id.starts_with("file:"));
        let pick = selected.or(last).or_else(|| app.stations.first().cloned());
        if let Some(s) = pick {
            app.play_station(s);
        }
    });
    let a = app.clone();
    ui.on_pause(move || {
        let mut app = a.borrow_mut();
        // A file pauses where it is. Live radio stops; play picks it up live again.
        if app.player.engine.is_some() && app.media.track.is_some() {
            app.media_toggle_pause();
        } else {
            app.stop();
        }
    });
    let a = app.clone();
    ui.on_stop(move || a.borrow_mut().stop());
    let a = app.clone();
    ui.on_next(move || {
        let mut app = a.borrow_mut();
        if app.media_transport() {
            app.media_step(1);
            return;
        }
        let n = app.stations.len();
        if n > 0 {
            let i = app.player.station.map(|i| (i + 1) % n).unwrap_or(0);
            app.play(i);
        }
    });
    let a = app.clone();
    ui.on_prev(move || {
        let mut app = a.borrow_mut();
        if app.media_transport() {
            app.media_step(-1);
            return;
        }
        let n = app.stations.len();
        if n > 0 {
            let i = app.player.station.map(|i| (i + n - 1) % n).unwrap_or(0);
            app.play(i);
        }
    });
    let a = app.clone();
    ui.on_play_station(move |i| a.borrow_mut().play(i as usize));
    let a = app.clone();
    ui.on_volume_changed(move |v| {
        if let Some((engine, _)) = &a.borrow().player.engine {
            engine.set_volume(v);
        }
    });
    let a = app.clone();
    ui.on_toggle_record(move || a.borrow_mut().toggle_record());
    // Settings: playback and recording; Played Tracks' Save.
    {
        let p = ui.global::<Prefs>();
        let a = app.clone();
        p.on_background_changed(move |on| a.borrow_mut().set_pref("backgroundPlayback", json!(on)));
        let a = app.clone();
        p.on_quit_on_close_changed(move |on| a.borrow_mut().set_pref("quitOnClose", json!(on)));
        let a = app.clone();
        p.on_keep_changed(move |n| a.borrow_mut().set_keep(n));
        let a = app.clone();
        p.on_record_mode_chosen(move |m| a.borrow_mut().choose_record_mode(&m));
        let a = app.clone();
        p.on_choose_folder(move || a.borrow_mut().choose_track_folder());
        let a = app.clone();
        p.on_open_folder(move || a.borrow().open_track_folder());
        let a = app.clone();
        p.on_min_changed(move |v| a.borrow_mut().set_pref("recordingMinimumDuration", json!(v.clamp(0, 600))));
        let a = app.clone();
        p.on_max_changed(move |v| a.borrow_mut().set_pref("recordingMaximumDuration", json!(v.clamp(60, 7200))));
        let a = app.clone();
        p.on_save_track(move |i| a.borrow_mut().save_played(i));
    }
    let weak = ui.as_weak();
    ui.on_toggle_clock(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_clock_mode(!ui.get_clock_mode());
        }
    });
    let a = app.clone();
    ui.on_next_vis(move || a.borrow_mut().cycle_vis(1));
    let a = app.clone();
    ui.on_prev_vis(move || a.borrow_mut().cycle_vis(-1));
    let weak = ui.as_weak();
    ui.on_toggle_on_top(move || {
        if let Some(ui) = weak.upgrade() {
            let on = !ui.get_on_top();
            ui.set_on_top(on);
            ui.window().with_winit_window(|w: &winit::window::Window| {
                w.set_window_level(if on { winit::window::WindowLevel::AlwaysOnTop } else { winit::window::WindowLevel::Normal });
            });
        }
    });
    let a = app.clone();
    ui.on_toggle_double(move || {
        let mut app = a.borrow_mut();
        if let Some(ui) = app.ui.upgrade() {
            let size = ui.window().size().to_logical(ui.window().scale_factor());
            let width = if size.width > DEFAULT_WIDTH * 1.2 { DEFAULT_WIDTH } else { large_width(&ui, 206.0) };
            ui.window().set_size(slint::LogicalSize::new(width, size.height * width / size.width));
            app.fit_window(&ui, true);
        }
    });
    {
        let dir = ui.global::<Dir>();
        let a = app.clone();
        dir.on_discover_mode_chosen(move |m| {
            let mut app = a.borrow_mut();
            app.find.mode = m.to_string();
            if let Some(ui) = app.ui.upgrade() {
                ui.global::<Dir>().set_discover_mode(m);
            }
            app.discover();
        });
        let a = app.clone();
        dir.on_country_chosen(move |i| a.borrow_mut().country_chosen(i));
        let a = app.clone();
        dir.on_discover_refresh(move || a.borrow_mut().discover());
        let a = app.clone();
        dir.on_search(move |t| a.borrow_mut().search(&t));
        let a = app.clone();
        dir.on_filter_chosen(move |kind, i| a.borrow_mut().filter_chosen(&kind, i));
        let a = app.clone();
        dir.on_open(move |source, i| a.borrow_mut().open_details(&source, i));
        let a = app.clone();
        dir.on_card_menu(move |source, i| a.borrow_mut().menu_card = Some((source.to_string(), i)));
        let a = app.clone();
        dir.on_play_now(move |source, i| {
            let mut app = a.borrow_mut();
            let list = if source == "discover" { &app.find.discover } else { &app.find.results };
            if let Some(s) = usize::try_from(i).ok().and_then(|i| list.get(i)).cloned() {
                let playing = app.player.engine.is_some() && app.player.current.as_ref().is_some_and(|c| c.id == s.id);
                if playing {
                    app.stop();
                } else {
                    app.play_station(s);
                }
            }
        });
        let a = app.clone();
        dir.on_details_play(move || a.borrow_mut().details_play());
        let a = app.clone();
        dir.on_details_library(move || a.borrow_mut().details_library());
        let a = app.clone();
        dir.on_details_homepage(move || {
            if let Some(h) = a.borrow().find.details.as_ref().and_then(|d| d.homepage.clone()) {
                finding::open_url(&h);
            }
        });
        let a = app.clone();
        dir.on_details_close(move || {
            let mut app = a.borrow_mut();
            app.find.details = None;
            app.show_details();
        });
        let a = app.clone();
        dir.on_add_local(move |name, url| a.borrow_mut().add_local(&name, &url));
        let a = app.clone();
        dir.on_choose_cover(move || a.borrow_mut().choose_cover());
        let a = app.clone();
        dir.on_import_stations(move || a.borrow_mut().import_stations());
        let a = app.clone();
        dir.on_export_stations(move || a.borrow_mut().export_stations());
        let a = app.clone();
        dir.on_dismiss(move || a.borrow().message(""));
    }
    app.borrow_mut().start_finding();
    // Test runs: -search <text> runs a search on the Search page; -details <n> opens a library station's details.
    let (search, details) = {
        let a = app.borrow();
        (a.args.get("search").map(String::from), a.args.num("details"))
    };
    if let Some(q) = search {
        ui.set_page("search".into());
        app.borrow_mut().search(&q);
    }
    if let Some(n) = details {
        app.borrow_mut().open_details("library", n as i32);
    }
    let a = app.clone();
    ui.on_to_classic(move || a.borrow_mut().set_layout("classic"));
    let a = app.clone();
    ui.on_to_full(move || a.borrow_mut().set_layout("full"));
    // Classic's menu buttons open its right-click menu.
    let a = app.clone();
    ui.on_open_menu(move || {
        let a = a.clone();
        slint::Timer::single_shot(Duration::from_millis(1), move || classic_menu::open(&a, None));
    });
    // Test runs: -classicMenu x,y opens Classic's menu as a right-click there would; -classicAction id;id and
    // -fullAction id;id carry out menu choices (as their ids).
    if let Some(at) = app.borrow().args.get("classicMenu").and_then(|v| v.split_once(',')).and_then(|(x, y)| Some((x.trim().parse::<f32>().ok()?, y.trim().parse::<f32>().ok()?))) {
        let a = app.clone();
        slint::Timer::single_shot(Duration::from_millis(2500), move || classic_menu::open(&a, Some(at)));
    }
    if let Some(ids) = app.borrow().args.get("fullAction").map(String::from) {
        let (a, weak) = (app.clone(), ui.as_weak());
        slint::Timer::single_shot(Duration::from_millis(2000), move || {
            if let Some(ui) = weak.upgrade() {
                for id in ids.split(';').filter(|s| !s.is_empty()) {
                    full_menu::run(&a, &ui, id);
                }
            }
        });
    }
    if let Some(ids) = app.borrow().args.get("classicAction").map(String::from) {
        let (a, weak) = (app.clone(), ui.as_weak());
        slint::Timer::single_shot(Duration::from_millis(2000), move || {
            if let Some(ui) = weak.upgrade() {
                for id in ids.split(';').filter(|s| !s.is_empty()) {
                    classic_menu::run(&a, &ui, id);
                }
            }
        });
    }
    let weak = ui.as_weak();
    ui.on_toggle_maximize(move || {
        if let Some(ui) = weak.upgrade() {
            let now = ui.window().with_winit_window(|w: &winit::window::Window| {
                let m = !w.is_maximized();
                w.set_maximized(m);
                m
            });
            ui.set_is_maximized(now.unwrap_or(false));
        }
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_resize_edge(move |edge| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(mut e) = rim::Edge::parse(&edge) else { return };
        let classic = ui.get_layout() == "classic";
        // Classic's height follows its panels: with the list hidden or the player shaded, only the width changes.
        if classic && !(ui.get_show_list() && !ui.get_shaded()) {
            let Some(sideways) = e.sideways() else { return };
            e = sideways;
        }
        // The system's own resize: smooth, and it snaps like any window's. macOS can't take one from winit.
        let taken = ui.window().with_winit_window(|w: &winit::window::Window| w.drag_resize_window(e.direction()));
        let supported = matches!(taken, Some(Ok(())));
        if !classic {
            if let Some(Err(err)) = taken {
                log(&format!("resize: {err}"));
            }
            return;
        }
        // Classic on macOS: the window follows the pointer instead (follow_grip).
        ui.set_manual_resize(!supported);
        if !supported {
            let Ok(mut app) = a.try_borrow_mut() else { return };
            let pressed = driftwave_platform::system::pointer().filter(|&(_, down)| down);
            let frame = window_frame(&ui);
            let area = screen_area(&ui);
            app.grip = pressed.zip(frame).map(|((from, _), frame)| rim::Grip { from, frame, edge: e, area, last: frame });
        }
    });
    let a = app.clone();
    ui.on_cycle_sort(move || a.borrow_mut().cycle_sort());
    let a = app.clone();
    ui.on_choose_appearance(move |which| {
        let mut app = a.borrow_mut();
        app.appearance = which.to_string();
        let id = app.theme_id.clone();
        app.apply_theme(id);
        app.save_settings();
    });
    // Customize Theme.
    {
        let ed = ui.global::<Ed>();
        let a = app.clone();
        ed.on_customize(move || a.borrow_mut().customize_theme());
        let a = app.clone();
        ed.on_import(move || a.borrow_mut().import_theme());
        let a = app.clone();
        ed.on_export(move || a.borrow_mut().export_theme());
        let a = app.clone();
        ed.on_delete(move || a.borrow_mut().delete_theme());
        let a = app.clone();
        ed.on_set_name(move |n| a.borrow_mut().edit_name(&n));
        let a = app.clone();
        ed.on_set_base(move |b| a.borrow_mut().edit_base(&b));
        let a = app.clone();
        ed.on_set_token(move |k, h| a.borrow_mut().edit_token(&k, &h));
        let a = app.clone();
        ed.on_set_font(move |w, v| a.borrow_mut().edit_font(&w, &v));
        let a = app.clone();
        ed.on_set_size(move |v| a.borrow_mut().edit_title_size(v));
        let a = app.clone();
        ed.on_set_weight(move |i| a.borrow_mut().edit_weight(i));
        let a = app.clone();
        ed.on_set_spacing(move |v| a.borrow_mut().edit_spacing(v));
        let a = app.clone();
        ed.on_set_token_colour(move |k, c| a.borrow_mut().edit_token_colour(&k, c));
        let a = app.clone();
        ed.on_set_upper(move |on| a.borrow_mut().edit_upper(on));
        let a = app.clone();
        ed.on_set_corners(move |v| a.borrow_mut().edit_corners(v));
        let a = app.clone();
        ed.on_set_cover(move |v| a.borrow_mut().edit_cover(v));
        let a = app.clone();
        ed.on_toggle_effect(move |k, on| a.borrow_mut().edit_effect(&k, on));
    }
    let a = app.clone();
    ui.on_choose_theme(move |id| {
        let id = id.to_string();
        a.borrow_mut().apply_theme(if id == "default" { None } else { Some(id) });
        a.borrow().save_settings();
    });

    // The clock: 24 a second.
    let timer = slint::Timer::default();
    let (a, weak) = (app.clone(), ui.as_weak());
    timer.start(slint::TimerMode::Repeated, Duration::from_micros(41_667), move || {
        let resize = {
            let mut app = a.borrow_mut();
            app.in_tick = true;
            app.tick();
            app.in_tick = false;
            app.pending.take()
        };
        // The window's new size, with the app let go (see App::size_window).
        if let (Some(resize), Some(ui)) = (resize, weak.upgrade()) {
            match resize {
                Reshape::Size(width, height) => ui.window().set_size(slint::LogicalSize::new(width, height)),
                Reshape::Frame(frame) => apply_frame(&ui, frame),
            }
        }
    });

    // Test runs: play at once, take a snapshot, quit after a while.
    // (Read before playing: a borrow in an if-let's condition lasts through its body.)
    let play_index = app.borrow().args.num("playIndex").map(|n| n as usize);
    if app.borrow().args.get("playURL").is_some() {
        let i = app.borrow().stations.iter().position(|s| s.id == "test-url").unwrap_or(0);
        app.borrow_mut().play(i);
    } else if let Some(n) = play_index {
        // Test runs: -playIndex <n> plays the library's station n.
        let n = n.min(app.borrow().stations.len().saturating_sub(1));
        app.borrow_mut().play(n);
    }
    if let Some(path) = app.borrow().args.get("screenshot").map(String::from) {
        let delay = app.borrow().args.num("screenshotDelay").unwrap_or(4.0);
        let weak = ui.as_weak();
        // -frames <n> [-frameGap <ms>]: a run of snapshots (name_00.bmp, name_01.bmp…), to judge motion frame by frame.
        let frames = app.borrow().args.num("frames").map(|n| n.clamp(1.0, 240.0) as usize).unwrap_or(1);
        let gap = app.borrow().args.num("frameGap").unwrap_or(83.0);
        let timer = Rc::new(slint::Timer::default());
        let keep = timer.clone();
        slint::Timer::single_shot(Duration::from_secs_f64(delay), move || {
            let taken = Rc::new(RefCell::new(0usize));
            let (weak, path, t) = (weak.clone(), path.clone(), keep.clone());
            keep.start(slint::TimerMode::Repeated, Duration::from_secs_f64((gap / 1000.0).max(0.001)), move || {
                let n = *taken.borrow();
                if let Some(ui) = weak.upgrade() {
                    let file = if frames > 1 { path.replace(".bmp", &format!("_{n:02}.bmp")) } else { path.clone() };
                    match ui.window().take_snapshot() {
                        Ok(buf) => {
                            let _ = save_bmp(&file, &buf);
                            log(&format!("screenshot {}x{} {file}", buf.width(), buf.height()));
                        }
                        Err(e) => log(&format!("screenshot failed: {e}")),
                    }
                }
                *taken.borrow_mut() += 1;
                if n + 1 >= frames {
                    t.stop();
                    let _ = slint::quit_event_loop();
                }
            });
        });
        std::mem::forget(timer);
    }
    // Updates: Settings' row, and the check a few seconds after launch.
    {
        let u = ui.global::<Upd>();
        let a = app.clone();
        u.on_check(move || a.borrow_mut().check_updates());
        let a = app.clone();
        u.on_install(move || a.borrow_mut().install_update());
        let a = app.clone();
        u.on_notes(move || a.borrow().open_release_notes());
        let a = app.clone();
        u.on_auto_changed(move |on| a.borrow_mut().set_auto_updates(on));
        let a = app.clone();
        slint::Timer::single_shot(Duration::from_secs(5), move || a.borrow_mut().check_updates_at_launch());
    }
    // Test runs: -toastTest <app id> shows a new-song notification under that id (one Windows knows, such as
    // PowerShell's), to check the notification without installing Driftwave.
    #[cfg(windows)]
    if let Some(id) = app.borrow().args.get("toastTest").map(String::from) {
        let r = driftwave_platform::winapp::toast_as(&id, "Sitar Grooves", &["Liquidus Ambiento", "Driftwave notification test"], "track");
        log(&format!("toast test: {r:?}"));
    }
    // Test runs: -giphy opens the GIPHY search; -picker <n> opens Customize's colour picker on token n.
    if app.borrow().args.flag("giphy") {
        ui.global::<Bg>().set_search_open(true);
    }
    if app.borrow().args.flag("fonts") {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(1500), move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Ed>().set_open_fonts(true);
            }
        });
    }
    if let Some(n) = app.borrow().args.num("picker") {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(1500), move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Ed>().set_open_picker(n as i32);
            }
        });
    }
    {
        // GIPHY without a key: to the key's row in Settings.
        let weak = ui.as_weak();
        ui.global::<Bg>().on_add_key(move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Bg>().set_search_open(false);
                ui.set_page("settings".into());
                ui.global::<Dir>().set_settings_scroll(-180.0);
            }
        });
    }
    // Test runs: -customize opens the theme editor (a copy of the theme), -scroll <px> scrolls Settings.
    if app.borrow().args.flag("customize") {
        app.borrow_mut().customize_theme();
    }
    if let Some(px) = app.borrow().args.num("scroll") {
        // Once Settings has laid itself out, so the scroll is kept inside it.
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(800), move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Dir>().set_settings_scroll(-(px as f32));
            }
        });
    }
    // Test runs: -egg <trigger> [-eggAt <s>] sets an easter egg off (konami, type:word, click:id, idle:s).
    if let Some(trigger) = app.borrow().args.get("egg").map(String::from) {
        let at = app.borrow().args.num("eggAt").unwrap_or(3.0);
        let a = app.clone();
        slint::Timer::single_shot(Duration::from_secs_f64(at), move || a.borrow_mut().egg_test(&trigger));
    }
    // Test runs: -saveTrack <s>:<row>[,…] presses Played Tracks' Save on a row at a time.
    let saves: Vec<(f64, i32)> = app.borrow().args.get("saveTrack").map(|v| v.split(',').filter_map(|t| t.split_once(':')).filter_map(|(s, r)| Some((s.trim().parse().ok()?, r.trim().parse().ok()?))).collect()).unwrap_or_default();
    for (at, row) in saves {
        let a = app.clone();
        slint::Timer::single_shot(Duration::from_secs_f64(at), move || a.borrow_mut().save_played(row));
    }
    // Test runs: -swapAt <s>[,<s>…] swaps the layout mid-run (with the engine playing), to check the swap
    // (and swapping back).
    let swaps: Vec<f64> = app.borrow().args.get("swapAt").map(|v| v.split(',').filter_map(|t| t.trim().parse().ok()).collect()).unwrap_or_default();
    for at in swaps {
        let a = app.clone();
        slint::Timer::single_shot(Duration::from_secs_f64(at), move || {
            let other = a.borrow().ui.upgrade().map(|u| if u.get_layout() == "classic" { "full" } else { "classic" }).unwrap_or("full");
            a.borrow_mut().set_layout(other);
        });
    }
    // Test runs: -closeAt <s> does what every close button does, to check "Quit when closed" (with -tray, closing
    // otherwise leaves Driftwave running in the menu bar / notification area).
    let close_at = app.borrow().args.num("closeAt");
    if let Some(at) = close_at {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_secs_f64(at), move || {
            if let Some(ui) = weak.upgrade() {
                log("closeAt: close button");
                ui.invoke_quit();
            }
        });
    }
    if let Some(s) = app.borrow().args.num("quitAfter") {
        slint::Timer::single_shot(Duration::from_secs_f64(s), || {
            let _ = slint::quit_event_loop();
        });
    }
    // The menu bar / tray icon, Now Playing and media keys, notifications, and messages from other copies.
    let with_tray = !test || app.borrow().args.flag("tray");
    let with_media = !test || app.borrow().args.flag("mediaControls");
    let integ = Rc::new(RefCell::new(integration::Integration::new(listener)));
    {
        let integ = integ.clone();
        let (weak, up) = (ui.as_weak(), tray_up.clone());
        slint::Timer::single_shot(Duration::from_millis(300), move || {
            // The window's handle, for Windows' media controls.
            let hwnd = weak.upgrade().and_then(|ui| {
                ui.window()
                    .with_winit_window(|w: &winit::window::Window| {
                        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
                        match w.window_handle().ok()?.as_raw() {
                            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as *mut std::ffi::c_void),
                            _ => None,
                        }
                    })
                    .flatten()
            });
            integ.borrow_mut().start(with_tray, with_media, tray_icon(), hwnd);
            up.set(integ.borrow().has_tray());
            if let Some(ui) = weak.upgrade() {
                ui.global::<Prefs>().set_notifications_available(integ.borrow().notifications_available());
            }
        });
    }
    {
        // Notifications on: macOS asks permission first; refused (or unable), the setting goes back off.
        let (a, i) = (app.clone(), integ.clone());
        ui.global::<Prefs>().on_notifications_changed(move |on| {
            a.borrow_mut().set_pref("notifications", json!(on));
            if on {
                i.borrow().request_notifications(|granted| {
                    if !granted {
                        let _ = slint::invoke_from_event_loop(|| {
                            APP.with(|a| {
                                if let Some(app) = a.borrow().as_ref().and_then(|w| w.upgrade()) {
                                    app.borrow_mut().set_pref("notifications", json!(false));
                                }
                            });
                        });
                    }
                });
            }
        });
    }
    let integration_timer = slint::Timer::default();
    {
        let (a, weak) = (app.clone(), ui.as_weak());
        integration_timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
            let view = {
                let app = a.borrow();
                let station = app.player.current.as_ref();
                integration::View {
                    stations: app.stations.iter().map(|s| s.name.clone()).collect(),
                    current: app.player.station,
                    station_name: station.map(|s| s.name.clone()),
                    title: app.player.title.clone(),
                    playing: (app.player.playing || app.player.loading) && !app.media.paused,
                    cover_url: station.and_then(|s| s.favicon_url.clone()),
                    notifications: app.settings.get("notifications").and_then(Value::as_bool).unwrap_or(false),
                }
            };
            let actions = {
                let mut i = integ.borrow_mut();
                i.sync(&view);
                i.actions()
            };
            let Some(ui) = weak.upgrade() else { return };
            for action in actions {
                match action {
                    integration::Action::Play => ui.invoke_play(),
                    // The system's pause: a file pauses where it is; radio stops.
                    integration::Action::Stop | integration::Action::TogglePlay if view.playing && a.borrow().media.track.is_some() => ui.invoke_pause(),
                    integration::Action::Stop => ui.invoke_stop(),
                    integration::Action::TogglePlay if view.playing => ui.invoke_stop(),
                    integration::Action::TogglePlay => ui.invoke_play(),
                    integration::Action::Next => ui.invoke_next(),
                    integration::Action::Prev => ui.invoke_prev(),
                    integration::Action::Station(i) => ui.invoke_play_station(i as i32),
                    integration::Action::Show => {
                        let _ = ui.show();
                        ui.window().set_minimized(false);
                        ui.window().with_winit_window(|w: &winit::window::Window| w.focus_window());
                    }
                    integration::Action::MiniPlayer => ui.invoke_to_classic(),
                    integration::Action::Quit => played::quit_app(&a),
                }
            }
        });
    }
    // Runs until Quit (closing the window may only hide it).
    ui.show()?;
    slint::run_event_loop_until_quit()?;
    let _ = ui.hide();
    drop(integration_timer);
    app.borrow().save_settings();
    app.borrow_mut().stop();
    app.borrow().forget_recordings();
    Ok(())
}
