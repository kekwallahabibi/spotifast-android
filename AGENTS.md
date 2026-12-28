# Spotifast agent rules

Goal: a fast, honest Spotify client for Android in pure Rust. Rules below exist to stop slop: dead code dressed up as features, demo data dressed up as real data, and "it compiles" dressed up as "it works".

Oriented on **pstack** by Lauren Tan (@poteto) — https://github.com/cursor/plugins/tree/main/pstack — its 24 principles and playbooks, adapted to this codebase. Where a rule names a pstack principle, that principle is why the rule exists.

How to use this file: read it before any change. Cite the rule(s) that shaped a decision when you report or open a PR. If a rule blocks the task, say so with evidence instead of silently working around it.

## 1. Truth in product claims

- Demo is demo. Demo content, the demo synth, and procedural artwork must be visibly and structurally separate from real account data. Never render demo tracks in a screen that implies they are the user's library.
- `logged_in` becomes true only after a successful token exchange. A pending PKCE challenge, an opened browser, or a saved `client_id` is not a login.
- Never claim full-track playback works via the Web API. `/me/player/*` is remote control of an already-active device. In-app playback is the gated AP path (Rule 8), not a Web API feature.
- `preview_url` is gone from the current Get Track schema. Do not build a preview-player feature on it.

Pitfall this prevents (found 2026-12-20 audit): UI ships 6 screens that look finished while every real path — `complete_login`, `search_live`, AP login, CDN fetch, `play_ogg`, `player_*`, `toggle_like` — had zero non-test callers.

## 2. No dead code, no unwired features (Subtract Before You Add, Laziness Protocol)

- Every new public function, type, endpoint, or setting must have a non-test caller in the same change, or it does not land. "Implemented, wiring later" is slop. Wire it end-to-end (UI → client → API/store → persistence) or delete it.
- Before adding, remove: a new feature that duplicates an unwired path must wire or delete that path first (e.g. a second search implementation while `search_live` sits unused is rejected).
- Delete legacy in the same wave you replace it (Migrate Callers Then Delete Legacy APIs). No permanent dual paths, no `if false` graveyards, no commented-out blocks.
- Unused flags are bugs. If a setting (`quality`, shuffle, repeat) has no consumer, either wire its consumer or remove the setting. Dead toggles in Settings are not a feature.
- One-caller wrappers get collapsed unless they carry a boundary (validation, platform FFI, test seam). Count layers a reader must cross; shrink hidden state (Minimize Reader Load).

## 3. Smallest complete change (Laziness Protocol, Build the Lever)

- Name the data shape first. If a type or signature is wrong, fix that before writing logic around it (Foundational Thinking, Type System Discipline).
- No new crate, dependency, abstraction, or module without naming the existing code you tried and why it is insufficient. Default answer to "add a layer" is no.
- Repetitive edits become a script or codemod in `xtask`, not hand edits across files (Build the Lever). One-off manual edits to 2–3 places are fine.
- Work in verifiable units (Sequence Work into Verifiable Units): small steps, each ending in a check, ordered so the sequence proves itself. Do not land a 500-line "feature" with no intermediate green state.

## 4. Verify the real artifact (Prove It Works, Test Behavior Not Implementation)

"It compiles" and "unit tests pass" are not done. The check must match what changed:

| Change | Required proof beyond `cargo xtask verify` |
|---|---|
| Login/OAuth | Real browser round-trip on emulator/device with a test account: authorize → redirect parsed → tokens stored → `/me` id shown, app restarted, session restored from storage |
| UI/screen | Run the APK (emulator or device), walk the changed flow, capture a screenshot (`cargo xtask screenshots` for headless) |
| Playback/audio | Audible/measured output through the real engine path — not the demo synth unless the task is explicitly demo mode |
| Parser/codec/cache | Truncation and corruption tests at every boundary, plus a real fixture round-trip |
| Perf claim | Baseline vs. after, same machine, `cargo xtask bench` (Explain the Number) |

- Bug fixes: reproduce first with a failing test or script, then fix, then re-run the original reproduction (Fix Root Causes). Two failed fixes sharing one premise → stop and attack the premise directly (Attack the Premise).
- Tests assert observable behaviour (what the user/API consumer sees), not internal call counts. Refactors must not require test rewrites.
- Never hand back a check you could have run. Label every claim in your report: measured, inferred, or guess.
- Fresh-eyes verification: any diff touching auth, parsers, playback, concurrency, or >150 LOC gets an independent read-only review pass (separate agent or human) before handoff. The author does not grade their own diff.

## 5. Boundaries, secrets, and hostile input (Boundary Discipline)

- Tokens are secrets. Access/refresh tokens: never logged, never committed, never in fixtures or screenshots. Store only in app-internal storage, file mode `0o600`, written atomically (`create_new(true)` + rename). `client_id` is public (PKCE has no secret); treat it as config, not a credential.
- OAuth: verify `state` on return, consume the PKCE verifier exactly once, match the redirect URI byte-for-byte against the registered `spotifast://callback`. A redirect you have not parsed into `complete_login` is a dead feature (Rule 2).
- Parse external data (JSON, protobuf, TLV, Ogg/Vorbis, HTTP, AP packets) at the boundary into internal types; trust internal types afterwards. Every length/count/offset from the wire is bounds-checked before allocation. No untrusted count pre-allocates a collection.
- Release profile is `panic = "abort"`. A panic on network data is a crash shipped to users. Parsers return errors; they do not panic, unwrap, or index blindly.
- Spotify API discipline: respect 429 + `Retry-After` (never retry-storm; `QUOTA_EXCEEDED` means redesign the call rate, not retry harder). Before using any endpoint, confirm it still exists for Personal-tier apps — the 2024-11-27 removals (Recommendations, Related Artists, Audio Features/Analysis, category/editorial playlists, multi-get previews) are permanent for new dev-mode apps. Request only scopes the feature actually uses; `streaming` scope does not grant in-app playback.
- Personal tier reality: app owner (Premium required) + up to 5 allowlisted users. Design and copy must not promise public distribution on Personal tier. Refresh tokens die after ~6 months; handle `invalid_grant` by discarding tokens and re-running login, never by looping.

## 6. Architecture invariants (Model the Domain, Type System Discipline)

- Workspace shape is fixed unless a recorded decision changes it: `crypto`/`codec`/`net`/`store` (pure, safe) → `spotify`/`audio`/`ui` (platform-agnostic) → `android` (FFI boundary) → `xtask` (build/verify/bench). Dependencies point downward only. UI never parses wire formats; `spotify` never touches GLES/AAudio; `android` never decides product logic.
- `#![forbid(unsafe_code)]` everywhere except `spotifast-android` (NDK/JNI boundary) and `spotifast-audio::ringbuf`. Any new `unsafe` needs a `// SAFETY:` comment stating the contract it relies on, and a reviewer who can check it.
- Zero third-party crates, zero Kotlin/Gradle/AndroidX. Rust owns audio/DSP, rendering, layout, codecs, crypto, networking, cache, storage, parsers, and state machines. Official Android APIs live only as a thin, stateless `.java` bridge under `crates/spotifast-android/java/` (SDK `javac` + `d8` via `xtask`; no business logic, networking, storage, or tokens).
- Model playback as an explicit state machine or enum (e.g. source kind: demo synth vs. remote device vs. decoded stream; queue position owned in one place). Scattered booleans (`demo_mode && logged_in && …`) that permit impossible states are rejected.
- Brand domain IDs (track id, playlist id, file id, device id) so they cannot be swapped silently. Parse Spotify URIs/IDs at the boundary; internally use the typed form.
- Operations that retry (token refresh, CDN range fetch, cache writes) must be idempotent: same end state on re-run, no duplicate side effects (Make Operations Idempotent).
- Shared mutable state crosses threads only through the existing seams (SPSC ring buffer for audio, `Mutex` token store in `SpotifyClient`, command channel into the event thread). No new global statics without naming owner and lifetime.

## 7. Android platform guardrails

- Approved Java bridge scope (use official APIs; do not re-implement in Rust/GLES; delete replaced workarounds per Rule 2): (1) text editing (`EditText`/`InputConnection`/`ActionMode`, Gboard paste, spacebar cursor, handles, autofill); (2) inset/IME animations (`WindowInsetsAnimation.Callback`, `OnApplyWindowInsetsListener`); (3) `onNewIntent`/`setIntent`.
- Services, BroadcastReceivers, AppWidgetProviders, ContentProviders, Android Auto, Wear, and widgets stay outside the allowlist until Rule 8.1 passes; do not promise them while absent.
- Background audio today pauses on `onPause`/`onStop` by design of the current host. Any change here is the Rule 8 architecture decision, not a manifest tweak. A `FOREGROUND_SERVICE` permission without a declared service is a lie in the manifest — remove it or build the service (via the gate).
- Audio focus: on targetSdk 35 focus can only be requested as top app or via a foreground service. Headphone-unplug pause and media-button handling need a real receiver/session — do not fake them with key-event mapping.
- Keep the RT audio path allocation-free and lock-free; the AAudio callback never blocks, allocates, or logs. Jitter/perf work measures with `xtask bench`, baseline first (Explain the Number — a number without its limiting factor is not evidence).

## 8. Decision gates (require a recorded decision before coding)

Record the decision (date, options weighed, evidence, chosen option, what would reverse it) in the PR description or issue before starting:

1. **Non-allowlisted Java/Android gate (roadmap P3):** anything outside Rule 7 (e.g. `MediaSessionService`, receivers, Auto/Wear, widgets) requires a decision proving the OS contract fails under NDK/JNI, it stays off the audio/render hot path, Java stays stateless, and which Rust workaround it deletes.
2. **AP/streaming gate (roadmap P4):** reverse-engineered AP/spclient/Connect work violates Spotify Developer Terms (no reverse engineering; no mimicking core UX without written permission) and risks the user's account. First step is always the spike: prove `request_audio_key` returns a key for the owner's real account. `audio key error 0 1` (accounts without eSDK-v1 playback in the last year) = stop, no workaround exists. No spclient/Connect/AAC investment before the spike passes.
3. **New closed-feature claims:** lyrics, downloads/offline DRM, AI DJ, Daylist/Wrapped/Jam/Blend, Canvas/video licensing, audiobook hours — if there is no public API, say so and do not fake it with scraped or demo substitutes (Rule 1).
4. **Distribution claims:** Personal tier (owner + 5) vs. Business tier (registered business + KYB). No copy or docs may imply Play Store/public release works on Personal tier.

## 9. Roadmap order is a guardrail

Work the agreed order; later steps may not be built on faked earlier ones:

- **P0 Login plumbing:** client_id setting + persistence → redirect parse → `complete_login` wiring → secure token storage → refresh → `/me` username.
- **P1 Real data:** home/search/library wired to the Web API, real artwork fetch/decode, album/artist screens, playlist mutations, like sync.
- **P2 Remote control:** devices endpoint + wiring the existing `player_*` to an active external device. Marketed as remote, never as in-app playback.
- **P3 Platform gate** (Rule 8.1) before any background/Auto/Wear/widget work.
- **P4 Streaming spike** (Rule 8.2) before any spclient/Connect/codec investment.

## 10. Workflow

Playbook by task type (pstack): Investigation (read-only, cite `file:line`, no edits) · Bug fix (reproduce → root cause → fix → re-run repro) · Feature (design from the caller's side, then implement, then verify on the real interface) · Refactoring (characterization test first, behaviour pinned, then restructure) · Perf (baseline trace first; "feels faster" is not data).

- State the finish condition before starting unattended or multi-step work: a concrete check an evaluator can run ("login survives app restart with tokens from disk"), not a duration.
- Parallel writers never share a checkout or a file. Separate worktrees per writer; one owner per file in a fan-out.
- Blast radius before editing a shared API: grep every caller, including siblings in `ui`/`android`/`xtask` and tests. A change with unknown callers is not scoped.
- Long runs keep a decision log (decision, reason, evidence, result) so the next session resumes instead of redoing.
- Reversible work proceeds without asking. Pause only for irreversible actions: force-push, deleting user/account data, anything that spends the user's Spotify account standing (Rule 8.2).
- "No" is a valid review outcome. If a feature does not earn its place against Rules 1–9, say so; do not add scope to look productive (candour over sycophancy).
- **Findings become rules.** `RULES.md` holds the `R-*` rules distilled from every review finding (any `$babysit` stage: self-review, CodeRabbit, cubic, human). When a finding is fixed, add or extend its rule in the same change; when it does not warrant one, close it with a one-line reason. Read the affected `R-*` sections before touching a subsystem and cite the IDs in PR replies.

## 11. Code and prose style

- Comments explain why, invariants, and external constraints — never what the next line does. A comment that restates code is deleted. Constraint comments worth keeping become a type, test, or lint instead (encode lessons in structure, not prose).
- No slop prose in code, docs, commits, or replies: short declarative sentences, no filler, no invented APIs, no URLs you did not open. Docs state current behaviour with `file:line` evidence; aspirational behaviour is labelled as roadmap.
- Names say what things are. No `handle_data`, `process`, `util`, `misc`, `new_impl`. A name that needs a comment to be understood is the wrong name.
- Error handling: propagate with context (`SpotifyError`/`NetError`/`StoreError` chains), never swallow with `let _ =` on anything user-visible, never `unwrap()` outside tests and proven invariants.
- Formatting/lint are gates, not style debates: `cargo fmt --check` and clippy `-D warnings` via `cargo xtask verify`. Fix the code, do not add `#[allow(...)]` without a comment stating why the lint is wrong here.

## 12. Done checklist

A change is done only when all true:

- [ ] Finish condition from kickoff is met and was actually run (Rule 4 table for its category)
- [ ] `cargo xtask verify` green (fmt, clippy `-D warnings`, tests, purity audit); timeouts respected, no parallel benchmark runs
- [ ] Zero new dead code, dead flags, or unwired paths (Rule 2); legacy deleted in the same wave
- [ ] No demo data presented as real; no playback/login/distribution claim the evidence does not support (Rules 1, 5, 8)
- [ ] Callers/blast radius checked; independent review done if auth/parser/playback/concurrency or >150 LOC (Rule 4)
- [ ] Secrets untouched: no tokens, accounts, or real personal data in diff, fixtures, or screenshots
- [ ] Report names the principles/rules that shaped key decisions, with measured/inferred/guess labels on claims

If any box is false, the change is not done — report it as blocked with the exact missing evidence instead of shipping it.
