use plx_appkit::watch_party::{Here, PartyView, Person, Phase, Status};
use plx_os::i18n::msg;
use plx_ui::follow_copy::PictureSlot;
use plx_ui::form::{Form, FormSection, RowKind};
use plx_ui::label::{HAlign, Label, VAlign};
use plx_ui::table::{draw_caps_label, Badge, Row, BOARD_CAPS_TRACK_PX};
use plx_ui::{theme, Painter, Rect};

use super::super::family::SettingsPage;
use super::{Act, RowId};

pub(crate) fn status_text(status: Status) -> &'static str {
    match status {
        Status::Joining => msg::watch_party_status_joining(),
        Status::Playing => msg::watch_party_status_playing(),
        Status::Choosing => msg::watch_party_status_choosing(),
        Status::NotWatching => msg::watch_party_status_not_watching(),
    }
}

pub(crate) fn person_label(person: &Person) -> String {
    if person.you {
        msg::watch_party_you(&person.name)
    } else {
        person.name.clone()
    }
}

pub(crate) fn makes_host(view: &PartyView, person: &Person) -> bool {
    view.host && !person.you && person.status != Some(Status::Joining)
}

pub(crate) fn delta_text(delta_ms: i64) -> String {
    let delta = plx_ui::fmt::clock(delta_ms.abs());
    if delta_ms < 0 {
        msg::watch_party_here_shorter(&delta)
    } else {
        msg::watch_party_here_longer(&delta)
    }
}

pub(crate) fn here_text(view: &PartyView, room_time: &str) -> String {
    match view.here {
        Here::NoMedia if view.host => msg::watch_party_here_nothing_host().to_owned(),
        Here::NoMedia => msg::watch_party_here_nothing_guest().to_owned(),
        Here::Looking => msg::watch_party_here_looking().to_owned(),
        Here::Watching => msg::watch_party_here_watching().to_owned(),
        Here::Away => msg::watch_party_here_away(room_time),
        Here::Mismatch { delta_ms } => delta_text(delta_ms),
        Here::NoCopy => msg::watch_party_here_no_copy().to_owned(),
    }
}

pub(crate) fn media_line(view: &PartyView) -> Option<String> {
    let media = view.media.as_ref()?;
    Some(match (&media.episode, media.year) {
        (Some(episode), _) => format!("{} · {}", episode.show, media.title),
        (None, Some(year)) => format!("{} · {year}", media.title),
        (None, None) => media.title.clone(),
    })
}

pub(crate) fn opening_row(view: &PartyView) -> RowId {
    match view.here {
        Here::Away => RowId::Watch,
        Here::Mismatch { .. } => RowId::PlayAnyway,
        Here::NoCopy => RowId::SearchAgain,
        Here::NoMedia | Here::Looking | Here::Watching => RowId::Leave,
    }
}

pub(crate) fn room_form(view: &PartyView, room_time: &str) -> Form<RowId, Act, SettingsPage> {
    let mut playing = FormSection::new(msg::watch_party_now_playing_section());
    if let Some(line) = media_line(view) {
        playing = playing.item(RowId::Media, RowKind::Button, Act::Leave, Row::new(line).detail(here_text(view, room_time))).inert(true);
    } else {
        playing = playing.note(here_text(view, room_time));
    }
    playing = match view.here {
        Here::Away => playing.item(RowId::Watch, RowKind::Button, Act::Watch, Row::new(msg::watch_party_watch_with_room()).chevron(true)),
        Here::Mismatch { .. } => playing
            .item(RowId::PlayAnyway, RowKind::Button, Act::PlayAnyway, Row::new(msg::watch_party_play_anyway()))
            .item(RowId::DontPlay, RowKind::Button, Act::DontPlay, Row::new(msg::watch_party_dont_play())),
        Here::NoCopy => playing.item(RowId::SearchAgain, RowKind::Button, Act::SearchAgain, Row::new(msg::watch_party_search_again())),
        Here::NoMedia | Here::Looking | Here::Watching => playing,
    };
    let mut people = FormSection::new(msg::watch_party_people_section(view.people.len() as i64));
    for (index, person) in view.people.iter().enumerate() {
        let mut row = Row::new(person_label(person));
        if person.host {
            row = row.badge(Badge::Text(msg::watch_party_host_badge().to_owned()));
        }
        if let Some(status) = person.status {
            row = row.value(status_text(status));
        }
        let index = index.min(u8::MAX as usize) as u8;
        people = people.item(RowId::Person(index), RowKind::Button, Act::MakeHost(index), row).inert(person.status == Some(Status::Joining));
    }
    let last = if view.host {
        FormSection::new(msg::watch_party_room_section())
            .item(RowId::Control, RowKind::Toggle, Act::Control, Row::new(msg::watch_party_everyone_controls()).toggle(view.everyone_controls))
            .item(RowId::Lock, RowKind::Toggle, Act::Lock, Row::new(msg::watch_party_lock()).toggle(view.locked))
            .separator()
            .item(RowId::Leave, RowKind::Button, Act::Leave, Row::new(msg::watch_party_leave()))
            .item(RowId::End, RowKind::Button, Act::End, Row::new(msg::watch_party_end()).danger())
    } else {
        people = people.separator().item(RowId::Leave, RowKind::Button, Act::Leave, Row::new(msg::watch_party_leave()));
        let form = Form::new().section(playing).section(people);
        return form;
    };
    Form::new().section(playing).section(people).section(last)
}

pub(crate) fn status_line(view: &PartyView) -> String {
    let who = match view.host_name() {
        _ if view.host => msg::watch_party_status_you_host().to_owned(),
        Some(name) => msg::watch_party_status_hosted(name),
        None => String::new(),
    };
    let link = if view.phase == Phase::Reconnecting {
        msg::watch_party_status_reconnecting()
    } else {
        msg::watch_party_status_connected()
    };
    if who.is_empty() {
        link.to_owned()
    } else {
        format!("{who} · {link}")
    }
}

pub(crate) struct CodeBlock {
    pub(crate) code: String,
    pub(crate) status: String,
    pub(crate) connected: bool,
}

pub(crate) const DOT: f32 = 12.0;

impl PictureSlot for CodeBlock {
    fn draw(&self, p: Painter, slot: Rect, measure: &dyn plx_machine::machine::Measure) {
        let caps = plx_ui::table::caps_band(slot.x, slot.y, slot.w);
        draw_caps_label(p, caps, msg::watch_party_code_section(), slot.w, theme::TEXT_TERTIARY, BOARD_CAPS_TRACK_PX, measure);
        let code_top = caps.y + caps.h + theme::space::LG;
        let code_h = theme::size::HERO as f32 * 1.1;
        if let Ok(code) = std::ffi::CString::new(self.code.as_str()) {
            Label::new(code.as_ptr(), theme::size::HERO, theme::TEXT_HEADING)
                .bold()
                .h(HAlign::Left)
                .v(VAlign::Middle)
                .draw(p, Rect::new(slot.x, code_top, slot.w, code_h));
        }
        let status_top = code_top + code_h + theme::space::MD;
        let line_h = theme::size::LABEL as f32 * 1.3;
        let dot = if self.connected { theme::PRESENCE_ON } else { theme::TEXT_TERTIARY };
        p.rect(Rect::new(slot.x, status_top + (line_h - DOT) * 0.5, DOT, DOT), DOT * 0.5, dot, dot, 0.0);
        if let Ok(status) = std::ffi::CString::new(self.status.as_str()) {
            Label::new(status.as_ptr(), theme::size::LABEL, theme::TEXT_SECONDARY)
                .h(HAlign::Left)
                .v(VAlign::Middle)
                .draw(p, Rect::new(slot.x + DOT + theme::space::SM, status_top, slot.w - DOT - theme::space::SM, line_h));
        }
    }
}
