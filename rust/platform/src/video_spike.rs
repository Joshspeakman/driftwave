//! THROWAWAY TRIAL (never merged): libVLC's video inside the Driftwave window on the Mac.
//!
//! libVLC 3's Mac video outputs (caopengllayer, macosx) take an NSView as `drawable-nsobject` and add their own
//! layer-backed view inside it, filling it. Here that container view sits at a rectangle of the window's content
//! view, either over the UI (a plain subview) or under it (its layer moved beneath softbuffer's, with the UI drawn
//! see-through there).
//!
//! Loaded at run time from DRIFTWAVE_VLC (a folder holding `lib/` and `plugins/`), so nothing is linked.

#[cfg(target_os = "macos")]
pub use mac::VlcSpike;

#[cfg(target_os = "macos")]
mod mac {
    use objc2::msg_send;
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_quartz_core::{CALayer, CATransaction};
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::time::Instant;

    type F0 = unsafe extern "C" fn(*mut c_void);
    struct Api {
        _core: libloading::Library,
        _lib: libloading::Library,
        new: unsafe extern "C" fn(c_int, *const *const c_char) -> *mut c_void,
        media_new_path: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
        media_add_option: unsafe extern "C" fn(*mut c_void, *const c_char),
        media_release: F0,
        mp_new_from_media: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
        mp_set_nsobject: unsafe extern "C" fn(*mut c_void, *mut c_void),
        mp_play: unsafe extern "C" fn(*mut c_void) -> c_int,
        log_set_file: unsafe extern "C" fn(*mut c_void, *mut c_void),
        mp_stop: unsafe extern "C" fn(*mut c_void),
    }

    extern "C" {
        fn fopen(path: *const c_char, mode: *const c_char) -> *mut c_void;
        fn setvbuf(f: *mut c_void, buf: *mut c_char, mode: c_int, size: usize) -> c_int;
    }

    pub struct VlcSpike {
        _api: Api,
        _inst: *mut c_void,
        _player: *mut c_void,
        container: Retained<AnyObject>,
        under: bool,
        rect: (f64, f64, f64, f64),
        root: Option<Retained<CALayer>>,
        scale: f64,
        ticks: u32,
        reorders: u32,
        pub started: Instant,
        pub init_ms: f64,
    }

    impl VlcSpike {
        /// `ns_view`: the window's content view. `rect`: x, y, width, height in points from the top left.
        pub fn start(ns_view: *mut c_void, file: &str, rect: (f64, f64, f64, f64), under: bool) -> Option<VlcSpike> {
            let dir = std::env::var("DRIFTWAVE_VLC").ok()?;
            let t0 = Instant::now();
            // SAFETY: loading VideoLAN's libraries and taking their documented C entry points.
            let api = unsafe {
                // libvlc.dylib names its core as @rpath/libvlccore.dylib and carries no rpath: load the core first.
                let core = libloading::Library::new(format!("{dir}/lib/libvlccore.dylib")).ok()?;
                let lib = libloading::Library::new(format!("{dir}/lib/libvlc.dylib")).ok()?;
                macro_rules! sym {
                    ($n:literal) => {
                        *lib.get($n).ok()?
                    };
                }
                Api {
                    new: sym!(b"libvlc_new\0"),
                    media_new_path: sym!(b"libvlc_media_new_path\0"),
                    media_add_option: sym!(b"libvlc_media_add_option\0"),
                    media_release: sym!(b"libvlc_media_release\0"),
                    mp_new_from_media: sym!(b"libvlc_media_player_new_from_media\0"),
                    mp_set_nsobject: sym!(b"libvlc_media_player_set_nsobject\0"),
                    mp_play: sym!(b"libvlc_media_player_play\0"),
                    log_set_file: sym!(b"libvlc_log_set_file\0"),
                    mp_stop: sym!(b"libvlc_media_player_stop\0"),
                    _core: core,
                    _lib: lib,
                }
            };
            std::env::set_var("VLC_PLUGIN_PATH", format!("{dir}/plugins"));
            // Silent but still decoding: the dummy audio output. Extra options from DRIFTWAVE_VLC_ARGS.
            let mut opts: Vec<String> =
                ["--aout=adummy", "--no-video-title-show", "--no-osd", "--no-sub-autodetect-file", "--no-stats", "--verbose=2"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
            if let Ok(extra) = std::env::var("DRIFTWAVE_VLC_ARGS") {
                opts.extend(extra.split_whitespace().map(|s| s.to_string()));
            }
            let c: Vec<CString> = opts.iter().map(|s| CString::new(s.as_str()).unwrap()).collect();
            let argv: Vec<*const c_char> = c.iter().map(|s| s.as_ptr()).collect();
            // SAFETY: the calls below follow libVLC 3's documented API; pointers live for the calls.
            let (inst, player) = unsafe {
                let inst = (api.new)(argv.len() as c_int, argv.as_ptr());
                if inst.is_null() {
                    eprintln!("[vlc-spike] libvlc_new failed");
                    return None;
                }
                if let Ok(p) = std::env::var("DRIFTWAVE_VLC_LOG") {
                    let p = CString::new(p).unwrap();
                    let f = fopen(p.as_ptr(), c"w".as_ptr());
                    if !f.is_null() {
                        setvbuf(f, std::ptr::null_mut(), 1, 0); // line buffered
                        (api.log_set_file)(inst, f);
                    }
                }
                let path = CString::new(file).ok()?;
                let media = (api.media_new_path)(inst, path.as_ptr());
                if media.is_null() {
                    return None;
                }
                (api.media_add_option)(media, c":input-repeat=65535".as_ptr());
                let player = (api.mp_new_from_media)(media);
                (api.media_release)(media);
                (inst, player)
            };
            let init_ms = t0.elapsed().as_secs_f64() * 1000.0;
            // SAFETY: AppKit on the main thread; `ns_view` is the live content view.
            let (container, root, scale) = unsafe {
                let view = &*(ns_view as *const AnyObject);
                let cls = AnyClass::get(c"NSView")?;
                let frame = CGRect::new(CGPoint::new(rect.0, rect.1), CGSize::new(rect.2, rect.3));
                let alloc: Allocated<AnyObject> = msg_send![cls, alloc];
                let container: Option<Retained<AnyObject>> = msg_send![alloc, initWithFrame: frame];
                let container = container?;
                let _: () = msg_send![&*container, setWantsLayer: Bool::YES];
                let root: Option<Retained<CALayer>> = msg_send![view, layer];
                let window: *mut AnyObject = msg_send![view, window];
                let scale: f64 = if window.is_null() { 2.0 } else { msg_send![window, backingScaleFactor] };
                // A plain subview either way, so AppKit builds VLC's layers into the window. Over: AppKit stacks it
                // over the window's own layers. Under: zPosition -1 (set in place()) draws it beneath them.
                let _: () = msg_send![view, addSubview: &*container];
                (container, root, scale)
            };
            let mut s = VlcSpike { _api: api, _inst: inst, _player: player, container, under, rect, root, scale, ticks: 0, reorders: 0, started: Instant::now(), init_ms };
            if under {
                s.place();
            }
            unsafe {
                (s._api.mp_set_nsobject)(player, Retained::as_ptr(&s.container) as *mut c_void);
                (s._api.mp_play)(player);
            }
            // DRIFTWAVE_VLC_STOP_AFTER=<s>: stop the player then (off the main thread: VLC's display closes on it).
            if let Some(secs) = std::env::var("DRIFTWAVE_VLC_STOP_AFTER").ok().and_then(|v| v.parse::<f64>().ok()) {
                let stop = s._api.mp_stop;
                let p = player as usize;
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs_f64(secs));
                    unsafe { stop(p as *mut c_void) };
                    eprintln!("[vlc-spike] stopped");
                });
            }
            eprintln!("[vlc-spike] started: {} mode, libvlc_new + media {:.1} ms", if under { "under" } else { "over" }, init_ms);
            Some(s)
        }

        fn layer(&self) -> Option<Retained<CALayer>> {
            // SAFETY: main thread; the container is layer-backed.
            unsafe { msg_send![&*self.container, layer] }
        }

        /// Under: the layer's frame in the root layer, VLC's view filling the container, and every layer in it
        /// at the screen's scale (they don't inherit it outside a window). Logs if the layer left the bottom.
        fn place(&mut self) {
            let (Some(root), Some(layer)) = (self.root.clone(), self.layer()) else { return };
            let (x, y, w, h) = self.rect;
            // SAFETY: main thread; plain AppKit / Core Animation messages.
            unsafe {
                CATransaction::begin();
                CATransaction::setDisableActions(true);
                let _: () = msg_send![&*self.container, setFrame: CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))];
                let views: *mut AnyObject = msg_send![&*self.container, subviews];
                let n: usize = msg_send![views, count];
                for i in 0..n {
                    let v: *mut AnyObject = msg_send![views, objectAtIndex: i];
                    let _: () = msg_send![v, setFrame: CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h))];
                    let vl: *mut AnyObject = msg_send![v, layer];
                    if !vl.is_null() {

                        let sc: f64 = msg_send![vl, contentsScale];
                        if sc != self.scale {
                            let _: () = msg_send![vl, setContentsScale: self.scale];
                            eprintln!("[vlc-spike] VLC's layer scale {sc} -> {}", self.scale);
                        }
                    }
                }
                let subs: *mut AnyObject = msg_send![&*root, sublayers];
                let first: *mut AnyObject = if subs.is_null() { std::ptr::null_mut() } else { msg_send![subs, objectAtIndex: 0usize] };
                // zPosition -1 keeps it under softbuffer's layer (0) whatever order the sublayers are in; a change of
                // order is only counted.
                if layer.zPosition() != -1.0 {
                    layer.setZPosition(-1.0);
                }
                let sup: *mut AnyObject = msg_send![&*layer, superlayer];
                if sup.is_null() {
                    eprintln!("[vlc-spike] the video layer is out of the window's layer tree");
                }
                if first as *const AnyObject != Retained::as_ptr(&layer) as *const AnyObject {
                    self.reorders += 1;
                    if self.reorders == 1 || self.reorders % 50 == 0 {
                        eprintln!("[vlc-spike] sublayer order changed ({} times); zPosition holds it under", self.reorders);
                    }
                }
                CATransaction::commit();
            }
        }

        /// Prints the window's layer tree (class, frame, hidden, opacity, scale) two levels down.
        fn dump(&self) {
            let Some(root) = self.root.clone() else { return };
            fn walk(l: *mut AnyObject, depth: usize) {
                // SAFETY: main thread; reading Core Animation properties.
                unsafe {
                    let cls: *const AnyClass = msg_send![l, class];
                    let name = (*cls).name().to_string_lossy();
                    let f: CGRect = msg_send![l, frame];
                    let hidden: Bool = msg_send![l, isHidden];
                    let op: f32 = msg_send![l, opacity];
                    let sc: f64 = msg_send![l, contentsScale];
                    let flipped: Bool = msg_send![l, isGeometryFlipped];
                    let contents: *mut AnyObject = msg_send![l, contents];
                    eprintln!("[vlc-spike] {}{} frame ({:.0},{:.0} {:.0}x{:.0}) hidden {} opacity {} scale {} flipped {} contents {}",
                        "  ".repeat(depth), name, f.origin.x, f.origin.y, f.size.width, f.size.height, hidden.as_bool(), op, sc, flipped.as_bool(), !contents.is_null());
                    if depth < 3 {
                        let subs: *mut AnyObject = msg_send![l, sublayers];
                        if !subs.is_null() {
                            let n: usize = msg_send![subs, count];
                            for i in 0..n {
                                let c: *mut AnyObject = msg_send![subs, objectAtIndex: i];
                                walk(c, depth + 1);
                            }
                        }
                    }
                }
            }
            walk(Retained::as_ptr(&root) as *mut AnyObject, 0);
        }

        /// Every tick: follow the slot.
        pub fn set_rect(&mut self, rect: (f64, f64, f64, f64)) {
            let moved = rect != self.rect;
            self.rect = rect;
            self.ticks += 1;
            if self.ticks == 120 || self.ticks == 360 {
                self.dump();
            }
            if self.under {
                self.place();
            } else if moved {
                let frame = CGRect::new(CGPoint::new(rect.0, rect.1), CGSize::new(rect.2, rect.3));
                // SAFETY: main thread.
                unsafe {
                    let _: () = msg_send![&*self.container, setFrame: frame];
                }
            }
        }
    }
}
