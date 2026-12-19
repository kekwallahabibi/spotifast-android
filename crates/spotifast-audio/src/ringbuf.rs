//! Lock-free, allocation-free, power-of-two single-producer single-consumer
//! (SPSC) ring buffer for interleaved `f32` audio samples.
//!
//! Uses `UnsafeCell<Box<[f32]>>` with `Acquire`/`Release` atomics on
//! cache-line-aligned head/tail cursors. Zero mutexes and zero allocations on
//! `push_slice` / `pop_slice`.

use std::cell::UnsafeCell;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

#[repr(align(64))]
struct CachePadded<T>(T);

/// Shared storage backing an [`SpscProducer`] / [`SpscConsumer`] pair.
pub struct SpscRingBuffer {
    buf: UnsafeCell<Box<[f32]>>,
    mask: usize,
    capacity: usize,
    write_pos: CachePadded<AtomicUsize>,
    read_pos: CachePadded<AtomicUsize>,
    /// Non-blocking guard used only by `pop_slice_shared` so `&AudioEngine`
    /// can safely serve the real-time audio callback without a mutex.
    consumer_busy: CachePadded<AtomicBool>,
}

// Safety: SPSC protocol guarantees that the producer exclusively writes to slots
// in `[write_pos, read_pos + capacity)` and the consumer exclusively reads from
// slots in `[read_pos, write_pos)`. `Acquire`/`Release` ordering on `write_pos`
// and `read_pos` synchronizes sample visibility between the two threads.
// Concurrent shared reads via `pop_slice_shared` are excluded by `consumer_busy`.
unsafe impl Send for SpscRingBuffer {}
unsafe impl Sync for SpscRingBuffer {}

impl SpscRingBuffer {
    /// Creates a new ring buffer rounded up to a power-of-two capacity.
    /// Minimum capacity is 2 samples.
    pub fn new(capacity_samples: usize) -> Self {
        let capacity = capacity_samples.max(2).next_power_of_two();
        let buf = vec![0.0f32; capacity].into_boxed_slice();
        Self {
            buf: UnsafeCell::new(buf),
            mask: capacity - 1,
            capacity,
            write_pos: CachePadded(AtomicUsize::new(0)),
            read_pos: CachePadded(AtomicUsize::new(0)),
            consumer_busy: CachePadded(AtomicBool::new(false)),
        }
    }

    /// Total capacity in `f32` samples (always a power of two).
    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Approximate number of readable samples currently buffered.
    #[inline]
    pub fn len(&self) -> usize {
        let w = self.write_pos.0.load(Ordering::Acquire);
        let r = self.read_pos.0.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    /// Returns `true` if no samples are currently buffered.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drops all buffered samples by advancing the read cursor to `write_pos`.
    /// Must only be called when no concurrent consumer is reading (or via
    /// [`SpscConsumer::clear`]).
    #[inline]
    fn clear_internal(&self) {
        let w = self.write_pos.0.load(Ordering::Acquire);
        self.read_pos.0.store(w, Ordering::Release);
    }

    #[inline]
    fn push_slice_internal(&self, src: &[f32]) -> usize {
        if src.is_empty() {
            return 0;
        }
        let w = self.write_pos.0.load(Ordering::Relaxed);
        let r = self.read_pos.0.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let avail = self.capacity.saturating_sub(used);
        let count = src.len().min(avail);
        if count == 0 {
            return 0;
        }

        let start = w & self.mask;
        let first = count.min(self.capacity - start);
        let second = count - first;

        // Safety: slots in `[w, w + count)` are not readable by the consumer
        // until we publish `write_pos` with `Release` ordering below.
        unsafe {
            let base = (*self.buf.get()).as_mut_ptr();
            ptr::copy_nonoverlapping(src.as_ptr(), base.add(start), first);
            if second > 0 {
                ptr::copy_nonoverlapping(src.as_ptr().add(first), base, second);
            }
        }

        self.write_pos
            .0
            .store(w.wrapping_add(count), Ordering::Release);
        count
    }

    #[inline]
    fn pop_slice_internal(&self, dst: &mut [f32]) -> usize {
        if dst.is_empty() {
            return 0;
        }
        let r = self.read_pos.0.load(Ordering::Relaxed);
        let w = self.write_pos.0.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        let count = dst.len().min(avail);
        if count == 0 {
            return 0;
        }

        let start = r & self.mask;
        let first = count.min(self.capacity - start);
        let second = count - first;

        // Safety: slots in `[r, r + count)` were published by the producer with
        // `Release` ordering and will not be overwritten until we publish
        // `read_pos` with `Release` ordering below.
        unsafe {
            let base = (*self.buf.get()).as_ptr();
            ptr::copy_nonoverlapping(base.add(start), dst.as_mut_ptr(), first);
            if second > 0 {
                ptr::copy_nonoverlapping(base, dst.as_mut_ptr().add(first), second);
            }
        }

        self.read_pos
            .0
            .store(r.wrapping_add(count), Ordering::Release);
        count
    }
}

/// Producer endpoint of an SPSC ring buffer.
pub struct SpscProducer {
    inner: Arc<SpscRingBuffer>,
}

/// Consumer endpoint of an SPSC ring buffer.
pub struct SpscConsumer {
    inner: Arc<SpscRingBuffer>,
}

// Safety: `SpscProducer` and `SpscConsumer` each represent one unique side of
// the SPSC channel and hold an `Arc<SpscRingBuffer>` (which is `Send + Sync`).
unsafe impl Send for SpscProducer {}
unsafe impl Send for SpscConsumer {}
unsafe impl Sync for SpscConsumer {}

/// Creates a lock-free SPSC ring buffer pair with capacity rounded up to the
/// next power of two (minimum 2 samples).
pub fn spsc_channel(capacity_samples: usize) -> (SpscProducer, SpscConsumer) {
    let inner = Arc::new(SpscRingBuffer::new(capacity_samples));
    (
        SpscProducer {
            inner: Arc::clone(&inner),
        },
        SpscConsumer { inner },
    )
}

impl SpscProducer {
    /// Pushes as many samples from `src` as fit without blocking.
    /// Returns the number of samples written. Zero allocations, lock-free.
    #[inline]
    pub fn push_slice(&mut self, src: &[f32]) -> usize {
        self.inner.push_slice_internal(src)
    }

    /// Pushes a single sample, returning `false` if the ring buffer is full.
    #[inline]
    pub fn push(&mut self, sample: f32) -> bool {
        self.push_slice(&[sample]) == 1
    }

    /// Number of free sample slots available for writing.
    #[inline]
    pub fn available_write(&self) -> usize {
        let w = self.inner.write_pos.0.load(Ordering::Relaxed);
        let r = self.inner.read_pos.0.load(Ordering::Acquire);
        self.inner.capacity.saturating_sub(w.wrapping_sub(r))
    }

    /// Total capacity in samples.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// Current buffered sample count.
    #[inline]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns `true` if the buffer currently holds no samples.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl SpscConsumer {
    /// Pops up to `dst.len()` samples into `dst` without blocking.
    /// Returns the number of samples read. Zero allocations, lock-free.
    #[inline]
    pub fn pop_slice(&mut self, dst: &mut [f32]) -> usize {
        self.inner.pop_slice_internal(dst)
    }

    /// Non-blocking shared-reference pop for real-time callbacks sharing an
    /// `Arc<AudioEngine>`. Uses a single `AtomicBool` swap guard instead of a
    /// mutex: if re-entered concurrently it returns `0` immediately without
    /// blocking or allocating.
    #[inline]
    pub fn pop_slice_shared(&self, dst: &mut [f32]) -> usize {
        if self
            .inner
            .consumer_busy
            .0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return 0;
        }
        let read = self.inner.pop_slice_internal(dst);
        self.inner.consumer_busy.0.store(false, Ordering::Release);
        read
    }

    /// Pops a single sample, returning `None` if the ring buffer is empty.
    #[inline]
    pub fn pop(&mut self) -> Option<f32> {
        let mut s = 0.0f32;
        if self.pop_slice(std::slice::from_mut(&mut s)) == 1 {
            Some(s)
        } else {
            None
        }
    }

    /// Clears all currently buffered samples.
    #[inline]
    pub fn clear(&mut self) {
        self.inner.clear_internal();
    }

    /// Non-blocking shared clear (best-effort if RT callback is not active).
    #[inline]
    pub fn clear_shared(&self) {
        if self
            .inner
            .consumer_busy
            .0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            self.inner.clear_internal();
            self.inner.consumer_busy.0.store(false, Ordering::Release);
        }
    }

    /// Number of samples currently available to read.
    #[inline]
    pub fn available_read(&self) -> usize {
        let w = self.inner.write_pos.0.load(Ordering::Acquire);
        let r = self.inner.read_pos.0.load(Ordering::Relaxed);
        w.wrapping_sub(r)
    }

    /// Total capacity in samples.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// Current buffered sample count.
    #[inline]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns `true` if the buffer currently holds no samples.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn power_of_two_and_wraparound() {
        let (mut tx, mut rx) = spsc_channel(6);
        assert_eq!(tx.capacity(), 8);
        assert_eq!(tx.push_slice(&[1.0, 2.0, 3.0, 4.0, 5.0]), 5);
        assert_eq!(rx.available_read(), 5);
        let mut out = [0.0f32; 3];
        assert_eq!(rx.pop_slice(&mut out), 3);
        assert_eq!(out, [1.0, 2.0, 3.0]);
        // Push wrapping around the end of the ring.
        assert_eq!(tx.push_slice(&[6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0]), 6);
        let mut rest = [0.0f32; 8];
        assert_eq!(rx.pop_slice(&mut rest), 8);
        assert_eq!(rest, [4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0]);
        assert!(rx.is_empty());
    }

    #[test]
    fn multithreaded_spsc_integrity() {
        let total = 200_000usize;
        let (mut tx, mut rx) = spsc_channel(1024);
        let producer = thread::spawn(move || {
            let mut written = 0usize;
            let mut chunk = [0.0f32; 137];
            while written < total {
                let n = chunk.len().min(total - written);
                for (i, slot) in chunk[..n].iter_mut().enumerate() {
                    *slot = (written + i) as f32;
                }
                let pushed = tx.push_slice(&chunk[..n]);
                written += pushed;
                if pushed == 0 {
                    thread::yield_now();
                }
            }
        });

        let mut read = 0usize;
        let mut chunk = [0.0f32; 97];
        while read < total {
            let n = rx.pop_slice(&mut chunk);
            for (i, &val) in chunk[..n].iter().enumerate() {
                assert_eq!(val, (read + i) as f32);
            }
            read += n;
            if n == 0 {
                thread::yield_now();
            }
        }
        producer.join().unwrap();
    }

    #[test]
    fn shared_pop_and_clear() {
        let (mut tx, rx) = spsc_channel(16);
        assert_eq!(tx.push_slice(&[0.5, -0.5, 0.25]), 3);
        let mut out = [0.0f32; 2];
        assert_eq!(rx.pop_slice_shared(&mut out), 2);
        assert_eq!(out, [0.5, -0.5]);
        rx.clear_shared();
        assert!(rx.is_empty());
    }
}
