//! Thumbnails on screen: asks `crowbar-thumbs` for what is visible, uploads
//! the answers as GPU textures, and frees the ones off screen longest once
//! over [`BUDGET`] or [`MAX_SHOWN`].
//!
//! The UI thread never decodes and never reads the disk: the pool's workers
//! do, and the disk cache is opened on a thread of its own. Uploading is a
//! copy into the GPU queue (64 KB for a 256 px BC7 thumbnail).

use crossbeam_channel::Receiver;
use crowbar_thumbs::{Done, Error, Pixels, Request, Thumb, Thumbnailer};
use egui::{Rect, TextureId, Vec2};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::sync::Arc;

/// Video memory for thumbnails: about 4,000 at 256 px in BC7.
pub const BUDGET: usize = 256 << 20;
/// Thumbnails kept as textures at most, whatever their size: small row
/// thumbnails would fit hundreds of thousands into [`BUDGET`], and each one
/// takes a slot of [`GPU_TEXTURE_VIEWS`]. A screen shows at most a few thousand.
pub const MAX_SHOWN: usize = 16_384;
/// Texture views the GPU device is made for (`max_non_sampler_bindings`):
/// on DirectX 12 wgpu makes a descriptor heap of this many up front, 32 bytes
/// each, and the default of 1,000,000 is 31 MB of private memory
/// (docs/BENCHMARKS.md, "Process memory"). Thumbnails ([`MAX_SHOWN`]), type
/// icons and egui's own textures stay far below it.
pub const GPU_TEXTURE_VIEWS: u32 = 65_536;
/// Thumbnails that could not be made, remembered so they are not asked for
/// again every frame. Forgotten all at once past this many.
const MAX_FAILED: usize = 50_000;
/// A file type is no longer asked for after this many files of it had no
/// thumbnail and none had one (DLLs, INIs: in a details view of System32,
/// trying each one kept 11 workers busy and slowed scrolling).
const GIVE_UP: u32 = 8;

/// How files of one type (extension) fared this session.
#[derive(Default, Clone, Copy)]
struct Tally {
    made: u32,
    none: u32,
}

/// A thumbnail ready to draw.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shown {
    pub id: TextureId,
    /// The part of the texture that is the picture (BC7 pads to 4x4 blocks).
    pub uv: Rect,
    /// The picture's size, in pixels.
    pub size: Vec2,
}

/// Puts thumbnails on the GPU and takes them off.
pub trait Upload {
    /// `None` when the GPU refused it (the tile then shows the type's icon).
    fn upload(&mut self, thumb: &Thumb) -> Option<(Shown, usize)>;
    fn free(&mut self, id: TextureId);
}

enum Pool {
    /// The disk cache is being opened.
    Starting(Receiver<(Thumbnailer, Receiver<Done>)>),
    Ready(Thumbnailer, Receiver<Done>),
    /// No thumbnails (no GPU, or the pool could not start).
    Off,
}

struct Slot {
    shown: Shown,
    bytes: usize,
    used: u64,
}

pub struct Thumbs {
    pool: Pool,
    gpu: Option<Box<dyn Upload>>,
    shown: HashMap<Request, Slot>,
    failed: HashSet<Request>,
    /// Per lower-case extension.
    types: HashMap<OsString, Tally>,
    /// The requests last given to the pool.
    asked: HashSet<Request>,
    bytes: usize,
    budget: usize,
    max_shown: usize,
    frame: u64,
}

impl Thumbs {
    /// Thumbnails through `gpu`, made by a pool that `start` builds on a
    /// thread of its own (it opens the disk cache).
    pub fn new(
        gpu: Option<Box<dyn Upload>>,
        start: impl FnOnce() -> (Thumbnailer, Receiver<Done>) + Send + 'static,
    ) -> Self {
        let pool = if gpu.is_some() {
            let (send, ready) = crossbeam_channel::bounded(1);
            let spawned = std::thread::Builder::new()
                .name("thumbs-start".into())
                .spawn(move || {
                    let _ = send.send(start());
                });
            if spawned.is_ok() {
                Pool::Starting(ready)
            } else {
                Pool::Off
            }
        } else {
            Pool::Off
        };
        Self {
            pool,
            gpu,
            shown: HashMap::new(),
            failed: HashSet::new(),
            types: HashMap::new(),
            asked: HashSet::new(),
            bytes: 0,
            budget: BUDGET,
            max_shown: MAX_SHOWN,
            frame: 0,
        }
    }

    /// No thumbnails at all: every tile shows its type's icon.
    pub fn off() -> Self {
        Self::new(None, || unreachable!("never started without a GPU"))
    }

    #[cfg(test)]
    fn with_budget(mut self, budget: usize) -> Self {
        self.budget = budget;
        self
    }

    #[cfg(test)]
    fn with_max_shown(mut self, max_shown: usize) -> Self {
        self.max_shown = max_shown;
        self
    }

    pub fn is_on(&self) -> bool {
        !matches!(self.pool, Pool::Off)
    }

    /// Takes finished thumbnails and uploads them. Call once per frame,
    /// before drawing.
    pub fn poll(&mut self) {
        self.frame += 1;
        if let Pool::Starting(ready) = &self.pool {
            match ready.try_recv() {
                Ok((pool, answers)) => self.pool = Pool::Ready(pool, answers),
                Err(crossbeam_channel::TryRecvError::Empty) => return,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.pool = Pool::Off;
                    return;
                }
            }
        }
        let Pool::Ready(_, answers) = &self.pool else {
            return;
        };
        let done: Vec<Done> = answers.try_iter().collect();
        for done in done {
            self.asked.remove(&done.request);
            if self.shown.contains_key(&done.request) {
                continue;
            }
            self.tally(&done);
            let uploaded = match (&done.result, &mut self.gpu) {
                (Ok(thumb), Some(gpu)) => gpu.upload(thumb),
                _ => None,
            };
            match uploaded {
                Some((shown, bytes)) => {
                    self.bytes += bytes;
                    // Seen this frame: not freed before it is drawn once.
                    let used = self.frame;
                    self.shown.insert(done.request, Slot { shown, bytes, used });
                }
                None => {
                    if self.failed.len() >= MAX_FAILED {
                        self.failed.clear();
                    }
                    self.failed.insert(done.request);
                }
            }
        }
    }

    /// Counts a made thumbnail, or a file that has none, for its type. Cloud
    /// files, timeouts and oversized pictures say nothing about the type.
    fn tally(&mut self, done: &Done) {
        let made = match &done.result {
            Ok(_) => true,
            Err(Error::Unsupported | Error::Decode(_)) => false,
            Err(Error::Cloud | Error::TooLarge(..) | Error::TimedOut) => return,
        };
        let tally = self.types.entry(type_of(&done.request)).or_default();
        if made {
            tally.made += 1;
        } else {
            tally.none = tally.none.saturating_add(1);
        }
    }

    /// Whether `request` is worth asking for: its type is not one that never
    /// had a thumbnail.
    fn worth_asking(&self, request: &Request) -> bool {
        self.types
            .get(&type_of(request))
            .is_none_or(|t| t.made > 0 || t.none < GIVE_UP)
    }

    /// The thumbnail for `request`, if it is ready; marks it as on screen.
    pub fn get(&mut self, request: &Request) -> Option<Shown> {
        let slot = self.shown.get_mut(request)?;
        slot.used = self.frame;
        Some(slot.shown)
    }

    /// Asks for `wanted` (visible ones first, then the ones just off
    /// screen). Only what is neither shown nor known to fail is asked for,
    /// and only when something new is wanted: answers arriving alone do not
    /// restart the pool's queue. Then frees textures over the budget.
    pub fn want(&mut self, wanted: impl IntoIterator<Item = Request>) {
        let missing: Vec<Request> = wanted
            .into_iter()
            .filter(|r| {
                !self.shown.contains_key(r) && !self.failed.contains(r) && self.worth_asking(r)
            })
            .collect();
        if let Pool::Ready(pool, _) = &self.pool {
            if missing.iter().any(|r| !self.asked.contains(r)) {
                self.asked = missing.iter().cloned().collect();
                pool.submit(missing);
            } else if missing.is_empty() && !self.asked.is_empty() {
                // Nothing on screen is missing: drop what still waits.
                self.asked.clear();
                pool.cancel();
            }
        }
        self.evict();
    }

    /// Whether every one of `requests` is shown, known to have none, or of a
    /// type not asked for.
    pub fn settled<'a>(&self, mut requests: impl Iterator<Item = &'a Request>) -> bool {
        requests
            .all(|r| self.shown.contains_key(r) || self.failed.contains(r) || !self.worth_asking(r))
    }

    /// Frees the textures off screen longest until under the budget and
    /// the count.
    fn evict(&mut self) {
        if self.bytes <= self.budget && self.shown.len() <= self.max_shown {
            return;
        }
        let mut old: Vec<(u64, Request)> = self
            .shown
            .iter()
            .filter(|(_, s)| s.used < self.frame)
            .map(|(r, s)| (s.used, r.clone()))
            .collect();
        old.sort_by_key(|(used, _)| *used);
        // Down to 90%, so the next few uploads do not evict again.
        let (target, max_count) = (self.budget / 10 * 9, self.max_shown / 10 * 9);
        for (_, request) in old {
            if self.bytes <= target && self.shown.len() <= max_count {
                break;
            }
            if let Some(slot) = self.shown.remove(&request) {
                self.bytes -= slot.bytes;
                if let Some(gpu) = &mut self.gpu {
                    gpu.free(slot.shown.id);
                }
            }
        }
    }

    /// Thumbnails on the GPU, and their bytes (F12 overlay).
    pub fn usage(&self) -> (usize, usize) {
        (self.shown.len(), self.bytes)
    }
}

/// The pool the app uses: all cores but one, the disk cache in
/// %LOCALAPPDATA% (none if it cannot be opened), `notify` after each answer.
pub fn start_pool(notify: impl Fn() + Send + Sync + 'static) -> (Thumbnailer, Receiver<Done>) {
    let cache = crowbar_thumbs::Cache::default_dir()
        .and_then(|dir| {
            crowbar_thumbs::Cache::open(&dir, crowbar_thumbs::cache::DEFAULT_BYTES).ok()
        })
        .map(Arc::new);
    Thumbnailer::new(
        crowbar_thumbs::default_threads(),
        crowbar_thumbs::default_decoder(),
        cache,
        notify,
    )
}

/// Uploads through egui's wgpu renderer, as BC7 when the device takes it.
pub struct Gpu {
    state: eframe::egui_wgpu::RenderState,
    bc: bool,
    textures: HashMap<TextureId, eframe::egui_wgpu::wgpu::Texture>,
}

impl Gpu {
    pub fn new(state: &eframe::egui_wgpu::RenderState) -> Self {
        use eframe::egui_wgpu::wgpu::Features;
        let bc = state
            .device
            .features()
            .contains(Features::TEXTURE_COMPRESSION_BC);
        Self {
            state: state.clone(),
            bc,
            textures: HashMap::new(),
        }
    }
}

impl Upload for Gpu {
    fn upload(&mut self, thumb: &Thumb) -> Option<(Shown, usize)> {
        use eframe::egui_wgpu::wgpu;
        let (w, h) = (thumb.width, thumb.height);
        if w == 0 || h == 0 {
            return None;
        }
        // BC7 textures are whole 4x4 blocks; the picture is the top-left part.
        let rgba;
        let (format, tw, th, data, row, rows) = match &thumb.pixels {
            Pixels::Bc7(blocks) if self.bc => {
                let (bw, bh) = (w.div_ceil(4), h.div_ceil(4));
                let format = wgpu::TextureFormat::Bc7RgbaUnorm;
                (format, bw * 4, bh * 4, blocks.as_slice(), bw * 16, bh)
            }
            Pixels::Bc7(_) => {
                rgba = thumb.to_rgba();
                let format = wgpu::TextureFormat::Rgba8Unorm;
                (format, w, h, rgba.as_slice(), w * 4, h)
            }
            Pixels::Rgba(p) => (
                wgpu::TextureFormat::Rgba8Unorm,
                w,
                h,
                p.as_slice(),
                w * 4,
                h,
            ),
        };
        if data.len() < row as usize * rows as usize {
            return None;
        }
        let size = wgpu::Extent3d {
            width: tw,
            height: th,
            depth_or_array_layers: 1,
        };
        let texture = self.state.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("thumbnail"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.state.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(rows),
            },
            size,
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let id = self.state.renderer.write().register_native_texture(
            &self.state.device,
            &view,
            wgpu::FilterMode::Linear,
        );
        self.textures.insert(id, texture);
        let uv = Rect::from_min_max(
            egui::pos2(0.0, 0.0),
            egui::pos2(w as f32 / tw as f32, h as f32 / th as f32),
        );
        let shown = Shown {
            id,
            uv,
            size: Vec2::new(w as f32, h as f32),
        };
        let bytes = match format {
            wgpu::TextureFormat::Bc7RgbaUnorm => (tw * th) as usize,
            _ => (tw * th * 4) as usize,
        };
        Some((shown, bytes))
    }

    fn free(&mut self, id: TextureId) {
        self.state.renderer.write().free_texture(&id);
        if let Some(texture) = self.textures.remove(&id) {
            texture.destroy();
        }
    }
}

/// A request's file type: its extension, lower-cased ("" for none).
fn type_of(request: &Request) -> OsString {
    request
        .path
        .extension()
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crowbar_thumbs::{Decoder, Error, Image};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Pretends to upload: 1,000 bytes a thumbnail; keeps what was freed.
    #[derive(Clone, Default)]
    struct FakeGpu {
        next: Arc<Mutex<u64>>,
        freed: Arc<Mutex<Vec<TextureId>>>,
    }

    impl Upload for FakeGpu {
        fn upload(&mut self, thumb: &Thumb) -> Option<(Shown, usize)> {
            let mut next = self.next.lock().unwrap();
            *next += 1;
            let shown = Shown {
                id: TextureId::User(*next),
                uv: Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                size: Vec2::new(thumb.width as f32, thumb.height as f32),
            };
            Some((shown, 1000))
        }

        fn free(&mut self, id: TextureId) {
            self.freed.lock().unwrap().push(id);
        }
    }

    /// Files named "bad*" have no thumbnail; others are 2x2.
    struct Fake;

    impl Decoder for Fake {
        fn decode(&self, path: &Path, _edge: u32) -> Result<Image, Error> {
            if path.to_string_lossy().starts_with("bad") {
                return Err(Error::Unsupported);
            }
            Ok(Image {
                width: 2,
                height: 2,
                rgba: vec![255; 16],
            })
        }
    }

    fn req(name: &str) -> Request {
        Request {
            path: PathBuf::from(name),
            edge: 96,
            size: 1,
            modified: None,
            cloud: false,
        }
    }

    fn thumbs(gpu: FakeGpu) -> Thumbs {
        Thumbs::new(Some(Box::new(gpu)), || {
            Thumbnailer::new(2, Arc::new(Fake), None, || {})
        })
    }

    /// Polls until `names` are all answered (shown or failed).
    fn settle(t: &mut Thumbs, names: &[&str]) {
        let start = Instant::now();
        loop {
            t.poll();
            t.want(names.iter().map(|n| req(n)));
            let done = names
                .iter()
                .all(|n| t.shown.contains_key(&req(n)) || t.failed.contains(&req(n)));
            if done {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "never answered");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn visible_thumbnails_arrive_and_failures_are_not_asked_again() {
        let mut t = thumbs(FakeGpu::default());
        settle(&mut t, &["a", "b", "bad"]);
        let a = t.get(&req("a")).unwrap();
        assert_eq!(a.size, Vec2::new(2.0, 2.0));
        assert!(t.get(&req("bad")).is_none());
        assert!(t.failed.contains(&req("bad")));
        // Nothing missing now: nothing waits in the pool.
        t.want([req("a"), req("b"), req("bad")]);
        assert!(t.asked.is_empty());
        assert_eq!(t.usage(), (2, 2000));
    }

    #[test]
    fn types_that_never_have_thumbnails_are_no_longer_asked_for() {
        let mut t = thumbs(FakeGpu::default());
        let bad: Vec<String> = (0..GIVE_UP).map(|i| format!("bad{i}.dll")).collect();
        let bad: Vec<&str> = bad.iter().map(String::as_str).collect();
        settle(&mut t, &bad);
        // A new DLL is not asked for, and counts as settled.
        t.want([req("bad-next.DLL")]);
        assert!(t.asked.is_empty());
        assert!(t.settled([req("bad-next.dll")].iter()));
        // One made thumbnail keeps a type worth asking for.
        settle(&mut t, &["bad0.png", "good.png", "bad1.png"]);
        let more: Vec<String> = (2..20).map(|i| format!("bad{i}.png")).collect();
        let more: Vec<&str> = more.iter().map(String::as_str).collect();
        settle(&mut t, &more);
        t.want([req("bad-next.png")]);
        assert!(t.asked.contains(&req("bad-next.png")));
    }

    #[test]
    fn over_the_budget_the_longest_unseen_are_freed() {
        let gpu = FakeGpu::default();
        let mut t = thumbs(gpu.clone()).with_budget(3500);
        settle(&mut t, &["a", "b"]);
        // "a" and "b" seen, then "c" and "d" only: 4,000 bytes > 3,500.
        settle(&mut t, &["c", "d"]);
        t.poll();
        t.get(&req("c"));
        t.get(&req("d"));
        t.want([req("c"), req("d")]);
        // Down to 90% (3,150): one of the unseen goes, the visible ones stay.
        assert_eq!(t.usage(), (3, 3000));
        assert!(t.get(&req("c")).is_some() && t.get(&req("d")).is_some());
        assert_eq!(gpu.freed.lock().unwrap().len(), 1);
        let gone = [req("a"), req("b")]
            .iter()
            .filter(|r| !t.shown.contains_key(r))
            .count();
        assert_eq!(gone, 1);
    }

    #[test]
    fn over_the_count_the_longest_unseen_are_freed() {
        let mut t = thumbs(FakeGpu::default()).with_max_shown(10);
        let names: Vec<String> = (0..12).map(|i| format!("{i}.png")).collect();
        for name in &names {
            settle(&mut t, &[name.as_str()]);
        }
        // The 11th went over: down to 90% (9), the oldest first; then the 12th.
        assert_eq!(t.usage().0, 10);
        assert!(!t.shown.contains_key(&req("0.png")) && !t.shown.contains_key(&req("1.png")));
        assert!(t.get(&req("11.png")).is_some() && t.get(&req("2.png")).is_some());
    }

    #[test]
    fn what_is_on_screen_this_frame_is_never_freed() {
        let mut t = thumbs(FakeGpu::default()).with_budget(1500);
        settle(&mut t, &["a", "b"]);
        t.poll();
        t.get(&req("a"));
        t.get(&req("b"));
        t.want([req("a"), req("b")]);
        // Over budget, but both are drawn this frame.
        assert_eq!(t.usage(), (2, 2000));
    }

    #[test]
    fn without_a_gpu_nothing_is_started() {
        let mut t = Thumbs::off();
        assert!(!t.is_on());
        t.poll();
        t.want([req("a")]);
        assert!(t.get(&req("a")).is_none());
    }
}
