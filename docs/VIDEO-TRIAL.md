# Video trial: libVLC inside the Driftwave window (Mac, 2026-12-03)

A throwaway spike on a local branch, never merged: `-videoSpike <file> -videoMode over|under` plays a video with
libVLC 3.0.24 (VideoLAN's own Mac build, checksum-verified) in Classic's visualizer slot. Test runs were muted
(`--aout=adummy`: audio still decoded, nothing played) and isolated (test data folder, own single-instance name).
Clips: 1080p30 test pattern with a sine tone; H.264 + AAC, HEVC + AAC (mp4), VP9 + Opus (webm), AV1 + Opus (mkv).
Measured on the MacBook Pro (M1 Pro), Classic, window in front unless said; CPU is % of one core over 10 s.

## Embedding: works, under the UI, without copying frames

- libVLC's Mac output (`caopengllayer`, chosen by default) takes an NSView (`libvlc_media_player_set_nsobject`) and
  adds its own layer-backed view inside it; frames go from VideoToolbox to an OpenGL layer (`glconv_cvpx`), never
  through the CPU. Core Animation composites it with the window.
- **Over the UI:** the container as a plain subview at the slot. Works.
- **Under the UI:** the container as a subview, its layer given `zPosition -1`; the UI drawn see-through
  (`softbuffer::set_see_through`) with a real hole in Classic's visualizer frame. Works: a label drawn by Slint
  shows over the playing video (captures of the real window, which include the layers).
- What didn't work, and why:
  - Moving the subview's layer to index 0 of the window's root layer: AppKit sorts it back on top (8 times in 20 s).
    `zPosition` doesn't care about the order.
  - A container outside the view hierarchy with its layer put into the root layer: AppKit drops a detached
    view's backing layer from a foreign superlayer, and doesn't build its subviews' layers into it.
  - A hole only in the slot's own rectangles: the panel frame under them is opaque; the frame needs the hole too.
- Still to do in a real build: the container must not take the slot's clicks (an NSView subclass whose `hitTest:`
  returns nil), and VLC's view must follow the slot on live resize (here it's set every tick).

## CPU and memory

| Run | App | WindowServer | Memory |
|---|---|---|---|
| No video (baseline) | 0.9% | 16.3% | 109 MB |
| H.264, under, in front | 4.4% | 17.4% | 166 MB |
| H.264, under, `-inactive` (window state behind; slot not looked at) | 4.1% | 14.9% | 177 MB |
| H.264, under, `-shade` (slot not looked at) | 4.0% | 16.1% | 171 MB |
| H.264, under, 1.5x window | 4.4% | 16.3% | 181 MB (baseline at that size 0.9%, 130 MB) |
| H.264, over the UI | 4.2% | 16.8% | 171 MB |
| HEVC, under | 4.3% | 17.0% | 166 MB |
| VP9, under (software: avcodec) | 16.9% | 17.0% | 192 MB |
| AV1, under (software: dav1d) | 21.4% | 17.4% | 277 MB |
| Trimmed plugins: H.264 / HEVC / VP9 / AV1 | 4.6 / 3.7 / 18.0 / 18.4% | | 139 / 133 / 197 / 238 MB |
| Trimmed, video stopped (libVLC loaded) | 1.0% | 13.9% | 129 MB |

- WindowServer is the whole system's (other windows were open); video adds about a point to it.
- Cost doesn't grow with the window: same at 1.5x. H.264 and HEVC decode in hardware (VideoToolbox), about 3.5
  points over idle. VP9 and AV1 decode in software: that cost is the decoder, not the embedding.
- Stopped, libVLC costs nothing in CPU and about 20 MB. Radio-only use need never load it (load on first video).

## Start-up (`libvlc_new` + media)

- Full plugin set (335 plugins), no cache: 0.9 to 23.5 s, depending on the disk cache (files on the external
  card). It ran on the main thread here, so the window froze for it; one run had no window on screen 3 s after
  launch and was killed at about 13 s (cause not captured).
- Trimmed set (51 plugins), no cache: 9.7 s the first time, then 38 to 900 ms.
- Trimmed set with a plugin cache: libVLC writes `plugins/plugins.dat` itself when started once with
  `--reset-plugins-cache` (45 KB, about 13 s, done at packaging time). Then 2.1 s the first time, 3.5 ms warm.
- So a real build: ship `plugins.dat`, trimmed plugins, and load libVLC off the main thread the first time the
  Video section opens.

## Size

| | On disk | Zipped |
|---|---|---|
| Mac, all of VLC's lib + plugins, arm64 | 90.4 MB | 35.8 MB |
| Mac, all, universal | 204.6 MB | 77.8 MB |
| **Mac, trimmed, arm64** | 28.9 MB | 13.4 MB |
| **Mac, trimmed, universal** (what the release would carry) | 65.9 MB | 29.5 MB |
| Windows x64, all | 142.3 MB | 63.1 MB |
| Windows x64, trimmed equivalent (NOT played: not measured on Windows) | 38.2 MB | 17.6 MB |

Today: Mac app 45 MB, Mac zip 25 MB, Windows zip 17 MB. With the trimmed set the Mac zip would be about 55 MB and
the Windows zip about 35 MB. `avcodec` (FFmpeg inside) is 16.5 MB of the arm64 set: it plays MPEG-2, MPEG-4
Part 2 (DivX/Xvid), VC-1/WMV, VP9 and the rest; without it only hardware H.264/HEVC and dav1d AV1 remain.

The trimmed Mac set below is shown SUFFICIENT for the four test clips with dummy audio, not minimal or complete:
only about 20 of its modules ran. `auhal` (real sound), the AVI/TS/PS/Ogg demuxers and the subtitle modules never
ran. The first trimmed try aborted the app inside `caopengllayer` (its log: OpenGL options "do not exist", and
"no video converter modules matched"); adding `vout_macosx` and `yuvp` together fixed it, which of the two was
needed is untested. A missing plugin crashed the app instead of failing cleanly: a build needs a playback test
per format and a guard. The set: filesystem mp4 mkv avi ts ps es ogg videotoolbox avcodec dav1d
faad opus vorbis theora mpg123 flac araw rawvid caopengllayer vout_macosx glconv_cvpx cvpx swscale yuvp freetype
auhal adummy float_mixer samplerate scaletempo cache_read packetizer_h264 packetizer_hevc packetizer_av1
packetizer_copy packetizer_mpeg4video packetizer_mpeg4audio packetizer_mpegaudio packetizer_mpegvideo
packetizer_a52 packetizer_flac packetizer_vc1 trivial_channel_mixer simple_channel_mixer audio_format remap
subsdec subsusf substx3g subtitle. No plugin links anything outside macOS and libvlccore.

Windows equivalent copied: the same names plus direct3d11, d3d11va, dxva2, direct3d11_filters, direct3d9,
mmdevice, drawable (win32_window doesn't exist in 3.0.24).

## Not measured

- Windows: embedding (`libvlc_media_player_set_hwnd` gives VLC a child window; whether the UI can draw over it is
  the open question there), CPU, and whether the trimmed set plays.
- Linux: libVLC would come from the system's packages; embedding is by X11 window id.

## The Windows half (to do, on Windows)

The same questions, answered the same way, so the two can be compared row for row.

1. **libVLC:** `vlc-3.0.24-win64.zip` from download.videolan.org/pub/videolan/vlc/3.0.24/win64/, checked against its
   `.sha256`. Load `libvlccore.dll` then `libvlc.dll` at run time (nothing linked), plugins from `VLC_PLUGIN_PATH`.
2. **Clips:** the same four, made with ffmpeg:
   `-f lavfi -i testsrc2=size=1920x1080:rate=30,format=yuv420p -f lavfi -i sine=frequency=440:sample_rate=48000 -t 20`
   with `-c:v libx264 -b:v 8M -c:a aac` (h264.mp4), `-c:v libx265 -b:v 6M -tag:v hvc1 -c:a aac` (hevc.mp4),
   `-c:v libvpx-vp9 -b:v 6M -c:a libopus` (vp9.webm), `-c:v libsvtav1 -preset 10 -b:v 5M -c:a libopus` (av1.mkv).
3. **Embedding** (`video_spike.rs` is Mac-only; a Windows twin behind the same `-videoSpike` / `-videoMode` flags):
   - Over: a child window (`WS_CHILD | WS_VISIBLE`) at the slot, given to `libvlc_media_player_set_hwnd`.
   - Under, the open question: can the UI draw over VLC's picture on Windows? A child window covers the parent's
     own drawing. Try what keeps frames off the CPU first and report each: the UI's window as a layered or
     DirectComposition surface over the video; VLC in a window beneath a see-through UI window that follows it.
     The frame-copy route (`libvlc_video_set_callbacks`) only with its CPU cost measured beside the others.
   - Proof: a capture of the real window with the "UI OVER VIDEO" label over the playing video.
4. **CPU and memory:** the same table (baseline, each codec, behind, shaded, larger window, stopped), the app's
   process plus the compositor (dwm.exe). Which decoder ran (`d3d11va` / `dxva2` for H.264 and HEVC?) and which
   display (`direct3d11`?), from the libVLC log.
5. **Start-up:** full set without a cache; the trimmed set (the Mac names plus direct3d11, d3d11va, dxva2,
   direct3d11_filters, direct3d9, mmdevice, drawable); with `plugins.dat` (from `vlc-cache-gen.exe` if the zip
   has it, else `--reset-plugins-cache`), first run and warm.
6. **Size:** trimmed on disk and zipped, and that every clip plays from the trimmed folder alone (a missing
   plugin aborted the Mac app; see above).
7. Test runs as always: muted (`--aout=adummy`), the test data folder, kill only the test's own process.
