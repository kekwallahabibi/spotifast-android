//! Deterministic demo content: home feed, playlists, a 10,000-track stress
//! dataset and vibrant procedural album art. Everything is generated without
//! I/O so the app looks and scrolls great fully offline.

use spotifast_codec::image::RgbaImage;

use crate::model::{Album, HomeFeed, Playlist, Track};

/// Small deterministic xorshift RNG (no external crates).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform value in `0..bound` (`bound` must be non-zero).
    fn below(&mut self, bound: u32) -> u32 {
        debug_assert!(bound > 0);
        ((self.next_u64() >> 32) as u32) % bound
    }

    /// Uniform value in `[0, 1)`.
    fn unit(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / ((1u64 << 24) as f32)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u32) as usize]
    }
}

const ARTISTS: &[&str] = &[
    "Nova Vale",
    "The Paper Kites",
    "Mira Solace",
    "Kairo Drift",
    "Lumen Bay",
    "Sable & Stone",
    "Iris Bloom",
    "Neon Orchard",
    "Cassette Ghosts",
    "Velvet Static",
    "Atlas Arcade",
    "Poem for Pilots",
    "Marble Sky",
    "Ember Lake",
    "Low Tide Cinema",
    "Glass Harbor",
    "Wildflower Radio",
    "Northern Static",
    "Juniper Court",
    "Midnight Postcard",
    "Solare",
    "Hollow Coast",
    "Tangerine Wire",
    "Fever Dream Club",
    "Slow Satellites",
    "Pale Horizon",
    "Copper Canyon",
    "Silver Kite",
    "Ocean Floor",
    "Electric Fern",
    "Golden Hour Ghost",
    "Static Bloom",
    "River & Repeat",
    "Paper Lanterns",
    "Mono Nocturne",
    "Aurora Fields",
    "Violet Summit",
    "Cloud Atlas Club",
    "Neon Tide",
    "Echo Garden",
];

const ALBUMS: &[&str] = &[
    "Afterglow",
    "Midnight Cartography",
    "Saltwater Rooms",
    "Paper Planets",
    "Neon Cathedral",
    "Quiet Machines",
    "Golden Static",
    "Low Orbit Lullabies",
    "Velvet Signals",
    "Coastal Memory",
    "Glasshouse",
    "Analog Hearts",
    "Northern Lights Motel",
    "Slow Motion City",
    "Wildflower Tapes",
    "Chrome Sunrise",
    "The Long Way Home",
    "Marble Waves",
    "Ember Season",
    "Satellite Bloom",
];

const TITLE_A: &[&str] = &[
    "Neon",
    "Golden",
    "Midnight",
    "Paper",
    "Velvet",
    "Satellite",
    "Slow",
    "Electric",
    "Coastal",
    "Northern",
    "Silver",
    "Wild",
    "Quiet",
    "Chrome",
    "Tangerine",
    "Hollow",
    "Marble",
    "Fever",
    "Static",
    "Juniper",
];

const TITLE_B: &[&str] = &[
    "Horizon",
    "Echoes",
    "Static",
    "Bloom",
    "Cartography",
    "Afterglow",
    "Waves",
    "Letters",
    "Rooms",
    "Orbit",
    "Hearts",
    "Season",
    "City",
    "Tides",
    "Lanterns",
    "Nocturne",
];

fn generated_track(rng: &mut Rng, index: usize) -> Track {
    let artist = *rng.pick(ARTISTS);
    let album = *rng.pick(ALBUMS);
    let title = format!("{} {}", rng.pick(TITLE_A), rng.pick(TITLE_B));
    Track {
        id: format!("trk{index:06}"),
        uri: format!("spotify:track:trk{index:06}"),
        title,
        artist: artist.to_string(),
        album: album.to_string(),
        album_id: format!("alb{:04}", index % ALBUMS.len()),
        artist_id: format!(
            "demo-artist-{:02}",
            ARTISTS
                .iter()
                .position(|candidate| *candidate == artist)
                .unwrap_or(0)
        ),
        duration_ms: 48_000 + rng.below(240_000),
        artwork_url: None,
        liked: index.is_multiple_of(3),
        explicit: index.is_multiple_of(13),
        track_number: (index % 14 + 1) as u16,
    }
}

/// Generates `count` deterministic, varied liked tracks for virtualization
/// stress testing (10,000 in well under 10 ms on a release build).
pub fn build_stress_liked_tracks(count: usize) -> Vec<Track> {
    let mut rng = Rng::new(0x5EED_10CE_CAFE);
    let mut tracks = Vec::with_capacity(count.min(1_000_000));
    for index in 0..count {
        let mut track = generated_track(&mut rng, index);
        track.liked = true;
        tracks.push(track);
    }
    tracks
}

const PLAYLIST_SPECS: &[(&str, &str, u32)] = &[
    (
        "Late Night Drive",
        "Neon-lit synthwave for empty highways.",
        0xFF2D6BFF,
    ),
    (
        "Focus Flow",
        "Deep, steady beats that disappear into the background.",
        0xFF18B7A0,
    ),
    (
        "Golden Hour",
        "Warm acoustic glow for the last light of the day.",
        0xFFE9A23B,
    ),
    (
        "Rainy Window",
        "Soft lo-fi textures and gentle piano.",
        0xFF5C7CE0,
    ),
    (
        "Weekend Reset",
        "Bright indie pop to shake off the week.",
        0xFFE0507A,
    ),
    (
        "Slow Saturday",
        "Mellow jazz and soul for unhurried mornings.",
        0xFF9B6BE0,
    ),
    (
        "Discover Weekly",
        "Fresh finds picked for your taste.",
        0xFF1ED760,
    ),
    (
        "Liked Songs",
        "Everything you have ever hearted.",
        0xFF4B7BE5,
    ),
];

/// Eight curated demo playlists with deterministic tracks.
pub fn build_demo_playlists() -> Vec<Playlist> {
    let mut rng = Rng::new(0xD3D0_71A7);
    PLAYLIST_SPECS
        .iter()
        .enumerate()
        .map(|(index, (name, description, accent))| {
            let track_count = 8 + rng.below(9); // 8..=16
            let tracks: Vec<Track> = (0..track_count)
                .map(|offset| generated_track(&mut rng, index * 37 + offset as usize))
                .collect();
            Playlist {
                id: format!("pl{index:03}"),
                name: (*name).to_string(),
                description: (*description).to_string(),
                owner: "Spotifast".to_string(),
                track_count: tracks.len() as u32,
                artwork_url: None,
                accent_color: *accent,
                tracks,
            }
        })
        .collect()
}

/// A complete demo home feed so the UI has real content without a network.
pub fn build_demo_home() -> HomeFeed {
    let playlists = build_demo_playlists();
    let mut rng = Rng::new(0x40E3_5EED);

    let recently_played: Vec<Track> = (0..12)
        .map(|index| generated_track(&mut rng, index))
        .collect();
    let new_releases: Vec<Album> = (0..8)
        .map(|index| {
            let name = ALBUMS[index % ALBUMS.len()];
            let artist = ARTISTS[index % ARTISTS.len()];
            let tracks: Vec<Track> = (0..5 + index % 4)
                .map(|offset| generated_track(&mut rng, 100 + index * 10 + offset))
                .collect();
            let index32 = index as u32;
            let red = 0x30 + index32.wrapping_mul(0x11);
            let green = 0x60 + index32.wrapping_mul(0x07);
            let blue = 0x90 + index32.wrapping_mul(0x05);
            Album {
                id: format!("alb{index:04}"),
                name: name.to_string(),
                artist: artist.to_string(),
                year: 2019 + (index % 7) as u16,
                artwork_url: None,
                accent_color: 0xFF00_0000 | (red << 16) | (green << 8) | blue,
                tracks,
            }
        })
        .collect();

    HomeFeed {
        greeting: "Good evening".to_string(),
        quick_picks: playlists.iter().take(6).cloned().collect(),
        recently_played,
        new_releases,
        made_for_you: playlists.iter().skip(2).take(6).cloned().collect(),
    }
}

/// Rich multi-stop gradient plus geometric cover art, fully deterministic.
///
/// `size` is clamped to `1..=4096` to bound the allocation. The returned image
/// is always opaque RGBA8 with `width == height == size`.
pub fn generate_procedural_album_art(seed: u32, size: u32) -> RgbaImage {
    let size = size.clamp(1, 4096);
    let mut rng = Rng::new(u64::from(seed) ^ 0xA5A5_5A5A_1234_5678);

    let base_hue = rng.unit() * 360.0;
    let second_hue = (base_hue + 40.0 + rng.unit() * 140.0).rem_euclid(360.0);
    let accent_hue = (base_hue + 180.0 + rng.unit() * 60.0).rem_euclid(360.0);

    let stops = [
        (0.0, hsv_to_rgb(base_hue, 0.80, 0.16)),
        (0.40, hsv_to_rgb(second_hue, 0.85, 0.48)),
        (
            0.72,
            hsv_to_rgb((base_hue + 300.0).rem_euclid(360.0), 0.80, 0.72),
        ),
        (1.0, hsv_to_rgb(accent_hue, 0.60, 0.98)),
    ];
    let bright = hsv_to_rgb(accent_hue, 0.55, 1.0);
    let disc_color = hsv_to_rgb((base_hue + 90.0).rem_euclid(360.0), 0.90, 1.0);
    let ring_color = hsv_to_rgb((accent_hue + 30.0).rem_euclid(360.0), 0.75, 1.0);

    let angle = rng.unit() * std::f32::consts::TAU;
    let direction = [angle.cos(), angle.sin()];
    let disc = [rng.unit(), rng.unit()];
    let glow_center = [rng.unit(), rng.unit()];
    let disc_radius = 0.24 + rng.unit() * 0.30;
    let diamond_radius = 0.14 + rng.unit() * 0.22;
    let band_frequency = 2.0 + rng.below(5) as f32;
    let band_phase = rng.unit();

    let side = size as usize;
    let mut pixels = vec![0u8; side * side * 4];
    for y in 0..side {
        let ny = y as f32 / side as f32;
        let row = y * side * 4;
        for x in 0..side {
            let nx = x as f32 / side as f32;

            let t = (((nx - 0.5) * direction[0] + (ny - 0.5) * direction[1]) + 0.5).clamp(0.0, 1.0);
            let mut color = sample_stops(&stops, t);

            // Soft radial glow behind everything.
            let glow_dist = distance(nx, ny, glow_center);
            let glow = (1.0 - (glow_dist / 0.80).min(1.0)).powi(3);
            color = mix(color, bright, glow * 0.40);

            // Large translucent disc with a crisp ring.
            let disc_dist = distance(nx, ny, disc);
            if disc_dist < disc_radius {
                let edge = smoothstep(disc_radius, disc_radius - 0.03, disc_dist);
                color = mix(color, disc_color, 0.26 * edge);
            }
            let ring = (disc_dist - disc_radius).abs();
            if ring < 0.012 {
                let strength = 1.0 - ring / 0.012;
                color = mix(color, ring_color, 0.85 * strength);
            }

            // Rotated square (diamond) accent.
            let diamond = (nx - disc[0]).abs() + (ny - disc[1]).abs();
            if diamond < diamond_radius * 0.55 {
                color = mix(color, bright, 0.10);
            }

            // Diagonal light bands.
            let band = (nx * band_frequency + ny * 1.7 + band_phase).fract().abs();
            if band < 0.05 {
                color = mix(color, [1.0, 1.0, 1.0], 0.05);
            }

            // Fine deterministic grain prevents gradient banding.
            let grain = (hash2(x as u32, y as u32, seed) & 0xff) as f32 / 255.0 - 0.5;
            let adjust = 1.0 + grain * 0.05;
            let index = row + x * 4;
            pixels[index] = to_u8(color[0] * adjust);
            pixels[index + 1] = to_u8(color[1] * adjust);
            pixels[index + 2] = to_u8(color[2] * adjust);
            pixels[index + 3] = 255;
        }
    }

    RgbaImage {
        width: size,
        height: size,
        pixels,
    }
}

fn distance(x: f32, y: f32, center: [f32; 2]) -> f32 {
    ((x - center[0]).powi(2) + (y - center[1]).powi(2)).sqrt()
}

fn sample_stops(stops: &[(f32, [f32; 3])], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    for pair in stops.windows(2) {
        let (p0, c0) = pair[0];
        let (p1, c1) = pair[1];
        if t <= p1 {
            let span = (p1 - p0).max(f32::EPSILON);
            return mix(c0, c1, (t - p0) / span);
        }
    }
    stops.last().map(|(_, color)| *color).unwrap_or([0.0; 3])
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [f32; 3] {
    let h = h.rem_euclid(360.0) / 60.0;
    let c = v * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match (h as u32) % 6 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [r + m, g + m, b + m]
}

fn to_u8(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

fn hash2(x: u32, y: u32, seed: u32) -> u32 {
    let mut h =
        x.wrapping_mul(0x9e37_79b1) ^ y.wrapping_mul(0x85eb_ca6b) ^ seed.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h = h.wrapping_mul(0x7feb_352d);
    h ^= h >> 15;
    h = h.wrapping_mul(0x846c_a68b);
    h ^= h >> 16;
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HomeFeed;
    use std::collections::HashSet;
    use std::time::Instant;

    #[test]
    fn stress_tracks_are_deterministic_and_diverse() {
        let first = build_stress_liked_tracks(100);
        let second = build_stress_liked_tracks(100);
        assert_eq!(first, second, "generation must be deterministic");

        let tracks = build_stress_liked_tracks(10_000);
        assert_eq!(tracks.len(), 10_000);
        assert!(tracks.iter().all(|track| track.liked));
        let unique_ids: HashSet<&str> = tracks.iter().map(|track| track.id.as_str()).collect();
        assert_eq!(unique_ids.len(), 10_000, "ids must be unique");
        let artists: HashSet<&str> = tracks.iter().map(|track| track.artist.as_str()).collect();
        assert!(
            artists.len() >= 20,
            "expected diverse artists, got {}",
            artists.len()
        );
        let albums: HashSet<&str> = tracks.iter().map(|track| track.album.as_str()).collect();
        assert!(
            albums.len() >= 10,
            "expected diverse albums, got {}",
            albums.len()
        );
        assert!(tracks.iter().any(|track| track.duration_ms >= 60_000));
    }

    #[test]
    fn stress_generation_is_fast() {
        // Warm up once, then measure the real 10,000-track generation.
        // Best-of-5 keeps the assertion about our code rather than about
        // scheduler noise from other tests running in parallel.
        let _ = build_stress_liked_tracks(1_000);
        let mut best = std::time::Duration::MAX;
        for _ in 0..5 {
            let start = Instant::now();
            let tracks = build_stress_liked_tracks(10_000);
            best = best.min(start.elapsed());
            assert_eq!(tracks.len(), 10_000);
        }
        let budget_ms = if cfg!(debug_assertions) { 2_000 } else { 10 };
        assert!(
            best.as_millis() < budget_ms,
            "10k track generation took {best:?} (budget {budget_ms}ms)"
        );
    }

    #[test]
    fn demo_playlists_are_consistent() {
        let playlists = build_demo_playlists();
        assert_eq!(playlists.len(), 8);
        for playlist in &playlists {
            assert!(!playlist.name.is_empty());
            assert!(!playlist.tracks.is_empty());
            assert_eq!(playlist.track_count, playlist.tracks.len() as u32);
            assert_ne!(playlist.accent_color, 0);
        }
        let unique: HashSet<&str> = playlists.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(unique.len(), playlists.len());
    }

    #[test]
    fn demo_home_has_content_in_every_section() {
        let home = build_demo_home();
        assert!(!home.greeting.is_empty());
        assert!(!home.quick_picks.is_empty());
        assert!(!home.recently_played.is_empty());
        assert!(!home.new_releases.is_empty());
        assert!(!home.made_for_you.is_empty());
        assert!(home
            .new_releases
            .iter()
            .all(|album| !album.tracks.is_empty()));

        // And it survives the compact binary codec unchanged.
        let decoded = HomeFeed::from_bytes(&home.to_bytes()).expect("demo home roundtrip");
        assert_eq!(decoded, home);
    }

    #[test]
    fn album_art_is_valid_deterministic_and_colorful() {
        let art = generate_procedural_album_art(7, 96);
        assert_eq!(art.width, 96);
        assert_eq!(art.height, 96);
        assert_eq!(art.pixels.len(), 96 * 96 * 4);
        assert!(art.pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 255));

        let again = generate_procedural_album_art(7, 96);
        assert_eq!(art, again, "same seed must give identical art");

        let different = generate_procedural_album_art(8, 96);
        assert_ne!(art, different, "different seeds must give different art");

        let colors: HashSet<[u8; 4]> = art
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| [px[0], px[1], px[2], px[3]])
            .collect();
        assert!(
            colors.len() > 50,
            "expected a rich gradient, got {} colors",
            colors.len()
        );
    }

    #[test]
    fn album_art_handles_degenerate_sizes() {
        let tiny = generate_procedural_album_art(1, 0);
        assert_eq!((tiny.width, tiny.height), (1, 1));
        assert_eq!(tiny.pixels.len(), 4);

        let odd = generate_procedural_album_art(u32::MAX, 3);
        assert_eq!((odd.width, odd.height), (3, 3));
        assert_eq!(odd.pixels.len(), 3 * 3 * 4);
    }
}
