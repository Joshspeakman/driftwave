//! A headless Driftwave player for tests: the same flags and log lines as the Mac and Windows apps,
//! so `scripts/smoke-test.sh`, `behaviour-test.sh` and `recording-test.sh` can drive it
//! (`SHORTWAVE_PLAYER=rust`).
//!
//! It's always a test run: its own data folder (`DriftwaveTestRun`), and silent unless `-audible`.
//!
//! Flags: -playURL <url> (required), -audible, -muted, -quitAfter <s>, -volume <0–1>,
//! -recordingMode everything|decide|nothing, -recordingMinimumDuration <s>,
//! -recordingMaximumDuration <s>, -trackDirectory <dir>, -stationName <name>, -logLevels,
//! -noProbe (don't peek at unknown links for playlists), -startSeconds <s> (the first cushion), -fixedBuffer (no
//! growing after dropouts).
//!
//! Files from disk: -playFile <path> instead of -playURL (it quits when the file ends), with -pauseAt <s> and
//! -resumeAt <s>, -seekAt <s> and -seekTo <s> (times since the start of the run), and -logPosition (a line a
//! second). -info <path> prints what the file is (tags, length, format, whether it has a cover) and quits.

use driftwave_audio::{Engine, EngineConfig, Event, PlayState};
use driftwave_core::radio_browser::USER_AGENT;
use driftwave_core::recording::{RecorderConfig, RecorderEvent, RecordingMode};
use driftwave_core::storage::AppPaths;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

const BOOLEAN_FLAGS: [&str; 7] = ["audible", "muted", "logLevels", "noProbe", "help", "logPosition", "fixedBuffer"];

fn log(s: &str) {
    eprintln!("[driftwave] {s}");
}

fn parse_args() -> (HashMap<String, String>, Vec<String>) {
    let mut values = HashMap::new();
    let mut flags = Vec::new();
    let mut args = std::env::args().skip(1).peekable();
    while let Some(a) = args.next() {
        let Some(key) = a.strip_prefix('-').map(|k| k.trim_start_matches('-').to_string()) else { continue };
        if BOOLEAN_FLAGS.contains(&key.as_str()) {
            flags.push(key);
        } else if let Some(v) = args.next() {
            values.insert(key, v);
        }
    }
    (values, flags)
}

fn main() {
    let (values, flags) = parse_args();
    let flag = |f: &str| flags.iter().any(|x| x == f);
    if let Some(file) = values.get("info") {
        match driftwave_audio::file::read_track(std::path::Path::new(file)) {
            Ok(t) => {
                let cover = driftwave_audio::file::read_cover(std::path::Path::new(file)).map(|c| c.len());
                log(&format!(
                    "info title={:?} artist={:?} album={:?} albumArtist={:?} genre={:?} track={} disc={} year={} seconds={:.3} codec={} kbps={} rate={} channels={} cover={}",
                    t.title, t.artist, t.album, t.album_artist, t.genre, t.track_no, t.disc_no, t.year, t.seconds, t.codec, t.kbps, t.rate, t.channels,
                    cover.map(|n| format!("{n} bytes")).unwrap_or_else(|| "none".into())
                ));
                std::process::exit(0);
            }
            Err(e) => {
                log(&format!("info failed({e:?})"));
                std::process::exit(1);
            }
        }
    }
    let file = values.get("playFile").cloned();
    let Some(url) = values.get("playURL").cloned().or_else(|| file.clone()) else {
        eprintln!("usage: driftwave-player -playURL <url> | -playFile <path> [-audible] [-quitAfter s] [-recordingMode everything ...]");
        std::process::exit(2);
    };
    let num = |k: &str| values.get(k).and_then(|v| v.parse::<f64>().ok());
    let silent = !flag("audible");
    let paths = AppPaths::for_app("DriftwaveTestRun");
    clear_dead_runs(&paths.recording());
    let recording_dir = paths.recording().join(std::process::id().to_string());
    let track_dir = values.get("trackDirectory").map(PathBuf::from).unwrap_or_else(|| paths.support.join("Tracks"));
    let mode = values.get("recordingMode").and_then(|m| RecordingMode::from_raw_value(m)).unwrap_or(RecordingMode::Decide);
    let config = EngineConfig {
        silent,
        user_agent: USER_AGENT.to_string(),
        recorder: RecorderConfig {
            mode,
            minimum_duration: num("recordingMinimumDuration").unwrap_or(30.0),
            maximum_duration: num("recordingMaximumDuration").unwrap_or(900.0),
        },
        recording_dir: recording_dir.clone(),
        track_dir,
        station_name: values.get("stationName").cloned().unwrap_or_else(|| "Test Stream".into()),
        probe_playlists: !flag("noProbe"),
        start_seconds: num("startSeconds"),
        fixed_buffer: flag("fixedBuffer"),
    };
    log(&format!("launch testRun=true muted={silent} player=rust"));
    let (engine, events) = match &file {
        Some(f) => Engine::play_file(std::path::Path::new(f), silent),
        None => Engine::play(&url, config),
    };
    engine.set_volume(num("volume").unwrap_or(1.0) as f32);
    engine.set_muted(flag("muted"));
    let begun = Instant::now();
    let deadline = num("quitAfter").map(|s| begun + Duration::from_secs_f64(s));
    let mut next_levels = Instant::now() + Duration::from_secs(1);
    let mut next_position = Instant::now() + Duration::from_secs(1);
    // What to do to a file, and when (seconds since the start), each once.
    let mut pause_at = num("pauseAt");
    let mut resume_at = num("resumeAt");
    let mut seek_at = num("seekAt");
    let due = |at: &mut Option<f64>| at.is_some_and(|s| begun.elapsed().as_secs_f64() >= s) && at.take().is_some();
    loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
        match events.recv_timeout(Duration::from_millis(if file.is_some() { 20 } else { 100 })) {
            Ok(Event::Ended) => {
                log(&format!("ended at {:.2}s", engine.position()));
                break;
            }
            Ok(e) => report(e),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if due(&mut pause_at) {
            engine.set_paused(true);
            log(&format!("paused at {:.2}s", engine.position()));
        }
        if due(&mut resume_at) {
            log(&format!("resumed at {:.2}s", engine.position()));
            engine.set_paused(false);
        }
        if due(&mut seek_at) {
            let to = num("seekTo").unwrap_or(0.0);
            log(&format!("seek from {:.2}s to {to:.2}s", engine.position()));
            engine.seek(to);
        }
        if flag("logPosition") && Instant::now() >= next_position {
            next_position += Duration::from_secs(1);
            log(&format!(
                "position {:.2}s of {} paused={} buffered={:.2}s",
                engine.position(),
                engine.duration().map(|d| format!("{d:.2}s")).unwrap_or_else(|| "?".into()),
                engine.is_paused(),
                engine.buffered_seconds()
            ));
        }
        if flag("logLevels") && Instant::now() >= next_levels {
            next_levels += Duration::from_secs(1);
            let m = engine.meters(16);
            let lv: Vec<String> = m.levels.iter().map(|l| format!("{l:.3}")).collect();
            log(&format!(
                "levels rms={} dominant={:.0}Hz buffered={:.1}s underruns={}",
                lv.join("/"),
                m.dominant_hz,
                engine.buffered_seconds(),
                engine.underruns()
            ));
        }
    }
    log(&format!("quit: played {:.1}s, underruns {}", engine.played_seconds(), engine.underruns()));
    engine.stop();
    let _ = std::fs::remove_dir_all(&recording_dir);
    std::process::exit(0);
}

/// Test runs a script killed leave their temporary recordings (one folder per process); drop the ones
/// whose process is gone.
fn clear_dead_runs(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.parse::<u32>().is_err() {
            continue;
        }
        let alive = std::process::Command::new("kill").args(["-0", &name]).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success());
        if !alive {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

fn report(e: Event) {
    match e {
        Event::State(PlayState::Loading) => log("state loading"),
        Event::State(PlayState::Playing) => log("state playing"),
        Event::State(PlayState::Failed(m)) => log(&format!("state failed({m:?})")),
        Event::Connected { titles, format, kind } => {
            log(&format!("icy connected titles={titles} format={} decoder={kind}", format.map(|f| f.raw_value()).unwrap_or("none")))
        }
        Event::Format(f) => log(&format!(
            "format {} Hz {} ch {} kbps",
            f.rate,
            f.channels,
            f.kbps.map(|k| k.to_string()).unwrap_or_else(|| "?".into())
        )),
        Event::NowPlaying { title, at } => log(&format!("now playing \"{title}\" at {at:.2}s")),
        Event::Recorder(RecorderEvent::Started { title, state, file, .. }) => log(&format!(
            "track started \"{title}\" {} {}",
            state.raw_value(),
            file.map(|f| f.display().to_string()).unwrap_or_else(|| "-".into())
        )),
        Event::Recorder(RecorderEvent::Finished { state, duration, .. }) => {
            log(&format!("track finished {} {}s", state.raw_value(), duration.round() as i64))
        }
        Event::Saved(p) => log(&format!("saved {}", p.display())),
        Event::SaveFailed(m) => log(&format!("save failed: {m}")),
        Event::Info(m) => log(&m),
        Event::Ended => log("ended"),
    }
}
