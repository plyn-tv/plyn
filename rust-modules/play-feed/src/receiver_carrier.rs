//! High-bitrate eARC carrier staging queue and `KADP_AUDIO_FeedRenderer` substitution guard.
//!
//! Works with `src/kadp_feed.c`: when armed for an HBR session, `KADP_AUDIO_FeedRenderer` calls
//! into [`plx_receiver_feed`] (which delegates to [`SessionCarrier::intercept_feed`]). Disarmed
//! calls never enter Rust (`src/kadp_feed.c` tail-forwards behind one relaxed atomic load).

use super::receiver::{CARRIER_BYTES, FRAME_NS};
pub use plx_playback_contract::feed::HbrArmError;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

/// Bounded carrier burst queue for one active ES renderer (~8.2 s at 32 ms/chunk).
pub(crate) const MAX_CARRIER_CHUNKS: usize = 256;

/// Size of one decoded/parsed silent E-AC-3 carrier burst handed to `KADP_AUDIO_FeedRenderer`
/// on the ES (`data_type == 1`) path on webOS 6 `liblxa` (F2).
pub(crate) const EXPECTED_ES_CARRIER_BYTES: u32 = 24_576;

/// `LX_AUD_RENDER_FEED_T.data_type` for the ES/bitstream renderer (`idx + 10`, F3).
pub(crate) const ES_DATA_TYPE: u32 = 1;

/// Duration of one HBR carrier chunk in nanoseconds (`32_000_000`).
pub(crate) const CARRIER_FRAME_NS: u64 = FRAME_NS as u64;

/// Verified 40-byte ARM32 layout of `LX_AUD_RENDER_FEED_T` (`ioctl 0x40285207`, F1-F3).
/// Mirrors `struct plx_lx_aud_render_feed` in `src/kadp_feed.c` byte for byte.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LxAudRenderFeed {
    pub p_buffer: u32,
    pub reserved_04: u32,
    pub buffer_size: u32,
    pub buffer_status: u32,
    pub timestamp: u64,
    pub reserved_18: [u32; 2],
    pub data_type: u32,
    pub reserved_24: u32,
}

const _: () = {
    assert!(std::mem::size_of::<LxAudRenderFeed>() == 40);
    assert!(std::mem::offset_of!(LxAudRenderFeed, p_buffer) == 0x00);
    assert!(std::mem::offset_of!(LxAudRenderFeed, reserved_04) == 0x04);
    assert!(std::mem::offset_of!(LxAudRenderFeed, buffer_size) == 0x08);
    assert!(std::mem::offset_of!(LxAudRenderFeed, buffer_status) == 0x0c);
    assert!(std::mem::offset_of!(LxAudRenderFeed, timestamp) == 0x10);
    assert!(std::mem::offset_of!(LxAudRenderFeed, reserved_18) == 0x18);
    assert!(std::mem::offset_of!(LxAudRenderFeed, data_type) == 0x20);
    assert!(std::mem::offset_of!(LxAudRenderFeed, reserved_24) == 0x24);
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CarrierStats {
    pub substituted: u64,
    pub stale_dropped: u64,
    pub miss_forwarded: u64,
    pub queue_full: u64,
}

struct CarrierChunk {
    seq: u64,
    ts_ns: u64,
    bytes: Arc<[u8]>,
}

#[derive(Default)]
struct CarrierState {
    requested_epoch: Option<u32>,
    epoch: u32,
    armed: bool,
    pinned_handle: Option<usize>,
    next_seq: u64,
    queued: VecDeque<CarrierChunk>,
    lease: Option<std::fs::File>,
    stats: CarrierStats,
}

/// Process-wide HBR carrier queue and substitution coordinator for the active Feed session.
#[derive(Default)]
pub(crate) struct SessionCarrier {
    state: Mutex<CarrierState>,
    writes: Mutex<()>,
}

struct FeedRestoreGuard<'a> {
    param: &'a mut LxAudRenderFeed,
    orig_p_buffer: u32,
    orig_buffer_size: u32,
}

impl Drop for FeedRestoreGuard<'_> {
    fn drop(&mut self) {
        self.param.p_buffer = self.orig_p_buffer;
        self.param.buffer_size = self.orig_buffer_size;
    }
}

#[cfg(all(target_arch = "arm", target_os = "linux", not(feature = "sim")))]
extern "C" {
    fn plx_kadp_feed_available() -> std::os::raw::c_int;
    fn plx_kadp_feed_set_armed(armed: std::os::raw::c_int);
}

#[cfg(all(target_arch = "arm", target_os = "linux", not(feature = "sim")))]
fn c_seam_available() -> bool {
    unsafe { plx_kadp_feed_available() != 0 }
}

#[cfg(not(all(target_arch = "arm", target_os = "linux", not(feature = "sim"))))]
fn c_seam_available() -> bool {
    false
}

#[cfg(all(target_arch = "arm", target_os = "linux", not(feature = "sim")))]
fn set_c_hook_armed(armed: bool) {
    unsafe { plx_kadp_feed_set_armed(i32::from(armed)) }
}

#[cfg(not(all(target_arch = "arm", target_os = "linux", not(feature = "sim"))))]
fn set_c_hook_armed(_armed: bool) {}

impl SessionCarrier {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Record that `epoch` intends to arm HBR passthrough on its Load thread. Cleared by `disarm`
    /// or superseded by a newer `request_epoch`, so a slow Load that races teardown drops its
    /// opened `/dev/earc_route` lease immediately without arming.
    pub(crate) fn request_epoch(&self, epoch: u32) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.requested_epoch = Some(epoch);
    }

    /// Arm the carrier queue for `epoch` with an acquired kernel lease (or `None` in unit tests).
    pub(crate) fn arm_with_lease(&self, epoch: u32, lease: Option<std::fs::File>) {
        let old_lease = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let prev = state.lease.take();
            state.requested_epoch = Some(epoch);
            state.epoch = epoch;
            state.armed = true;
            state.pinned_handle = None;
            state.next_seq = 0;
            state.queued.clear();
            state.lease = lease;
            state.stats = CarrierStats::default();
            set_c_hook_armed(true);
            prev
        };
        drop(old_lease);
    }

    /// Arm the `KADP_AUDIO_FeedRenderer` seam and `/dev/earc_route` lease for `epoch` on the Load
    /// thread before `StarfishMediaAPIs::Load`. Returns `Ok(true)` when armed, `Ok(false)` when
    /// `epoch` was already cancelled/stopped/superseded (dropping any opened lease immediately),
    /// or `Err(HbrArmError)` on missing seam or refused lease.
    pub(crate) fn arm_for_load(&self, epoch: u32) -> Result<bool, HbrArmError> {
        self.arm_for_load_with(epoch, c_seam_available(), plx_os::tv::sound::hbr_lease)
    }

    pub(crate) fn arm_for_load_with<F>(
        &self,
        epoch: u32,
        seam_available: bool,
        open_lease: F,
    ) -> Result<bool, HbrArmError>
    where
        F: FnOnce() -> std::io::Result<std::fs::File>,
    {
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.requested_epoch != Some(epoch) {
                return Ok(false);
            }
        }
        if !seam_available {
            return Err(HbrArmError::SeamUnavailable);
        }
        let lease = open_lease().map_err(|e| HbrArmError::LeaseRefused(e.to_string()))?;
        let (armed_now, drop_lease) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.requested_epoch != Some(epoch) {
                (false, Some(lease))
            } else {
                let prev = state.lease.replace(lease);
                state.epoch = epoch;
                state.armed = true;
                state.pinned_handle = None;
                state.next_seq = 0;
                state.queued.clear();
                state.stats = CarrierStats::default();
                set_c_hook_armed(true);
                (true, prev)
            }
        };
        drop(drop_lease);
        Ok(armed_now)
    }

    /// Disarm the C hook, clear any requested epoch, drop queued chunks, and release any held
    /// `/dev/earc_route` lease outside the lock.
    pub(crate) fn disarm(&self) {
        let (lease, stats, was_armed) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            set_c_hook_armed(false);
            let was_armed = state.armed;
            state.requested_epoch = None;
            state.armed = false;
            state.epoch = state.epoch.wrapping_add(1);
            state.pinned_handle = None;
            state.queued.clear();
            let stats = state.stats;
            state.stats = CarrierStats::default();
            (state.lease.take(), stats, was_armed)
        };
        drop(lease);
        Self::log_disarm_stats(was_armed, stats);
    }

    /// Epoch-scoped disarm for `native_load`: only disarms if `epoch` is still the active or
    /// requested HBR epoch, so a slow abandoned Load from epoch `N` returning failure never
    /// tears down epoch `N+1`.
    pub(crate) fn disarm_if_epoch(&self, epoch: u32) {
        let (lease, stats, was_armed) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let matches_requested = state.requested_epoch == Some(epoch);
            let matches_armed = state.armed && state.epoch == epoch;
            if !matches_requested && !matches_armed {
                return;
            }
            if matches_requested {
                state.requested_epoch = None;
            }
            if matches_armed {
                set_c_hook_armed(false);
                state.armed = false;
                state.epoch = state.epoch.wrapping_add(1);
                state.pinned_handle = None;
                state.queued.clear();
                let stats = state.stats;
                state.stats = CarrierStats::default();
                (state.lease.take(), stats, true)
            } else {
                (None, CarrierStats::default(), false)
            }
        };
        drop(lease);
        Self::log_disarm_stats(was_armed, stats);
    }

    fn log_disarm_stats(was_armed: bool, stats: CarrierStats) {
        if was_armed
            && (stats.substituted > 0
                || stats.stale_dropped > 0
                || stats.miss_forwarded > 0
                || stats.queue_full > 0)
        {
            plx_base::eventlog::log(&format!(
                "receiver passthrough: HBR carrier disarmed (substituted={} stale={} miss={} full={})",
                stats.substituted, stats.stale_dropped, stats.miss_forwarded, stats.queue_full
            ));
        }
    }

    /// Stage one 98 304-byte HBR carrier chunk for `epoch` at `ts_ns` (nanoseconds).
    pub(crate) fn stage(&self, epoch: u32, ts_ns: u64, burst: Vec<u8>) -> Option<u64> {
        if burst.len() != CARRIER_BYTES {
            return None;
        }
        let bytes: Arc<[u8]> = Arc::from(burst);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.armed || state.epoch != epoch {
            return None;
        }
        if state.queued.len() >= MAX_CARRIER_CHUNKS {
            state.stats.queue_full += 1;
            return None;
        }
        state.next_seq = state.next_seq.wrapping_add(1);
        let seq = state.next_seq;
        state.queued.push_back(CarrierChunk { seq, ts_ns, bytes });
        Some(seq)
    }

    /// Roll back the most recently staged chunk if pushing the paired silent E-AC-3 carrier frame
    /// to the audio queue aborted.
    pub(crate) fn reject(&self, epoch: u32, seq: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.armed
            && state.epoch == epoch
            && state.queued.back().is_some_and(|c| c.seq == seq)
        {
            state.queued.pop_back();
        }
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> CarrierStats {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).stats
    }

    #[cfg(test)]
    pub(crate) fn is_armed(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).armed
    }

    #[cfg(test)]
    pub(crate) fn has_lease(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).lease.is_some()
    }

    #[cfg(test)]
    pub(crate) fn queued_len(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).queued.len()
    }

    /// Substitute one qualifying ES renderer write (`data_type == 1`, `reserved_04 == 0`,
    /// `buffer_size == 24_576`, valid timestamp) with the matching staged 98 304-byte HBR chunk.
    ///
    /// Invariants:
    /// - Only `self.writes` is held across `call_real`; `self.state` is released before calling.
    /// - The chunk's `Arc<[u8]>` is cloned onto this stack frame before mutating `param` and
    ///   dropped only after `call_real` returns and `param` is restored, so a concurrent
    ///   `sf-unload` -> `disarm()` can never free `p_buffer` mid-ioctl.
    /// - `param.p_buffer` and `param.buffer_size` are unconditionally restored by a drop guard
    ///   because `liblxa`'s feed helper returns `param+0x08` to its caller (F3).
    /// - The head chunk is popped only when `ret >= 0` and `(epoch, seq)` still match the front.
    pub(crate) fn intercept_feed<F>(
        &self,
        handle: usize,
        param: &mut LxAudRenderFeed,
        call_real: F,
    ) -> i32
    where
        F: FnOnce(&mut LxAudRenderFeed) -> i32,
    {
        let _write_lock = self.writes.lock().unwrap_or_else(|e| e.into_inner());
        if handle == 0
            || param.data_type != ES_DATA_TYPE
            || param.reserved_04 != 0
            || param.buffer_size != EXPECTED_ES_CARRIER_BYTES
            || param.timestamp == u64::MAX
        {
            return call_real(param);
        }

        let matched = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.armed {
                None
            } else {
                let handle_ok = match state.pinned_handle {
                    None => {
                        state.pinned_handle = Some(handle);
                        true
                    }
                    Some(pinned) => pinned == handle,
                };
                if !handle_ok {
                    None
                } else {
                    while let Some(front) = state.queued.front() {
                        if front.ts_ns.saturating_add(CARRIER_FRAME_NS) < param.timestamp {
                            state.queued.pop_front();
                            state.stats.stale_dropped += 1;
                        } else {
                            break;
                        }
                    }
                    match state.queued.front() {
                        Some(front) if front.ts_ns.abs_diff(param.timestamp) <= CARRIER_FRAME_NS => {
                            Some((state.epoch, front.seq, Arc::clone(&front.bytes)))
                        }
                        _ => {
                            state.stats.miss_forwarded += 1;
                            None
                        }
                    }
                }
            }
        };

        let Some((epoch, seq, chunk)) = matched else {
            return call_real(param);
        };

        let ret = {
            let restore = FeedRestoreGuard {
                orig_p_buffer: param.p_buffer,
                orig_buffer_size: param.buffer_size,
                param,
            };
            restore.param.p_buffer = chunk.as_ptr() as usize as u32;
            restore.param.buffer_size = chunk.len() as u32;
            call_real(restore.param)
        };
        drop(chunk);

        if ret >= 0 {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.armed
                && state.epoch == epoch
                && state.queued.front().is_some_and(|c| c.seq == seq)
            {
                state.queued.pop_front();
                state.stats.substituted += 1;
            }
        }
        ret
    }
}

pub(crate) fn active_carrier() -> &'static SessionCarrier {
    static CARRIER: OnceLock<SessionCarrier> = OnceLock::new();
    CARRIER.get_or_init(SessionCarrier::new)
}

#[cfg(all(target_arch = "arm", target_os = "linux", not(feature = "sim")))]
#[no_mangle]
pub unsafe extern "C" fn plx_receiver_feed(
    handle: usize,
    param: *mut LxAudRenderFeed,
    a2: usize,
    a3: usize,
    real: unsafe extern "C" fn(usize, *mut LxAudRenderFeed, usize, usize) -> std::os::raw::c_int,
) -> std::os::raw::c_int {
    if param.is_null() {
        return unsafe { real(handle, param, a2, a3) };
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let feed = unsafe { &mut *param };
        active_carrier().intercept_feed(handle, feed, |p| unsafe {
            real(handle, p as *mut LxAudRenderFeed, a2, a3)
        })
    }));
    result.unwrap_or_else(|_| unsafe { real(handle, param, a2, a3) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn es_feed(ts_ns: u64) -> LxAudRenderFeed {
        LxAudRenderFeed {
            p_buffer: 0x1122_3344,
            reserved_04: 0,
            buffer_size: EXPECTED_ES_CARRIER_BYTES,
            buffer_status: 2,
            timestamp: ts_ns,
            reserved_18: [0, 0],
            data_type: ES_DATA_TYPE,
            reserved_24: 0,
        }
    }

    fn chunk_bytes(fill: u8) -> Vec<u8> {
        vec![fill; CARRIER_BYTES]
    }

    #[test]
    fn guard_substitutes_matching_es_write_restores_param_and_pops_only_on_success() {
        let carrier = SessionCarrier::new();
        carrier.arm_with_lease(7, None);
        assert!(carrier.stage(7, 64_000_000, chunk_bytes(0xaa)).is_some());

        // Negative return keeps chunk queued and still restores p_buffer / buffer_size.
        let mut feed = es_feed(64_000_000);
        let mut seen_size = 0;
        let ret = carrier.intercept_feed(0xf330_5428, &mut feed, |p| {
            seen_size = p.buffer_size;
            -1
        });
        assert_eq!(ret, -1);
        assert_eq!(seen_size, CARRIER_BYTES as u32);
        assert_eq!(feed.p_buffer, 0x1122_3344);
        assert_eq!(feed.buffer_size, EXPECTED_ES_CARRIER_BYTES);
        assert_eq!(carrier.queued_len(), 1);
        assert_eq!(carrier.stats().substituted, 0);

        // Retry succeeds (within ±32 ms tolerance) -> substitutes, restores, pops.
        let mut feed2 = es_feed(64_000_000 + 16_000_000);
        let mut seen_size2 = 0;
        let ret2 = carrier.intercept_feed(0xf330_5428, &mut feed2, |p| {
            seen_size2 = p.buffer_size;
            0
        });
        assert_eq!(ret2, 0);
        assert_eq!(seen_size2, CARRIER_BYTES as u32);
        assert_eq!(feed2.p_buffer, 0x1122_3344);
        assert_eq!(feed2.buffer_size, EXPECTED_ES_CARRIER_BYTES);
        assert_eq!(carrier.queued_len(), 0);
        assert_eq!(carrier.stats().substituted, 1);
    }

    #[test]
    fn guard_pins_first_es_handle_and_ignores_non_qualifying_writes() {
        let carrier = SessionCarrier::new();
        carrier.arm_with_lease(1, None);
        carrier.stage(1, 32_000_000, chunk_bytes(0x11)).unwrap();
        carrier.stage(1, 64_000_000, chunk_bytes(0x22)).unwrap();

        // PCM handle (data_type == 0) is never pinned and forwarded untouched.
        let mut pcm = LxAudRenderFeed { data_type: 0, ..es_feed(32_000_000) };
        carrier.intercept_feed(0xf330_5440, &mut pcm, |p| {
            assert_eq!(p.buffer_size, EXPECTED_ES_CARRIER_BYTES);
            0
        });
        assert_eq!(carrier.queued_len(), 2);

        // Bad reserved_04 / wrong size / NULL handle / GST_CLOCK_TIME_NONE all forward untouched.
        let mut bad_r04 = LxAudRenderFeed { reserved_04: 1, ..es_feed(32_000_000) };
        carrier.intercept_feed(0xf330_5428, &mut bad_r04, |p| {
            assert_eq!(p.buffer_size, EXPECTED_ES_CARRIER_BYTES);
            0
        });
        let mut bad_sz = LxAudRenderFeed { buffer_size: 4096, ..es_feed(32_000_000) };
        carrier.intercept_feed(0xf330_5428, &mut bad_sz, |p| {
            assert_eq!(p.buffer_size, 4096);
            0
        });
        let mut no_ts = es_feed(u64::MAX);
        carrier.intercept_feed(0xf330_5428, &mut no_ts, |p| {
            assert_eq!(p.buffer_size, EXPECTED_ES_CARRIER_BYTES);
            0
        });
        let mut null_h = es_feed(32_000_000);
        carrier.intercept_feed(0, &mut null_h, |p| {
            assert_eq!(p.buffer_size, EXPECTED_ES_CARRIER_BYTES);
            -5
        });
        assert_eq!(carrier.queued_len(), 2);

        // First qualifying ES write pins handle 0xf330_5428 and substitutes.
        let mut es1 = es_feed(32_000_000);
        carrier.intercept_feed(0xf330_5428, &mut es1, |p| {
            assert_eq!(p.buffer_size, CARRIER_BYTES as u32);
            0
        });
        assert_eq!(carrier.queued_len(), 1);

        // Different ES handle must NOT substitute after pin.
        let mut other_es = es_feed(64_000_000);
        carrier.intercept_feed(0xf330_9999, &mut other_es, |p| {
            assert_eq!(p.buffer_size, EXPECTED_ES_CARRIER_BYTES);
            0
        });
        assert_eq!(carrier.queued_len(), 1);
    }

    #[test]
    fn guard_drops_stale_chunks_and_forwards_silent_carrier_on_future_miss() {
        let carrier = SessionCarrier::new();
        carrier.arm_with_lease(2, None);
        carrier.stage(2, 0, chunk_bytes(0x01)).unwrap();
        carrier.stage(2, 32_000_000, chunk_bytes(0x02)).unwrap();
        carrier.stage(2, 160_000_000, chunk_bytes(0x03)).unwrap();

        // Renderer is at 96 ms: chunks at 0 ms (0+32<96) and 32 ms (32+32<96) are stale and
        // dropped; head at 160 ms is >32 ms in the future -> miss_forwarded, chunk stays queued.
        let mut feed = es_feed(96_000_000);
        carrier.intercept_feed(0xaaaa, &mut feed, |p| {
            assert_eq!(p.buffer_size, EXPECTED_ES_CARRIER_BYTES);
            0
        });
        assert_eq!(carrier.stats().stale_dropped, 2);
        assert_eq!(carrier.stats().miss_forwarded, 1);
        assert_eq!(carrier.queued_len(), 1);

        // Next write at 160 ms matches the preserved head chunk.
        let mut feed2 = es_feed(160_000_000);
        carrier.intercept_feed(0xaaaa, &mut feed2, |p| {
            assert_eq!(p.buffer_size, CARRIER_BYTES as u32);
            0
        });
        assert_eq!(carrier.stats().substituted, 1);
        assert_eq!(carrier.queued_len(), 0);
    }

    #[test]
    fn concurrent_disarm_during_real_call_keeps_chunk_alive_and_does_not_pop_new_epoch() {
        let carrier = SessionCarrier::new();
        carrier.arm_with_lease(10, None);
        carrier.stage(10, 32_000_000, chunk_bytes(0x5a)).unwrap();

        let mut feed = es_feed(32_000_000);
        let ret = carrier.intercept_feed(0xbeef, &mut feed, |p| {
            assert_eq!(p.buffer_size, CARRIER_BYTES as u32);
            // Simulate concurrent sf-unload -> disarm() + new session arming mid-ioctl!
            carrier.disarm();
            carrier.arm_with_lease(11, None);
            carrier.stage(11, 32_000_000, chunk_bytes(0x7c)).unwrap();
            0
        });
        assert_eq!(ret, 0);
        assert_eq!(feed.p_buffer, 0x1122_3344);
        assert_eq!(feed.buffer_size, EXPECTED_ES_CARRIER_BYTES);
        // Epoch 11's chunk must NOT have been popped by epoch 10's returning call.
        assert_eq!(carrier.queued_len(), 1);
    }

    #[test]
    fn queue_cap_and_reject_rollback() {
        let carrier = SessionCarrier::new();
        carrier.arm_with_lease(3, None);
        let mut last_seq = 0;
        for i in 0..MAX_CARRIER_CHUNKS {
            last_seq = carrier
                .stage(3, i as u64 * CARRIER_FRAME_NS, chunk_bytes(i as u8))
                .expect("within cap");
        }
        assert!(carrier.stage(3, 999 * CARRIER_FRAME_NS, chunk_bytes(0)).is_none());
        assert_eq!(carrier.stats().queue_full, 1);
        carrier.reject(3, last_seq);
        assert_eq!(carrier.queued_len(), MAX_CARRIER_CHUNKS - 1);
        assert!(carrier.stage(3, 999 * CARRIER_FRAME_NS, chunk_bytes(0)).is_some());
    }

    #[test]
    fn cancelled_or_superseded_epoch_drops_lease_without_arming() {
        let carrier = SessionCarrier::new();
        carrier.request_epoch(20);
        // Teardown (`disarm()`) runs while `open_lease` is in progress: the opened File must be
        // dropped immediately and the carrier must remain disarmed with no stored lease.
        let armed = carrier
            .arm_for_load_with(20, true, || {
                carrier.disarm();
                std::fs::File::open("/dev/null")
            })
            .expect("cancelled arm returns Ok(false), not refusal");
        assert!(!armed);
        assert!(!carrier.is_armed());
        assert!(!carrier.has_lease());
        assert!(carrier.stage(20, 0, chunk_bytes(0x01)).is_none());

        // Superseded by epoch 21 while epoch 20 opens its lease: epoch 20 must not clobber 21.
        carrier.request_epoch(20);
        let armed2 = carrier
            .arm_for_load_with(20, true, || {
                carrier.request_epoch(21);
                std::fs::File::open("/dev/null")
            })
            .expect("superseded arm returns Ok(false)");
        assert!(!armed2);
        assert!(!carrier.is_armed());
        assert!(!carrier.has_lease());

        // Epoch 21 arms cleanly and holds its lease.
        let armed21 = carrier
            .arm_for_load_with(21, true, || std::fs::File::open("/dev/null"))
            .expect("current epoch arms");
        assert!(armed21);
        assert!(carrier.is_armed());
        assert!(carrier.has_lease());

        // Epoch-scoped disarm from stale epoch 20 leaves epoch 21 armed with its lease.
        carrier.disarm_if_epoch(20);
        assert!(carrier.is_armed());
        assert!(carrier.has_lease());

        // Matching epoch 21 disarm releases armed state and lease.
        carrier.disarm_if_epoch(21);
        assert!(!carrier.is_armed());
        assert!(!carrier.has_lease());
    }
}
