//! Plex Companion receiver pure wire codec and Sans-IO state machine (PR 3).

pub(crate) mod machine;
pub(crate) mod wire;

pub(crate) use machine::{CompanionEffect, CompanionEvent, CompanionMachine, PlaybackCommand};
#[cfg(test)]
#[allow(unused_imports)] // Consumed by companion_loopback_tests.rs in PR 4 M3
pub(crate) use machine::State;

pub(crate) use wire::{
    find_http_head_end, is_allowed_origin, parse_content_length, preferred_http_port,
    CompanionIdentity, HttpResponse, LanIp, MirrorCommand, NavAction, PlayMediaCommand,
    TextCommand, TimelineState, TransientServerSpec, MAX_GDM_PACKET_BYTES, MAX_HTTP_HEAD_BYTES,
};
