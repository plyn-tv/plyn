//! End-to-end FFmpeg regression tests for issue #1957: coarse-interleaved MP4 Direct Play.
//!
//! Synthesizes a 90 s 640x360 H.264 + AAC MP4 with the `ffmpeg` CLI, re-lays its chunks from
//! `stsc` + `stsz` + `stco` into `ftyp + moov + alternating ~4 s video/audio mdat` atoms, and
//! runs the real `ff::demux` over BOTH:
//! - plaintext HTTP keep-alive (`Src::Socket`), and
//! - HTTPS TLS keep-alive (`Src::Curl` against `spawn_observed_keepalive`).
//!
//! Before the AVIO read window + finite keep-alive ranges, libavformat's open walk dials a new
//! connection per top-level atom and `mov_find_next_sample` ping-pongs across the alternating 4 s
//! blocks (~20-35x wire amplification and thousands of reopens). After the fix, all video AUs
//! arrive with wire bytes <= 1.3x file size, handshakes/accepts <= 3, and no 416.
//!
//! Run via `make check-ffmpeg`.

use plx_play_feed::shared::FEED_SHARED;
use super::*;
use std::io::{Read, Write};
use std::os::raw::c_long;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn tool_present(name: &str) -> bool {
    Command::new(name)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("plx-coarse-interleave-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Generate a 90 s 640x360 H.264 + AAC faststart MP4 using `ffmpeg`.
fn generate_faststart_mp4(dir: &Path) -> PathBuf {
    let out = dir.join("source.mp4");
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc=s=640x360:r=25:d=90"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=90",
        ])
        .args(["-map", "0:v", "-map", "1:a"])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "50",
            "-b:v",
            "500k",
        ])
        .args(["-c:a", "aac", "-b:a", "64k"])
        .args(["-movflags", "+faststart"])
        .arg(&out)
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg failed to generate source.mp4");
    out
}

fn count_ffprobe_video_packets(path: &Path) -> usize {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pos",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe");
    assert!(out.status.success(), "ffprobe failed on {}", path.display());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count()
}

// -- ISO-BMFF box walker and coarse-interleave relayer -------------------------------------------

fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(b[off..off + 4].try_into().unwrap())
}

fn read_u64(b: &[u8], off: usize) -> u64 {
    u64::from_be_bytes(b[off..off + 8].try_into().unwrap())
}

/// Walk child boxes in `data[start..end]`, returning `(fourcc, box_offset, header_len, total_size)`.
fn iter_boxes(data: &[u8], start: usize, end: usize) -> Vec<([u8; 4], usize, usize, usize)> {
    let mut out = Vec::new();
    let mut at = start;
    while at + 8 <= end {
        let raw_size = read_u32(data, at) as usize;
        let fourcc: [u8; 4] = data[at + 4..at + 8].try_into().unwrap();
        let (hdr, size) = if raw_size == 1 {
            assert!(at + 16 <= end, "truncated 64-bit box header at {at}");
            (16, read_u64(data, at + 8) as usize)
        } else if raw_size == 0 {
            (8, end - at)
        } else {
            (8, raw_size)
        };
        assert!(size >= hdr && at + size <= end, "invalid box size {size} at {at}");
        out.push((fourcc, at, hdr, size));
        at += size;
    }
    out
}

fn find_box(data: &[u8], start: usize, end: usize, want: &[u8; 4]) -> Option<(usize, usize, usize)> {
    iter_boxes(data, start, end)
        .into_iter()
        .find(|(cc, _, _, _)| cc == want)
        .map(|(_, off, hdr, size)| (off, hdr, size))
}

struct ChunkSpan {
    track_idx: usize,
    chunk_idx: usize,
    stco_entry_in_moov: usize,
    old_offset: usize,
    byte_len: usize,
    start_sec: f64,
}

/// Parse one `trak` inside `moov` and return every chunk's exact `(old_offset, byte_len)` derived
/// from `stsc` + `stsz` + `stco`, plus its start time from `mdhd` + `stts`.
fn parse_track_chunks(moov: &[u8], trak_off: usize, trak_hdr: usize, trak_size: usize, track_idx: usize) -> Vec<ChunkSpan> {
    let trak_end = trak_off + trak_size;
    let (mdia_off, mdia_hdr, mdia_size) =
        find_box(moov, trak_off + trak_hdr, trak_end, b"mdia").expect("trak has mdia");
    let mdia_end = mdia_off + mdia_size;

    // mdhd -> timescale
    let (mdhd_off, mdhd_hdr, _) =
        find_box(moov, mdia_off + mdia_hdr, mdia_end, b"mdhd").expect("mdia has mdhd");
    let mdhd_body = mdhd_off + mdhd_hdr;
    let mdhd_ver = moov[mdhd_body];
    let timescale = if mdhd_ver == 1 {
        read_u32(moov, mdhd_body + 20)
    } else {
        read_u32(moov, mdhd_body + 12)
    };
    assert!(timescale > 0, "mdhd timescale > 0");

    let (minf_off, minf_hdr, minf_size) =
        find_box(moov, mdia_off + mdia_hdr, mdia_end, b"minf").expect("mdia has minf");
    let minf_end = minf_off + minf_size;
    let (stbl_off, stbl_hdr, stbl_size) =
        find_box(moov, minf_off + minf_hdr, minf_end, b"stbl").expect("minf has stbl");
    let stbl_start = stbl_off + stbl_hdr;
    let stbl_end = stbl_off + stbl_size;

    // stts -> per-sample duration
    let (stts_off, stts_hdr, _) =
        find_box(moov, stbl_start, stbl_end, b"stts").expect("stbl has stts");
    let stts_body = stts_off + stts_hdr;
    let stts_count = read_u32(moov, stts_body + 4) as usize;
    let mut sample_durs = Vec::new();
    for i in 0..stts_count {
        let sc = read_u32(moov, stts_body + 8 + i * 8) as usize;
        let sd = read_u32(moov, stts_body + 12 + i * 8) as u64;
        sample_durs.extend(std::iter::repeat(sd).take(sc));
    }

    // stsc -> (first_chunk_1based, samples_per_chunk)
    let (stsc_off, stsc_hdr, _) =
        find_box(moov, stbl_start, stbl_end, b"stsc").expect("stbl has stsc");
    let stsc_body = stsc_off + stsc_hdr;
    let stsc_count = read_u32(moov, stsc_body + 4) as usize;
    let mut stsc_entries = Vec::with_capacity(stsc_count);
    for i in 0..stsc_count {
        let first_chunk = read_u32(moov, stsc_body + 8 + i * 12) as usize;
        let samples_per_chunk = read_u32(moov, stsc_body + 12 + i * 12) as usize;
        stsc_entries.push((first_chunk, samples_per_chunk));
    }
    assert!(!stsc_entries.is_empty(), "stsc non-empty");

    // stsz -> per-sample byte sizes
    let (stsz_off, stsz_hdr, _) =
        find_box(moov, stbl_start, stbl_end, b"stsz").expect("stbl has stsz");
    let stsz_body = stsz_off + stsz_hdr;
    let uniform_size = read_u32(moov, stsz_body + 4) as usize;
    let sample_count = read_u32(moov, stsz_body + 8) as usize;
    let mut sample_sizes = Vec::with_capacity(sample_count);
    if uniform_size > 0 {
        sample_sizes.resize(sample_count, uniform_size);
    } else {
        for i in 0..sample_count {
            sample_sizes.push(read_u32(moov, stsz_body + 12 + i * 4) as usize);
        }
    }

    // stco -> chunk offsets (32-bit for our ~7 MB fixture)
    let (stco_off, stco_hdr, _) =
        find_box(moov, stbl_start, stbl_end, b"stco").expect("stbl has stco (32-bit)");
    let stco_body = stco_off + stco_hdr;
    let chunk_count = read_u32(moov, stco_body + 4) as usize;
    let entries_start = stco_body + 8;

    let mut chunks = Vec::with_capacity(chunk_count);
    let mut sample_cursor = 0usize;
    let mut pts_ticks = 0u64;
    let mut stsc_idx = 0usize;
    for c in 0..chunk_count {
        let chunk_1based = c + 1;
        while stsc_idx + 1 < stsc_entries.len() && stsc_entries[stsc_idx + 1].0 <= chunk_1based {
            stsc_idx += 1;
        }
        let n_samples = stsc_entries[stsc_idx].1;
        assert!(
            sample_cursor + n_samples <= sample_sizes.len(),
            "stsc exceeds stsz sample count"
        );
        let byte_len: usize = sample_sizes[sample_cursor..sample_cursor + n_samples]
            .iter()
            .sum();
        let start_sec = pts_ticks as f64 / timescale as f64;
        for s in sample_cursor..sample_cursor + n_samples {
            pts_ticks += sample_durs.get(s).copied().unwrap_or(0);
        }
        sample_cursor += n_samples;
        let stco_entry_in_moov = entries_start + c * 4;
        let old_offset = read_u32(moov, stco_entry_in_moov) as usize;
        chunks.push(ChunkSpan {
            track_idx,
            chunk_idx: c,
            stco_entry_in_moov,
            old_offset,
            byte_len,
            start_sec,
        });
    }
    assert_eq!(sample_cursor, sample_sizes.len(), "all samples accounted for by chunks");
    chunks
}

/// Re-lay a faststart MP4 into `ftyp + moov + alternating ~4 s video/audio mdat` atoms by moving
/// whole chunks derived from `stsc` + `stsz` + `stco` and patching `stco` offsets in place.
/// Returns `(relayed_bytes, top_level_atom_count)`.
fn relay_coarse_interleave(src: &[u8]) -> (Vec<u8>, usize) {
    let top = iter_boxes(src, 0, src.len());
    let ftyp = top.iter().find(|(cc, _, _, _)| cc == b"ftyp").expect("ftyp");
    let moov_box = top.iter().find(|(cc, _, _, _)| cc == b"moov").expect("moov");
    let ftyp_bytes = &src[ftyp.1..ftyp.1 + ftyp.3];
    let mut moov = src[moov_box.1..moov_box.1 + moov_box.3].to_vec();

    // Parse all `trak` boxes inside `moov`.
    let traks: Vec<_> = iter_boxes(&moov, moov_box.2, moov.len())
        .into_iter()
        .filter(|(cc, _, _, _)| cc == b"trak")
        .collect();
    assert_eq!(traks.len(), 2, "fixture expects 2 tracks (video + audio)");

    let mut per_track = Vec::new();
    for (idx, (_, off, hdr, size)) in traks.iter().enumerate() {
        per_track.push(parse_track_chunks(&moov, *off, *hdr, *size, idx));
    }

    // Group each track's chunks into ~4-second buckets.
    const BLOCK_SECS: f64 = 4.0;
    let max_bucket = per_track
        .iter()
        .flatten()
        .map(|c| (c.start_sec / BLOCK_SECS).floor() as usize)
        .max()
        .unwrap_or(0);

    let mut buckets: Vec<Vec<Vec<&ChunkSpan>>> = vec![vec![Vec::new(); per_track.len()]; max_bucket + 1];
    for track_chunks in &per_track {
        for chunk in track_chunks {
            let b = (chunk.start_sec / BLOCK_SECS).floor() as usize;
            buckets[b][chunk.track_idx].push(chunk);
        }
    }

    // Build `mdat` atoms alternating track 0 (~4 s video), track 1 (~4 s audio), ...
    let mdat_base = ftyp_bytes.len() + moov.len();
    let mut mdats = Vec::with_capacity(src.len());
    let mut mdat_count = 0usize;
    for bucket in &buckets {
        for track_bucket in bucket {
            if track_bucket.is_empty() {
                continue;
            }
            let payload_len: usize = track_bucket.iter().map(|c| c.byte_len).sum();
            let atom_size = 8 + payload_len;
            mdats.extend_from_slice(&(atom_size as u32).to_be_bytes());
            mdats.extend_from_slice(b"mdat");
            for chunk in track_bucket {
                let new_off = mdat_base + mdats.len();
                let new_off_u32 = u32::try_from(new_off).expect("fixture fits in 32-bit stco");
                moov[chunk.stco_entry_in_moov..chunk.stco_entry_in_moov + 4]
                    .copy_from_slice(&new_off_u32.to_be_bytes());
                let src_slice = &src[chunk.old_offset..chunk.old_offset + chunk.byte_len];
                mdats.extend_from_slice(src_slice);
                let _ = chunk.chunk_idx;
            }
            mdat_count += 1;
        }
    }
    assert!(
        mdat_count >= 40,
        "expected >= 40 alternating ~4 s mdat atoms for 90 s MP4, got {mdat_count}"
    );

    let mut out = Vec::with_capacity(mdat_base + mdats.len());
    out.extend_from_slice(ftyp_bytes);
    out.extend_from_slice(&moov);
    out.extend_from_slice(&mdats);
    (out, 2 + mdat_count) // ftyp + moov + mdat_count
}

// -- Plaintext keep-alive Range server with byte/accept/request/416 accounting -------------------

struct PlainKeepAliveServer {
    port: u16,
    accepts: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    wire_bytes: Arc<AtomicUsize>,
    refused_416: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl PlainKeepAliveServer {
    fn start(body: Arc<Vec<u8>>) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).expect("set_nonblocking");
        let accepts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let wire_bytes = Arc::new(AtomicUsize::new(0));
        let refused_416 = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (acc_t, req_t, wire_t, r416_t, stop_t) = (
            accepts.clone(),
            requests.clone(),
            wire_bytes.clone(),
            refused_416.clone(),
            stop.clone(),
        );
        std::thread::spawn(move || {
            while !stop_t.load(Ordering::Acquire) {
                match plx_base::testnet::accept(&listener) {
                    Ok((mut s, _)) => {
                        acc_t.fetch_add(1, Ordering::AcqRel);
                        let (body, req_t, wire_t, r416_t, stop_t) = (
                            body.clone(),
                            req_t.clone(),
                            wire_t.clone(),
                            r416_t.clone(),
                            stop_t.clone(),
                        );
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
                                let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
                                buf.drain(..head_end + 4);
                                req_t.fetch_add(1, Ordering::AcqRel);
                                let range = head
                                    .lines()
                                    .find_map(|l| l.strip_prefix("range: bytes="))
                                    .and_then(|v| {
                                        let (a, b) = v.trim().split_once('-')?;
                                        let start = a.trim().parse::<usize>().ok()?;
                                        let b = b.trim();
                                        let end = if b.is_empty() {
                                            None
                                        } else {
                                            Some(b.parse::<usize>().ok()?)
                                        };
                                        Some((start, end))
                                    });
                                let len = body.len();
                                match range {
                                    Some((at, _)) if at >= len => {
                                        r416_t.fetch_add(1, Ordering::AcqRel);
                                        let hdr = format!(
                                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\n\r\n"
                                        );
                                        if s.write_all(hdr.as_bytes()).is_err() {
                                            return;
                                        }
                                    }
                                    Some((at, end)) => {
                                        let last = end.map_or(len - 1, |e| e.min(len - 1));
                                        if last < at {
                                            r416_t.fetch_add(1, Ordering::AcqRel);
                                            let hdr = format!(
                                                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\n\r\n"
                                            );
                                            if s.write_all(hdr.as_bytes()).is_err() {
                                                return;
                                            }
                                            continue;
                                        }
                                        let slice = &body[at..=last];
                                        let hdr = format!(
                                            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {at}-{last}/{len}\r\nContent-Length: {}\r\n\r\n",
                                            slice.len()
                                        );
                                        if s.write_all(hdr.as_bytes()).is_err() {
                                            return;
                                        }
                                        // Write in 16 KiB chunks so an abandoned open-ended stream
                                        // reports realistic wire bytes written before peer close.
                                        for chunk in slice.chunks(16 * 1024) {
                                            if s.write_all(chunk).is_err() {
                                                return;
                                            }
                                            wire_t.fetch_add(chunk.len(), Ordering::AcqRel);
                                        }
                                    }
                                    None => {
                                        let hdr = format!(
                                            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\n\r\n"
                                        );
                                        if s.write_all(hdr.as_bytes()).is_err() {
                                            return;
                                        }
                                        for chunk in body.chunks(16 * 1024) {
                                            if s.write_all(chunk).is_err() {
                                                return;
                                            }
                                            wire_t.fetch_add(chunk.len(), Ordering::AcqRel);
                                        }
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
        Self {
            port,
            accepts,
            requests,
            wire_bytes,
            refused_416,
            stop,
        }
    }
}

impl Drop for PlainKeepAliveServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

struct DemuxMetrics {
    video_aus: usize,
    audio_aus: usize,
    net_rx_bytes: i64,
    open_reopens: usize,
    total_reopens: usize,
    summary_line: Option<String>,
}

fn run_demux_to_eof(origin: plx_plex::plex::Origin, want_video: usize) -> DemuxMetrics {
    let mut video_aus = 0usize;
    let mut audio_aus = 0usize;
    FEED_SHARED.seek_to_ns.store(-1, Ordering::Relaxed);
    FEED_SHARED.desired_audio_idx.store(-1, Ordering::Relaxed);
    FEED_SHARED.side_subs_owner.store(false, Ordering::Relaxed);
    FEED_SHARED.demux_failed.store(false, Ordering::Relaxed);
    FEED_SHARED.demux_io_failed.store(false, Ordering::Relaxed);
    FEED_SHARED.dg_net_rx.store(0, Ordering::Relaxed);
    FEED_AUDIO.store(true, Ordering::Relaxed);

    let (video_cap, audio_cap) = crate::player::engine::aq_caps();
    let mut video = plx_play_feed::aq::aq_new(video_cap as c_long);
    let mut audio = plx_play_feed::aq::aq_new(audio_cap as c_long);
    let mut hs = plx_net::stream::http_stream_boxed();
    let (vp, ap, hp) = (
        SendPtr(&mut *video as *mut AuQueue),
        SendPtr(&mut *audio as *mut AuQueue),
        SendPtr(&mut *hs as *mut HttpStream),
    );
    let thread = std::thread::spawn(move || {
        plx_base::eventlog::with_private_log(|| {
            let off = plx_base::task::OffFrame::for_test();
            super::test_support::with_demux_session(|session| {
                demux(
                    &off,
                    origin,
                    "/library/parts/1/file.mp4".into(),
                    "aac".into(),
                    DemuxTransport::new(
                        crate::curlio::range_factory(),
                        crate::curlio::CREDENTIAL_GATE,
                    ),
                    session,
                    None,
                    None,
                    vp,
                    ap,
                    hp,
                )
            });
            std::fs::read_to_string(plx_base::eventlog::events_log()).unwrap_or_default()
        })
    });

    let until = Instant::now() + Duration::from_secs(60);
    while Instant::now() < until {
        let mut progressed = false;
        while let Some(node) = {
            let p = plx_play_feed::aq::aq_pop(&mut *video, std::ptr::null_mut());
            (!p.is_null()).then_some(p)
        } {
            unsafe { libc::free(node as *mut c_void) };
            video_aus += 1;
            progressed = true;
        }
        while let Some(node) = {
            let p = plx_play_feed::aq::aq_pop(&mut *audio, std::ptr::null_mut());
            (!p.is_null()).then_some(p)
        } {
            unsafe { libc::free(node as *mut c_void) };
            audio_aus += 1;
            progressed = true;
        }
        if thread.is_finished() && !progressed {
            break;
        }
        if video_aus >= want_video && thread.is_finished() {
            break;
        }
        if !progressed {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    plx_play_feed::aq::aq_abort(&mut *video);
    plx_play_feed::aq::aq_abort(&mut *audio);
    plx_net::stream::http_shutdown(&mut *hs);
    let stop_by = Instant::now() + Duration::from_secs(10);
    while !thread.is_finished() && Instant::now() < stop_by {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        thread.is_finished(),
        "demuxer did not stop within 10 s of aborting lanes"
    );
    let log = thread.join().unwrap_or_default();
    let net_rx = FEED_SHARED.dg_net_rx.load(Ordering::Relaxed);
    plx_net::stream::http_close(&mut *hs);
    plx_play_feed::aq::aq_destroy(&mut *video);
    plx_play_feed::aq::aq_destroy(&mut *audio);

    let mut open_reopens = 0usize;
    let mut total_reopens = 0usize;
    let mut seen_open_done = false;
    let mut summary_line = None;
    for line in log.lines() {
        if line.contains("ff: container names") || line.contains("ff: AU#0") {
            seen_open_done = true;
        }
        if line.contains("ff: seek_cb reopen ") {
            total_reopens += 1;
            if !seen_open_done {
                open_reopens += 1;
            }
        }
        if line.contains("ff: avio window ") {
            summary_line = Some(line.to_owned());
        }
    }
    DemuxMetrics {
        video_aus,
        audio_aus,
        net_rx_bytes: net_rx,
        open_reopens,
        total_reopens,
        summary_line,
    }
}

fn build_coarse_fixture(tag: &str) -> Option<(Scratch, Vec<u8>, usize, usize)> {
    if !tool_present("ffmpeg") || !tool_present("ffprobe") {
        eprintln!("SKIP coarse_interleave[{tag}]: ffmpeg / ffprobe CLI not installed");
        return None;
    }
    let scratch = Scratch::new(tag);
    let src_path = generate_faststart_mp4(&scratch.0);
    let src_bytes = std::fs::read(&src_path).expect("read source.mp4");
    let (coarse_bytes, top_atoms) = relay_coarse_interleave(&src_bytes);
    let coarse_path = scratch.0.join("coarse.mp4");
    std::fs::write(&coarse_path, &coarse_bytes).expect("write coarse.mp4");
    let expected_video_aus = count_ffprobe_video_packets(&coarse_path);
    assert!(
        expected_video_aus >= 2000,
        "expected ~2250 video packets for 90s 25fps MP4, got {expected_video_aus}"
    );
    Some((scratch, coarse_bytes, top_atoms, expected_video_aus))
}

#[test]
#[ignore = "needs the host build of the bundled FFmpeg and the ffmpeg/ffprobe CLI — run via make check-ffmpeg"]
fn coarse_interleaved_mp4_demuxes_with_window_and_keepalive_over_http() {
    let _serial = plx_base::testlock::serial();
    let Some((_scratch, coarse_bytes, top_atoms, expected_video_aus)) = build_coarse_fixture("http") else {
        return;
    };
    let _ffmpeg = super::image_subtitle_tests::bind_host_ffmpeg();
    let file_size = coarse_bytes.len();
    let wire_limit = (file_size as f64 * 1.3).ceil() as usize;

    let plain_srv = PlainKeepAliveServer::start(Arc::new(coarse_bytes));
    let plain_origin = plx_plex::plex::Origin::http("127.0.0.1", i32::from(plain_srv.port));
    let plain = run_demux_to_eof(plain_origin, expected_video_aus);
    let plain_accepts = plain_srv.accepts.load(Ordering::Acquire);
    let plain_requests = plain_srv.requests.load(Ordering::Acquire);
    let plain_wire = plain_srv.wire_bytes.load(Ordering::Acquire);
    let plain_416 = plain_srv.refused_416.load(Ordering::Acquire);
    eprintln!(
        "coarse_interleave[HTTP]: file={file_size}B atoms={top_atoms} video_aus={}/{expected_video_aus} audio_aus={} \
         accepts={plain_accepts} requests={plain_requests} server_wire={plain_wire}B ({:.2}x) client_rx={}B ({:.2}x) \
         open_reopens={} total_reopens={} refused_416={plain_416} summary={:?}",
        plain.video_aus,
        plain.audio_aus,
        plain_wire as f64 / file_size as f64,
        plain.net_rx_bytes,
        plain.net_rx_bytes as f64 / file_size as f64,
        plain.open_reopens,
        plain.total_reopens,
        plain.summary_line,
    );
    assert_eq!(plain_416, 0, "HTTP: must send no 416");
    assert_eq!(
        plain.video_aus, expected_video_aus,
        "HTTP: all video AUs must arrive"
    );
    assert!(
        plain.summary_line.is_some(),
        "HTTP: demux must emit the `ff: avio window ...` summary line"
    );
    assert!(
        plain.net_rx_bytes as usize <= wire_limit,
        "HTTP: client wire bytes {} ({:.2}x) exceeded 1.3x file ({wire_limit})",
        plain.net_rx_bytes,
        plain.net_rx_bytes as f64 / file_size as f64,
    );
    // Linux loopback autotunes a multi-MiB TCP buffer, so the unpaced server thread can enqueue
    // up to one abandoned initial open-ended `200 OK` (`file_size`) before peer close on hop #1.
    assert!(
        plain_wire <= wire_limit + file_size,
        "HTTP: server wire bytes {plain_wire} ({:.2}x) exceeded 1.3x file + one abandoned initial 200",
        plain_wire as f64 / file_size as f64,
    );
    assert!(
        plain_requests <= top_atoms + 10,
        "HTTP: requests {plain_requests} exceeded top_atoms + 10 ({})",
        top_atoms + 10
    );
    assert!(
        plain.open_reopens <= top_atoms + 2,
        "HTTP: open reopens {} exceeded top_atoms + 2 ({})",
        plain.open_reopens,
        top_atoms + 2
    );
    assert!(
        plain_accepts <= 3,
        "HTTP: accepts {plain_accepts} exceeded 3 (keep-alive broken)"
    );
}

#[test]
#[ignore = "needs the host build of the bundled FFmpeg and the ffmpeg/ffprobe CLI — run via make check-ffmpeg"]
fn coarse_interleaved_mp4_demuxes_with_window_and_keepalive_over_https() {
    let _serial = plx_base::testlock::serial();
    if !(plx_net::net::global_init() && crate::curlio::available()) {
        eprintln!("SKIP coarse_interleave[HTTPS]: libcurl multi unavailable");
        return;
    }
    let Some((_scratch, coarse_bytes, top_atoms, expected_video_aus)) = build_coarse_fixture("https") else {
        return;
    };
    let _ffmpeg = super::image_subtitle_tests::bind_host_ffmpeg();
    let file_size = coarse_bytes.len();
    let wire_limit = (file_size as f64 * 1.3).ceil() as usize;

    const PLEX_DIRECT: &str = "127-0-0-1.0123456789abcdef0123456789abcdef.plex.direct";
    let cert = Arc::new(plx_net::net::mint_ca_issued_cert(
        &[PLEX_DIRECT],
        plx_net::net::ymd_from_now(-1),
        plx_net::net::ymd_from_now(30),
    ));
    let _ca = plx_net::net::TestCaGuard::install(&cert.pem, "coarse-interleave-tls");
    let served = plx_net::net::spawn_observed_keepalive(Arc::clone(&cert), coarse_bytes);
    plx_net::net::resolve::add(&plx_net::net::origin::ResolvePin::for_test(
        PLEX_DIRECT,
        i32::from(served.port),
        std::net::IpAddr::from([127, 0, 0, 1]),
    ));
    let tls_origin = plx_plex::plex::Origin::parse(&format!("https://{PLEX_DIRECT}:{}", served.port))
        .expect("valid https origin");
    let tls = run_demux_to_eof(tls_origin, expected_video_aus);
    let tls_handshakes = served.accepted();
    let tls_requests = served.requests.lock().unwrap().len();
    let tls_416 = served
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|req| {
            let s = String::from_utf8_lossy(req).to_ascii_lowercase();
            s.lines()
                .find_map(|l| l.strip_prefix("range: bytes="))
                .and_then(|v| v.split('-').next())
                .and_then(|a| a.trim().parse::<usize>().ok())
                .is_some_and(|at| at >= file_size)
        })
        .count();
    eprintln!(
        "coarse_interleave[HTTPS]: file={file_size}B atoms={top_atoms} video_aus={}/{expected_video_aus} audio_aus={} \
         handshakes={tls_handshakes} requests={tls_requests} client_rx={}B ({:.2}x) \
         open_reopens={} total_reopens={} refused_416={tls_416} summary={:?}",
        tls.video_aus,
        tls.audio_aus,
        tls.net_rx_bytes,
        tls.net_rx_bytes as f64 / file_size as f64,
        tls.open_reopens,
        tls.total_reopens,
        tls.summary_line,
    );
    assert_eq!(tls_416, 0, "HTTPS: must send no 416");
    assert_eq!(
        tls.video_aus, expected_video_aus,
        "HTTPS: all video AUs must arrive"
    );
    assert!(
        tls.summary_line.is_some(),
        "HTTPS: demux must emit the `ff: avio window ...` summary line"
    );
    assert!(
        tls.net_rx_bytes as usize <= wire_limit,
        "HTTPS: client wire bytes {} ({:.2}x) exceeded 1.3x file ({wire_limit})",
        tls.net_rx_bytes,
        tls.net_rx_bytes as f64 / file_size as f64,
    );
    assert!(
        tls.open_reopens <= top_atoms + 2,
        "HTTPS: open reopens {} exceeded top_atoms + 2 ({})",
        tls.open_reopens,
        top_atoms + 2
    );
    assert!(
        tls_handshakes <= 3,
        "HTTPS: handshakes {tls_handshakes} exceeded 3 (TLS keep-alive broken)"
    );
}
