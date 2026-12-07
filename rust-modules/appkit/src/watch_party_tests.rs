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

#[test]
fn a_speed_reads_as_its_shortest_decimal() {
    let _guard = plx_os::i18n::language_on_this_thread_for_test(plx_os::i18n::Preference::En);
    assert_eq!(speed_text(1500), "1.5×");
    assert_eq!(speed_text(1000), "1×");
    assert_eq!(speed_text(1250), "1.25×");
    assert_eq!(speed_text(750), "0.75×");
}

#[test]
fn a_line_names_who_did_it_or_says_the_room_did() {
    let _guard = plx_os::i18n::language_on_this_thread_for_test(plx_os::i18n::Preference::En);
    let line = |kind: LineKind, by: Option<&str>| line_text(&RoomLine { serial: 1, kind, by: by.map(str::to_owned) }, "Sintel");
    assert_eq!(line(LineKind::Pause, Some("Anna")), "Anna paused");
    assert_eq!(line(LineKind::Pause, None), "Playback paused");
    assert_eq!(line(LineKind::Play, Some("")), "Playback started", "an empty name is no name");
    assert_eq!(line(LineKind::Seek { position_ms: 754_000 }, Some("Ben")), "Ben jumped to 12:34");
    assert_eq!(line(LineKind::Rate { permille: 1500 }, None), "Speed set to 1.5×");
    assert_eq!(line(LineKind::Media, Some("Ben")), "Ben started Sintel");
    assert_eq!(line(LineKind::Host { you: true }, Some("Sam")), "You are now the host");
    assert_eq!(line(LineKind::Host { you: false }, Some("Ben")), "Ben is now the host");
    assert_eq!(line(LineKind::Forbidden, Some("Ben")), "Only the host can control playback");
}

#[test]
fn a_new_line_rises_once_for_its_time_and_the_wait_stays_under_it() {
    let _guard = plx_os::i18n::language_on_this_thread_for_test(plx_os::i18n::Preference::En);
    let line = |serial: u32, kind: LineKind| Some(RoomLine { serial, kind, by: Some("Anna".to_owned()) });
    let mut shown = LineShown::default();
    let mut view = PartyView { phase: Phase::Room, line: line(1, LineKind::Pause), ..PartyView::default() };
    assert!(!shown.follow(&view, 1_000), "a line already there when the player opens is not news");
    assert_eq!(shown.shown(1_000), None);
    view.line = line(2, LineKind::Play);
    assert!(shown.follow(&view, 2_000));
    assert_eq!(shown.shown(2_000), Some("Anna pressed play"));
    assert!(!shown.follow(&view, 3_000), "the same line rises once");
    assert_eq!(shown.shown(2_000 + LINE_MS as u32 - 1), Some("Anna pressed play"));
    assert_eq!(shown.shown(2_000 + LINE_MS as u32), None);
    view.line = line(3, LineKind::Seek { position_ms: 60_000 });
    assert!(shown.follow(&view, 10_000));
    view.line = line(3, LineKind::Seek { position_ms: 120_000 });
    assert!(!shown.follow(&view, 11_000), "a seek on the same line does not rise again");
    assert_eq!(shown.shown(11_000), Some("Anna jumped to 2:00"));
    assert_eq!(shown.shown(11_000 + LINE_MS as u32 - 1), Some("Anna jumped to 2:00"), "and keeps it up");
    view.waiting_on = vec!["Ben".to_owned()];
    shown.follow(&view, 20_000);
    assert_eq!(shown.shown(20_000), Some("Waiting for Ben…"));
    assert_eq!(shown.busy(crate::player_hud::Busy::None), crate::player_hud::Busy::Transport, "the wait turns the busy mark on");
    let failed = crate::player_hud::Busy::Readout(plx_ui::widgets::StatusKind::Failed, c"Playback failed");
    assert_eq!(shown.busy(failed), failed, "and leaves the player's own alone");
    view.waiting_on.clear();
    shown.follow(&view, 21_000);
    assert_eq!(shown.busy(crate::player_hud::Busy::None), crate::player_hud::Busy::None);
}
