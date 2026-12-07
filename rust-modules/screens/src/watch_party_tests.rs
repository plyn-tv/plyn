use super::*;

fn outside() -> PartyView {
    PartyView { name: "Sam".to_owned(), notice_due: true, ..PartyView::default() }
}

fn keys(form: &Form<RowId, Act, SettingsPage>) -> Vec<RowId> {
    [RowId::Create, RowId::Join, RowId::Leave].into_iter().filter(|id| form.contains(id)).collect()
}

#[test]
fn outside_a_room_the_page_offers_create_and_join_and_neither_while_connecting() {
    assert_eq!(keys(&party_form(&outside())), [RowId::Create, RowId::Join]);
    let connecting = PartyView { phase: Phase::Connecting, ..outside() };
    assert_eq!(keys(&party_form(&connecting)), [], "both rows stay drawn but take no focus");
    let ended = PartyView { phase: Phase::Ended(plx_appkit::watch_party::Ending::Expired), ..outside() };
    assert_eq!(keys(&party_form(&ended)), [RowId::Create, RowId::Join]);
}

#[test]
fn in_a_room_the_page_offers_leave() {
    for phase in [Phase::Room, Phase::Reconnecting] {
        assert_eq!(keys(&party_form(&PartyView { phase, ..outside() })), [RowId::Leave]);
    }
}

#[test]
fn the_sentence_says_what_the_page_is_doing() {
    assert_eq!(sentence(&outside()), msg::watch_party_copy());
    assert_eq!(sentence(&PartyView { phase: Phase::Connecting, ..outside() }), msg::watch_party_connecting());
    let full = Some(Failure { asked: Asked::Create, refusal: Refusal::RelayFull });
    assert_eq!(sentence(&PartyView { failure: full, ..outside() }), msg::watch_party_refused_relay_full());
    let joined = Some(Failure { asked: Asked::Join, refusal: Refusal::NotFound });
    assert_eq!(sentence(&PartyView { failure: joined, ..outside() }), msg::watch_party_copy(), "the join page says its own");
    assert_eq!(sentence(&PartyView { failure: full, phase: Phase::Room, ..outside() }), msg::watch_party_copy());
}

#[test]
fn each_refusal_has_its_words() {
    assert_eq!(create_refusal(Refusal::Unreachable), msg::watch_party_refused_unreachable());
    assert_eq!(create_refusal(Refusal::Other), msg::watch_party_refused_create());
    assert_eq!(join_refusal(Refusal::NotFound), msg::watch_party_refused_not_found());
    assert_eq!(join_refusal(Refusal::Full), msg::watch_party_refused_full());
    assert_eq!(join_refusal(Refusal::Locked), msg::watch_party_refused_locked());
    assert_eq!(join_refusal(Refusal::InvalidCode), msg::watch_party_refused_invalid());
    assert_eq!(join_refusal(Refusal::RelayFull), msg::watch_party_refused_unreachable());
    assert_eq!(join_refusal(Refusal::Other), msg::watch_party_refused_join());
}

#[test]
fn the_notice_names_who_the_others_will_see() {
    let paragraphs = notice_paragraphs("Sam");
    assert_eq!(paragraphs.len(), 3);
    assert_eq!(paragraphs[0], msg::watch_party_notice_body());
    assert!(paragraphs[1].contains("Sam"));
    assert!(paragraphs[2].contains("openwatch.party/privacy"));
}

#[test]
fn the_privacy_line_names_the_profile_only_when_there_is_a_name() {
    assert_eq!(privacy_line(""), msg::watch_party_privacy_relays());
    let named = privacy_line("Sam");
    assert!(named.starts_with(msg::watch_party_privacy_relays()));
    assert!(named.ends_with(&msg::watch_party_seen_as("Sam")));
}

#[test]
fn typing_keeps_the_code_letters_and_the_sixth_joins_once() {
    let commit = |text: &str| TextEdit::Commit(text.into());
    assert_eq!(typed("", &commit("k7m"), false, None), Typed { code: "K7M".to_owned(), send: None });
    assert_eq!(typed("K7MQ", &commit("2"), false, None), Typed { code: "K7MQ2".to_owned(), send: None }, "five letters wait for the sixth");
    assert_eq!(typed("K7MQ2", &commit("x"), false, None), Typed { code: "K7MQ2X".to_owned(), send: Some("K7MQ2X".to_owned()) });
    assert_eq!(typed("K7", &commit("k7m-q2x"), false, None).code, "K7MQ2X", "a prediction replaces the word typed so far");
    assert_eq!(typed("K7MQ2X", &commit("9"), false, Some("K7MQ2X")), Typed { code: "K7MQ2X".to_owned(), send: None });
    assert_eq!(typed("K7MQ2", &commit("x"), false, Some("K7MQ2X")), Typed { code: "K7MQ2X".to_owned(), send: None });
    assert_eq!(typed("K7MQ2X", &TextEdit::Backspace, false, Some("K7MQ2X")).code, "K7MQ2");
    assert_eq!(typed("K7MQ2Z", &commit("a"), true, None), Typed { code: "A".to_owned(), send: None }, "a key after an error starts over");
    assert_eq!(typed("", &commit("ab0o1il"), false, None).code, "AB");
}

#[test]
fn a_number_key_of_the_remote_types_its_digit() {
    assert_eq!(digit_edit(u32::from(b'7'), 0), Some(TextEdit::Commit("7".into())));
    assert_eq!(digit_edit(0, u32::from(b'3')), Some(TextEdit::Commit("3".into())));
    assert_eq!(digit_edit(u32::from(b'a'), 0), None);
}

#[test]
fn every_row_fits_its_column_and_the_code_fits_the_table_in_every_language() {
    use plx_base::fontcov::advances::ShippedMeasure;
    use plx_machine::machine::Measure;
    use plx_os::i18n::{language_on_this_thread_for_test, SHIPPED};
    let frame_w = RouteLayout::screen().sectioned_table().w;
    let column = RouteLayout::screen().narrative.w;
    assert!(code_boxes::WIDTH <= frame_w, "the six boxes fit the table column");
    let mut out = Vec::new();
    for language in SHIPPED {
        let _guard = language_on_this_thread_for_test(language);
        for view in [outside(), PartyView { phase: Phase::Room, ..outside() }] {
            let mut form = FormTable::page(BAND);
            form.set(party_form(&view), None);
            out.extend(form.table.app_fit_failures(frame_w, language.tag()));
        }
        for title in [msg::watch_party_title(), msg::watch_party_join_title()] {
            for word in title.split_whitespace() {
                let width = ShippedMeasure.width_str(word, plx_ui::theme::size::HERO, true);
                assert!(width <= column, "{}: title word {word:?} is {width}px in a {column}px column", language.tag());
            }
        }
    }
    plx_ui::table::assert_no_fit_failures(&out);
}
