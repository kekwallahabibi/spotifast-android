//! Spotify audio CDN: chunked Range downloads with on-the-fly AES-128-CTR
//! decryption.
//!
//! Spotify audio files are Ogg streams encrypted with AES-128-CTR using a
//! fixed IV and a per-file key obtained over the Access Point protocol.
//! Because CTR mode is seekable, any byte range can be decrypted
//! independently - which is exactly what chunked playback needs.

use std::sync::Arc;
use std::thread::JoinHandle;

use spotifast_crypto::aes::aes128_ctr_apply;
use spotifast_net::http::HttpClient;
use spotifast_store::cache::TieredCache;

use crate::SpotifyError;

/// Fixed AES-128-CTR IV used for every Spotify audio file.
pub const SPOTIFY_AUDIO_IV: [u8; 16] = [
    0x72, 0xe0, 0x67, 0xfb, 0xdd, 0xcb, 0xcf, 0x77, 0xeb, 0xe8, 0xbc, 0x64, 0x3f, 0x63, 0x0d, 0x93,
];

/// Default CDN chunk size (128 KiB).
pub const CDN_CHUNK_SIZE: usize = 128 * 1024;

/// How long fetched chunks stay in the cache.
const CHUNK_TTL_SECS: u64 = 6 * 60 * 60;

/// Upper bound for background prefetching (256 MiB).
const MAX_PREFETCH_CHUNKS: u64 = 2048;

/// Range-request based audio fetcher that decrypts chunks on the fly and
/// caches the encrypted bytes in the tiered cache.
pub struct CdnChunkFetcher {
    http: HttpClient,
    cache: Arc<TieredCache>,
    chunk_size: usize,
}

impl CdnChunkFetcher {
    /// Creates a fetcher with the default 128 KiB chunk size.
    pub fn new(http: HttpClient, cache: Arc<TieredCache>) -> Self {
        Self {
            http,
            cache,
            chunk_size: CDN_CHUNK_SIZE,
        }
    }

    /// Overrides the chunk size (must be non-zero).
    pub fn with_chunk_size(mut self, chunk_size: usize) -> Self {
        assert!(chunk_size > 0, "CDN chunk size must be non-zero");
        self.chunk_size = chunk_size;
        self
    }

    /// Chunk size in bytes.
    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    fn cache_key(cdn_url: &str, index: u64) -> String {
        format!("cdn:{cdn_url}:{index}")
    }

    /// Returns chunk `index` (encrypted bytes), from cache or via a Range
    /// request. An empty vector means the server has no more data.
    fn get_chunk(&self, cdn_url: &str, index: u64) -> Result<Vec<u8>, SpotifyError> {
        let key = Self::cache_key(cdn_url, index);
        if let Some(data) = self.cache.get(&key) {
            return Ok(data);
        }
        let chunk = self.chunk_size as u64;
        let start = index.saturating_mul(chunk);
        let end = start.saturating_add(chunk - 1);
        let response = self.http.get_range(cdn_url, start, end, &[])?;
        match response.status {
            200 | 206 => {}
            416 => return Ok(Vec::new()),
            status => {
                return Err(SpotifyError::Api {
                    status,
                    message: "CDN range request failed".into(),
                })
            }
        }
        let mut body = response.body;
        if response.status == 200 && start > 0 {
            // The server ignored the Range header; slice locally.
            let start = usize::try_from(start).unwrap_or(usize::MAX);
            body = if start >= body.len() {
                Vec::new()
            } else {
                body[start..].to_vec()
            };
        }
        if !body.is_empty() {
            self.cache.insert(key, body.clone(), CHUNK_TTL_SECS);
        }
        Ok(body)
    }

    /// Fetches an arbitrary byte range and decrypts it.
    ///
    /// The AES-CTR keystream is positioned at the absolute stream offset, so
    /// the returned bytes are identical no matter how the range is aligned.
    pub fn fetch_range(
        &self,
        cdn_url: &str,
        audio_key: &[u8; 16],
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, SpotifyError> {
        let mut out = Vec::with_capacity(len);
        let end = offset.saturating_add(len as u64);
        let mut pos = offset;
        while pos < end {
            let index = pos / self.chunk_size as u64;
            let chunk_start = index * self.chunk_size as u64;
            let chunk = self.get_chunk(cdn_url, index)?;
            if chunk.is_empty() {
                return Err(SpotifyError::Protocol(format!(
                    "range {offset}..{end} extends past the end of the audio file"
                )));
            }
            let within = usize::try_from(pos - chunk_start).unwrap_or(usize::MAX);
            if within >= chunk.len() {
                return Err(SpotifyError::Protocol(
                    "CDN chunk shorter than the requested offset".into(),
                ));
            }
            let available =
                (chunk.len() - within).min(usize::try_from(end - pos).unwrap_or(usize::MAX));
            let mut piece = chunk[within..within + available].to_vec();
            aes128_ctr_apply(audio_key, &SPOTIFY_AUDIO_IV, pos, &mut piece);
            out.extend_from_slice(&piece);
            pos += available as u64;
        }
        Ok(out)
    }

    /// Downloads and decrypts a complete audio file.
    pub fn fetch_track(
        &self,
        cdn_url: &str,
        audio_key: &[u8; 16],
    ) -> Result<Vec<u8>, SpotifyError> {
        let mut out = Vec::new();
        let mut index = 0u64;
        loop {
            let chunk = self.get_chunk(cdn_url, index)?;
            let last = chunk.len() < self.chunk_size;
            let mut plain = chunk;
            aes128_ctr_apply(
                audio_key,
                &SPOTIFY_AUDIO_IV,
                index * self.chunk_size as u64,
                &mut plain,
            );
            out.extend_from_slice(&plain);
            if last {
                return Ok(out);
            }
            index += 1;
            if index >= MAX_PREFETCH_CHUNKS {
                return Ok(out);
            }
        }
    }

    /// Warms the cache for the next track in the background.
    ///
    /// Only the encrypted chunks are cached; decryption happens lazily when
    /// the bytes are read through [`CdnChunkFetcher::fetch_range`].
    pub fn prefetch_track(
        &self,
        track_id: &str,
        cdn_url: &str,
        _audio_key: [u8; 16],
    ) -> Result<JoinHandle<Result<(), SpotifyError>>, SpotifyError> {
        let http = self.http.clone();
        let cache = Arc::clone(&self.cache);
        let chunk_size = self.chunk_size;
        let url = cdn_url.to_string();
        let thread_name = format!("sf-prefetch-{track_id}");
        std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let fetcher = CdnChunkFetcher {
                    http,
                    cache,
                    chunk_size,
                };
                let mut index = 0u64;
                loop {
                    let chunk = fetcher.get_chunk(&url, index)?;
                    if chunk.len() < chunk_size || index + 1 >= MAX_PREFETCH_CHUNKS {
                        return Ok(());
                    }
                    index += 1;
                }
            })
            .map_err(SpotifyError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{header_value, parse_byte_range, TempDir, TestHttpServer};
    use spotifast_net::http::HttpClient;
    use spotifast_store::cache::TieredCache;

    const TEST_KEY: [u8; 16] = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
        0x01,
    ];

    fn test_plaintext() -> Vec<u8> {
        (0..300_000u32)
            .map(|i| ((i.wrapping_mul(2654435761)) >> 13) as u8)
            .collect()
    }

    fn spawn_audio_server(plaintext: &[u8]) -> (TestHttpServer, Vec<u8>) {
        let mut encrypted = plaintext.to_vec();
        aes128_ctr_apply(&TEST_KEY, &SPOTIFY_AUDIO_IV, 0, &mut encrypted);
        let data = encrypted.clone();
        let server = TestHttpServer::spawn(move |head| {
            let Some((start, end)) = header_value(head, "range").and_then(parse_byte_range) else {
                return (400, Vec::new(), Vec::new());
            };
            if start >= data.len() as u64 {
                return (416, Vec::new(), Vec::new());
            }
            let end = end.min(data.len() as u64 - 1);
            let slice = data[start as usize..=end as usize].to_vec();
            (
                206,
                vec![(
                    "Content-Range".to_string(),
                    format!("bytes {start}-{end}/{}", data.len()),
                )],
                slice,
            )
        });
        (server, encrypted)
    }

    fn fetcher(dir: &TempDir) -> CdnChunkFetcher {
        let cache = Arc::new(TieredCache::new(dir.path().to_path_buf(), 1 << 20, 8 << 20));
        CdnChunkFetcher::new(HttpClient::new(), cache)
    }

    #[test]
    fn audio_iv_is_the_spotify_constant() {
        assert_eq!(
            SPOTIFY_AUDIO_IV,
            [
                0x72, 0xe0, 0x67, 0xfb, 0xdd, 0xcb, 0xcf, 0x77, 0xeb, 0xe8, 0xbc, 0x64, 0x3f, 0x63,
                0x0d, 0x93
            ]
        );
    }

    #[test]
    fn fetch_range_decrypts_at_arbitrary_offsets_and_caches() {
        let plaintext = test_plaintext();
        let (server, _encrypted) = spawn_audio_server(&plaintext);
        let url = server.url("/audio/track1");
        let dir = TempDir::new("cdn-range");
        let fetcher = fetcher(&dir);

        // Unaligned range spanning chunks 0 and 1: two Range requests.
        let part = fetcher
            .fetch_range(&url, &TEST_KEY, 100_000, 50_000)
            .unwrap();
        assert_eq!(part, plaintext[100_000..150_000]);
        assert_eq!(server.requests(), 2);

        // Chunk 0 again: served from cache, no new request.
        let part = fetcher.fetch_range(&url, &TEST_KEY, 100, 1_000).unwrap();
        assert_eq!(part, plaintext[100..1_100]);
        assert_eq!(server.requests(), 2);

        // Chunk 1 is cached as well.
        let part = fetcher
            .fetch_range(&url, &TEST_KEY, 200_000, 1_000)
            .unwrap();
        assert_eq!(part, plaintext[200_000..201_000]);
        assert_eq!(server.requests(), 2);

        // Chunk 2 is new: one more request.
        let part = fetcher
            .fetch_range(&url, &TEST_KEY, 270_000, 1_000)
            .unwrap();
        assert_eq!(part, plaintext[270_000..271_000]);
        assert_eq!(server.requests(), 3);

        // Past the end of the file.
        assert!(fetcher.fetch_range(&url, &TEST_KEY, 400_000, 10).is_err());
    }

    #[test]
    fn fetch_track_downloads_and_decrypts_everything() {
        let plaintext = test_plaintext();
        let (server, _encrypted) = spawn_audio_server(&plaintext);
        let url = server.url("/audio/track2");
        let dir = TempDir::new("cdn-track");
        let fetcher = fetcher(&dir);

        let audio = fetcher.fetch_track(&url, &TEST_KEY).unwrap();
        assert_eq!(audio, plaintext);
        // 300_000 bytes = 128 KiB + 128 KiB + 16_928 bytes (short tail).
        assert_eq!(server.requests(), 3);
    }

    #[test]
    fn prefetch_track_warms_the_cache_in_the_background() {
        let plaintext = test_plaintext();
        let (server, _encrypted) = spawn_audio_server(&plaintext);
        let url = server.url("/audio/track3");
        let dir = TempDir::new("cdn-prefetch");
        let fetcher = fetcher(&dir);

        let handle = fetcher
            .prefetch_track("track-3", &url, TEST_KEY)
            .expect("spawn prefetch thread");
        handle.join().expect("prefetch thread").expect("prefetch");

        let requests_after_prefetch = server.requests();
        assert!(requests_after_prefetch >= 3);
        let part = fetcher.fetch_range(&url, &TEST_KEY, 0, 1_000).unwrap();
        assert_eq!(part, plaintext[..1_000]);
        assert_eq!(server.requests(), requests_after_prefetch);
    }
}
