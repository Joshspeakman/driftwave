//! Your own music: the files Driftwave knows about, the folders it scans for them, and playlists.
//!
//! - The media library is `media.json`, apart from the stations' `library.json` (and from the station exchange).
//! - A track is its file: the path is its identity. Driftwave only ever reads media files.
//! - A file that can't be found (a drive that isn't plugged in, a folder that moved) stays in the library, marked
//!   missing by whoever lists it. Nothing is dropped because it couldn't be reached.
//! - Playlists are M3U8 files, wherever the person saves them: other players read them, and they can be shared.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The audio files Driftwave plays, by extension (lower case). Video isn't media here.
pub const EXTENSIONS: [&str; 11] = ["mp3", "m4a", "m4b", "aac", "flac", "wav", "wave", "aif", "aiff", "ogg", "oga"];

/// The playlist files Driftwave reads.
pub const PLAYLIST_EXTENSIONS: [&str; 3] = ["m3u8", "m3u", "pls"];

fn extension(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).map(str::to_lowercase).unwrap_or_default()
}

/// Whether `path` is an audio file by its name (hidden files and "._" resource forks aren't).
pub fn is_media(path: &Path) -> bool {
    let hidden = path.file_name().and_then(|n| n.to_str()).is_none_or(|n| n.starts_with('.'));
    !hidden && EXTENSIONS.contains(&extension(path).as_str())
}

/// Whether `path` is a playlist file by its name.
pub fn is_playlist(path: &Path) -> bool {
    PLAYLIST_EXTENSIONS.contains(&extension(path).as_str())
}

/// One audio file and what its tags say.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Track {
    /// The file, as an absolute path: the track's identity.
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    #[serde(rename = "albumArtist", skip_serializing_if = "String::is_empty")]
    pub album_artist: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub genre: String,
    #[serde(rename = "trackNo", skip_serializing_if = "is_zero")]
    pub track_no: u32,
    #[serde(rename = "discNo", skip_serializing_if = "is_zero")]
    pub disc_no: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub year: u32,
    /// Length in seconds; 0 when the file doesn't say.
    pub seconds: f64,
    pub codec: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub kbps: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub rate: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub channels: u32,
    /// The file's size and modification time (seconds since 1970) when it was read: a rescan reads it again only if
    /// either changed.
    pub size: u64,
    pub modified: i64,
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

impl Track {
    /// A track known only by its file (tags unread, or unreadable): titled by the file's name.
    pub fn from_path(path: &Path) -> Track {
        Track { path: path.to_string_lossy().into_owned(), ..Default::default() }
    }

    /// The title to show: the tag's, or the file's name without its extension.
    pub fn shown_title(&self) -> String {
        if !self.title.trim().is_empty() {
            return self.title.trim().to_string();
        }
        Path::new(&self.path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| self.path.clone())
    }

    /// "Artist - Title", or the title alone.
    pub fn shown_line(&self) -> String {
        let artist = self.artist.trim();
        if artist.is_empty() { self.shown_title() } else { format!("{artist} - {}", self.shown_title()) }
    }

    /// Whether the file is where the library says (false while its drive is away).
    pub fn exists(&self) -> bool {
        Path::new(&self.path).is_file()
    }
}

/// Seconds as a player writes them: `3:07`, `1:02:45`; empty for an unknown length.
pub fn clock(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return String::new();
    }
    let s = seconds.round() as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// How tracks are ordered in the library: by artist, album, disc, track, then title, ignoring case. A file with no
/// artist or album to go by keeps its folder's order instead: its folder stands in for the album, its name for the
/// title.
pub fn library_order(a: &Track, b: &Track) -> std::cmp::Ordering {
    let key = |t: &Track| {
        let artist = if t.album_artist.trim().is_empty() { t.artist.trim().to_lowercase() } else { t.album_artist.trim().to_lowercase() };
        let album = t.album.trim().to_lowercase();
        if artist.is_empty() && album.is_empty() {
            let p = Path::new(&t.path);
            let folder = p.parent().map(|d| d.to_string_lossy().to_lowercase()).unwrap_or_default();
            let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            return (artist, folder, 0, 0, name, t.path.clone());
        }
        (artist, album, t.disc_no, t.track_no, t.shown_title().to_lowercase(), t.path.clone())
    };
    key(a).cmp(&key(b))
}

/// Everything saved about your music.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaLibrary {
    pub version: u32,
    /// Every track imported, in library order.
    pub tracks: Vec<Track>,
    /// The folders "Scan for Media" looks in.
    pub folders: Vec<String>,
    /// Playlist files saved or opened, newest first.
    pub playlists: Vec<String>,
}

pub const VERSION: u32 = 1;

impl MediaLibrary {
    /// The library in `path`; empty if the file is missing or unreadable.
    pub fn load(path: &Path) -> MediaLibrary {
        fs::read(path).ok().and_then(|b| serde_json::from_slice::<MediaLibrary>(&b).ok()).unwrap_or_default()
    }

    /// Writes the library atomically: to `<path>.tmp` first, then renamed over the old file.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut doc = self.clone();
        doc.version = VERSION;
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        fs::write(&tmp, serde_json::to_vec(&doc).expect("the media library always serializes"))?;
        fs::rename(&tmp, path)
    }

    pub fn find(&self, path: &str) -> Option<&Track> {
        self.tracks.iter().find(|t| t.path == path)
    }

    /// Adds tracks, replacing any already known by the same path, and keeps the library in order. Returns how many
    /// were new.
    pub fn add(&mut self, tracks: Vec<Track>) -> usize {
        if tracks.is_empty() {
            return 0;
        }
        let incoming: HashSet<&str> = tracks.iter().map(|t| t.path.as_str()).collect();
        let before = self.tracks.len();
        self.tracks.retain(|t| !incoming.contains(t.path.as_str()));
        let replaced = before - self.tracks.len();
        let added = tracks.len();
        self.tracks.extend(tracks);
        self.tracks.sort_by(library_order);
        self.tracks.dedup_by(|a, b| a.path == b.path);
        added.saturating_sub(replaced)
    }

    /// Takes tracks out of the library (their files are untouched). Returns how many went.
    pub fn remove(&mut self, paths: &HashSet<String>) -> usize {
        let before = self.tracks.len();
        self.tracks.retain(|t| !paths.contains(&t.path));
        before - self.tracks.len()
    }

    /// Remembers a folder to scan (once), dropping any remembered folder inside it.
    pub fn add_folder(&mut self, folder: &Path) {
        let inside = |child: &Path, parent: &Path| child.starts_with(parent);
        if self.folders.iter().any(|f| inside(folder, Path::new(f))) {
            return;
        }
        self.folders.retain(|f| !inside(Path::new(f), folder));
        self.folders.push(folder.to_string_lossy().into_owned());
    }

    /// Remembers a playlist file, newest first.
    pub fn remember_playlist(&mut self, file: &Path) {
        let s = file.to_string_lossy().into_owned();
        self.playlists.retain(|p| *p != s);
        self.playlists.insert(0, s);
    }
}

/// The audio files under `roots` (files are taken as they are; folders are walked), in name order, without
/// following links out of a folder twice. `keep_going` is asked between folders: false stops the walk. `found` hears
/// of each file as it turns up.
pub fn walk(roots: &[PathBuf], keep_going: &dyn Fn() -> bool, found: &mut dyn FnMut(PathBuf)) {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut stack: Vec<PathBuf> = roots.iter().rev().cloned().collect();
    while let Some(next) = stack.pop() {
        if !keep_going() {
            return;
        }
        let Ok(meta) = fs::metadata(&next) else { continue };
        if meta.is_file() {
            if is_media(&next) {
                found(next);
            }
            continue;
        }
        if !meta.is_dir() || skipped_folder(&next) {
            continue;
        }
        // A link back into a folder already walked would never end.
        let real = fs::canonicalize(&next).unwrap_or_else(|_| next.clone());
        if !seen.insert(real) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&next) else { continue };
        let mut children: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        children.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
        stack.extend(children.into_iter().rev());
    }
}

/// Folders a scan doesn't go into: hidden ones, app bundles and packages (their sounds aren't your music).
fn skipped_folder(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
    let ext = extension(path);
    name.starts_with('.') || name == "node_modules" || matches!(ext.as_str(), "app" | "bundle" | "framework" | "photoslibrary" | "musiclibrary" | "tvlibrary")
}

// MARK: Playlists

/// A playlist as M3U8: `#EXTM3U`, then for each track its length and "Artist - Title", and its path. Paths inside the
/// playlist's own folder are written relative to it, so the folder can move; others are absolute.
pub fn write_m3u8(tracks: &[Track], playlist: &Path) -> String {
    let base = playlist.parent();
    let mut out = String::from("#EXTM3U\n");
    for t in tracks {
        let secs = if t.seconds > 0.0 { t.seconds.round() as i64 } else { -1 };
        out.push_str(&format!("#EXTINF:{secs},{}\n", t.shown_line().replace(['\n', '\r'], " ")));
        let p = Path::new(&t.path);
        let shown = match base.and_then(|b| p.strip_prefix(b).ok()) {
            Some(rel) => rel.to_string_lossy().replace('\\', "/"),
            None => t.path.clone(),
        };
        out.push_str(&shown);
        out.push('\n');
    }
    out
}

/// Saves `tracks` as the playlist file `playlist` (UTF-8), atomically.
pub fn save_playlist(tracks: &[Track], playlist: &Path) -> io::Result<()> {
    if let Some(dir) = playlist.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut tmp = playlist.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, write_m3u8(tracks, playlist))?;
    fs::rename(&tmp, playlist)
}

/// One entry of a playlist file: a file on this computer, with what the playlist says about it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlaylistEntry {
    pub path: PathBuf,
    /// From `#EXTINF` ("Artist - Title" or a title), if given.
    pub line: String,
    pub seconds: f64,
}

/// The local files a playlist names (M3U, M3U8 or PLS text), resolved against the playlist's folder. Links to
/// streams aren't media and are left out.
pub fn read_playlist(text: &str, playlist: &Path) -> Vec<PlaylistEntry> {
    let base = playlist.parent().map(Path::to_path_buf).unwrap_or_default();
    let text = text.trim_start_matches('\u{feff}');
    let resolve = |s: &str| -> Option<PathBuf> {
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        let lower = s.to_lowercase();
        if let Some(rest) = lower.strip_prefix("file://").map(|_| &s[7..]) {
            // file:///Users/me/a%20b.mp3, or file://localhost/…
            let rest = rest.strip_prefix("localhost").unwrap_or(rest);
            let decoded = percent_decode(rest);
            // Windows: file:///C:/Music/a.mp3
            let trimmed = decoded.strip_prefix('/').filter(|r| r.as_bytes().get(1) == Some(&b':')).unwrap_or(&decoded);
            return Some(PathBuf::from(trimmed));
        }
        if lower.contains("://") {
            return None;
        }
        let p = PathBuf::from(if cfg!(windows) { s.to_string() } else { s.replace('\\', "/") });
        Some(if p.is_absolute() { p } else { base.join(p) })
    };
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let pls = lines.first().is_some_and(|l| l.eq_ignore_ascii_case("[playlist]"));
    if pls {
        // File1=…, Title1=…, Length1=…
        let field = |name: &str, n: &str| -> Option<String> {
            lines.iter().find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim().eq_ignore_ascii_case(&format!("{name}{n}"))).then(|| v.trim().to_string())
            })
        };
        for l in &lines {
            let Some((k, v)) = l.split_once('=') else { continue };
            let k = k.trim();
            if k.len() > 4 && k[..4].eq_ignore_ascii_case("file") {
                let n = &k[4..];
                if let Some(path) = resolve(v) {
                    out.push(PlaylistEntry {
                        path,
                        line: field("Title", n).unwrap_or_default(),
                        seconds: field("Length", n).and_then(|s| s.parse::<f64>().ok()).filter(|s| *s > 0.0).unwrap_or(0.0),
                    });
                }
            }
        }
        return out;
    }
    let mut pending: Option<(f64, String)> = None;
    for l in lines {
        if let Some(info) = l.strip_prefix("#EXTINF:") {
            let (secs, title) = info.split_once(',').unwrap_or((info, ""));
            // "123 key=value,Title" in extended lists: the number comes first.
            let secs = secs.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).filter(|s| *s > 0.0).unwrap_or(0.0);
            pending = Some((secs, title.trim().to_string()));
            continue;
        }
        if l.starts_with('#') {
            continue;
        }
        let info = pending.take();
        if let Some(path) = resolve(l) {
            let (seconds, line) = info.unwrap_or_default();
            out.push(PlaylistEntry { path, line, seconds });
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
        match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(h), Some(l)) => {
                out.push(h * 16 + l);
                i += 3;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A track for a playlist entry the library doesn't know: the file, with the playlist's own words for it.
pub fn track_from_entry(e: &PlaylistEntry) -> Track {
    let mut t = Track::from_path(&e.path);
    t.seconds = e.seconds;
    match e.line.split_once(" - ") {
        Some((artist, title)) if !artist.trim().is_empty() && !title.trim().is_empty() => {
            t.artist = artist.trim().to_string();
            t.title = title.trim().to_string();
        }
        _ => t.title = e.line.trim().to_string(),
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_dir::TempDir;

    fn track(path: &str, artist: &str, album: &str, n: u32, title: &str) -> Track {
        Track { path: path.into(), artist: artist.into(), album: album.into(), track_no: n, title: title.into(), seconds: 187.4, ..Default::default() }
    }

    #[test]
    fn media_is_audio_by_name_and_never_hidden_files() {
        assert!(is_media(Path::new("/m/Song.MP3")));
        assert!(is_media(Path::new("/m/a.flac")));
        assert!(!is_media(Path::new("/m/._Song.mp3")), "a resource fork isn't a song");
        assert!(!is_media(Path::new("/m/film.mp4")), "video isn't media here");
        assert!(!is_media(Path::new("/m/notes.txt")));
        assert!(is_playlist(Path::new("/m/Mix.M3U8")));
        assert!(!is_playlist(Path::new("/m/a.mp3")));
    }

    #[test]
    fn titles_fall_back_to_the_file_name() {
        let t = Track::from_path(Path::new("/music/01 Blue Train.mp3"));
        assert_eq!(t.shown_title(), "01 Blue Train");
        assert_eq!(t.shown_line(), "01 Blue Train");
        let t = track("/a.mp3", "Coltrane", "Blue Train", 1, "Blue Train");
        assert_eq!(t.shown_line(), "Coltrane - Blue Train");
    }

    #[test]
    fn clock_writes_minutes_and_hours() {
        assert_eq!(clock(187.4), "3:07");
        assert_eq!(clock(3765.0), "1:02:45");
        assert_eq!(clock(0.0), "");
        assert_eq!(clock(f64::NAN), "");
    }

    #[test]
    fn adding_keeps_order_and_replaces_by_path() {
        let mut lib = MediaLibrary::default();
        let n = lib.add(vec![track("/b.mp3", "Zed", "A", 2, "Two"), track("/a.mp3", "Abe", "A", 1, "One"), track("/c.mp3", "Zed", "A", 1, "First")]);
        assert_eq!(n, 3);
        assert_eq!(lib.tracks.iter().map(|t| t.path.as_str()).collect::<Vec<_>>(), ["/a.mp3", "/c.mp3", "/b.mp3"]);
        // The same file again, retagged: replaced, not doubled.
        let n = lib.add(vec![track("/a.mp3", "Abe", "A", 1, "Uno")]);
        assert_eq!(n, 0);
        assert_eq!(lib.tracks.len(), 3);
        assert_eq!(lib.find("/a.mp3").unwrap().title, "Uno");
        assert_eq!(lib.remove(&HashSet::from(["/c.mp3".to_string()])), 1);
        assert_eq!(lib.tracks.len(), 2);
    }

    #[test]
    fn untagged_files_keep_their_folders_order() {
        let mut lib = MediaLibrary::default();
        let paths = ["/m/b/02 two.mp3", "/m/a/10 ten.mp3", "/m/b/01 one.mp3", "/m/a/09 nine.mp3"];
        lib.add(paths.iter().map(|p| Track::from_path(Path::new(p))).collect());
        assert_eq!(lib.tracks.iter().map(|t| t.path.as_str()).collect::<Vec<_>>(), ["/m/a/09 nine.mp3", "/m/a/10 ten.mp3", "/m/b/01 one.mp3", "/m/b/02 two.mp3"]);
    }

    #[test]
    fn the_library_round_trips_and_a_missing_file_is_empty() {
        let dir = TempDir::new("media-library");
        let file = dir.path().join("media.json");
        assert_eq!(MediaLibrary::load(&file), MediaLibrary::default());
        let mut lib = MediaLibrary::default();
        lib.add(vec![track("/a.mp3", "Abe", "A", 1, "One")]);
        lib.add_folder(Path::new("/music"));
        lib.remember_playlist(Path::new("/lists/Mix.m3u8"));
        lib.save(&file).unwrap();
        let back = MediaLibrary::load(&file);
        assert_eq!(back.tracks, lib.tracks);
        assert_eq!(back.folders, ["/music"]);
        assert_eq!(back.playlists, ["/lists/Mix.m3u8"]);
        assert_eq!(back.version, VERSION);
    }

    #[test]
    fn folders_are_remembered_once_and_swallow_their_children() {
        let mut lib = MediaLibrary::default();
        lib.add_folder(Path::new("/music/jazz"));
        lib.add_folder(Path::new("/music/jazz"));
        lib.add_folder(Path::new("/music/jazz/bebop"));
        assert_eq!(lib.folders, ["/music/jazz"]);
        lib.add_folder(Path::new("/music"));
        assert_eq!(lib.folders, ["/music"]);
    }

    #[test]
    fn walking_finds_audio_in_order_and_skips_hidden_folders_and_bundles() {
        let dir = TempDir::new("media-walk");
        let root = dir.path();
        for f in ["b/2.mp3", "b/1.flac", "a/x.m4a", "a/cover.jpg", ".hidden/h.mp3", "Thing.app/Contents/beep.wav", "top.ogg", "a/._x.m4a"] {
            let p = root.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"x").unwrap();
        }
        let mut found = Vec::new();
        walk(&[root.to_path_buf()], &|| true, &mut |p| found.push(p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/")));
        assert_eq!(found, ["a/x.m4a", "b/1.flac", "b/2.mp3", "top.ogg"]);
        // Stopped before it starts: nothing.
        let mut none = 0;
        walk(&[root.to_path_buf()], &|| false, &mut |_| none += 1);
        assert_eq!(none, 0);
        // A file given directly is taken as it is.
        let mut one = Vec::new();
        walk(&[root.join("b/2.mp3")], &|| true, &mut |p| one.push(p));
        assert_eq!(one.len(), 1);
    }

    #[test]
    fn m3u8_round_trips_with_relative_paths_inside_the_playlists_folder() {
        let list = Path::new("/music/lists/Mix.m3u8");
        let tracks = vec![track("/music/lists/sub/a b.mp3", "Abe", "A", 1, "One"), track("/elsewhere/c.flac", "", "", 0, "")];
        let text = write_m3u8(&tracks, list);
        assert_eq!(text, "#EXTM3U\n#EXTINF:187,Abe - One\nsub/a b.mp3\n#EXTINF:187,c\n/elsewhere/c.flac\n");
        let back = read_playlist(&text, list);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].path, PathBuf::from("/music/lists/sub/a b.mp3"));
        assert_eq!(back[0].line, "Abe - One");
        assert_eq!(back[0].seconds, 187.0);
        assert_eq!(back[1].path, PathBuf::from("/elsewhere/c.flac"));
        let t = track_from_entry(&back[0]);
        assert_eq!((t.artist.as_str(), t.title.as_str()), ("Abe", "One"));
    }

    #[test]
    fn playlists_read_plain_m3u_file_links_and_pls_and_leave_streams_out() {
        let list = Path::new("/lists/x.m3u");
        let text = "\u{feff}# a comment\nsong.mp3\nhttp://example.com/stream\nfile:///Users/me/My%20Music/b.mp3\n";
        let got = read_playlist(text, list);
        assert_eq!(got.iter().map(|e| e.path.clone()).collect::<Vec<_>>(), [PathBuf::from("/lists/song.mp3"), PathBuf::from("/Users/me/My Music/b.mp3")]);
        let pls = "[playlist]\nFile1=/m/a.mp3\nTitle1=Abe - One\nLength1=200\nFile2=http://example.com/live\nNumberOfEntries=2\n";
        let got = read_playlist(pls, Path::new("/lists/x.pls"));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0], PlaylistEntry { path: PathBuf::from("/m/a.mp3"), line: "Abe - One".into(), seconds: 200.0 });
    }
}
