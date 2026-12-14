//! `crowbar-bench --fuzzy <drive>`: fuzzy name matching over a whole drive's
//! index, three ways, per keystroke:
//!
//! - CPU, folding each name as it is scanned (as search does now: no copy);
//! - CPU, over a folded copy of every name (more memory, less work);
//! - GPU (wgpu compute, DX12), over the same folded copy uploaded once; the
//!   matches come back as (name, score) pairs, the best are picked on the CPU.
//!
//! All three use `crowbar_index::fuzzy`'s scoring; the GPU's results are
//! checked against the CPU's (same count, same best scores).

use crowbar_index::fuzzy;
use rayon::prelude::*;
use std::time::{Duration, Instant};

/// What is typed: prefixes of a word, fuzzy abbreviations, no match.
const QUERIES: [&str; 10] = [
    "e", "ex", "exp", "explorer", "crwexp", "notepad", "wnsys", "mnrs", "cfgjsn", "zzqx",
];
/// Best results kept, as the app shows.
const KEEP: usize = 100;
/// Matches the GPU hands back at most per query.
const GPU_CAP: u32 = 1 << 21;

/// A match: slot, score, name length.
type Match = (u32, i32, u32);
/// Matches in total, and the best.
type Found = (usize, Vec<Match>);

/// Every name folded, back to back, and where each starts (`count + 1`).
struct Folded {
    bytes: Vec<u8>,
    starts: Vec<u32>,
}

fn fold_all(ix: &crowbar_index::VolumeIndex) -> Folded {
    let mut bytes = Vec::new();
    let mut starts = Vec::with_capacity(ix.slot_count() + 1);
    for slot in 0..ix.slot_count() as crowbar_index::Slot {
        starts.push(bytes.len() as u32);
        if let Some(name) = ix.name(slot) {
            crowbar_index::fold_wtf8(name, &mut bytes);
        }
    }
    starts.push(bytes.len() as u32);
    Folded { bytes, starts }
}

/// The best `KEEP` of `(slot, score, name length)`: higher score, then the
/// shorter name, then the lower slot.
fn best(mut found: Vec<Match>) -> Vec<Match> {
    let key = |f: &Match| (-f.1, f.2, f.0);
    if found.len() > KEEP {
        found.select_nth_unstable_by_key(KEEP, key);
        found.truncate(KEEP);
    }
    found.sort_unstable_by_key(key);
    found
}

const CHUNK: usize = 32 * 1024;

fn cpu_on_the_fly(ix: &crowbar_index::VolumeIndex, word: &[u8]) -> Found {
    let count = ix.slot_count();
    let parts: Vec<_> = (0..count.div_ceil(CHUNK))
        .into_par_iter()
        .map(|c| {
            let mut buf = Vec::new();
            let mut found = Vec::new();
            for slot in (c * CHUNK) as u32..((c + 1) * CHUNK).min(count) as u32 {
                let Some(name) = ix.name(slot) else { continue };
                buf.clear();
                crowbar_index::fold_wtf8(name, &mut buf);
                if let Some(s) = fuzzy::score(word, &buf) {
                    found.push((slot, s, buf.len() as u32));
                }
            }
            let n = found.len();
            (n, best(found))
        })
        .collect();
    merge(parts)
}

fn cpu_folded(f: &Folded, word: &[u8]) -> Found {
    let count = f.starts.len() - 1;
    let parts: Vec<_> = (0..count.div_ceil(CHUNK))
        .into_par_iter()
        .map(|c| {
            let mut found = Vec::new();
            for i in c * CHUNK..((c + 1) * CHUNK).min(count) {
                let name = &f.bytes[f.starts[i] as usize..f.starts[i + 1] as usize];
                if let Some(s) = fuzzy::score(word, name) {
                    found.push((i as u32, s, name.len() as u32));
                }
            }
            let n = found.len();
            (n, best(found))
        })
        .collect();
    merge(parts)
}

fn merge(parts: Vec<Found>) -> Found {
    let total = parts.iter().map(|p| p.0).sum();
    let all = parts.into_iter().flat_map(|p| p.1).collect();
    (total, best(all))
}

const SHADER: &str = r#"
struct Params {
    count: u32,
    word_len: u32,
    cap: u32,
    row: u32,
    word: array<vec4<u32>, 4>,
}
@group(0) @binding(0) var<storage, read> names: array<u32>;
@group(0) @binding(1) var<storage, read> starts: array<u32>;
@group(0) @binding(2) var<uniform> p: Params;
@group(0) @binding(3) var<storage, read_write> found_count: atomic<u32>;
@group(0) @binding(4) var<storage, read_write> found: array<vec2<u32>>;

fn byte_at(k: u32) -> u32 {
    return (names[k >> 2u] >> ((k & 3u) * 8u)) & 0xffu;
}
fn word_at(j: u32) -> u32 {
    let v = p.word[j >> 4u];
    return (v[(j >> 2u) & 3u] >> ((j & 3u) * 8u)) & 0xffu;
}
fn is_separator(b: u32) -> bool {
    return b == 32u || b == 45u || b == 95u || b == 46u || b == 92u || b == 47u
        || b == 40u || b == 41u || b == 91u || b == 93u || b == 44u;
}
fn is_digit(b: u32) -> bool { return b >= 48u && b <= 57u; }
fn is_alpha(b: u32) -> bool { return (b >= 97u && b <= 122u) || (b >= 65u && b <= 90u); }

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x + id.y * p.row;
    if (i >= p.count) { return; }
    let s = starts[i];
    let e = starts[i + 1u];
    let m = p.word_len;
    // Forward to the earliest end.
    var j = 0u;
    var last = 0u;
    var matched = false;
    for (var k = s; k < e; k++) {
        if (byte_at(k) == word_at(j)) {
            j++;
            if (j == m) { last = k; matched = true; break; }
        }
    }
    if (!matched) { return; }
    // Back to the latest start.
    var q = m;
    var first = last;
    var k = last + 1u;
    loop {
        if (k == s) { break; }
        k -= 1u;
        if (byte_at(k) == word_at(q - 1u)) {
            q -= 1u;
            if (q == 0u) { first = k; break; }
        }
    }
    // Score the window (fuzzy.rs: score_window).
    var score = 0i;
    j = 0u;
    var prev = 0u;
    var has_prev = false;
    for (var x = first; x <= last; x++) {
        if (j == m) { break; }
        let b = byte_at(x);
        if (b != word_at(j)) { continue; }
        score += 16;
        let pos = x - s;
        var starts_word = pos == 0u;
        if (!starts_word) {
            let before = byte_at(x - 1u);
            starts_word = is_separator(before) || (is_digit(b) && is_alpha(before));
        }
        if (starts_word) { score += 8; }
        if (pos == 0u) { score += 8; }
        if (has_prev) {
            if (prev + 1u == x) { score += 6; } else { score -= 3 + i32(x - prev - 2u); }
        }
        prev = x;
        has_prev = true;
        j++;
    }
    let at = atomicAdd(&found_count, 1u);
    if (at < p.cap) {
        found[at] = vec2<u32>(i, u32(score + 1048576));
    }
}
"#;

struct Gpu {
    adapter: String,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    bind: wgpu::BindGroup,
    params: wgpu::Buffer,
    count: wgpu::Buffer,
    found: wgpu::Buffer,
    readback: wgpu::Buffer,
    names: u32,
    upload: Duration,
    bytes_on_gpu: u64,
}

impl Gpu {
    fn new(f: &Folded) -> Result<Gpu, String> {
        use wgpu::util::DeviceExt;
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        desc.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::DX12);
        let instance = wgpu::Instance::new(desc);
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .map_err(|e| e.to_string())?;
        let info = adapter.get_info();
        let limits = adapter.limits();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("crowbar-fuzzy"),
            required_limits: wgpu::Limits {
                max_storage_buffer_binding_size: limits.max_storage_buffer_binding_size,
                max_buffer_size: limits.max_buffer_size,
                ..wgpu::Limits::default()
            },
            ..Default::default()
        }))
        .map_err(|e| e.to_string())?;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fuzzy"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("fuzzy"),
            layout: None,
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let t = Instant::now();
        let mut padded = f.bytes.clone();
        padded.resize(f.bytes.len().div_ceil(4) * 4 + 4, 0);
        let names = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("names"),
            contents: &padded,
            usage: wgpu::BufferUsages::STORAGE,
        });
        let starts_bytes: Vec<u8> = f.starts.iter().flat_map(|s| s.to_le_bytes()).collect();
        let starts = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("starts"),
            contents: &starts_bytes,
            usage: wgpu::BufferUsages::STORAGE,
        });
        queue.submit([]);
        wait(&device)?;
        let upload = t.elapsed();
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("params"),
            size: 80,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let count = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("count"),
            size: 4,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let found_size = GPU_CAP as u64 * 8;
        let found = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("found"),
            size: found_size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: 8 + found_size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let layout = pipeline.get_bind_group_layout(0);
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fuzzy"),
            layout: &layout,
            entries: &[
                entry(0, &names),
                entry(1, &starts),
                entry(2, &params),
                entry(3, &count),
                entry(4, &found),
            ],
        });
        Ok(Gpu {
            adapter: format!("{} ({:?})", info.name, info.backend),
            device,
            queue,
            pipeline,
            bind,
            params,
            count,
            found,
            readback,
            names: (f.starts.len() - 1) as u32,
            upload,
            bytes_on_gpu: padded.len() as u64 + starts_bytes.len() as u64 + found_size,
        })
    }

    /// Matches `word`: (total, best), the best picked on the CPU.
    fn run(&self, f: &Folded, word: &[u8]) -> Result<Found, String> {
        if word.is_empty() || word.len() > 64 {
            return Err("words of 1 to 64 bytes".into());
        }
        const GROUP: u32 = 64;
        const ROW_GROUPS: u32 = 32_768;
        let groups = self.names.div_ceil(GROUP);
        let (x, y) = (groups.min(ROW_GROUPS), groups.div_ceil(ROW_GROUPS));
        let mut params = Vec::with_capacity(80);
        for v in [self.names, word.len() as u32, GPU_CAP, x * GROUP] {
            params.extend_from_slice(&v.to_le_bytes());
        }
        let mut w = word.to_vec();
        w.resize(64, 0);
        params.extend_from_slice(&w);
        self.queue.write_buffer(&self.params, 0, &params);
        self.queue.write_buffer(&self.count, 0, &[0; 4]);
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_compute_pass(&Default::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind, &[]);
            pass.dispatch_workgroups(x, y, 1);
        }
        enc.copy_buffer_to_buffer(&self.count, 0, &self.readback, 0, 4);
        self.queue.submit([enc.finish()]);
        // Read the count first, then only as many matches as there are.
        let n = {
            let slice = self.readback.slice(0..8);
            slice.map_async(wgpu::MapMode::Read, |_| {});
            wait(&self.device)?;
            let data = slice.get_mapped_range().map_err(|e| e.to_string())?;
            let n = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            drop(data);
            self.readback.unmap();
            n
        };
        let kept = n.min(GPU_CAP) as u64;
        let mut found = Vec::with_capacity(kept as usize);
        if kept > 0 {
            let mut enc = self.device.create_command_encoder(&Default::default());
            enc.copy_buffer_to_buffer(&self.found, 0, &self.readback, 8, kept * 8);
            self.queue.submit([enc.finish()]);
            let slice = self.readback.slice(8..8 + kept * 8);
            slice.map_async(wgpu::MapMode::Read, |_| {});
            wait(&self.device)?;
            let data = slice.get_mapped_range().map_err(|e| e.to_string())?;
            for pair in data.as_chunks::<8>().0 {
                let i = u32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]);
                let s = u32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]) as i32 - 1_048_576;
                let len = f.starts[i as usize + 1] - f.starts[i as usize];
                found.push((i, s, len));
            }
            drop(data);
            self.readback.unmap();
        }
        Ok((n as usize, best(found)))
    }
}

fn entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn wait(device: &wgpu::Device) -> Result<(), String> {
    device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        })
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn median(mut t: Vec<Duration>) -> Duration {
    t.sort();
    t.get(t.len() / 2).copied().unwrap_or_default()
}

pub fn run(root: &str, runs: usize) -> Result<(), String> {
    let t = Instant::now();
    let ix = crowbar_index::read_volume(root, crowbar_index::DEFAULT_BUFFER)
        .map_err(|e| format!("{root}: {e}"))?;
    let read = t.elapsed();
    let t = Instant::now();
    let folded = fold_all(&ix);
    let fold_time = t.elapsed();
    let copy_mb = (folded.bytes.len() + folded.starts.len() * 4) as f64 / 1e6;
    println!(
        "drive {root}: {} names read in {:.1} s; folded copy {copy_mb:.1} MB made in {:.0} ms; {} threads; runs: {runs}",
        ix.slot_count(),
        read.as_secs_f64(),
        fold_time.as_secs_f64() * 1e3,
        rayon::current_num_threads(),
    );
    let gpu = Gpu::new(&folded);
    match &gpu {
        Ok(g) => println!(
            "GPU: {}; upload {:.0} ms, {:.1} MB on the GPU\n",
            g.adapter,
            g.upload.as_secs_f64() * 1e3,
            g.bytes_on_gpu as f64 / 1e6
        ),
        Err(e) => println!("GPU: none ({e})\n"),
    }
    println!(
        "{:<10} {:>10} {:>12} {:>12} {:>12}  same",
        "query", "matches", "CPU fold", "CPU copy", "GPU"
    );
    let time = |f: &dyn Fn() -> Result<Found, String>| {
        let mut times = Vec::new();
        let mut out = (0, Vec::new());
        for _ in 0..runs {
            let t = Instant::now();
            out = f()?;
            times.push(t.elapsed());
        }
        Ok::<_, String>((out, median(times).as_secs_f64() * 1e3))
    };
    for q in QUERIES {
        let word = crowbar_index::fold_str(q).into_bytes();
        let (fly, fly_ms) = time(&|| Ok(cpu_on_the_fly(&ix, &word)))?;
        let (copy, copy_ms) = time(&|| Ok(cpu_folded(&folded, &word)))?;
        let (gpu_text, same) = match &gpu {
            Ok(g) => {
                let (got, ms) = time(&|| g.run(&folded, &word))?;
                let scores = |v: &[Match]| v.iter().map(|f| (f.1, f.2)).collect::<Vec<_>>();
                let same = got.0 == copy.0 && scores(&got.1) == scores(&copy.1);
                (format!("{ms:>9.1} ms"), if same { "yes" } else { "NO" })
            }
            Err(_) => ("-".into(), "-"),
        };
        let agree = fly.0 == copy.0 && fly.1 == copy.1;
        println!(
            "{q:<10} {:>10} {fly_ms:>9.1} ms {copy_ms:>9.1} ms {gpu_text:>12}  {}",
            copy.0,
            if agree { same } else { "CPU differs" }
        );
    }
    for q in ["crwexp", "mnrs"] {
        let word = crowbar_index::fold_str(q).into_bytes();
        let (_, top) = cpu_folded(&folded, &word);
        println!("\ntop 5 for {q:?}:");
        for (slot, score, _) in top.iter().take(5) {
            if let Some(path) = ix.path(*slot) {
                println!("  {score:>4}  {}", path.display());
            }
        }
    }
    Ok(())
}
