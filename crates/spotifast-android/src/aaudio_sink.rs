//! Low-latency AAudio output sink feeding
//! [`AudioEngine::render_callback_f32`](spotifast_audio::engine::AudioEngine::render_callback_f32)
//! directly from the AAudio data callback.
//!
//! The data callback is realtime-safe: it performs zero allocations, locks
//! no mutexes and does no I/O — it only reinterprets the AAudio buffer as
//! `&mut [f32]` and hands it to the engine. The error callback likewise
//! touches a single atomic flag; the event thread observes it and reopens
//! the stream away from the realtime path.
//!
//! Integration note: `spotifast_ui::SpotifastApp` owns its `AudioEngine`
//! privately with no accessor, so this sink owns a standalone
//! `Arc<AudioEngine>` (constructed by the event thread in `lib.rs` and
//! playable through [`AAudioSink::engine`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use spotifast_audio::engine::AudioEngine;
#[cfg(target_os = "android")]
use spotifast_audio::AudioError;

#[cfg(target_os = "android")]
use spotifast_audio::engine::AudioSink;

#[cfg(target_os = "android")]
use crate::ffi::*;
#[cfg(target_os = "android")]
use std::os::raw::c_void;

/// Shared callback context: the engine (called on the RT thread) plus the
/// disconnect flag (set on the RT thread, consumed on the event thread).
pub struct CallbackCtx {
    engine: Arc<AudioEngine>,
    disconnected: AtomicBool,
}

/// AAudio output stream wrapper. All methods except the callbacks must be
/// called from the (single) event/control thread, never the RT thread.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub struct AAudioSink {
    ctx: Box<CallbackCtx>,
    stream: *mut crate::ffi::AAudioStream,
    api_level: i32,
}

impl AAudioSink {
    /// Creates a closed sink wrapping `engine`, remembering the device API
    /// level so API-28-only setters (`setUsage`/`setContentType`) are only
    /// called when the symbol exists at runtime.
    pub fn new(engine: Arc<AudioEngine>, api_level: i32) -> Self {
        Self {
            ctx: Box::new(CallbackCtx {
                engine,
                disconnected: AtomicBool::new(false),
            }),
            stream: std::ptr::null_mut(),
            api_level,
        }
    }

    /// The wrapped engine (e.g. to start demo-synth playback on it).
    pub fn engine(&self) -> &Arc<AudioEngine> {
        &self.ctx.engine
    }

    /// Whether a stream is currently open.
    pub fn is_open(&self) -> bool {
        !self.stream.is_null()
    }

    /// Non-consuming peek at the disconnect flag set by the error callback.
    pub fn is_disconnected(&self) -> bool {
        self.ctx.disconnected.load(Ordering::Acquire)
    }

    /// Atomically consumes the disconnect flag (event thread).
    pub fn take_disconnected(&self) -> bool {
        self.ctx.disconnected.swap(false, Ordering::AcqRel)
    }
}

#[cfg(target_os = "android")]
impl AAudioSink {
    fn ctx_ptr(&self) -> *mut c_void {
        &*self.ctx as *const CallbackCtx as *mut c_void
    }

    /// Opens (and starts) the low-latency float stream. Tries the engine's
    /// exact sample-rate/channel-count first, then unspecified (device
    /// chosen) if the device rejects the exact format.
    pub fn open(&mut self) -> Result<(), AudioError> {
        if !self.stream.is_null() {
            return Ok(());
        }
        let attempts = [
            (
                self.ctx.engine.sample_rate() as i32,
                self.ctx.engine.channels() as i32,
            ),
            (AAUDIO_UNSPECIFIED, AAUDIO_UNSPECIFIED),
        ];
        let mut last_error = String::from("no attempts");
        for (rate, channels) in attempts {
            match self.open_once(rate, channels) {
                Ok(()) => return Ok(()),
                Err(e) => last_error = e.to_string(),
            }
        }
        Err(AudioError::Sink(format!(
            "AAudio open failed: {last_error}"
        )))
    }

    fn open_once(&mut self, sample_rate: i32, channel_count: i32) -> Result<(), AudioError> {
        // SAFETY: every call below follows the AAudio builder contract;
        // the builder is always deleted and the stream closed on error.
        unsafe {
            let mut builder: *mut AAudioStreamBuilder = std::ptr::null_mut();
            let result = AAudio_createStreamBuilder(&mut builder);
            if result != AAUDIO_OK || builder.is_null() {
                return Err(sink_error(result, "AAudio_createStreamBuilder"));
            }
            AAudioStreamBuilder_setDirection(builder, AAUDIO_DIRECTION_OUTPUT);
            AAudioStreamBuilder_setFormat(builder, AAUDIO_FORMAT_PCM_FLOAT);
            AAudioStreamBuilder_setPerformanceMode(builder, AAUDIO_PERFORMANCE_MODE_LOW_LATENCY);
            AAudioStreamBuilder_setSharingMode(builder, AAUDIO_SHARING_MODE_SHARED);
            AAudioStreamBuilder_setSampleRate(builder, sample_rate);
            AAudioStreamBuilder_setChannelCount(builder, channel_count);
            if self.api_level >= 28 {
                AAudioStreamBuilder_setUsage(builder, AAUDIO_USAGE_MEDIA);
                AAudioStreamBuilder_setContentType(builder, AAUDIO_CONTENT_TYPE_MUSIC);
            }
            AAudioStreamBuilder_setDataCallback(builder, Some(data_callback), self.ctx_ptr());
            AAudioStreamBuilder_setErrorCallback(builder, Some(error_callback), self.ctx_ptr());

            let mut stream: *mut AAudioStream = std::ptr::null_mut();
            let result = AAudioStreamBuilder_openStream(builder, &mut stream);
            AAudioStreamBuilder_delete(builder);
            if result != AAUDIO_OK || stream.is_null() {
                return Err(sink_error(result, "AAudioStreamBuilder_openStream"));
            }
            let result = AAudioStream_requestStart(stream);
            if result != AAUDIO_OK {
                AAudioStream_close(stream);
                return Err(sink_error(result, "AAudioStream_requestStart"));
            }
            self.stream = stream;
            // A fresh stream clears any stale disconnect flag.
            self.ctx.disconnected.store(false, Ordering::Release);
            Ok(())
        }
    }

    /// Stops and closes the stream if open. Event thread only: AAudio
    /// guarantees no callback runs after `AAudioStream_close` returns, so
    /// the callback context stays alive for the sink's whole lifetime.
    pub fn close(&mut self) {
        if self.stream.is_null() {
            return;
        }
        // SAFETY: stream came from open_once and is closed exactly once.
        unsafe {
            AAudioStream_requestStop(self.stream);
            AAudioStream_close(self.stream);
        }
        self.stream = std::ptr::null_mut();
    }

    /// If the error callback flagged a disconnect, closes and reopens the
    /// stream. Returns whether a reopen happened. Event thread only.
    pub fn reopen_if_disconnected(&mut self) -> Result<bool, AudioError> {
        if !self.ctx.disconnected.swap(false, Ordering::AcqRel) {
            return Ok(false);
        }
        self.close();
        self.open()?;
        Ok(true)
    }

    /// Starts a paused stream (`AAudioStream_requestStart`).
    pub fn start_stream(&mut self) -> Result<(), AudioError> {
        if self.stream.is_null() {
            return self.open();
        }
        // SAFETY: stream is open (checked above).
        let result = unsafe { AAudioStream_requestStart(self.stream) };
        if result == AAUDIO_OK {
            Ok(())
        } else {
            // SAFETY: result text lookup is a pure static-string query.
            Err(unsafe { sink_error(result, "AAudioStream_requestStart") })
        }
    }

    /// Pauses playback (`AAudioStream_requestPause`).
    pub fn pause_stream(&mut self) -> Result<(), AudioError> {
        if self.stream.is_null() {
            return Ok(());
        }
        // SAFETY: stream is open (checked above).
        let result = unsafe { AAudioStream_requestPause(self.stream) };
        if result == AAUDIO_OK {
            Ok(())
        } else {
            // SAFETY: result text lookup is a pure static-string query.
            Err(unsafe { sink_error(result, "AAudioStream_requestPause") })
        }
    }
}

// SAFETY: the stream handle is only ever touched on the owning
// event/control thread; the RT callbacks access only the `CallbackCtx`
// (Arc<AudioEngine> + AtomicBool), never the raw stream pointer.
unsafe impl Send for AAudioSink {}

#[cfg(target_os = "android")]
impl Drop for AAudioSink {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(target_os = "android")]
impl AudioSink for AAudioSink {
    fn sample_rate(&self) -> u32 {
        self.ctx.engine.sample_rate()
    }

    fn channels(&self) -> u16 {
        self.ctx.engine.channels()
    }

    fn start(&mut self) -> Result<(), AudioError> {
        self.start_stream()
    }

    fn pause(&mut self) -> Result<(), AudioError> {
        self.pause_stream()
    }

    fn stop(&mut self) -> Result<(), AudioError> {
        self.close();
        Ok(())
    }
}

/// Formats an AAudio result code with its symbolic text (best effort).
#[cfg(target_os = "android")]
unsafe fn sink_error(result: i32, what: &str) -> AudioError {
    let text_ptr = AAudio_convertResultToText(result);
    let text = if text_ptr.is_null() {
        format!("{result}")
    } else {
        // SAFETY: convertResultToText returns a static NUL-terminated string.
        std::ffi::CStr::from_ptr(text_ptr)
            .to_string_lossy()
            .into_owned()
    };
    AudioError::Sink(format!("{what} failed: {text} ({result})"))
}

/// AAudio data callback — realtime thread.
///
/// Zero allocations, zero locks, zero I/O: reinterpret the buffer and let
/// the engine render into it directly.
///
/// # Safety (callback contract)
/// `user_data` is the `CallbackCtx` installed by `open_once`; the sink owns
/// it for the stream's lifetime and AAudio runs no callback after close.
#[cfg(target_os = "android")]
extern "C" fn data_callback(
    _stream: *mut AAudioStream,
    user_data: *mut c_void,
    audio_data: *mut c_void,
    num_frames: i32,
) -> i32 {
    if user_data.is_null() || audio_data.is_null() || num_frames <= 0 {
        return AAUDIO_CALLBACK_RESULT_CONTINUE;
    }
    // SAFETY: see the callback contract above; audio_data is a writable
    // PCM_FLOAT buffer of num_frames * channel_count samples.
    unsafe {
        let ctx = &*(user_data as *const CallbackCtx);
        let channels = ctx.engine.channels().max(1) as usize;
        let count = num_frames as usize * channels;
        let out = std::slice::from_raw_parts_mut(audio_data as *mut f32, count);
        ctx.engine.render_callback_f32(out);
    }
    AAUDIO_CALLBACK_RESULT_CONTINUE
}

/// AAudio error callback — realtime thread. Only sets the disconnect flag;
/// reopening happens on the event thread via `reopen_if_disconnected`.
#[cfg(target_os = "android")]
extern "C" fn error_callback(_stream: *mut AAudioStream, user_data: *mut c_void, _error: i32) {
    if user_data.is_null() {
        return;
    }
    // SAFETY: user_data is our CallbackCtx (see data_callback contract).
    unsafe {
        let ctx = &*(user_data as *const CallbackCtx);
        ctx.disconnected.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sink_wraps_engine_and_starts_closed() {
        let engine = Arc::new(AudioEngine::new());
        let sink = AAudioSink::new(engine, 35);
        assert_eq!(sink.engine().sample_rate(), 48_000);
        assert_eq!(sink.engine().channels(), 2);
        assert!(!sink.is_open());
        assert!(!sink.is_disconnected());
        assert!(!sink.take_disconnected());
    }
}
