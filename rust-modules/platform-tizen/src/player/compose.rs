//! The Tizen media composition: what replaces `host::NO_MEDIA` when this crate is built with
//! `uri` and/or `play-feed`.
//!
//! [`MEDIA`] is the platform's [`MediaBoot`]: no early init (neither ES+ nor bundled FFmpeg boots
//! at app startup — FFmpeg loads lazily on the first Feed `open()`), and a `compose` that wires:
//! - [`EsPlusSink`] first via [`host::compose_feed_with`] when `play-feed` is enabled;
//! - [`TizenUriDriver`] second over the hosted contract when `uri` is enabled, returning its
//!   `ResolvePort` only when the adapter accepted the driver.
//!
//! When both `uri` and `play-feed` are enabled, `adapter.composed_backends()` becomes
//! [`BackendSet::BOTH`](plx_playback_contract::BackendSet::BOTH). A controlled run (replay or
//! scripted Home) touches no native port and installs nothing (`BackendSet::NONE`).
#[cfg(feature = "uri")]
use super::driver::{TizenUriDriver, Timing, CAPS};
#[cfg(feature = "play-feed")]
use super::feed::run::EsPlusSink;
#[cfg(feature = "uri")]
use super::port::{HostPlayer, HostedPlayer};
#[cfg(feature = "uri")]
use super::qualifier::TizenQualifier;
use plx_base::eventlog::log;
use plx_media::player::adapter::PlayerAdapter;
#[cfg(feature = "uri")]
use plx_media::route::uri_preflight::{ProductEvidence, ResolvePort};
#[cfg(feature = "play-feed")]
use plx_playback_contract::packet_sink::PacketSink;
#[cfg(feature = "uri")]
use plx_playback_contract::uri::{DisplayReadiness, UriDriver};
use plxnative_modules::host::{self, Composition, MainThread, MediaBoot};
use std::sync::Arc;

/// The platform's media boot.
pub(crate) const MEDIA: MediaBoot = MediaBoot { early_init: no_early_init, compose };

fn no_early_init(_: &MainThread) {}

fn compose(adapter: &mut PlayerAdapter, controlled: bool) -> Composition {
    if controlled {
        return Composition::default();
    }
    #[cfg(feature = "play-feed")]
    let feed_sink: Option<Arc<dyn PacketSink>> = Some(Arc::new(EsPlusSink::new()));
    #[cfg(not(feature = "play-feed"))]
    let feed_sink = ();

    #[cfg(feature = "uri")]
    return compose_with(adapter, feed_sink, Some(HostedPlayer::new(&crate::HOSTED)));
    #[cfg(not(feature = "uri"))]
    return compose_with_feed(adapter, feed_sink);
}

#[cfg(feature = "play-feed")]
fn compose_feed_sink(adapter: &mut PlayerAdapter, sink: Arc<dyn PacketSink>) {
    host::compose_feed_with(adapter, Some(sink));
    if adapter.composed_backends().feed {
        log("feed: ES+ packet sink composed");
    } else {
        log("feed: ES+ packet sink installation refused");
    }
}

#[cfg(all(feature = "play-feed", not(feature = "uri")))]
pub(crate) fn compose_with_feed(adapter: &mut PlayerAdapter, feed_sink: Option<Arc<dyn PacketSink>>) -> Composition {
    if let Some(sink) = feed_sink {
        compose_feed_sink(adapter, sink);
    } else {
        host::compose_feed_with(adapter, None);
    }
    Composition::default()
}

/// URI-only composition over `port`: used by existing URI composition tests in `player::tests`.
#[cfg(all(test, feature = "uri"))]
pub(crate) fn compose_over<P: HostPlayer + 'static>(
    adapter: &mut PlayerAdapter,
    controlled: bool,
    port: P,
) -> Composition {
    if controlled {
        return Composition::default();
    }
    install_uri_port(adapter, port)
}

/// Combined Feed + URI composition over injected sink/port: Feed FIRST (`host::compose_feed_with`),
/// then URI (`install_uri_port`), so `BackendSet::BOTH` installs cleanly without rejecting either.
#[cfg(feature = "uri")]
pub(crate) fn compose_with<P: HostPlayer + 'static>(
    adapter: &mut PlayerAdapter,
    #[cfg(feature = "play-feed")] feed_sink: Option<Arc<dyn PacketSink>>,
    #[cfg(not(feature = "play-feed"))] _feed_sink: (),
    uri_port: Option<P>,
) -> Composition {
    #[cfg(feature = "play-feed")]
    if let Some(sink) = feed_sink {
        compose_feed_sink(adapter, sink);
    } else {
        host::compose_feed_with(adapter, None);
    }
    #[cfg(not(feature = "play-feed"))]
    host::compose_feed_with(adapter, None);

    match uri_port {
        Some(port) => install_uri_port(adapter, port),
        None => Composition::default(),
    }
}

#[cfg(feature = "uri")]
fn install_uri_port<P: HostPlayer + 'static>(adapter: &mut PlayerAdapter, port: P) -> Composition {
    if let Err(why) = port.offered() {
        log(&format!("uri: no Tizen driver installed: {why}"));
        return Composition::default();
    }
    let driver = TizenUriDriver::new(port, Timing::PRODUCT);
    let display = driver.display();
    if adapter.install_uri_driver(Box::new(driver)).is_err() {
        log("uri: Tizen driver installation refused");
        return Composition::default();
    }
    let state = match display.readiness {
        DisplayReadiness::Ready => "ready".to_owned(),
        DisplayReadiness::NotReady(why) => format!("unavailable ({})", why.log_name()),
    };
    log(&format!("uri: display path={} {state}", display.tag));
    // The driver certifies itself: it is the platform's only path, so what it can call is what it certifies.
    let evidence = ProductEvidence { display, callable: CAPS, certified: CAPS };
    Composition { resolver: Some(ResolvePort::new(evidence, Arc::new(TizenQualifier))) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plx_playback_contract::BackendSet;

    fn mt() -> MainThread {
        // SAFETY: host unit test thread stands in for the main loop thread.
        unsafe { MainThread::assume() }
    }

    #[cfg(feature = "uri")]
    mod uri_fake {
        use super::super::super::port::{HostPlayer, Refusal, Verb};
        use crate::host_abi::{HostCue, PlayerEvent};
        use crate::hosted::Drained;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        pub struct FakeUriPort {
            pub unavailable: Option<&'static str>,
            pub verbs: Arc<Mutex<Vec<(u32, Verb)>>>,
        }

        impl HostPlayer for FakeUriPort {
            fn offered(&self) -> Result<(), &'static str> {
                self.unavailable.map_or(Ok(()), Err)
            }
            fn open(&mut self, _epoch: u32, _uri: &str, _area: [i32; 4]) -> Result<(), Refusal> {
                Ok(())
            }
            fn verb(&mut self, epoch: u32, verb: Verb) -> Result<(), Refusal> {
                self.verbs.lock().unwrap().push((epoch, verb));
                Ok(())
            }
            fn drain(&mut self, _out: &mut Vec<PlayerEvent>) -> Drained {
                Drained::default()
            }
            fn drain_cues(&mut self, _out: &mut Vec<HostCue>) -> usize {
                0
            }
            fn now_ms(&self) -> u64 {
                0
            }
        }
    }

    #[cfg(feature = "play-feed")]
    mod feed_stub {
        use crate::espp::{
            self, ApiLoadError, ApiReady, AudioStreamInfo, DisplayBindResult, EsHandle, EsPacket,
            EsPlusOps, VideoStreamInfo,
        };
        use std::ffi::{c_int, c_void};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Mutex};
        use std::time::Duration;

        pub struct StubEsPlusOps {
            pub boot_ffmpeg_calls: AtomicUsize,
            pub boot_ffmpeg_ok: AtomicBool,
            pub load_calls: AtomicUsize,
            pub create_calls: AtomicUsize,
            pub destroy_calls: AtomicUsize,
            pub bind_areas: Mutex<Vec<[c_int; 4]>>,
            pub user_ptrs: Mutex<Vec<usize>>,
            pub seek_targets: Mutex<Vec<u64>>,
        }

        impl StubEsPlusOps {
            pub fn new() -> Self {
                Self {
                    boot_ffmpeg_calls: AtomicUsize::new(0),
                    boot_ffmpeg_ok: AtomicBool::new(true),
                    load_calls: AtomicUsize::new(0),
                    create_calls: AtomicUsize::new(0),
                    destroy_calls: AtomicUsize::new(0),
                    bind_areas: Mutex::new(Vec::new()),
                    user_ptrs: Mutex::new(Vec::new()),
                    seek_targets: Mutex::new(Vec::new()),
                }
            }

            pub fn last_user(&self) -> usize {
                *self.user_ptrs.lock().unwrap().last().expect("registered user_data")
            }
        }

        impl EsPlusOps for StubEsPlusOps {
            fn load_api(&self) -> Result<ApiReady, ApiLoadError> {
                self.load_calls.fetch_add(1, Ordering::AcqRel);
                Ok(ApiReady {
                    api_detail: "stub".into(),
                    layout_detail: "stub".into(),
                    first_frame: true,
                })
            }
            fn create(&self) -> EsHandle {
                let n = self.create_calls.fetch_add(1, Ordering::AcqRel) + 1;
                EsHandle(n)
            }
            fn register_callbacks(
                &self,
                _h: EsHandle,
                user: usize,
                _first_frame: bool,
            ) -> Result<(), (&'static str, c_int)> {
                self.user_ptrs.lock().unwrap().push(user);
                Ok(())
            }
            fn open(&self, _h: EsHandle) -> c_int {
                0
            }
            fn bind_display(&self, _h: EsHandle, area: [c_int; 4], _wait: Duration) -> DisplayBindResult {
                self.bind_areas.lock().unwrap().push(area);
                DisplayBindResult::Bound { rc: 0, mode: 0 }
            }
            fn set_video_stream_info(&self, _h: EsHandle, _info: &mut VideoStreamInfo) -> c_int {
                0
            }
            fn set_audio_stream_info(&self, _h: EsHandle, _info: &mut AudioStreamInfo) -> c_int {
                0
            }
            fn prepare_async(&self, _h: EsHandle) -> c_int {
                0
            }
            fn submit_packet(&self, _h: EsHandle, _pkt: &mut EsPacket) -> c_int {
                espp::SUBMIT_SUCCESS
            }
            fn submit_eos_packet(&self, _h: EsHandle, _stream_type: c_int) -> c_int {
                espp::SUBMIT_SUCCESS
            }
            fn start(&self, _h: EsHandle) -> c_int {
                0
            }
            fn pause(&self, _h: EsHandle) -> c_int {
                0
            }
            fn resume(&self, _h: EsHandle) -> c_int {
                0
            }
            fn seek(&self, _h: EsHandle, ms: u64) -> c_int {
                self.seek_targets.lock().unwrap().push(ms);
                0
            }
            fn get_playing_time(&self, _h: EsHandle, ms: &mut u64) -> c_int {
                *ms = 0;
                0
            }
            fn stop(&self, _h: EsHandle) -> c_int {
                0
            }
            fn close(&self, _h: EsHandle) -> c_int {
                0
            }
            fn destroy(&self, _h: EsHandle) -> c_int {
                self.destroy_calls.fetch_add(1, Ordering::AcqRel);
                0
            }
            fn boot_ffmpeg(&self) -> bool {
                self.boot_ffmpeg_calls.fetch_add(1, Ordering::AcqRel);
                self.boot_ffmpeg_ok.load(Ordering::Acquire)
            }
        }

        pub unsafe fn post_ready_and_prepared(user: usize) {
            unsafe {
                espp::on_ready_to_prepare(espp::STREAM_VIDEO, user as *mut c_void);
                espp::on_ready_to_prepare(espp::STREAM_AUDIO, user as *mut c_void);
                espp::on_prepare_done(true, user as *mut c_void);
            }
        }
    }

    #[test]
    fn early_init_and_compose_never_boot_ffmpeg() {
        let log_text = plx_base::eventlog::with_private_log(|| {
            let m = mt();
            (MEDIA.early_init)(&m);
            let mut adapter = PlayerAdapter::new(m);
            let _ = (MEDIA.compose)(&mut adapter, false);
            std::fs::read_to_string(plx_base::eventlog::events_log()).unwrap_or_default()
        });
        assert!(
            !log_text.contains("ff: "),
            "Tizen early_init/compose must keep FFmpeg lazy until first Feed open: {log_text}"
        );
    }

    #[test]
    fn controlled_run_composes_no_backends_and_no_resolver() {
        let m = mt();
        let mut adapter = PlayerAdapter::new(m);
        let composed = (MEDIA.compose)(&mut adapter, true);
        assert!(composed.resolver.is_none());
        assert_eq!(adapter.composed_backends(), BackendSet::NONE);
    }

    #[cfg(all(feature = "uri", feature = "play-feed"))]
    #[test]
    fn compose_installs_both_feed_and_uri_backends_when_both_enabled() {
        use std::sync::atomic::Ordering;
        let m = mt();
        let ops = Arc::new(feed_stub::StubEsPlusOps::new());
        let sink: Arc<dyn PacketSink> = Arc::new(EsPlusSink::with_ops(ops.clone()));
        let mut adapter = PlayerAdapter::new(m);
        let composed = compose_with(&mut adapter, Some(sink), Some(uri_fake::FakeUriPort::default()));
        assert!(composed.resolver.is_some());
        assert_eq!(adapter.composed_backends(), BackendSet::BOTH);
        assert_eq!(ops.boot_ffmpeg_calls.load(Ordering::Acquire), 0, "compose must not boot FFmpeg");
        assert_eq!(ops.load_calls.load(Ordering::Acquire), 0, "compose must not load ES+ player");
    }

    #[cfg(all(feature = "play-feed", not(feature = "uri")))]
    #[test]
    fn feed_only_build_composes_feed_without_uri_resolver() {
        use std::sync::atomic::Ordering;
        let m = mt();
        let ops = Arc::new(feed_stub::StubEsPlusOps::new());
        let sink: Arc<dyn PacketSink> = Arc::new(EsPlusSink::with_ops(ops.clone()));
        let mut adapter = PlayerAdapter::new(m);
        let composed = compose_with_feed(&mut adapter, Some(sink));
        assert!(composed.resolver.is_none());
        assert_eq!(adapter.composed_backends(), BackendSet::FEED);
        assert_eq!(ops.boot_ffmpeg_calls.load(Ordering::Acquire), 0);
    }

    #[cfg(all(feature = "uri", not(feature = "play-feed")))]
    #[test]
    fn uri_only_build_composes_uri_without_feed() {
        let m = mt();
        let mut adapter = PlayerAdapter::new(m);
        let composed = compose_with(&mut adapter, (), Some(uri_fake::FakeUriPort::default()));
        assert!(composed.resolver.is_some());
        assert_eq!(adapter.composed_backends(), BackendSet::URI);
    }

    #[cfg(feature = "play-feed")]
    #[test]
    fn feed_hole_straight_alpha_and_lazy_boot_on_open_plus_home_suspend_resume() {
        use crate::hosted::{Hosted, Input};
        use plx_playback_contract::packet_sink::{
            DisplayKind, OpenAnswer, ReleaseOutcome, ReleaseTail, ReleaseTicket, SinkEpoch,
            SinkPhase, Timestamp, Verb,
        };
        use plx_playback_contract::packet_sink_fake::{sample_session_open, sample_stream_config};
        use plxnative_modules::host::{Action, Edge, EventSink, Lifecycle, PointerEdge, RawKey};
        use std::sync::atomic::Ordering;
        use std::task::Poll;
        use std::time::Duration;

        // 1) EsPlusSink reports hardware video hole + straight alpha pass (`W12b-2` hole check).
        let ops = Arc::new(feed_stub::StubEsPlusOps::new());
        let sink = EsPlusSink::with_ops(ops.clone());
        assert_eq!(
            sink.traits().display,
            DisplayKind::HardwarePlane { hole: true, straight_alpha: true },
            "Tizen ES+ must advertise HardwarePlane(hole=true, straight_alpha=true) for (0,0,0,0) clear + straight alpha"
        );
        assert_eq!(ops.boot_ffmpeg_calls.load(Ordering::Acquire), 0, "no FFmpeg boot before first open");

        // 2) First open lazily boots FFmpeg once, loads ES+, configures, and reaches Presenting.
        let m = mt();
        let mut session = sample_session_open();
        session.start = Timestamp(12_345_000_000);
        assert_eq!(sink.open(&m, &session, SinkEpoch(1)), OpenAnswer::Started);
        assert!(sink.wait_idle(Duration::from_secs(2)));
        assert_eq!(ops.boot_ffmpeg_calls.load(Ordering::Acquire), 1, "lazy FFmpeg boot runs on first open");
        assert_eq!(ops.load_calls.load(Ordering::Acquire), 1);

        let user = ops.last_user();
        let cfg = sample_stream_config(sink.traits());
        assert_eq!(sink.configure(&m, &cfg), Verb::Ok);
        assert!(sink.wait_idle(Duration::from_secs(2)));
        // SAFETY: `user` lives until release/destroy completes.
        unsafe { feed_stub::post_ready_and_prepared(user) };
        assert!(sink.wait_idle(Duration::from_secs(2)));
        assert_eq!(sink.start(&m), Verb::Ok);
        assert!(sink.wait_idle(Duration::from_secs(2)));
        assert_eq!(sink.phase(), SinkPhase::Presenting);
        assert_eq!(*ops.bind_areas.lock().unwrap(), vec![crate::espp::DEFAULT_DISPLAY_AREA]);

        // 3) Hosted Home suspend/resume delivers DidBackground -> DidForeground once per edge,
        //    and EsPlusSink tears down on Suspend and cleanly reopens at the saved position.
        #[derive(Default)]
        struct Rec(Vec<Lifecycle>);
        impl EventSink for Rec {
            fn key(&mut self, _: Option<Action>, _: Option<RawKey>, _: Edge) -> bool {
                true
            }
            fn text(&mut self, _: &str) {}
            fn keyboard_dismissed(&mut self) {}
            fn pointer(&mut self, _: f32, _: f32, _: PointerEdge) {}
            fn wheel(&mut self, _: i32) {}
            fn lifecycle(&mut self, edge: Lifecycle) {
                self.0.push(edge);
            }
            fn quit(&mut self) {}
        }

        let hosted = Hosted::new();
        hosted.set_running_for_test(true);
        assert_eq!(hosted.push(Input::Pause), Ok(()));
        assert_eq!(sink.release(ReleaseTicket::issue(&m)), ReleaseOutcome::Released);
        assert!(sink.wait_idle(Duration::from_secs(2)));
        assert_eq!(sink.finish_release(&m), Poll::Ready(ReleaseTail::Done));
        assert_eq!(ops.destroy_calls.load(Ordering::Acquire), 1, "Suspend must destroy the ES+ handle");
        assert_eq!(sink.phase(), SinkPhase::Idle);

        assert_eq!(hosted.push(Input::Resume), Ok(()));
        let mut rec = Rec::default();
        hosted.deliver(&mut rec);
        assert_eq!(rec.0, [Lifecycle::DidBackground, Lifecycle::DidForeground]);
        plx_base::task::watchdog::arm();

        // Foreground resume reopens at the saved position (same idle->Presenting path).
        let mut resume_session = sample_session_open();
        resume_session.start = Timestamp(45_000_000_000);
        assert_eq!(sink.open(&m, &resume_session, SinkEpoch(2)), OpenAnswer::Started);
        assert!(sink.wait_idle(Duration::from_secs(2)));
        assert_eq!(ops.create_calls.load(Ordering::Acquire), 2, "Resume opens a fresh ES+ handle");
        assert_eq!(sink.release(ReleaseTicket::issue(&m)), ReleaseOutcome::Released);
        assert!(sink.wait_idle(Duration::from_secs(2)));
        assert_eq!(sink.finish_release(&m), Poll::Ready(ReleaseTail::Done));
    }
}
