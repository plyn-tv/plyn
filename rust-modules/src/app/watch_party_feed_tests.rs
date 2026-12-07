use super::*;
use plx_owp::json::Json;
use plx_owp::party::{EndReason, HostError, PartyError, ResolveError};

const CODE: &str = "K7MQ2X";

fn named(peer: &str, name: &str) -> Json {
    plx_owp::json::read(&format!(r#"{{"peerId":"{peer}","name":"{name}","client":"Example/1.0","host":false}}"#))
        .expect("a participant entry")
        .value
}

fn every_event() -> Vec<PartyEvent> {
    let room = plx_owp::json::read(&format!(r#"{{"code":"{CODE}","participants":[{{"peerId":"peer-ben","name":"Ben"}}]}}"#))
        .expect("a room")
        .value;
    let failure = PartyError { code: "room_not_found".to_owned(), re: Some(CODE.to_owned()), message: format!("no room {CODE} for Ben") };
    vec![
        PartyEvent::Action { kind: "pause".to_owned(), by_peer_id: Some("peer-ben".to_owned()), by: Some(named("peer-ben", "Ben")), by_me: false, room: room.clone() },
        PartyEvent::Action { kind: "seek".to_owned(), by_peer_id: Some("peer-ann".to_owned()), by: Some(named("peer-ann", "Ann")), by_me: true, room },
        PartyEvent::ParticipantJoined { participant: named("peer-ben", "Ben") },
        PartyEvent::ParticipantLeft { participant: named("peer-ben", "Ben") },
        PartyEvent::Error { error: failure.clone() },
        PartyEvent::ResolveFailed { error: ResolveError::Threw(HostError::new("Sintel was not found for Ben")) },
        PartyEvent::PlayBlocked { error: HostError::new("Sintel is blocked for Ben") },
        PartyEvent::Ended { reason: EndReason::Kicked, error: Some(failure) },
    ]
}

fn every_outcome() -> Vec<(u64, Outcome)> {
    vec![
        (1, Outcome::Code(CODE.to_owned())),
        (2, Outcome::Done),
        (3, Outcome::Answer(true)),
        (4, Outcome::Failed(PartyError { code: "room_full".to_owned(), re: Some(CODE.to_owned()), message: format!("{CODE} is full") })),
    ]
}

#[test]
fn no_line_carries_the_code_a_name_a_peer_or_a_title() {
    let lines = lines(&every_outcome(), &every_event(), None);
    assert_eq!(lines.len(), 12);
    for line in &lines {
        for secret in [CODE, "Ben", "Ann", "peer-", "Sintel"] {
            assert!(!line.contains(secret), "{line:?} carries {secret:?}");
        }
    }
}

#[test]
fn the_lines_say_what_happened() {
    let lines = lines(&every_outcome(), &every_event(), None);
    assert_eq!(
        lines,
        [
            "watchparty: call 1 room ok",
            "watchparty: call 2 done",
            "watchparty: call 3 answer true",
            "watchparty: call 4 failed: room_full",
            "watchparty: action pause",
            "watchparty: action seek (mine)",
            "watchparty: a participant joined",
            "watchparty: a participant left",
            "watchparty: error room_not_found",
            "watchparty: resolve failed",
            "watchparty: play blocked",
            "watchparty: ended: kicked (room_not_found)",
        ]
    );
}

#[test]
fn the_state_follows_only_a_pass_that_said_something() {
    let party = super::super::watch_party::WatchParty::in_room_for_test();
    let state = party.state();
    assert!(lines(&[], &[], state).is_empty());
    let said = lines(&[(9, Outcome::Done)], &[], state);
    assert_eq!(said.last().map(String::as_str), Some("watchparty: connected host=false control=true"));
}
