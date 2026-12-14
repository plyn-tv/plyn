//! **The Watch Party room button**, beside the profile chip while the party is in a room. The app
//! supplies what it shows ([`RoomRead`], through `ChromeSnapshot::set_room`); its unfurl is
//! [`StripRender`](super::StripRender)'s `room_expand`, stepped beside the chip's off the same
//! [`TopFocus`](super::TopFocus). At rest it is the group glyph with the head count on a plate at its
//! top-right corner, from two people up; focused, "N in room" unfurls in the plate's place.

use std::ffi::CStr;
use std::os::raw::c_int;

use super::{band_cap_w, band_capsule, band_label_alpha, chip_cap, BAND_AIR, BAND_CAP_CLOSED, CHIP_D, CHIP_NAME_GAP, CHIP_NAME_MAX, TAB_TRACK_PAD};
use crate::{theme, Painter, Rect};

#[derive(Clone, Copy)]
pub struct RoomRead<'a> {
    pub count: usize,
    pub count_text: &'a CStr,
    pub count_w: f32,
    pub label: &'a CStr,
    pub label_w: f32,
}

pub const LABEL_SIZE: c_int = theme::size::BODY;
pub const COUNT_SIZE: c_int = theme::size::MICRO;
pub const COUNT_PLATE_H: f32 = 28.0;
const COUNT_PLATE_PAD: f32 = 7.0;
const COUNT_PLATE_OUT: f32 = 4.0;
const GLYPH_INSET: f32 = 14.0;

pub const ROOM_CAP_REST: Rect = room_cap(chip_cap(0.0, 0.0), 0.0, 0.0);
pub const ROOM_CAP_MAX: Rect = room_cap(chip_cap(0.0, 0.0), 1.0, CHIP_NAME_MAX);

pub const fn room_cap(chip: Rect, e: f32, label_w: f32) -> Rect {
    Rect::new(chip.x + chip.w + BAND_AIR, chip.y, band_cap_w(e, label_w), BAND_CAP_CLOSED)
}

pub const fn room_frame(chip: Rect) -> Rect {
    let cap = room_cap(chip, 0.0, 0.0);
    Rect::new(cap.x + TAB_TRACK_PAD, cap.y + TAB_TRACK_PAD, CHIP_D, CHIP_D)
}

pub fn count_plate_w(count_w: f32) -> f32 {
    (count_w + 2.0 * COUNT_PLATE_PAD).max(COUNT_PLATE_H)
}

pub const fn count_plate(cap: Rect, w: f32) -> Rect {
    Rect::new(cap.x + BAND_CAP_CLOSED + COUNT_PLATE_OUT - w, cap.y, w, COUNT_PLATE_H)
}

pub fn shows_count(count: usize) -> bool {
    count > 1
}

pub fn label_w_within(label_w: f32, budget: f32) -> f32 {
    if label_w <= budget { label_w } else { 0.0 }
}

pub fn draw(p: Painter, room: RoomRead<'_>, chip: Rect, room_expand: f32, bar_material: Option<plx_gfx::gfx::GlassFace>) {
    let e = room_expand.clamp(0.0, 1.0);
    let cap = room_cap(chip, e, room.label_w);
    band_capsule(p, cap, bar_material, None);
    let glyph = room_frame(chip).inset(GLYPH_INSET);
    crate::icons::draw(p, crate::icons::Icon::Group, glyph, theme::TEXT_PRIMARY);
    let label_a = if room.label_w > 0.0 { band_label_alpha(e) } else { 0.0 };
    if label_a > 0.004 {
        let ty = plx_gfx::text::text_vcenter_y(LABEL_SIZE, 1, cap.cy());
        p.alpha(label_a).text(
            room.label.as_ptr(),
            cap.x + TAB_TRACK_PAD + CHIP_D + CHIP_NAME_GAP,
            ty,
            LABEL_SIZE,
            theme::TEXT_PRIMARY,
            0,
            1,
        );
    }
    let plate_a = 1.0 - label_a;
    if shows_count(room.count) && plate_a > 0.004 {
        let plate = count_plate(cap, count_plate_w(room.count_w));
        let plated = p.alpha(plate_a);
        plated.rrect(plate, plate.h * 0.5, plate.h * 0.5, theme::ACCENT);
        let ty = plx_gfx::text::text_vcenter_y(COUNT_SIZE, 1, plate.cy());
        plated.text(room.count_text.as_ptr(), plate.cx(), ty, COUNT_SIZE, theme::ACCENT_INK, 1, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw_census::{capture_rrects, capture_runs};

    const ROOM: RoomRead<'static> = RoomRead { count: 3, count_text: c"3", count_w: 11.0, label: c"3 in room", label_w: 120.0 };

    fn texts(room: RoomRead<'_>, e: f32) -> Vec<String> {
        capture_runs(|| draw(Painter::recording(), room, chip_cap(0.0, 0.0), e, None)).into_iter().map(|run| run.text).collect()
    }

    #[test]
    fn the_button_stands_a_rung_after_the_chip_and_unfurls_rightward() {
        let chip = chip_cap(0.0, 0.0);
        assert_eq!(ROOM_CAP_REST, Rect::new(chip.x + chip.w + BAND_AIR, chip.y, chip.w, chip.h));
        let open = room_cap(chip, 1.0, 120.0);
        assert_eq!((open.x, open.y, open.h), (ROOM_CAP_REST.x, ROOM_CAP_REST.y, ROOM_CAP_REST.h));
        assert_eq!(open.w, chip_cap(1.0, 120.0).w, "the chip's own unfurl");
        assert_eq!(room_cap(chip, 1.0, 0.0), ROOM_CAP_REST, "no label, nothing to unfurl for");
        let named = chip_cap(1.0, 200.0);
        assert_eq!(room_cap(named, 0.0, 0.0).x, named.x + named.w + BAND_AIR, "it rides right of the unfurled chip");
        let frame = room_frame(chip);
        let avatar = crate::widgets::CHIP_FRAME;
        assert_eq!((frame.y, frame.w, frame.h), (avatar.y, avatar.w, avatar.h), "its stop is a disc like the chip's");
        assert_eq!((frame.cx(), frame.cy()), (ROOM_CAP_REST.cx(), ROOM_CAP_REST.cy()));
        assert_eq!(room_frame(named).x, room_cap(named, 0.0, 0.0).x + TAB_TRACK_PAD);
    }

    #[test]
    fn the_count_plate_sits_on_the_capsules_top_edge_and_reaches_past_its_corner() {
        let one = count_plate(ROOM_CAP_REST, count_plate_w(9.0));
        assert_eq!((one.w, one.h), (COUNT_PLATE_H, COUNT_PLATE_H), "one digit is a disc");
        assert_eq!(one.y, ROOM_CAP_REST.y);
        assert_eq!(one.y, crate::consts::MARGIN_Y, "the top edge is the safe frame's");
        assert_eq!(one.x + one.w, ROOM_CAP_REST.x + ROOM_CAP_REST.w + COUNT_PLATE_OUT);
        let two = count_plate(ROOM_CAP_REST, count_plate_w(22.0));
        assert_eq!(two.w, 22.0 + 2.0 * COUNT_PLATE_PAD);
        assert_eq!(two.x + two.w, one.x + one.w, "a wider count grows to the left");
        let open = room_cap(chip_cap(0.0, 0.0), 1.0, 150.0);
        assert_eq!(count_plate(open, COUNT_PLATE_H), one, "the plate keeps to the glyph's corner while the button unfurls");
    }

    #[test]
    fn the_glyph_is_the_group_mark_where_the_chip_draws_its_avatar() {
        let glyphs = crate::draw_census::capture_icons(|| draw(Painter::recording(), ROOM, chip_cap(0.0, 0.0), 0.0, None));
        let disc = Rect::new(ROOM_CAP_REST.x + TAB_TRACK_PAD, ROOM_CAP_REST.y + TAB_TRACK_PAD, CHIP_D, CHIP_D);
        assert_eq!(glyphs, [(crate::icons::Icon::Group, disc.inset(GLYPH_INSET))]);
    }

    #[test]
    fn the_plate_shows_from_two_people_and_a_label_shows_whole_or_not_at_all() {
        assert!(!shows_count(0) && !shows_count(1) && shows_count(2));
        assert_eq!(label_w_within(120.0, 120.0), 120.0);
        assert_eq!(label_w_within(120.5, 120.0), 0.0);
    }

    #[test]
    fn at_rest_the_button_shows_the_count_and_focused_the_label_in_its_place() {
        assert_eq!(texts(ROOM, 0.0), ["3"]);
        assert_eq!(texts(ROOM, 1.0), ["3 in room"]);
        assert_eq!(texts(RoomRead { count: 1, ..ROOM }, 0.0), Vec::<String>::new(), "alone: no count");
        assert_eq!(texts(RoomRead { label_w: 0.0, ..ROOM }, 1.0), ["3"], "no room for the label: the count stays");
        let rest = capture_rrects(|| draw(Painter::recording(), ROOM, chip_cap(0.0, 0.0), 0.0, None));
        let plate = count_plate(ROOM_CAP_REST, count_plate_w(ROOM.count_w));
        let fill = rest.iter().find(|fill| fill.rect == plate).expect("the plate");
        assert_eq!(fill.col, theme::ACCENT);
        let run = capture_runs(|| draw(Painter::recording(), ROOM, chip_cap(0.0, 0.0), 1.0, None)).remove(0);
        assert_eq!((run.size, run.bold, run.at.x), (LABEL_SIZE, true, ROOM_CAP_REST.x + TAB_TRACK_PAD + CHIP_D + CHIP_NAME_GAP));
    }

    #[test]
    fn the_unfurl_asks_for_a_frame_while_it_moves_and_none_once_it_lands() {
        use crate::widgets::{StripRender, TabFace, TabLabels, TopFocus};
        use plx_machine::motion::report;
        let _serial = plx_base::testlock::serial();
        let dt = 1.0 / 60.0;
        let faces = [TabFace::Label("Home".into()), TabFace::Label("Movies".into())];
        let labels = TabLabels { generation: 1, faces: &faces };
        let run = |strip: &mut StripRender, focus: TopFocus, target: f32| {
            let (mut moving, mut quiet_at) = (0, None);
            for frame in 0..600 {
                report::frame_begin(dt);
                strip.update(labels, 0, focus, dt);
                if report::page_moving() {
                    assert_eq!(frame, moving, "frame {frame}: a frame asked for after the bar had gone quiet");
                    moving += 1;
                } else if quiet_at.is_none() {
                    quiet_at = Some(strip.room_expand_pos());
                }
            }
            let quiet_at = quiet_at.expect("the bar goes quiet");
            assert!((quiet_at - target).abs() < 0.01, "it went quiet at {quiet_at}, short of {target}");
            moving
        };
        let mut strip = StripRender::new();
        for _ in 0..600 {
            report::frame_begin(dt);
            strip.update(labels, 0, TopFocus::Away, dt);
        }
        assert_eq!(run(&mut strip, TopFocus::Away, 0.0), 0, "premise: a settled bar asks for nothing");
        let opening = run(&mut strip, TopFocus::Room, 1.0);
        assert!(opening > 5, "the unfurl asked for {opening} frames");
        assert_eq!(run(&mut strip, TopFocus::Room, 1.0), 0, "an unfurled button held in focus asks for nothing");
        let folding = run(&mut strip, TopFocus::Away, 0.0);
        assert!(folding > 5, "the fold asked for {folding} frames");
    }
}
