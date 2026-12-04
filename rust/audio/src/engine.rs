//! The player: one connection carries audio and titles; decoded audio goes to the output queue, and
//! titles are pinned to the queue position where they occur, so a title changes when that audio is
//! heard (not when the metadata arrives, seconds early).
//!
//! State comes from the output buffer, not the socket: a dropped connection that reconnects before
//! the buffer runs dry never shows as "loading".

use crate::analysis::{Analyzer, Meters};
use crate::decode::{self, BitrateMeter, FrameDecoder, FrameSplitter, PcmBlock};
use crate::hls;
use crate::net::{self, Connection};
use crate::output::{self, OutputShared};
use crate::resample::Resampler;
use driftwave_core::icy::{self, IcyEvent, IcyParser, RecordableFormat};
use driftwave_core::ogg::OggCommentReader;
use driftwave_core::playlist;
use driftwave_core::recording::{RecorderConfig, RecorderEvent, RecordingMode, SegmentRecorder};
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use url::Url;

/// A station starts once this much audio is queued (its first cushion against a poor connection). Measured on ten
/// stations (2026-12-03): servers send several seconds at once on connect, so 5 s starts about as soon as 1.5 s did.
pub const START_SECONDS: f64 = 5.0;
/// After a second dropout within DROPOUT_WINDOW the cushion grows to the next of these, for the rest of that
/// station: a connection that keeps dropping out will again. (Not after one: growing makes that dropout's own
/// silence longer, and one blackout says little about the connection.) A live stream can't be read ahead of the station, so a bigger cushion only
/// comes from waiting longer once; the data a stall held back then arrives at once and keeps it full.
/// Capped at 15 s: on a connection slower than the stream every refill is a silence, and a longer one is worse.
pub const GROW_SECONDS: [f64; 2] = [10.0, 15.0];
const DROPOUT_WINDOW: Duration = Duration::from_secs(180);
/// Stop reading ahead beyond this (catch-up after a stall, bursts, HLS). Must stay above the biggest cushion, or
/// the cushion could never fill (a test checks).
const MAX_BUFFER_SECONDS: f64 = 30.0;
/// Reconnect attempts in a row before giving up.
const RECONNECTS: u32 = 5;
/// A file starts as soon as a little of it is queued: it's all there already.
const FILE_START_SECONDS: f64 = 0.1;

#[derive(Debug, Clone, PartialEq)]
pub enum PlayState {
    Loading,
    Playing,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    State(PlayState),
    /// A connection is up. `titles`: the server sends ICY titles. `kind`: how it's decoded.
    Connected { titles: bool, format: Option<RecordableFormat>, kind: String },
    /// The stream's own format changed: its decoded rate and channels (before conversion to the
    /// output device), and its bitrate when known.
    Format(StreamFormat),
    /// A title is now audible; `at` is the playback position in seconds.
    NowPlaying { title: String, at: f64 },
    Recorder(RecorderEvent),
    Saved(PathBuf),
    SaveFailed(String),
    Info(String),
    /// A file played to its end (radio never ends: it fails).
    Ended,
}

/// What the station sends, as decoded (HE-AAC reports its full rate and its stereo).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamFormat {
    pub rate: u32,
    pub channels: u16,
    /// From `icy-br`, the HLS variant's bandwidth, or the frame headers.
    pub kbps: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// A test run: the output stays silent whatever volume and mute say.
    pub silent: bool,
    pub user_agent: String,
    pub recorder: RecorderConfig,
    /// Temporary recordings.
    pub recording_dir: PathBuf,
    /// Where finished tracks are saved ("Save All Tracks").
    pub track_dir: PathBuf,
    pub station_name: String,
    /// Peek at links with unknown content types in case they're playlists (local stations).
    pub probe_playlists: bool,
    /// The first cushion, if not START_SECONDS (tests measure others).
    pub start_seconds: Option<f64>,
    /// Keep the cushion at its start size after dropouts (tests compare).
    pub fixed_buffer: bool,
}

pub(crate) struct Timeline {
    /// Frames pushed to the output so far.
    pushed: AtomicU64,
    /// (frame position, title), in order.
    markers: Mutex<VecDeque<(u64, String)>>,
    /// The stream thread has given up (or was stopped).
    ended: AtomicBool,
    failure: Mutex<Option<String>>,
    /// Decoded rate and channels of the newest block, and the best bitrate known.
    pub(crate) format: Mutex<Option<(u32, u16)>>,
    pub(crate) kbps: Mutex<Option<u32>>,
    /// A file (file.rs), not a stream: it starts at once, can be paused and moved, and ends.
    file: bool,
    /// The file played through to its end.
    pub(crate) finished: AtomicBool,
    /// The file's length in seconds, if it says.
    pub(crate) duration: Mutex<Option<f64>>,
    /// Where in the file the output's frame count was last pinned: (seconds, frames played then). A seek moves it.
    pub(crate) position: Mutex<(f64, u64)>,
    /// A place asked for (seconds), waiting for the file's thread.
    pub(crate) seek: Mutex<Option<f64>>,
    /// Seconds queued before playing starts (or starts again after a dropout), and whether dropouts grow it.
    target: Mutex<f64>,
    grow: bool,
}

impl Timeline {
    fn stream_format(&self) -> Option<StreamFormat> {
        let (rate, channels) = (*self.format.lock().unwrap())?;
        Some(StreamFormat { rate, channels, kbps: *self.kbps.lock().unwrap() })
    }
}

pub struct Engine {
    output: Arc<OutputShared>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    analyzer: Mutex<Analyzer>,
    timeline: Arc<Timeline>,
}

impl Engine {
    /// Starts playing `url`. Events arrive on the returned receiver.
    pub fn play(url: &str, config: EngineConfig) -> (Engine, Receiver<Event>) {
        let url = url.to_string();
        let silent = config.silent;
        let start = config.start_seconds.unwrap_or(START_SECONDS).clamp(0.1, MAX_BUFFER_SECONDS - 1.0);
        let grow = !config.fixed_buffer;
        Engine::start(silent, false, start, grow, move |output, stop, timeline, tx| {
            let mut s = Stream { config, output, stop, timeline, tx, tracks: HashMap::new(), icy_br: None };
            s.run(&url)
        })
    }

    /// Starts playing the audio file at `path`. It can be paused and moved (`set_paused`, `seek`), and
    /// `Event::Ended` says when it has played through. `silent`: a test run, as in [`EngineConfig`].
    pub fn play_file(path: &std::path::Path, silent: bool) -> (Engine, Receiver<Event>) {
        let path = path.to_path_buf();
        Engine::start(silent, true, FILE_START_SECONDS, false, move |output, stop, timeline, tx| crate::file::run(&path, &output, &timeline, &stop, &tx))
    }

    fn start(
        silent: bool,
        file: bool,
        target: f64,
        grow: bool,
        source: impl FnOnce(Arc<OutputShared>, Arc<AtomicBool>, Arc<Timeline>, Sender<Event>) -> Result<(), String> + Send + 'static,
    ) -> (Engine, Receiver<Event>) {
        let (tx, rx) = mpsc::channel();
        let output = output::start(silent);
        let stop = Arc::new(AtomicBool::new(false));
        let timeline = Arc::new(Timeline {
            pushed: AtomicU64::new(0),
            markers: Mutex::new(VecDeque::new()),
            ended: AtomicBool::new(false),
            failure: Mutex::new(None),
            format: Mutex::new(None),
            kbps: Mutex::new(None),
            file,
            finished: AtomicBool::new(false),
            duration: Mutex::new(None),
            position: Mutex::new((0.0, 0)),
            seek: Mutex::new(None),
            target: Mutex::new(target),
            grow,
        });
        let _ = tx.send(Event::Info(format!(
            "output {} at {} Hz, {} ch{}",
            output.device_name.lock().unwrap(),
            output.rate,
            output.channels,
            if silent { ", silent (test run)" } else { "" }
        )));
        let mut threads = Vec::new();
        {
            let (output, stop, timeline, tx) = (output.clone(), stop.clone(), timeline.clone(), tx.clone());
            threads.push(thread::Builder::new().name("driftwave-stream".into()).spawn(move || {
                // A reader or decoder that panics on damaged data fails this stream or file, rather than leaving it
                // "loading" for ever.
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source(output, stop, timeline.clone(), tx)));
                match ran {
                    Ok(Ok(())) => {}
                    Ok(Err(message)) => *timeline.failure.lock().unwrap() = Some(message),
                    Err(_) => *timeline.failure.lock().unwrap() = Some("This couldn't be played: its data is damaged.".into()),
                }
                timeline.ended.store(true, Ordering::Relaxed);
            }).expect("stream thread"));
        }
        {
            let (output, stop, timeline) = (output.clone(), stop.clone(), timeline.clone());
            threads.push(thread::Builder::new().name("driftwave-control".into()).spawn(move || control(output, stop, timeline, tx)).expect("control thread"));
        }
        (Engine { output, stop, threads, analyzer: Mutex::new(Analyzer::new()), timeline }, rx)
    }

    /// Pauses a file (fading out) or carries on (fading in). Radio is live: stop it instead.
    pub fn set_paused(&self, on: bool) {
        if self.timeline.file {
            self.output.set_paused(on);
        }
    }

    pub fn is_paused(&self) -> bool {
        self.output.is_paused()
    }

    /// Whether this is a file (it has a place and may have a length) rather than a stream.
    pub fn is_file(&self) -> bool {
        self.timeline.file
    }

    /// Moves a file to `seconds` from its start.
    pub fn seek(&self, seconds: f64) {
        if self.timeline.file {
            *self.timeline.seek.lock().unwrap() = Some(seconds.max(0.0));
        }
    }

    /// Where a file is, in seconds from its start (a place asked for counts at once). For a stream: the time played.
    pub fn position(&self) -> f64 {
        if let Some(to) = *self.timeline.seek.lock().unwrap() {
            return to;
        }
        let (base, at) = *self.timeline.position.lock().unwrap();
        let at_most = self.timeline.duration.lock().unwrap().unwrap_or(f64::MAX);
        (base + self.output.played_frames().saturating_sub(at) as f64 / self.output.rate as f64).min(at_most)
    }

    /// A file's length in seconds, once it's open and if it says.
    pub fn duration(&self) -> Option<f64> {
        *self.timeline.duration.lock().unwrap()
    }

    /// The stream's own format, once audio has been decoded.
    pub fn format(&self) -> Option<StreamFormat> {
        self.timeline.stream_format()
    }

    pub fn set_volume(&self, v: f32) {
        self.output.set_volume(v);
    }

    pub fn set_muted(&self, m: bool) {
        self.output.set_muted(m);
    }

    pub fn played_seconds(&self) -> f64 {
        self.output.played_frames() as f64 / self.output.rate as f64
    }

    pub fn buffered_seconds(&self) -> f64 {
        self.output.buffered_seconds()
    }

    /// The cushion playing waits for now (it grows after dropouts).
    pub fn buffer_target(&self) -> f64 {
        *self.timeline.target.lock().unwrap()
    }

    pub fn underruns(&self) -> u64 {
        self.output.underruns()
    }

    /// Levels and spectrum of what's playing (before volume and mute).
    /// The last `frames` frames playing (interleaved, before volume and mute), with their channel count
    /// and rate: the waveform for oscilloscope-style visualizers. At most `output::TAP_FRAMES` frames.
    pub fn scope(&self, frames: usize) -> (Vec<f32>, usize, u32) {
        (self.output.tap(frames), self.output.channels, self.output.rate)
    }

    pub fn meters(&self, bands: usize) -> Meters {
        let tap = self.output.tap(crate::analysis::FFT_SIZE);
        self.analyzer.lock().unwrap().measure(&tap, self.output.channels, self.output.rate, bands)
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.output.stop();
        for t in self.threads.drain(..) {
            // The stream thread may be blocked in a read; it ends with its socket's timeout.
            let deadline = Instant::now() + Duration::from_millis(500);
            while !t.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Drives the state from the output buffer, and announces titles when playback reaches them.
fn control(output: Arc<OutputShared>, stop: Arc<AtomicBool>, timeline: Arc<Timeline>, tx: Sender<Event>) {
    let mut state = PlayState::Loading;
    let _ = tx.send(Event::State(state.clone()));
    let mut current: Option<String> = None;
    let mut format: Option<StreamFormat> = None;
    let mut last_dropout: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        if let Some(f) = timeline.stream_format().filter(|f| Some(*f) != format) {
            format = Some(f);
            let _ = tx.send(Event::Format(f));
        }
        let buffered = output.buffered_seconds();
        let ended = timeline.ended.load(Ordering::Relaxed);
        let start = *timeline.target.lock().unwrap();
        let next = match state {
            PlayState::Loading if buffered >= start || (ended && buffered > 0.0) => PlayState::Playing,
            PlayState::Playing if output.buffered_frames() == 0 && !ended => PlayState::Loading,
            ref s => s.clone(),
        };
        let next = if ended && output.buffered_frames() == 0 {
            match timeline.failure.lock().unwrap().clone() {
                Some(m) => PlayState::Failed(m),
                // A file that played through has ended; nothing has failed.
                None if timeline.finished.load(Ordering::Relaxed) => {
                    let _ = tx.send(Event::Ended);
                    break;
                }
                None => PlayState::Failed("The station stopped sending audio.".into()),
            }
        } else {
            next
        };
        if next != state {
            // A second dropout soon after another: wait for a bigger cushion this time, and keep it.
            if state == PlayState::Playing && next == PlayState::Loading && timeline.grow {
                if last_dropout.is_some_and(|t| t.elapsed() < DROPOUT_WINDOW) {
                    let mut t = timeline.target.lock().unwrap();
                    if let Some(g) = GROW_SECONDS.iter().copied().find(|&g| g > *t) {
                        *t = g;
                        let _ = tx.send(Event::Info(format!("buffer {g:.0} s after repeated dropouts")));
                    }
                }
                last_dropout = Some(Instant::now());
            }
            output.set_running(next == PlayState::Playing);
            let _ = tx.send(Event::State(next.clone()));
            let failed = matches!(next, PlayState::Failed(_));
            state = next;
            if failed {
                break;
            }
        }
        let played = output.played_frames();
        loop {
            let due = {
                let mut m = timeline.markers.lock().unwrap();
                match m.front() {
                    Some((at, _)) if *at <= played => m.pop_front(),
                    _ => None,
                }
            };
            let Some((at, title)) = due else { break };
            // A reconnect announces the same song again: keep the one we have.
            if current.as_deref() != Some(title.as_str()) {
                let _ = tx.send(Event::NowPlaying { title: title.clone(), at: at as f64 / output.rate as f64 });
                current = Some(title);
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

struct Stream {
    config: EngineConfig,
    output: Arc<OutputShared>,
    stop: Arc<AtomicBool>,
    timeline: Arc<Timeline>,
    tx: Sender<Event>,
    /// Recorded tracks: id → (title, temporary file, format).
    tracks: HashMap<uuid::Uuid, (String, Option<PathBuf>)>,
    /// The bitrate the station states (`icy-br`), if any.
    icy_br: Option<u32>,
}

/// What a connection carries.
enum Kind {
    Frames(RecordableFormat),
    /// A container symphonia reads: Ogg (Vorbis, FLAC) or native FLAC.
    Pipe(Container),
    Hls,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Container {
    Ogg,
    Flac,
}

/// Decodes whole frames to the output, converting rate and channels.
struct Sink {
    decoder: Box<dyn FrameDecoder>,
    resampler: Option<Resampler>,
    errors: u32,
    format: RecordableFormat,
    meter: BitrateMeter,
}

impl Sink {
    fn new(format: RecordableFormat) -> Sink {
        Sink { decoder: decode::for_format(format), resampler: None, errors: 0, format, meter: BitrateMeter::default() }
    }

    fn reset(&mut self) {
        self.decoder.reset();
        if let Some(r) = self.resampler.as_mut() {
            r.reset();
        }
    }
}

impl Stream {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn send(&self, e: Event) {
        let _ = self.tx.send(e);
    }

    fn push_block(&self, resampler: &mut Option<Resampler>, b: &PcmBlock) {
        s_push(self.output.clone(), self.timeline.clone(), self.stop.clone(), resampler, b);
    }

    fn decode_frames(&self, sink: &mut Sink, frames: Vec<Vec<u8>>) -> Result<(), String> {
        // Without a stated bitrate, measure it from the frames.
        let stated = self.icy_br.is_some();
        for f in &frames {
            if !stated {
                sink.meter.add(sink.format, f);
            }
        }
        if !stated {
            if let Some(k) = sink.meter.kbps() {
                let mut kb = self.timeline.kbps.lock().unwrap();
                if kb.is_none_or(|old| old.abs_diff(k) >= 4) {
                    *kb = Some(k);
                }
            }
        }
        for f in frames {
            match sink.decoder.decode(&f) {
                Ok(blocks) => {
                    sink.errors = 0;
                    for b in blocks {
                        self.push_block(&mut sink.resampler, &b);
                    }
                }
                Err(e) => {
                    sink.errors += 1;
                    if sink.errors > 50 {
                        return Err(format!("The stream could not be decoded ({e})."));
                    }
                }
            }
        }
        Ok(())
    }

    fn mark_title(&self, title: &str) {
        let title = title.trim();
        if title.is_empty() {
            return;
        }
        let at = self.timeline.pushed.load(Ordering::Relaxed);
        self.timeline.markers.lock().unwrap().push_back((at, title.to_string()));
    }

    fn recorder_events(&mut self, events: Vec<RecorderEvent>) {
        for e in events {
            match &e {
                RecorderEvent::Started { id, title, file, .. } => {
                    self.tracks.insert(*id, (title.clone(), file.clone()));
                }
                RecorderEvent::Finished { id, state, .. } => {
                    // "Save All Tracks": save, then drop the temporary file. (Deciding per track is the
                    // app's job; the recorder already deleted discarded ones.)
                    let track = self.tracks.remove(id);
                    let save_all = self.config.recorder.mode == RecordingMode::Everything;
                    if let (true, true, Some((title, Some(file)))) = (state.is_recorded(), save_all, track) {
                        match crate::save::save_track(&file, &title, &self.config.station_name, &self.config.track_dir) {
                            Ok(p) => {
                                let _ = std::fs::remove_file(&file);
                                self.send(Event::Saved(p));
                            }
                            Err(err) => self.send(Event::SaveFailed(err)),
                        }
                    }
                }
            }
            self.send(Event::Recorder(e));
        }
    }

    /// Follows playlist links (by extension, or by content type when probing) to the stream itself.
    fn resolve(&self, url: &str) -> Result<(Url, Option<Connection>), String> {
        let mut url = Url::parse(url.trim()).map_err(|_| "The stream address is not valid.".to_string())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("The stream address is not valid.".into());
        }
        for _ in 0..3 {
            if url.path().to_ascii_lowercase().ends_with(".m3u8") {
                return Ok((url, None));
            }
            let by_ext = playlist::looks_like_playlist(&url, None);
            if !by_ext && !self.config.probe_playlists {
                return Ok((url, None));
            }
            let conn = net::open(&url, &self.config.user_agent, true, net::STREAM_READ_TIMEOUT).map_err(|e| e.to_string())?;
            let ct = conn.content_type.clone();
            if is_hls_type(ct.as_deref()) {
                return Ok((conn.url.clone(), None));
            }
            if !playlist::looks_like_playlist(&conn.url, ct.as_deref()) {
                return Ok((conn.url.clone(), Some(conn))); // a plain stream: keep the connection
            }
            let mut body = Vec::new();
            let _ = conn.reader.take(65536).read_to_end(&mut body);
            let text = String::from_utf8_lossy(&body);
            match playlist::first_stream(&text, &conn.url) {
                Some(next) => url = next,
                None => return Ok((conn.url, None)),
            }
        }
        Ok((url, None))
    }

    fn run(&mut self, url: &str) -> Result<(), String> {
        let (url, mut first) = self.resolve(url)?;
        if url.path().to_ascii_lowercase().ends_with(".m3u8") {
            return hls::run(self_ref(self), &url);
        }
        let mut recorder: Option<SegmentRecorder> = None;
        let mut attempts = 0u32;
        let mut sink: Option<Sink> = None;
        let mut pipe: Option<ContainerPipe> = None;
        loop {
            if self.stopped() {
                return Ok(());
            }
            let conn = match first.take() {
                Some(c) => Ok(c),
                None => net::open(&url, &self.config.user_agent, true, net::STREAM_READ_TIMEOUT),
            };
            let conn = match conn {
                Ok(c) => c,
                Err(e) => {
                    attempts += 1;
                    if attempts > RECONNECTS {
                        return Err(e.to_string());
                    }
                    thread::sleep(Duration::from_millis(if attempts == 1 { 300 } else { 2000 }));
                    continue;
                }
            };
            if is_hls_type(conn.content_type.as_deref()) {
                return hls::run(self_ref(self), &conn.url);
            }
            let mut reader = conn.reader;
            let mut head = vec![0u8; 0];
            let kind = match kind_of(conn.content_type.as_deref()) {
                Some(k) => k,
                None => {
                    // Unknown type: sniff the first bytes.
                    head.resize(4096, 0);
                    let n = read_some(&mut reader, &mut head);
                    head.truncate(n);
                    sniff(&head).ok_or_else(|| "This station's stream format isn't supported.".to_string())?
                }
            };
            let format = match kind {
                Kind::Frames(f) => Some(f),
                _ => None,
            };
            let container = match kind {
                Kind::Pipe(c) => Some(c),
                _ => None,
            };
            let titles = conn.meta_int.is_some();
            self.icy_br = conn.bitrate;
            if conn.bitrate.is_some() {
                *self.timeline.kbps.lock().unwrap() = conn.bitrate;
            }
            let kind_name = match &kind {
                Kind::Frames(_) => sink.as_ref().map(|s| s.decoder.name()).unwrap_or_else(|| decode::for_format(format.unwrap()).name()).to_string(),
                Kind::Pipe(Container::Ogg) => "symphonia-ogg".to_string(),
                Kind::Pipe(Container::Flac) => "symphonia-flac".to_string(),
                Kind::Hls => "hls".to_string(),
            };
            self.send(Event::Connected { titles, format, kind: kind_name });
            if titles && recorder.is_none() {
                recorder = Some(SegmentRecorder::new(self.config.recorder, format, self.config.recording_dir.clone(), None));
            }
            let mut icy_parser = conn.meta_int.map(IcyParser::new);
            let mut splitter = format.map(FrameSplitter::new);
            match kind {
                Kind::Frames(f) => {
                    if sink.is_none() {
                        sink = Some(Sink::new(f));
                    } else if let Some(s) = sink.as_mut() {
                        s.reset();
                    }
                }
                Kind::Pipe(c) => {
                    // A new connection starts the container again (its headers come first), so it gets a new
                    // reader. The old one plays out what it was given before this one starts.
                    if let Some(old) = pipe.take() {
                        old.finish();
                    }
                    pipe = Some(ContainerPipe::start(c, self.output.clone(), self.timeline.clone(), self.stop.clone()));
                }
                Kind::Hls => unreachable!(),
            }
            // A container stream without a stated bitrate (FLAC usually): measured from what arrives.
            // Bytes per second of audio decoded, not per second of clock: a burst, or a file sent as fast as the network
            // goes, would read as a huge bitrate.
            let pushed_secs = |t: &Timeline, rate: u32| t.pushed.load(Ordering::Relaxed) as f64 / rate as f64;
            let mut measured = (container.is_some() && self.icy_br.is_none()).then(|| (Instant::now(), 0usize, pushed_secs(&self.timeline, self.output.rate)));
            let mut comments = OggCommentReader::new();
            let mut good_bytes = 0usize;
            let mut buf = vec![0u8; 16384];
            let mut pending = head;
            let result: Result<(), String> = loop {
                if self.stopped() {
                    break Ok(());
                }
                let data: Vec<u8> = if !pending.is_empty() {
                    std::mem::take(&mut pending)
                } else {
                    match reader.read(&mut buf) {
                        Ok(0) => break Ok(()),
                        Ok(n) => buf[..n].to_vec(),
                        Err(_) => break Ok(()),
                    }
                };
                good_bytes += data.len();
                if let Some((since, bytes, audio_at)) = measured.as_mut() {
                    *bytes += data.len();
                    let audio = pushed_secs(&self.timeline, self.output.rate) - *audio_at;
                    if since.elapsed().as_secs_f64() >= 3.0 && audio >= 2.0 {
                        *self.timeline.kbps.lock().unwrap() = Some((*bytes as f64 * 8.0 / 1000.0 / audio).round() as u32);
                        *since = Instant::now();
                        *bytes = 0;
                        *audio_at += audio;
                    }
                }
                if good_bytes > 256 * 1024 {
                    attempts = 0; // this connection worked
                }
                let events = match icy_parser.as_mut() {
                    Some(p) => p.feed(&data),
                    None => vec![IcyEvent::Audio(data)],
                };
                let mut failure: Option<String> = None;
                let mut pipe_stopped = false;
                for e in events {
                    match e {
                        IcyEvent::Audio(a) => {
                            if let Some(r) = recorder.as_mut() {
                                let ev = r.handle_audio(&a);
                                self.recorder_events(ev);
                            }
                            if let Some(o) = pipe.as_ref() {
                                if container == Some(Container::Ogg) {
                                    for (title, _) in comments.feed(&a) {
                                        self.mark_title(&title);
                                    }
                                }
                                if !o.feed(a) {
                                    // The reader stopped while the station still sends (a page it couldn't read):
                                    // without this the stream went silent for good. Its failure, if it gave one,
                                    // is reported below; otherwise this connection ends and a new one (with a new
                                    // reader) starts.
                                    pipe_stopped = true;
                                    break;
                                }
                            } else if let (Some(sp), Some(sk)) = (splitter.as_mut(), sink.as_mut()) {
                                let frames = sp.feed(&a);
                                if let Err(m) = self.decode_frames(sk, frames) {
                                    failure = Some(m);
                                    break;
                                }
                            }
                        }
                        IcyEvent::Metadata(m) => {
                            if let Some(title) = icy::stream_title(&m) {
                                if let Some(r) = recorder.as_mut() {
                                    let ev = r.handle_title(&title);
                                    self.recorder_events(ev);
                                }
                                self.mark_title(&title);
                            }
                        }
                    }
                }
                if let Some(m) = failure.or_else(|| pipe.as_ref().and_then(|p| p.failure())) {
                    break Err(m);
                }
                if pipe_stopped {
                    break Ok(());
                }
            };
            result?;
            if let Some(r) = recorder.as_mut() {
                let ev = r.stream_ended();
                self.recorder_events(ev);
            }
            if self.stopped() {
                return Ok(());
            }
            attempts += 1;
            if attempts > RECONNECTS {
                return Err("The stream was interrupted.".into());
            }
            self.send(Event::Info(format!("reconnecting ({attempts})")));
            thread::sleep(Duration::from_millis(if attempts == 1 { 200 } else { 1500 }));
        }
    }
}

/// HLS needs the stream's helpers; this hands them over without exposing `Stream`.
fn self_ref(s: &mut Stream) -> hls::Host<'_> {
    hls::Host {
        user_agent: &s.config.user_agent,
        stop: &s.stop,
        tx: &s.tx,
        push: Box::new(|resampler, block| s_push(s.output.clone(), s.timeline.clone(), s.stop.clone(), resampler, block)),
        mark: Box::new({
            let tl = s.timeline.clone();
            move |title| {
                let title = title.trim();
                if !title.is_empty() {
                    let at = tl.pushed.load(Ordering::Relaxed);
                    tl.markers.lock().unwrap().push_back((at, title.to_string()));
                }
            }
        }),
        buffered: Box::new({
            let o = s.output.clone();
            move || o.buffered_seconds()
        }),
        set_kbps: Box::new({
            let tl = s.timeline.clone();
            move |k| *tl.kbps.lock().unwrap() = Some(k)
        }),
    }
}

fn s_push(output: Arc<OutputShared>, timeline: Arc<Timeline>, stop: Arc<AtomicBool>, resampler: &mut Option<Resampler>, b: &PcmBlock) {
    {
        let mut f = timeline.format.lock().unwrap();
        if *f != Some((b.rate, b.channels)) {
            *f = Some((b.rate, b.channels));
        }
    }
    let (rate, ch) = (output.rate, output.channels);
    if !resampler.as_ref().is_some_and(|r| r.matches(b.rate, b.channels as usize)) {
        *resampler = Some(Resampler::new(b.rate, b.channels as usize, rate, ch));
    }
    let out = resampler.as_mut().unwrap().process(&b.samples);
    output.push(&out);
    timeline.pushed.fetch_add((out.len() / ch) as u64, Ordering::Relaxed);
    while output.buffered_seconds() > MAX_BUFFER_SECONDS && !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(50));
    }
}

fn read_some(r: &mut dyn Read, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    n
}

fn is_hls_type(ct: Option<&str>) -> bool {
    let ct = ct.unwrap_or("").to_ascii_lowercase();
    ct.contains("vnd.apple.mpegurl") || ct.contains("application/x-mpegurl")
}

fn kind_of(ct: Option<&str>) -> Option<Kind> {
    if let Some(f) = RecordableFormat::from_content_type(ct) {
        return Some(Kind::Frames(f));
    }
    let ct = ct.unwrap_or("").to_ascii_lowercase();
    // Ogg first: "audio/ogg; codecs=flac" is FLAC in Ogg.
    if ct.contains("ogg") || ct.contains("vorbis") {
        return Some(Kind::Pipe(Container::Ogg));
    }
    if ct.contains("flac") {
        return Some(Kind::Pipe(Container::Flac));
    }
    if is_hls_type(Some(&ct)) {
        return Some(Kind::Hls);
    }
    None
}

fn sniff(b: &[u8]) -> Option<Kind> {
    if b.starts_with(b"OggS") {
        return Some(Kind::Pipe(Container::Ogg));
    }
    if b.starts_with(b"fLaC") {
        return Some(Kind::Pipe(Container::Flac));
    }
    if b.starts_with(b"ID3") {
        return Some(Kind::Frames(RecordableFormat::Mp3));
    }
    for i in 0..b.len().saturating_sub(1) {
        if b[i] == 0xFF {
            if b[i + 1] & 0xF6 == 0xF0 {
                return Some(Kind::Frames(RecordableFormat::Aac));
            }
            if b[i + 1] & 0xE0 == 0xE0 {
                return Some(Kind::Frames(RecordableFormat::Mp3));
            }
        }
    }
    None
}

// MARK: Ogg (Vorbis, FLAC) and native FLAC through symphonia's readers, fed through a pipe

/// The bytes of one connection go to a reader on its own thread, which decodes each track with the decoder its
/// codec needs (chained Ogg streams can change codec, rate or channels).
struct ContainerPipe {
    /// Bounded: when the decoder waits (the output is full), feeding waits too, and so does the socket. A station
    /// that sends faster than it plays (a file behind a stream link) mustn't pile up in memory.
    tx: Option<mpsc::SyncSender<Vec<u8>>>,
    thread: Option<JoinHandle<()>>,
    /// Set when the stream can't be played (a codec Driftwave has no decoder for, a container it can't read).
    failure: Arc<Mutex<Option<String>>>,
}

struct PipeReader {
    /// In a Mutex only because symphonia's sources must be Sync.
    rx: Mutex<Receiver<Vec<u8>>>,
    cur: Vec<u8>,
    pos: usize,
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.cur.len() {
            match self.rx.lock().unwrap().recv() {
                Ok(v) => {
                    self.cur = v;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.cur.len() - self.pos);
        out[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl ContainerPipe {
    fn start(container: Container, output: Arc<OutputShared>, timeline: Arc<Timeline>, stop: Arc<AtomicBool>) -> ContainerPipe {
        // 64 reads of at most 16 KB: 1 MB at most waits here.
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(64);
        let failure = Arc::new(Mutex::new(None));
        let fail = failure.clone();
        let thread = thread::Builder::new()
            .name("driftwave-container".into())
            .spawn(move || {
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pipe_thread(container, rx, &output, &timeline, &stop)));
                let message = match ran {
                    Ok(Ok(())) => None,
                    Ok(Err(m)) => Some(m),
                    Err(_) => Some("This station's stream is damaged.".to_string()),
                };
                if message.is_some() {
                    *fail.lock().unwrap() = message;
                }
            })
            .expect("container thread");
        ContainerPipe { tx: Some(tx), thread: Some(thread), failure }
    }

    /// False when the reader has stopped (it ended or failed): the connection is no use to it any more.
    fn feed(&self, data: Vec<u8>) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.send(data).is_ok())
    }

    fn failure(&self) -> Option<String> {
        self.failure.lock().unwrap().clone()
    }

    /// No more data: the thread decodes what it has, then ends.
    fn finish(mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn pipe_thread(container: Container, rx: Receiver<Vec<u8>>, output: &Arc<OutputShared>, timeline: &Arc<Timeline>, stop: &Arc<AtomicBool>) -> Result<(), String> {
    use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
    use symphonia::core::codecs::CodecParameters;
    use symphonia::core::formats::{FormatOptions, FormatReader};
    use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions, ReadOnlySource};
    let reader = PipeReader { rx: Mutex::new(rx), cur: Vec::new(), pos: 0 };
    let mss = MediaSourceStream::new(Box::new(ReadOnlySource::new(reader)), MediaSourceStreamOptions::default());
    let opened: Result<Box<dyn FormatReader>, _> = match container {
        Container::Ogg => symphonia::default::formats::OggReader::try_new(mss, FormatOptions::default()).map(|r| Box::new(r) as Box<dyn FormatReader>),
        Container::Flac => symphonia::default::formats::FlacReader::try_new(mss, FormatOptions::default()).map(|r| Box::new(r) as Box<dyn FormatReader>),
    };
    let mut format = match opened {
        Ok(f) => f,
        // The connection ended before the headers (a stop, a drop): nothing to say.
        Err(_) if stop.load(Ordering::Relaxed) => return Ok(()),
        Err(e) => return Err(format!("This station's stream couldn't be read ({e}).")),
    };
    let mut resampler: Option<Resampler> = None;
    let mut decoder: Option<(u32, Box<dyn AudioDecoder>)> = None;
    let mut errors = 0u32;
    while !stop.load(Ordering::Relaxed) {
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            // A chained stream begins (Icecast starts one at each song change): its tracks are new, so is its
            // decoder. Reading carries on; until 2026-12 this ended the stream at the first song change.
            Err(symphonia::core::errors::Error::ResetRequired) => {
                decoder = None;
                continue;
            }
            Ok(None) | Err(_) => break,
        };
        if decoder.as_ref().map(|d| d.0) != Some(packet.track_id) {
            let params = format.tracks().iter().find(|t| t.id == packet.track_id).and_then(|t| t.codec_params.clone());
            let Some(CodecParameters::Audio(p)) = params else { continue };
            match symphonia::default::get_codecs().make_audio_decoder(&p, &AudioDecoderOptions::default()) {
                Ok(d) => decoder = Some((packet.track_id, d)),
                Err(_) => return Err(format!("This station sends {} audio, which Driftwave can't play.", crate::file::codec_name(&p))),
            }
        }
        let (_, d) = decoder.as_mut().expect("made above");
        if d.decode(&packet).is_err() {
            errors += 1;
            if errors > 200 {
                return Err("This station's stream is damaged.".into());
            }
            continue;
        }
        errors = 0;
        let buf = d.last_decoded();
        if buf.frames() == 0 {
            continue;
        }
        let mut samples = Vec::new();
        buf.copy_to_vec_interleaved(&mut samples);
        let block = PcmBlock { rate: buf.spec().rate(), channels: buf.spec().channels().count() as u16, samples };
        s_push(output.clone(), timeline.clone(), stop.clone(), &mut resampler, &block);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(k: Option<Kind>) -> Option<Container> {
        match k {
            Some(Kind::Pipe(c)) => Some(c),
            _ => None,
        }
    }

    // Playing waits for the cushion and reading stops at the limit: a cushion at or over it would never fill.
    // Checked when it builds.
    const _: () = {
        assert!(START_SECONDS < MAX_BUFFER_SECONDS);
        assert!(GROW_SECONDS[0] > START_SECONDS);
        let mut i = 0;
        while i < GROW_SECONDS.len() {
            assert!(GROW_SECONDS[i] + 5.0 <= MAX_BUFFER_SECONDS, "leave room for catch-up over the biggest cushion");
            assert!(i == 0 || GROW_SECONDS[i] > GROW_SECONDS[i - 1]);
            i += 1;
        }
    };

    #[test]
    fn flac_streams_are_recognised() {
        // What FLAC stations send (radio-browser survey, 2026-12): Ogg FLAC as application/ogg or audio/ogg,
        // native FLAC as audio/flac.
        assert_eq!(container(kind_of(Some("application/ogg"))), Some(Container::Ogg));
        assert_eq!(container(kind_of(Some("audio/ogg; codecs=flac"))), Some(Container::Ogg));
        assert_eq!(container(kind_of(Some("audio/flac"))), Some(Container::Flac));
        assert_eq!(container(kind_of(Some("audio/x-flac"))), Some(Container::Flac));
        assert_eq!(container(sniff(b"fLaC\x00\x00\x00\x22")), Some(Container::Flac));
        assert_eq!(container(sniff(b"OggS\x00\x02")), Some(Container::Ogg));
        assert!(matches!(kind_of(Some("audio/mpeg")), Some(Kind::Frames(RecordableFormat::Mp3))));
    }
}
