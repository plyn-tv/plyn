//! Progressive AVIO read window and keep-alive cursor state machine (issue #1957).
//!
//! Split into two parts:
//! - [`AvioWindowMachine`]: registered pure Sans-IO reducer holding only integers and enums
//!   (window bounds `[base, end)`, read position `off`, transport cursor, phase, sequential run
//!   length, hop length, and counters). Decides hits, read-throughs, finite keep-alive hops,
//!   block finishing, sequential continuations, and ring eviction without touching bytes, clocks,
//!   or I/O.
//! - [`AvioWindow`]: unregistered byte-owning driver around [`AvioWindowMachine`] and a
//!   `VecDeque<u8>`, reading contiguous runs through `VecDeque::as_slices()` and applying the
//!   machine's ring effects (`Append`, `EvictTo`, `Reset`).
#![deny(clippy::wildcard_enum_match_arm)]

use std::collections::VecDeque;
use std::time::Duration;

/// Maximum bytes retained in the direct-play read window ring (`[base, end)`).
/// Every byte past this window remains reachable via finite or open-ended Range requests.
pub const WINDOW_BYTES: usize = 8 * 1024 * 1024;

/// Maximum forward skip satisfied by reading through the live transport after `avformat_open_input`
/// finishes, chosen as half the ring so the skipped region stays cached for a backward jump.
pub const READTHROUGH_MAX: usize = WINDOW_BYTES / 2;

/// Initial finite block length requested for an open-phase atom hop (= one 64 KiB AVIO fill).
pub const HOP_OPEN_BYTES: i64 = 64 * 1024;

/// Initial finite block length requested for a post-open seek reopen.
pub const HOP_PLAY_BYTES: i64 = 256 * 1024;

/// Maximum remaining bytes of an active finite `Block` drained before a seek reopen so the
/// underlying HTTP/1.1 or TLS connection returns cleanly to the keep-alive pool.
pub const FINISH_MAX: usize = 256 * 1024;

/// Wall-clock deadline for draining a finishing `Block` before abandoning it and reopening.
pub const FINISH_WAIT: Duration = Duration::from_millis(250);

/// Sequential bytes received since the last seek reopen after which continuations promote from
/// doubling finite blocks back to an open-ended `Streaming` request.
pub const STREAM_AFTER: i64 = 4 * 1024 * 1024;

/// Whether the read window is active (`DirectPlay`, for sized progressive files) or in legacy
/// pass-through mode (`Off`, for HLS segments, unsized transcodes, and legacy transport tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvioWindowMode {
    Off,
    DirectPlay,
}

/// Tunable bounds for [`AvioWindowMachine`], passed into [`AvioWindowMachine::new`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvioWindowConfig {
    pub window_bytes: usize,
    pub readthrough_max: usize,
    pub hop_open_bytes: i64,
    pub hop_play_bytes: i64,
    pub finish_max: usize,
    pub stream_after: i64,
}

impl AvioWindowConfig {
    pub const DEFAULT: Self = Self {
        window_bytes: WINDOW_BYTES,
        readthrough_max: READTHROUGH_MAX,
        hop_open_bytes: HOP_OPEN_BYTES,
        hop_play_bytes: HOP_PLAY_BYTES,
        finish_max: FINISH_MAX,
        stream_after: STREAM_AFTER,
    };
}

/// Demux lifecycle phase seen by the window policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvioPhase {
    /// Inside `avformat_open_input`: hop blocks are small (`HOP_OPEN_BYTES`) and forward skips
    /// outside an already-in-flight `Block` reopen instead of reading through.
    Opening,
    /// After `avformat_open_input` succeeds: forward skips up to `READTHROUGH_MAX` read through
    /// into the window, and reopens start at `HOP_PLAY_BYTES`.
    Playing,
}

/// Transport request feeding the right edge (`end`) of the read window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvioCursor {
    /// No usable transport positioned at `end` (after a failed reopen or a park over a failed
    /// transport).
    Idle,
    /// Open-ended response whose next unread byte is `at`.
    Streaming { at: i64 },
    /// Finite response whose real inclusive last byte (from the response headers) is `last`,
    /// next unread byte `at`, and `delivered` wire bytes already received on this response.
    Block { at: i64, last: i64, delivered: u64 },
    /// Finite response read until the transport returned `0` (connection returned to the pool).
    Done { at: i64 },
    /// Open-ended response whose transport failed at `at`; heals open-ended at `end`.
    FailedStreaming { at: i64 },
    /// Finite response whose transport failed at `at` before `last`; heals its remainder at `end`.
    FailedBlock { at: i64, last: i64 },
}

impl AvioCursor {
    fn initial_offset(self) -> i64 {
        match self {
            AvioCursor::Idle => 0,
            AvioCursor::Streaming { at }
            | AvioCursor::Block { at, .. }
            | AvioCursor::Done { at }
            | AvioCursor::FailedStreaming { at }
            | AvioCursor::FailedBlock { at, .. } => at,
        }
    }
}

/// Which receive path delivered bytes off the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiveKind {
    Read,
    Drain,
    ReadThrough,
    Finish,
}

/// Why a transport reopen was issued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReopenKind {
    /// A seek landed outside the window / read-through range: resets the window on success.
    Seek,
    /// Sequential continuation from `Done` or hop reconnect from `Idle` at `end`: keeps window.
    Continue,
    /// Cut/silence heal at `off == end`: keeps window.
    Heal,
}

/// Diagnostic counters reported once before `ff: demux ended`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AvioWindowStats {
    pub hits: u64,
    pub readthrough_bytes: u64,
    pub reopens: u64,
    pub continuations: u64,
    pub dials: u64,
    pub wire_bytes: u64,
}

/// Pure events advancing [`AvioWindowMachine`] (integers and enums only; no `&mut`, no slices).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvioWindowEvent {
    Seek {
        target: i64,
        size: i64,
    },
    Received {
        len: usize,
        kind: ReceiveKind,
    },
    Consumed {
        len: usize,
    },
    ResponseEnded,
    Reopened {
        at: i64,
        last: Option<i64>,
        dialled: Option<bool>,
        kind: ReopenKind,
    },
    ReopenFailed,
    TransportFailed,
    OpenFinished,
    Clear,
}

/// Pure effects emitted by [`AvioWindowMachine::transition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvioWindowEffect {
    Serve { len: usize },
    ReadThrough { to: i64 },
    Finish { max: usize },
    Reopen { at: i64, last: Option<i64> },
    Continue { at: i64, last: Option<i64> },
    Park,
    Append { len: usize },
    EvictTo { base: i64 },
    Reset { at: i64 },
}

/// Pure single-writer Sans-IO reducer for the progressive AVIO read window and keep-alive cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvioWindowMachine {
    mode: AvioWindowMode,
    config: AvioWindowConfig,
    cursor: AvioCursor,
    phase: AvioPhase,
    base: i64,
    end: i64,
    off: i64,
    run_len: i64,
    last_hop: i64,
    stats: AvioWindowStats,
}

impl AvioWindowMachine {
    pub fn new(
        mode: AvioWindowMode,
        config: AvioWindowConfig,
        initial_cursor: AvioCursor,
    ) -> Self {
        let pos = initial_cursor.initial_offset();
        Self {
            mode,
            config,
            cursor: initial_cursor,
            phase: AvioPhase::Opening,
            base: pos,
            end: pos,
            off: pos,
            run_len: 0,
            last_hop: 0,
            stats: AvioWindowStats {
                hits: 0,
                readthrough_bytes: 0,
                reopens: 0,
                continuations: 0,
                dials: 0,
                wire_bytes: 0,
            },
        }
    }

    pub fn step(&mut self, event: AvioWindowEvent) -> Vec<AvioWindowEffect> {
        let mut fx = Vec::new();
        self.transition(event, &mut fx);
        fx
    }

    pub fn step_into(&mut self, event: AvioWindowEvent, fx: &mut Vec<AvioWindowEffect>) {
        self.transition(event, fx);
    }

    pub fn mode(&self) -> AvioWindowMode {
        self.mode
    }

    pub fn cursor(&self) -> AvioCursor {
        self.cursor
    }

    pub fn phase(&self) -> AvioPhase {
        self.phase
    }

    pub fn base(&self) -> i64 {
        self.base
    }

    pub fn end(&self) -> i64 {
        self.end
    }

    pub fn off(&self) -> i64 {
        self.off
    }

    pub fn ahead(&self) -> usize {
        self.end.saturating_sub(self.off).max(0) as usize
    }

    pub fn stats(&self) -> AvioWindowStats {
        self.stats
    }

    pub fn is_block(&self) -> bool {
        match self.cursor {
            AvioCursor::Block { .. } => true,
            AvioCursor::Idle
            | AvioCursor::Streaming { .. }
            | AvioCursor::Done { .. }
            | AvioCursor::FailedStreaming { .. }
            | AvioCursor::FailedBlock { .. } => false,
        }
    }

    pub fn is_done(&self) -> bool {
        match self.cursor {
            AvioCursor::Done { .. } => true,
            AvioCursor::Idle
            | AvioCursor::Streaming { .. }
            | AvioCursor::Block { .. }
            | AvioCursor::FailedStreaming { .. }
            | AvioCursor::FailedBlock { .. } => false,
        }
    }

    fn hop_for_phase(&self) -> i64 {
        match self.phase {
            AvioPhase::Opening => self.config.hop_open_bytes,
            AvioPhase::Playing => self.config.hop_play_bytes,
        }
    }

    fn clipped_last(at: i64, len: i64, size: i64) -> i64 {
        at.saturating_add(len.max(1)).saturating_sub(1).min(size - 1)
    }

    /// Continuation or hop-reconnect plan when `read_cb` / read-through reaches `end < size`
    /// on a `Done` or `Idle` cursor.
    pub fn continuation(&self, size: i64) -> Option<AvioWindowEffect> {
        match self.mode {
            AvioWindowMode::Off => return None,
            AvioWindowMode::DirectPlay => {}
        }
        if size <= 0 || self.end < 0 || self.end >= size {
            return None;
        }
        let at = self.end;
        match self.cursor {
            AvioCursor::Done { .. } => {
                let last = if self.run_len >= self.config.stream_after {
                    None
                } else {
                    let base_hop = self.hop_for_phase();
                    let next_len = if self.last_hop > 0 {
                        self.last_hop.saturating_mul(2).max(base_hop)
                    } else {
                        base_hop
                    };
                    Some(Self::clipped_last(at, next_len, size))
                };
                Some(AvioWindowEffect::Continue { at, last })
            }
            AvioCursor::Idle => {
                let hop = self.hop_for_phase();
                Some(AvioWindowEffect::Continue {
                    at,
                    last: Some(Self::clipped_last(at, hop, size)),
                })
            }
            AvioCursor::Streaming { .. }
            | AvioCursor::Block { .. }
            | AvioCursor::FailedStreaming { .. }
            | AvioCursor::FailedBlock { .. } => None,
        }
    }

    /// Range end byte for `heal_at_offset` at `at == end`, preserving the cursor's own shape:
    /// remainder of a `Block`, open-ended for `Streaming`, or a hop block for `Idle`/`Done`.
    pub fn heal_last(&self, at: i64, size: i64) -> Option<i64> {
        match self.mode {
            AvioWindowMode::Off => return None,
            AvioWindowMode::DirectPlay => {}
        }
        if size <= 0 || at < 0 || at >= size {
            return None;
        }
        match self.cursor {
            AvioCursor::Streaming { .. } | AvioCursor::FailedStreaming { .. } => None,
            AvioCursor::Block { last, .. } | AvioCursor::FailedBlock { last, .. } => {
                if at <= last {
                    Some(last.min(size - 1))
                } else {
                    Some(Self::clipped_last(at, self.hop_for_phase(), size))
                }
            }
            AvioCursor::Idle | AvioCursor::Done { .. } => {
                Some(Self::clipped_last(at, self.hop_for_phase(), size))
            }
        }
    }

    fn transition(&mut self, event: AvioWindowEvent, effects: &mut Vec<AvioWindowEffect>) {
        match event {
            AvioWindowEvent::OpenFinished => {
                self.phase = AvioPhase::Playing;
            }
            AvioWindowEvent::Clear => {
                self.base = self.off;
                self.end = self.off;
                self.cursor = AvioCursor::Idle;
                effects.push(AvioWindowEffect::Reset { at: self.off });
            }
            AvioWindowEvent::TransportFailed => {
                self.cursor = match self.cursor {
                    AvioCursor::Streaming { at } => AvioCursor::FailedStreaming { at },
                    AvioCursor::Block { at, last, .. } => AvioCursor::FailedBlock { at, last },
                    AvioCursor::FailedStreaming { at } => AvioCursor::FailedStreaming { at },
                    AvioCursor::FailedBlock { at, last } => AvioCursor::FailedBlock { at, last },
                    AvioCursor::Idle | AvioCursor::Done { .. } => AvioCursor::Idle,
                };
            }
            AvioWindowEvent::ReopenFailed => {
                self.cursor = AvioCursor::Idle;
            }
            AvioWindowEvent::ResponseEnded => {
                self.cursor = match self.cursor {
                    AvioCursor::Block {
                        at,
                        last,
                        delivered,
                    } => {
                        if delivered == 0 {
                            // Zero-byte ResponseEnded is a cut, not a completed block (round 2).
                            AvioCursor::FailedBlock { at, last }
                        } else {
                            AvioCursor::Done { at }
                        }
                    }
                    AvioCursor::Streaming { at } => AvioCursor::Streaming { at },
                    AvioCursor::Done { at } => AvioCursor::Done { at },
                    AvioCursor::Idle => AvioCursor::Idle,
                    AvioCursor::FailedStreaming { at } => AvioCursor::FailedStreaming { at },
                    AvioCursor::FailedBlock { at, last } => AvioCursor::FailedBlock { at, last },
                };
            }
            AvioWindowEvent::Received { len, kind } => {
                if len == 0 {
                    return;
                }
                let delta = len as i64;
                self.end = self.end.saturating_add(delta);
                self.stats.wire_bytes = self.stats.wire_bytes.saturating_add(len as u64);
                match kind {
                    ReceiveKind::ReadThrough => {
                        self.stats.readthrough_bytes =
                            self.stats.readthrough_bytes.saturating_add(len as u64);
                    }
                    ReceiveKind::Read | ReceiveKind::Drain | ReceiveKind::Finish => {}
                }
                self.run_len = self.run_len.saturating_add(delta);
                self.cursor = match self.cursor {
                    AvioCursor::Streaming { at } => AvioCursor::Streaming {
                        at: at.saturating_add(delta),
                    },
                    AvioCursor::Block {
                        at,
                        last,
                        delivered,
                    } => AvioCursor::Block {
                        at: at.saturating_add(delta),
                        last,
                        delivered: delivered.saturating_add(len as u64),
                    },
                    AvioCursor::Done { at } => AvioCursor::Done {
                        at: at.saturating_add(delta),
                    },
                    AvioCursor::Idle => AvioCursor::Idle,
                    AvioCursor::FailedStreaming { at } => AvioCursor::FailedStreaming { at },
                    AvioCursor::FailedBlock { at, last } => AvioCursor::FailedBlock { at, last },
                };
                // Emit EvictTo before Append so the driver drains evicted bytes before extending
                // its VecDeque (prevents capacity doubling from 8 MiB to 16 MiB once full).
                match self.mode {
                    AvioWindowMode::DirectPlay => {
                        let target_base = self
                            .end
                            .saturating_sub(self.config.window_bytes as i64)
                            .min(self.off);
                        if target_base > self.base {
                            self.base = target_base;
                            effects.push(AvioWindowEffect::EvictTo { base: self.base });
                        }
                    }
                    AvioWindowMode::Off => {}
                }
                effects.push(AvioWindowEffect::Append { len });
            }
            AvioWindowEvent::Consumed { len } => {
                if len == 0 {
                    return;
                }
                let avail = self.end.saturating_sub(self.off).max(0);
                let take = (len as i64).min(avail);
                if take <= 0 {
                    return;
                }
                self.off = self.off.saturating_add(take);
                match self.mode {
                    AvioWindowMode::Off => {
                        self.base = self.off;
                        effects.push(AvioWindowEffect::EvictTo { base: self.base });
                    }
                    AvioWindowMode::DirectPlay => {
                        let target_base = self
                            .end
                            .saturating_sub(self.config.window_bytes as i64)
                            .min(self.off);
                        if target_base > self.base {
                            self.base = target_base;
                            effects.push(AvioWindowEffect::EvictTo { base: self.base });
                        }
                    }
                }
            }
            AvioWindowEvent::Reopened {
                at,
                last,
                dialled,
                kind,
            } => {
                match dialled {
                    Some(true) => {
                        self.stats.dials = self.stats.dials.saturating_add(1);
                    }
                    Some(false) | None => {}
                }
                let block_len = last.map_or(0, |l| l.saturating_sub(at).saturating_add(1).max(0));
                match kind {
                    ReopenKind::Seek => {
                        self.base = at;
                        self.end = at;
                        self.off = at;
                        self.run_len = 0;
                        self.last_hop = block_len;
                        self.stats.reopens = self.stats.reopens.saturating_add(1);
                        effects.push(AvioWindowEffect::Reset { at });
                    }
                    ReopenKind::Continue => {
                        self.stats.continuations = self.stats.continuations.saturating_add(1);
                        self.last_hop = block_len;
                        if at != self.end {
                            self.base = at;
                            self.end = at;
                            self.off = at;
                            effects.push(AvioWindowEffect::Reset { at });
                        }
                    }
                    ReopenKind::Heal => {
                        self.stats.reopens = self.stats.reopens.saturating_add(1);
                        if self.last_hop == 0 && block_len > 0 {
                            self.last_hop = block_len;
                        }
                        if at != self.end {
                            self.base = at;
                            self.end = at;
                            self.off = at;
                            effects.push(AvioWindowEffect::Reset { at });
                        }
                    }
                }
                self.cursor = match last {
                    Some(l) if l >= at => AvioCursor::Block {
                        at,
                        last: l,
                        delivered: 0,
                    },
                    Some(_) | None => AvioCursor::Streaming { at },
                };
            }
            AvioWindowEvent::Seek { target, size } => {
                // Rule 1: park at/past known EOF without a transport request.
                if size >= 0 && target >= size {
                    self.off = target;
                    match self.mode {
                        AvioWindowMode::Off => {
                            self.base = target;
                            self.end = target;
                            effects.push(AvioWindowEffect::Reset { at: target });
                        }
                        AvioWindowMode::DirectPlay => {
                            // Keep the window bytes intact; move a failed transport to Idle so a
                            // later window hit that reads up to `end` reconnects cleanly.
                            self.cursor = match self.cursor {
                                AvioCursor::FailedStreaming { .. }
                                | AvioCursor::FailedBlock { .. } => AvioCursor::Idle,
                                AvioCursor::Idle => AvioCursor::Idle,
                                AvioCursor::Streaming { at } => AvioCursor::Streaming { at },
                                AvioCursor::Block {
                                    at,
                                    last,
                                    delivered,
                                } => AvioCursor::Block {
                                    at,
                                    last,
                                    delivered,
                                },
                                AvioCursor::Done { at } => AvioCursor::Done { at },
                            };
                        }
                    }
                    effects.push(AvioWindowEffect::Park);
                    return;
                }

                match self.mode {
                    AvioWindowMode::Off => {
                        self.base = self.off;
                        self.end = self.off;
                        effects.push(AvioWindowEffect::Reset { at: self.off });
                        effects.push(AvioWindowEffect::Reopen {
                            at: target,
                            last: None,
                        });
                        return;
                    }
                    AvioWindowMode::DirectPlay => {}
                }

                // Rule 3: window hit (`target in [base, end)`).
                if target >= self.base && target < self.end {
                    self.off = target;
                    self.stats.hits = self.stats.hits.saturating_add(1);
                    let avail = self.end.saturating_sub(target).max(0) as usize;
                    effects.push(AvioWindowEffect::Serve { len: avail });
                    return;
                }

                // Rule 4: read-through when target >= end on a live cursor.
                if target >= self.end {
                    let gap = target.saturating_sub(self.end);
                    let post_open_ok = match self.phase {
                        AvioPhase::Opening => false,
                        AvioPhase::Playing => gap <= self.config.readthrough_max as i64,
                    };
                    let can_read_through = match self.cursor {
                        AvioCursor::Block { last, .. } => {
                            let remaining = last.saturating_sub(self.end).saturating_add(1).max(0);
                            gap == 0
                                || (target <= last && remaining <= self.config.finish_max as i64)
                                || post_open_ok
                        }
                        AvioCursor::Streaming { .. } | AvioCursor::Done { .. } => {
                            gap == 0 || post_open_ok
                        }
                        AvioCursor::Idle
                        | AvioCursor::FailedStreaming { .. }
                        | AvioCursor::FailedBlock { .. } => false,
                    };
                    if can_read_through {
                        if gap == 0 {
                            self.off = target;
                            let target_base = self
                                .end
                                .saturating_sub(self.config.window_bytes as i64)
                                .min(self.off);
                            if target_base > self.base {
                                self.base = target_base;
                                effects.push(AvioWindowEffect::EvictTo { base: self.base });
                            }
                            effects.push(AvioWindowEffect::Serve { len: 0 });
                        } else {
                            effects.push(AvioWindowEffect::ReadThrough { to: target });
                        }
                        return;
                    }
                }

                // Rule 5: reopen with a finite hop, finishing a nearly-done Block first.
                match self.cursor {
                    AvioCursor::Block { at, last, .. } => {
                        let remaining = last.saturating_sub(at).saturating_add(1).max(0);
                        if remaining <= self.config.finish_max as i64 {
                            effects.push(AvioWindowEffect::Finish {
                                max: self.config.finish_max,
                            });
                        }
                    }
                    AvioCursor::Idle
                    | AvioCursor::Streaming { .. }
                    | AvioCursor::Done { .. }
                    | AvioCursor::FailedStreaming { .. }
                    | AvioCursor::FailedBlock { .. } => {}
                }
                let hop_last = if size > 0 {
                    Some(Self::clipped_last(target, self.hop_for_phase(), size))
                } else {
                    None
                };
                effects.push(AvioWindowEffect::Reopen {
                    at: target,
                    last: hop_last,
                });
            }
        }
    }
}

/// Unregistered byte-owning driver around [`AvioWindowMachine`] and a `VecDeque<u8>`.
#[derive(Debug)]
pub struct AvioWindow {
    machine: AvioWindowMachine,
    buf: VecDeque<u8>,
    buf_base: i64,
}

impl AvioWindow {
    /// Legacy pass-through mode: ahead-only bounce buffer, every seek reopens open-ended.
    pub fn off() -> Self {
        let machine = AvioWindowMachine::new(
            AvioWindowMode::Off,
            AvioWindowConfig::DEFAULT,
            AvioCursor::Streaming { at: 0 },
        );
        let buf_base = machine.base();
        Self {
            machine,
            buf: VecDeque::new(),
            buf_base,
        }
    }

    /// Direct-play read window with finite keep-alive hops and sequential continuation.
    pub fn direct_play(initial_cursor: AvioCursor) -> Self {
        let machine = AvioWindowMachine::new(
            AvioWindowMode::DirectPlay,
            AvioWindowConfig::DEFAULT,
            initial_cursor,
        );
        let buf_base = machine.base();
        Self {
            machine,
            buf: VecDeque::new(),
            buf_base,
        }
    }

    pub fn mode(&self) -> AvioWindowMode {
        self.machine.mode()
    }

    pub fn cursor(&self) -> AvioCursor {
        self.machine.cursor()
    }

    pub fn base(&self) -> i64 {
        self.machine.base()
    }

    pub fn end(&self) -> i64 {
        self.machine.end()
    }

    pub fn offset(&self) -> i64 {
        self.machine.off()
    }

    pub fn ahead(&self) -> usize {
        self.machine.ahead()
    }

    pub fn stats(&self) -> AvioWindowStats {
        self.machine.stats()
    }

    pub fn is_block(&self) -> bool {
        self.machine.is_block()
    }

    pub fn is_done(&self) -> bool {
        self.machine.is_done()
    }

    pub fn continuation(&self, size: i64) -> Option<AvioWindowEffect> {
        self.machine.continuation(size)
    }

    pub fn heal_last(&self, at: i64, size: i64) -> Option<i64> {
        self.machine.heal_last(at, size)
    }

    /// Append bytes received ahead of `off` (drain, read-through, finish, or test seeding).
    pub fn append(&mut self, bytes: &[u8]) {
        self.append_with_kind(bytes, ReceiveKind::Drain);
    }

    pub fn append_with_kind(&mut self, bytes: &[u8], kind: ReceiveKind) {
        if bytes.is_empty() {
            return;
        }
        let old_end = self.buf_base.saturating_add(self.buf.len() as i64);
        let fx = self.machine.step(AvioWindowEvent::Received {
            len: bytes.len(),
            kind,
        });
        for effect in fx {
            match effect {
                AvioWindowEffect::EvictTo { base } => self.apply_evict(base),
                AvioWindowEffect::Append { len } => {
                    let skip = self.buf_base.saturating_sub(old_end).max(0) as usize;
                    let start = skip.min(len);
                    self.buf.extend(&bytes[start..len]);
                }
                AvioWindowEffect::Reset { at } => self.apply_reset(at),
                AvioWindowEffect::Serve { .. }
                | AvioWindowEffect::ReadThrough { .. }
                | AvioWindowEffect::Finish { .. }
                | AvioWindowEffect::Reopen { .. }
                | AvioWindowEffect::Continue { .. }
                | AvioWindowEffect::Park => {}
            }
        }
    }

    /// Record bytes read straight into a caller's `dst` buffer by `read_cb`: in `DirectPlay`,
    /// retains them in the ring behind `off`; in `Off`, updates counters without copying into
    /// `VecDeque`.
    pub fn record_read(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        match self.machine.mode() {
            AvioWindowMode::Off => {
                let fx_r = self.machine.step(AvioWindowEvent::Received {
                    len: bytes.len(),
                    kind: ReceiveKind::Read,
                });
                let fx_c = self.machine.step(AvioWindowEvent::Consumed {
                    len: bytes.len(),
                });
                let _ = (fx_r, fx_c);
                self.buf.clear();
                self.buf_base = self.machine.base();
            }
            AvioWindowMode::DirectPlay => {
                self.append_with_kind(bytes, ReceiveKind::Read);
                let fx = self.machine.step(AvioWindowEvent::Consumed {
                    len: bytes.len(),
                });
                self.apply_ring_effects(&fx);
            }
        }
    }

    /// Serve up to `dst.len()` cached bytes starting at `off`, advancing `off` through `Consumed`.
    pub fn serve(&mut self, dst: &mut [u8]) -> usize {
        let avail = self.machine.ahead();
        if avail == 0 || dst.is_empty() {
            return 0;
        }
        let n = avail.min(dst.len());
        let rel = self.machine.off().saturating_sub(self.buf_base).max(0) as usize;
        let (s1, s2) = self.buf.as_slices();
        if rel < s1.len() {
            let first = (s1.len() - rel).min(n);
            dst[..first].copy_from_slice(&s1[rel..rel + first]);
            if first < n {
                let rem = n - first;
                dst[first..n].copy_from_slice(&s2[..rem]);
            }
        } else {
            let rel2 = rel - s1.len();
            dst[..n].copy_from_slice(&s2[rel2..rel2 + n]);
        }
        let fx = self.machine.step(AvioWindowEvent::Consumed { len: n });
        self.apply_ring_effects(&fx);
        n
    }

    pub fn seek(&mut self, target: i64, size: i64) -> Vec<AvioWindowEffect> {
        let fx = self
            .machine
            .step(AvioWindowEvent::Seek { target, size });
        self.apply_ring_effects(&fx);
        fx
    }

    pub fn on_response_ended(&mut self) {
        let fx = self.machine.step(AvioWindowEvent::ResponseEnded);
        self.apply_ring_effects(&fx);
    }

    pub fn on_reopened(
        &mut self,
        at: i64,
        last: Option<i64>,
        dialled: Option<bool>,
        kind: ReopenKind,
    ) {
        let fx = self.machine.step(AvioWindowEvent::Reopened {
            at,
            last,
            dialled,
            kind,
        });
        self.apply_ring_effects(&fx);
    }

    pub fn on_reopen_failed(&mut self) {
        let fx = self.machine.step(AvioWindowEvent::ReopenFailed);
        self.apply_ring_effects(&fx);
    }

    pub fn on_transport_failed(&mut self) {
        let fx = self.machine.step(AvioWindowEvent::TransportFailed);
        self.apply_ring_effects(&fx);
    }

    pub fn open_finished(&mut self) {
        let fx = self.machine.step(AvioWindowEvent::OpenFinished);
        self.apply_ring_effects(&fx);
    }

    pub fn clear(&mut self) {
        let fx = self.machine.step(AvioWindowEvent::Clear);
        self.apply_ring_effects(&fx);
    }

    fn apply_ring_effects(&mut self, fx: &[AvioWindowEffect]) {
        for effect in fx {
            match *effect {
                AvioWindowEffect::EvictTo { base } => self.apply_evict(base),
                AvioWindowEffect::Reset { at } => self.apply_reset(at),
                AvioWindowEffect::Append { .. }
                | AvioWindowEffect::Serve { .. }
                | AvioWindowEffect::ReadThrough { .. }
                | AvioWindowEffect::Finish { .. }
                | AvioWindowEffect::Reopen { .. }
                | AvioWindowEffect::Continue { .. }
                | AvioWindowEffect::Park => {}
            }
        }
    }

    fn apply_evict(&mut self, new_base: i64) {
        let drop_len = new_base.saturating_sub(self.buf_base).max(0) as usize;
        let actual = drop_len.min(self.buf.len());
        self.buf.drain(..actual);
        self.buf_base = new_base;
    }

    fn apply_reset(&mut self, at: i64) {
        self.buf.clear();
        self.buf_base = at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small_cfg() -> AvioWindowConfig {
        AvioWindowConfig {
            window_bytes: 1024,
            readthrough_max: 512,
            hop_open_bytes: 64,
            hop_play_bytes: 128,
            finish_max: 128,
            stream_after: 512,
        }
    }

    #[test]
    fn hit_readthrough_and_reopen_classification() {
        let mut m = AvioWindowMachine::new(
            AvioWindowMode::DirectPlay,
            small_cfg(),
            AvioCursor::Streaming { at: 0 },
        );
        // Receive 200 bytes [0, 200)
        let fx = m.step(AvioWindowEvent::Received {
            len: 200,
            kind: ReceiveKind::Read,
        });
        assert_eq!(fx, vec![AvioWindowEffect::Append { len: 200 }]);
        m.step(AvioWindowEvent::Consumed { len: 200 });

        // Hit inside [0, 200)
        let fx = m.step(AvioWindowEvent::Seek {
            target: 50,
            size: 10_000,
        });
        assert_eq!(fx, vec![AvioWindowEffect::Serve { len: 150 }]);
        assert_eq!(m.off(), 50);
        assert_eq!(m.stats().hits, 1);

        // Before OpenFinished: forward seek past end on Streaming is refused read-through -> Reopen with hop_open_bytes (64)
        let fx = m.step(AvioWindowEvent::Seek {
            target: 300,
            size: 10_000,
        });
        assert_eq!(
            fx,
            vec![AvioWindowEffect::Reopen {
                at: 300,
                last: Some(363),
            }]
        );
        // Window is NOT reset until Reopened arrives
        assert_eq!((m.base(), m.end(), m.off()), (0, 200, 50));

        // OpenFinished enables post-open read-through up to readthrough_max (512)
        m.step(AvioWindowEvent::OpenFinished);
        let fx = m.step(AvioWindowEvent::Seek {
            target: 700,
            size: 10_000,
        });
        assert_eq!(fx, vec![AvioWindowEffect::ReadThrough { to: 700 }]);

        // Past readthrough_max (512) -> Reopen with hop_play_bytes (128)
        let fx = m.step(AvioWindowEvent::Seek {
            target: 713,
            size: 10_000,
        });
        assert_eq!(
            fx,
            vec![AvioWindowEffect::Reopen {
                at: 713,
                last: Some(840),
            }]
        );
    }

    #[test]
    fn open_phase_allows_readthrough_only_inside_inflight_block() {
        let mut m = AvioWindowMachine::new(
            AvioWindowMode::DirectPlay,
            small_cfg(),
            AvioCursor::Block {
                at: 100,
                last: 199,
                delivered: 0,
            },
        );
        // target <= Block.last (199) during Opening -> ReadThrough
        let fx = m.step(AvioWindowEvent::Seek {
            target: 180,
            size: 10_000,
        });
        assert_eq!(fx, vec![AvioWindowEffect::ReadThrough { to: 180 }]);

        // target > Block.last during Opening -> Finish (remaining=100 <= 128) + Reopen with hop_open_bytes (64)
        let fx = m.step(AvioWindowEvent::Seek {
            target: 250,
            size: 10_000,
        });
        assert_eq!(
            fx,
            vec![
                AvioWindowEffect::Finish { max: 128 },
                AvioWindowEffect::Reopen {
                    at: 250,
                    last: Some(313),
                },
            ]
        );

        // Server that ignored `-M` (Block spanning to size - 1, remaining > finish_max):
        // must abandon + reopen, never read through a huge server-expanded block.
        let mut m_ign = AvioWindowMachine::new(
            AvioWindowMode::DirectPlay,
            small_cfg(),
            AvioCursor::Block {
                at: 100,
                last: 9_999,
                delivered: 10,
            },
        );
        let fx_ign = m_ign.step(AvioWindowEvent::Seek {
            target: 5_000,
            size: 10_000,
        });
        assert_eq!(
            fx_ign,
            vec![AvioWindowEffect::Reopen {
                at: 5_000,
                last: Some(5_063),
            }]
        );
    }

    #[test]
    fn continuation_doubles_then_promotes_to_streaming_after_stream_after() {
        let mut m = AvioWindowMachine::new(
            AvioWindowMode::DirectPlay,
            small_cfg(),
            AvioCursor::Streaming { at: 0 },
        );
        m.step(AvioWindowEvent::OpenFinished);
        // Seek reopen -> hop_play_bytes = 128 ([1000, 1127])
        let fx = m.step(AvioWindowEvent::Seek {
            target: 1000,
            size: 10_000,
        });
        assert_eq!(
            fx,
            vec![AvioWindowEffect::Reopen {
                at: 1000,
                last: Some(1127),
            }]
        );
        m.step(AvioWindowEvent::Reopened {
            at: 1000,
            last: Some(1127),
            dialled: Some(false),
            kind: ReopenKind::Seek,
        });
        // Receive 128 bytes -> run_len = 128 (< 512), ResponseEnded -> Done
        m.step(AvioWindowEvent::Received {
            len: 128,
            kind: ReceiveKind::Read,
        });
        m.step(AvioWindowEvent::Consumed { len: 128 });
        m.step(AvioWindowEvent::ResponseEnded);
        assert!(m.is_done());

        // 1st continuation doubles: 256 bytes [1128, 1383]
        assert_eq!(
            m.continuation(10_000),
            Some(AvioWindowEffect::Continue {
                at: 1128,
                last: Some(1383),
            })
        );
        let fx = m.step(AvioWindowEvent::Reopened {
            at: 1128,
            last: Some(1383),
            dialled: Some(false),
            kind: ReopenKind::Continue,
        });
        assert!(fx.is_empty(), "continuation at end keeps window");
        assert_eq!(m.base(), 1000);

        // Receive 256 bytes -> run_len = 384 (< 512), Done
        m.step(AvioWindowEvent::Received {
            len: 256,
            kind: ReceiveKind::Read,
        });
        m.step(AvioWindowEvent::Consumed { len: 256 });
        m.step(AvioWindowEvent::ResponseEnded);

        // 2nd continuation doubles: 512 bytes [1384, 1895]
        assert_eq!(
            m.continuation(10_000),
            Some(AvioWindowEffect::Continue {
                at: 1384,
                last: Some(1895),
            })
        );
        m.step(AvioWindowEvent::Reopened {
            at: 1384,
            last: Some(1895),
            dialled: Some(false),
            kind: ReopenKind::Continue,
        });
        m.step(AvioWindowEvent::Received {
            len: 512,
            kind: ReceiveKind::Read,
        });
        m.step(AvioWindowEvent::Consumed { len: 512 });
        m.step(AvioWindowEvent::ResponseEnded);

        // run_len = 896 >= stream_after (512) -> promotes to open-ended Streaming (last: None)
        assert_eq!(
            m.continuation(10_000),
            Some(AvioWindowEffect::Continue {
                at: 1896,
                last: None,
            })
        );
    }

    #[test]
    fn finish_vs_abandon_boundary_and_skipped_when_transport_failed() {
        // Remaining == finish_max (128) -> Finish emitted
        let mut m = AvioWindowMachine::new(
            AvioWindowMode::DirectPlay,
            small_cfg(),
            AvioCursor::Block {
                at: 100,
                last: 227,
                delivered: 10,
            },
        );
        let fx = m.step(AvioWindowEvent::Seek {
            target: 5000,
            size: 10_000,
        });
        assert_eq!(fx[0], AvioWindowEffect::Finish { max: 128 });

        // Remaining == 0 (last byte received, DONE pending) -> still emits Finish
        let mut m0 = AvioWindowMachine::new(
            AvioWindowMode::DirectPlay,
            small_cfg(),
            AvioCursor::Block {
                at: 228,
                last: 227,
                delivered: 128,
            },
        );
        let fx0 = m0.step(AvioWindowEvent::Seek {
            target: 5000,
            size: 10_000,
        });
        assert_eq!(fx0[0], AvioWindowEffect::Finish { max: 128 });

        // Remaining == finish_max + 1 (129) -> abandon (no Finish)
        let mut m_over = AvioWindowMachine::new(
            AvioWindowMode::DirectPlay,
            small_cfg(),
            AvioCursor::Block {
                at: 100,
                last: 228,
                delivered: 10,
            },
        );
        let fx_over = m_over.step(AvioWindowEvent::Seek {
            target: 5000,
            size: 10_000,
        });
        assert_eq!(
            fx_over,
            vec![AvioWindowEffect::Reopen {
                at: 5000,
                last: Some(5063),
            }]
        );

        // TransportFailed skips Finish even when remaining <= finish_max
        m.step(AvioWindowEvent::TransportFailed);
        let fx_fail = m.step(AvioWindowEvent::Seek {
            target: 5000,
            size: 10_000,
        });
        assert_eq!(
            fx_fail,
            vec![AvioWindowEffect::Reopen {
                at: 5000,
                last: Some(5063),
            }]
        );
    }

    #[test]
    fn last_byte_clipped_to_size_minus_one_and_eviction_never_drops_ahead() {
        let mut m = AvioWindowMachine::new(
            AvioWindowMode::DirectPlay,
            small_cfg(),
            AvioCursor::Streaming { at: 0 },
        );
        // Near EOF: last clipped to size - 1
        let fx = m.step(AvioWindowEvent::Seek {
            target: 990,
            size: 1000,
        });
        assert_eq!(
            fx,
            vec![AvioWindowEffect::Reopen {
                at: 990,
                last: Some(999),
            }]
        );

        // Receive 1500 bytes while off stays at 100 (ahead = 1400 > window_bytes 1024):
        // eviction may only drop [0, 100), never [off=100, end=1500).
        m.step(AvioWindowEvent::Received {
            len: 100,
            kind: ReceiveKind::Read,
        });
        m.step(AvioWindowEvent::Consumed { len: 100 });
        let fx = m.step(AvioWindowEvent::Received {
            len: 1400,
            kind: ReceiveKind::Drain,
        });
        assert_eq!(
            fx,
            vec![
                AvioWindowEffect::EvictTo { base: 100 },
                AvioWindowEffect::Append { len: 1400 },
            ]
        );
        assert_eq!((m.base(), m.off(), m.end()), (100, 100, 1500));
    }

    #[test]
    fn park_keeps_window_moves_failed_cursor_to_idle_and_reopen_failed_keeps_state() {
        let mut m = AvioWindowMachine::new(
            AvioWindowMode::DirectPlay,
            small_cfg(),
            AvioCursor::Streaming { at: 0 },
        );
        m.step(AvioWindowEvent::Received {
            len: 200,
            kind: ReceiveKind::Read,
        });
        m.step(AvioWindowEvent::Consumed { len: 50 });
        m.step(AvioWindowEvent::TransportFailed);
        assert_eq!(m.cursor(), AvioCursor::FailedStreaming { at: 200 });

        // Park at EOF keeps window [0, 200) and moves failed cursor -> Idle
        let fx = m.step(AvioWindowEvent::Seek {
            target: 500,
            size: 500,
        });
        assert_eq!(fx, vec![AvioWindowEffect::Park]);
        assert_eq!((m.base(), m.end(), m.off()), (0, 200, 500));
        assert_eq!(m.cursor(), AvioCursor::Idle);

        // Seek back into [0, 200) is a hit, cursor remains Idle so reaching end reconnects
        let fx = m.step(AvioWindowEvent::Seek {
            target: 80,
            size: 500,
        });
        assert_eq!(fx, vec![AvioWindowEffect::Serve { len: 120 }]);
        assert_eq!(m.off(), 80);
        assert_eq!(m.cursor(), AvioCursor::Idle);

        // ReopenFailed keeps window and off untouched, cursor -> Idle
        let fx = m.step(AvioWindowEvent::Seek {
            target: 400,
            size: 500,
        });
        assert_eq!(
            fx,
            vec![AvioWindowEffect::Reopen {
                at: 400,
                last: Some(463),
            }]
        );
        m.step(AvioWindowEvent::ReopenFailed);
        assert_eq!((m.base(), m.end(), m.off()), (0, 200, 80));
        assert_eq!(m.cursor(), AvioCursor::Idle);
    }

    #[test]
    fn zero_byte_response_ended_on_block_is_cut_not_done() {
        let mut m = AvioWindowMachine::new(
            AvioWindowMode::DirectPlay,
            small_cfg(),
            AvioCursor::Block {
                at: 4,
                last: 7,
                delivered: 0,
            },
        );
        m.step(AvioWindowEvent::ResponseEnded);
        assert!(!m.is_done(), "zero-byte block end must not become Done");
        assert_eq!(m.cursor(), AvioCursor::FailedBlock { at: 4, last: 7 });
        assert_eq!(m.continuation(8), None);
    }

    #[test]
    fn off_mode_reproduces_legacy_reopen_per_seek_and_ahead_only_buffer() {
        let mut w = AvioWindow::off();
        w.append(b"ABCDEFGH");
        assert_eq!(w.ahead(), 8);
        let mut dst = [0u8; 4];
        assert_eq!(w.serve(&mut dst), 4);
        assert_eq!(&dst, b"ABCD");
        assert_eq!(w.ahead(), 4);
        // Seek clears ahead buffer and reopens open-ended
        let fx = w.seek(2, 100);
        assert_eq!(
            fx,
            vec![
                AvioWindowEffect::Reset { at: 4 },
                AvioWindowEffect::Reopen { at: 2, last: None },
            ]
        );
        assert_eq!(w.ahead(), 0);
        assert_eq!(w.continuation(100), None);
        assert_eq!(w.heal_last(4, 100), None);
    }

    #[test]
    fn driver_serves_across_vecdeque_wrap_and_preserves_ring_bytes() {
        let mut w = AvioWindow::direct_play(AvioCursor::Streaming { at: 0 });
        let data: Vec<u8> = (0..1024usize).map(|i| (i.wrapping_mul(31) & 0xff) as u8).collect();
        w.append(&data[..512]);
        w.append(&data[512..]);
        let mut out = [0u8; 256];
        assert_eq!(w.serve(&mut out), 256);
        assert_eq!(&out[..], &data[..256]);
        // Seek back to 100 -> hit
        let fx = w.seek(100, 10_000);
        assert_eq!(fx, vec![AvioWindowEffect::Serve { len: 924 }]);
        let mut out2 = [0u8; 300];
        assert_eq!(w.serve(&mut out2), 300);
        assert_eq!(&out2[..], &data[100..400]);
    }

    #[test]
    fn driver_evicts_before_append_keeping_vecdeque_capacity_bounded() {
        let mut w = AvioWindow::direct_play(AvioCursor::Streaming { at: 0 });
        let chunk = vec![0xA5u8; 64 * 1024];
        // Stream 12 MiB (> 8 MiB WINDOW_BYTES) in 64 KiB reads.
        for _ in 0..(12 * 1024 / 64) {
            w.record_read(&chunk);
        }
        assert_eq!(w.end(), 12 * 1024 * 1024);
        assert_eq!(w.base(), 4 * 1024 * 1024);
        assert_eq!(w.buf.len(), WINDOW_BYTES);
        assert!(
            w.buf.capacity() <= WINDOW_BYTES,
            "VecDeque capacity {} must not double past WINDOW_BYTES ({WINDOW_BYTES})",
            w.buf.capacity()
        );
    }
}
