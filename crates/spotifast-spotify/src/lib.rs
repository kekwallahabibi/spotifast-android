#![forbid(unsafe_code)]
//! Spotifast Spotify protocol client (placeholder stub replaced in Wave 2C).

pub mod client {
    use spotifast_store::cache::TieredCache;
    use spotifast_store::demo_data::{build_demo_home, build_demo_playlists};
    use spotifast_store::model::{AppSettings, HomeFeed, Playlist};
    use std::path::PathBuf;
    use std::sync::Arc;

    pub struct SpotifyClient {
        pub cache: Arc<TieredCache>,
        pub settings: AppSettings,
        pub logged_in: bool,
    }

    impl SpotifyClient {
        pub fn new(cache_dir: PathBuf, settings: AppSettings) -> Self {
            let l2_bytes = u64::from(settings.disk_cache_mb.max(8)) * 1024 * 1024;
            let cache = Arc::new(TieredCache::new(cache_dir, 16 * 1024 * 1024, l2_bytes));
            Self {
                cache,
                settings,
                logged_in: false,
            }
        }

        pub fn load_home_feed(&self) -> HomeFeed {
            build_demo_home()
        }

        pub fn load_playlists(&self) -> Vec<Playlist> {
            build_demo_playlists()
        }

        pub fn cache_hit_pct(&self) -> f64 {
            self.cache.stats().hit_pct()
        }

        pub fn begin_oauth_url(&self) -> String {
            format!(
                "https://accounts.spotify.com/authorize?client_id={}&response_type=code&redirect_uri=spotifast://callback",
                self.settings.client_id
            )
        }
    }
}
