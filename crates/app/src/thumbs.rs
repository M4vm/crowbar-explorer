//! Thumbnails on screen: asks `crowbar-thumbs` for what is visible, uploads
//! the answers as GPU textures, and frees the ones off screen longest once
//! over [`BUDGET`] or [`MAX_SHOWN`].
//!
//! The UI thread never decodes and never reads the disk: the pool's workers
//! do, and the disk cache is opened on a thread of its own. Uploading is a
//! copy into the GPU queue (64 KB for a 256 px BC7 thumbnail).

use crate::atlas::{Atlas, Page, Spot, CLASSES};
use crossbeam_channel::Receiver;
use crowbar_thumbs::{Done, Error, Pixels, Request, Thumb, Thumbnailer};
use egui::{Rect, TextureId, Vec2};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
/// A thumbnail that could not be made for a reason that may pass (a share
/// that did not answer, no permission) is asked for again after this.
const TRY_AGAIN: Duration = Duration::from_secs(30);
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

/// Where a thumbnail is on the GPU: an atlas slot, in a BC7 or an RGBA page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Place {
    pub rgba: bool,
    pub spot: Spot,
}

/// A thumbnail put on the GPU: how to draw it, its video memory, its place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Uploaded {
    pub shown: Shown,
    pub bytes: usize,
    pub place: Place,
}

/// Puts thumbnails on the GPU and takes them off.
pub trait Upload {
    /// `None` when the GPU refused it (the tile then shows the type's icon).
    /// The pixels may wait for [`Upload::flush`].
    fn upload(&mut self, thumb: &Thumb) -> Option<Uploaded>;
    fn free(&mut self, place: Place);
    /// Sends the pixels of this frame's uploads, before they are drawn.
    fn flush(&mut self) {}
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
    place: Place,
    used: u64,
}

pub struct Thumbs {
    pool: Pool,
    gpu: Option<Box<dyn Upload>>,
    shown: HashMap<Request, Slot>,
    /// Known to have none, and when to ask again (if ever).
    failed: HashMap<Request, Option<Instant>>,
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
            failed: HashMap::new(),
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
                Some(Uploaded {
                    shown,
                    bytes,
                    place,
                }) => {
                    self.bytes += bytes;
                    // Seen this frame: not freed before it is drawn once.
                    let used = self.frame;
                    let slot = Slot {
                        shown,
                        bytes,
                        place,
                        used,
                    };
                    self.failed.remove(&done.request);
                    self.shown.insert(done.request, slot);
                }
                None => {
                    if self.failed.len() >= MAX_FAILED {
                        self.failed.clear();
                    }
                    let again = done
                        .result
                        .is_err_and(|e| may_pass(&e))
                        .then(|| Instant::now() + TRY_AGAIN);
                    self.failed.insert(done.request, again);
                }
            }
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.flush();
        }
    }

    /// Counts a made thumbnail, or a file that has none, for its type. Cloud
    /// files, timeouts, oversized pictures, files that cannot be read and
    /// files skipped for where they are say nothing about the type.
    fn tally(&mut self, done: &Done) {
        let made = match &done.result {
            Ok(_) => true,
            Err(Error::Unsupported | Error::Decode(_)) => false,
            Err(_) => return,
        };
        let tally = self.types.entry(type_of(&done.request)).or_default();
        if made {
            tally.made += 1;
        } else {
            tally.none = tally.none.saturating_add(1);
        }
    }

    /// Whether `request` is known to have no thumbnail, as of `now`.
    fn has_failed(&self, request: &Request, now: Instant) -> bool {
        self.failed
            .get(request)
            .is_some_and(|again| again.is_none_or(|at| now < at))
    }

    /// Asks again at once for what could not be made for a reason that may
    /// have passed, and for files skipped (F5).
    pub fn retry(&mut self) {
        self.failed.retain(|_, again| again.is_none());
        if let Pool::Ready(pool, _) = &self.pool {
            pool.retry();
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
        let now = Instant::now();
        let missing: Vec<Request> = wanted
            .into_iter()
            .filter(|r| {
                !self.shown.contains_key(r) && !self.has_failed(r, now) && self.worth_asking(r)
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
        requests.all(|r| {
            self.shown.contains_key(r) || self.failed.contains_key(r) || !self.worth_asking(r)
        })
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
                    gpu.free(slot.place);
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
/// `bc7`: the GPU takes it ([`Gpu::takes_bc7`]), so the cache keeps it.
pub fn start_pool(
    bc7: bool,
    notify: impl Fn() + Send + Sync + 'static,
) -> (Thumbnailer, Receiver<Done>) {
    let cache = crowbar_thumbs::Cache::default_dir()
        .and_then(|dir| {
            crowbar_thumbs::Cache::open(&dir, crowbar_thumbs::cache::DEFAULT_BYTES).ok()
        })
        .map(|cache| Arc::new(cache.rgba_only(!bc7)));
    Thumbnailer::new(
        crowbar_thumbs::default_threads(),
        crowbar_thumbs::default_decoder(),
        cache,
        notify,
    )
}

/// What to ask of `adapter` for BC7 thumbnails: nothing if it has none, nor
/// on Linux if it is the processor (llvmpipe), which draws from BC7 six times
/// slower than from RGBA and has no video memory to save.
pub fn bc7_feature(
    adapter: &eframe::egui_wgpu::wgpu::Adapter,
) -> eframe::egui_wgpu::wgpu::Features {
    use eframe::egui_wgpu::wgpu::{DeviceType, Features};
    if cfg!(not(windows)) && adapter.get_info().device_type == DeviceType::Cpu {
        return Features::empty();
    }
    adapter.features() & Features::TEXTURE_COMPRESSION_BC
}

/// Uploads through egui's wgpu renderer into atlas pages ([`crate::atlas`]),
/// as BC7 when the device takes it. The pixels of a frame's uploads go to the
/// GPU together, from one staging buffer, in [`Upload::flush`].
pub struct Gpu {
    state: eframe::egui_wgpu::RenderState,
    bc: bool,
    /// Slots in use: BC7 pages, then RGBA pages.
    atlases: [Atlas; 2],
    /// The texture of each page, the same way round as `atlases`.
    pages: [[Vec<Option<AtlasPage>>; CLASSES.len()]; 2],
    /// This frame's pixels, each copy at a 512-byte offset with 256-byte rows.
    staging: Vec<u8>,
    copies: Vec<PendingCopy>,
}

struct AtlasPage {
    texture: eframe::egui_wgpu::wgpu::Texture,
    id: TextureId,
}

/// Pixels in `staging` waiting to be copied to a page.
struct PendingCopy {
    place: Place,
    offset: u64,
    bytes_per_row: u32,
    rows: u32,
    /// Texels, whole BC7 blocks for BC7.
    width: u32,
    height: u32,
}

/// Row pitch and placement alignment of buffer-to-texture copies
/// (`wgpu::COPY_BYTES_PER_ROW_ALIGNMENT`, DirectX 12's 512-byte placement).
const ROW_ALIGN: u32 = 256;
const OFFSET_ALIGN: usize = 512;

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
            atlases: Default::default(),
            pages: Default::default(),
            staging: Vec::new(),
            copies: Vec::new(),
        }
    }

    /// Whether thumbnails can go to the GPU as BC7.
    pub fn takes_bc7(&self) -> bool {
        self.bc
    }

    /// Makes the texture of a new page.
    fn make_page(&mut self, rgba: bool, spot: Spot) {
        use eframe::egui_wgpu::wgpu;
        let px = CLASSES[spot.class].page_px();
        let format = if rgba {
            wgpu::TextureFormat::Rgba8Unorm
        } else {
            wgpu::TextureFormat::Bc7RgbaUnorm
        };
        let texture = self.state.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("thumbnail atlas"),
            size: wgpu::Extent3d {
                width: px,
                height: px,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let id = self.state.renderer.write().register_native_texture(
            &self.state.device,
            &view,
            wgpu::FilterMode::Linear,
        );
        let pages = &mut self.pages[usize::from(rgba)][spot.class];
        if pages.len() <= spot.page {
            pages.resize_with(spot.page + 1, || None);
        }
        pages[spot.page] = Some(AtlasPage { texture, id });
    }

    fn page(&self, place: Place) -> Option<&AtlasPage> {
        let pages = &self.pages[usize::from(place.rgba)][place.spot.class];
        pages.get(place.spot.page)?.as_ref()
    }
}

impl Upload for Gpu {
    fn upload(&mut self, thumb: &Thumb) -> Option<Uploaded> {
        let (w, h) = (thumb.width, thumb.height);
        if w == 0 || h == 0 {
            return None;
        }
        // BC7 is whole 4x4 blocks; the picture is the top-left part.
        let rgba_pixels;
        let (rgba, tw, th, data, row, rows) = match &thumb.pixels {
            Pixels::Bc7(blocks) if self.bc => {
                let (bw, bh) = (w.div_ceil(4), h.div_ceil(4));
                (false, bw * 4, bh * 4, blocks.as_slice(), bw * 16, bh)
            }
            Pixels::Bc7(_) => {
                rgba_pixels = thumb.to_rgba();
                (true, w, h, rgba_pixels.as_slice(), w * 4, h)
            }
            Pixels::Rgba(p) => (true, w, h, p.as_slice(), w * 4, h),
        };
        if data.len() < row as usize * rows as usize {
            return None;
        }
        let class = Atlas::class_for(tw, th)?;
        let (spot, page) = self.atlases[usize::from(rgba)].alloc(class);
        let place = Place { rgba, spot };
        if page == Page::New || self.page(place).is_none() {
            self.make_page(rgba, spot);
        }
        let id = self.page(place)?.id;
        let (offset, pitch) = stage(&mut self.staging, data, row, rows);
        self.copies.push(PendingCopy {
            place,
            offset: offset as u64,
            bytes_per_row: pitch,
            rows,
            width: tw,
            height: th,
        });
        let (x, y) = spot.origin();
        let page_px = CLASSES[class].page_px() as f32;
        let uv = Rect::from_min_max(
            egui::pos2(x as f32 / page_px, y as f32 / page_px),
            egui::pos2((x + w) as f32 / page_px, (y + h) as f32 / page_px),
        );
        let shown = Shown {
            id,
            uv,
            size: Vec2::new(w as f32, h as f32),
        };
        // A whole slot, gutter included: what the budget counts.
        let slot = CLASSES[class].slot() as usize;
        let bytes = slot * slot * if rgba { 4 } else { 1 };
        Some(Uploaded {
            shown,
            bytes,
            place,
        })
    }

    fn free(&mut self, place: Place) {
        // A copy still waiting for this slot is dropped with it.
        self.copies.retain(|c| c.place != place);
        if self.atlases[usize::from(place.rgba)].free(place.spot) {
            let pages = &mut self.pages[usize::from(place.rgba)][place.spot.class];
            if let Some(page) = pages.get_mut(place.spot.page).and_then(Option::take) {
                self.state.renderer.write().free_texture(&page.id);
                page.texture.destroy();
            }
        }
    }

    fn flush(&mut self) {
        use eframe::egui_wgpu::wgpu;
        if self.copies.is_empty() {
            self.staging.clear();
            return;
        }
        let len = self
            .staging
            .len()
            .next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT as usize);
        self.staging.resize(len, 0);
        let device = &self.state.device;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("thumbnail uploads"),
            size: len as u64,
            usage: wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: true,
        });
        let mapped = buffer.slice(..).get_mapped_range_mut();
        match mapped {
            Ok(mut view) => view.copy_from_slice(&self.staging),
            Err(_) => {
                // Not mapped (the device is lost): the slots stay blank.
                self.staging.clear();
                self.copies.clear();
                return;
            }
        }
        buffer.unmap();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("thumbnail uploads"),
        });
        for copy in &self.copies {
            let Some(page) = self.page(copy.place) else {
                continue;
            };
            let (x, y) = copy.place.spot.origin();
            encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: copy.offset,
                        bytes_per_row: Some(copy.bytes_per_row),
                        rows_per_image: Some(copy.rows),
                    },
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &page.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: copy.width,
                    height: copy.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        self.state.queue.submit([encoder.finish()]);
        self.staging.clear();
        self.copies.clear();
    }
}

/// Appends `rows` rows of `row` bytes from `data` to `staging` for a copy to
/// a texture: at a 512-byte offset, each row padded to 256 bytes. Returns
/// the offset and the padded row length.
fn stage(staging: &mut Vec<u8>, data: &[u8], row: u32, rows: u32) -> (usize, u32) {
    let pitch = row.next_multiple_of(ROW_ALIGN);
    let offset = staging.len().next_multiple_of(OFFSET_ALIGN);
    staging.resize(offset, 0);
    for line in data.chunks_exact(row as usize).take(rows as usize) {
        staging.extend_from_slice(line);
        staging.resize(staging.len() + (pitch - row) as usize, 0);
    }
    (offset, pitch)
}

/// Whether a thumbnail not made for this reason may be made later.
fn may_pass(e: &Error) -> bool {
    matches!(
        e,
        Error::TimedOut | Error::Refused | Error::Unreadable(_) | Error::Skipped(_)
    )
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

    /// Pretends to upload: 1,000 bytes a thumbnail, each in a slot of its
    /// own; keeps what was freed and counts the flushes.
    #[derive(Clone, Default)]
    struct FakeGpu {
        next: Arc<Mutex<u32>>,
        freed: Arc<Mutex<Vec<Place>>>,
        flushed: Arc<Mutex<usize>>,
    }

    impl Upload for FakeGpu {
        fn upload(&mut self, thumb: &Thumb) -> Option<Uploaded> {
            let mut next = self.next.lock().unwrap();
            *next += 1;
            let shown = Shown {
                id: TextureId::User(u64::from(*next)),
                uv: Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                size: Vec2::new(thumb.width as f32, thumb.height as f32),
            };
            let spot = Spot {
                class: 0,
                page: 0,
                slot: *next,
            };
            Some(Uploaded {
                shown,
                bytes: 1000,
                place: Place { rgba: false, spot },
            })
        }

        fn free(&mut self, place: Place) {
            self.freed.lock().unwrap().push(place);
        }

        fn flush(&mut self) {
            *self.flushed.lock().unwrap() += 1;
        }
    }

    /// Files named "bad*" have no thumbnail, "denied*" cannot be read;
    /// others are 2x2.
    struct Fake;

    impl Decoder for Fake {
        fn decode(&self, path: &Path, _edge: u32) -> Result<Image, Error> {
            if path.to_string_lossy().starts_with("bad") {
                return Err(Error::Unsupported);
            }
            if path.to_string_lossy().starts_with("denied") {
                return Err(Error::Unreadable("permission denied".into()));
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
                .all(|n| t.shown.contains_key(&req(n)) || t.failed.contains_key(&req(n)));
            if done {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "never answered");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn visible_thumbnails_arrive_and_failures_are_not_asked_again() {
        let gpu = FakeGpu::default();
        let mut t = thumbs(gpu.clone());
        settle(&mut t, &["a", "b", "bad"]);
        assert!(*gpu.flushed.lock().unwrap() > 0, "uploads are flushed");
        let a = t.get(&req("a")).unwrap();
        assert_eq!(a.size, Vec2::new(2.0, 2.0));
        assert!(t.get(&req("bad")).is_none());
        assert!(t.failed.contains_key(&req("bad")));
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
    fn files_that_cannot_be_read_do_not_give_up_their_type() {
        let mut t = thumbs(FakeGpu::default());
        let denied: Vec<String> = (0..2 * GIVE_UP).map(|i| format!("denied{i}.jpg")).collect();
        let denied: Vec<&str> = denied.iter().map(String::as_str).collect();
        settle(&mut t, &denied);
        settle(&mut t, &["fine.jpg"]);
        assert!(t.get(&req("fine.jpg")).is_some());
        for e in [Error::Refused, Error::TimedOut] {
            let mut t = thumbs(FakeGpu::default());
            for i in 0..2 * GIVE_UP {
                t.tally(&Done {
                    request: req(&format!("{i}.jpg")),
                    generation: 1,
                    result: Err(e.clone()),
                    from_cache: false,
                });
            }
            assert!(t.worth_asking(&req("fine.jpg")), "{e}");
        }
    }

    #[test]
    fn what_may_have_passed_is_asked_for_again() {
        let mut t = thumbs(FakeGpu::default());
        settle(&mut t, &["denied.jpg", "bad.jpg"]);
        let (denied, bad, now) = (req("denied.jpg"), req("bad.jpg"), Instant::now());
        assert!(t.has_failed(&denied, now) && t.has_failed(&bad, now));
        // After a while...
        let later = now + TRY_AGAIN;
        assert!(!t.has_failed(&denied, later) && t.has_failed(&bad, later));
        // ...or on F5.
        t.retry();
        t.want([denied.clone(), bad.clone()]);
        assert!(t.asked.contains(&denied) && !t.asked.contains(&bad));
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
    fn staged_rows_are_aligned_for_texture_copies() {
        let mut staging = vec![7u8; 3];
        // Two BC7 rows of 24 blocks (96 px): 384 bytes each, padded to 512.
        let data: Vec<u8> = (0..768).map(|i| (i % 251) as u8).collect();
        let (offset, pitch) = stage(&mut staging, &data, 384, 2);
        assert_eq!((offset, pitch), (512, 512));
        assert_eq!(staging.len(), 512 + 2 * 512);
        assert_eq!(&staging[512..896], &data[..384]);
        assert!(staging[896..1024].iter().all(|&b| b == 0), "row padding");
        assert_eq!(&staging[1024..1408], &data[384..]);
        // The next copy starts at the next 512 bytes.
        let (offset, _) = stage(&mut staging, &[1; 16], 16, 1);
        assert_eq!(offset, 1536);
    }

    #[test]
    fn without_a_gpu_nothing_is_started() {
        let mut t = Thumbs::off();
        assert!(!t.is_on());
        t.poll();
        t.want([req("a")]);
        assert!(t.get(&req("a")).is_none());
    }

    /// Thumbnails put on every GPU there is through [`Gpu`], and read back
    /// from their atlas pages by a shader: the pixels must be those the CPU
    /// decodes.
    /// `cargo test -p crowbar-app --release -- --ignored on_the_gpu --nocapture`.
    #[test]
    #[ignore = "needs a GPU"]
    fn thumbnails_arrive_whole_on_the_gpu() {
        use eframe::egui_wgpu::{wgpu, RenderState, Renderer, RendererOptions};
        fn wait<F: std::future::Future>(f: F) -> F::Output {
            let mut f = std::pin::pin!(f);
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            loop {
                match f.as_mut().poll(&mut cx) {
                    std::task::Poll::Ready(out) => return out,
                    std::task::Poll::Pending => std::thread::yield_now(),
                }
            }
        }
        const READ: &str = "
            @group(0) @binding(0) var page: texture_2d<f32>;
            @group(0) @binding(1) var<storage, read_write> out: array<u32>;
            @compute @workgroup_size(8, 8)
            fn load(@builtin(global_invocation_id) at: vec3u) {
                let size = textureDimensions(page);
                if (at.x < size.x && at.y < size.y) {
                    out[at.y * size.x + at.x] = pack4x8unorm(textureLoad(page, at.xy, 0));
                }
            }";
        // Soft and sharp parts, premultiplied, sides that are no multiple of 4.
        let (w, h) = (255u32, 190u32);
        let image = Image {
            width: w,
            height: h,
            rgba: (0..h)
                .flat_map(|y| {
                    (0..w).flat_map(move |x| {
                        let a = if y < 60 { 255 - x as u8 / 2 } else { 255 };
                        let dark = y > 120 && (x / 3 + y / 5) % 2 == 0;
                        [x as u8, y as u8, 90]
                            .map(|c| if dark { 0 } else { c.min(a) })
                            .into_iter()
                            .chain([a])
                    })
                })
                .collect(),
        };
        let Some(blocks) = crowbar_thumbs::bc7::encode(&image) else {
            return;
        };
        let bc7 = Thumb {
            width: w,
            height: h,
            pixels: Pixels::Bc7(blocks),
        };
        let rgba = Thumb {
            width: w,
            height: h,
            pixels: Pixels::Rgba(bc7.to_rgba()),
        };
        let instance = wgpu::Instance::default();
        for adapter in wait(instance.enumerate_adapters(wgpu::Backends::all())) {
            let info = adapter.get_info();
            let name = format!("{} ({:?}, {:?})", info.name, info.backend, info.device_type);
            let bc = bc7_feature(&adapter);
            let made = wait(adapter.request_device(&wgpu::DeviceDescriptor {
                required_features: bc,
                required_limits: adapter.limits(),
                ..Default::default()
            }));
            let (device, queue) = match made {
                Ok(made) => made,
                Err(e) => {
                    println!("{name}: {e}");
                    continue;
                }
            };
            let target_format = wgpu::TextureFormat::Rgba8Unorm;
            let renderer = Renderer::new(&device, target_format, RendererOptions::default());
            let mut gpu = Gpu::new(&RenderState {
                adapter,
                available_adapters: Vec::new(),
                instance: instance.clone(),
                device: device.clone(),
                queue: queue.clone(),
                target_format,
                renderer: Arc::new(egui::mutex::RwLock::new(renderer)),
            });
            assert_eq!(gpu.takes_bc7(), !bc.is_empty());
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: None,
                source: wgpu::ShaderSource::Wgsl(READ.into()),
            });
            for thumb in [&bc7, &rgba] {
                // The second slot of the page: one with neighbours.
                gpu.upload(thumb).unwrap();
                let place = gpu.upload(thumb).unwrap().place;
                gpu.flush();
                assert_eq!(
                    place.rgba,
                    bc.is_empty() || matches!(thumb.pixels, Pixels::Rgba(_))
                );
                let page = &gpu.page(place).unwrap().texture;
                let side = page.width();
                let size = u64::from(side * side * 4);
                let buffer = |usage| {
                    device.create_buffer(&wgpu::BufferDescriptor {
                        label: None,
                        size,
                        usage,
                        mapped_at_creation: false,
                    })
                };
                let out = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
                let read = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
                let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: None,
                    layout: None,
                    module: &shader,
                    entry_point: Some("load"),
                    compilation_options: Default::default(),
                    cache: None,
                });
                let view = page.create_view(&Default::default());
                let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &pipeline.get_bind_group_layout(0),
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: out.as_entire_binding(),
                        },
                    ],
                });
                let mut encoder = device.create_command_encoder(&Default::default());
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_pipeline(&pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.dispatch_workgroups(side.div_ceil(8), side.div_ceil(8), 1);
                drop(pass);
                encoder.copy_buffer_to_buffer(&out, 0, &read, 0, size);
                queue.submit([encoder.finish()]);
                read.slice(..)
                    .map_async(wgpu::MapMode::Read, |r| r.unwrap());
                device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
                let pixels = read.slice(..).get_mapped_range().unwrap().to_vec();
                read.unmap();
                let (left, top) = place.spot.origin();
                let mut most = 0;
                for y in 0..h {
                    let at = (((top + y) * side + left) * 4) as usize;
                    let want = &rgba.to_rgba()[(y * w * 4) as usize..][..(w * 4) as usize];
                    for (a, b) in pixels[at..at + want.len()].iter().zip(want) {
                        most = most.max(a.abs_diff(*b));
                    }
                }
                println!("{name}: {thumb:?} off by {most} at most");
                assert!(most <= 1, "{name}: {thumb:?}");
            }
        }
    }
}
