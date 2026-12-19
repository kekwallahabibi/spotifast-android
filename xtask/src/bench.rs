//! `cargo xtask bench`: real benchmarks for the foundation crates.
//!
//! Only crates that are merged today are measured. Rows for `spotifast-ui`
//! (virtualized 10k-track frame p50/p99) and `spotifast-net` (TLS handshake,
//! HTTP keep-alive) are added once those crates land; nothing here depends on
//! their unmerged APIs.

use spotifast_codec::image::{decode_png, encode_png};
use spotifast_codec::json;
use spotifast_crypto::aes::aes128_ctr_apply;
use spotifast_crypto::sha256::sha256;
use spotifast_crypto::shannon::Shannon;
use spotifast_store::demo_data::{
    build_demo_home, build_stress_liked_tracks, generate_procedural_album_art,
};
use spotifast_store::l1_cache::L1Cache;
use spotifast_store::l2_disk::L2DiskCache;
use spotifast_store::model::HomeFeed;
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const BENCH_BYTES: usize = 4 * 1024 * 1024;

struct Row {
    benchmark: String,
    result: String,
    notes: String,
}

impl Row {
    fn new(
        benchmark: impl Into<String>,
        result: impl Into<String>,
        notes: impl Into<String>,
    ) -> Self {
        Self {
            benchmark: benchmark.into(),
            result: result.into(),
            notes: notes.into(),
        }
    }
}

pub fn run() -> Result<(), String> {
    let mut rows = Vec::new();
    bench_crypto(&mut rows);
    bench_codec(&mut rows);
    bench_store(&mut rows)?;
    bench_audio(&mut rows);
    // TODO(ui): once `spotifast-ui` lands, benchmark 10k-track virtualized
    // frames (p50/p99) and software-rendered screenshot PNGs here.
    // TODO(net): once `spotifast-net` lands, benchmark TLS 1.3 handshakes and
    // pooled keep-alive HTTP round-trips here.
    print_table(&rows);
    Ok(())
}

// ---------------------------------------------------------------------------
// crypto
// ---------------------------------------------------------------------------

fn bench_crypto(rows: &mut Vec<Row>) {
    let data = bench_data(BENCH_BYTES);
    let mib = BENCH_BYTES / (1024 * 1024);

    let start = Instant::now();
    let digest = sha256(black_box(&data));
    let elapsed = start.elapsed();
    rows.push(Row::new(
        "SHA-256",
        throughput(data.len(), elapsed),
        format!("{mib} MiB, digest {:02x}{:02x}...", digest[0], digest[1]),
    ));

    let mut buffer = data.clone();
    let key = [0x2bu8; 16];
    let iv = [0x91u8; 16];
    let start = Instant::now();
    aes128_ctr_apply(&key, &iv, 0, black_box(&mut buffer));
    let elapsed = start.elapsed();
    rows.push(Row::new(
        "AES-128-CTR",
        throughput(data.len(), elapsed),
        format!("{mib} MiB, in place"),
    ));

    let mut buffer = data;
    let mut cipher = Shannon::new(&[0x5au8; 32]);
    cipher.nonce(0);
    let start = Instant::now();
    cipher.encrypt(black_box(&mut buffer));
    let mut mac = [0u8; 4];
    cipher.finish(&mut mac);
    let elapsed = start.elapsed();
    rows.push(Row::new(
        "Shannon",
        throughput(buffer.len(), elapsed),
        format!("{mib} MiB encrypt + MAC {:02x?}", mac),
    ));

    black_box(digest);
    black_box(buffer);
}

// ---------------------------------------------------------------------------
// codec
// ---------------------------------------------------------------------------

fn bench_codec(rows: &mut Vec<Row>) {
    let document = synthetic_json(5_000);
    let bytes = document.len();
    let iterations = 20;
    let start = Instant::now();
    for _ in 0..iterations {
        let value = json::parse(black_box(&document)).expect("synthetic JSON parses");
        black_box(value);
    }
    let elapsed = start.elapsed();
    rows.push(Row::new(
        "JSON parse",
        throughput(bytes * iterations, elapsed),
        format!("{} KiB document x {iterations}", bytes / 1024),
    ));

    let image = generate_procedural_album_art(0x00c0_ffee, 512);
    let start = Instant::now();
    let png = encode_png(black_box(&image));
    let encode_elapsed = start.elapsed();
    let start = Instant::now();
    let decoded = decode_png(black_box(&png)).expect("encoded PNG decodes");
    let decode_elapsed = start.elapsed();
    assert_eq!(decoded.width, image.width);
    assert_eq!(decoded.height, image.height);
    rows.push(Row::new(
        "PNG encode",
        millis(encode_elapsed),
        format!("512x512 RGBA -> {} KiB", png.len() / 1024),
    ));
    rows.push(Row::new(
        "PNG decode",
        millis(decode_elapsed),
        "512x512 RGBA".to_string(),
    ));
}

fn synthetic_json(entries: usize) -> String {
    let mut document = String::with_capacity(entries * 96);
    document.push_str("{\"tracks\":[");
    for index in 0..entries {
        if index > 0 {
            document.push(',');
        }
        document.push_str(&format!(
            "{{\"id\":\"track-{index}\",\"title\":\"Song number {index}\",\"artist\":\"Artist {}\",\"duration_ms\":{},\"liked\":{}}}",
            index % 97,
            30_000 + (index * 137) % 300_000,
            index % 3 == 0
        ));
    }
    document.push_str("]}");
    document
}

// ---------------------------------------------------------------------------
// store
// ---------------------------------------------------------------------------

fn bench_store(rows: &mut Vec<Row>) -> Result<(), String> {
    // Cold-start path: binary TLV decode of the home feed.
    let home = build_demo_home();
    let encoded = home.to_bytes();
    let iterations = 200;
    let start = Instant::now();
    for _ in 0..iterations {
        let decoded = HomeFeed::from_bytes(black_box(&encoded)).expect("TLV roundtrip");
        black_box(decoded);
    }
    let elapsed = start.elapsed();
    rows.push(Row::new(
        "HomeFeed TLV decode",
        format!("{:.1} us", micros_per(elapsed, iterations)),
        format!("{} bytes", encoded.len()),
    ));

    // 10,000-track stress fixture generation.
    let start = Instant::now();
    let tracks = build_stress_liked_tracks(10_000);
    let elapsed = start.elapsed();
    rows.push(Row::new(
        "Generate 10k tracks",
        millis(elapsed),
        format!("{} tracks", tracks.len()),
    ));

    // L1 in-memory cache, exercised over a working set that fits the budget.
    let cache = L1Cache::new(16 * 1024 * 1024);
    let keys = 1_000;
    let operations = 100_000;
    let start = Instant::now();
    for index in 0..operations {
        let key = format!("track-{}", index % keys);
        cache.insert(key.clone(), vec![index as u8; 64], 60);
        black_box(cache.get(&key));
    }
    let elapsed = start.elapsed();
    rows.push(Row::new(
        "L1 cache insert+get",
        ops_per_second(operations, elapsed),
        format!("64-byte values, {keys}-key working set, 16 MiB budget"),
    ));

    // L2 disk cache (fsync per write, so fewer operations).
    let dir = bench_dir("l2");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    let disk = L2DiskCache::open(dir.clone(), 64 * 1024 * 1024);
    let operations = 300;
    let start = Instant::now();
    for index in 0..operations {
        let key = format!("track-{index}");
        disk.put(&key, &[index as u8; 512]).expect("disk put");
        black_box(disk.get(&key));
    }
    let elapsed = start.elapsed();
    let entries = disk.stats().entries;
    disk.clear();
    let _ = fs::remove_dir_all(&dir);
    rows.push(Row::new(
        "L2 disk put+get",
        ops_per_second(operations, elapsed),
        format!("512-byte values, fsync per write, {entries} entries"),
    ));
    Ok(())
}

// ---------------------------------------------------------------------------
// audio
// ---------------------------------------------------------------------------

fn bench_audio(rows: &mut Vec<Row>) {
    let row = bench_vorbis().unwrap_or_else(bench_wav);
    rows.push(row);
}

/// Decodes a short ffmpeg-encoded Vorbis tone and reports realtime factor.
fn bench_vorbis() -> Option<Row> {
    let dir = bench_dir("audio");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join("tone.ogg");
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3",
            "-c:a",
            "libvorbis",
            "-q:a",
            "4",
        ])
        .arg(&path)
        .status()
        .ok()?;

    let row = if status.success() {
        fs::read(&path).ok().and_then(|bytes| {
            let start = Instant::now();
            let decoded = spotifast_audio::vorbis::decode_ogg_vorbis(&bytes).ok()?;
            let elapsed = start.elapsed();
            let seconds = decoded.samples.len() as f64
                / f64::from(decoded.channels)
                / f64::from(decoded.sample_rate);
            Some(Row::new(
                "Vorbis decode",
                realtime_factor(seconds, elapsed),
                format!(
                    "{seconds:.1} s of {} Hz {} ch from ffmpeg",
                    decoded.sample_rate, decoded.channels
                ),
            ))
        })
    } else {
        None
    };
    let _ = fs::remove_dir_all(&dir);
    row
}

/// Fallback when ffmpeg (or Vorbis decoding) is unavailable: WAV roundtrip.
fn bench_wav() -> Row {
    let sample_rate = 48_000u32;
    let channels = 2u16;
    let frames = sample_rate as usize * 2;
    let mut samples = Vec::with_capacity(frames * channels as usize);
    for frame in 0..frames {
        let t = frame as f32 / sample_rate as f32;
        let value = (t * 440.0 * std::f32::consts::TAU).sin() * 0.5;
        samples.push(value);
        samples.push(value);
    }
    let pcm = spotifast_audio::vorbis::DecodedPcm {
        sample_rate,
        channels,
        samples,
    };
    let wav = spotifast_audio::wav::encode_wav(&pcm);
    let start = Instant::now();
    let decoded = spotifast_audio::wav::decode_wav(&wav).expect("generated WAV decodes");
    let elapsed = start.elapsed();
    let seconds =
        decoded.samples.len() as f64 / f64::from(decoded.channels) / f64::from(decoded.sample_rate);
    Row::new(
        "WAV decode",
        realtime_factor(seconds, elapsed),
        format!(
            "{seconds:.1} s of {} Hz {} ch synth (ffmpeg/Vorbis unavailable)",
            decoded.sample_rate, decoded.channels
        ),
    )
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn bench_data(len: usize) -> Vec<u8> {
    let mut data = vec![0u8; len];
    let mut state = 0x1234_5678u32;
    for byte in &mut data {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *byte = (state >> 24) as u8;
    }
    data
}

fn bench_dir(name: &str) -> PathBuf {
    crate::repo_root()
        .join("target")
        .join(format!("bench-{name}-{}", std::process::id()))
}

fn throughput(bytes: usize, elapsed: Duration) -> String {
    let mib = bytes as f64 / (1024.0 * 1024.0);
    format!("{:.1} MiB/s", mib / elapsed.as_secs_f64().max(1e-9))
}

fn ops_per_second(operations: usize, elapsed: Duration) -> String {
    let rate = operations as f64 / elapsed.as_secs_f64().max(1e-9);
    if rate >= 1_000_000.0 {
        format!("{:.2} Mops/s", rate / 1e6)
    } else if rate >= 1_000.0 {
        format!("{:.1} kops/s", rate / 1e3)
    } else {
        format!("{rate:.0} ops/s")
    }
}

fn millis(elapsed: Duration) -> String {
    format!("{:.2} ms", elapsed.as_secs_f64() * 1e3)
}

fn micros_per(elapsed: Duration, iterations: usize) -> f64 {
    elapsed.as_secs_f64() * 1e6 / iterations.max(1) as f64
}

fn realtime_factor(seconds: f64, elapsed: Duration) -> String {
    format!("{:.1}x realtime", seconds / elapsed.as_secs_f64().max(1e-9))
}

fn print_table(rows: &[Row]) {
    println!();
    println!("## Spotifast foundation benchmarks");
    println!();
    println!("| Benchmark | Result | Notes |");
    println!("|---|---|---|");
    for row in rows {
        println!("| {} | {} | {} |", row.benchmark, row.result, row.notes);
    }
    println!();
}
