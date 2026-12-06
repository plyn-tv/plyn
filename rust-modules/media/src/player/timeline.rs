//! One playback attempt's periodic PMS reporter. The adapter owns this resource; the backend
//! publishes normalized content-time samples to it. The worker never reads SHARED, TX, FEED_SHARED, FEED_TX or an
//! Engine, and the existing route lease still rejects a retired or hybrid projection.
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::route::{RouteStartAttempt, TimelineLease};

const REPORT_INTERVAL: Duration = Duration::from_secs(10);
const URGENT_DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct TimelineSnapshot {
    pub state: plx_plex::plex::TimelineState,
    pub time_ms: i64,
    pub duration_ms: i64,
}

impl TimelineSnapshot {
    /// Backend clocks are nanoseconds. A missing duration is not a reportable sample.
    pub fn from_content_ns(time_ns: i64, duration_ns: i64, paused: bool) -> Option<Self> {
        (duration_ns > 0).then_some(Self {
            state: if paused { plx_plex::plex::TimelineState::Paused } else { plx_plex::plex::TimelineState::Playing },
            time_ms: time_ns / 1_000_000,
            duration_ms: duration_ns / 1_000_000,
        })
    }

    pub fn from_feed(readout: &super::readout::PlayerReadout, duration_ns: i64, live: bool, viewer_paused: bool) -> Option<Self> {
        if readout.unconfirmed_seek_target().is_some() {
            return None;
        }
        if live {
            return Some(Self { state: plx_plex::plex::TimelineState::Playing,
                time_ms: readout.raw().playpos_ns / 1_000_000, duration_ms: 0 });
        }
        Self::from_content_ns(readout.raw().playpos_ns, duration_ns, viewer_paused)
    }
}

struct MailboxState {
    stopped: bool,
    latest: Option<TimelineSnapshot>,
    last_reported_state: Option<plx_plex::plex::TimelineState>,
    urgent: bool,
    last_sent_at: Option<Instant>,
}

/// A reporter's private stop and sample mailbox. Resetting a later Engine cannot clear it.
pub(super) struct ReportStop {
    state: Mutex<MailboxState>,
    changed: Condvar,
}

impl ReportStop {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MailboxState {
                stopped: false,
                latest: None,
                last_reported_state: None,
                urgent: false,
                last_sent_at: None,
            }),
            changed: Condvar::new(),
        })
    }

    fn publish(&self, snapshot: Option<TimelineSnapshot>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stopped {
            return;
        }
        let prev_state = state
            .latest
            .map(|s| s.state)
            .or(state.last_reported_state);
        let state_changed = matches!(
            (prev_state, snapshot.map(|s| s.state)),
            (Some(prev), Some(next)) if prev != next
        );
        let had_sample = state.latest.is_some();
        state.latest = snapshot;
        if state_changed {
            state.urgent = true;
        }
        if state_changed || (state.urgent && !had_sample && state.latest.is_some()) {
            self.changed.notify_all();
        }
    }

    fn nudge(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.stopped {
            state.urgent = true;
            self.changed.notify_all();
        }
    }

    fn clear_and_nudge(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.stopped {
            state.latest = None;
            state.urgent = true;
        }
    }

    fn stop(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let urgent = state.urgent;
        state.stopped = true;
        self.changed.notify_all();
        urgent
    }

    /// Consume the latest sample on `interval` or earlier when a state transition / explicit nudge
    /// arrives (subject to `debounce`). `None` means stopped; `Some(None)` means no fresh
    /// evidence arrived, so a stalled pump cannot repeat an old playhead.
    fn wait_sample(&self, interval: Duration) -> Option<Option<TimelineSnapshot>> {
        self.wait_sample_with(interval, URGENT_DEBOUNCE)
    }

    fn wait_sample_with(
        &self,
        interval: Duration,
        debounce: Duration,
    ) -> Option<Option<TimelineSnapshot>> {
        let periodic_deadline = Instant::now() + interval;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.stopped {
                return None;
            }
            let now = Instant::now();
            if now >= periodic_deadline {
                let sample = state.latest.take();
                if let Some(s) = sample {
                    state.urgent = false;
                    state.last_reported_state = Some(s.state);
                    state.last_sent_at = Some(now);
                }
                return Some(sample);
            }
            if state.urgent && state.latest.is_some() {
                let urgent_ready_at = state.last_sent_at.map_or(now, |t| t + debounce);
                if now >= urgent_ready_at {
                    state.urgent = false;
                    let sample = state.latest.take();
                    if let Some(s) = sample {
                        state.last_reported_state = Some(s.state);
                        state.last_sent_at = Some(now);
                    }
                    return Some(sample);
                }
                let wait = urgent_ready_at
                    .min(periodic_deadline)
                    .saturating_duration_since(now);
                state = self
                    .changed
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                continue;
            }
            state = self
                .changed
                .wait_timeout(state, periodic_deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

pub(super) struct TimelineRunner {
    attempt: RouteStartAttempt,
    stop: Arc<ReportStop>,
    thread: JoinHandle<()>,
}

impl TimelineRunner {
    pub fn start(attempt: RouteStartAttempt, lease: TimelineLease) -> Option<Self> {
        let stop = ReportStop::new();
        let worker = stop.clone();
        let thread = plx_base::task::spawn("timeline", move || timeline_thread(lease, worker))?;
        Some(Self { attempt, stop, thread })
    }

    pub fn attempt(&self) -> RouteStartAttempt { self.attempt }

    pub fn publish(&self, attempt: RouteStartAttempt, snapshot: Option<TimelineSnapshot>) {
        if self.attempt == attempt { self.stop.publish(snapshot); }
    }

    #[allow(dead_code)]
    pub fn nudge(&self, attempt: RouteStartAttempt) {
        if self.attempt == attempt { self.stop.nudge(); }
    }

    pub fn nudge_active(&self) {
        self.stop.nudge();
    }

    pub fn nudge_after_seek(&self) {
        self.stop.clear_and_nudge();
    }

    /// The handle goes to route::scrobble_stop on a real stop so final `stopped` is ordered
    /// after a possibly in-flight periodic POST, without joining on the frame thread.
    /// Returns whether an unconfirmed urgent wake (e.g. a reload-based seek) was still pending.
    pub fn stop(self) -> (JoinHandle<()>, bool) {
        let urgent = self.stop.stop();
        (self.thread, urgent)
    }
}

fn timeline_thread(lease: TimelineLease, stop: Arc<ReportStop>) {
    loop {
        let Some(sample) = stop.wait_sample(REPORT_INTERVAL) else { return; };
        let Some(sample) = sample else { continue; };
        if !crate::route::report_timeline(&lease, sample.state, sample.time_ms, sample.duration_ms) {
            return;
        }
        super::log(&format!("timeline {} t={}s/{}s", sample.state.as_str(), sample.time_ms / 1000, sample.duration_ms / 1000));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_feed_reports_progress_without_inventing_a_duration() {
        use super::super::readout::{PlayerReadout, ReadoutEvent};
        use plx_playback_contract::feed::FeedRaw;
        let mut readout = PlayerReadout::IDLE;
        readout.step(ReadoutEvent::FactsIngested(FeedRaw {
            playpos_ns: 12_000_000_000, frames: 1, ..FeedRaw::IDLE
        }));
        assert!(TimelineSnapshot::from_feed(&readout, 0, false, false).is_none());
        for duration in [0, 120_000_000_000] {
            let sample = TimelineSnapshot::from_feed(&readout, duration, true, false).unwrap();
            assert_eq!((sample.time_ms, sample.duration_ms), (12_000, 0));
            assert!(sample.state == plx_plex::plex::TimelineState::Playing);
        }
        assert!(!super::super::readout::stream_ended(12_000_000_000, 0, false));
    }

    #[test]
    fn a_seek_reports_no_progress_until_the_replacement_reports_its_position() {
        use super::super::readout::{PlayerReadout, ReadoutEvent};
        use plx_playback_contract::feed::FeedRaw;

        const TARGET: i64 = 2_118_000_000_000;
        const DURATION: i64 = 7_836_454_000_000;
        let mut readout = PlayerReadout::IDLE;
        readout.step(ReadoutEvent::SeekRequested { target_ns: TARGET, display_ns: TARGET });
        readout.step(ReadoutEvent::SeekTaken);
        readout.step(ReadoutEvent::FactsIngested(FeedRaw {
            playpos_ns: 9_467_000_000, frames: 3, ..FeedRaw::IDLE
        }));
        assert!(TimelineSnapshot::from_feed(&readout, DURATION, false, false).is_none());
        assert_eq!(readout.unconfirmed_seek_target(), Some(TARGET));

        readout.step(ReadoutEvent::SessionReset);
        readout.step(ReadoutEvent::ReloadSeek { target_ns: TARGET });
        readout.step(ReadoutEvent::FactsIngested(FeedRaw { playpos_ns: TARGET, ..FeedRaw::IDLE }));
        assert!(TimelineSnapshot::from_feed(&readout, DURATION, false, false).is_none(), "the seeded target is not a report");
        assert_eq!(readout.unconfirmed_seek_target(), Some(TARGET), "stopping here still saves the seek target");

        readout.step(ReadoutEvent::FactsIngested(FeedRaw {
            playpos_ns: TARGET - 5_000_000_000, frames: 1, ..FeedRaw::IDLE
        }));
        assert_eq!(readout.unconfirmed_seek_target(), None);
        assert_eq!(TimelineSnapshot::from_feed(&readout, DURATION, false, false).unwrap().time_ms, 2_113_000);

        // Even when raw readout.paused() is set by a claim hold, viewer_paused=false reports Playing.
        readout.step(ReadoutEvent::CommitPaused { paused: true });
        assert!(
            TimelineSnapshot::from_feed(&readout, DURATION, false, false)
                .unwrap()
                .state
                == plx_plex::plex::TimelineState::Playing
        );
        assert!(
            TimelineSnapshot::from_feed(&readout, DURATION, false, true)
                .unwrap()
                .state
                == plx_plex::plex::TimelineState::Paused
        );
    }

    #[test]
    fn mailbox_keeps_the_latest_normalized_sample_and_stop_is_sticky() {
        let mail = ReportStop::new();
        let first = TimelineSnapshot::from_content_ns(4_000_000_000, 40_000_000_000, false).unwrap();
        let last = TimelineSnapshot::from_content_ns(9_000_000_000, 40_000_000_000, true).unwrap();
        mail.publish(Some(first));
        mail.publish(Some(last));
        assert!(mail.state.lock().unwrap().latest == Some(last));
        mail.publish(None);
        assert!(mail.state.lock().unwrap().latest.is_none(), "missing duration clears the prior sample");
        mail.publish(Some(last));
        assert!(mail.wait_sample(Duration::ZERO).is_some_and(|sample| sample == Some(last)));
        assert!(mail.wait_sample(Duration::ZERO).is_some_and(|sample| sample.is_none()),
            "no new backend evidence must not repeat the prior playhead");
        mail.publish(Some(last));
        mail.stop();
        mail.publish(Some(first));
        assert!(mail.state.lock().unwrap().latest == Some(last));
        assert!(mail.wait_sample(Duration::ZERO).is_none());
        assert!(TimelineSnapshot::from_content_ns(0, 0, false).is_none());
    }

    #[test]
    fn state_edge_wakes_before_periodic_interval() {
        let mail = ReportStop::new();
        let playing = TimelineSnapshot::from_content_ns(4_000_000_000, 40_000_000_000, false).unwrap();
        let paused = TimelineSnapshot::from_content_ns(5_000_000_000, 40_000_000_000, true).unwrap();
        mail.publish(Some(playing));
        assert!(mail.wait_sample_with(Duration::ZERO, Duration::from_millis(5)) == Some(Some(playing)));

        let mail_worker = mail.clone();
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            mail_worker.wait_sample_with(Duration::from_secs(10), Duration::from_millis(5))
        });
        std::thread::sleep(Duration::from_millis(15));
        mail.publish(Some(paused));
        let got = handle.join().unwrap();
        assert!(got == Some(Some(paused)));
        assert!(started.elapsed() < Duration::from_millis(500), "state edge must wake long before 10 s");
    }

    #[test]
    fn nudge_waits_for_confirmed_sample_and_respects_debounce() {
        let mail = ReportStop::new();
        let initial = TimelineSnapshot::from_content_ns(1_000_000_000, 40_000_000_000, false).unwrap();
        let seeked = TimelineSnapshot::from_content_ns(20_000_000_000, 40_000_000_000, false).unwrap();
        let paused = TimelineSnapshot::from_content_ns(20_500_000_000, 40_000_000_000, true).unwrap();

        mail.publish(Some(initial));
        assert!(mail.wait_sample_with(Duration::ZERO, Duration::from_millis(10)) == Some(Some(initial)));

        // Seek begins: sample temporarily clears (`None`), then nudge is armed before confirmation lands.
        mail.publish(None);
        mail.nudge();

        let mail_worker = mail.clone();
        let t0 = Instant::now();
        let handle = std::thread::spawn(move || {
            mail_worker.wait_sample_with(Duration::from_secs(10), Duration::from_millis(10))
        });
        std::thread::sleep(Duration::from_millis(15));
        mail.publish(Some(seeked));
        assert!(handle.join().unwrap() == Some(Some(seeked)));
        assert!(t0.elapsed() < Duration::from_millis(500), "confirmed sample wakes nudged wait immediately");

        // A second state edge immediately afterwards is held until the debounce window elapses.
        let t1 = Instant::now();
        let debounce = Duration::from_millis(45);
        mail.publish(Some(paused));
        assert!(mail.wait_sample_with(Duration::from_secs(10), debounce) == Some(Some(paused)));
        assert!(t1.elapsed() >= Duration::from_millis(30), "urgent send respects debounce window");
    }

    #[test]
    fn clear_and_nudge_drops_stale_pre_seek_sample_until_confirmation_lands() {
        let mail = ReportStop::new();
        let pre_seek = TimelineSnapshot::from_content_ns(2_000_000_000, 40_000_000_000, false).unwrap();
        let post_seek = TimelineSnapshot::from_content_ns(25_000_000_000, 40_000_000_000, false).unwrap();

        mail.publish(Some(pre_seek));
        mail.clear_and_nudge();

        let mail_worker = mail.clone();
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            mail_worker.wait_sample_with(Duration::from_secs(10), Duration::from_millis(10))
        });
        std::thread::sleep(Duration::from_millis(25));
        mail.publish(Some(post_seek));
        assert!(handle.join().unwrap() == Some(Some(post_seek)));
        assert!(started.elapsed() < Duration::from_millis(500), "confirmed post-seek sample wakes immediately without leaking pre-seek sample");
    }

    #[test]
    fn periodic_deadline_with_empty_sample_preserves_urgent_for_post_seek_sample() {
        let mail = ReportStop::new();
        let initial = TimelineSnapshot::from_content_ns(1_000_000_000, 40_000_000_000, false).unwrap();
        let post_seek = TimelineSnapshot::from_content_ns(30_000_000_000, 40_000_000_000, false).unwrap();

        mail.publish(Some(initial));
        assert!(mail.wait_sample_with(Duration::ZERO, Duration::from_millis(5)) == Some(Some(initial)));

        mail.clear_and_nudge();
        // Periodic deadline expires while the seek is still settling (`latest == None`).
        assert!(mail.wait_sample_with(Duration::ZERO, Duration::from_millis(5)) == Some(None));

        let mail_worker = mail.clone();
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            mail_worker.wait_sample_with(Duration::from_secs(10), Duration::from_millis(5))
        });
        std::thread::sleep(Duration::from_millis(15));
        mail.publish(Some(post_seek));
        assert!(handle.join().unwrap() == Some(Some(post_seek)));
        assert!(started.elapsed() < Duration::from_millis(500), "same-state post-seek sample must still wake urgently after an empty periodic tick");
    }
}
