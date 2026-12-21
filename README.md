<img src="assets/icon.svg" width="64" height="64" alt="">

# Spotifast (Android)

A **100% pure Rust, zero-external-crate, zero-Java/Kotlin/Gradle** Spotify client for Android built from scratch for speed.

- **Zero crates.io dependencies** — only Rust `std`/`core` plus direct Android NDK 28 C ABI links (`libandroid`, `libaaudio`, `libEGL`, `libGLESv3`, `liblog`).
- **Zero Java / Kotlin / Gradle / `classes.dex`** — runs directly on `android.app.NativeActivity` (`android:hasCode="false"`), packaged with `aapt2` + a self-written Rust ZIP injector + `zipalign -P 16 4` + `apksigner`.
- **Signed dual-ABI APK** (`arm64-v8a` + `x86_64`); size, cold start and UI frame times pending re-measurement after sample-content removal.

## Spotify app setup (once, ~2 minutes)

Spotify has no generic third-party login, so Spotifast signs in through **your own** Spotify developer app. You need a Spotify account with **Premium** on the account that registers the app.

1. Open <https://developer.spotify.com/dashboard> while signed in and choose **Create app**.
2. **App name:** anything the dashboard accepts. It must **not** start with `Spot` and must **not** contain `Spotify` (the validator rejects those). The name is arbitrary and private — it only appears on Spotify's consent screen. Use a neutral placeholder such as `Wavefast`, or any compliant name; you can rename it later in the dashboard. The product, repo and package stay named **Spotifast**; only this developer-app registration needs a different name.
3. **Description:** anything.
4. **Redirect URIs:** add exactly `spotifast://callback` — byte-for-byte, no trailing slash.
5. Tick **Web API**, accept the terms, and **Save**.
6. On the app page copy the **Client ID**. In Spotifast open **Settings**, paste or type it into the **Client ID** field, then **Log in with Spotify** and approve once in the browser.

Tokens are stored on-device only and refresh automatically; you only re-consent when a refresh token expires (Spotify refresh tokens last roughly 6 months) or is revoked (e.g. you remove the app's access in your Spotify account settings).

**Personal tier reality:** a Personal-tier app is usable only by the registering owner plus up to 5 allowlisted users (dashboard **User Management**). Premium is required to control playback (Connect). There is no public distribution on Personal tier.

Troubleshooting:

- `invalid redirect URI` → the registered URI differs from `spotifast://callback` by a character (case, trailing slash, whitespace).
- Consent succeeds but the app does not log in → confirm the redirect URI is registered exactly as above and update to the latest build.
- "Account not allowed"-style errors → sign in with the registering account or one of its allowlisted users.

## Architecture (9 Workspace Crates)

| Crate | Purpose | `unsafe` |
|---|---|---|
| `spotifast-crypto` | SHA-1/256/384, HMAC, HKDF, PBKDF2, AES-128/256, AES-CTR/GCM, ChaCha20-Poly1305, X25519, BigUint, RSA PKCS#1/PSS, P-256 ECDSA, Shannon, Base64, CRC-32 | Forbidden |
| `spotifast-codec` | RFC 8259 JSON, Protobuf wire codec, DEFLATE/zlib/gzip, JPEG (SOF0/SOF1/SOF2), PNG decode/encode, bilinear resize | Forbidden |
| `spotifast-net` | ASN.1/DER, X.509 `TrustStore`, full TLS 1.3 client (`0x1301`/`0x1302`/`0x1303`, X25519, HRR, CertVerify), pooled HTTP/1.1 Keep-Alive client, OAuth loopback server | Forbidden |
| `spotifast-store` | Domain models + compact binary TLV codecs, L1 LRU/TTL cache, L2 CRC-32 atomic disk cache, tiered cache, bench fixtures (10k-track stress dataset, procedural album art) | Forbidden |
| `spotifast-spotify` | OAuth 2.0 PKCE, live `apresolve.spotify.com`, 768-bit DH + Shannon AP session, AudioKey, AES-128-CTR CDN range fetcher + prefetch, cached Web API v1 | Forbidden |
| `spotifast-audio` | Lock-free SPSC ring buffer, CRC-verified Ogg demuxer, Vorbis I decoder (419× RT vs `ffmpeg libvorbis`), WAV, resampler, RT-safe `AudioEngine` | `ringbuf.rs` only |
| `spotifast-ui` | Platform-agnostic SDF `DrawList`, embedded bitmap font atlas, 9 screens, virtualized liked-track list with fling physics, software renderer | Forbidden |
| `spotifast-android` | NDK 28 ABI FFI (`ANativeActivity`, `ALooper_pollOnce`, `AInputQueue`, `AAudio`, raw JNI), single-pass GLES 3.0 SDF shader, RT-safe `AAudioSink` | FFI boundary only |
| `xtask` | `verify`, `build-apk` (with pure-Rust ZIP injector), `bench`, `screenshots` | Forbidden |

## Benchmarks (Release, SCHWARBAER2)

| Benchmark | Result | Notes |
|---|---|---|
| Dual-ABI APK size | **pending** | stale after sample-content removal; re-measure |
| App cold start | **pending** | stale: measured with the removed sample-content warmup; re-measure |
| UI SW render (540×1200) | **pending** | stale: sample-content warmup removed; re-measure |
| Vorbis I decode | **419.3× realtime** | 3.0 s 44.1 kHz from `ffmpeg` (SNR > 136 dB) |
| Shannon cipher | **376.4 MiB/s** | Encrypt + MAC |
| SHA-256 / JSON parse | **77.1 / 70.3 MiB/s** | 4 MiB / 497 KiB doc |
| HomeFeed TLV decode | **pending** | stale: sample home feed removed; re-measure |
| TLS 1.3 cold / Keep-Alive warm GET | **244.2 / 24.9 ms** | Live `apresolve.spotify.com` (HTTP 200) |

## Build & Verify

```sh
cargo xtask verify       # fmt, clippy -D warnings, tests, purity audit, Android cross-checks
cargo xtask build-apk    # target/apk/spotifast-debug.apk (arm64-v8a + x86_64)
cargo xtask screenshots  # target/screenshots/01-home.png .. 06-home-insets.png
cargo xtask bench        # full-stack benchmark table
```
