//! Files from disk: what one is (its tags, length and cover), and playing it.
//!
//! symphonia reads the containers (MP3, MP4/M4A, FLAC, WAV, AIFF, Ogg, raw ADTS) and decodes everything but AAC
//! where the system has its own AAC decoder: those take HE-AAC too, as they do for radio (decode/mod.rs). An MP4's
//! AAC packets carry no ADTS header, so one is written for each from the file's AudioSpecificConfig.
//!
//! A file plays through the same output as a stream. What differs:
//! - it can be paused and moved to another place (`OutputShared` fades both, so neither clicks);
//! - it decodes far faster than it plays, so the thread reads ahead only a couple of seconds and waits;
//! - it ends. The thread stays until the last of it has played, so a seek back from the very end still works.
//!
//! Driftwave only reads media files: nothing here writes to one.

use crate::decode::{self, FrameDecoder, PcmBlock};
use crate::engine::{Event, Timeline};
use crate::output::OutputShared;
use crate::resample::Resampler;
use driftwave_core::media::Track;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_ALAC, CODEC_ID_FLAC, CODEC_ID_MP3, CODEC_ID_OPUS, CODEC_ID_VORBIS};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::common::Limit;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{MetadataOptions, StandardTag, StandardVisualKey};
use symphonia::core::packet::Packet;
use symphonia::core::units::{Time, TimeBase};

/// How far ahead of the playhead a file is decoded.
const AHEAD_SECONDS: f64 = 2.0;
/// Packets in a row that won't decode before the file is given up on.
const BAD_PACKETS: u32 = 60;

struct Opened {
    format: Box<dyn FormatReader>,
    track_id: u32,
    params: AudioCodecParameters,
    time_base: Option<TimeBase>,
    seconds: Option<f64>,
}

/// Opens `path` and finds its audio. `visuals`: whether embedded pictures are read (they're skipped when only the
/// tags are wanted, which is most of a scan's time on files with big covers).
fn open(path: &Path, visuals: bool) -> Result<Opened, String> {
    let file = std::fs::File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "The file can't be found.".to_string(),
        std::io::ErrorKind::PermissionDenied => "Driftwave isn't allowed to read this file.".to_string(),
        _ => format!("The file can't be opened ({e})."),
    })?;
    let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(&ext.to_lowercase());
    }
    let mut meta = MetadataOptions::default();
    meta.limit_visual_bytes = if visuals { Limit::Maximum(24 << 20) } else { Limit::Maximum(0) };
    let format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), meta)
        .map_err(|_| "This isn't an audio file Driftwave can read.".to_string())?;
    let track = format.default_track(TrackType::Audio).ok_or_else(|| "This file has no audio.".to_string())?;
    let Some(CodecParameters::Audio(params)) = track.codec_params.clone() else {
        return Err("This file has no audio.".to_string());
    };
    let time_base = track.time_base;
    let seconds = track
        .duration
        .and_then(|d| time_base.and_then(|tb| tb.calc_duration(d)))
        .map(|t| t.as_secs_f64())
        .or_else(|| match (track.num_frames, params.sample_rate) {
            (Some(n), Some(rate)) if rate > 0 => Some(n as f64 / rate as f64),
            _ => None,
        })
        .filter(|s| s.is_finite() && *s > 0.0);
    Ok(Opened { track_id: track.id, params, time_base, seconds, format })
}

/// The codec's name as a player shows it.
pub(crate) fn codec_name(params: &AudioCodecParameters) -> String {
    match params.codec {
        c if c == CODEC_ID_MP3 => "MP3".into(),
        c if c == CODEC_ID_AAC => "AAC".into(),
        c if c == CODEC_ID_FLAC => "FLAC".into(),
        c if c == CODEC_ID_ALAC => "ALAC".into(),
        c if c == CODEC_ID_VORBIS => "Vorbis".into(),
        c if c == CODEC_ID_OPUS => "Opus".into(),
        c => match symphonia::default::get_codecs().get_audio_decoder(c) {
            Some(d) if d.codec.info.short_name.starts_with("pcm") => "PCM".into(),
            Some(d) if d.codec.info.short_name.starts_with("adpcm") => "ADPCM".into(),
            Some(d) => d.codec.info.short_name.to_uppercase(),
            None => "unknown".into(),
        },
    }
}

/// An ADTS header's fields for an MP4's AAC, from its AudioSpecificConfig.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Adts {
    profile: u8,
    rate_index: u8,
    channels: u8,
}

impl Adts {
    /// None when ADTS can't say it: an explicit sample rate, a channel layout given in the stream itself, or an
    /// object type beyond AAC's four (xHE-AAC and others).
    fn from_config(asc: &[u8]) -> Option<Adts> {
        let mut at = 0usize;
        let mut bits = |n: usize| -> Option<u32> {
            let mut v = 0u32;
            for _ in 0..n {
                let byte = *asc.get(at / 8)?;
                v = (v << 1) | ((byte >> (7 - at % 8)) & 1) as u32;
                at += 1;
            }
            Some(v)
        };
        let mut object = bits(5)?;
        let rate_index = bits(4)?;
        if rate_index == 15 {
            return None;
        }
        let channels = bits(4)?;
        // SBR or PS said outright (HE-AAC): the extension's rate, then the object type of the layer underneath. The
        // header describes that layer at its own rate, and the decoder finds the extension in the frames.
        if object == 5 || object == 29 {
            if bits(4)? == 15 {
                bits(24)?;
            }
            object = bits(5)?;
        }
        if !(1..=4).contains(&object) || !(1..=7).contains(&channels) {
            return None;
        }
        Some(Adts { profile: object as u8 - 1, rate_index: rate_index as u8, channels: channels as u8 })
    }

    /// `raw` (one AAC access unit) behind its 7-byte ADTS header.
    fn wrap(&self, raw: &[u8]) -> Vec<u8> {
        let len = raw.len() + 7;
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(&[
            0xFF,
            0xF1,
            (self.profile << 6) | (self.rate_index << 2) | (self.channels >> 2),
            ((self.channels & 3) << 6) | ((len >> 11) & 3) as u8,
            (len >> 3) as u8,
            (((len & 7) as u8) << 5) | 0x1F,
            0xFC,
        ]);
        out.extend_from_slice(raw);
        out
    }
}

/// Whether this platform decodes AAC itself (decode::aac), rather than through symphonia.
const OS_AAC: bool = cfg!(any(target_os = "macos", windows));

enum Decoder {
    Symphonia(Box<dyn AudioDecoder>),
    /// The system's AAC decoder, fed ADTS frames.
    Os(Box<dyn FrameDecoder>, Adts),
}

impl Decoder {
    fn new(params: &AudioCodecParameters) -> Result<Decoder, String> {
        if OS_AAC && params.codec == CODEC_ID_AAC {
            if let Some(adts) = params.extra_data.as_deref().and_then(Adts::from_config) {
                return Ok(Decoder::Os(decode::aac(), adts));
            }
        }
        symphonia::default::get_codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())
            .map(Decoder::Symphonia)
            .map_err(|_| format!("Driftwave can't play {} audio.", codec_name(params)))
    }

    fn name(&self) -> String {
        match self {
            Decoder::Symphonia(d) => format!("symphonia-{}", d.codec_info().short_name),
            Decoder::Os(d, _) => d.name().to_string(),
        }
    }

    fn decode(&mut self, packet: &Packet) -> Result<Vec<PcmBlock>, String> {
        match self {
            Decoder::Symphonia(d) => {
                let buf = d.decode(packet).map_err(|e| e.to_string())?;
                if buf.frames() == 0 {
                    return Ok(Vec::new());
                }
                let (rate, channels) = (buf.spec().rate(), buf.spec().channels().count() as u16);
                let mut samples: Vec<f32> = Vec::with_capacity(buf.frames() * channels as usize);
                buf.copy_to_vec_interleaved(&mut samples);
                Ok(vec![PcmBlock { rate, channels, samples }])
            }
            Decoder::Os(d, adts) => d.decode(&adts.wrap(&packet.data)).map_err(|e| e.to_string()),
        }
    }

    fn reset(&mut self) {
        match self {
            Decoder::Symphonia(d) => d.reset(),
            Decoder::Os(d, _) => d.reset(),
        }
    }
}

/// Whether Driftwave has a decoder for this audio.
fn playable(params: &AudioCodecParameters) -> bool {
    (OS_AAC && params.codec == CODEC_ID_AAC) || symphonia::default::get_codecs().get_audio_decoder(params.codec).is_some()
}

/// The track at `path`: its tags, length and format. An error (in words for the person) when it isn't audio
/// Driftwave can play. A file whose data makes a reader panic is an error like any other: one bad file mustn't end
/// a scan of thousands.
pub fn read_track(path: &Path) -> Result<Track, String> {
    std::panic::catch_unwind(|| read_track_unguarded(path)).unwrap_or_else(|_| Err("This file is damaged.".to_string()))
}

fn read_track_unguarded(path: &Path) -> Result<Track, String> {
    let mut o = open(path, false)?;
    if !playable(&o.params) {
        return Err(format!("Driftwave can't play {} audio.", codec_name(&o.params)));
    }
    let mut t = Track::from_path(path);
    if let Ok(meta) = std::fs::metadata(path) {
        t.size = meta.len();
        t.modified = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
    }
    t.seconds = o.seconds.unwrap_or(0.0);
    t.codec = codec_name(&o.params);
    t.rate = o.params.sample_rate.unwrap_or(0);
    t.channels = o.params.channels.as_ref().map(|c| c.count() as u32).unwrap_or(0);
    if t.seconds > 0.0 && t.size > 0 {
        t.kbps = ((t.size as f64 * 8.0 / t.seconds / 1000.0).round() as u32).min(99_999);
    }
    // Every revision the file carries, oldest first (an ID3 tag, then the container's own): later ones win.
    let mut meta = o.format.metadata();
    loop {
        if let Some(rev) = meta.current() {
            let per_track = rev.per_track.iter().filter(|p| p.track_id == o.track_id as u64).flat_map(|p| p.metadata.tags.iter());
            for tag in rev.media.tags.iter().chain(per_track) {
                let text = |s: &str| s.trim().replace(['\n', '\r', '\0'], " ");
                match &tag.std {
                    Some(StandardTag::TrackTitle(v)) if !v.trim().is_empty() => t.title = text(v),
                    Some(StandardTag::Artist(v)) if !v.trim().is_empty() => t.artist = text(v),
                    Some(StandardTag::Album(v)) if !v.trim().is_empty() => t.album = text(v),
                    Some(StandardTag::AlbumArtist(v)) if !v.trim().is_empty() => t.album_artist = text(v),
                    Some(StandardTag::Genre(v)) if !v.trim().is_empty() => t.genre = text(v),
                    Some(StandardTag::TrackNumber(n)) => t.track_no = (*n).min(9999) as u32,
                    Some(StandardTag::DiscNumber(n)) => t.disc_no = (*n).min(999) as u32,
                    Some(StandardTag::RecordingYear(y) | StandardTag::ReleaseYear(y)) if t.year == 0 => t.year = *y as u32,
                    Some(StandardTag::RecordingDate(d) | StandardTag::ReleaseDate(d)) if t.year == 0 => {
                        t.year = d.get(..4).and_then(|y| y.parse().ok()).unwrap_or(0);
                    }
                    _ => {}
                }
            }
        }
        if meta.is_latest() {
            break;
        }
        meta.pop();
    }
    if t.title.is_empty() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("wav") || e.eq_ignore_ascii_case("wave")) {
        wav_info(path, &mut t);
    }
    Ok(t)
}

/// A WAV's own tags (its `LIST`/`INFO` chunk). symphonia 0.6.1 reads them and then drops them, so they're read here:
/// the chunks before the audio, which is where encoders put them.
fn wav_info(path: &Path, t: &mut Track) {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else { return };
    let mut head = vec![0u8; 64 * 1024];
    let n = f.read(&mut head).unwrap_or(0);
    let b = &head[..n];
    if b.len() < 12 || &b[..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return;
    }
    let le = |at: usize| b.get(at..at + 4).map(|v| u32::from_le_bytes([v[0], v[1], v[2], v[3]]) as usize);
    let mut at = 12;
    while let (Some(id), Some(len)) = (b.get(at..at + 4), le(at + 4)) {
        if id == b"data" {
            break;
        }
        let end = (at + 8 + len).min(b.len());
        if id == b"LIST" && b.get(at + 8..at + 12) == Some(b"INFO") {
            let mut p = at + 12;
            while let (Some(key), Some(n)) = (b.get(p..p + 4), le(p + 4)) {
                let Some(raw) = b.get(p + 8..(p + 8 + n).min(end)) else { break };
                let text = String::from_utf8_lossy(raw).trim_matches(['\0', ' ']).to_string();
                match key {
                    b"INAM" => t.title = text,
                    b"IART" => t.artist = text,
                    b"IPRD" => t.album = text,
                    b"IGNR" => t.genre = text,
                    b"IPRT" | b"ITRK" => t.track_no = text.split('/').next().and_then(|v| v.trim().parse().ok()).unwrap_or(0),
                    b"ICRD" => t.year = text.get(..4).and_then(|y| y.parse().ok()).unwrap_or(0),
                    _ => {}
                }
                p += 8 + n + (n & 1);
                if p >= end {
                    break;
                }
            }
        }
        at += 8 + len + (len & 1);
    }
}

/// The file's cover picture, as the image file it holds (JPEG or PNG bytes), if it has one.
pub fn read_cover(path: &Path) -> Option<Vec<u8>> {
    std::panic::catch_unwind(|| read_cover_unguarded(path)).ok().flatten()
}

fn read_cover_unguarded(path: &Path) -> Option<Vec<u8>> {
    let mut o = open(path, true).ok()?;
    let mut best: Option<Vec<u8>> = None;
    let mut meta = o.format.metadata();
    loop {
        if let Some(rev) = meta.current() {
            let per_track = rev.per_track.iter().flat_map(|p| p.metadata.visuals.iter());
            for v in rev.media.visuals.iter().chain(per_track) {
                let front = v.usage == Some(StandardVisualKey::FrontCover);
                if !v.data.is_empty() && (front || best.is_none()) {
                    best = Some(v.data.to_vec());
                    if front {
                        return best;
                    }
                }
            }
        }
        if meta.is_latest() {
            break;
        }
        meta.pop();
    }
    best
}

/// Surround to stereo, so nothing is lost when the output has two channels: the centre and the surrounds join the
/// front pair at -3 dB, and the bass channel is left out. (The resampler would simply drop the channels past two.)
fn fold_down(b: PcmBlock) -> PcmBlock {
    let ch = b.channels as usize;
    if ch <= 2 {
        return b;
    }
    const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let mut samples = Vec::with_capacity(b.samples.len() / ch * 2);
    for f in b.samples.chunks_exact(ch) {
        // The usual orders: L R C; L R Ls Rs; L R C Ls Rs; L R C LFE Ls Rs; with side pairs after for 7.1.
        let (c, rest) = match ch {
            3 | 5 => (f[2], &f[3..]),
            4 => (0.0, &f[2..]),
            _ => (f[2], &f[4..]),
        };
        let (mut l, mut r) = (f[0] + c * H, f[1] + c * H);
        for pair in rest.chunks(2) {
            l += pair[0] * H;
            r += pair.get(1).copied().unwrap_or(pair[0]) * H;
        }
        // Scaled so that every channel at full level together still fits.
        let gain = 1.0 / (1.0 + H * ((ch != 4) as usize + rest.len().div_ceil(2)) as f32);
        samples.push(l * gain);
        samples.push(r * gain);
    }
    PcmBlock { rate: b.rate, channels: 2, samples }
}

/// Plays `path` to `output` until it ends, `stop` is set, or it fails (the error is in words for the person).
pub(crate) fn run(path: &Path, output: &Arc<OutputShared>, timeline: &Arc<Timeline>, stop: &Arc<AtomicBool>, tx: &Sender<Event>) -> Result<(), String> {
    let mut o = open(path, false)?;
    let mut decoder = Decoder::new(&o.params)?;
    *timeline.duration.lock().unwrap() = o.seconds;
    if let (Some(secs), Ok(meta)) = (o.seconds, std::fs::metadata(path)) {
        *timeline.kbps.lock().unwrap() = Some((meta.len() as f64 * 8.0 / secs / 1000.0).round() as u32);
    }
    let _ = tx.send(Event::Connected { titles: false, format: None, kind: decoder.name() });
    let stopped = || stop.load(Ordering::Relaxed);
    let seek_asked = || timeline.seek.lock().unwrap().is_some();
    let mut resampler: Option<Resampler> = None;
    // After a seek: audio to drop before the place asked for (a seek lands on the packet before it).
    let mut skip_seconds = 0.0f64;
    let mut bad = 0u32;
    'play: loop {
        loop {
            if stopped() {
                return Ok(());
            }
            let asked = timeline.seek.lock().unwrap().take();
            if let Some(to) = asked {
                match seek(&mut o, to, output, timeline) {
                    Some(skip) => {
                        skip_seconds = skip;
                        decoder.reset();
                    }
                    // The reader can't be trusted to move there: start the file again and drop audio up to the
                    // place. Slower (it decodes its way there), but it arrives.
                    None => {
                        o = open(path, false)?;
                        decoder = Decoder::new(&o.params)?;
                        skip_seconds = to.max(0.0);
                    }
                }
                resampler = None;
                output.set_seeking(false);
            }
            let packet = match o.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => break,
                Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(Error::ResetRequired) => {
                    decoder.reset();
                    continue;
                }
                Err(e) => return Err(format!("The file couldn't be read ({e}).")),
            };
            if packet.track_id != o.track_id {
                continue;
            }
            let blocks = match decoder.decode(&packet) {
                Ok(b) => {
                    bad = 0;
                    b
                }
                Err(e) => {
                    bad += 1;
                    if bad > BAD_PACKETS {
                        return Err(format!("This file is damaged and can't be played ({e})."));
                    }
                    continue;
                }
            };
            for mut b in blocks {
                if skip_seconds > 0.0 && b.rate > 0 && b.channels > 0 {
                    let frames = b.frames();
                    let drop = ((skip_seconds * b.rate as f64).round() as usize).min(frames);
                    skip_seconds -= drop as f64 / b.rate as f64;
                    if skip_seconds < 0.5 / b.rate as f64 {
                        skip_seconds = 0.0;
                    }
                    b.samples.drain(..drop * b.channels as usize);
                    if b.samples.is_empty() {
                        continue;
                    }
                }
                let b = fold_down(b);
                {
                    let mut f = timeline.format.lock().unwrap();
                    if *f != Some((b.rate, b.channels)) {
                        *f = Some((b.rate, b.channels));
                    }
                }
                if !resampler.as_ref().is_some_and(|r| r.matches(b.rate, b.channels as usize)) {
                    resampler = Some(Resampler::new(b.rate, b.channels as usize, output.rate, output.channels));
                }
                let out = resampler.as_mut().unwrap().process(&b.samples);
                output.push(&out);
            }
            // Far enough ahead: wait for the playhead (or for a pause to end), unless there's somewhere to go.
            while output.buffered_seconds() > AHEAD_SECONDS && !stopped() && !seek_asked() {
                thread::sleep(Duration::from_millis(10));
            }
        }
        // The end of the file: stay while the last of it plays, in case of a seek back.
        while output.buffered_frames() > 0 && !stopped() {
            if seek_asked() {
                continue 'play;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if seek_asked() && !stopped() {
            continue 'play;
        }
        break;
    }
    timeline.finished.store(true, Ordering::Relaxed);
    Ok(())
}

/// Moves to `to` seconds: fades out, empties the queue, and moves the reader. Returns the seconds of audio to drop
/// to arrive exactly, or None when the reader couldn't be moved there (the caller then decodes its way from the
/// start). The output is left held (`set_seeking`); the caller lets go once the decoder is ready.
fn seek(o: &mut Opened, to: f64, output: &Arc<OutputShared>, timeline: &Arc<Timeline>) -> Option<f64> {
    let to = match o.seconds {
        Some(len) => to.clamp(0.0, (len - 0.25).max(0.0)),
        None => to.max(0.0),
    };
    output.set_seeking(true);
    let deadline = Instant::now() + Duration::from_millis(80);
    while output.is_running() && !output.faded_out() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    output.clear();
    *timeline.position.lock().unwrap() = (to, output.played_frames());
    // symphonia's WAV reader lands in the wrong place in ADPCM (seen with IMA: a seek to 8 s of 12 ran off the end).
    if codec_name(&o.params) == "ADPCM" {
        return None;
    }
    let time = Time::try_from_secs_f64(to).unwrap_or_default();
    match o.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(o.track_id) }) {
        Ok(s) => {
            let landed = o.time_base.and_then(|tb| tb.calc_time(s.actual_ts)).map(|t| t.as_secs_f64()).unwrap_or(to);
            // A seek lands on the packet before the place: a little early. Anywhere else, the reader is wrong.
            (to - landed > -0.5 && to - landed < 30.0).then(|| (to - landed).max(0.0))
        }
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adts_from_a_plain_aac_config() {
        // AAC-LC, 44.1 kHz (index 4), stereo: 00010 0100 0010 000
        let adts = Adts::from_config(&[0x12, 0x10]).unwrap();
        assert_eq!(adts, Adts { profile: 1, rate_index: 4, channels: 2 });
        let frame = adts.wrap(&[0xAA; 300]);
        assert_eq!(frame.len(), 307);
        let h = driftwave_core::audio_frames::adts(&frame).expect("a valid ADTS header");
        assert_eq!((h.profile, h.sample_rate_index, h.channels, h.header_length), (1, 4, 2, 7));
        assert_eq!(h.length, 307);
    }

    #[test]
    fn adts_from_an_explicit_he_aac_config_describes_the_layer_underneath() {
        // SBR said outright: object 5, 22.05 kHz (index 7), stereo, extension rate 44.1 kHz (index 4), then AAC-LC.
        // 00101 0111 0010 0100 00010 0…
        let adts = Adts::from_config(&[0x2B, 0x92, 0x08, 0x00]).unwrap();
        assert_eq!(adts, Adts { profile: 1, rate_index: 7, channels: 2 });
    }

    #[test]
    fn adts_refuses_what_a_header_cant_say() {
        // An explicit rate (index 15), and a channel layout of 0 (given in the stream).
        assert_eq!(Adts::from_config(&[0x17, 0x80, 0x00, 0x00, 0x00]), None);
        assert_eq!(Adts::from_config(&[0x12, 0x00]), None);
        // xHE-AAC (object 42 needs the escape) and too little data.
        assert_eq!(Adts::from_config(&[0xF9, 0x48, 0x10]), None);
        assert_eq!(Adts::from_config(&[0x12]), None);
    }

    #[test]
    fn surround_folds_to_stereo_and_stereo_is_left_alone() {
        let stereo = PcmBlock { rate: 48000, channels: 2, samples: vec![0.1, 0.2] };
        assert_eq!(fold_down(stereo.clone()), stereo);
        // 5.1: L R C LFE Ls Rs. Only the centre sounds: it lands equally in both channels.
        let b = fold_down(PcmBlock { rate: 48000, channels: 6, samples: vec![0.0, 0.0, 1.0, 1.0, 0.0, 0.0] });
        assert_eq!(b.channels, 2);
        assert!((b.samples[0] - b.samples[1]).abs() < 1e-6 && b.samples[0] > 0.25 && b.samples[0] < 0.35);
        // Every channel at full level stays within range, whatever the layout.
        for ch in 3..=8u16 {
            let b = fold_down(PcmBlock { rate: 48000, channels: ch, samples: vec![1.0; ch as usize] });
            assert!(b.samples.iter().all(|s| s.abs() <= 1.0001), "{ch} channels clipped: {:?}", b.samples);
        }
    }
}
