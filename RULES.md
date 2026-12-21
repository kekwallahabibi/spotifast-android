# Spotifast rule book

Every issue raised at any stage of `$babysit` (self-review, CodeRabbit, cubic, human review) becomes an `R-*` rule here so it cannot silently recur. A finding that does not warrant a rule is closed with a one-line reason instead ("not applicable: ..."). Rules are grouped by area; cite the ID in code comments, PR replies and commit messages.

The rules below were seeded from PR #1 (Roadmap P0 login plumbing) across its review rounds (self-review, cubic, CodeRabbit).

## Auth and secrets

- **R-AUTH-1 Byte-for-byte redirect validation.** Compare the base redirect URI (fragment ignored) exactly; never trim, lowercase or otherwise normalize it. A lookalike (`spotifast://callbackevil`, surrounding whitespace) is a mismatch.
- **R-AUTH-2 Validate `state` before honoring `error`.** A spoofed error callback must not be able to burn a pending login or impersonate the real OAuth error.
- **R-AUTH-3 Consume PKCE exactly once, atomically.** Validate the callback URI and `state` against the *newest* pending attempt (the persisted record wins over a stale local copy) before claiming it; claim with an atomic rename and consume it even when decoding fails, so a replay can never redeem it twice and an older callback cannot burn a newer login.
- **R-AUTH-4 `invalid_grant` is terminal.** Wipe the grant (tokens, profile, username, AP session, account-scoped cache, persisted files) and return the error once. Never retry it and never loop.
- **R-AUTH-5 Serialize token refresh.** Concurrent callers must not rotate or erase each other's tokens; one refresh at a time behind a dedicated lock, re-reading state after acquiring it.
- **R-AUTH-6 One authoritative login predicate.** `is_logged_in()` (derived from held tokens) is the source of truth. A boolean mirror may exist for UI, but no consumer may branch on it for security or data decisions.
- **R-AUTH-7 Account-scoped data dies with the account.** Logout and invalid-grant cleanup clear the tiered cache, profile, username, country code and any device/session state; cached responses of account A must never be served to account B. The cache retires its key namespace on clear, so a failed unlink still cannot resurrect old entries.
- **R-AUTH-8 A cache never fails a login.** A corrupt cached profile is discarded, not propagated as a restore error; tokens and cached metadata must not end up in contradictory states.
- **R-AUTH-9 Compare before committing a shared grant.** Several activity instances share the persisted tokens: before writing a refresh result, committing a login exchange, or destroying a grant, re-check that memory and disk still hold the grant you started from; otherwise discard the result.
- **R-AUTH-10 Identity follows the grant.** A new grant clears the previous profile, username, device session and cache; a cached profile is never paired with a different account's token. Retiring the old profile is part of the grant transition: if it fails, the transition fails.
- **R-AUTH-11 No detached work outlives the session.** Web API refreshes run blocking on the caller's path; a spawned thread holding an old token and the shared cache is forbidden.
- **R-AUTH-12 Disk is the shared truth between instances.** Every instance re-reads the persisted grant (and cache namespace) on resume; a retired sign-out marker is superseded only by a newer grant.
- **R-AUTH-13 A newer in-memory grant survives reconciliation.** When persisting a login or refresh result fails, the in-memory grant is marked unpersisted and reconciliation must not replace it with the older disk grant.
- **R-AUTH-14 A bearer and its validation grant are one snapshot.** Bind the API client, its cache namespace and the grant compared after the response to the same token snapshot. Never re-read the current grant after the request and compare it to itself.
- **R-AUTH-15 A completed sign-out is never reversed.** Token-refresh and profile-recovery commits take the same session lock as logout's account clear; a commit that finds the grant gone (memory or disk) discards its result instead of saving or installing it.
- **R-AUTH-16 Retire a browser attempt once, by identity.** `BrowserOpenFailed` carries the attempt's authorize URL and acts only on the attempt it names while the UI is waiting or showing an error; a failure of a superseded attempt is ignored, and an adopted session is never overwritten by one. A retry or an accepted deep link retires the previous attempt and drops its queued or buffered browser launches. A resume without a session only shows a retryable error: it keeps the pending PKCE record because the consent page may still be open, and a matching launch failure retires it later.
- **R-SEC-1 One-shot secrets never survive a failed claim.** If a claimed credential cannot be deleted, wipe its contents and report the exact path. Never rename it back (that can clobber a newer credential) and never leave the secret at an untracked temp location.
- **R-SEC-2 Secrets are written atomically and privately.** `create_new(true)` temp file, mode `0o600` enforced after creation, `fsync` the file, rename, then `fsync` the directory so the rename itself is durable. A post-rename durability failure is reported but never hides the committed grant: callers keep the new state in memory.
- **R-SEC-3 Redact secrets in `Debug`.** Every type carrying a token, verifier or code implements `Debug` by hand with `[REDACTED]`.
- **R-SEC-4 Never log redirect URIs or token payloads.** They carry codes, states and credentials; log only a classification ("received spotifast://callback intent").
- **R-SEC-5 A sign-out is a durable decision.** When credential deletion fails, record it on disk and refuse to restore the grant on the next start or resume; clear the record only after successful cleanup or a new grant.

## Storage

- **R-STORE-1 Distinguish "absent/corrupt" from "I/O failed".** A missing or undecodable file may fall back to defaults; a permission or disk error must be surfaced, never silently treated as empty.
- **R-STORE-2 Invalidate without holding the hot lock across file I/O.** Prefix invalidation scans the shared directory (another instance's files included) and reads only entry headers outside the state mutex; a failed unlink truncates the entry so it can never be served.

## Networking

- **R-NET-1 A body cap applies to decoded output too.** Enforce the per-request limit while decompressing (and in any other expansion step), not only on the wire bytes; a small compressed bomb must not allocate past it.
- **R-NET-2 Never replay a non-idempotent request.** Retry a failed pooled connection only for idempotent methods: a POST may already have been processed by the server.

## UI

- **R-UI-1 Never render raw callback or error-response text.** Map OAuth errors and HTTP error bodies to fixed messages; `error_description` and token responses can carry attacker-chosen content. Typed Spotify content (track titles, playlist names) parsed into model fields is legitimate UI content.
- **R-UI-2 Persist settings on focus loss, not per keystroke.** An `fsync` per character blocks the event loop.
- **R-UI-3 Demo mode off means no demo anywhere.** Stop demo playback, clear `now_playing`, hide demo lists; the DEMO badge and the content must always agree. Demo and account content never share a list: switch mode by reloading the matching source, never by relabelling the old data.
- **R-UI-4 No blocking network I/O on the event loop** once a worker exists, and never load content the current screen does not display. Until a worker exists, any blocking call on the UI thread must be named and justified in the PR.
- **R-UI-5 Account state is never contradictory or stuck.** A pending login resolves to logged-in or an error on resume; a restored token is never paired with an auth-error status; a saved grant with an unverified profile is reported as connected-with-warning, not as a failed login. An account error is drawn on every screen (global notice, tappable to Settings), never only in Settings, and an intent that is our scheme but not the registered redirect reports a fixed mismatch error instead of being ignored.
- **R-UI-6 Guard actions, not just redraws.** A mode change must also block already-laid-out tap actions (for example demo playback after demo mode is disabled), not only the next frame's rendering.
- **R-UI-7 Handle a result's error before filtering its content.** A session-expired error is reported even when the result belongs to a screen or query the user already left, and every reported error marks the frame dirty.
- **R-UI-8 Restoring a screen reloads its data.** Back navigation goes through the same data request as forward navigation; shared detail slots (album, artist, playlist) must never render another screen's response.

## Android

- **R-AND-1 `launchMode="standard"` requires resume resync.** A callback intent starts a new activity instance; the instance underneath must re-read the persisted session on resume instead of showing stale pre-login state, and the disk grant wins over its in-memory copy. `singleTask`/`singleTop` is not an option under `hasCode="false"`: AOSP `Activity.onNewIntent()` is empty and `NativeActivity` never calls `setIntent()`, so `getIntent()` keeps the launcher intent and the callback is lost. Cross-instance OAuth state (the pending PKCE record) is persisted, and the disk record is the newest attempt.
- **R-AND-2 A failed logout is not undone by resume.** When credential deletion fails, suppress automatic session restore until a new login starts.
- **R-AND-3 Transfer FFI state ownership with Box::into_raw.** Transfer an owned heap struct into an FFI user pointer via Box::into_raw only after all &mut setup writes complete; pair it with a single teardown that nulls the FFI slot first and reclaims ownership once via Box::from_raw.
- **R-AND-4 Never release a looper you did not acquire.** `ALooper_prepare` returns the calling thread's looper, owned by its thread-locals; `ALooper_release` only balances a prior `ALooper_acquire`. An extra release aborts at thread exit with `decStrong() called too many times`.
- **R-AND-5 Window destruction keeps the EGL context, GL objects and textures; a rebuild reseeds them.** `WindowDestroyed` destroys only the EGL surface and releases the one `ANativeWindow` reference; program, VAO, VBO and textures stay resident for `recreate_surface`. After a renderer rebuild or `EGL_CONTEXT_LOST` recovery, re-queue the glyph atlas and drop cached artwork ids (`reseed_all`) so every texture re-uploads. Each `ANativeWindow` reference is acquired and released exactly once, and a duplicate `WindowCreated` moves the surface to the new window.
- **R-AND-6 Window insets are polled in pure JNI, never a Java listener.** Read `WindowInsets` and `DisplayCutout` safe insets on the main thread in `on_create`, `on_resume`, `on_configuration_changed` and retry on window resize/content-rect changes; a null `getRootWindowInsets` before layout is a no-op, and density is re-queried on configuration change. This keeps `android:hasCode="false"` (zero Java/DEX); if a listener ever seems required, stop and record the DEX gate decision instead of adding Java. The IME inset is transient: read `Type.ime()` separately from `systemBars|displayCutout`, gate it on `isVisible(ime)`, and re-query after every IME show/hide (immediate plus delayed retries), on focus gain/loss and content-rect changes, and once per second while the IME was last seen visible (a system-initiated hide may deliver no callback). The UI zeroes its own IME component as soon as it asks to hide the keyboard. On API < 30 there is no `Type.ime()`: the IME height stays inside the system inset and the window-resize path covers it.
- **R-AND-7 Soft-keyboard control runs on the main UI thread with real Android signatures and polls `Type.ime()`.** Never pass an `IBinder` to `InputMethodManager.showSoftInput` (it takes `(Landroid/view/View;I)Z`), never call `InputMethodManager.hideSoftInput` (the method is `hideSoftInputFromWindow(Landroid/os/IBinder;I)Z`; the NDK `ANativeActivity_showSoftInput`/`hideSoftInput` stay allowed as the thread-safe fallback), and never assume `SHOW_FORCED` works on API 33+. Marshal show/hide requests from the event thread to the main thread's `ALooper` via a self-pipe (`ALooper_addFd`), focus the decor view and prefer `WindowInsetsController.show/hide(Type.ime())` on API 30+, keep `android:windowSoftInputMode="adjustResize"` in the manifest, and poll `WindowInsets.Type.ime()` alongside system bars and cutout.
- **R-AND-8 Verify Android Intent constants against `android.jar`, launch on the main thread, and log only stage + exception class.** `Intent.ACTION_VIEW` is `"android.intent.action.VIEW"`, never the Java identifier name `"android.content.Intent.ACTION_VIEW"`. Marshal `startActivity` from the event thread onto the main thread's `ALooper` pipe and always emit `BrowserOpenFailed` on any dispatch/attach/JNI failure. Clear exceptions via `ExceptionOccurred` + `ExceptionClear` before inspecting `Class.getName()`, and never call `ExceptionDescribe` or log the authorize URL/query (R-SEC-4). Attempt lifecycle and failure identity are R-AUTH-16.
- **R-AND-9 Explicit paste only, read on the UI thread.** Ctrl+V (`META_CTRL_*`) and `KEYCODE_PASTE` map to a paste request; `ClipboardManager` is read on the main thread only when that request is handled (never polled, never logged), the text is bounded while it is copied out of the JNI string, and the whole string is inserted atomically through the focused field's own filter. The pasted text type redacts itself in `Debug`. IME `commitText` bursts arrive as `ACTION_MULTIPLE` events whose characters the NDK does not expose (`AKeyEvent` has no unicode accessor): do not guess them from keycodes or substitute clipboard text for them.

## Process

- **R-PROC-1 Findings become rules.** Every issue from any `$babysit` stage is recorded as an `R-*` rule (or closed with a reason) in the same change that fixes it.
- **R-PROC-2 Every security fix ships its regression test.** A fix without a test that fails before and passes after is not done.

## Deferred with reason

Findings that are valid but out of scope, tracked for a later phase.

From PR #1 (P0), still open:

- Fsyncing every ancestor directory created by `create_dir_all`: the app data directory exists before any credential is written; the immediate parent sync covers the rename.
- Failing closed when the cache namespace file cannot be rewritten (read-only cache dir): credential deletion has priority and the in-memory namespace rotates, but if both the namespace write and the L2 unlink fail, the next resume or restart can reload the old namespace and read surviving entries. Requires a doubly failed purge on a read-only cache directory.
- Binding the Client ID to the pending attempt and the grant: a mismatched ID makes the exchange or refresh fail with `invalid_client` (no wrong-account access), and the shared settings file is the P0 configuration model. A per-attempt ID is P1.

From PR #2 (P1) review rounds:

- Per-request grant binding for mutations: the session generation discards a stale result, but a like/playlist write queued for account A can still run with account B's grant in the narrow window between the worker's generation check and the bearer read. Needs token-bound execution, not just a result filter.
- Cancelling active HTTP I/O on worker shutdown: `Drop` joins the worker (R-AUTH-11) and one in-flight request can delay teardown up to the HTTP timeout; interrupting it needs a cancellable transport.
- Saved membership on search/playlist/album/recently-played rows: `/me/tracks/contains` would fill the hearts correctly, at one extra request per list. The current toggle is idempotent (a PUT on an already-saved track is a no-op) and never loses data.
- Cross-instance cache invalidation: another activity's in-memory L1 keeps a page until its TTL expires; propagating it needs a shared on-disk invalidation generation.
- Playlist picker for "add to playlist": the row button currently targets the first playlist; the API call itself is real and reported.
- Proactive scope-upgrade prompt: a grant saved before a scope was added keeps its old scopes (refresh cannot widen them). A 403 now maps to a fixed "sign in again" message instead of prompting at startup.
- Cross-activity profile commit: every activity builds its own `SpotifyClient` with its own session lock (and activities may even run in separate processes), so the in-process lock cannot serialize them; another activity can still replace the shared disk grant between an instance's ownership check and its profile write. A full fix needs an OS file lock or a grant-tagged profile file that restore validates.
