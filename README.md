<img src="assets/icon.svg" width="64" height="64" alt="">

# Spotifast (Android)

A **100% pure Rust, zero-external-crate, zero-Java/Kotlin/Gradle** Spotify client for Android built from scratch for speed.

- **Zero crates.io dependencies** — only Rust `std`/`core` plus direct Android NDK 27 C ABI links (`libandroid`, `libaaudio`, `libEGL`, `libGLESv3`, `liblog`).
- **Zero Java / Kotlin / Gradle / `classes.dex`** — runs directly on `android.app.NativeActivity` (`android:hasCode="false"`), packaged with `aapt2` + a self-written Rust ZIP injector + `zipalign -P 16 4` + `apksigner`.
- **1.90 MB signed dual-ABI APK** (`arm64-v8a` 875 KB + `x86_64` 990 KB), **13.5 ms** cold start, **7.7 µs p50** virtualized 10,000-track UI frame build.

## Architecture (9 Workspace Crates)

| Crate | Purpose | `unsafe` |
|---|---|---|
| `spotifast-crypto` | SHA-1/256/384, HMAC, HKDF, PBKDF2, AES-128/256, AES-CTR/GCM, ChaCha20-Poly1305, X25519, BigUint, RSA PKCS#1/PSS, P-256 ECDSA, Shannon, Base64, CRC-32 | Forbidden |
| `spotifast-codec` | RFC 8259 JSON, Protobuf wire codec, DEFLATE/zlib/gzip, JPEG (SOF0/SOF1/SOF2), PNG decode/encode, bilinear resize | Forbidden |
| `spotifast-net` | ASN.1/DER, X.509 `TrustStore`, full TLS 1.3 client (`0x1301`/`0x1302`/`0x1303`, X25519, HRR, CertVerify), pooled HTTP/1.1 Keep-Alive client, OAuth loopback server | Forbidden |
| `spotifast-store` | Domain models + compact binary TLV codecs, L1 LRU/TTL cache, L2 CRC-32 atomic disk cache, tiered cache, 10k-track demo dataset & procedural album art | Forbidden |
| `spotifast-spotify` | OAuth 2.0 PKCE, live `apresolve.spotify.com`, 768-bit DH + Shannon AP session, AudioKey, AES-128-CTR CDN range fetcher + prefetch, cached Web API v1 | Forbidden |
| `spotifast-audio` | Lock-free SPSC ring buffer, CRC-verified Ogg demuxer, Vorbis I decoder (419× RT vs `ffmpeg libvorbis`), WAV, resampler, warm demo synth, RT-safe `AudioEngine` | `ringbuf.rs` only |
| `spotifast-ui` | Platform-agnostic SDF `DrawList`, embedded bitmap font atlas, 6 screens, virtualized 10k-track list with fling physics, software renderer | Forbidden |
| `spotifast-android` | NDK 27 ABI FFI (`ANativeActivity`, `ALooper_pollOnce`, `AInputQueue`, `AAudio`, raw JNI), single-pass GLES 3.0 SDF shader, RT-safe `AAudioSink` | FFI boundary only |
| `xtask` | `verify`, `build-apk` (with pure-Rust ZIP injector), `bench`, `screenshots` | Forbidden |

## Benchmarks (Release, SCHWARBAER2)

| Benchmark | Result | Notes |
|---|---|---|
| Dual-ABI APK size | **1.90 MB** | `arm64-v8a` 875 KB + `x86_64` 990 KB, v2+v3 signed, 16 KB aligned |
| App cold start | **13.5–27.9 ms** | 10k tracks + home + playlists + art pool + font atlas |
| UI 10k-track frame build | **p50 7.7 µs / p99 14.0 µs** | 424–457 draw cmds, O(visible) |
| UI SW render (540×1200) | **11.4–22.5 ms** | CPU-only fallback SDF rasterizer |
| Vorbis I decode | **419.3× realtime** | 3.0 s 44.1 kHz from `ffmpeg` (SNR > 136 dB) |
| Shannon cipher | **376.4 MiB/s** | Encrypt + MAC |
| SHA-256 / JSON parse | **77.1 / 70.3 MiB/s** | 4 MiB / 497 KiB doc |
| HomeFeed TLV decode | **250.3 µs** | 25.9 KB binary cold-start snapshot |
| TLS 1.3 cold / Keep-Alive warm GET | **244.2 / 24.9 ms** | Live `apresolve.spotify.com` (HTTP 200) |

## Build & Verify

```sh
cargo xtask verify       # fmt, clippy -D warnings, 305 tests, purity audit, Android cross-checks
cargo xtask build-apk    # target/apk/spotifast-debug.apk (arm64-v8a + x86_64)
cargo xtask screenshots  # target/screenshots/01-home.png .. 05-settings.png
cargo xtask bench        # full-stack benchmark table
```
