//! `cargo xtask bench`: real benchmarks for the workspace crates.
//!
//! Crypto/codec/store/audio/net rows measure the pure crates; the UI rows
//! build the logged-out Home/Library frames and software-render one portrait
//! frame.

use spotifast_codec::image::{decode_png, encode_png};
use spotifast_codec::json;
use spotifast_crypto::aes::aes128_ctr_apply;
use spotifast_crypto::sha256::sha256;
use spotifast_crypto::shannon::Shannon;
use spotifast_net::http::HttpClient;
use spotifast_store::bench_fixtures::{build_stress_liked_tracks, generate_procedural_album_art};
use spotifast_store::l1_cache::L1Cache;
use spotifast_store::l2_disk::L2DiskCache;
use spotifast_store::model::{Album, HomeFeed, Playlist};
use spotifast_ui::app::{Screen, SpotifastApp};
use spotifast_ui::sw_render::SoftwareRenderer;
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
    bench_ui(&mut rows);
    bench_net(&mut rows);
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
    let home = bench_home_feed();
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

/// Deterministic `HomeFeed` fixture for the TLV cold-start bench: real model
/// types filled from the stress fixture, with no fabricated tables.
fn bench_home_feed() -> HomeFeed {
    let tracks = build_stress_liked_tracks(96);
    let playlists: Vec<Playlist> = (0..6)
        .map(|index| {
            let start = index * 8;
            Playlist {
                id: format!("pl{index:03}"),
                name: format!("Fixture playlist {index}"),
                description: "bench fixture".to_string(),
                owner: "Spotifast".to_string(),
                track_count: 16,
                artwork_url: None,
                accent_color: 0xFF00_0000 | (index as u32 * 0x0011_2233),
                tracks: tracks[start..start + 16].to_vec(),
            }
        })
        .collect();
    let albums: Vec<Album> = (0..4)
        .map(|index| {
            let start = index * 4;
            Album {
                id: format!("alb{index:04}"),
                name: format!("Fixture album {index}"),
                artist: format!("Fixture artist {index}"),
                year: 2020 + index as u16,
                artwork_url: None,
                accent_color: 0xFF10_2030 | index as u32,
                tracks: tracks[start..start + 4].to_vec(),
            }
        })
        .collect();
    HomeFeed {
        greeting: "Good evening".to_string(),
        quick_picks: playlists[..4].to_vec(),
        recently_played: tracks[..12].to_vec(),
        new_releases: albums,
        made_for_you: playlists[2..].to_vec(),
    }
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
// ui
// ---------------------------------------------------------------------------

fn bench_ui(rows: &mut Vec<Row>) {
    let dir = bench_dir("ui");
    let _ = fs::remove_dir_all(&dir);

    let boot_start = Instant::now();
    let mut app = SpotifastApp::new(dir.clone());
    let cold_ms = boot_start.elapsed().as_secs_f64() * 1_000.0;
    app.resize(1080, 2400, 2.75);

    // Logged-out empty states: the honest screens a fresh install renders.
    // The 10k-track virtualization is exercised by the spotifast-ui tests.
    let iterations = 200;
    for (screen, label) in [(Screen::Home, "Home"), (Screen::Library, "Library")] {
        app.set_screen(screen);
        let _ = app.tick_and_build_frame(1.0 / 60.0);
        let mut samples_us = Vec::with_capacity(iterations);
        let mut cmd_count = 0usize;
        for _ in 0..iterations {
            let t0 = Instant::now();
            let (dl, _) = app.tick_and_build_frame(1.0 / 60.0);
            samples_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            cmd_count = dl.cmds.len();
        }
        samples_us.sort_by(|a, b| a.total_cmp(b));
        let p50 = samples_us[samples_us.len() / 2];
        let p99 = samples_us[(samples_us.len() * 99) / 100];
        rows.push(Row::new(
            format!("UI {label} frame build"),
            format!("p50 {p50:.1} us / p99 {p99:.1} us"),
            format!("{cmd_count} draw cmds (logged-out empty state)"),
        ));
    }

    rows.push(Row::new(
        "App cold start",
        format!("{cold_ms:.2} ms"),
        "logged-out first paint + font atlas",
    ));

    // Software render one 540x1200 portrait frame.
    app.set_screen(Screen::Home);
    app.resize(540, 1200, 1.35);
    let mut renderer = SoftwareRenderer::new(540, 1200);
    for (id, tex) in app.take_pending_texture_uploads() {
        renderer.upload_texture(id, &tex);
    }
    let (dl, _) = app.tick_and_build_frame(0.0);
    let t0 = Instant::now();
    let img = renderer.render(dl);
    let render_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    black_box(img);
    rows.push(Row::new(
        "UI SW render (540x1200)",
        format!("{render_ms:.2} ms"),
        "full SDF rounded rects + glyphs + textures",
    ));

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// net
// ---------------------------------------------------------------------------

fn bench_net(rows: &mut Vec<Row>) {
    let client = HttpClient::new();
    let url = "https://apresolve.spotify.com/?type=accesspoint";

    let t1 = Instant::now();
    let first = client.get(url, &[]);
    let cold_elapsed = t1.elapsed();
    if let Ok(resp) = first {
        let t2 = Instant::now();
        let second = client.get(url, &[]);
        let warm_elapsed = t2.elapsed();
        rows.push(Row::new(
            "TLS 1.3 + HTTPS cold GET",
            millis(cold_elapsed),
            format!(
                "apresolve.spotify.com HTTP {} ({} B)",
                resp.status,
                resp.body.len()
            ),
        ));
        if let Ok(r2) = second {
            rows.push(Row::new(
                "HTTP keep-alive warm GET",
                millis(warm_elapsed),
                format!(
                    "HTTP {} | pool hits={} misses={}",
                    r2.status,
                    client.pool_hits(),
                    client.pool_misses()
                ),
            ));
        }
    } else {
        rows.push(Row::new(
            "TLS 1.3 + HTTPS cold GET",
            "skipped",
            "offline or DNS unavailable",
        ));
    }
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
    println!("## Spotifast full-stack benchmarks");
    println!();
    println!("| Benchmark | Result | Notes |");
    println!("|---|---|---|");
    for row in rows {
        println!("| {} | {} | {} |", row.benchmark, row.result, row.notes);
    }
    println!();
}
