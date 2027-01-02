//! Callback-level trace and invariant tests for the progressive AVIO read window and keep-alive
//! cursor (`play-feed/src/ff_avio_window.rs`, issue #1957).
//!
//! Runs in `make check` without FFmpeg: drives `read_cb`, `seek_cb`, and `drain_wire` directly
//! over keep-alive strict Range servers (and the TLS keep-alive double) on both `Src::Socket` and
//! `Src::Curl`, verifying:
//! (a) F3 ping-pong trace (2,568 seeks over 7.9 MB -> exact bytes, wire <= 1.2x, handful of reopens)
//! (b) open-walk trace (480 hops before `OpenFinished` -> accepts/handshakes <= 2, no 416)
//! (c) heal interplay (Streaming cut keeps window; Block cut reopens remainder; window hit after
//!     drain-parked failure still heals at `end`)
//! (d) park then hit (seek to EOF, seek back into window, read past `end` -> real bytes, no EOF)
//! (e) accounting (`body_bytes == wire == NetworkBytes` sum, never inflated by window hits)
//! (f) finish-to-DONE on chunked 206 + `Content-Length` 206, and abandon on `-M`-ignoring server
//! (g) stuck `206` server (`Content-Length: 0`) fails after `BODY_HEAL_ATTEMPTS`, never spins.

use super::*;
use plx_play_feed::shared::FEED_SHARED;
use std::io::{Read, Write};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Position-unique deterministic byte pattern: any byte read from the wrong offset mismatches.
#[inline]
fn pattern_byte(off: u64) -> u8 {
    let x = off.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(0xBF58_476D_1CE4_E5B9);
    ((x >> 56) ^ (x >> 24) ^ x) as u8
}

fn fill_pattern(start: u64, dst: &mut [u8]) {
    for (i, b) in dst.iter_mut().enumerate() {
        *b = pattern_byte(start + i as u64);
    }
}

fn assert_pattern_eq(start: u64, got: &[u8], ctx: &str) {
    for (i, &b) in got.iter().enumerate() {
        let want = pattern_byte(start + i as u64);
        assert_eq!(
            b, want,
            "{ctx}: byte mismatch at offset {} (got {b:#x}, want {want:#x})",
            start + i as u64
        );
    }
}

#[derive(Clone, Copy)]
enum ServerBehavior {
    /// Strict keep-alive HTTP/1.1 honoring `bytes=N-` and `bytes=N-M`.
    KeepAlive,
    /// Answers `206` ignoring `-M` (always serves to `size - 1`, `StrictServer` shape).
    IgnoreRangeEnd,
    /// Answers finite `206` with `Transfer-Encoding: chunked` and pauses briefly before `0\r\n\r\n`
    /// so the last body byte arrives before transport DONE.
    ChunkedDelayedDone,
    /// Cuts the first response after `cut_after` bytes (clean close), then serves honestly.
    CutFirstAfter(u64),
    /// Cuts the response at `req_idx` (0-based) after `bytes` bytes (clean close), serving all
    /// other responses honestly.
    CutReqAfter { req_idx: usize, bytes: u64 },
    /// Cuts the first response after `cut_after` bytes, then answers every reopen with
    /// `206 Content-Range: bytes N-M/size, Content-Length: 0` (the `Reopen::Stuck` shape).
    StuckAfter(u64),
}

struct TraceServer {
    port: u16,
    accepts: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    wire_bytes: Arc<AtomicUsize>,
    refused_416: Arc<AtomicUsize>,
    ranges: Arc<Mutex<Vec<Option<String>>>>,
    stop: Arc<AtomicBool>,
}

impl TraceServer {
    fn start(size: u64, behavior: ServerBehavior) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).expect("set_nonblocking");
        let accepts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let wire_bytes = Arc::new(AtomicUsize::new(0));
        let refused_416 = Arc::new(AtomicUsize::new(0));
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (acc_t, req_t, wire_t, r416_t, ranges_t, stop_t) = (
            accepts.clone(),
            requests.clone(),
            wire_bytes.clone(),
            refused_416.clone(),
            ranges.clone(),
            stop.clone(),
        );
        std::thread::spawn(move || {
            while !stop_t.load(Ordering::Acquire) {
                match plx_base::testnet::accept(&listener) {
                    Ok((mut s, _)) => {
                        acc_t.fetch_add(1, Ordering::AcqRel);
                        let (req_t, wire_t, r416_t, ranges_t, stop_t) = (
                            req_t.clone(),
                            wire_t.clone(),
                            r416_t.clone(),
                            ranges_t.clone(),
                            stop_t.clone(),
                        );
                        std::thread::spawn(move || {
                            let _ = s.set_nonblocking(false);
                            let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                            let mut buf = Vec::new();
                            let mut tmp = [0u8; 4096];
                            let mut scratch = vec![0u8; 16 * 1024];
                            loop {
                                let head_end = loop {
                                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                        break i;
                                    }
                                    match s.read(&mut tmp) {
                                        Ok(0) => return,
                                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                        Err(ref e)
                                            if matches!(
                                                e.kind(),
                                                std::io::ErrorKind::WouldBlock
                                                    | std::io::ErrorKind::TimedOut
                                            ) =>
                                        {
                                            if stop_t.load(Ordering::Acquire) {
                                                return;
                                            }
                                        }
                                        Err(_) => return,
                                    }
                                };
                                let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                                buf.drain(..head_end + 4);
                                let req_idx = req_t.fetch_add(1, Ordering::AcqRel);
                                let raw_range = head
                                    .lines()
                                    .find_map(|l| {
                                        let low = l.to_ascii_lowercase();
                                        low.strip_prefix("range:").map(|v| v.trim().to_owned())
                                    });
                                ranges_t.lock().unwrap().push(raw_range.clone());
                                let parsed_range = raw_range.as_deref().and_then(|v| {
                                    let rest = v.strip_prefix("bytes=")?;
                                    let (a, b) = rest.split_once('-')?;
                                    let start = a.trim().parse::<u64>().ok()?;
                                    let b = b.trim();
                                    let end = if b.is_empty() {
                                        None
                                    } else {
                                        Some(b.parse::<u64>().ok()?)
                                    };
                                    Some((start, end))
                                });

                                if let Some((at, end)) = parsed_range {
                                    if at >= size || end.is_some_and(|e| e < at) {
                                        r416_t.fetch_add(1, Ordering::AcqRel);
                                        let hdr = format!(
                                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\n\r\n"
                                        );
                                        if s.write_all(hdr.as_bytes()).is_err() {
                                            return;
                                        }
                                        continue;
                                    }
                                }

                                match behavior {
                                    ServerBehavior::StuckAfter(_) if req_idx > 0 => {
                                        let at = parsed_range.map_or(0, |(a, _)| a);
                                        let last = size.saturating_sub(1);
                                        let hdr = format!(
                                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {at}-{last}/{size}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        );
                                        let _ = s.write_all(hdr.as_bytes());
                                        return;
                                    }
                                    ServerBehavior::ChunkedDelayedDone => {
                                        if let Some((at, Some(req_end))) = parsed_range {
                                            let last = req_end.min(size - 1);
                                            let hdr = format!(
                                                "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {at}-{last}/{size}\r\nTransfer-Encoding: chunked\r\n\r\n"
                                            );
                                            if s.write_all(hdr.as_bytes()).is_err() {
                                                return;
                                            }
                                            let mut pos = at;
                                            while pos <= last {
                                                let n = ((last - pos + 1) as usize).min(scratch.len());
                                                fill_pattern(pos, &mut scratch[..n]);
                                                let ch = format!("{n:x}\r\n");
                                                if s.write_all(ch.as_bytes()).is_err()
                                                    || s.write_all(&scratch[..n]).is_err()
                                                    || s.write_all(b"\r\n").is_err()
                                                {
                                                    return;
                                                }
                                                wire_t.fetch_add(n, Ordering::AcqRel);
                                                pos += n as u64;
                                            }
                                            let _ = s.flush();
                                            // Hold the terminating chunk briefly so the client reads
                                            // all body bytes before DONE arrives.
                                            std::thread::sleep(Duration::from_millis(15));
                                            if s.write_all(b"0\r\n\r\n").is_err() {
                                                return;
                                            }
                                            let _ = s.flush();
                                            continue;
                                        }
                                    }
                                    ServerBehavior::KeepAlive
                                    | ServerBehavior::IgnoreRangeEnd
                                    | ServerBehavior::CutFirstAfter(_)
                                    | ServerBehavior::CutReqAfter { .. }
                                    | ServerBehavior::StuckAfter(_) => {}
                                }

                                let (status_line, start, end, cut_limit, close_after) = match parsed_range {
                                    Some((at, req_end)) => {
                                        let last = match behavior {
                                            ServerBehavior::IgnoreRangeEnd => size - 1,
                                            _ => req_end.map_or(size - 1, |e| e.min(size - 1)),
                                        };
                                        let cut = match behavior {
                                            ServerBehavior::CutFirstAfter(n)
                                            | ServerBehavior::StuckAfter(n)
                                                if req_idx == 0 =>
                                            {
                                                Some(n)
                                            }
                                            ServerBehavior::CutReqAfter {
                                                req_idx: target,
                                                bytes,
                                            } if req_idx == target => Some(bytes),
                                            _ => None,
                                        };
                                        let conn = if cut.is_some() { "Connection: close\r\n" } else { "" };
                                        let hdr = format!(
                                            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {at}-{last}/{size}\r\nContent-Length: {}\r\n{conn}\r\n",
                                            last - at + 1
                                        );
                                        (hdr, at, last, cut, cut.is_some())
                                    }
                                    None => {
                                        let cut = match behavior {
                                            ServerBehavior::CutFirstAfter(n)
                                            | ServerBehavior::StuckAfter(n)
                                                if req_idx == 0 =>
                                            {
                                                Some(n)
                                            }
                                            ServerBehavior::CutReqAfter {
                                                req_idx: target,
                                                bytes,
                                            } if req_idx == target => Some(bytes),
                                            _ => None,
                                        };
                                        let conn = if cut.is_some() { "Connection: close\r\n" } else { "" };
                                        let hdr = format!(
                                            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {size}\r\n{conn}\r\n"
                                        );
                                        (hdr, 0, size - 1, cut, cut.is_some())
                                    }
                                };
                                if s.write_all(status_line.as_bytes()).is_err() {
                                    return;
                                }
                                let mut pos = start;
                                let mut sent = 0u64;
                                while pos <= end {
                                    let mut n = ((end - pos + 1) as usize).min(scratch.len());
                                    if let Some(limit) = cut_limit {
                                        if sent >= limit {
                                            break;
                                        }
                                        n = n.min((limit - sent) as usize);
                                    }
                                    fill_pattern(pos, &mut scratch[..n]);
                                    if s.write_all(&scratch[..n]).is_err() {
                                        return;
                                    }
                                    wire_t.fetch_add(n, Ordering::AcqRel);
                                    pos += n as u64;
                                    sent += n as u64;
                                }
                                let _ = s.flush();
                                if close_after {
                                    if matches!(behavior, ServerBehavior::StuckAfter(_)) {
                                        // Let `CurlSource::open` observe the headers + prefix
                                        // before the server closes short (avoids `open` itself
                                        // racing into CURLE_PARTIAL_FILE before `read_cb`).
                                        std::thread::sleep(Duration::from_millis(40));
                                    }
                                    return;
                                }
                            }
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            accepts,
            requests,
            wire_bytes,
            refused_416,
            ranges,
            stop,
        }
    }
}

impl Drop for TraceServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn open_direct_play_socket(
    port: u16,
    hs: *mut HttpStream,
    aq: *mut AuQueue,
) -> AvioState {
    let origin = plx_plex::plex::Origin::http("127.0.0.1", i32::from(port));
    let (src, size) = open_plain_progressive(
        hs,
        &origin,
        "/library/parts/1/file.mp4",
        aq,
        &DemuxTransport::new(crate::curlio::range_factory(), crate::curlio::CREDENTIAL_GATE),
        super::test_support::demux_observer().as_ref(),
    )
    .expect("open_plain_progressive");
    AvioState {
        observer: super::test_support::demux_observer(),
        src,
        range: crate::curlio::range_factory(),
        credential_gate: crate::curlio::CREDENTIAL_GATE,
        aq,
        off: 0,
        size,
        io_failed: false,
        body_active_us: 0,
        body_bytes: 0,
        first_byte_at: None,
        reserve_deadline: ReserveDeadlineState::new(
            None,
            false,
            super::test_support::demux_observer(),
        ),
        transport_watchdog: None,
        acquisition: None,
        cache: AvioState::cache_direct_play(0),
        parked_at_end: false,
        body_silence: super::test_support::fixture_body_silence(),
        heal: HealBudget::default(),
    }
}

fn open_direct_play_curl(port: u16, aq: *mut AuQueue) -> AvioState {
    let url = format!("http://127.0.0.1:{port}/library/parts/1/file.mp4");
    let cs = crate::curlio::CurlSource::open(&url, 0).expect("CurlSource::open");
    let size = cs.size();
    AvioState {
        observer: super::test_support::demux_observer(),
        src: Src::Curl(cs),
        range: crate::curlio::range_factory(),
        credential_gate: crate::curlio::CREDENTIAL_GATE,
        aq,
        off: 0,
        size,
        io_failed: false,
        body_active_us: 0,
        body_bytes: 0,
        first_byte_at: None,
        reserve_deadline: ReserveDeadlineState::new(
            None,
            false,
            super::test_support::demux_observer(),
        ),
        transport_watchdog: None,
        acquisition: None,
        cache: AvioState::cache_direct_play(0),
        parked_at_end: false,
        body_silence: super::test_support::fixture_body_silence(),
        heal: HealBudget::default(),
    }
}

fn read_exact_avio(op: *mut c_void, dst: &mut [u8]) -> usize {
    let mut got = 0;
    while got < dst.len() {
        let r = read_cb(op, dst[got..].as_mut_ptr(), (dst.len() - got) as c_int);
        assert!(r >= 0, "unexpected AVIO read error {r} after {got} bytes");
        if r == 0 {
            break;
        }
        got += r as usize;
    }
    got
}

// (a) + (e) Ping-pong trace (F3 shape) + exact wire/body_bytes/NetworkBytes accounting
fn run_ping_pong_trace(use_curl: bool) {
    let file_size: u64 = 7_924_418;
    let srv = TraceServer::start(file_size, ServerBehavior::KeepAlive);
    let mut aq = plx_play_feed::aq::aq_new(1 << 20);
    let mut hs = plx_net::stream::http_stream_boxed();
    FEED_SHARED.dg_net_rx.store(0, Ordering::Relaxed);
    let mut st = if use_curl {
        open_direct_play_curl(srv.port, &mut *aq)
    } else {
        open_direct_play_socket(srv.port, &mut *hs, &mut *aq)
    };
    st.note_open_finished();
    let op = &mut st as *mut AvioState as *mut c_void;

    // 2,568 alternating video/audio ping-pong seeks (F3 shape: video cursor and audio cursor
    // ~180 KiB apart advancing across the 7.9 MB body, each seek followed by a 64 KiB read).
    let mut buf = vec![0u8; 64 * 1024];
    let mut video_pos: i64 = 128 * 1024;
    let mut audio_pos: i64 = 320 * 1024;
    let mut max_end_reached: u64 = 0;
    for i in 0..2_568usize {
        let target = if i % 2 == 0 {
            let t = video_pos;
            video_pos += 5_400;
            t
        } else {
            let t = audio_pos;
            audio_pos += 5_400;
            t
        };
        if target + 64 * 1024 > file_size as i64 {
            video_pos = (file_size as i64) - 400 * 1024;
            audio_pos = (file_size as i64) - 220 * 1024;
            continue;
        }
        assert_eq!(seek_cb(op, target, SEEK_SET), target);
        let got = read_exact_avio(op, &mut buf);
        assert_eq!(got, buf.len());
        assert_pattern_eq(target as u64, &buf, "ping-pong");
        max_end_reached = max_end_reached.max(target as u64 + got as u64);
    }

    let stats = st.window_stats();
    let net_rx = FEED_SHARED.dg_net_rx.load(Ordering::Relaxed) as u64;
    let wire_limit = (max_end_reached as f64 * 1.2).ceil() as u64;
    assert_eq!(
        st.body_bytes, stats.wire_bytes,
        "body_bytes must equal wire bytes (never inflated by window hits)"
    );
    assert_eq!(
        net_rx, stats.wire_bytes,
        "NetworkBytes sum must equal wire bytes"
    );
    assert!(
        srv.wire_bytes.load(Ordering::Acquire) as u64 >= stats.wire_bytes,
        "server must have sent at least the bytes the client received"
    );
    assert!(
        stats.wire_bytes <= wire_limit,
        "wire bytes {} exceeded 1.2x spanned bytes ({wire_limit})",
        stats.wire_bytes
    );
    assert!(
        stats.reopens <= 5,
        "expected <= 5 reopens across 2,568 ping-pong seeks, got {}",
        stats.reopens
    );
    assert!(stats.hits > 1_000, "expected > 1,000 window hits, got {}", stats.hits);
    assert_eq!(srv.refused_416.load(Ordering::Acquire), 0);

    drop(st);
    plx_net::stream::http_close(&mut *hs);
    plx_play_feed::aq::aq_destroy(&mut *aq);
}

#[test]
fn ping_pong_trace_and_accounting_over_socket() {
    let _serial = plx_base::testlock::serial();
    run_ping_pong_trace(false);
}

#[test]
fn ping_pong_trace_and_accounting_over_curl() {
    let Some(_gate) = super::test_support::curl_gate() else {
        return;
    };
    run_ping_pong_trace(true);
}

// (b) Open-walk trace: 480 hops of ~400 KiB before OpenFinished -> requests == hops + 1, accepts <= 2
fn run_open_walk_plaintext(use_curl: bool) {
    let hops = 480usize;
    let stride: i64 = 400 * 1024;
    let file_size: u64 = (hops as u64 + 2) * stride as u64;
    let srv = TraceServer::start(file_size, ServerBehavior::KeepAlive);
    let mut aq = plx_play_feed::aq::aq_new(1 << 20);
    let mut hs = plx_net::stream::http_stream_boxed();
    let mut st = if use_curl {
        open_direct_play_curl(srv.port, &mut *aq)
    } else {
        open_direct_play_socket(srv.port, &mut *hs, &mut *aq)
    };
    let op = &mut st as *mut AvioState as *mut c_void;
    let mut buf = vec![0u8; 64 * 1024];

    // Initial read at offset 0 (like ftyp/moov head).
    assert_eq!(read_exact_avio(op, &mut buf), buf.len());
    assert_pattern_eq(0, &buf, "open-walk head");

    // 480 atom hops during Opening phase (each reads 64 KiB = HOP_OPEN_BYTES -> finishes Block).
    for h in 1..=hops {
        let off = h as i64 * stride;
        assert_eq!(seek_cb(op, off, SEEK_SET), off);
        assert_eq!(read_exact_avio(op, &mut buf), buf.len());
        assert_pattern_eq(off as u64, &buf, "open-walk hop");
    }

    assert_eq!(
        srv.requests.load(Ordering::Acquire),
        hops + 1,
        "requests must equal initial open + hops"
    );
    assert!(
        srv.accepts.load(Ordering::Acquire) <= 2,
        "expected <= 2 TCP accepts across {hops} hops, got {}",
        srv.accepts.load(Ordering::Acquire)
    );
    assert_eq!(srv.refused_416.load(Ordering::Acquire), 0);

    drop(st);
    plx_net::stream::http_close(&mut *hs);
    plx_play_feed::aq::aq_destroy(&mut *aq);
}

#[test]
fn open_walk_trace_reuses_connection_over_socket() {
    let _serial = plx_base::testlock::serial();
    run_open_walk_plaintext(false);
}

#[test]
fn open_walk_trace_reuses_connection_over_curl_http() {
    let Some(_gate) = super::test_support::curl_gate() else {
        return;
    };
    run_open_walk_plaintext(true);
}

#[test]
fn open_walk_trace_reuses_tls_handshake_over_https() {
    let Some(_gate) = super::test_support::curl_gate() else {
        return;
    };
    let hops = 480usize;
    let stride: usize = 80 * 1024;
    let mut body = vec![0u8; (hops + 2) * stride];
    fill_pattern(0, &mut body);
    let cert = Arc::new(plx_net::net::mint_cert(&["127.0.0.1"]));
    let _ca = plx_net::net::TestCaGuard::install(&cert.pem, "avio-open-walk-tls");
    let served = plx_net::net::spawn_observed_keepalive(Arc::clone(&cert), body);
    let url = format!("https://127.0.0.1:{}/library/parts/1/file.mp4", served.port);
    let cs = crate::curlio::CurlSource::open(&url, 0).expect("https open");
    let size = cs.size();
    let mut aq = plx_play_feed::aq::aq_new(1 << 20);
    let mut st = AvioState {
        observer: super::test_support::demux_observer(),
        src: Src::Curl(cs),
        range: crate::curlio::range_factory(),
        credential_gate: crate::curlio::CREDENTIAL_GATE,
        aq: &mut *aq,
        off: 0,
        size,
        io_failed: false,
        body_active_us: 0,
        body_bytes: 0,
        first_byte_at: None,
        reserve_deadline: ReserveDeadlineState::new(
            None,
            false,
            super::test_support::demux_observer(),
        ),
        transport_watchdog: None,
        acquisition: None,
        cache: AvioState::cache_direct_play(0),
        parked_at_end: false,
        body_silence: super::test_support::fixture_body_silence(),
        heal: HealBudget::default(),
    };
    let op = &mut st as *mut AvioState as *mut c_void;
    let mut buf = vec![0u8; 64 * 1024];
    assert_eq!(read_exact_avio(op, &mut buf), buf.len());
    assert_pattern_eq(0, &buf, "tls open-walk head");
    for h in 1..=hops {
        let off = (h * stride) as i64;
        assert_eq!(seek_cb(op, off, SEEK_SET), off);
        assert_eq!(read_exact_avio(op, &mut buf), buf.len());
        assert_pattern_eq(off as u64, &buf, "tls open-walk hop");
    }
    assert_eq!(served.requests.lock().unwrap().len(), hops + 1);
    assert!(
        served.accepted() <= 2,
        "expected <= 2 TLS handshakes across {hops} open hops, got {}",
        served.accepted()
    );
    drop(st);
    plx_play_feed::aq::aq_destroy(&mut *aq);
}

// (c) Heal interplay: Streaming cut keeps window; Block cut reopens remainder; hit after drain cut heals at end
#[test]
fn heal_interplay_preserves_window_and_block_shape() {
    let _serial = plx_base::testlock::serial();
    // 1. Cut while Streaming heals once at `off` and keeps the cached window behind `off`.
    let size: u64 = 16 * 1024;
    let srv = TraceServer::start(size, ServerBehavior::CutFirstAfter(4096));
    let mut aq = plx_play_feed::aq::aq_new(1 << 20);
    let mut hs = plx_net::stream::http_stream_boxed();
    let mut st = open_direct_play_socket(srv.port, &mut *hs, &mut *aq);
    st.note_open_finished();
    let op = &mut st as *mut AvioState as *mut c_void;
    let mut full = vec![0u8; size as usize];
    assert_eq!(read_exact_avio(op, &mut full), size as usize);
    assert_pattern_eq(0, &full, "streaming heal full read");
    assert_eq!(srv.requests.load(Ordering::Acquire), 2, "open + 1 heal");
    // Seek back before the cut point (4096) -> must be a pure window hit (0 extra requests)!
    assert_eq!(seek_cb(op, 100, SEEK_SET), 100);
    let mut check = [0u8; 512];
    assert_eq!(read_exact_avio(op, &mut check), check.len());
    assert_pattern_eq(100, &check, "window preserved across streaming heal");
    assert_eq!(srv.requests.load(Ordering::Acquire), 2);
    drop(st);
    plx_net::stream::http_close(&mut *hs);

    // 2. Drain-parked failure + window hit -> serves [hit, end) from window, then heals at `end`.
    let srv2 = TraceServer::start(size, ServerBehavior::CutFirstAfter(4096));
    let mut st2 = open_direct_play_socket(srv2.port, &mut *hs, &mut *aq);
    st2.note_open_finished();
    let began = std::time::Instant::now();
    while !st2.io_failed {
        st2.drain_wire();
        assert!(began.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2));
    }
    let op2 = &mut st2 as *mut AvioState as *mut c_void;
    // Window holds [0, 4096) with io_failed parked. Seek to 1024 -> window hit!
    assert_eq!(seek_cb(op2, 1024, SEEK_SET), 1024);
    assert!(st2.io_failed, "window hit leaves parked io_failed armed");
    let mut tail = vec![0u8; (size - 1024) as usize];
    assert_eq!(read_exact_avio(op2, &mut tail), tail.len());
    assert_pattern_eq(1024, &tail, "hit after drain-parked failure heals at end");
    assert_eq!(srv2.requests.load(Ordering::Acquire), 2);
    drop(st2);
    plx_net::stream::http_close(&mut *hs);

    // 3. Cut mid-Block reopens the Block's remainder (`Range: bytes=<off>-<block_last>`).
    // Cut server-side after exactly 4096 bytes of the 2nd response (the block hop) so
    // `HttpStream`'s internal read buffer cannot prefetch beyond 4096 bytes on fast loopback.
    let big_size: u64 = 1024 * 1024;
    let srv3 = TraceServer::start(
        big_size,
        ServerBehavior::CutReqAfter {
            req_idx: 1,
            bytes: 4096,
        },
    );
    let mut st3 = open_direct_play_socket(srv3.port, &mut *hs, &mut *aq);
    let op3 = &mut st3 as *mut AvioState as *mut c_void;
    // Trigger an Opening hop block at 128 KiB -> [131072, 196607] (64 KiB block).
    assert_eq!(seek_cb(op3, 131_072, SEEK_SET), 131_072);
    let mut first = [0u8; 4096];
    assert_eq!(read_exact_avio(op3, &mut first), 4096);
    assert_pattern_eq(131_072, &first, "block head");
    // The server closed after 4096 bytes; reading the rest must heal the exact remainder.
    let mut rest = vec![0u8; 64 * 1024 - 4096];
    assert_eq!(read_exact_avio(op3, &mut rest), rest.len());
    assert_pattern_eq(131_072 + 4096, &rest, "block remainder after heal");
    let ranges = srv3.ranges.lock().unwrap().clone();
    assert_eq!(
        ranges.last().and_then(|r| r.as_deref()),
        Some("bytes=135168-196607"),
        "Block cut must reopen its exact remainder: {ranges:?}"
    );
    drop(st3);
    plx_net::stream::http_close(&mut *hs);
    plx_play_feed::aq::aq_destroy(&mut *aq);
}

// (d) Park then hit: read, seek to EOF, seek back into window, read past `end` -> real bytes
fn run_park_then_hit(use_curl: bool) {
    let size: u64 = 16 * 1024;
    let srv = TraceServer::start(size, ServerBehavior::KeepAlive);
    let mut aq = plx_play_feed::aq::aq_new(1 << 20);
    let mut hs = plx_net::stream::http_stream_boxed();
    let mut st = if use_curl {
        open_direct_play_curl(srv.port, &mut *aq)
    } else {
        open_direct_play_socket(srv.port, &mut *hs, &mut *aq)
    };
    st.note_open_finished();
    let op = &mut st as *mut AvioState as *mut c_void;

    let mut head = [0u8; 4096];
    assert_eq!(read_exact_avio(op, &mut head), 4096);
    assert_pattern_eq(0, &head, "park-hit head");

    // Seek to size (park at EOF): no request, next read returns AVERROR_EOF.
    let reqs_before = srv.requests.load(Ordering::Acquire);
    assert_eq!(seek_cb(op, size as i64, SEEK_SET), size as i64);
    assert_eq!(srv.requests.load(Ordering::Acquire), reqs_before);
    assert_eq!(read_cb(op, head.as_mut_ptr(), 16), AVERROR_EOF);
    assert!(!st.io_failed);

    // Seek back into [0, 4096) -> window hit clears parked_at_end; read to `end` and beyond!
    assert_eq!(seek_cb(op, 1024, SEEK_SET), 1024);
    assert_eq!(srv.requests.load(Ordering::Acquire), reqs_before);
    let mut rest = vec![0u8; (size - 1024) as usize];
    assert_eq!(read_exact_avio(op, &mut rest), rest.len());
    assert_pattern_eq(1024, &rest, "park-hit read past end");
    assert_eq!(srv.refused_416.load(Ordering::Acquire), 0);

    drop(st);
    plx_net::stream::http_close(&mut *hs);
    plx_play_feed::aq::aq_destroy(&mut *aq);
}

#[test]
fn park_then_hit_clears_parked_at_end_over_socket() {
    let _serial = plx_base::testlock::serial();
    run_park_then_hit(false);
}

#[test]
fn park_then_hit_clears_parked_at_end_over_curl() {
    let Some(_gate) = super::test_support::curl_gate() else {
        return;
    };
    run_park_then_hit(true);
}

// (f) Finish to DONE (chunked 206 on curl + Content-Length 206 on socket) and abandon when `-M` ignored
#[test]
fn finish_drains_to_done_for_keepalive_and_abandons_when_server_ignores_range_end() {
    let Some(_gate) = super::test_support::curl_gate() else {
        return;
    };
    let size: u64 = 4 * 1024 * 1024;

    // 1. Curl over chunked 206 where last byte arrives before `0\r\n\r\n` (DONE):
    //    reading 64 KiB leaves remaining == 0 with DONE still pending; Finish reads until 0 so
    //    the next reopen reuses the same TCP connection.
    let srv_chunked = TraceServer::start(size, ServerBehavior::ChunkedDelayedDone);
    let mut aq = plx_play_feed::aq::aq_new(1 << 20);
    let mut st = open_direct_play_curl(srv_chunked.port, &mut *aq);
    let op = &mut st as *mut AvioState as *mut c_void;
    assert_eq!(seek_cb(op, 128 * 1024, SEEK_SET), 128 * 1024);
    let accepts_after_first_hop = srv_chunked.accepts.load(Ordering::Acquire);
    let mut buf = vec![0u8; 64 * 1024];
    assert_eq!(read_exact_avio(op, &mut buf), 64 * 1024);
    assert_pattern_eq(128 * 1024, &buf, "chunked hop 1");
    // Seek away before calling read_cb again (so DONE has not yet been observed by read_cb):
    assert_eq!(seek_cb(op, 512 * 1024, SEEK_SET), 512 * 1024);
    assert_eq!(
        srv_chunked.accepts.load(Ordering::Acquire),
        accepts_after_first_hop,
        "Finish must drain chunked 206 to DONE so the next seek reuses the connection"
    );
    assert_eq!(read_exact_avio(op, &mut buf), 64 * 1024);
    assert_pattern_eq(512 * 1024, &buf, "chunked hop 2");
    drop(st);

    // 2. Socket over Content-Length 206 with unread remainder <= FINISH_MAX -> Finish drains + reuses.
    let srv_cl = TraceServer::start(size, ServerBehavior::KeepAlive);
    let mut hs = plx_net::stream::http_stream_boxed();
    let mut st_sock = open_direct_play_socket(srv_cl.port, &mut *hs, &mut *aq);
    let op_sock = &mut st_sock as *mut AvioState as *mut c_void;
    assert_eq!(seek_cb(op_sock, 128 * 1024, SEEK_SET), 128 * 1024);
    let acc1 = srv_cl.accepts.load(Ordering::Acquire);
    let mut small = [0u8; 4096];
    assert_eq!(read_exact_avio(op_sock, &mut small), 4096);
    // 60 KiB left in the 64 KiB block (<= FINISH_MAX): Finish drains to 0, next seek reuses fd.
    assert_eq!(seek_cb(op_sock, 512 * 1024, SEEK_SET), 512 * 1024);
    assert_eq!(
        srv_cl.accepts.load(Ordering::Acquire),
        acc1,
        "socket Finish must drain <= FINISH_MAX remainder and reuse the keep-alive fd"
    );
    drop(st_sock);
    plx_net::stream::http_close(&mut *hs);

    // 3. Server ignoring `-M` (returns to EOF = ~4 MiB > FINISH_MAX): must abandon, NOT drain!
    for use_curl in [false, true] {
        let srv_ign = TraceServer::start(size, ServerBehavior::IgnoreRangeEnd);
        let mut st_ign = if use_curl {
            open_direct_play_curl(srv_ign.port, &mut *aq)
        } else {
            open_direct_play_socket(srv_ign.port, &mut *hs, &mut *aq)
        };
        let op_ign = &mut st_ign as *mut AvioState as *mut c_void;
        assert_eq!(seek_cb(op_ign, 128 * 1024, SEEK_SET), 128 * 1024);
        assert_eq!(read_exact_avio(op_ign, &mut small), 4096);
        assert_eq!(seek_cb(op_ign, 2 * 1024 * 1024, SEEK_SET), 2 * 1024 * 1024);
        assert_eq!(read_exact_avio(op_ign, &mut small), 4096);
        assert_pattern_eq(2 * 1024 * 1024, &small, "ignored-end seek target");
        // Client-received bytes must stay far below draining the 4 MiB ignored remainder.
        assert!(
            st_ign.body_bytes < 512 * 1024,
            "server ignoring -M must be abandoned, not drained (client read {}B)",
            st_ign.body_bytes
        );
        drop(st_ign);
        plx_net::stream::http_close(&mut *hs);
    }

    plx_play_feed::aq::aq_destroy(&mut *aq);
}

// (g) Stuck 206 server (`Content-Length: 0` on reopen) fails after BODY_HEAL_ATTEMPTS on both transports
fn run_stuck_server(use_curl: bool) {
    let srv = TraceServer::start(8, ServerBehavior::StuckAfter(4));
    let mut aq = plx_play_feed::aq::aq_new(1 << 20);
    let mut hs = plx_net::stream::http_stream_boxed();
    let mut st = if use_curl {
        open_direct_play_curl(srv.port, &mut *aq)
    } else {
        open_direct_play_socket(srv.port, &mut *hs, &mut *aq)
    };
    st.note_open_finished();
    let op = &mut st as *mut AvioState as *mut c_void;

    let mut got = Vec::new();
    let mut buf = [0u8; 16];
    let terminal = loop {
        let r = read_cb(op, buf.as_mut_ptr(), buf.len() as c_int);
        if r <= 0 {
            break r;
        }
        got.extend_from_slice(&buf[..r as usize]);
    };
    assert_eq!(got.len(), 4);
    assert_pattern_eq(0, &got, "stuck prefix");
    assert_eq!(terminal, AVERROR_IO, "stuck 206 must surface AVERROR_IO");
    assert!(st.io_failed);

    // Libavformat cross-call retries must stay bounded by BODY_HEAL_ATTEMPTS.
    for _ in 0..8 {
        assert_eq!(read_cb(op, buf.as_mut_ptr(), buf.len() as c_int), AVERROR_IO);
    }
    let reopens = srv.requests.load(Ordering::Acquire).saturating_sub(1);
    assert!(
        reopens <= BODY_HEAL_ATTEMPTS as usize,
        "stuck 206 reopens must be bounded by BODY_HEAL_ATTEMPTS ({BODY_HEAL_ATTEMPTS}), got {reopens}"
    );

    drop(st);
    plx_net::stream::http_close(&mut *hs);
    plx_play_feed::aq::aq_destroy(&mut *aq);
}

#[test]
fn direct_play_stuck_206_server_is_bounded_by_heal_attempts_over_socket() {
    let _serial = plx_base::testlock::serial();
    run_stuck_server(false);
}

#[test]
fn direct_play_stuck_206_server_is_bounded_by_heal_attempts_over_curl() {
    let Some(_gate) = super::test_support::curl_gate() else {
        return;
    };
    run_stuck_server(true);
}

#[test]
fn read_through_continuation_failure_and_fallback_reopen_failure_keep_off_and_window_in_sync() {
    let _serial = plx_base::testlock::serial();
    let size: u64 = 1024 * 1024;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).expect("set_nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let req_count = Arc::new(AtomicUsize::new(0));
    let (stop_t, req_t) = (stop.clone(), req_count.clone());
    let server = std::thread::spawn(move || {
        while !stop_t.load(Ordering::Acquire) {
            match plx_base::testnet::accept(&listener) {
                Ok((mut s, _)) => {
                    let (stop_t, req_t) = (stop_t.clone(), req_t.clone());
                    std::thread::spawn(move || {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        loop {
                            let head_end = loop {
                                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break i;
                                }
                                match s.read(&mut tmp) {
                                    Ok(0) => return,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                    Err(ref e)
                                        if matches!(
                                            e.kind(),
                                            std::io::ErrorKind::WouldBlock
                                                | std::io::ErrorKind::TimedOut
                                        ) =>
                                    {
                                        if stop_t.load(Ordering::Acquire) {
                                            return;
                                        }
                                    }
                                    Err(_) => return,
                                }
                            };
                            let head =
                                String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
                            buf.drain(..head_end + 4);
                            let idx = req_t.fetch_add(1, Ordering::AcqRel);
                            let range = head
                                .lines()
                                .find_map(|l| l.strip_prefix("range: bytes="))
                                .and_then(|v| {
                                    let (a, b) = v.trim().split_once('-')?;
                                    let start = a.trim().parse::<u64>().ok()?;
                                    let end = b.trim().parse::<u64>().ok();
                                    Some((start, end))
                                });
                            match idx {
                                0 => {
                                    // Initial open at 0
                                    let hdr = format!(
                                        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
                                    );
                                    let _ = s.write_all(hdr.as_bytes());
                                    let mut chunk = vec![0u8; 4096];
                                    fill_pattern(0, &mut chunk);
                                    let _ = s.write_all(&chunk);
                                    return;
                                }
                                1 => {
                                    // Opening hop block [128 KiB, 192 KiB - 1]
                                    let (at, end) = range.expect("hop 1 range");
                                    let last = end.unwrap_or(size - 1).min(size - 1);
                                    let len = (last - at + 1) as usize;
                                    let mut body = vec![0u8; len];
                                    fill_pattern(at, &mut body);
                                    let hdr = format!(
                                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {at}-{last}/{size}\r\nContent-Length: {len}\r\n\r\n"
                                    );
                                    if s.write_all(hdr.as_bytes()).is_err()
                                        || s.write_all(&body).is_err()
                                    {
                                        return;
                                    }
                                    let _ = s.flush();
                                }
                                2 => {
                                    // Continuation inside read_through_to: accept headers, then cut
                                    // immediately with 0 bytes so read_through_to fails after
                                    // reopen_at(..., ReopenKind::Continue) succeeded.
                                    let (at, end) = range.expect("continue range");
                                    let last = end.unwrap_or(size - 1).min(size - 1);
                                    let len = last - at + 1;
                                    let hdr = format!(
                                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {at}-{last}/{size}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                                    );
                                    let _ = s.write_all(hdr.as_bytes());
                                    let _ = s.flush();
                                    return;
                                }
                                _ => {
                                    // Fallback ReopenKind::Seek fails.
                                    let _ = s.write_all(
                                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    );
                                    return;
                                }
                            }
                        }
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
    });

    let mut aq = plx_play_feed::aq::aq_new(1 << 20);
    let mut hs = plx_net::stream::http_stream_boxed();
    let mut st = open_direct_play_socket(port, &mut *hs, &mut *aq);
    let op = &mut st as *mut AvioState as *mut c_void;

    // Seek to 128 KiB during Opening -> 64 KiB Block [131072, 196607].
    let blk_start: i64 = 128 * 1024;
    assert_eq!(seek_cb(op, blk_start, SEEK_SET), blk_start);
    let mut blk = vec![0u8; 64 * 1024];
    assert_eq!(read_exact_avio(op, &mut blk), blk.len());
    assert_pattern_eq(blk_start as u64, &blk, "block fill");
    // Transition Block -> Done at end = 196608.
    assert!(!st.drain_wire());
    assert!(st.cache.is_done(), "finished block must be Done before Playing seek");

    // Enter Playing, seek back into window so off (131172) < end (196608).
    st.note_open_finished();
    let pre_seek_off = blk_start + 100;
    assert_eq!(seek_cb(op, pre_seek_off, SEEK_SET), pre_seek_off);
    assert_eq!(st.off, pre_seek_off);

    // Seek past end -> triggers read_through_to -> Continue succeeds at 196608 -> read fails ->
    // fallback Seek reopen fails -> seek_cb returns -1.
    assert_eq!(seek_cb(op, 256 * 1024, SEEK_SET), -1);
    assert_eq!(req_count.load(Ordering::Acquire), 4, "open + hop + continue + failed fallback");
    assert_eq!(
        st.off, pre_seek_off,
        "failed read-through after continuation must leave s.off untouched"
    );
    assert_eq!(
        st.cache.offset(),
        pre_seek_off,
        "s.off and cache.offset() must stay in sync"
    );

    // Reading next must serve exact bytes from pre_seek_off and advance s.off cleanly.
    let mut after = [0u8; 256];
    assert_eq!(read_exact_avio(op, &mut after), after.len());
    assert_pattern_eq(pre_seek_off as u64, &after, "post-failed-seek window read");
    assert_eq!(st.off, pre_seek_off + 256);

    drop(st);
    plx_net::stream::http_close(&mut *hs);
    plx_play_feed::aq::aq_destroy(&mut *aq);
    stop.store(true, Ordering::Release);
    let _ = server.join();
}

#[test]
fn read_through_stops_without_reopening_when_observer_rejects_retired_epoch() {
    let _serial = plx_base::testlock::serial();
    struct RetiringObserver {
        inner: Arc<dyn DemuxObserver>,
        retired: Arc<AtomicBool>,
    }
    impl DemuxObserver for RetiringObserver {
        fn attempt(&self) -> plx_playback_contract::AttemptId { self.inner.attempt() }
        fn with_active(&self, f: &mut dyn FnMut()) -> bool { self.inner.with_active(f) }
        fn playpos_ns(&self) -> Option<i64> { self.inner.playpos_ns() }
        fn caption_retention(&self) -> Option<plx_playback_contract::subtitle::CaptionRetention> {
            self.inner.caption_retention()
        }
        fn hold_epoch(&self) -> Option<u64> { self.inner.hold_epoch() }
        fn rebuffering(&self) -> Option<bool> { self.inner.rebuffering() }
        fn audio_expected(&self) -> Option<bool> { self.inner.audio_expected() }
        fn duration_ns(&self) -> Option<i64> { self.inner.duration_ns() }
        fn declared_video_code(&self) -> Option<u8> { self.inner.declared_video_code() }
        fn declared_audio_code(&self) -> Option<u8> { self.inner.declared_audio_code() }
        fn paused(&self) -> Option<bool> { self.inner.paused() }
        fn pause_clock(&self) -> Option<plx_playback_contract::demux::PauseClock> {
            self.inner.pause_clock()
        }
        fn hls_buffer_ms(&self) -> Option<Option<i64>> { self.inner.hls_buffer_ms() }
        fn hls_buffer_clocks(&self) -> Option<plx_playback_contract::demux::HlsBufferClocks> {
            self.inner.hls_buffer_clocks()
        }
        fn remaining_playback_ms(&self) -> Option<i64> { self.inner.remaining_playback_ms() }
        fn user_sequence(&self) -> Option<u64> { self.inner.user_sequence() }
        fn publish(&self, effect: DemuxCallbackEffect) -> bool {
            if self.retired.load(Ordering::Acquire) {
                return false;
            }
            self.inner.publish(effect)
        }
    }

    let srv = TraceServer::start(512 * 1024, ServerBehavior::KeepAlive);
    let mut aq = plx_play_feed::aq::aq_new(1 << 20);
    let mut hs = plx_net::stream::http_stream_boxed();
    let mut st = open_direct_play_socket(srv.port, &mut *hs, &mut *aq);
    let retired = Arc::new(AtomicBool::new(false));
    st.observer = Arc::new(RetiringObserver {
        inner: super::test_support::demux_observer(),
        retired: retired.clone(),
    });
    st.note_open_finished();
    let op = &mut st as *mut AvioState as *mut c_void;

    let mut head = [0u8; 4096];
    assert_eq!(read_exact_avio(op, &mut head), 4096);
    assert_eq!(srv.requests.load(Ordering::Acquire), 1);

    // Retire the observer epoch before a read-through seek: must abort without dialling a reopen.
    retired.store(true, Ordering::Release);
    assert_eq!(seek_cb(op, 64 * 1024, SEEK_SET), -1);
    assert!(st.io_failed);
    assert_eq!(
        srv.requests.load(Ordering::Acquire),
        1,
        "retired demux epoch must not dial a fallback reopen"
    );

    drop(st);
    plx_net::stream::http_close(&mut *hs);
    plx_play_feed::aq::aq_destroy(&mut *aq);
}
