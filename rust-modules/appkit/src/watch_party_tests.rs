use super::*;

const PLAYING: RoomClock = RoomClock { position_ms: 60_000, running: true, rate: 1.0, at_tick: 1_000 };

#[test]
fn a_running_clock_moves_at_the_room_rate_and_a_paused_one_holds() {
    assert_eq!(PLAYING.at(1_000), 60_000);
    assert_eq!(PLAYING.at(3_000), 62_000);
    assert_eq!(RoomClock { rate: 1.5, ..PLAYING }.at(3_000), 63_000);
    assert_eq!(RoomClock { running: false, ..PLAYING }.at(3_000), 60_000);
}

#[test]
fn the_clock_survives_the_tick_wrapping() {
    let near_the_end = RoomClock { at_tick: u32::MAX - 499, ..PLAYING };
    assert_eq!(near_the_end.at(500), 61_000);
}

#[test]
fn a_later_reading_of_the_same_course_keeps_the_view_equal() {
    let later = RoomClock { position_ms: 62_000 + CLOCK_SLACK_MS, at_tick: 3_000, ..PLAYING };
    assert!(PLAYING.same_course(&later));
    let jumped = RoomClock { position_ms: 62_001 + CLOCK_SLACK_MS, ..later };
    assert!(!PLAYING.same_course(&jumped));
    assert!(!PLAYING.same_course(&RoomClock { running: false, ..later }));
    assert!(!PLAYING.same_course(&RoomClock { rate: 1.5, ..later }));
    let mut view = PartyView { clock: Some(later), ..PartyView::default() };
    view.carry_from(&PartyView { clock: Some(PLAYING), ..PartyView::default() });
    assert_eq!(view.clock, Some(PLAYING));
    let mut moved = PartyView { clock: Some(jumped), ..PartyView::default() };
    moved.carry_from(&PartyView { clock: Some(PLAYING), ..PartyView::default() });
    assert_eq!(moved.clock, Some(jumped));
}

#[test]
fn an_ended_room_keeps_the_code_it_had_and_nothing_else_borrows_one() {
    let before = PartyView { phase: Phase::Room, code: "K7M-Q2X".to_owned(), ..PartyView::default() };
    let mut ended = PartyView { phase: Phase::Ended(Ending::Expired), ..PartyView::default() };
    ended.carry_from(&before);
    assert_eq!(ended.code, "K7M-Q2X");
    let mut outside = PartyView::default();
    outside.carry_from(&before);
    assert_eq!(outside.code, "");
    let mut other = PartyView { phase: Phase::Ended(Ending::Kicked), code: "ABC-DEF".to_owned(), ..PartyView::default() };
    other.carry_from(&before);
    assert_eq!(other.code, "ABC-DEF");
}

#[test]
fn the_host_is_named_and_a_room_includes_a_reconnecting_one() {
    let person = |name: &str, host: bool| Person { peer: name.to_lowercase(), name: name.to_owned(), you: false, host, status: None };
    let view = PartyView { phase: Phase::Reconnecting, people: vec![person("Ann", false), person("Ben", true)], ..PartyView::default() };
    assert_eq!(view.host_name(), Some("Ben"));
    assert!(view.in_room());
    assert!(!PartyView::default().in_room());
    assert!(!PartyView { phase: Phase::Connecting, ..PartyView::default() }.in_room());
}

#[test]
fn each_request_names_what_it_asked() {
    let cases = [
        (WatchPartyReq::Create, Asked::Create),
        (WatchPartyReq::Join { code: "K7MQ2X".to_owned() }, Asked::Join),
        (WatchPartyReq::Leave, Asked::Leave),
        (WatchPartyReq::End, Asked::End),
        (WatchPartyReq::EveryoneControls(true), Asked::Control),
        (WatchPartyReq::Lock(false), Asked::Lock),
        (WatchPartyReq::MakeHost { peer: "ben".to_owned() }, Asked::MakeHost),
        (WatchPartyReq::AcceptMismatch, Asked::Accept),
        (WatchPartyReq::DeclineMismatch, Asked::Decline),
        (WatchPartyReq::SearchAgain, Asked::SearchAgain),
        (WatchPartyReq::AcceptNotice, Asked::Notice),
    ];
    for (request, asked) in cases {
        assert_eq!(request.asked(), asked, "{request:?}");
    }
}

#[test]
fn a_typed_code_keeps_the_31_letters_upper_cased_up_to_six() {
    assert_eq!(code_from("k7m-q2x"), "K7MQ2X");
    assert_eq!(code_from("K7M Q2X9"), "K7MQ2X");
    assert_eq!(code_from("0O1IL"), "", "the letters a code never holds are dropped, not mapped");
    assert_eq!(code_from("ab\u{e9}\u{ff23}cd"), "ABCD");
    assert_eq!(code_from(""), "");
    assert_eq!(CODE_LETTERS.len(), 31);
}
