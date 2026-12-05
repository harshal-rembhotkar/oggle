//! Lock-free single-producer single-consumer (SPSC) ring buffer for real-time audio.
//!
//! Preallocates a power-of-two array of `T` slots at construction. All runtime operations
//! (`push`, `pop`, `push_slice`, `pop_slice`, `try_push_with`, `try_pop_with`) are
//! lock-free, wait-free, and perform zero heap allocations.
//!
//! Memory ordering: producer owns `write` and reads `read` with `Acquire`, publishing new
//! items with `write.store(..., Release)`. Consumer owns `read` and reads `write` with
//! `Acquire`, freeing slots with `read.store(..., Release)`.

use std::cell::UnsafeCell;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::audio::MAX_OPUS_PACKET;

/// Maximum payload in a fixed-size [`PacketSlot`] (large enough for any Opus frame
/// plus wire framing header).
pub const MAX_SLOT_BYTES: usize = MAX_OPUS_PACKET + 32;

/// Flags attached to a streamed packet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PacketFlags(pub u8);

impl PacketFlags {
    /// End-of-stream marker.
    pub const EOS: u8 = 0x01;
    /// Packet is a DTX / comfort-noise frame.
    pub const DTX: u8 = 0x02;
    /// Packet carries in-band FEC.
    pub const FEC: u8 = 0x04;

    /// End-of-stream flag is set.
    pub const fn eos(self) -> bool {
        self.0 & Self::EOS != 0
    }
    /// DTX flag is set.
    pub const fn dtx(self) -> bool {
        self.0 & Self::DTX != 0
    }
    /// FEC flag is set.
    pub const fn fec(self) -> bool {
        self.0 & Self::FEC != 0
    }
}

/// Fixed-size slot for passing encoded packets through an SPSC ring without allocating.
#[derive(Clone, Debug)]
pub struct PacketSlot {
    /// Packet sequence number.
    pub seq: u32,
    /// Timestamp in 48 kHz ticks.
    pub timestamp_48k: u64,
    /// Arrival/capture time in microseconds (optional; 0 if unset).
    pub time_us: u64,
    /// Packet flags.
    pub flags: PacketFlags,
    /// Valid byte count in `data`.
    pub len: u16,
    /// Fixed payload storage.
    pub data: [u8; MAX_SLOT_BYTES],
}

impl Default for PacketSlot {
    fn default() -> Self {
        Self {
            seq: 0,
            timestamp_48k: 0,
            time_us: 0,
            flags: PacketFlags::default(),
            len: 0,
            data: [0u8; MAX_SLOT_BYTES],
        }
    }
}

impl PacketSlot {
    /// Valid payload slice (clamped to [`MAX_SLOT_BYTES`] even if `len` was modified manually).
    #[inline]
    pub fn payload(&self) -> &[u8] {
        &self.data[..usize::from(self.len).min(MAX_SLOT_BYTES)]
    }

    /// Writes `bytes` into the slot; returns `false` if `bytes.len() > MAX_SLOT_BYTES`.
    #[inline]
    pub fn set_payload(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() > MAX_SLOT_BYTES {
            return false;
        }
        self.data[..bytes.len()].copy_from_slice(bytes);
        self.len = bytes.len() as u16;
        true
    }
}

/// Cache-line padded atomic index to avoid false sharing between producer and consumer cores.
#[repr(align(64))]
struct CachePadded(AtomicUsize);

struct Shared<T> {
    buf: Box<[UnsafeCell<T>]>,
    mask: usize,
    write: CachePadded,
    read: CachePadded,
}

// SAFETY: `Shared<T>` upholds SPSC exclusivity: only the single `Producer` mutates slots in
// `[write, read + cap)` and advances `write` with `Release`; only the single `Consumer`
// accesses slots in `[read, write)` and advances `read` with `Release`. `T: Send` ensures
// values can safely move across threads.
unsafe impl<T: Send> Sync for Shared<T> {}
// SAFETY: same as `Sync`; `Shared<T>` owns `T` values safely movable across threads.
unsafe impl<T: Send> Send for Shared<T> {}

/// Creates a lock-free SPSC ring buffer with capacity rounded up to a power of two
/// (at least 2). Every slot is pre-initialized via `T::default()`.
pub fn spsc_ring<T: Default>(min_capacity: usize) -> (Producer<T>, Consumer<T>) {
    let cap = min_capacity
        .max(2)
        .checked_next_power_of_two()
        .expect("spsc_ring capacity overflow");
    let mut vec = Vec::with_capacity(cap);
    for _ in 0..cap {
        vec.push(UnsafeCell::new(T::default()));
    }
    let shared = Arc::new(Shared {
        buf: vec.into_boxed_slice(),
        mask: cap - 1,
        write: CachePadded(AtomicUsize::new(0)),
        read: CachePadded(AtomicUsize::new(0)),
    });
    (
        Producer {
            shared: Arc::clone(&shared),
        },
        Consumer { shared },
    )
}

/// Producer half of an SPSC ring buffer.
pub struct Producer<T> {
    shared: Arc<Shared<T>>,
}

/// Consumer half of an SPSC ring buffer.
pub struct Consumer<T> {
    shared: Arc<Shared<T>>,
}

impl<T> fmt::Debug for Producer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Producer")
            .field("capacity", &self.capacity())
            .field("len", &self.len())
            .finish()
    }
}

impl<T> fmt::Debug for Consumer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Consumer")
            .field("capacity", &self.capacity())
            .field("len", &self.len())
            .finish()
    }
}

impl<T> Producer<T> {
    /// Total slot capacity (always a power of two).
    #[inline]
    pub fn capacity(&self) -> usize {
        self.shared.mask + 1
    }

    /// Approximate number of occupied slots.
    #[inline]
    pub fn len(&self) -> usize {
        let w = self.shared.write.0.load(Ordering::Relaxed);
        let r = self.shared.read.0.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    /// Returns `true` if no slots are occupied.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of free slots available to write.
    #[inline]
    pub fn free(&self) -> usize {
        self.capacity() - self.len()
    }

    /// Returns `true` if the consumer half has been dropped.
    #[inline]
    pub fn is_disconnected(&self) -> bool {
        Arc::strong_count(&self.shared) == 1
    }

    /// Writes into the next free slot in-place via `f`, avoiding stack copies for large
    /// types like [`PacketSlot`]. Returns `false` if the ring is full.
    #[inline]
    pub fn try_push_with<F: FnOnce(&mut T)>(&mut self, f: F) -> bool {
        let w = self.shared.write.0.load(Ordering::Relaxed);
        let r = self.shared.read.0.load(Ordering::Acquire);
        let cap = self.capacity();
        if w.wrapping_sub(r) >= cap {
            return false;
        }
        let idx = w & self.shared.mask;
        // SAFETY: `w - r < cap`, so the consumer cannot access slot `idx` until we store
        // `w + 1` with `Release`. Only this `Producer` writes to `idx`.
        let slot = unsafe { &mut *self.shared.buf[idx].get() };
        f(slot);
        self.shared
            .write
            .0
            .store(w.wrapping_add(1), Ordering::Release);
        true
    }

    /// Pushes one value. Returns `Err(val)` if full.
    #[inline]
    pub fn push(&mut self, val: T) -> Result<(), T> {
        let w = self.shared.write.0.load(Ordering::Relaxed);
        let r = self.shared.read.0.load(Ordering::Acquire);
        if w.wrapping_sub(r) >= self.capacity() {
            return Err(val);
        }
        let idx = w & self.shared.mask;
        // SAFETY: `w - r < cap`, so the consumer cannot access slot `idx` until we store
        // `w + 1` with `Release`. Only this `Producer` writes to `idx`.
        unsafe {
            *self.shared.buf[idx].get() = val;
        }
        self.shared
            .write
            .0
            .store(w.wrapping_add(1), Ordering::Release);
        Ok(())
    }
}

impl<T: Copy> Producer<T> {
    /// Copies as many elements from `src` as fit; returns the count pushed.
    pub fn push_slice(&mut self, src: &[T]) -> usize {
        let w = self.shared.write.0.load(Ordering::Relaxed);
        let r = self.shared.read.0.load(Ordering::Acquire);
        let cap = self.capacity();
        let avail = cap - w.wrapping_sub(r);
        let n = src.len().min(avail);
        if n == 0 {
            return 0;
        }
        let mask = self.shared.mask;
        for (i, &val) in src[..n].iter().enumerate() {
            let idx = w.wrapping_add(i) & mask;
            // SAFETY: all `n` slots `[w, w + n)` are free and exclusively owned by this
            // producer until the `Release` store below.
            unsafe {
                *self.shared.buf[idx].get() = val;
            }
        }
        self.shared
            .write
            .0
            .store(w.wrapping_add(n), Ordering::Release);
        n
    }
}

impl<T> Consumer<T> {
    /// Total slot capacity.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.shared.mask + 1
    }

    /// Number of occupied slots ready to read.
    #[inline]
    pub fn len(&self) -> usize {
        let w = self.shared.write.0.load(Ordering::Acquire);
        let r = self.shared.read.0.load(Ordering::Relaxed);
        w.wrapping_sub(r)
    }

    /// Returns `true` if the ring is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` if the producer half has been dropped.
    #[inline]
    pub fn is_disconnected(&self) -> bool {
        Arc::strong_count(&self.shared) == 1
    }

    /// Borrows the next ready slot in-place via `f`, advancing `read` only if `f` returns
    /// `Ok`. If `f` returns `Err(e)`, the slot remains unconsumed in the ring.
    #[inline]
    pub fn try_pop_if<R, E, F: FnOnce(&T) -> Result<R, E>>(
        &mut self,
        f: F,
    ) -> Result<Option<R>, E> {
        let r = self.shared.read.0.load(Ordering::Relaxed);
        let w = self.shared.write.0.load(Ordering::Acquire);
        if w == r {
            return Ok(None);
        }
        let idx = r & self.shared.mask;
        // SAFETY: `w != r` with `Acquire` guarantees the producer finished writing slot
        // `idx` and will not touch it again until our `Release` store below.
        let slot = unsafe { &*self.shared.buf[idx].get() };
        let res = f(slot)?;
        self.shared
            .read
            .0
            .store(r.wrapping_add(1), Ordering::Release);
        Ok(Some(res))
    }

    /// Borrows the next ready slot in-place via `f`, then advances `read`.
    /// Returns `None` if empty.
    #[inline]
    pub fn try_pop_with<R, F: FnOnce(&T) -> R>(&mut self, f: F) -> Option<R> {
        match self.try_pop_if(|slot| Ok::<R, std::convert::Infallible>(f(slot))) {
            Ok(v) => v,
            Err(never) => match never {},
        }
    }

    /// Pops one value by copying/swapping. For large types prefer [`try_pop_with`](Self::try_pop_with).
    #[inline]
    pub fn pop(&mut self) -> Option<T>
    where
        T: Copy,
    {
        self.try_pop_with(|slot| *slot)
    }
}

impl<T: Copy> Consumer<T> {
    /// Copies up to `dst.len()` ready elements into `dst`; returns the count popped.
    pub fn pop_slice(&mut self, dst: &mut [T]) -> usize {
        let r = self.shared.read.0.load(Ordering::Relaxed);
        let w = self.shared.write.0.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        let n = dst.len().min(avail);
        if n == 0 {
            return 0;
        }
        let mask = self.shared.mask;
        for (i, out) in dst[..n].iter_mut().enumerate() {
            let idx = r.wrapping_add(i) & mask;
            // SAFETY: all `n` slots `[r, r + n)` were published by the producer before the
            // `Acquire` load of `w` and are exclusively readable by this consumer.
            *out = unsafe { *self.shared.buf[idx].get() };
        }
        self.shared
            .read
            .0
            .store(r.wrapping_add(n), Ordering::Release);
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_push_pop_and_wraparound() {
        let (mut tx, mut rx) = spsc_ring::<i16>(4);
        assert_eq!(tx.capacity(), 4);
        assert!(rx.is_empty());

        for round in 0..10i16 {
            let base = round * 10;
            assert_eq!(tx.push_slice(&[base, base + 1, base + 2]), 3);
            assert_eq!(tx.free(), 1);
            assert_eq!(tx.push_slice(&[base + 3, base + 4]), 1); // full after 1
            assert_eq!(tx.push(99), Err(99));

            let mut out = [0i16; 2];
            assert_eq!(rx.pop_slice(&mut out), 2);
            assert_eq!(out, [base, base + 1]);
            assert_eq!(rx.pop_slice(&mut out), 2);
            assert_eq!(out, [base + 2, base + 3]);
            assert_eq!(rx.pop(), None);
        }
    }

    #[test]
    fn packet_slot_in_place() {
        let (mut tx, mut rx) = spsc_ring::<PacketSlot>(4);
        assert!(tx.try_push_with(|s| {
            s.seq = 42;
            s.timestamp_48k = 960 * 42;
            assert!(s.set_payload(b"hello-opus"));
        }));
        let got = rx.try_pop_with(|s| (s.seq, s.timestamp_48k, s.payload().to_vec()));
        assert_eq!(got, Some((42, 960 * 42, b"hello-opus".to_vec())));
    }

    #[test]
    fn multithreaded_spsc_integrity() {
        const COUNT: usize = 200_000;
        let (mut tx, mut rx) = spsc_ring::<u32>(256);
        let prod = std::thread::spawn(move || {
            let mut sent = 0usize;
            let mut batch = [0u32; 37];
            while sent < COUNT {
                let n = (COUNT - sent).min(batch.len());
                for (i, v) in batch[..n].iter_mut().enumerate() {
                    *v = (sent + i) as u32;
                }
                let pushed = tx.push_slice(&batch[..n]);
                if pushed == 0 {
                    std::thread::yield_now();
                } else {
                    sent += pushed;
                }
            }
        });

        let mut received = 0usize;
        let mut batch = [0u32; 53];
        while received < COUNT {
            let popped = rx.pop_slice(&mut batch);
            if popped == 0 {
                std::thread::yield_now();
                continue;
            }
            for &v in &batch[..popped] {
                assert_eq!(v, received as u32);
                received += 1;
            }
        }
        prod.join().unwrap();
        assert!(rx.is_disconnected());
    }

    #[test]
    fn try_pop_if_preserves_slot_on_err() {
        let (mut tx, mut rx) = spsc_ring::<u32>(4);
        tx.push(77).unwrap();
        let err = rx.try_pop_if(|&v| -> Result<u32, u32> { Err(v) });
        assert_eq!(err, Err(77));
        assert_eq!(rx.len(), 1);
        assert_eq!(rx.pop(), Some(77));
    }

    #[test]
    fn packet_slot_payload_clamps_invalid_len() {
        let slot = PacketSlot {
            len: u16::MAX,
            ..PacketSlot::default()
        };
        assert_eq!(slot.payload().len(), MAX_SLOT_BYTES);
    }

    #[test]
    #[should_panic(expected = "capacity overflow")]
    fn huge_capacity_panics_instead_of_wrapping() {
        let _ = spsc_ring::<u8>(usize::MAX);
    }
}
