//! Phase 5a: what a thumbnail costs, step by step, to decide what runs where.
//!
//! - Decode (WIC): the whole image, or straight to thumbnail size through
//!   WIC's scaler, or at the decoder's closest reduced size
//!   (`IWICBitmapSourceTransform`: JPEG decodes at 1/2, 1/4, 1/8 for free).
//! - Downscale a full decode: on the CPU (WIC's Fant scaler) or on the GPU
//!   (a box-filter compute shader), including upload and read-back.
//! - BC7: on the GPU (`block_compression`, wgpu compute) in batches, or on
//!   the CPU (Intel's ISPC encoder), with the quality each gives (PSNR).
//!
//! `--make-fixture-photos <folder> <N>` writes N 12 MP test photos (3 in 4
//! JPEG, the rest PNG) with smooth gradients and noise, so they compress like
//! real photos.

use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Longest side of the thumbnails measured.
pub const THUMB: u32 = 256;
/// Thumbnails per GPU BC7 batch (one dispatch per batch).
const BATCH: usize = 32;
/// Below this PSNR an ultra fast BC7 encode is redone at "very fast".
const ADAPTIVE_DB: f64 = 38.0;
/// Full decodes kept for the downscale comparison (48 MB each at 12 MP).
const SAMPLE: usize = 24;

pub fn make_photos(folder: &Path, count: usize) -> Result<(), String> {
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let (w, h) = (4000u32, 3000u32);
    let started = Instant::now();
    (0..count).into_par_iter().try_for_each(|i| {
        let png = i % 4 == 3;
        let name = format!("photo_{i:04}.{}", if png { "png" } else { "jpg" });
        let pixels = photo_pixels(w, h, i as u32);
        imp::encode(&folder.join(name), w, h, &pixels, png)
    })?;
    println!(
        "created {count} photos of {w}x{h} in {} ({:.1} s)",
        folder.display(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

/// 24-bit BGR pixels: gradients, a few soft shapes and noise.
fn photo_pixels(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 3) as usize];
    out.par_chunks_mut((w * 3) as usize)
        .enumerate()
        .for_each(|(y, row)| {
            let mut state = (y as u32 + 1).wrapping_mul(2_654_435_761) ^ seed.wrapping_mul(97);
            let fy = y as f32 / h as f32;
            for x in 0..w as usize {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let noise = (state % 25) as f32 - 12.0;
                let fx = x as f32 / w as f32;
                let wave = ((fx * 9.0 + seed as f32).sin() * (fy * 7.0).cos() + 1.0) * 60.0;
                let b = 40.0 + fx * 150.0 + noise;
                let g = 30.0 + fy * 120.0 + wave + noise;
                let r = 200.0 - fx * 100.0 + wave * 0.5 + noise;
                row[x * 3] = b.clamp(0.0, 255.0) as u8;
                row[x * 3 + 1] = g.clamp(0.0, 255.0) as u8;
                row[x * 3 + 2] = r.clamp(0.0, 255.0) as u8;
            }
        });
    out
}

/// Thumbnail size for an image, as the app makes them.
fn thumb_size(w: u32, h: u32) -> (u32, u32) {
    crowbar_thumbs::thumb_size(w, h, THUMB)
}

/// Rounds up to a multiple of 4 (BC7 works on 4x4 blocks).
fn round4(n: u32) -> u32 {
    n.div_ceil(4) * 4
}

/// "mean X dB, worst Y dB" over per-image PSNRs.
fn quality(v: &[f64]) -> String {
    let mean = v.iter().sum::<f64>() / v.len().max(1) as f64;
    let worst = v.iter().copied().fold(f64::INFINITY, f64::min);
    format!("PSNR mean {mean:.1} dB, worst {worst:.1} dB")
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v.get(v.len() / 2).copied().unwrap_or_default()
}

fn ms(d: Duration) -> String {
    format!("{:.2} ms", d.as_secs_f64() * 1e3)
}

/// The images in `folder` (not below it) that WIC is asked to decode.
fn images(folder: &Path, limit: usize) -> Result<Vec<PathBuf>, String> {
    const EXT: [&str; 10] = [
        "jpg", "jpeg", "png", "bmp", "gif", "tif", "tiff", "heic", "webp", "avif",
    ];
    let mut out: Vec<PathBuf> = std::fs::read_dir(folder)
        .map_err(|e| format!("{}: {e}", folder.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| EXT.contains(&e.to_ascii_lowercase().as_str()))
        })
        .collect();
    out.sort();
    out.truncate(limit);
    if out.is_empty() {
        return Err(format!("no images in {}", folder.display()));
    }
    Ok(out)
}

/// PSNR of the RGB channels of `b` against `a` (both RGBA, same size).
fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mut sum = 0f64;
    let mut n = 0usize;
    for (pa, pb) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
        for c in 0..3 {
            let d = pa[c] as f64 - pb[c] as f64;
            sum += d * d;
            n += 1;
        }
    }
    let mse = sum / n.max(1) as f64;
    if mse == 0.0 {
        99.0
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

/// BGRA to RGBA in place.
fn swap_rb(pixels: &mut [u8]) {
    for p in pixels.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
}

/// Copies `w`x`h` RGBA into a `pw`x`ph` buffer, repeating the last row and
/// column into the padding (so blocks at the edge do not mix in black).
fn pad(rgba: &[u8], w: u32, h: u32, pw: u32, ph: u32) -> Vec<u8> {
    let mut out = vec![0u8; (pw * ph * 4) as usize];
    for y in 0..ph {
        let sy = y.min(h - 1);
        for x in 0..pw {
            let sx = x.min(w - 1);
            let s = ((sy * w + sx) * 4) as usize;
            let d = ((y * pw + x) * 4) as usize;
            out[d..d + 4].copy_from_slice(&rgba[s..s + 4]);
        }
    }
    out
}

/// Drops `files` from Windows' file cache: opening a file unbuffered makes
/// the file system write back and drop its cached pages, so the next read
/// comes from the disk. No admin needed.
fn evict(files: &[PathBuf]) -> Result<(), String> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    for f in files {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_NO_BUFFERING)
            .open(f)
            .map_err(|e| format!("{}: {e}", f.display()))?;
    }
    Ok(())
}

/// `--thumbs-cold <folder> [--runs N]`: the app's pool (no disk cache) on
/// files read from the disk itself: they are dropped from Windows' file
/// cache before each run. Shows what a spinning disk costs.
pub fn cold(folder: &Path, runs: usize, limit: usize) -> Result<(), String> {
    let files = images(folder, limit)?;
    let bytes: u64 = files
        .iter()
        .filter_map(|f| std::fs::metadata(f).ok())
        .map(|m| m.len())
        .sum();
    let root = crowbar_thumbs::root_of(&files[0]);
    let threads = crowbar_thumbs::default_threads();
    println!(
        "{} images, {:.0} MB, on {} ({:?}); {threads} workers, at most {} on a spinning disk",
        files.len(),
        bytes as f64 / 1e6,
        root.display(),
        crowbar_thumbs::classify_root(&root),
        crowbar_thumbs::MAX_SPINNING
    );
    let requests: Vec<crowbar_thumbs::Request> = files
        .iter()
        .map(|f| crowbar_thumbs::Request {
            path: f.clone(),
            edge: THUMB,
            size: 0,
            modified: None,
            cloud: false,
        })
        .collect();
    let (mut firsts, mut alls) = (Vec::new(), Vec::new());
    for run in 0..runs {
        evict(&files)?;
        let (pool, answers) = crowbar_thumbs::Thumbnailer::new(
            threads,
            crowbar_thumbs::default_decoder(),
            None,
            || {},
        );
        let t = Instant::now();
        pool.submit(requests.clone());
        let mut first = None;
        for _ in 0..requests.len() {
            let done = answers
                .recv_timeout(Duration::from_secs(120))
                .map_err(|_| "crowbar-thumbs: no answer within 120 s".to_string())?;
            done.result
                .map_err(|e| format!("{}: {e}", done.request.path.display()))?;
            first.get_or_insert(t.elapsed());
        }
        let all = t.elapsed();
        let first = first.unwrap_or(all);
        println!(
            "  run {}: first after {}, all after {} ({:.1} images/s, {:.1} MB/s)",
            run + 1,
            ms(first),
            ms(all),
            files.len() as f64 / all.as_secs_f64(),
            bytes as f64 / 1e6 / all.as_secs_f64()
        );
        firsts.push(first);
        alls.push(all);
    }
    println!(
        "  median: first after {}, all after {}",
        ms(median(firsts)),
        ms(median(alls))
    );
    Ok(())
}

pub fn run(folder: &Path, runs: usize, limit: usize) -> Result<(), String> {
    let files = images(folder, limit)?;
    let threads = rayon::current_num_threads();
    println!(
        "folder: {}   images: {}   runs: {runs}   thumbnail: {THUMB} px   threads: {threads}\n",
        folder.display(),
        files.len()
    );
    let _com = imp::Com::init()?;
    let wic = imp::Wic::new()?;
    // Warm the file cache: every later number is decoding, not disk.
    for f in &files {
        let _ = std::fs::read(f);
    }

    // 1. Decode, one image at a time.
    println!("Decode, single thread (median per image over all images and runs)");
    let mut full = Vec::new();
    let mut scaled = Vec::new();
    let mut closest = Vec::new();
    let (mut reduced, mut kept, mut example) = (0usize, 0usize, None);
    let mut sources = Vec::new();
    for _ in 0..runs {
        for f in &files {
            let t = Instant::now();
            let img = wic.decode_full(f)?;
            full.push(t.elapsed());
            let (tw, th) = thumb_size(img.width, img.height);
            let t = Instant::now();
            let _ = wic.decode_scaled(f, tw, th)?;
            scaled.push(t.elapsed());
            let t = Instant::now();
            let (cw, ch) = wic.decode_closest(f, tw, th)?;
            closest.push(t.elapsed());
            if reduced + kept < files.len() {
                if (cw, ch) == (img.width, img.height) {
                    kept += 1;
                } else {
                    reduced += 1;
                    example.get_or_insert(format!("{}x{} -> {cw}x{ch}", img.width, img.height));
                }
            }
            if sources.len() < SAMPLE {
                sources.push(img);
            }
        }
    }
    println!(
        "  full decode to BGRA          {:>10}",
        ms(median(full.clone()))
    );
    println!(
        "  WIC scaler to {THUMB} px        {:>10}",
        ms(median(scaled.clone()))
    );
    println!(
        "  decoder's closest size        {:>10}",
        ms(median(closest))
    );
    println!(
        "      the decoder reduced {reduced} images{}, decoded {kept} at full size",
        example.map(|e| format!(" (e.g. {e})")).unwrap_or_default()
    );

    // 2. Downscale a full decode: CPU vs GPU.
    println!(
        "\nDownscale a full decode to {THUMB} px (median per image, first {} images)",
        sources.len()
    );
    let mut cpu = Vec::new();
    for _ in 0..runs {
        for img in &sources {
            let (tw, th) = thumb_size(img.width, img.height);
            let t = Instant::now();
            let _ = wic.scale_memory(img, tw, th)?;
            cpu.push(t.elapsed());
        }
    }
    println!("  CPU, WIC Fant                {:>10}", ms(median(cpu)));
    let gpu = match imp::Gpu::new() {
        Ok(gpu) => Some(gpu),
        Err(e) => {
            println!("  GPU: not available ({e})");
            None
        }
    };
    if let Some(gpu) = &gpu {
        println!("  GPU adapter: {}", gpu.name);
        let (mut total, mut upload, mut kernel) = (Vec::new(), Vec::new(), Vec::new());
        let mut psnrs = Vec::new();
        for run in 0..runs {
            for img in &sources {
                let (tw, th) = thumb_size(img.width, img.height);
                let r = gpu.downscale(img, tw, th)?;
                total.push(r.total);
                upload.push(r.upload);
                kernel.push(r.kernel);
                if run == 0 {
                    let mut fant = wic.scale_memory(img, tw, th)?;
                    swap_rb(&mut fant);
                    psnrs.push(psnr(&fant, &r.rgba));
                }
            }
        }
        println!(
            "  GPU, box filter              {:>10}  (upload {}, filter + read-back {})",
            ms(median(total)),
            ms(median(upload)),
            ms(median(kernel))
        );
        println!("      against WIC Fant: {}", quality(&psnrs));
    }
    drop(sources);

    // 3. Whole-image pipelines in parallel, as the app would run them.
    println!("\nDecode to a {THUMB} px thumbnail, {threads} threads (images per second)");
    for (name, scaled) in [("full decode + WIC Fant", false), ("WIC scaler", true)] {
        let mut best = Duration::MAX;
        for _ in 0..runs {
            let t = Instant::now();
            files.par_iter().try_for_each(|f| -> Result<(), String> {
                let _com = imp::Com::init()?;
                let wic = imp::Wic::new()?;
                if scaled {
                    let (w, h) = wic.size(f)?;
                    let (tw, th) = thumb_size(w, h);
                    wic.decode_scaled(f, tw, th)?;
                } else {
                    let img = wic.decode_full(f)?;
                    let (tw, th) = thumb_size(img.width, img.height);
                    wic.scale_memory(&img, tw, th)?;
                }
                Ok(())
            })?;
            best = best.min(t.elapsed());
        }
        println!(
            "  {name:<28} {:>8.1} images/s  ({} for {})",
            files.len() as f64 / best.as_secs_f64(),
            ms(best),
            files.len()
        );
    }

    // The real thing: crowbar-thumbs' workers and WIC decoder (premultiplied,
    // turned upright), as the app will run it.
    let threads_used = crowbar_thumbs::default_threads();
    let mut best = Duration::MAX;
    for _ in 0..runs {
        let (pool, answers) = crowbar_thumbs::Thumbnailer::new(
            threads_used,
            crowbar_thumbs::default_decoder(),
            None,
            || {},
        );
        let t = Instant::now();
        pool.submit(
            files
                .iter()
                .map(|f| crowbar_thumbs::Request {
                    path: f.clone(),
                    edge: THUMB,
                    size: 0,
                    modified: None,
                    cloud: false,
                })
                .collect(),
        );
        for _ in 0..files.len() {
            let done = answers
                .recv_timeout(Duration::from_secs(60))
                .map_err(|_| "crowbar-thumbs: no answer within 60 s".to_string())?;
            done.result
                .map_err(|e| format!("{}: {e}", done.request.path.display()))?;
        }
        best = best.min(t.elapsed());
    }
    println!(
        "  {:<28} {:>8.1} images/s  ({} for {}, {threads_used} workers)",
        "crowbar-thumbs",
        files.len() as f64 / best.as_secs_f64(),
        ms(best),
        files.len()
    );
    cached_runs(&files, threads_used, runs)?;

    // 4. BC7.
    println!("\nBC7 of {THUMB} px thumbnails (per thumbnail; PSNR against the RGBA thumbnail)");
    let padded = files
        .iter()
        .map(|f| {
            let (w, h) = wic.size(f)?;
            let (tw, th) = thumb_size(w, h);
            let mut px = wic.decode_scaled(f, tw, th)?;
            swap_rb(&mut px);
            let (pw, ph) = (round4(tw), round4(th));
            Ok((pw, ph, pad(&px, tw, th, pw, ph)))
        })
        .collect::<Result<Vec<(u32, u32, Vec<u8>)>, String>>()?;
    let presets: Presets = [
        ("ultra fast", 0usize),
        ("very fast", 1),
        ("fast", 2),
        ("basic", 3),
    ];
    for (name, preset) in presets {
        let settings = imp::ispc_settings(preset);
        let mut per = Vec::new();
        let mut psnrs = Vec::new();
        for run in 0..runs {
            for (w, h, px) in &padded {
                let t = Instant::now();
                let blocks = imp::ispc_bc7(&settings, px, *w, *h);
                per.push(t.elapsed());
                if run == 0 {
                    psnrs.push(psnr(px, &decode_bc7(&blocks, *w, *h)));
                }
            }
        }
        let one = median(per);
        let t = Instant::now();
        padded.par_iter().for_each(|(w, h, px)| {
            imp::ispc_bc7(&settings, px, *w, *h);
        });
        let all = t.elapsed();
        println!(
            "  CPU {name:<11} 1 thread {:>10}, {threads} threads {:>8.0}/s  {}",
            ms(one),
            padded.len() as f64 / all.as_secs_f64(),
            quality(&psnrs)
        );
    }
    // Ultra fast, and very fast again only where ultra fast falls short.
    let (fast, careful) = (imp::ispc_settings(0), imp::ispc_settings(1));
    let adaptive = |(w, h, px): &(u32, u32, Vec<u8>)| {
        let blocks = imp::ispc_bc7(&fast, px, *w, *h);
        let q = psnr(px, &decode_bc7(&blocks, *w, *h));
        if q >= ADAPTIVE_DB {
            (q, false)
        } else {
            (
                psnr(
                    px,
                    &decode_bc7(&imp::ispc_bc7(&careful, px, *w, *h), *w, *h),
                ),
                true,
            )
        }
    };
    let mut per = Vec::new();
    let mut psnrs = Vec::new();
    let mut redone = 0;
    for run in 0..runs {
        for t in &padded {
            let start = Instant::now();
            let (q, again) = adaptive(t);
            per.push(start.elapsed());
            if run == 0 {
                psnrs.push(q);
                redone += usize::from(again);
            }
        }
    }
    let t = Instant::now();
    padded.par_iter().for_each(|t| {
        adaptive(t);
    });
    let all = t.elapsed();
    println!(
        "  CPU adaptive    1 thread {:>10} (mean {}), {threads} threads {:>6.0}/s  {}",
        ms(median(per.clone())),
        ms(per.iter().sum::<Duration>() / per.len().max(1) as u32),
        padded.len() as f64 / all.as_secs_f64(),
        quality(&psnrs)
    );
    println!(
        "      ultra fast, then very fast below {ADAPTIVE_DB} dB: {redone} of {} redone",
        padded.len()
    );
    match &gpu {
        Some(gpu) if gpu.backend == wgpu::Backend::Dx12 && !dxc_chosen() => println!(
            "  GPU: skipped on DX12 with FXC, which cannot compile the BC7 shader \
             (error X3511 after minutes);\n       set WGPU_DX12_COMPILER=dxc with \
             dxcompiler.dll on PATH, or WGPU_BACKEND=vulkan"
        ),
        Some(gpu) => gpu_bc7(gpu, &padded, &presets, runs)?,
        None => {}
    }
    println!("\n(warm file cache; medians unless noted)");
    Ok(())
}

/// The disk cache (5c), in a temporary folder: a cold pass (decode, then BC7
/// and store after each answer) and warm passes (all from the cache).
fn cached_runs(files: &[PathBuf], threads: usize, runs: usize) -> Result<(), String> {
    use crowbar_thumbs::{Cache, Request, Thumbnailer};
    let dir = std::env::temp_dir().join(format!("crowbar-bench-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let requests: Vec<Request> = files
        .iter()
        .map(|f| Request {
            path: f.clone(),
            edge: THUMB,
            size: 0,
            modified: Some(std::time::UNIX_EPOCH), // without one it is not cached
            cloud: false,
        })
        .collect();
    // One pass: time until every answer is in, and until the pool has also
    // finished storing (dropping it waits for the workers). Counts cache hits.
    let pass = |cache: &Arc<Cache>| -> Result<(Duration, Duration, usize), String> {
        let (pool, answers) = Thumbnailer::new(
            threads,
            crowbar_thumbs::default_decoder(),
            Some(Arc::clone(cache)),
            || {},
        );
        let t = Instant::now();
        pool.submit(requests.clone());
        let mut hits = 0;
        for _ in 0..requests.len() {
            let done = answers
                .recv_timeout(Duration::from_secs(60))
                .map_err(|_| "crowbar-thumbs: no answer within 60 s".to_string())?;
            done.result
                .map_err(|e| format!("{}: {e}", done.request.path.display()))?;
            hits += usize::from(done.from_cache);
        }
        let answered = t.elapsed();
        while !pool.idle() {
            std::thread::sleep(Duration::from_micros(200));
        }
        Ok((answered, t.elapsed(), hits))
    };
    let result = (|| {
        let open = |d: &Path| Cache::open(d, crowbar_thumbs::cache::DEFAULT_BYTES).map(Arc::new);
        // Cold: each run starts from an empty cache.
        let (mut cold, mut cold_stored, mut size) = (Duration::MAX, Duration::MAX, 0);
        for _ in 0..runs {
            drop(std::fs::remove_dir_all(&dir));
            let cache = open(&dir).map_err(|e| e.to_string())?;
            let (answered, stored, _) = pass(&cache)?;
            cold = cold.min(answered);
            cold_stored = cold_stored.min(stored);
            size = cache.bytes();
        }
        let t = Instant::now();
        let cache = open(&dir).map_err(|e| e.to_string())?;
        let reopen = t.elapsed();
        let mut warm = Duration::MAX;
        let mut hits = 0;
        for _ in 0..runs {
            let (answered, _, h) = pass(&cache)?;
            warm = warm.min(answered);
            hits = h;
        }
        let n = files.len() as f64;
        println!("\nThrough the disk cache (5c), {threads} workers, {THUMB} px");
        println!(
            "  cold: on screen              {:>8.1} images/s  ({})",
            n / cold.as_secs_f64(),
            ms(cold)
        );
        println!(
            "  cold: + BC7 and stored       {:>8.1} images/s  ({})",
            n / cold_stored.as_secs_f64(),
            ms(cold_stored)
        );
        println!(
            "  warm: from the cache         {:>8.1} images/s  ({}, {:.3} ms each; {hits} of {} hits)",
            n / warm.as_secs_f64(),
            ms(warm),
            warm.as_secs_f64() * 1e3 / n,
            files.len()
        );
        println!(
            "  cache: {:.1} MB for {} thumbnails ({:.1} KB each); reopened in {}",
            size as f64 / 1e6,
            files.len(),
            size as f64 / n / 1e3,
            ms(reopen)
        );
        Ok::<(), String>(())
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn dxc_chosen() -> bool {
    std::env::var("WGPU_DX12_COMPILER").is_ok_and(|v| v.to_ascii_lowercase().contains("dxc"))
}

type Presets = [(&'static str, usize); 4];

fn gpu_bc7(
    gpu: &imp::Gpu,
    padded: &[(u32, u32, Vec<u8>)],
    presets: &Presets,
    runs: usize,
) -> Result<(), String> {
    let t = Instant::now();
    let mut bc7 = gpu.bc7()?;
    println!(
        "  GPU compressor setup (shader compile): {}",
        ms(t.elapsed())
    );
    for &(name, preset) in presets {
        // One untimed batch first: pipelines and buffers settle.
        let _ = gpu.bc7_batch(&mut bc7, &padded[..padded.len().min(BATCH)], preset)?;
        let mut per = Vec::new();
        let mut psnrs = Vec::new();
        for run in 0..runs {
            for batch in padded.chunks(BATCH) {
                let t = Instant::now();
                let blocks = gpu.bc7_batch(&mut bc7, batch, preset)?;
                per.push(t.elapsed() / batch.len() as u32);
                if run == 0 {
                    psnrs.extend(
                        batch
                            .iter()
                            .zip(&blocks)
                            .map(|((w, h, px), b)| psnr(px, &decode_bc7(b, *w, *h))),
                    );
                }
            }
        }
        println!(
            "  GPU {name:<11} batches of {BATCH:<3} {:>10}  {}",
            ms(median(per)),
            quality(&psnrs)
        );
    }
    Ok(())
}

fn decode_bc7(blocks: &[u8], w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 4) as usize];
    block_compression::decode::decompress_blocks_as_rgba8(
        block_compression::CompressionVariant::BC7(block_compression::BC7Settings::opaque_fast()),
        w,
        h,
        blocks,
        &mut out,
    );
    out
}

/// A decoded image: BGRA, tightly packed.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

mod imp {
    use super::Image;
    use std::path::Path;
    use std::time::{Duration, Instant};
    use windows::core::{Interface, GUID, PCWSTR};
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };

    fn wide(p: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    fn err(what: &str, path: &Path, e: windows::core::Error) -> String {
        format!("{what} {}: {e}", path.display())
    }

    /// COM for this thread (multithreaded apartment), undone on drop.
    pub struct Com(());

    impl Com {
        pub fn init() -> Result<Self, String> {
            // SAFETY: no pointers; paired with CoUninitialize in Drop.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .map_err(|e| format!("COM: {e}"))?;
            Ok(Self(()))
        }
    }

    impl Drop for Com {
        fn drop(&mut self) {
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }

    pub struct Wic {
        factory: IWICImagingFactory,
    }

    impl Wic {
        pub fn new() -> Result<Self, String> {
            // SAFETY: plain COM creation on an initialized thread.
            let factory =
                unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                    .map_err(|e| format!("WIC: {e}"))?;
            Ok(Self { factory })
        }

        fn frame(&self, path: &Path) -> Result<IWICBitmapFrameDecode, String> {
            let name = wide(path);
            // SAFETY: a NUL-terminated path alive across the call.
            let decoder = unsafe {
                self.factory.CreateDecoderFromFilename(
                    PCWSTR(name.as_ptr()),
                    None,
                    GENERIC_READ,
                    WICDecodeMetadataCacheOnDemand,
                )
            }
            .map_err(|e| err("open", path, e))?;
            // SAFETY: plain COM call.
            unsafe { decoder.GetFrame(0) }.map_err(|e| err("frame of", path, e))
        }

        pub fn size(&self, path: &Path) -> Result<(u32, u32), String> {
            let frame = self.frame(path)?;
            let (mut w, mut h) = (0, 0);
            // SAFETY: two out-parameters.
            unsafe { frame.GetSize(&mut w, &mut h) }.map_err(|e| err("size of", path, e))?;
            Ok((w, h))
        }

        /// Converts any source to BGRA and copies its pixels out.
        fn copy_bgra(&self, source: &IWICBitmapSource, w: u32, h: u32) -> Result<Vec<u8>, String> {
            // SAFETY: plain COM calls; the buffer is exactly stride * height.
            unsafe {
                let conv = self
                    .factory
                    .CreateFormatConverter()
                    .map_err(|e| e.to_string())?;
                conv.Initialize(
                    source,
                    &GUID_WICPixelFormat32bppBGRA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .map_err(|e| e.to_string())?;
                let mut out = vec![0u8; (w * h * 4) as usize];
                conv.CopyPixels(std::ptr::null(), w * 4, &mut out)
                    .map_err(|e| e.to_string())?;
                Ok(out)
            }
        }

        pub fn decode_full(&self, path: &Path) -> Result<Image, String> {
            let frame = self.frame(path)?;
            let (mut w, mut h) = (0, 0);
            // SAFETY: two out-parameters.
            unsafe { frame.GetSize(&mut w, &mut h) }.map_err(|e| err("size of", path, e))?;
            let source: IWICBitmapSource = frame.cast().map_err(|e| e.to_string())?;
            let bgra = self.copy_bgra(&source, w, h)?;
            Ok(Image {
                width: w,
                height: h,
                bgra,
            })
        }

        /// Through WIC's scaler, straight from the decoder.
        pub fn decode_scaled(&self, path: &Path, w: u32, h: u32) -> Result<Vec<u8>, String> {
            let frame = self.frame(path)?;
            // SAFETY: plain COM calls.
            let scaler = unsafe {
                let scaler = self
                    .factory
                    .CreateBitmapScaler()
                    .map_err(|e| e.to_string())?;
                scaler
                    .Initialize(&frame, w, h, WICBitmapInterpolationModeFant)
                    .map_err(|e| err("scale", path, e))?;
                scaler
            };
            let source: IWICBitmapSource = scaler.cast().map_err(|e| e.to_string())?;
            self.copy_bgra(&source, w, h)
        }

        /// At the decoder's own closest size at or above `w`x`h` (falls back
        /// to the full size without a source transform). Returns that size.
        pub fn decode_closest(&self, path: &Path, w: u32, h: u32) -> Result<(u32, u32), String> {
            let frame = self.frame(path)?;
            let Ok(transform) = frame.cast::<IWICBitmapSourceTransform>() else {
                let (mut fw, mut fh) = (0, 0);
                // SAFETY: two out-parameters.
                unsafe { frame.GetSize(&mut fw, &mut fh) }.map_err(|e| e.to_string())?;
                return Ok((fw, fh));
            };
            let (mut cw, mut ch) = (w, h);
            let mut format: GUID = GUID_WICPixelFormat32bppBGRA;
            // SAFETY: out-parameters and a buffer of stride * height bytes.
            unsafe {
                transform
                    .GetClosestSize(&mut cw, &mut ch)
                    .map_err(|e| e.to_string())?;
                transform
                    .GetClosestPixelFormat(&mut format)
                    .map_err(|e| e.to_string())?;
                let bpp = if format == GUID_WICPixelFormat32bppBGRA
                    || format == GUID_WICPixelFormat32bppBGR
                {
                    4
                } else {
                    3
                };
                let stride = (cw * bpp).div_ceil(4) * 4;
                let mut out = vec![0u8; (stride * ch) as usize];
                transform
                    .CopyPixels(
                        std::ptr::null(),
                        cw,
                        ch,
                        &format,
                        WICBitmapTransformRotate0,
                        stride,
                        &mut out,
                    )
                    .map_err(|e| err("closest-size decode of", path, e))?;
            }
            Ok((cw, ch))
        }

        /// Downscales a decoded image on the CPU with WIC's Fant scaler.
        pub fn scale_memory(&self, img: &Image, w: u32, h: u32) -> Result<Vec<u8>, String> {
            // SAFETY: the bitmap copies the pixels; plain COM calls.
            let source: IWICBitmapSource = unsafe {
                let bitmap = self
                    .factory
                    .CreateBitmapFromMemory(
                        img.width,
                        img.height,
                        &GUID_WICPixelFormat32bppBGRA,
                        img.width * 4,
                        &img.bgra,
                    )
                    .map_err(|e| e.to_string())?;
                let scaler = self
                    .factory
                    .CreateBitmapScaler()
                    .map_err(|e| e.to_string())?;
                scaler
                    .Initialize(&bitmap, w, h, WICBitmapInterpolationModeFant)
                    .map_err(|e| e.to_string())?;
                scaler.cast().map_err(|e| e.to_string())?
            };
            self.copy_bgra(&source, w, h)
        }
    }

    /// Writes 24-bit BGR pixels as JPEG (WIC's default quality) or PNG.
    pub fn encode(path: &Path, w: u32, h: u32, bgr: &[u8], png: bool) -> Result<(), String> {
        let _com = Com::init()?;
        let wic = Wic::new()?;
        let name = wide(path);
        let container = if png {
            GUID_ContainerFormatPng
        } else {
            GUID_ContainerFormatJpeg
        };
        // SAFETY: plain COM calls; the path and pixels outlive them.
        unsafe {
            let stream = wic.factory.CreateStream().map_err(|e| e.to_string())?;
            stream
                .InitializeFromFilename(PCWSTR(name.as_ptr()), GENERIC_WRITE.0)
                .map_err(|e| err("create", path, e))?;
            let encoder = wic
                .factory
                .CreateEncoder(&container, std::ptr::null())
                .map_err(|e| e.to_string())?;
            encoder
                .Initialize(&stream, WICBitmapEncoderNoCache)
                .map_err(|e| e.to_string())?;
            let mut frame = None;
            let mut options = None;
            encoder
                .CreateNewFrame(&mut frame, &mut options)
                .map_err(|e| e.to_string())?;
            let frame = frame.ok_or("no frame")?;
            frame
                .Initialize(options.as_ref())
                .map_err(|e| e.to_string())?;
            frame.SetSize(w, h).map_err(|e| e.to_string())?;
            let mut format = GUID_WICPixelFormat24bppBGR;
            frame
                .SetPixelFormat(&mut format)
                .map_err(|e| e.to_string())?;
            frame
                .WritePixels(h, w * 3, bgr)
                .map_err(|e| err("write", path, e))?;
            frame.Commit().map_err(|e| e.to_string())?;
            encoder.Commit().map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn ispc_settings(preset: usize) -> intel_tex_2::bc7::EncodeSettings {
        use intel_tex_2::bc7;
        match preset {
            0 => bc7::opaque_ultra_fast_settings(),
            1 => bc7::opaque_very_fast_settings(),
            2 => bc7::opaque_fast_settings(),
            _ => bc7::opaque_basic_settings(),
        }
    }

    pub fn ispc_bc7(
        settings: &intel_tex_2::bc7::EncodeSettings,
        rgba: &[u8],
        w: u32,
        h: u32,
    ) -> Vec<u8> {
        let surface = intel_tex_2::RgbaSurface {
            data: rgba,
            width: w,
            height: h,
            stride: w * 4,
        };
        intel_tex_2::bc7::compress_blocks(settings, &surface)
    }

    pub struct Gpu {
        pub name: String,
        pub backend: wgpu::Backend,
        device: wgpu::Device,
        queue: wgpu::Queue,
        downscale: wgpu::ComputePipeline,
    }

    pub struct Downscaled {
        pub total: Duration,
        pub upload: Duration,
        pub kernel: Duration,
        /// RGBA, `w`x`h`, tightly packed.
        pub rgba: Vec<u8>,
    }

    const DOWNSCALE: &str = r#"
@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var dst: texture_storage_2d<rgba8unorm, write>;

// Each output pixel is the average of the source pixels it covers.
@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let d = textureDimensions(dst);
    if (id.x >= d.x || id.y >= d.y) {
        return;
    }
    let s = textureDimensions(src);
    let x0 = id.x * s.x / d.x;
    let x1 = max(x0 + 1u, (id.x + 1u) * s.x / d.x);
    let y0 = id.y * s.y / d.y;
    let y1 = max(y0 + 1u, (id.y + 1u) * s.y / d.y);
    var sum = vec4<f32>(0.0);
    for (var y = y0; y < y1; y++) {
        for (var x = x0; x < x1; x++) {
            sum += textureLoad(src, vec2<u32>(x, y), 0);
        }
    }
    textureStore(dst, vec2<u32>(id.x, id.y), sum / f32((x1 - x0) * (y1 - y0)));
}
"#;

    impl Gpu {
        pub fn new() -> Result<Self, String> {
            // WGPU_BACKEND and WGPU_DX12_COMPILER are honoured; DX12 as in the app.
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
            desc.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::DX12);
            let instance = wgpu::Instance::new(desc);
            let adapter =
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                    apply_limit_buckets: false,
                }))
                .map_err(|e| e.to_string())?;
            let info = adapter.get_info();
            let name = format!("{} ({:?})", info.name, info.backend);
            let backend = info.backend;
            let (device, queue) =
                pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    label: Some("crowbar-bench"),
                    required_features: wgpu::Features::TEXTURE_COMPRESSION_BC,
                    required_limits: wgpu::Limits {
                        max_texture_dimension_2d: 16384,
                        ..wgpu::Limits::default()
                    },
                    ..Default::default()
                }))
                .map_err(|e| e.to_string())?;
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("downscale"),
                source: wgpu::ShaderSource::Wgsl(DOWNSCALE.into()),
            });
            let downscale = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("downscale"),
                layout: None,
                module: &module,
                entry_point: Some("main"),
                compilation_options: Default::default(),
                cache: None,
            });
            Ok(Self {
                name,
                backend,
                device,
                queue,
                downscale,
            })
        }

        fn texture(
            &self,
            w: u32,
            h: u32,
            format: wgpu::TextureFormat,
            usage: wgpu::TextureUsages,
        ) -> wgpu::Texture {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        }

        fn wait(&self) -> Result<(), String> {
            self.device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .map(|_| ())
                .map_err(|e| e.to_string())
        }

        /// Reads `size` bytes back from a MAP_READ buffer.
        fn read(&self, buffer: &wgpu::Buffer) -> Result<Vec<u8>, String> {
            let slice = buffer.slice(..);
            slice.map_async(wgpu::MapMode::Read, |_| {});
            self.wait()?;
            let data = slice
                .get_mapped_range()
                .map_err(|e| e.to_string())?
                .to_vec();
            buffer.unmap();
            Ok(data)
        }

        /// Uploads a full decode, box-filters it to `w`x`h`, reads it back.
        pub fn downscale(&self, img: &Image, w: u32, h: u32) -> Result<Downscaled, String> {
            let start = Instant::now();
            let src = self.texture(
                img.width,
                img.height,
                wgpu::TextureFormat::Bgra8Unorm,
                wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            );
            self.queue.write_texture(
                src.as_image_copy(),
                &img.bgra,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(img.width * 4),
                    rows_per_image: None,
                },
                src.size(),
            );
            self.queue.submit([]);
            self.wait()?;
            let upload = start.elapsed();
            let dst = self.texture(
                w,
                h,
                wgpu::TextureFormat::Rgba8Unorm,
                wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
            );
            let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.downscale.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(
                            &src.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(
                            &dst.create_view(&Default::default()),
                        ),
                    },
                ],
            });
            let row = (w * 4).div_ceil(256) * 256;
            let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: (row * h) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let mut encoder = self.device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_pipeline(&self.downscale);
                pass.set_bind_group(0, &bind, &[]);
                pass.dispatch_workgroups(w.div_ceil(8), h.div_ceil(8), 1);
            }
            encoder.copy_texture_to_buffer(
                dst.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(row),
                        rows_per_image: None,
                    },
                },
                dst.size(),
            );
            self.queue.submit([encoder.finish()]);
            let data = self.read(&readback)?;
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                let at = (y * row) as usize;
                rgba.extend_from_slice(&data[at..at + (w * 4) as usize]);
            }
            let total = start.elapsed();
            Ok(Downscaled {
                total,
                upload,
                kernel: total - upload,
                rgba,
            })
        }

        pub fn bc7(&self) -> Result<block_compression::GpuBlockCompressor, String> {
            // A shader the backend's compiler refuses is an error here, not a panic.
            let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
            let compressor =
                block_compression::GpuBlockCompressor::new(self.device.clone(), self.queue.clone());
            match pollster::block_on(scope.pop()) {
                Some(e) => Err(format!("BC7 shader: {e}")),
                None => Ok(compressor),
            }
        }

        /// Uploads a batch of padded RGBA thumbnails, compresses them all in
        /// one dispatch, reads the blocks back.
        pub fn bc7_batch(
            &self,
            compressor: &mut block_compression::GpuBlockCompressor,
            batch: &[(u32, u32, Vec<u8>)],
            preset: usize,
        ) -> Result<Vec<Vec<u8>>, String> {
            use block_compression::{BC7Settings, CompressionVariant};
            let settings = match preset {
                0 => BC7Settings::opaque_ultra_fast(),
                1 => BC7Settings::opaque_very_fast(),
                2 => BC7Settings::opaque_fast(),
                _ => BC7Settings::opaque_basic(),
            };
            let variant = CompressionVariant::BC7(settings);
            let sizes: Vec<usize> = batch
                .iter()
                .map(|(w, h, _)| variant.blocks_byte_size(*w, *h))
                .collect();
            let total: usize = sizes.iter().sum();
            let storage = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: total as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: total as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let mut offset = 0u32;
            let mut textures = Vec::with_capacity(batch.len());
            for ((w, h, px), size) in batch.iter().zip(&sizes) {
                let texture = self.texture(
                    *w,
                    *h,
                    wgpu::TextureFormat::Rgba8Unorm,
                    wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                );
                self.queue.write_texture(
                    texture.as_image_copy(),
                    px,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(w * 4),
                        rows_per_image: None,
                    },
                    texture.size(),
                );
                let view = texture.create_view(&Default::default());
                compressor.add_compression_task(
                    variant,
                    &view,
                    *w,
                    *h,
                    &storage,
                    None,
                    Some(offset),
                );
                offset += *size as u32;
                textures.push(texture);
            }
            let mut encoder = self.device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_compute_pass(&Default::default());
                compressor.compress(&mut pass);
            }
            encoder.copy_buffer_to_buffer(&storage, 0, &readback, 0, total as u64);
            self.queue.submit([encoder.finish()]);
            let data = self.read(&readback)?;
            let mut out = Vec::with_capacity(batch.len());
            let mut at = 0;
            for size in sizes {
                out.push(data[at..at + size].to_vec());
                at += size;
            }
            Ok(out)
        }
    }
}

/// `--thumbs-sources <folder>`: every file in `folder` (not below) through
/// the app's decoder, one at a time, timed per source; then through the pool.
pub fn sources(folder: &Path, edge: u32) -> Result<(), String> {
    use crowbar_thumbs::{default_decoder, source_of, Source};
    let mut files: Vec<PathBuf> = std::fs::read_dir(folder)
        .map_err(|e| format!("{}: {e}", folder.display()))?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .collect();
    files.sort();
    let decoder = default_decoder();
    println!(
        "Thumbnail sources, {} files in {}, {edge} px, one at a time",
        files.len(),
        folder.display()
    );
    // Online-only files: only what Windows' thumbnail cache has, and they
    // must still be online-only afterwards (nothing downloaded).
    let cloud: Vec<PathBuf> = files.iter().filter(|f| is_cloud(f)).cloned().collect();
    files.retain(|f| !is_cloud(f));
    if !cloud.is_empty() {
        let t = Instant::now();
        let shown = cloud
            .iter()
            .filter(|f| decoder.cached_only(f, edge).is_ok())
            .count();
        let still = cloud.iter().filter(|f| is_cloud(f)).count();
        println!(
            "  Cloud    {:>4} files, {shown:>4} thumbnails from Windows' cache in {}; {still} of {} still online-only",
            cloud.len(),
            ms(t.elapsed()),
            cloud.len()
        );
    }
    for source in [Source::Picture, Source::Video, Source::Shell] {
        let mut times = Vec::new();
        let mut failed: std::collections::BTreeMap<String, usize> = Default::default();
        // Extension -> (thumbnails, files).
        let mut types: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
        for f in files.iter().filter(|f| source_of(f) == source) {
            let t = Instant::now();
            let r = decoder.decode(f, edge);
            let took = t.elapsed();
            let ext = f
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let kind = types.entry(ext).or_default();
            kind.1 += 1;
            match r {
                Ok(_) => {
                    kind.0 += 1;
                    times.push(took);
                }
                Err(e) => *failed.entry(e.to_string()).or_default() += 1,
            }
        }
        let n = times.len() + failed.values().sum::<usize>();
        if n == 0 {
            continue;
        }
        let ok = times.len();
        let worst = times.iter().max().copied().unwrap_or_default();
        let total: Duration = times.iter().sum();
        let med = if ok > 0 {
            median(times)
        } else {
            Duration::ZERO
        };
        println!(
            "  {:<8} {n:>4} files, {ok:>4} thumbnails: median {}, slowest {}, total {}",
            format!("{source:?}"),
            ms(med),
            ms(worst),
            ms(total)
        );
        for (why, count) in failed {
            println!("             {count:>4} without: {why}");
        }
        // The types that got thumbnails, most files first.
        let mut shown: Vec<_> = types.into_iter().filter(|(_, (ok, _))| *ok > 0).collect();
        shown.sort_by_key(|(_, (_, n))| std::cmp::Reverse(*n));
        let line: Vec<String> = shown
            .iter()
            .take(8)
            .map(|(ext, (ok, n))| format!(".{ext} {ok}/{n}"))
            .collect();
        if !line.is_empty() {
            println!("             with thumbnails: {}", line.join(", "));
        }
    }
    Ok(())
}

fn is_cloud(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    // Attributes only: never recalls the file.
    std::fs::symlink_metadata(path).is_ok_and(|m| crowbar_fs_engine::is_cloud(m.file_attributes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_repeats_the_edge() {
        assert_eq!(round4(1), 4);
        assert_eq!(round4(192), 192);
        assert_eq!(round4(193), 196);
        // 1x1 red pixel padded to 4x4: every pixel is the same red.
        let out = pad(&[255, 0, 0, 255], 1, 1, 4, 4);
        assert_eq!(out.len(), 64);
        assert!(out
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [255, 0, 0, 255]));
    }

    #[test]
    fn psnr_rises_as_images_match() {
        let a = vec![100u8; 64];
        assert_eq!(psnr(&a, &a), 99.0);
        let close: Vec<u8> = a.iter().map(|v| v + 1).collect();
        let far: Vec<u8> = a.iter().map(|v| v + 40).collect();
        assert!(psnr(&a, &close) > 45.0);
        assert!(psnr(&a, &far) < 20.0);
    }

    #[test]
    fn photos_have_texture() {
        let px = photo_pixels(64, 48, 1);
        assert_eq!(px.len(), 64 * 48 * 3);
        // Not flat: gradients and noise give many distinct values.
        let distinct: std::collections::HashSet<u8> = px.iter().copied().collect();
        assert!(distinct.len() > 100);
    }
}
