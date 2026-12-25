//! Pure Sans-IO state machine for the Tizen ES+ `PacketSink` lifecycle (`W12b-1`).
//!
//! Owns epoch-scoped lifecycle phases (`Idle` -> `Opening` -> `Configuring` -> `Priming` ->
//! `Prepared` -> `Presenting` -> `Releasing` -> `Quarantined`), sticky `FeedUnavailable` facts on
//! lazy `dlopen`/layout failure, per-stream `ReadyToPrepare` submit gating, HDR10 color re-arm on
//! configure/seek, and `ReleaseOutcome`/`Quarantined` retention when `esplusplayer_destroy != 0`.
#![deny(clippy::wildcard_enum_match_arm)]

use crate::espp::{self, EsCallback, EsStream};
use plx_playback_contract::packet_sink::{
    OpenFailure, OpenFailureKind, OpenFacts, SinkEpoch, SinkErrorClass, SinkEvent, SinkPhase,
    StreamKind, Timestamp,
};

/// Sticky failure recorded on the first `open()` when `libesplusplayer.so` cannot be bound or its
/// exported struct sizes disagree with this build's `#[repr(C)]` layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedUnavailableReason {
    DlopenFailed,
    LayoutMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TeardownOutcome {
    Clean,
    Leaked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitGate {
    Allow,
    NotReady,
    WaitSeekReady,
    BadPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamReady {
    pub has_video: bool,
    pub has_audio: bool,
    pub video_ready: bool,
    pub audio_ready: bool,
    pub video_eos: bool,
    pub audio_eos: bool,
}

impl StreamReady {
    pub const NONE: Self = Self {
        has_video: false,
        has_audio: false,
        video_ready: false,
        audio_ready: false,
        video_eos: false,
        audio_eos: false,
    };

    pub fn is_ready(self, stream: StreamKind) -> bool {
        match stream {
            StreamKind::Video => self.has_video && self.video_ready,
            StreamKind::Audio => self.has_audio && self.audio_ready,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EsPlusPhase {
    Idle,
    Opening {
        epoch: SinkEpoch,
        has_video: bool,
        has_audio: bool,
    },
    Configuring {
        epoch: SinkEpoch,
        streams: StreamReady,
    },
    Priming {
        epoch: SinkEpoch,
        streams: StreamReady,
    },
    Prepared {
        epoch: SinkEpoch,
        streams: StreamReady,
    },
    Presenting {
        epoch: SinkEpoch,
        streams: StreamReady,
        paused: bool,
        seeking: bool,
        eos_emitted: bool,
    },
    Releasing {
        epoch: SinkEpoch,
    },
    Quarantined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EsPlusState {
    pub unavailable: Option<FeedUnavailableReason>,
    pub phase: EsPlusPhase,
    pub display_bound: bool,
    pub send_color_next_video: bool,
}

impl EsPlusState {
    pub const INITIAL: Self = Self {
        unavailable: None,
        phase: EsPlusPhase::Idle,
        display_bound: false,
        send_color_next_video: false,
    };
}

impl Default for EsPlusState {
    fn default() -> Self {
        Self::INITIAL
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EsPlusEvent {
    OpenRequested {
        epoch: SinkEpoch,
        has_video: bool,
        has_audio: bool,
    },
    ApiLoadFailed {
        epoch: SinkEpoch,
        reason: FeedUnavailableReason,
    },
    OpenCompleted {
        epoch: SinkEpoch,
        bound: bool,
        rc: i32,
        leaked: bool,
    },
    PlaceTimedOut {
        epoch: SinkEpoch,
    },
    ConfigureApplied {
        epoch: SinkEpoch,
        has_video: bool,
        has_audio: bool,
        has_hdr_color: bool,
    },
    NativeCallback {
        epoch: SinkEpoch,
        cb: EsCallback,
    },
    StartRequested {
        epoch: SinkEpoch,
    },
    PauseRequested {
        epoch: SinkEpoch,
    },
    ResumeRequested {
        epoch: SinkEpoch,
    },
    SeekRequested {
        epoch: SinkEpoch,
        target_ms: u64,
    },
    StreamNotPrepared {
        epoch: SinkEpoch,
        stream: StreamKind,
    },
    EosRequested {
        epoch: SinkEpoch,
        stream: StreamKind,
    },
    ColorSent {
        epoch: SinkEpoch,
    },
    ReleaseRequested,
    TeardownCompleted {
        epoch: SinkEpoch,
        outcome: TeardownOutcome,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EsPlusEffect {
    RunWorkerOpen { epoch: SinkEpoch },
    RunWorkerConfigure { epoch: SinkEpoch },
    RunWorkerStart { epoch: SinkEpoch },
    RunWorkerPause { epoch: SinkEpoch },
    RunWorkerResume { epoch: SinkEpoch },
    RunWorkerSeek { epoch: SinkEpoch, target_ms: u64 },
    RunWorkerEos { epoch: SinkEpoch, stream: StreamKind },
    RunWorkerTeardown { epoch: SinkEpoch },
    EmitSink { epoch: SinkEpoch, kind: EmittedSinkEvent },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmittedSinkEvent {
    OpenedOk,
    OpenedErr { code: i64 },
    ReadyForData { stream: StreamKind },
    Prepared { ok: bool },
    SeekReady { stream: StreamKind, resume_from_ms: u64 },
    SeekDone,
    Underrun { stream: StreamKind },
    Eos,
    DecoderRevoked,
    Error { class: SinkErrorClass, code: i64 },
}

impl EmittedSinkEvent {
    pub fn into_sink_event(self) -> SinkEvent {
        match self {
            Self::OpenedOk => SinkEvent::Opened(Ok(OpenFacts {
                audio_pts_offset_ns: 0,
                applied_rate_permille: plx_playback_contract::RATE_NORMAL,
            })),
            Self::OpenedErr { code } => SinkEvent::Opened(Err(OpenFailure {
                kind: OpenFailureKind::Refused,
                code,
            })),
            Self::ReadyForData { stream } => SinkEvent::ReadyForData { stream },
            Self::Prepared { ok } => SinkEvent::Prepared { ok },
            Self::SeekReady { stream, resume_from_ms } => {
                let ns = i64::try_from(resume_from_ms)
                    .ok()
                    .and_then(|ms| ms.checked_mul(1_000_000))
                    .unwrap_or(i64::MAX);
                SinkEvent::SeekReady { stream, resume_from: Timestamp(ns) }
            }
            Self::SeekDone => SinkEvent::SeekDone,
            Self::Underrun { stream } => SinkEvent::Underrun { stream },
            Self::Eos => SinkEvent::Eos,
            Self::DecoderRevoked => SinkEvent::DecoderRevoked,
            Self::Error { class, code } => SinkEvent::Error { class, code },
        }
    }
}

pub fn stream_kind(stream: EsStream) -> StreamKind {
    match stream {
        EsStream::Video => StreamKind::Video,
        EsStream::Audio => StreamKind::Audio,
    }
}

pub fn classify_esplus_error(code: i32) -> SinkErrorClass {
    match code {
        -12 | -105 | -13 | -26476500 => SinkErrorClass::Resource,
        -26476506 => SinkErrorClass::Network,
        -26476498 | -26476497 | -26476509 | -26472440 => SinkErrorClass::Codec,
        -22 | -38 | -26476511 | -26476510 => SinkErrorClass::Pipeline,
        _ => SinkErrorClass::Unknown,
    }
}

/// Pure single-writer Sans-IO machine for the Tizen `EsPlusSink` lifecycle.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EsPlusMachine {
    state: EsPlusState,
}

impl EsPlusMachine {
    pub fn new() -> Self {
        Self { state: EsPlusState::INITIAL }
    }

    pub fn step(&mut self, event: EsPlusEvent) -> Vec<EsPlusEffect> {
        let mut fx = Vec::new();
        self.transition(event, &mut fx);
        fx
    }

    pub fn step_into(&mut self, event: EsPlusEvent, fx: &mut Vec<EsPlusEffect>) {
        self.transition(event, fx);
    }

    pub fn state(&self) -> EsPlusState {
        self.state
    }

    pub fn phase(&self) -> SinkPhase {
        match self.state.phase {
            EsPlusPhase::Idle => SinkPhase::Idle,
            EsPlusPhase::Opening { .. } => SinkPhase::Opening,
            EsPlusPhase::Configuring { .. } => SinkPhase::Configuring,
            EsPlusPhase::Priming { .. } => SinkPhase::Priming,
            EsPlusPhase::Prepared { .. } => SinkPhase::Prepared,
            EsPlusPhase::Presenting { .. } => SinkPhase::Presenting,
            EsPlusPhase::Releasing { .. } => SinkPhase::Releasing,
            EsPlusPhase::Quarantined => SinkPhase::Quarantined,
        }
    }

    pub fn current_epoch(&self) -> Option<SinkEpoch> {
        match self.state.phase {
            EsPlusPhase::Idle | EsPlusPhase::Quarantined => None,
            EsPlusPhase::Opening { epoch, .. }
            | EsPlusPhase::Configuring { epoch, .. }
            | EsPlusPhase::Priming { epoch, .. }
            | EsPlusPhase::Prepared { epoch, .. }
            | EsPlusPhase::Presenting { epoch, .. }
            | EsPlusPhase::Releasing { epoch } => Some(epoch),
        }
    }

    pub fn unavailable(&self) -> Option<FeedUnavailableReason> {
        self.state.unavailable
    }

    pub fn display_bound(&self) -> bool {
        self.state.display_bound
    }

    pub fn is_quarantined(&self) -> bool {
        matches!(self.state.phase, EsPlusPhase::Quarantined)
    }

    pub fn should_send_color_on_video(&self) -> bool {
        self.state.send_color_next_video
    }

    pub fn is_ready_for(&self, stream: StreamKind) -> bool {
        match self.state.phase {
            EsPlusPhase::Priming { streams, .. }
            | EsPlusPhase::Prepared { streams, .. }
            | EsPlusPhase::Presenting { streams, .. } => streams.is_ready(stream),
            EsPlusPhase::Idle
            | EsPlusPhase::Opening { .. }
            | EsPlusPhase::Configuring { .. }
            | EsPlusPhase::Releasing { .. }
            | EsPlusPhase::Quarantined => false,
        }
    }

    pub fn can_accept_submit(&self, stream: StreamKind) -> SubmitGate {
        match self.state.phase {
            EsPlusPhase::Priming { streams, .. } | EsPlusPhase::Prepared { streams, .. } => {
                if streams.is_ready(stream) {
                    SubmitGate::Allow
                } else {
                    SubmitGate::NotReady
                }
            }
            EsPlusPhase::Presenting { streams, seeking, .. } => {
                if streams.is_ready(stream) {
                    SubmitGate::Allow
                } else if seeking {
                    SubmitGate::WaitSeekReady
                } else {
                    SubmitGate::NotReady
                }
            }
            EsPlusPhase::Idle
            | EsPlusPhase::Opening { .. }
            | EsPlusPhase::Configuring { .. }
            | EsPlusPhase::Releasing { .. }
            | EsPlusPhase::Quarantined => SubmitGate::BadPhase,
        }
    }

    fn transition(&mut self, event: EsPlusEvent, fx: &mut Vec<EsPlusEffect>) {
        match event {
            EsPlusEvent::OpenRequested { epoch, has_video, has_audio } => {
                if self.state.unavailable.is_some() {
                    return;
                }
                match self.state.phase {
                    EsPlusPhase::Idle => {
                        self.state.phase = EsPlusPhase::Opening { epoch, has_video, has_audio };
                        self.state.display_bound = false;
                        self.state.send_color_next_video = false;
                        fx.push(EsPlusEffect::RunWorkerOpen { epoch });
                    }
                    EsPlusPhase::Opening { .. }
                    | EsPlusPhase::Configuring { .. }
                    | EsPlusPhase::Priming { .. }
                    | EsPlusPhase::Prepared { .. }
                    | EsPlusPhase::Presenting { .. }
                    | EsPlusPhase::Releasing { .. }
                    | EsPlusPhase::Quarantined => {}
                }
            }
            EsPlusEvent::ApiLoadFailed { epoch, reason } => {
                if let EsPlusPhase::Opening { epoch: active, .. } = self.state.phase {
                    if active == epoch {
                        self.state.unavailable = Some(reason);
                        self.state.phase = EsPlusPhase::Idle;
                        self.state.display_bound = false;
                        self.state.send_color_next_video = false;
                        fx.push(EsPlusEffect::EmitSink {
                            epoch,
                            kind: EmittedSinkEvent::OpenedErr { code: -1 },
                        });
                    }
                }
            }
            EsPlusEvent::OpenCompleted { epoch, bound, rc, leaked } => match self.state.phase {
                EsPlusPhase::Opening { epoch: active, has_video, has_audio } => {
                    if active == epoch {
                        if rc == 0 && !leaked {
                            let streams = StreamReady {
                                has_video,
                                has_audio,
                                ..StreamReady::NONE
                            };
                            self.state.display_bound = bound;
                            self.state.phase = EsPlusPhase::Configuring { epoch, streams };
                            fx.push(EsPlusEffect::EmitSink {
                                epoch,
                                kind: EmittedSinkEvent::OpenedOk,
                            });
                        } else {
                            self.state.phase =
                                if leaked { EsPlusPhase::Quarantined } else { EsPlusPhase::Idle };
                            self.state.display_bound = false;
                            self.state.send_color_next_video = false;
                            fx.push(EsPlusEffect::EmitSink {
                                epoch,
                                kind: EmittedSinkEvent::OpenedErr {
                                    code: i64::from(if rc == 0 { -1 } else { rc }),
                                },
                            });
                        }
                    }
                }
                EsPlusPhase::Releasing { epoch: active } => {
                    if active == epoch && leaked {
                        self.state.phase = EsPlusPhase::Quarantined;
                        self.state.display_bound = false;
                        self.state.send_color_next_video = false;
                    }
                }
                EsPlusPhase::Idle
                | EsPlusPhase::Configuring { .. }
                | EsPlusPhase::Priming { .. }
                | EsPlusPhase::Prepared { .. }
                | EsPlusPhase::Presenting { .. }
                | EsPlusPhase::Quarantined => {}
            }
            EsPlusEvent::PlaceTimedOut { epoch } => match self.state.phase {
                EsPlusPhase::Opening { epoch: active, .. }
                | EsPlusPhase::Configuring { epoch: active, .. }
                | EsPlusPhase::Priming { epoch: active, .. }
                | EsPlusPhase::Prepared { epoch: active, .. }
                | EsPlusPhase::Presenting { epoch: active, .. }
                | EsPlusPhase::Releasing { epoch: active } => {
                    if active == epoch {
                        self.state.phase = EsPlusPhase::Quarantined;
                        self.state.display_bound = false;
                        self.state.send_color_next_video = false;
                        fx.push(EsPlusEffect::EmitSink {
                            epoch,
                            kind: EmittedSinkEvent::Error {
                                class: SinkErrorClass::Pipeline,
                                code: -110,
                            },
                        });
                    }
                }
                EsPlusPhase::Idle | EsPlusPhase::Quarantined => {}
            }
            EsPlusEvent::ConfigureApplied { epoch, has_video, has_audio, has_hdr_color } => {
                match self.state.phase {
                    EsPlusPhase::Opening { epoch: active, .. }
                    | EsPlusPhase::Configuring { epoch: active, .. } => {
                        if active == epoch {
                            self.state.phase = EsPlusPhase::Priming {
                                epoch,
                                streams: StreamReady { has_video, has_audio, ..StreamReady::NONE },
                            };
                            self.state.send_color_next_video = has_hdr_color;
                            fx.push(EsPlusEffect::RunWorkerConfigure { epoch });
                        }
                    }
                    EsPlusPhase::Idle
                    | EsPlusPhase::Priming { .. }
                    | EsPlusPhase::Prepared { .. }
                    | EsPlusPhase::Presenting { .. }
                    | EsPlusPhase::Releasing { .. }
                    | EsPlusPhase::Quarantined => {}
                }
            }
            EsPlusEvent::NativeCallback { epoch, cb } => {
                let active_matches = match self.state.phase {
                    EsPlusPhase::Opening { epoch: active, .. }
                    | EsPlusPhase::Configuring { epoch: active, .. }
                    | EsPlusPhase::Priming { epoch: active, .. }
                    | EsPlusPhase::Prepared { epoch: active, .. }
                    | EsPlusPhase::Presenting { epoch: active, .. } => active == epoch,
                    EsPlusPhase::Idle | EsPlusPhase::Releasing { .. } | EsPlusPhase::Quarantined => false,
                };
                if !active_matches {
                    return;
                }
                match cb {
                    EsCallback::ReadyToPrepare(s) => {
                        let stream = stream_kind(s);
                        match self.state.phase {
                            EsPlusPhase::Priming { epoch: ep, mut streams } => {
                                match stream {
                                    StreamKind::Video => streams.video_ready = true,
                                    StreamKind::Audio => streams.audio_ready = true,
                                }
                                self.state.phase = EsPlusPhase::Priming { epoch: ep, streams };
                                fx.push(EsPlusEffect::EmitSink {
                                    epoch,
                                    kind: EmittedSinkEvent::ReadyForData { stream },
                                });
                            }
                            EsPlusPhase::Prepared { epoch: ep, mut streams } => {
                                match stream {
                                    StreamKind::Video => streams.video_ready = true,
                                    StreamKind::Audio => streams.audio_ready = true,
                                }
                                self.state.phase = EsPlusPhase::Prepared { epoch: ep, streams };
                                fx.push(EsPlusEffect::EmitSink {
                                    epoch,
                                    kind: EmittedSinkEvent::ReadyForData { stream },
                                });
                            }
                            EsPlusPhase::Presenting { epoch: ep, mut streams, paused, seeking, eos_emitted } => {
                                match stream {
                                    StreamKind::Video => streams.video_ready = true,
                                    StreamKind::Audio => streams.audio_ready = true,
                                }
                                self.state.phase = EsPlusPhase::Presenting {
                                    epoch: ep,
                                    streams,
                                    paused,
                                    seeking,
                                    eos_emitted,
                                };
                                fx.push(EsPlusEffect::EmitSink {
                                    epoch,
                                    kind: EmittedSinkEvent::ReadyForData { stream },
                                });
                            }
                            EsPlusPhase::Opening { .. }
                            | EsPlusPhase::Configuring { .. }
                            | EsPlusPhase::Idle
                            | EsPlusPhase::Releasing { .. }
                            | EsPlusPhase::Quarantined => {}
                        }
                    }
                    EsCallback::PrepareDone(ok) => {
                        if let EsPlusPhase::Priming { epoch: ep, streams } = self.state.phase {
                            if ok {
                                self.state.phase = EsPlusPhase::Prepared { epoch: ep, streams };
                            }
                            fx.push(EsPlusEffect::EmitSink {
                                epoch,
                                kind: EmittedSinkEvent::Prepared { ok },
                            });
                        }
                    }
                    EsCallback::Buffer(s, status) => {
                        if status == espp::BUFFER_UNDERRUN {
                            fx.push(EsPlusEffect::EmitSink {
                                epoch,
                                kind: EmittedSinkEvent::Underrun { stream: stream_kind(s) },
                            });
                        }
                    }
                    EsCallback::Eos => match self.state.phase {
                        EsPlusPhase::Presenting { epoch: ep, streams, paused, seeking, eos_emitted } => {
                            if !eos_emitted {
                                self.state.phase = EsPlusPhase::Presenting {
                                    epoch: ep,
                                    streams,
                                    paused,
                                    seeking,
                                    eos_emitted: true,
                                };
                                fx.push(EsPlusEffect::EmitSink { epoch, kind: EmittedSinkEvent::Eos });
                            }
                        }
                        EsPlusPhase::Prepared { .. } | EsPlusPhase::Priming { .. } => {
                            fx.push(EsPlusEffect::EmitSink { epoch, kind: EmittedSinkEvent::Eos });
                        }
                        EsPlusPhase::Idle
                        | EsPlusPhase::Opening { .. }
                        | EsPlusPhase::Configuring { .. }
                        | EsPlusPhase::Releasing { .. }
                        | EsPlusPhase::Quarantined => {}
                    },
                    EsCallback::SeekDone => {
                        if let EsPlusPhase::Presenting {
                            epoch: ep,
                            mut streams,
                            paused,
                            seeking: _,
                            eos_emitted,
                        } = self.state.phase
                        {
                            if streams.has_video {
                                streams.video_ready = true;
                            }
                            if streams.has_audio {
                                streams.audio_ready = true;
                            }
                            self.state.phase = EsPlusPhase::Presenting {
                                epoch: ep,
                                streams,
                                paused,
                                seeking: false,
                                eos_emitted,
                            };
                        }
                        fx.push(EsPlusEffect::EmitSink { epoch, kind: EmittedSinkEvent::SeekDone });
                    }
                    EsCallback::ReadyToSeek(s, resume_from_ms) => {
                        let stream = stream_kind(s);
                        if let EsPlusPhase::Presenting {
                            epoch: ep,
                            mut streams,
                            paused,
                            seeking,
                            eos_emitted,
                        } = self.state.phase
                        {
                            match stream {
                                StreamKind::Video => streams.video_ready = true,
                                StreamKind::Audio => streams.audio_ready = true,
                            }
                            self.state.phase = EsPlusPhase::Presenting {
                                epoch: ep,
                                streams,
                                paused,
                                seeking,
                                eos_emitted,
                            };
                        }
                        fx.push(EsPlusEffect::EmitSink {
                            epoch,
                            kind: EmittedSinkEvent::SeekReady { stream, resume_from_ms },
                        });
                    }
                    EsCallback::ResourceConflicted => {
                        fx.push(EsPlusEffect::EmitSink {
                            epoch,
                            kind: EmittedSinkEvent::DecoderRevoked,
                        });
                    }
                    EsCallback::Error(code) => {
                        fx.push(EsPlusEffect::EmitSink {
                            epoch,
                            kind: EmittedSinkEvent::Error {
                                class: classify_esplus_error(code),
                                code: i64::from(code),
                            },
                        });
                    }
                    EsCallback::FirstFrame => {}
                }
            }
            EsPlusEvent::StartRequested { epoch } => match self.state.phase {
                EsPlusPhase::Priming { epoch: active, streams }
                | EsPlusPhase::Prepared { epoch: active, streams } => {
                    if active == epoch {
                        self.state.phase = EsPlusPhase::Presenting {
                            epoch,
                            streams,
                            paused: false,
                            seeking: false,
                            eos_emitted: false,
                        };
                        fx.push(EsPlusEffect::RunWorkerStart { epoch });
                    }
                }
                EsPlusPhase::Presenting { epoch: active, .. } => {
                    if active == epoch {
                        fx.push(EsPlusEffect::RunWorkerStart { epoch });
                    }
                }
                EsPlusPhase::Idle
                | EsPlusPhase::Opening { .. }
                | EsPlusPhase::Configuring { .. }
                | EsPlusPhase::Releasing { .. }
                | EsPlusPhase::Quarantined => {}
            },
            EsPlusEvent::PauseRequested { epoch } => {
                if let EsPlusPhase::Presenting { epoch: active, streams, paused: _, seeking, eos_emitted } =
                    self.state.phase
                {
                    if active == epoch {
                        self.state.phase = EsPlusPhase::Presenting {
                            epoch,
                            streams,
                            paused: true,
                            seeking,
                            eos_emitted,
                        };
                        fx.push(EsPlusEffect::RunWorkerPause { epoch });
                    }
                }
            }
            EsPlusEvent::ResumeRequested { epoch } => {
                if let EsPlusPhase::Presenting { epoch: active, streams, paused: _, seeking, eos_emitted } =
                    self.state.phase
                {
                    if active == epoch {
                        self.state.phase = EsPlusPhase::Presenting {
                            epoch,
                            streams,
                            paused: false,
                            seeking,
                            eos_emitted,
                        };
                        fx.push(EsPlusEffect::RunWorkerResume { epoch });
                    }
                }
            }
            EsPlusEvent::SeekRequested { epoch, target_ms } => match self.state.phase {
                EsPlusPhase::Priming { epoch: active, mut streams } => {
                    if active == epoch {
                        streams.video_ready = false;
                        streams.audio_ready = false;
                        streams.video_eos = false;
                        streams.audio_eos = false;
                        self.state.phase = EsPlusPhase::Presenting {
                            epoch,
                            streams,
                            paused: false,
                            seeking: true,
                            eos_emitted: false,
                        };
                        self.state.send_color_next_video = true;
                        fx.push(EsPlusEffect::RunWorkerSeek { epoch, target_ms });
                    }
                }
                EsPlusPhase::Prepared { epoch: active, mut streams } => {
                    if active == epoch {
                        streams.video_ready = false;
                        streams.audio_ready = false;
                        streams.video_eos = false;
                        streams.audio_eos = false;
                        self.state.phase = EsPlusPhase::Presenting {
                            epoch,
                            streams,
                            paused: false,
                            seeking: true,
                            eos_emitted: false,
                        };
                        self.state.send_color_next_video = true;
                        fx.push(EsPlusEffect::RunWorkerSeek { epoch, target_ms });
                    }
                }
                EsPlusPhase::Presenting {
                    epoch: active,
                    mut streams,
                    paused,
                    seeking: _,
                    eos_emitted: _,
                } => {
                    if active == epoch {
                        streams.video_ready = false;
                        streams.audio_ready = false;
                        streams.video_eos = false;
                        streams.audio_eos = false;
                        self.state.phase = EsPlusPhase::Presenting {
                            epoch,
                            streams,
                            paused,
                            seeking: true,
                            eos_emitted: false,
                        };
                        self.state.send_color_next_video = true;
                        fx.push(EsPlusEffect::RunWorkerSeek { epoch, target_ms });
                    }
                }
                EsPlusPhase::Idle
                | EsPlusPhase::Opening { .. }
                | EsPlusPhase::Configuring { .. }
                | EsPlusPhase::Releasing { .. }
                | EsPlusPhase::Quarantined => {}
            },
            EsPlusEvent::StreamNotPrepared { epoch, stream } => match self.state.phase {
                EsPlusPhase::Priming { epoch: active, mut streams } => {
                    if active == epoch {
                        match stream {
                            StreamKind::Video => streams.video_ready = false,
                            StreamKind::Audio => streams.audio_ready = false,
                        }
                        self.state.phase = EsPlusPhase::Priming { epoch, streams };
                    }
                }
                EsPlusPhase::Prepared { epoch: active, mut streams } => {
                    if active == epoch {
                        match stream {
                            StreamKind::Video => streams.video_ready = false,
                            StreamKind::Audio => streams.audio_ready = false,
                        }
                        self.state.phase = EsPlusPhase::Prepared { epoch, streams };
                    }
                }
                EsPlusPhase::Presenting {
                    epoch: active,
                    mut streams,
                    paused,
                    seeking: _,
                    eos_emitted,
                } => {
                    if active == epoch {
                        match stream {
                            StreamKind::Video => streams.video_ready = false,
                            StreamKind::Audio => streams.audio_ready = false,
                        }
                        self.state.phase = EsPlusPhase::Presenting {
                            epoch,
                            streams,
                            paused,
                            seeking: true,
                            eos_emitted,
                        };
                    }
                }
                EsPlusPhase::Idle
                | EsPlusPhase::Opening { .. }
                | EsPlusPhase::Configuring { .. }
                | EsPlusPhase::Releasing { .. }
                | EsPlusPhase::Quarantined => {}
            },
            EsPlusEvent::EosRequested { epoch, stream } => match self.state.phase {
                EsPlusPhase::Priming { epoch: active, mut streams } => {
                    if active == epoch {
                        match stream {
                            StreamKind::Video => streams.video_eos = true,
                            StreamKind::Audio => streams.audio_eos = true,
                        }
                        self.state.phase = EsPlusPhase::Priming { epoch, streams };
                        fx.push(EsPlusEffect::RunWorkerEos { epoch, stream });
                    }
                }
                EsPlusPhase::Prepared { epoch: active, mut streams } => {
                    if active == epoch {
                        match stream {
                            StreamKind::Video => streams.video_eos = true,
                            StreamKind::Audio => streams.audio_eos = true,
                        }
                        self.state.phase = EsPlusPhase::Prepared { epoch, streams };
                        fx.push(EsPlusEffect::RunWorkerEos { epoch, stream });
                    }
                }
                EsPlusPhase::Presenting { epoch: active, mut streams, paused, seeking, eos_emitted } => {
                    if active == epoch {
                        match stream {
                            StreamKind::Video => streams.video_eos = true,
                            StreamKind::Audio => streams.audio_eos = true,
                        }
                        self.state.phase = EsPlusPhase::Presenting {
                            epoch,
                            streams,
                            paused,
                            seeking,
                            eos_emitted,
                        };
                        fx.push(EsPlusEffect::RunWorkerEos { epoch, stream });
                    }
                }
                EsPlusPhase::Idle
                | EsPlusPhase::Opening { .. }
                | EsPlusPhase::Configuring { .. }
                | EsPlusPhase::Releasing { .. }
                | EsPlusPhase::Quarantined => {}
            },
            EsPlusEvent::ColorSent { epoch } => {
                if self.current_epoch() == Some(epoch) {
                    self.state.send_color_next_video = false;
                }
            }
            EsPlusEvent::ReleaseRequested => match self.state.phase {
                EsPlusPhase::Opening { epoch, .. }
                | EsPlusPhase::Configuring { epoch, .. }
                | EsPlusPhase::Priming { epoch, .. }
                | EsPlusPhase::Prepared { epoch, .. }
                | EsPlusPhase::Presenting { epoch, .. } => {
                    self.state.phase = EsPlusPhase::Releasing { epoch };
                    self.state.display_bound = false;
                    self.state.send_color_next_video = false;
                    fx.push(EsPlusEffect::RunWorkerTeardown { epoch });
                }
                EsPlusPhase::Idle | EsPlusPhase::Releasing { .. } | EsPlusPhase::Quarantined => {}
            },
            EsPlusEvent::TeardownCompleted { epoch, outcome } => {
                if let EsPlusPhase::Releasing { epoch: active } = self.state.phase {
                    if active == epoch {
                        self.state.display_bound = false;
                        self.state.send_color_next_video = false;
                        self.state.phase = match outcome {
                            TeardownOutcome::Clean => EsPlusPhase::Idle,
                            TeardownOutcome::Leaked => EsPlusPhase::Quarantined,
                        };
                    }
                }
            }
        }
    }
}
