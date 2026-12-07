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

#[test]
fn each_relay_code_has_its_refusal_and_any_other_is_other() {
    use plx_appkit::watch_party::Refusal;
    let cases = [
        ("room_not_found", Refusal::NotFound),
        ("room_full", Refusal::Full),
        ("room_locked", Refusal::Locked),
        ("invalid_code", Refusal::InvalidCode),
        ("relay_full", Refusal::RelayFull),
        ("unreachable", Refusal::Unreachable),
        ("already_in_room", Refusal::Busy),
        ("forbidden", Refusal::NotAllowed),
        ("no_relay", Refusal::Other),
        ("", Refusal::Other),
    ];
    for (code, refusal) in cases {
        assert_eq!(refusal_of(code), refusal, "{code}");
    }
}

#[test]
fn only_an_asked_call_that_failed_is_a_failure_and_a_new_ask_clears_it() {
    use plx_appkit::watch_party::{Asked, Failure, Refusal};
    use plx_owp::party::PartyError;
    let mut feed = PartyFeed::default();
    feed.ask(3, Asked::Join);
    let failed = Outcome::Failed(PartyError::new("room_full", "full"));
    feed.absorb(&[(2, failed.clone()), (3, Outcome::Done)]);
    assert_eq!(feed.failure(), None, "call 2 was never asked and call 3 succeeded");
    feed.ask(4, Asked::Create);
    feed.absorb(&[(4, failed.clone())]);
    assert_eq!(feed.failure(), Some(Failure { asked: Asked::Create, refusal: Refusal::Full }));
    feed.absorb(&[(4, Outcome::Done)]);
    assert_eq!(feed.failure(), Some(Failure { asked: Asked::Create, refusal: Refusal::Full }), "an answered call is forgotten");
    feed.ask(5, Asked::Leave);
    assert_eq!(feed.failure(), None);
    feed.refuse(Asked::Lock, "forbidden");
    assert_eq!(feed.failure(), Some(Failure { asked: Asked::Lock, refusal: Refusal::NotAllowed }));
}
