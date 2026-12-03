//! Your own music in the app: the library and its playlists, bringing songs in (dropped on the window, picked, or
//! found by a scan), and playing them. The UI side is the `Media` global (ui/media.slint), shown by both layouts.
//!
//! - **Two lists.** `source` says which one the layouts show: "radio" (the stations) or "library" (your music). The
//!   transport follows what's playing; with nothing playing, the list showing.
//! - **The library** is every track brought in (core `media.rs`, `media.json`). It shows as All Music or as one
//!   playlist at a time.
//! - **Playlists** are M3U8 files that Driftwave writes: in its own Playlists folder, or wherever "Save as Playlist"
//!   put one. A playlist from elsewhere is imported as a copy, so nobody's own file is rewritten.
//! - **Bringing songs in** happens on a worker thread, in batches, and can be stopped. Tags of files already known
//!   and unchanged aren't read again. A scan also notes which known files can't be found; they stay in the library,
//!   shown as missing.
//! - **Playing.** The queue is the list as it showed when a song was started. A file that won't play is skipped; three
//!   in a row stop the queue.
//! - **Dialogs.** The system's file dialogs run their own loop, and the app's clock ticks meanwhile. So nothing here
//!   opens one while the app is borrowed: the free functions at the end ask first, then borrow to act.
//! - **Test runs** start with an empty library and no playlists (in their own data folder), never open a dialog, and take `-addMedia a;b` (as if dropped),
//!   `-source library`, `-playMedia <row>` (once the songs are in) and `-mediaFolder a;b` (what a scan looks in; it
//!   never looks in the real Music folder). Menu choices go through `-fullAction` and `-classicAction` as `media:…`.

use super::{log, App, MainWindow, Media as Ui, MediaList, MediaRow};
use driftwave_audio::Engine;
use driftwave_core::media::{self, MediaLibrary, Track};
use driftwave_core::Station;
use driftwave_platform::context_menu::Item;
use serde_json::json;
use slint::{ComponentHandle, ModelRc, SharedPixelBuffer, VecModel};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Files that won't play in a row before the queue stops.
const SKIPS: u32 = 3;
/// How often the list is rebuilt while songs are coming in.
const REFRESH: Duration = Duration::from_millis(600);
/// Drops arrive one file at a time: they're gathered for this long, then brought in together.
const DROP_SETTLE: Duration = Duration::from_millis(150);

/// What a worker reports.
enum Msg {
    /// Tracks read (new or changed), every accepted file's path in order (those too), and files looked at so far.
    Batch { tracks: Vec<Track>, paths: Vec<String>, seen: usize },
    /// `blocked`: folders Driftwave wasn't allowed to read; `absent`: places that weren't there.
    Done { unreadable: usize, missing: Vec<String>, stopped: bool, blocked: Vec<String>, absent: Vec<String> },
}

/// Songs to bring in.
struct Spec {
    roots: Vec<PathBuf>,
    /// The playlist they also go into.
    into: Option<PathBuf>,
    /// Start the first of them if nothing is playing (a drop).
    play_first: bool,
    /// A scan: afterwards, say which known files weren't found.
    scan: bool,
    /// Housekeeping (reading the tags of a playlist's songs): nothing is said when it's done.
    quiet: bool,
}

struct Job {
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    spec: Spec,
    /// The playlist's paths, growing (when `spec.into`).
    into_paths: Vec<String>,
    first: Option<String>,
    seen: usize,
    added: usize,
    refreshed: Instant,
}

pub(crate) struct MediaState {
    pub(crate) lib: MediaLibrary,
    /// "radio" or "library".
    pub(crate) source: String,
    /// The playlist showing; None is All Music.
    view: Option<PathBuf>,
    /// The paths of the list showing, in order.
    shown: Vec<String>,
    rows: Rc<VecModel<MediaRow>>,
    /// Where each track is in `lib.tracks`.
    index: HashMap<String, usize>,
    /// Known files that couldn't be found (by a scan, or when one was played).
    missing: HashSet<String>,
    /// The play queue and the place in it.
    queue: Vec<String>,
    at: Option<usize>,
    /// The file playing, paused or last played (None: a station is, or nothing).
    pub(crate) track: Option<Track>,
    pub(crate) paused: bool,
    skipped: u32,
    job: Option<Job>,
    waiting: VecDeque<Spec>,
    /// Files dropped, gathering; and whether files are held over the window.
    drops: Vec<PathBuf>,
    dropped_at: Option<Instant>,
    /// The row a right-click was on, for the menu about to open.
    pub(crate) menu_row: Option<usize>,
    /// A message for the summary line, until it's due to clear.
    note: Option<(String, Instant)>,
    /// The library changed: when to write it.
    save_due: Option<Instant>,
    /// A cover read from the file playing: (path, picture).
    cover_rx: Option<Receiver<(String, Option<SharedPixelBuffer<slint::Rgba8Pixel>>)>>,
    cover_key: Option<String>,
    shown_position: f32,
    /// Test runs: a row to play once the songs are in.
    test_play: Option<usize>,
}

impl MediaState {
    pub(crate) fn new(lib: MediaLibrary, source: String, view: Option<PathBuf>) -> MediaState {
        MediaState {
            lib,
            source,
            view,
            shown: Vec::new(),
            rows: Rc::new(VecModel::default()),
            index: HashMap::new(),
            missing: HashSet::new(),
            queue: Vec::new(),
            at: None,
            track: None,
            paused: false,
            skipped: 0,
            job: None,
            waiting: VecDeque::new(),
            drops: Vec::new(),
            dropped_at: None,
            menu_row: None,
            note: None,
            save_due: None,
            cover_rx: None,
            cover_key: None,
            shown_position: -1.0,
            test_play: None,
        }
    }

    fn reindex(&mut self) {
        self.index = self.lib.tracks.iter().enumerate().map(|(i, t)| (t.path.clone(), i)).collect();
    }

    fn track(&self, path: &str) -> Option<&Track> {
        self.index.get(path).and_then(|&i| self.lib.tracks.get(i))
    }
}

/// 1204 as "1,204".
fn grouped(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A total playing time in words: "42 min", "3 h 12 min", "4 days 2 h".
fn total_time(seconds: f64) -> String {
    let m = (seconds / 60.0).round() as u64;
    match m {
        0 => String::new(),
        1..=59 => format!("{m} min"),
        60..=1439 => format!("{} h {} min", m / 60, m % 60),
        _ => format!("{} day{} {} h", m / 1440, if m / 1440 == 1 { "" } else { "s" }, m % 1440 / 60),
    }
}

fn songs(n: usize) -> String {
    format!("{} song{}", grouped(n), if n == 1 { "" } else { "s" })
}

/// A playlist's name: its file's, without the extension.
fn list_name(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Playlist".into())
}

/// The worker: walks `roots`, reads what's new or changed, and reports in batches.
fn bring_in(roots: Vec<PathBuf>, known: HashMap<String, (u64, i64)>, scan: bool, cancel: Arc<AtomicBool>, tx: Sender<Msg>) {
    let mut tracks = Vec::new();
    let mut paths = Vec::new();
    let mut found: HashSet<String> = HashSet::new();
    let (mut seen, mut unreadable) = (0usize, 0usize);
    let mut sent = Instant::now();
    // Places that can't be looked in at all: not there (a drive that's away), or not allowed (macOS asks before an
    // app reads Documents, Downloads, the Desktop or another drive, and the answer may have been no).
    let (mut blocked, mut absent) = (Vec::new(), Vec::new());
    for r in &roots {
        match std::fs::metadata(r) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => blocked.push(r.to_string_lossy().into_owned()),
            Err(_) => absent.push(r.to_string_lossy().into_owned()),
            Ok(m) if m.is_dir() => {
                if let Err(e) = std::fs::read_dir(r) {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        blocked.push(r.to_string_lossy().into_owned());
                    }
                }
            }
            Ok(_) => {}
        }
    }
    media::walk(&roots, &|| !cancel.load(Ordering::Relaxed), &mut |p| {
        seen += 1;
        let key = p.to_string_lossy().into_owned();
        let stamp = std::fs::metadata(&p).ok().map(|m| {
            let modified = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
            (m.len(), modified)
        });
        if scan {
            found.insert(key.clone());
        }
        if stamp.is_some() && known.get(&key) == stamp.as_ref() {
            paths.push(key);
        } else {
            match driftwave_audio::file::read_track(&p) {
                Ok(t) => {
                    paths.push(key);
                    tracks.push(t);
                }
                Err(_) => unreadable += 1,
            }
        }
        if paths.len() >= 60 || (sent.elapsed() > Duration::from_millis(200) && !paths.is_empty()) {
            let _ = tx.send(Msg::Batch { tracks: std::mem::take(&mut tracks), paths: std::mem::take(&mut paths), seen });
            sent = Instant::now();
        }
    });
    if !paths.is_empty() {
        let _ = tx.send(Msg::Batch { tracks, paths, seen });
    }
    let stopped = cancel.load(Ordering::Relaxed);
    // A finished scan: the known files under the folders scanned that weren't there. (A stopped one can't say, and
    // a folder Driftwave may not read says nothing about its files.)
    let mut missing = Vec::new();
    if scan && !stopped {
        for path in known.keys() {
            let p = Path::new(path);
            let under = |list: &[String]| list.iter().any(|r| p.starts_with(r));
            if !found.contains(path) && roots.iter().any(|r| p.starts_with(r)) && !under(&blocked) && !p.exists() {
                missing.push(path.clone());
            }
        }
    }
    let _ = tx.send(Msg::Done { unreadable, missing, stopped, blocked, absent });
}

impl App {
    fn media_ui(&self) -> Option<MainWindow> {
        self.ui.upgrade()
    }

    /// The first showing, at launch.
    pub(crate) fn media_begin(&mut self) {
        // A test run starts with no playlists either (its own folder's are from earlier runs).
        let lists = self.paths.playlists();
        if self.args.test_run() && lists.to_string_lossy().contains("TestRun") {
            for old in std::fs::read_dir(&lists).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "m3u8")) {
                let _ = std::fs::remove_file(old);
            }
        }
        self.media.reindex();
        if let Some(ui) = self.media_ui() {
            let m = ui.global::<Ui>();
            m.set_rows(ModelRc::from(self.media.rows.clone()));
            m.set_source(self.media.source.clone().into());
            // The Full layout opens on the library's page when the library was the list showing.
            if self.media.source == "library" && ui.get_page() == "library" {
                ui.set_page("music".into());
            }
        }
        // A playlist that's gone (deleted, or its drive is away): back to All Music.
        if self.media.view.as_ref().is_some_and(|p| !p.is_file()) {
            self.media.view = None;
        }
        self.media_show();
        // Test runs: songs as if dropped, a source, a row to play, and menu choices.
        if let Some(list) = self.args.get("addMedia").map(str::to_string) {
            for path in list.split(';').filter(|s| !s.is_empty()) {
                // One at a time, as the window hears of dropped files.
                self.media_dropped(PathBuf::from(path));
            }
        }
        if let Some(s) = self.args.get("source").map(str::to_string) {
            self.media_source(&s);
        }
        self.media.test_play = self.args.num("playMedia").map(|n| n as usize);
        // -mediaFolder a;b: the folders a scan looks in (a test run never looks in the real Music folder).
        if let Some(list) = self.args.get("mediaFolder") {
            self.media.lib.folders = list.split(';').filter(|s| !s.is_empty()).map(str::to_string).collect();
        }
    }

    fn media_save_soon(&mut self) {
        self.media.save_due.get_or_insert(Instant::now() + Duration::from_secs(2));
    }

    /// Writes the library now (at quit, and when a change has settled). A test run writes its own folder's, which
    /// the next test run doesn't read.
    pub(crate) fn media_save(&mut self) {
        if self.media.save_due.take().is_none() {
            return;
        }
        if let Err(e) = self.media.lib.save(&self.paths.media()) {
            log(&format!("media library not saved: {e}"));
        }
    }

    // MARK: The lists

    /// Driftwave's playlists: those in its Playlists folder, then those saved elsewhere, by name.
    fn media_playlists(&self) -> Vec<PathBuf> {
        let mut lists: Vec<PathBuf> = std::fs::read_dir(self.paths.playlists())
            .map(|d| d.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("m3u8")) && p.is_file()).collect())
            .unwrap_or_default();
        for p in &self.media.lib.playlists {
            let p = PathBuf::from(p);
            if p.is_file() && !lists.contains(&p) {
                lists.push(p);
            }
        }
        lists.sort_by_key(|p| list_name(p).to_lowercase());
        lists
    }

    /// The paths a playlist names, in order. Tracks the library doesn't know yet join it with the playlist's own
    /// words for them; their tags are read by the caller if wanted.
    fn media_read_list(&mut self, file: &Path) -> Vec<String> {
        let Ok(bytes) = std::fs::read(file) else { return Vec::new() };
        let entries = media::read_playlist(&String::from_utf8_lossy(&bytes), file);
        let unknown: Vec<Track> = entries.iter().filter(|e| !self.media.index.contains_key(e.path.to_string_lossy().as_ref())).map(media::track_from_entry).collect();
        if !unknown.is_empty() {
            self.media.lib.add(unknown);
            self.media.reindex();
            self.media_save_soon();
        }
        entries.iter().map(|e| e.path.to_string_lossy().into_owned()).collect()
    }

    fn media_write_list(&mut self, file: &Path, paths: &[String]) {
        let tracks: Vec<Track> = paths.iter().map(|p| self.media.track(p).cloned().unwrap_or_else(|| Track::from_path(Path::new(p)))).collect();
        if let Err(e) = media::save_playlist(&tracks, file) {
            log(&format!("playlist not saved: {e}"));
            self.media_note(format!("That playlist couldn't be saved ({e})."));
        }
    }

    /// Shows the list chosen: rebuilds the rows, the playlists, the summary and what's next.
    pub(crate) fn media_show(&mut self) {
        let view = self.media.view.clone();
        self.media.shown = match &view {
            Some(file) => self.media_read_list(file),
            None => self.media.lib.tracks.iter().map(|t| t.path.clone()).collect(),
        };
        self.media_rows();
    }

    /// The rows for `shown` as it stands (without reading the playlist's file again).
    fn media_rows(&mut self) {
        let m = &self.media;
        let mut seconds = 0.0;
        let rows: Vec<MediaRow> = m
            .shown
            .iter()
            .map(|p| {
                let known = m.track(p);
                let t = known.cloned().unwrap_or_else(|| Track::from_path(Path::new(p)));
                seconds += t.seconds;
                row_of(&t, m.missing.contains(p))
            })
            .collect();
        let count = rows.len();
        self.media.rows.set_vec(rows);
        let Some(ui) = self.media_ui() else { return };
        let u = ui.global::<Ui>();
        let view = self.media.view.clone();
        u.set_list_name(view.as_deref().map(list_name).unwrap_or_else(|| "All Music".into()).into());
        u.set_in_playlist(view.is_some());
        let mut lists = vec![MediaList { name: "All Music".into(), path: "".into(), on: view.is_none() }];
        lists.extend(self.media_playlists().into_iter().map(|p| MediaList { name: list_name(&p).into(), on: view.as_ref() == Some(&p), path: p.to_string_lossy().into_owned().into() }));
        u.set_lists(ModelRc::new(VecModel::from(lists)));
        let time = total_time(seconds);
        u.set_summary(if time.is_empty() { songs(count) } else { format!("{} · {time}", songs(count)) }.into());
        if u.get_selected() >= count as i32 {
            u.set_selected(-1);
        }
        self.media_mark_playing(false);
    }

    /// Which row is playing, and what comes after it.
    fn media_mark_playing(&mut self, reveal: bool) {
        let Some(ui) = self.media_ui() else { return };
        let u = ui.global::<Ui>();
        let m = &self.media;
        let row = m.track.as_ref().and_then(|t| match m.at {
            Some(i) if m.shown.get(i) == Some(&t.path) => Some(i),
            _ => m.shown.iter().position(|p| *p == t.path),
        });
        u.set_playing(row.map(|i| i as i32).unwrap_or(-1));
        let next: Vec<MediaRow> = match m.at {
            Some(i) if m.track.is_some() => m.queue.iter().skip(i + 1).take(40).map(|p| row_of(&m.track(p).cloned().unwrap_or_else(|| Track::from_path(Path::new(p))), m.missing.contains(p))).collect(),
            _ => Vec::new(),
        };
        u.set_upcoming(ModelRc::new(VecModel::from(next)));
        if reveal {
            u.set_reveal(u.get_reveal().wrapping_add(1));
        }
    }

    fn media_note(&mut self, text: String) {
        log(&format!("media: {text}"));
        self.media.note = Some((text, Instant::now() + Duration::from_secs(6)));
    }

    /// Radio or the library: which list both layouts show.
    pub(crate) fn media_source(&mut self, source: &str) {
        let source = if source == "library" { "library" } else { "radio" };
        self.media.source = source.to_string();
        self.settings["source"] = json!(source);
        if let Some(ui) = self.media_ui() {
            ui.global::<Ui>().set_source(source.into());
            // The Full layout's page follows (Settings stays where it is).
            let page = ui.get_page();
            if source == "library" && page != "settings" {
                ui.set_page("music".into());
            } else if source == "radio" && page == "music" {
                ui.set_page("library".into());
            }
        }
        // Before anything has played, the display says what a double-click plays.
        if self.player.current.is_none() {
            self.update_marquee();
        }
        self.save_settings();
    }

    /// All Music (an empty path) or a playlist.
    pub(crate) fn media_show_list(&mut self, path: &str) {
        self.media.view = (!path.is_empty()).then(|| PathBuf::from(path));
        self.settings["mediaList"] = json!(path);
        if let Some(ui) = self.media_ui() {
            ui.global::<Ui>().set_selected(-1);
        }
        self.media_show();
        self.save_settings();
    }

    // MARK: Bringing songs in

    /// Files, folders and playlists dropped on the window (or picked): songs join the library, and the playlist
    /// showing if there is one; a playlist file becomes a playlist of Driftwave's own.
    pub(crate) fn media_drop(&mut self, roots: Vec<PathBuf>) {
        let (lists, songs): (Vec<PathBuf>, Vec<PathBuf>) = roots.into_iter().partition(|p| p.is_file() && media::is_playlist(p));
        if self.media.source != "library" {
            self.media_source("library");
        }
        if !songs.is_empty() {
            let into = self.media.view.clone();
            self.media_queue(Spec { roots: songs, into, play_first: true, scan: false, quiet: false });
        }
        for list in lists {
            self.media_import_playlist(&list);
        }
    }

    /// A playlist from elsewhere, copied into Driftwave's Playlists folder and shown.
    fn media_import_playlist(&mut self, file: &Path) {
        let Ok(bytes) = std::fs::read(file) else {
            self.media_note("That playlist couldn't be read.".into());
            return;
        };
        let entries = media::read_playlist(&String::from_utf8_lossy(&bytes), file);
        if entries.is_empty() {
            self.media_note(format!("{} names no songs on this computer.", list_name(file)));
            return;
        }
        let copy = driftwave_core::playlist::file_names::unique_file_path(&self.paths.playlists(), &list_name(file), "m3u8");
        let tracks: Vec<Track> = entries.iter().map(media::track_from_entry).collect();
        if let Err(e) = media::save_playlist(&tracks, &copy) {
            self.media_note(format!("That playlist couldn't be imported ({e})."));
            return;
        }
        log(&format!("media: playlist {} imported as {}", file.display(), copy.display()));
        self.media_show_list(&copy.to_string_lossy());
        // Their tags, read in the background (the rows show the playlist's own words meanwhile).
        let roots = entries.into_iter().map(|e| e.path).collect();
        self.media_queue(Spec { roots, into: None, play_first: false, scan: false, quiet: true });
    }

    fn media_queue(&mut self, spec: Spec) {
        self.media.waiting.push_back(spec);
        self.media_next_job();
    }

    fn media_next_job(&mut self) {
        if self.media.job.is_some() {
            return;
        }
        let Some(spec) = self.media.waiting.pop_front() else { return };
        let known: HashMap<String, (u64, i64)> = self.media.lib.tracks.iter().filter(|t| t.size > 0).map(|t| (t.path.clone(), (t.size, t.modified))).collect();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (roots, scan, c) = (spec.roots.clone(), spec.scan, cancel.clone());
        log(&format!("media: bringing in {} place(s){}", roots.len(), if scan { " (scan)" } else { "" }));
        let spawned = std::thread::Builder::new().name("driftwave-media".into()).spawn(move || bring_in(roots, known, scan, c, tx));
        if spawned.is_err() {
            self.media_note("Driftwave couldn't start looking for songs.".into());
            return;
        }
        let into_paths = match &spec.into {
            Some(file) if self.media.view.as_ref() == Some(file) => self.media.shown.clone(),
            Some(file) => self.media_read_list(file),
            None => Vec::new(),
        };
        self.media.job = Some(Job { rx, cancel, spec, into_paths, first: None, seen: 0, added: 0, refreshed: Instant::now() });
    }

    /// Stops the import under way (what it has brought in stays) and forgets the ones waiting.
    pub(crate) fn media_cancel(&mut self) {
        self.media.waiting.clear();
        if let Some(job) = &self.media.job {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Looks through the folders remembered (your Music folder, the first time) for songs.
    pub(crate) fn media_scan(&mut self) {
        if self.media.job.as_ref().is_some_and(|j| j.spec.scan) {
            return;
        }
        if self.media.lib.folders.is_empty() {
            if self.args.test_run() {
                self.media_note("A test run scans only the folders given with -mediaFolder.".into());
                return;
            }
            let music = driftwave_core::storage::music_dir();
            self.media.lib.add_folder(&music);
            self.media_save_soon();
        }
        let roots: Vec<PathBuf> = self.media.lib.folders.iter().map(PathBuf::from).collect();
        if self.media.source != "library" {
            self.media_source("library");
        }
        self.media_queue(Spec { roots, into: None, play_first: false, scan: true, quiet: false });
    }

    /// A folder to keep in the library: it's scanned now, and by every scan after.
    fn media_add_folder(&mut self, dir: PathBuf) {
        self.media.lib.add_folder(&dir);
        self.media_save_soon();
        if self.media.source != "library" {
            self.media_source("library");
        }
        // Into a playlist it's a plain import; into All Music it's a scan of the folder, which can also say what
        // has gone from it.
        let into = self.media.view.clone();
        let scan = into.is_none();
        self.media_queue(Spec { roots: vec![dir], into, play_first: false, scan, quiet: false });
    }

    /// What the worker has sent since the last tick.
    fn media_poll(&mut self) {
        let Some(mut job) = self.media.job.take() else { return };
        let mut done = None;
        let mut changed = false;
        loop {
            match job.rx.try_recv() {
                Ok(Msg::Batch { tracks, paths, seen }) => {
                    job.seen = seen;
                    if job.first.is_none() {
                        job.first = paths.first().cloned();
                    }
                    for p in &paths {
                        self.media.missing.remove(p);
                    }
                    if !tracks.is_empty() {
                        job.added += self.media.lib.add(tracks);
                        self.media.reindex();
                        changed = true;
                    }
                    if job.spec.into.is_some() {
                        let have: HashSet<&String> = job.into_paths.iter().collect();
                        let fresh: Vec<String> = paths.into_iter().filter(|p| !have.contains(p)).collect();
                        changed |= !fresh.is_empty();
                        job.into_paths.extend(fresh);
                    }
                }
                Ok(Msg::Done { unreadable, missing, stopped, blocked, absent }) => {
                    done = Some((unreadable, missing, stopped, blocked, absent));
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    done = Some((0, Vec::new(), true, Vec::new(), Vec::new()));
                    break;
                }
            }
        }
        if changed {
            self.media_save_soon();
        }
        let showing_target = job.spec.into.is_some() && job.spec.into == self.media.view;
        if changed && (done.is_some() || job.refreshed.elapsed() >= REFRESH) {
            job.refreshed = Instant::now();
            if showing_target {
                self.media.shown = job.into_paths.clone();
                self.media_rows();
            } else {
                self.media_show();
            }
        }
        let Some((unreadable, missing, stopped, blocked, absent)) = done else {
            self.media.job = Some(job);
            return;
        };
        if let Some(file) = job.spec.into.clone() {
            self.media_write_list(&file, &job.into_paths);
        }
        let lost = missing.len();
        self.media.missing.extend(missing);
        // Rows may have changed without a new track (a playlist grew, a file went missing or came back).
        self.media_show();
        let mut said = match (job.spec.scan, job.added) {
            (true, 0) => format!("Scan done: nothing new among {}.", songs(job.seen)),
            (true, n) => format!("Scan done: {} added.", songs(n)),
            (false, 0) if job.seen == 0 => "No songs found there.".to_string(),
            (false, 0) => "Those songs are already here.".to_string(),
            (false, n) => format!("{} added.", songs(n)),
        };
        if stopped {
            said = format!("Stopped. {said}");
        }
        if unreadable > 0 {
            said.push_str(&format!(" {} couldn't be read.", if unreadable == 1 { "1 file".to_string() } else { format!("{} files", grouped(unreadable)) }));
        }
        if lost > 0 {
            said.push_str(&format!(" {} can't be found now.", songs(lost)));
        }
        // A place that couldn't be looked in matters more than the counts: it's said instead.
        let name = |p: &String| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.clone());
        if let Some(first) = blocked.first() {
            let settings = if cfg!(target_os = "macos") { " Allow it in System Settings > Privacy & Security > Files and Folders." } else { "" };
            said = format!("Driftwave isn't allowed to read {}.{settings}", name(first));
        } else if let Some(first) = absent.first() {
            said = format!("{} isn't there right now. Is its drive connected?", name(first));
        }
        log(&format!("media: blocked={blocked:?} absent={absent:?}"));
        if !job.spec.quiet {
            self.media_note(said);
        }
        // A drop starts playing if nothing is.
        if job.spec.play_first && self.player.engine.is_none() {
            if let Some(i) = job.first.as_ref().and_then(|f| self.media.shown.iter().position(|p| p == f)) {
                self.media_play_row(i);
            }
        }
        self.media_next_job();
    }

    // MARK: Playing

    /// Whether the transport (play, pause, previous, next) is the library's: a file is what's playing, or nothing
    /// is and the library is the list showing.
    pub(crate) fn media_transport(&self) -> bool {
        match (self.player.engine.is_some(), self.media.track.is_some()) {
            (true, file) => file,
            (false, _) => self.media.source == "library",
        }
    }

    /// Plays the row `i` of the list showing; the list as it stands becomes the queue.
    pub(crate) fn media_play_row(&mut self, i: usize) {
        if i >= self.media.shown.len() {
            return;
        }
        self.media.queue = self.media.shown.clone();
        self.media.skipped = 0;
        self.media_start(i);
    }

    /// Plays the queue's entry `i`.
    fn media_start(&mut self, i: usize) {
        let Some(path) = self.media.queue.get(i).cloned() else { return };
        let track = self.media.track(&path).cloned().unwrap_or_else(|| Track::from_path(Path::new(&path)));
        self.stop();
        let silent = self.args.test_run() && !self.args.flag("audible");
        log(&format!("play file {path} silent={silent}"));
        let (engine, events) = Engine::play_file(Path::new(&path), silent);
        // The player's other parts know a station: a file stands in as one, named for its album.
        let key = format!("file:{path}");
        let mut stand_in = Station::new(key.clone(), if track.album.trim().is_empty() { "Your Music".to_string() } else { track.album.trim().to_string() }, path.clone());
        stand_in.codec = track.codec.clone();
        stand_in.bitrate = track.kbps as i32;
        if let Some(ui) = self.media_ui() {
            engine.set_volume(ui.get_volume());
            ui.set_kbps(track.kbps as i32);
            ui.set_khz(0);
            ui.set_stereo(false);
            ui.set_mono(false);
            ui.set_station(track.shown_title().into());
            ui.set_song(track.artist.trim().into());
            ui.set_artist(track.album.trim().into());
            let u = ui.global::<Ui>();
            u.set_active(true);
            u.set_paused(false);
            u.set_position(0.0);
            u.set_position_text("0:00".into());
            u.set_length(track.seconds as f32);
            u.set_length_text(media::clock(track.seconds).into());
        }
        engine.set_muted(self.args.flag("muted"));
        self.player.engine = Some((engine, events));
        self.player.station = None;
        self.player.current = Some(stand_in);
        self.player.started = None;
        self.player.stopped = None;
        self.player.title = track.shown_line();
        self.player.loading = true;
        self.player.playing = false;
        self.player.writing = false;
        self.player.state = "LOADING".into();
        self.media.at = Some(i);
        self.media.paused = false;
        self.media.shown_position = -1.0;
        self.media_want_cover(&path, &key);
        self.media.track = Some(track);
        self.show_now_playing_cover();
        self.update_marquee();
        self.refresh_list();
        self.media_mark_playing(true);
    }

    /// The file's own picture, read and shrunk off the main thread.
    fn media_want_cover(&mut self, path: &str, key: &str) {
        if let Some(old) = self.media.cover_key.replace(key.to_string()) {
            if old != key {
                self.covers.images.remove(&old);
            }
        }
        if self.covers.images.contains_key(key) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.media.cover_rx = Some(rx);
        let (path, key) = (PathBuf::from(path), key.to_string());
        let _ = std::thread::Builder::new().name("driftwave-cover".into()).spawn(move || {
            let picture = driftwave_audio::file::read_cover(&path).and_then(|bytes| image::load_from_memory(&bytes).ok()).map(|img| {
                let img = img.thumbnail(480, 480).to_rgba8();
                SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(img.as_raw(), img.width(), img.height())
            });
            let _ = tx.send((key, picture));
        });
    }

    /// Play, in the library: carries on a paused file, or starts the row chosen (else the last one, else the first).
    pub(crate) fn media_play(&mut self) {
        if self.player.engine.is_some() {
            if self.media.paused {
                self.media_pause(false);
            }
            return;
        }
        let chosen = self.media_ui().and_then(|u| usize::try_from(u.global::<Ui>().get_selected()).ok()).filter(|&i| i < self.media.shown.len());
        match (chosen, self.media.at.filter(|&i| i < self.media.queue.len())) {
            (Some(i), _) => self.media_play_row(i),
            (None, Some(i)) => self.media_start(i),
            (None, None) => self.media_play_row(0),
        }
    }

    pub(crate) fn media_pause(&mut self, on: bool) {
        let Some((engine, _)) = &self.player.engine else { return };
        if !engine.is_file() || self.media.paused == on {
            return;
        }
        engine.set_paused(on);
        self.media.paused = on;
        self.player.playing = !on;
        self.player.state = if on { "PAUSED" } else { "PLAYING" }.into();
        if let Some(ui) = self.media_ui() {
            ui.global::<Ui>().set_paused(on);
        }
        self.update_marquee();
    }

    pub(crate) fn media_toggle_pause(&mut self) {
        if self.player.engine.is_some() && self.media.track.is_some() {
            self.media_pause(!self.media.paused);
        } else {
            self.media_play();
        }
    }

    pub(crate) fn media_seek(&mut self, seconds: f32) {
        if let Some((engine, _)) = &self.player.engine {
            engine.seek(seconds as f64);
            self.media.shown_position = -1.0;
        }
    }

    /// The next song (`by` 1) or the one before (-1). Previous goes back to this song's start first when it's a few
    /// seconds in. Returns whether there was one to go to.
    pub(crate) fn media_step(&mut self, by: i32) -> bool {
        if by < 0 {
            if let Some((engine, _)) = self.player.engine.as_ref().filter(|(e, _)| e.is_file() && e.position() > 3.0) {
                engine.seek(0.0);
                self.media.shown_position = -1.0;
                return true;
            }
        }
        if self.media.queue.is_empty() {
            self.media.queue = self.media.shown.clone();
        }
        let n = self.media.queue.len() as i32;
        let to = match self.media.at {
            Some(i) => i as i32 + by,
            None => 0,
        };
        if n == 0 || to < 0 || to >= n {
            return false;
        }
        self.media.skipped = 0;
        self.media_start(to as usize);
        true
    }

    /// The file played through: the next one, or the end of the queue.
    pub(crate) fn media_ended(&mut self) {
        self.media.skipped = 0;
        let next = self.media.at.map(|i| i + 1).filter(|&i| i < self.media.queue.len());
        match next {
            Some(i) => self.media_start(i),
            None => {
                log("media: the queue has ended");
                self.stop();
            }
        }
    }

    /// The file wouldn't play: it's marked if it's gone, and the queue moves on (unless several have failed running).
    pub(crate) fn media_failed(&mut self) {
        let Some(path) = self.media.track.as_ref().map(|t| t.path.clone()) else { return };
        if !Path::new(&path).is_file() && self.media.missing.insert(path.clone()) {
            self.media_rows();
        }
        self.media.skipped += 1;
        let next = self.media.at.map(|i| i + 1).filter(|&i| i < self.media.queue.len());
        if let (Some(i), true) = (next, self.media.skipped < SKIPS) {
            log(&format!("media: skipping {path}"));
            self.media_start(i);
        }
    }

    /// A station is playing now: the file steps aside.
    pub(crate) fn media_left(&mut self) {
        if self.media.track.take().is_some() {
            self.media.paused = false;
            if let Some(ui) = self.media_ui() {
                let u = ui.global::<Ui>();
                u.set_active(false);
                u.set_paused(false);
            }
            self.media_mark_playing(false);
        }
    }

    /// Playback stopped (by Stop, or before the next thing starts).
    pub(crate) fn media_stopped(&mut self) {
        if self.media.paused {
            self.media.paused = false;
            if let Some(ui) = self.media_ui() {
                ui.global::<Ui>().set_paused(false);
            }
        }
        if self.media.track.is_some() {
            self.media.shown_position = -1.0;
            if let Some(ui) = self.media_ui() {
                let u = ui.global::<Ui>();
                u.set_position(0.0);
                u.set_position_text("0:00".into());
            }
        }
    }

    /// Seconds into the file playing, for the display (None for radio).
    pub(crate) fn media_position(&self) -> Option<f64> {
        self.media.track.as_ref()?;
        Some(self.player.engine.as_ref().filter(|(e, _)| e.is_file()).map(|(e, _)| e.position()).unwrap_or(0.0))
    }

    /// Every tick: the worker's news, drops that have gathered, the place in the file, the cover, and saving.
    pub(crate) fn tick_media(&mut self, ui: &MainWindow, now: Instant) {
        self.media_poll();
        if self.media.dropped_at.is_some_and(|at| now.duration_since(at) >= DROP_SETTLE) {
            self.media.dropped_at = None;
            let roots = std::mem::take(&mut self.media.drops);
            self.media_drop(roots);
        }
        let u = ui.global::<Ui>();
        // A pause holds whatever the engine says meanwhile.
        if self.media.paused && self.player.engine.is_some() {
            self.player.playing = false;
            self.player.loading = false;
        }
        if let Some((engine, _)) = self.player.engine.as_ref().filter(|(e, _)| e.is_file()) {
            let at = engine.position() as f32;
            // Four times a second is plenty for a bar a couple of hundred pixels long.
            if (at - self.media.shown_position).abs() >= 0.25 {
                self.media.shown_position = at;
                u.set_position(at);
                let text = media::clock(at as f64);
                u.set_position_text(if text.is_empty() { "0:00".into() } else { text.into() });
            }
            // The length, once the file is open (the tags may not have said, or a playlist's words were all we had).
            if let Some(len) = engine.duration().map(|d| d as f32) {
                if (u.get_length() - len).abs() > 0.5 {
                    u.set_length(len);
                    u.set_length_text(media::clock(len as f64).into());
                }
            }
        }
        if let Some(rx) = &self.media.cover_rx {
            if let Ok((key, picture)) = rx.try_recv() {
                self.media.cover_rx = None;
                if let (Some(picture), true) = (picture, self.media.cover_key.as_deref() == Some(key.as_str())) {
                    self.covers.images.insert(key, slint::Image::from_rgba8(picture));
                    self.show_now_playing_cover();
                }
            }
        }
        // The summary line: what's being brought in, or a message for a few seconds.
        let status = match (&self.media.job, &self.media.note) {
            (Some(job), _) if job.spec.scan => format!("Scanning… {} found", songs(job.seen)),
            (Some(job), _) if !job.spec.quiet => format!("Adding… {}", songs(job.seen)),
            (None, Some((text, until))) if now < *until => text.clone(),
            _ => String::new(),
        };
        if self.media.note.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.media.note = None;
        }
        if u.get_status() != status.as_str() {
            u.set_status(status.into());
        }
        if u.get_busy() != self.media.job.is_some() {
            u.set_busy(self.media.job.is_some());
        }
        if self.media.save_due.is_some_and(|due| now >= due) && self.media.job.is_none() {
            self.media_save();
        }
        // Test runs: once the songs are in, the row to play and the menu choices.
        if self.media.job.is_none() && self.media.waiting.is_empty() && self.media.dropped_at.is_none() {
            if let Some(i) = self.media.test_play.take() {
                self.media_play_row(i);
            }
        }
    }

    // MARK: Files over the window

    pub(crate) fn media_hover(&mut self, over: bool) {
        if let Some(ui) = self.media_ui() {
            ui.global::<Ui>().set_dropping(over);
        }
    }

    pub(crate) fn media_dropped(&mut self, path: PathBuf) {
        self.media_hover(false);
        self.media.drops.push(path);
        self.media.dropped_at = Some(Instant::now());
    }

    // MARK: Playlists

    /// Writes a new playlist holding `paths` to `file` (chosen by the person), and remembers it if it's outside
    /// Driftwave's own folder.
    fn media_make_playlist(&mut self, file: &Path, paths: &[String]) {
        self.media_write_list(file, paths);
        if !file.starts_with(self.paths.playlists()) {
            self.media.lib.remember_playlist(file);
            self.media_save_soon();
        }
        log(&format!("media: playlist saved {} ({} songs)", file.display(), paths.len()));
    }

    /// Deletes the playlist showing (its file; the songs stay in the library). The asking is done by the caller.
    fn media_delete_playlist(&mut self, file: &Path) {
        let name = list_name(file);
        if let Err(e) = std::fs::remove_file(file) {
            self.media_note(format!("That playlist couldn't be deleted ({e})."));
            return;
        }
        let gone = file.to_string_lossy().into_owned();
        self.media.lib.playlists.retain(|p| *p != gone);
        self.media_save_soon();
        self.media_show_list("");
        self.media_note(format!("{name} deleted."));
    }

    /// Adds the row's song to the playlist `file` (once).
    fn media_add_to(&mut self, file: &Path, row: usize) {
        let Some(path) = self.media.shown.get(row).cloned() else { return };
        let mut paths = self.media_read_list(file);
        if paths.contains(&path) {
            self.media_note(format!("That song is already in {}.", list_name(file)));
            return;
        }
        paths.push(path);
        self.media_write_list(file, &paths);
        self.media_note(format!("Added to {}.", list_name(file)));
    }

    /// Takes the row out: of the playlist showing, or of the library (the file itself is never touched).
    fn media_remove_row(&mut self, row: usize) {
        let Some(path) = self.media.shown.get(row).cloned() else { return };
        match self.media.view.clone() {
            Some(file) => {
                self.media.shown.remove(row);
                let paths = self.media.shown.clone();
                self.media_write_list(&file, &paths);
                self.media_rows();
            }
            None => {
                self.media.lib.remove(&HashSet::from([path.clone()]));
                self.media.missing.remove(&path);
                self.media.reindex();
                self.media_save_soon();
                self.media_show();
            }
        }
    }

    /// The songs that can't be found right now.
    fn media_gone(&self) -> HashSet<String> {
        self.media.lib.tracks.iter().filter(|t| !Path::new(&t.path).is_file()).map(|t| t.path.clone()).collect()
    }

    /// Takes every song that can't be found out of the library. The asking is done by the caller (`menu_run`): with
    /// a drive away, this is most of the library.
    fn media_remove_missing(&mut self) {
        let gone = self.media_gone();
        let n = self.media.lib.remove(&gone);
        self.media.missing.clear();
        self.media.reindex();
        self.media_save_soon();
        self.media_show();
        self.media_note(if n == 0 { "Every song is where it should be.".to_string() } else { format!("{} taken out of the library.", songs(n)) });
    }

    fn media_reveal(&self, row: usize) {
        let Some(path) = self.media.shown.get(row) else { return };
        if self.args.test_run() {
            return;
        }
        #[cfg(windows)]
        let _ = std::process::Command::new("explorer").arg(format!("/select,{path}")).spawn();
        #[cfg(target_os = "macos")]
        let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
        #[cfg(all(unix, not(target_os = "macos")))]
        let _ = std::process::Command::new("xdg-open").arg(Path::new(path).parent().unwrap_or(Path::new("/"))).spawn();
    }

    // MARK: The menu

    /// The library's part of the right-click menus: the row under the pointer first (when there is one), then the
    /// switch, bringing songs in, and the playlists.
    pub(crate) fn media_menu_items(&mut self, row: Option<usize>) -> Vec<Item> {
        let mut items = Vec::new();
        let lists = self.media_playlists();
        let row = row.filter(|&i| i < self.media.shown.len() && self.media.source == "library");
        if let Some(i) = row {
            let path = &self.media.shown[i];
            let title = self.media.track(path).map(|t| t.shown_title()).unwrap_or_else(|| Track::from_path(Path::new(path)).shown_title());
            items.push(Item::action(format!("media:play:{i}"), format!("Play {title}")));
            let mut to: Vec<Item> = lists.iter().enumerate().filter(|(_, p)| self.media.view.as_ref() != Some(p)).map(|(k, p)| Item::action(format!("media:addto:{k}:{i}"), list_name(p))).collect();
            if !to.is_empty() {
                to.push(Item::Separator);
            }
            to.push(Item::action(format!("media:addnew:{i}"), "New Playlist…"));
            items.push(Item::sub("Add to Playlist", to));
            items.push(Item::action(format!("media:remove:{i}"), if self.media.view.is_some() { "Remove from This Playlist" } else { "Remove from Library" }));
            let show = if cfg!(target_os = "macos") { "Show in Finder" } else if cfg!(windows) { "Show in Explorer" } else { "Show Its Folder" };
            items.push(Item::action(format!("media:reveal:{i}"), show));
            items.push(Item::Separator);
        }
        let library = self.media.source == "library";
        items.push(Item::check("media:source:radio", "Radio", !library));
        items.push(Item::check("media:source:library", "Library", library));
        let mut lib = vec![
            Item::action("media:addfiles", "Add Files…"),
            Item::action("media:addfolder", "Add Folder…"),
            if self.media.job.is_some() { Item::action("media:cancel", "Stop Adding") } else { Item::action("media:scan", "Scan for Media") },
            Item::Separator,
            Item::check("media:list:all", "All Music", self.media.view.is_none()),
        ];
        lib.extend(lists.iter().enumerate().map(|(k, p)| Item::check(format!("media:list:{k}"), list_name(p), self.media.view.as_ref() == Some(p))));
        lib.push(Item::Separator);
        lib.push(Item::action("media:save", "Save as Playlist…"));
        lib.push(Item::action("media:new", "New Empty Playlist…"));
        lib.push(Item::action("media:import", "Import Playlist…"));
        if self.media.view.is_some() {
            lib.push(Item::action("media:delete", "Delete This Playlist…"));
        }
        lib.push(Item::Separator);
        lib.push(Item::action("media:prune", "Remove Songs That Can't Be Found"));
        items.push(Item::sub("Music Library", lib));
        items
    }

    /// Carries out one of the menu's choices that needs no dialog (`menu_run` handles those that do).
    fn media_menu_do(&mut self, what: &str, a: Option<&str>, b: Option<&str>) {
        let lists = self.media_playlists();
        let num = |s: Option<&str>| s.and_then(|v| v.parse::<usize>().ok());
        match what {
            "play" => {
                if let Some(i) = num(a) {
                    self.media_play_row(i);
                }
            }
            "addto" => {
                if let (Some(file), Some(row)) = (num(a).and_then(|k| lists.get(k).cloned()), num(b)) {
                    self.media_add_to(&file, row);
                }
            }
            "remove" => {
                if let Some(i) = num(a) {
                    self.media_remove_row(i);
                }
            }
            "reveal" => {
                if let Some(i) = num(a) {
                    self.media_reveal(i);
                }
            }
            "source" => self.media_source(a.unwrap_or("radio")),
            "scan" => self.media_scan(),
            "cancel" => self.media_cancel(),
            "list" => {
                let path = num(a).and_then(|k| lists.get(k)).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
                if self.media.source != "library" {
                    self.media_source("library");
                }
                self.media_show_list(&path);
            }
            _ => {}
        }
    }
}

fn row_of(t: &Track, missing: bool) -> MediaRow {
    MediaRow { title: t.shown_title().into(), artist: t.artist.trim().into(), album: t.album.trim().into(), time: media::clock(t.seconds).into(), missing }
}

/// Songs and playlists picked with the system's dialog, brought in as if dropped.
pub(crate) fn add_files(app: &Rc<RefCell<App>>) {
    if app.borrow().args.test_run() {
        return;
    }
    let mut all: Vec<&str> = media::EXTENSIONS.to_vec();
    all.extend(media::PLAYLIST_EXTENSIONS);
    let picked = rfd::FileDialog::new().set_title("Add Songs").add_filter("Songs and playlists", &all).pick_files();
    if let Some(files) = picked.filter(|f| !f.is_empty()) {
        app.borrow_mut().media_drop(files);
    }
}

/// A folder of music, picked with the system's dialog.
pub(crate) fn add_folder(app: &Rc<RefCell<App>>) {
    if app.borrow().args.test_run() {
        return;
    }
    if let Some(dir) = rfd::FileDialog::new().set_title("Add a Folder of Music").set_directory(driftwave_core::storage::music_dir()).pick_folder() {
        app.borrow_mut().media_add_folder(dir);
    }
}

/// Where a new playlist goes: asked for with the system's dialog, starting in Driftwave's Playlists folder. Test runs
/// don't ask: "Test Playlist" there.
fn ask_playlist(app: &Rc<RefCell<App>>, suggested: &str) -> Option<PathBuf> {
    let (dir, test) = {
        let a = app.borrow();
        (a.paths.playlists(), a.args.test_run())
    };
    let _ = std::fs::create_dir_all(&dir);
    if test {
        return Some(driftwave_core::playlist::file_names::unique_file_path(&dir, "Test Playlist", "m3u8"));
    }
    let picked = rfd::FileDialog::new().set_title("Save Playlist").set_directory(&dir).set_file_name(format!("{suggested}.m3u8")).add_filter("Playlist", &["m3u8"]).save_file()?;
    Some(if picked.extension().is_some_and(|e| e.eq_ignore_ascii_case("m3u8")) { picked } else { picked.with_extension("m3u8") })
}

/// The list showing, saved as a playlist of its own and shown.
pub(crate) fn save_playlist(app: &Rc<RefCell<App>>) {
    let (name, paths) = {
        let a = app.borrow();
        (a.media.view.as_deref().map(list_name).map(|n| format!("{n} copy")).unwrap_or_else(|| "My Playlist".into()), a.media.shown.clone())
    };
    if let Some(file) = ask_playlist(app, &name) {
        let mut a = app.borrow_mut();
        a.media_make_playlist(&file, &paths);
        a.media_show_list(&file.to_string_lossy());
        a.media_note(format!("Saved as {}.", list_name(&file)));
    }
}

pub(crate) fn empty_playlist(app: &Rc<RefCell<App>>) {
    if let Some(file) = ask_playlist(app, "New Playlist") {
        let mut a = app.borrow_mut();
        a.media_make_playlist(&file, &[]);
        a.media_show_list(&file.to_string_lossy());
    }
}

/// Playlists from elsewhere, picked with the system's dialog and imported as copies.
pub(crate) fn pick_playlist(app: &Rc<RefCell<App>>) {
    if app.borrow().args.test_run() {
        return;
    }
    let picked = rfd::FileDialog::new().set_title("Import a Playlist").add_filter("Playlists", &media::PLAYLIST_EXTENSIONS).pick_files();
    for file in picked.unwrap_or_default() {
        app.borrow_mut().media_import_playlist(&file);
    }
}

/// Carries out one of the library's menu choices (`media:…`). False if `id` isn't one.
pub(crate) fn menu_run(app: &Rc<RefCell<App>>, id: &str) -> bool {
    let Some(rest) = id.strip_prefix("media:") else { return false };
    let mut parts = rest.split(':');
    let (what, a, b) = (parts.next().unwrap_or(""), parts.next(), parts.next());
    match what {
        "addfiles" => add_files(app),
        "addfolder" => add_folder(app),
        "save" => save_playlist(app),
        "new" => empty_playlist(app),
        "import" => pick_playlist(app),
        // A new playlist holding the row's song.
        "addnew" => {
            let path = a.and_then(|v| v.parse::<usize>().ok()).and_then(|row| app.borrow().media.shown.get(row).cloned());
            if let Some(path) = path {
                if let Some(file) = ask_playlist(app, "New Playlist") {
                    let mut app = app.borrow_mut();
                    app.media_make_playlist(&file, &[path]);
                    app.media_rows();
                    app.media_note(format!("Added to {}.", list_name(&file)));
                }
            }
        }
        "delete" => {
            let (file, test) = {
                let a = app.borrow();
                (a.media.view.clone(), a.args.test_run())
            };
            let Some(file) = file else { return true };
            let sure = test
                || rfd::MessageDialog::new()
                    .set_level(rfd::MessageLevel::Warning)
                    .set_title("Delete Playlist")
                    .set_description(format!("Delete the playlist \"{}\"? Its songs stay in your library.", list_name(&file)))
                    .set_buttons(rfd::MessageButtons::OkCancelCustom("Delete".into(), "Cancel".into()))
                    .show()
                    == rfd::MessageDialogResult::Custom("Delete".into());
            if sure {
                app.borrow_mut().media_delete_playlist(&file);
            }
        }
        // Everything that can't be found, out of the library: said with its count first, since a drive that's away
        // makes that most of the library.
        "prune" => {
            let (gone, total, test) = {
                let a = app.borrow();
                (a.media_gone().len(), a.media.lib.tracks.len(), a.args.test_run())
            };
            if gone == 0 {
                app.borrow_mut().media_note("Every song is where it should be.".into());
                return true;
            }
            let sure = test
                || rfd::MessageDialog::new()
                    .set_level(rfd::MessageLevel::Warning)
                    .set_title("Remove Songs That Can't Be Found")
                    .set_description(format!(
                        "{} of your {} can't be found right now. If they're on a drive that isn't connected, cancel and connect it instead.\n\nRemove them from the library? The files themselves aren't touched.",
                        songs(gone),
                        songs(total)
                    ))
                    .set_buttons(rfd::MessageButtons::OkCancelCustom("Remove".into(), "Cancel".into()))
                    .show()
                    == rfd::MessageDialogResult::Custom("Remove".into());
            if sure {
                app.borrow_mut().media_remove_missing();
            }
        }
        _ => app.borrow_mut().media_menu_do(what, a, b),
    }
    true
}

/// Connects the `Media` global's callbacks. They run from the UI, so the app is free to borrow.
pub(crate) fn wire(app: &Rc<RefCell<App>>, ui: &MainWindow) {
    let u = ui.global::<Ui>();
    let a = app.clone();
    u.on_choose_source(move |s| a.borrow_mut().media_source(&s));
    let a = app.clone();
    u.on_show_list(move |p| a.borrow_mut().media_show_list(&p));
    let a = app.clone();
    u.on_play(move |i| a.borrow_mut().media_play_row(i.max(0) as usize));
    let a = app.clone();
    u.on_play_upcoming(move |i| {
        let mut app = a.borrow_mut();
        if let Some(at) = app.media.at {
            app.media.skipped = 0;
            app.media_start(at + 1 + i.max(0) as usize);
        }
    });
    let a = app.clone();
    u.on_toggle_pause(move || a.borrow_mut().media_toggle_pause());
    let a = app.clone();
    u.on_seek(move |s| a.borrow_mut().media_seek(s));
    let a = app.clone();
    u.on_previous(move || {
        a.borrow_mut().media_step(-1);
    });
    let a = app.clone();
    u.on_next(move || {
        a.borrow_mut().media_step(1);
    });
    let a = app.clone();
    u.on_scan(move || a.borrow_mut().media_scan());
    let a = app.clone();
    u.on_cancel(move || a.borrow_mut().media_cancel());
    // These open the system's dialogs, which run their own loop: from a timer, not from inside the click.
    let later = |f: fn(&Rc<RefCell<App>>)| {
        let a = app.clone();
        move || {
            let a = a.clone();
            slint::Timer::single_shot(Duration::from_millis(1), move || f(&a));
        }
    };
    u.on_add_files(later(add_files));
    u.on_add_folder(later(add_folder));
    u.on_save_playlist(later(save_playlist));
    u.on_new_playlist(later(empty_playlist));
    u.on_import_playlist(later(pick_playlist));
    let a = app.clone();
    u.on_row_menu(move |i| a.borrow_mut().media.menu_row = usize::try_from(i).ok());
    // The page's own menu button: the same menu a right-click gives.
    let a = app.clone();
    u.on_open_menu(move || {
        let a = a.clone();
        slint::Timer::single_shot(Duration::from_millis(1), move || super::full_menu::open(&a));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_times_read_naturally() {
        assert_eq!(grouped(7), "7");
        assert_eq!(grouped(1204), "1,204");
        assert_eq!(grouped(1_000_000), "1,000,000");
        assert_eq!(songs(1), "1 song");
        assert_eq!(songs(2400), "2,400 songs");
        assert_eq!(total_time(20.0), "");
        assert_eq!(total_time(42.0 * 60.0), "42 min");
        assert_eq!(total_time(3.0 * 3600.0 + 12.0 * 60.0), "3 h 12 min");
        assert_eq!(total_time(26.0 * 3600.0), "1 day 2 h");
        assert_eq!(total_time(98.0 * 3600.0), "4 days 2 h");
    }

    #[test]
    fn the_worker_reads_new_files_skips_known_ones_and_reports_missing() {
        let dir = std::env::temp_dir().join(format!("driftwave-media-worker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Not audio inside: unreadable, and counted as such.
        std::fs::write(dir.join("junk.mp3"), b"not audio").unwrap();
        let gone = dir.join("gone.mp3").to_string_lossy().into_owned();
        let known = HashMap::from([(gone.clone(), (10u64, 5i64))]);
        let (tx, rx) = mpsc::channel();
        bring_in(vec![dir.clone()], known, true, Arc::new(AtomicBool::new(false)), tx);
        let msgs: Vec<Msg> = rx.try_iter().collect();
        let Some(Msg::Done { unreadable, missing, stopped, blocked, absent }) = msgs.last() else { panic!("the worker always ends with Done") };
        assert_eq!((*unreadable, *stopped), (1, false));
        assert_eq!(missing, &vec![gone]);
        assert!(blocked.is_empty() && absent.is_empty());
        assert!(msgs.iter().all(|m| !matches!(m, Msg::Batch { tracks, .. } if !tracks.is_empty())));
        // Stopped before it starts: nothing read, and no claim about what's missing.
        let (tx, rx) = mpsc::channel();
        bring_in(vec![dir.clone()], HashMap::new(), true, Arc::new(AtomicBool::new(true)), tx);
        assert!(matches!(rx.try_iter().last(), Some(Msg::Done { unreadable: 0, stopped: true, .. })));
        // A place that isn't there (a drive that's away) is said, and nothing under it is called missing.
        let away = dir.join("not-plugged-in");
        let song = away.join("a.mp3").to_string_lossy().into_owned();
        let (tx, rx) = mpsc::channel();
        bring_in(vec![away.clone()], HashMap::from([(song.clone(), (1u64, 1i64))]), true, Arc::new(AtomicBool::new(false)), tx);
        let Some(Msg::Done { absent, missing, .. }) = rx.try_iter().last() else { panic!("Done") };
        assert_eq!(absent, vec![away.to_string_lossy().into_owned()]);
        assert_eq!(missing, vec![song], "its songs are missing for now, which keeps them in the library");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
