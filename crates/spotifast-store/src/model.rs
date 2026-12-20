//! Shared data model plus compact, bounds-checked binary TLV codecs.
//!
//! Every message is self-describing: `[version u8][type tag u8][varint length][payload]`.
//! A cold-start [`HomeFeed`] therefore deserializes without any JSON parsing.

use crate::tlv::{
    self, payload_bool, payload_str, payload_u16, payload_u32, payload_varint, read_field,
    write_field, TlvPayload, TlvReader, TlvWriter,
};
use crate::StoreError;

/// Playback repeat behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RepeatMode {
    /// No repeat.
    #[default]
    Off,
    /// Repeat the current playlist/context.
    Context,
    /// Repeat the current track.
    Track,
}

impl RepeatMode {
    /// Cycles `Off -> Context -> Track -> Off`.
    pub fn toggled(self) -> Self {
        match self {
            Self::Off => Self::Context,
            Self::Context => Self::Track,
            Self::Track => Self::Off,
        }
    }

    /// Value of the Web API `state` parameter (`PUT /me/player/repeat`).
    pub fn as_spotify_param(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Context => "context",
            Self::Track => "track",
        }
    }

    /// Parses the Web API `repeat_state` value; unknown values mean `Off`.
    pub fn from_spotify_param(s: &str) -> Self {
        match s {
            "context" => Self::Context,
            "track" => Self::Track,
            _ => Self::Off,
        }
    }
}

/// One Spotify Connect device that can be controlled remotely.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaybackDevice {
    /// Device id used to target commands (`device_id` parameter).
    pub id: String,
    pub name: String,
    /// `Computer`, `Smartphone`, `Speaker`, ...
    pub device_type: String,
    pub is_active: bool,
    pub is_restricted: bool,
    pub volume_percent: Option<u8>,
}

impl PlaybackDevice {
    /// Short label for the mini player and Now Playing header.
    pub fn label(&self) -> &str {
        if self.name.is_empty() {
            &self.device_type
        } else {
            &self.name
        }
    }
}

/// Playback state of the account's active device (`GET /me/player`).
///
/// This is Spotify Connect remote control: it describes another device, not
/// in-app audio playback.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemotePlaybackState {
    /// Active device, absent when nothing is playing anywhere.
    pub device: Option<PlaybackDevice>,
    /// Currently playing track, absent for e.g. local files or ads.
    pub track: Option<Track>,
    pub is_playing: bool,
    pub progress_ms: u32,
    pub shuffle: bool,
    pub repeat: RepeatMode,
}

/// One playable track.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Track {
    pub id: String,
    pub uri: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_id: String,
    /// Spotify id of the first artist, so a track row can open the artist page.
    pub artist_id: String,
    pub duration_ms: u32,
    pub artwork_url: Option<String>,
    pub liked: bool,
    pub explicit: bool,
    pub track_number: u16,
}

/// A user (or editorial) playlist with its resolved tracks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub description: String,
    pub owner: String,
    pub track_count: u32,
    pub artwork_url: Option<String>,
    pub accent_color: u32,
    pub tracks: Vec<Track>,
}

/// An album with its resolved tracks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Album {
    pub id: String,
    pub name: String,
    pub artist: String,
    pub year: u16,
    pub artwork_url: Option<String>,
    pub accent_color: u32,
    pub tracks: Vec<Track>,
}

/// An artist profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub genres: Vec<String>,
    pub followers: u64,
    pub artwork_url: Option<String>,
}

/// The signed-in user's profile as returned by `GET /v1/me`.
///
/// Only the fields the Personal tier reliably returns are modelled: `email`,
/// `country` and `product` are withheld from many dev-mode apps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserProfile {
    pub id: String,
    pub display_name: String,
}

/// Aggregated search response across every entity kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchResults {
    pub query: String,
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
}

/// Everything the home screen needs in one payload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HomeFeed {
    pub greeting: String,
    pub quick_picks: Vec<Playlist>,
    pub recently_played: Vec<Track>,
    pub new_releases: Vec<Album>,
    pub made_for_you: Vec<Playlist>,
}

/// Persisted user settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSettings {
    pub client_id: String,
    pub show_perf_hud: bool,
    pub disk_cache_mb: u32,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            show_perf_hud: false,
            disk_cache_mb: 256,
        }
    }
}

/// Binary TLV codec: `to_bytes` / `from_bytes` for a concrete message type.
///
/// Implemented for [`Track`], [`Playlist`], [`Album`], [`Artist`],
/// [`UserProfile`], [`SearchResults`], [`HomeFeed`], [`AppSettings`] and their
/// `Vec` lists (for example `Vec<Track>`).
pub trait TlvCodec: Sized {
    /// Serializes `self` into a versioned, type-tagged byte buffer.
    fn to_bytes(&self) -> Vec<u8>;

    /// Parses a buffer produced by [`TlvCodec::to_bytes`].
    fn from_bytes(data: &[u8]) -> Result<Self, StoreError>;
}

macro_rules! impl_tlv_codec {
    ($ty:ty) => {
        impl TlvCodec for $ty {
            fn to_bytes(&self) -> Vec<u8> {
                tlv::encode_message(<$ty as TlvPayload>::TYPE_TAG, self)
            }

            fn from_bytes(data: &[u8]) -> Result<Self, StoreError> {
                tlv::decode_message(data, <$ty as TlvPayload>::TYPE_TAG)
            }
        }
    };
}

impl TlvPayload for Track {
    const TYPE_TAG: u8 = 0x10;

    fn write_payload(&self, w: &mut TlvWriter) {
        w.field_str(1, &self.id);
        w.field_str(2, &self.uri);
        w.field_str(3, &self.title);
        w.field_str(4, &self.artist);
        w.field_str(5, &self.album);
        w.field_str(6, &self.album_id);
        w.field_varint(7, u64::from(self.duration_ms));
        w.write_opt_str(8, &self.artwork_url);
        w.field_bool(10, self.liked);
        w.field_bool(11, self.explicit);
        w.field_varint(12, u64::from(self.track_number));
        // Field 13 is late: older payloads simply omit it and decode to "".
        w.field_str(13, &self.artist_id);
    }

    fn read_payload(r: &mut TlvReader<'_>) -> Result<Self, StoreError> {
        let mut out = Self::default();
        while !r.is_empty() {
            let (tag, payload) = r.field_payload()?;
            match tag {
                1 => out.id = payload_str(payload)?,
                2 => out.uri = payload_str(payload)?,
                3 => out.title = payload_str(payload)?,
                4 => out.artist = payload_str(payload)?,
                5 => out.album = payload_str(payload)?,
                6 => out.album_id = payload_str(payload)?,
                7 => out.duration_ms = payload_u32(payload)?,
                8 => out.artwork_url = Some(payload_str(payload)?),
                10 => out.liked = payload_bool(payload)?,
                11 => out.explicit = payload_bool(payload)?,
                12 => out.track_number = payload_u16(payload)?,
                13 => out.artist_id = payload_str(payload)?,
                _ => {} // unknown fields are skipped for forward compatibility
            }
        }
        Ok(out)
    }
}

impl TlvPayload for Playlist {
    const TYPE_TAG: u8 = 0x21;

    fn write_payload(&self, w: &mut TlvWriter) {
        w.field_str(1, &self.id);
        w.field_str(2, &self.name);
        w.field_str(3, &self.description);
        w.field_str(4, &self.owner);
        w.field_varint(5, u64::from(self.track_count));
        w.write_opt_str(6, &self.artwork_url);
        w.field_varint(7, u64::from(self.accent_color));
        write_field(w, 8, &self.tracks);
    }

    fn read_payload(r: &mut TlvReader<'_>) -> Result<Self, StoreError> {
        let mut out = Self::default();
        while !r.is_empty() {
            let (tag, payload) = r.field_payload()?;
            match tag {
                1 => out.id = payload_str(payload)?,
                2 => out.name = payload_str(payload)?,
                3 => out.description = payload_str(payload)?,
                4 => out.owner = payload_str(payload)?,
                5 => out.track_count = payload_u32(payload)?,
                6 => out.artwork_url = Some(payload_str(payload)?),
                7 => out.accent_color = payload_u32(payload)?,
                8 => out.tracks = read_field(payload)?,
                _ => {}
            }
        }
        Ok(out)
    }
}

impl TlvPayload for Album {
    const TYPE_TAG: u8 = 0x22;

    fn write_payload(&self, w: &mut TlvWriter) {
        w.field_str(1, &self.id);
        w.field_str(2, &self.name);
        w.field_str(3, &self.artist);
        w.field_varint(4, u64::from(self.year));
        w.write_opt_str(5, &self.artwork_url);
        w.field_varint(6, u64::from(self.accent_color));
        write_field(w, 7, &self.tracks);
    }

    fn read_payload(r: &mut TlvReader<'_>) -> Result<Self, StoreError> {
        let mut out = Self::default();
        while !r.is_empty() {
            let (tag, payload) = r.field_payload()?;
            match tag {
                1 => out.id = payload_str(payload)?,
                2 => out.name = payload_str(payload)?,
                3 => out.artist = payload_str(payload)?,
                4 => out.year = payload_u16(payload)?,
                5 => out.artwork_url = Some(payload_str(payload)?),
                6 => out.accent_color = payload_u32(payload)?,
                7 => out.tracks = read_field(payload)?,
                _ => {}
            }
        }
        Ok(out)
    }
}

impl TlvPayload for Artist {
    const TYPE_TAG: u8 = 0x23;

    fn write_payload(&self, w: &mut TlvWriter) {
        w.field_str(1, &self.id);
        w.field_str(2, &self.name);
        write_field(w, 3, &self.genres);
        w.field_varint(4, self.followers);
        w.write_opt_str(5, &self.artwork_url);
    }

    fn read_payload(r: &mut TlvReader<'_>) -> Result<Self, StoreError> {
        let mut out = Self::default();
        while !r.is_empty() {
            let (tag, payload) = r.field_payload()?;
            match tag {
                1 => out.id = payload_str(payload)?,
                2 => out.name = payload_str(payload)?,
                3 => out.genres = read_field(payload)?,
                4 => out.followers = payload_varint(payload)?,
                5 => out.artwork_url = Some(payload_str(payload)?),
                _ => {}
            }
        }
        Ok(out)
    }
}

impl TlvPayload for UserProfile {
    const TYPE_TAG: u8 = 0x08;

    fn write_payload(&self, w: &mut TlvWriter) {
        w.field_str(1, &self.id);
        w.field_str(2, &self.display_name);
    }

    fn read_payload(r: &mut TlvReader<'_>) -> Result<Self, StoreError> {
        let mut out = Self::default();
        while !r.is_empty() {
            let (tag, payload) = r.field_payload()?;
            match tag {
                1 => out.id = payload_str(payload)?,
                2 => out.display_name = payload_str(payload)?,
                _ => {}
            }
        }
        Ok(out)
    }
}

impl TlvPayload for SearchResults {
    const TYPE_TAG: u8 = 0x24;

    fn write_payload(&self, w: &mut TlvWriter) {
        w.field_str(1, &self.query);
        write_field(w, 2, &self.tracks);
        write_field(w, 3, &self.albums);
        write_field(w, 4, &self.artists);
        write_field(w, 5, &self.playlists);
    }

    fn read_payload(r: &mut TlvReader<'_>) -> Result<Self, StoreError> {
        let mut out = Self::default();
        while !r.is_empty() {
            let (tag, payload) = r.field_payload()?;
            match tag {
                1 => out.query = payload_str(payload)?,
                2 => out.tracks = read_field(payload)?,
                3 => out.albums = read_field(payload)?,
                4 => out.artists = read_field(payload)?,
                5 => out.playlists = read_field(payload)?,
                _ => {}
            }
        }
        Ok(out)
    }
}

impl TlvPayload for HomeFeed {
    const TYPE_TAG: u8 = 0x20;

    fn write_payload(&self, w: &mut TlvWriter) {
        w.field_str(1, &self.greeting);
        write_field(w, 2, &self.quick_picks);
        write_field(w, 3, &self.recently_played);
        write_field(w, 4, &self.new_releases);
        write_field(w, 5, &self.made_for_you);
    }

    fn read_payload(r: &mut TlvReader<'_>) -> Result<Self, StoreError> {
        let mut out = Self::default();
        while !r.is_empty() {
            let (tag, payload) = r.field_payload()?;
            match tag {
                1 => out.greeting = payload_str(payload)?,
                2 => out.quick_picks = read_field(payload)?,
                3 => out.recently_played = read_field(payload)?,
                4 => out.new_releases = read_field(payload)?,
                5 => out.made_for_you = read_field(payload)?,
                _ => {}
            }
        }
        Ok(out)
    }
}

impl TlvPayload for AppSettings {
    const TYPE_TAG: u8 = 0x25;

    fn write_payload(&self, w: &mut TlvWriter) {
        w.field_str(1, &self.client_id);
        // Field 3 is retired (a legacy boolean). Keep it unassigned: old
        // settings files still carry it and the decoder skips unknown tags.
        w.field_bool(4, self.show_perf_hud);
        w.field_varint(5, u64::from(self.disk_cache_mb));
    }

    fn read_payload(r: &mut TlvReader<'_>) -> Result<Self, StoreError> {
        let mut out = Self::default();
        while !r.is_empty() {
            let (tag, payload) = r.field_payload()?;
            match tag {
                1 => out.client_id = payload_str(payload)?,
                4 => out.show_perf_hud = payload_bool(payload)?,
                5 => out.disk_cache_mb = payload_u32(payload)?,
                _ => {}
            }
        }
        Ok(out)
    }
}

impl TlvPayload for String {
    const TYPE_TAG: u8 = 0x01;

    fn write_payload(&self, w: &mut TlvWriter) {
        w.write_str(self);
    }

    fn read_payload(r: &mut TlvReader<'_>) -> Result<Self, StoreError> {
        r.read_str()
    }
}

impl<T: TlvPayload> TlvPayload for Vec<T> {
    const TYPE_TAG: u8 = T::TYPE_TAG ^ 0x80;

    fn write_payload(&self, w: &mut TlvWriter) {
        w.write_varint(self.len() as u64);
        for item in self {
            let mut item_writer = TlvWriter::new();
            item.write_payload(&mut item_writer);
            w.write_bytes(&item_writer.into_bytes());
        }
    }

    fn read_payload(r: &mut TlvReader<'_>) -> Result<Self, StoreError> {
        let count = r.read_varint()?;
        // The count is untrusted: never pre-allocate from it, and each element
        // consumes at least one byte of the remaining input, so the loop is
        // bounded by the message size.
        let mut out = Vec::new();
        for _ in 0..count {
            let item_bytes = r.read_bytes()?;
            let mut item_reader = TlvReader::new(item_bytes);
            out.push(T::read_payload(&mut item_reader)?);
            item_reader.finish()?;
        }
        Ok(out)
    }
}

impl_tlv_codec!(Track);
impl_tlv_codec!(Playlist);
impl_tlv_codec!(Album);
impl_tlv_codec!(Artist);
impl_tlv_codec!(UserProfile);
impl_tlv_codec!(SearchResults);
impl_tlv_codec!(HomeFeed);
impl_tlv_codec!(AppSettings);
impl_tlv_codec!(String);
impl_tlv_codec!(Vec<Track>);
impl_tlv_codec!(Vec<Playlist>);
impl_tlv_codec!(Vec<Album>);
impl_tlv_codec!(Vec<Artist>);
impl_tlv_codec!(Vec<String>);

impl HomeFeed {
    /// Compact binary encoding (TLV, version tagged).
    pub fn to_bytes(&self) -> Vec<u8> {
        <Self as TlvCodec>::to_bytes(self)
    }

    /// Parses a buffer produced by [`HomeFeed::to_bytes`].
    pub fn from_bytes(data: &[u8]) -> Result<Self, StoreError> {
        <Self as TlvCodec>::from_bytes(data)
    }
}

impl Playlist {
    /// Compact binary encoding (TLV, version tagged).
    pub fn to_bytes(&self) -> Vec<u8> {
        <Self as TlvCodec>::to_bytes(self)
    }

    /// Parses a buffer produced by [`Playlist::to_bytes`].
    pub fn from_bytes(data: &[u8]) -> Result<Self, StoreError> {
        <Self as TlvCodec>::from_bytes(data)
    }
}

impl AppSettings {
    /// Compact binary encoding (TLV, version tagged).
    pub fn to_bytes(&self) -> Vec<u8> {
        <Self as TlvCodec>::to_bytes(self)
    }

    /// Parses a buffer produced by [`AppSettings::to_bytes`].
    pub fn from_bytes(data: &[u8]) -> Result<Self, StoreError> {
        <Self as TlvCodec>::from_bytes(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench_fixtures::build_stress_liked_tracks;

    fn sample_track(index: u32) -> Track {
        Track {
            id: format!("track-{index}"),
            uri: format!("spotify:track:track{index}"),
            title: format!("Song number {index} ✨"),
            artist: format!("Artist {}", index % 7),
            album: format!("Album {}", index % 3),
            album_id: format!("album-{}", index % 3),
            artist_id: format!("artist-{}", index % 7),
            duration_ms: 60_000 + index * 1_337,
            artwork_url: Some(format!("https://cdn.example/art/{index}.jpg")),
            liked: index.is_multiple_of(5),
            explicit: index.is_multiple_of(11),
            track_number: (index % 20) as u16,
        }
    }

    fn sample_playlist(index: u32) -> Playlist {
        let tracks: Vec<Track> = (0..3).map(sample_track).collect();
        Playlist {
            id: format!("playlist-{index}"),
            name: format!("Playlist {index}"),
            description: format!("Description {index}"),
            owner: "Spotifast".to_string(),
            track_count: tracks.len() as u32,
            artwork_url: Some(format!("https://cdn.example/playlist/{index}.jpg")),
            accent_color: 0xFF00_0000 | index.wrapping_mul(0x0011_2233),
            tracks,
        }
    }

    fn sample_home_feed() -> HomeFeed {
        HomeFeed {
            greeting: "Good evening".to_string(),
            quick_picks: vec![sample_playlist(0), sample_playlist(1)],
            recently_played: (0..4).map(sample_track).collect(),
            new_releases: vec![Album {
                id: "album-0".to_string(),
                name: "Album 0".to_string(),
                artist: "Artist 0".to_string(),
                year: 2024,
                artwork_url: Some("https://cdn.example/album/0.jpg".to_string()),
                accent_color: 0xFF30_6090,
                tracks: (0..5).map(sample_track).collect(),
            }],
            made_for_you: vec![sample_playlist(2)],
        }
    }

    #[test]
    fn repeat_mode_roundtrips_the_web_api_parameter() {
        assert_eq!(RepeatMode::Off.as_spotify_param(), "off");
        assert_eq!(RepeatMode::Context.as_spotify_param(), "context");
        assert_eq!(RepeatMode::Track.as_spotify_param(), "track");
        for mode in [RepeatMode::Off, RepeatMode::Context, RepeatMode::Track] {
            assert_eq!(
                RepeatMode::from_spotify_param(mode.as_spotify_param()),
                mode
            );
        }
        // Unknown values (a future API addition) degrade to Off.
        assert_eq!(RepeatMode::from_spotify_param(""), RepeatMode::Off);
        assert_eq!(
            RepeatMode::from_spotify_param("something-new"),
            RepeatMode::Off
        );
        assert_eq!(RepeatMode::Off.toggled(), RepeatMode::Context);
        assert_eq!(RepeatMode::Track.toggled(), RepeatMode::Off);
    }

    #[test]
    fn playback_device_label_prefers_the_name() {
        let device = PlaybackDevice {
            id: "d1".into(),
            name: "Kitchen".into(),
            device_type: "Speaker".into(),
            is_active: true,
            is_restricted: false,
            volume_percent: Some(40),
        };
        assert_eq!(device.label(), "Kitchen");
        let unnamed = PlaybackDevice {
            name: String::new(),
            ..device
        };
        assert_eq!(unnamed.label(), "Speaker");
    }

    #[test]
    fn track_roundtrip_preserves_every_field() {
        for index in [0, 1, 42, 9_999] {
            let track = sample_track(index);
            let bytes = <Track as TlvCodec>::to_bytes(&track);
            let decoded = <Track as TlvCodec>::from_bytes(&bytes).expect("valid track bytes");
            assert_eq!(decoded, track);
        }
    }

    #[test]
    fn track_roundtrip_with_unicode_and_empty_fields() {
        let track = Track {
            id: "äöü".to_string(),
            uri: String::new(),
            title: "日本語のタイトル 🎵".to_string(),
            artist: "Artísta".to_string(),
            album: String::new(),
            album_id: String::new(),
            artist_id: "artist-ä-1".to_string(),
            duration_ms: u32::MAX,
            artwork_url: None,
            liked: true,
            explicit: false,
            track_number: u16::MAX,
        };
        let decoded = <Track as TlvCodec>::from_bytes(&<Track as TlvCodec>::to_bytes(&track))
            .expect("valid track bytes");
        assert_eq!(decoded, track);
    }

    #[test]
    fn playlist_roundtrip_including_nested_tracks() {
        let mut playlist = sample_playlist(0);
        playlist.tracks = (0..25).map(sample_track).collect();
        playlist.track_count = playlist.tracks.len() as u32;

        let decoded = Playlist::from_bytes(&playlist.to_bytes()).expect("valid playlist bytes");
        assert_eq!(decoded, playlist);
    }

    #[test]
    fn home_feed_roundtrip() {
        let feed = sample_home_feed();
        let decoded = HomeFeed::from_bytes(&feed.to_bytes()).expect("valid home feed bytes");
        assert_eq!(decoded, feed);
    }

    #[test]
    fn app_settings_roundtrip() {
        let settings = AppSettings {
            client_id: "client-ä-123".to_string(),
            show_perf_hud: true,
            disk_cache_mb: 4096,
        };
        let bytes = settings.to_bytes();
        let decoded = AppSettings::from_bytes(&bytes).expect("valid settings");
        assert_eq!(decoded, settings);

        // Tag-walk the encoded payload: only tags 1, 4 and 5 are emitted, the
        // retired field 3 stays unassigned.
        let mut outer = TlvReader::new(&bytes);
        outer.read_u8().unwrap(); // format version
        outer.read_u8().unwrap(); // message type tag
        let payload = outer.read_bytes().unwrap();
        outer.finish().unwrap();
        let mut tags = Vec::new();
        let mut fields = TlvReader::new(payload);
        while !fields.is_empty() {
            tags.push(fields.field_payload().unwrap().0);
        }
        fields.finish().unwrap();
        assert_eq!(tags, [1, 4, 5]);
    }

    #[test]
    fn user_profile_roundtrip_and_truncation_rejection() {
        let profile = UserProfile {
            id: "user-ä-1".to_string(),
            display_name: "User One 🎵".to_string(),
        };
        let bytes = profile.to_bytes();
        assert_eq!(UserProfile::from_bytes(&bytes).unwrap(), profile);
        for cut in 0..bytes.len() {
            assert!(
                UserProfile::from_bytes(&bytes[..cut]).is_err(),
                "truncation at {cut} of {} must be rejected",
                bytes.len()
            );
        }
    }

    #[test]
    fn legacy_preview_url_field_is_skipped() {
        // Old encoders wrote Track field 9 (`preview_url`); the removed field
        // must keep decoding cleanly so existing caches stay readable.
        struct LegacyTrack(Track);

        impl TlvPayload for LegacyTrack {
            const TYPE_TAG: u8 = <Track as TlvPayload>::TYPE_TAG;

            fn write_payload(&self, w: &mut TlvWriter) {
                self.0.write_payload(w);
                w.field_str(9, "https://cdn.example/preview.mp3");
            }

            fn read_payload(_: &mut TlvReader<'_>) -> Result<Self, StoreError> {
                unreachable!("only used for encoding in this test")
            }
        }

        let track = sample_track(3);
        let bytes = tlv::encode_message(LegacyTrack::TYPE_TAG, &LegacyTrack(track.clone()));
        assert_eq!(<Track as TlvCodec>::from_bytes(&bytes).unwrap(), track);
    }

    #[test]
    fn legacy_track_without_artist_id_decodes_to_empty() {
        // A payload from before field 13 existed must stay readable.
        struct OldTrack;

        impl TlvPayload for OldTrack {
            const TYPE_TAG: u8 = <Track as TlvPayload>::TYPE_TAG;

            fn write_payload(&self, w: &mut TlvWriter) {
                w.field_str(1, "t1");
                w.field_str(3, "Old Title");
                w.field_str(6, "album-1");
            }

            fn read_payload(_: &mut TlvReader<'_>) -> Result<Self, StoreError> {
                unreachable!("only used for encoding in this test")
            }
        }

        let bytes = tlv::encode_message(OldTrack::TYPE_TAG, &OldTrack);
        let track = <Track as TlvCodec>::from_bytes(&bytes).expect("old payload decodes");
        assert_eq!(track.id, "t1");
        assert_eq!(track.album_id, "album-1");
        assert_eq!(track.artist_id, "");
    }

    #[test]
    fn legacy_audio_quality_field_is_skipped() {
        // Old encoders wrote AppSettings field 2 (the removed AudioQuality
        // toggle); it must be ignored rather than rejected.
        struct LegacySettings(AppSettings);

        impl TlvPayload for LegacySettings {
            const TYPE_TAG: u8 = <AppSettings as TlvPayload>::TYPE_TAG;

            fn write_payload(&self, w: &mut TlvWriter) {
                self.0.write_payload(w);
                w.field(2, &[2]); // AudioQuality::High320 in the old encoding
            }

            fn read_payload(_: &mut TlvReader<'_>) -> Result<Self, StoreError> {
                unreachable!("only used for encoding in this test")
            }
        }

        let settings = AppSettings {
            client_id: "legacy".to_string(),
            show_perf_hud: true,
            disk_cache_mb: 64,
        };
        let bytes =
            tlv::encode_message(LegacySettings::TYPE_TAG, &LegacySettings(settings.clone()));
        assert_eq!(AppSettings::from_bytes(&bytes).unwrap(), settings);
    }

    #[test]
    fn legacy_boolean_field_3_is_skipped() {
        // Old encoders wrote AppSettings field 3 (a retired boolean); it must be
        // ignored so existing settings files stay readable.
        struct LegacySettings(AppSettings);

        impl TlvPayload for LegacySettings {
            const TYPE_TAG: u8 = <AppSettings as TlvPayload>::TYPE_TAG;

            fn write_payload(&self, w: &mut TlvWriter) {
                self.0.write_payload(w);
                w.field_bool(3, true);
            }

            fn read_payload(_: &mut TlvReader<'_>) -> Result<Self, StoreError> {
                unreachable!("only used for encoding in this test")
            }
        }

        let settings = AppSettings {
            client_id: "legacy".to_string(),
            show_perf_hud: false,
            disk_cache_mb: 128,
        };
        let bytes =
            tlv::encode_message(LegacySettings::TYPE_TAG, &LegacySettings(settings.clone()));
        assert_eq!(AppSettings::from_bytes(&bytes).unwrap(), settings);
    }

    #[test]
    fn track_vec_roundtrip() {
        let tracks = build_stress_liked_tracks(500);
        let bytes = tracks.to_bytes();
        let decoded = Vec::<Track>::from_bytes(&bytes).expect("valid track list");
        assert_eq!(decoded, tracks);
    }

    #[test]
    fn empty_vec_roundtrip() {
        let tracks: Vec<Track> = Vec::new();
        let decoded = Vec::<Track>::from_bytes(&tracks.to_bytes()).expect("valid empty list");
        assert!(decoded.is_empty());
    }

    #[test]
    fn rejects_truncated_messages_at_every_cut() {
        let feed = sample_home_feed();
        let bytes = feed.to_bytes();
        for cut in 0..bytes.len() {
            assert!(
                HomeFeed::from_bytes(&bytes[..cut]).is_err(),
                "truncation at {cut} of {} must be rejected",
                bytes.len()
            );
        }
    }

    #[test]
    fn rejects_bad_version_and_wrong_type() {
        let bytes = AppSettings::default().to_bytes();
        let mut bad_version = bytes.clone();
        bad_version[0] = 99;
        assert!(AppSettings::from_bytes(&bad_version).is_err());

        let mut wrong_type = bytes.clone();
        wrong_type[1] ^= 0xff;
        assert!(AppSettings::from_bytes(&wrong_type).is_err());

        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(AppSettings::from_bytes(&trailing).is_err());
    }

    #[test]
    fn rejects_invalid_utf8_and_oversized_lengths() {
        // Hand-crafted message: version 1, Track tag, payload with a string
        // field claiming more bytes than exist.
        let payload = [1u8, 0xff, 0x01];
        let mut bytes = vec![1u8, <Track as TlvPayload>::TYPE_TAG];
        bytes.push(payload.len() as u8);
        bytes.extend_from_slice(&payload);
        assert!(<Track as TlvCodec>::from_bytes(&bytes).is_err());

        let mut invalid_utf8 = vec![1u8, <Track as TlvPayload>::TYPE_TAG, 4];
        invalid_utf8.extend_from_slice(&[1, 2, 0xff, 0xfe]);
        assert!(<Track as TlvCodec>::from_bytes(&invalid_utf8).is_err());
    }

    #[test]
    fn unknown_fields_are_skipped_for_forward_compatibility() {
        struct FutureTrack {
            track: Track,
        }

        impl TlvPayload for FutureTrack {
            const TYPE_TAG: u8 = <Track as TlvPayload>::TYPE_TAG;

            fn write_payload(&self, w: &mut TlvWriter) {
                self.track.write_payload(w);
                w.field_varint(200, 12345); // field added by a future version
            }

            fn read_payload(_: &mut TlvReader<'_>) -> Result<Self, StoreError> {
                unreachable!("only used for encoding in this test")
            }
        }

        let track = sample_track(7);
        let bytes = tlv::encode_message(
            FutureTrack::TYPE_TAG,
            &FutureTrack {
                track: track.clone(),
            },
        );
        let decoded = <Track as TlvCodec>::from_bytes(&bytes).expect("future field skipped");
        assert_eq!(decoded, track);
    }

    #[test]
    fn home_feed_decoding_is_cold_start_fast() {
        let feed = sample_home_feed();
        let bytes = feed.to_bytes();

        // Warm up once so allocator/page-fault noise is not attributed to us.
        let _ = HomeFeed::from_bytes(&bytes).expect("valid home feed");

        // Best-of keeps the assertion about our code rather than about
        // scheduler noise from other tests running in parallel.
        const ITERATIONS: u32 = 25;
        let mut best = std::time::Duration::MAX;
        for _ in 0..ITERATIONS {
            let start = std::time::Instant::now();
            let decoded = HomeFeed::from_bytes(&bytes).expect("valid home feed");
            best = best.min(start.elapsed());
            assert_eq!(decoded.greeting, feed.greeting);
        }
        let budget_ms = if cfg!(debug_assertions) { 100 } else { 2 };
        assert!(
            best.as_millis() < budget_ms,
            "HomeFeed decode took {best:?} (budget {budget_ms}ms)"
        );
    }
}
