//! **Settings > Audio & Subtitles > Subtitle style** (`SettingsPage::SubtitleStyle`), also what the player's
//! Subtitles > Style editor row opens: the page where every caption look is set over a still. A sample
//! frame fills the screen at one of five aspect ratios (16:9, 1.85:1, 2.00:1, 2.39:1, 4:3), letterboxed or
//! pillarboxed as a film of that ratio plays on a 16:9 panel, and a two-line sample subtitle is drawn over it
//! as the player draws a plain-text cue (`player_hud::draw_caption_sample`: the face, size, colour, outline
//! and the gap above the bottom edge the page is set to). The frame is generated in code
//! (`theme::SUBTITLE_SAMPLE_GROUND`, the bars around it black): the package ships no picture for it.
//!
//! **Keys.** The top row is the shared full-image preview chrome (`plx_ui::preview_controls`, built
//! `with_confirm`): Back, a tab per setting (Position, Size, Font, Color and Aspect), and a confirm button.
//! Left and Right travel the row; Up and Down change the focused tab's setting and the sample follows at
//! once: Position by one px rung (`SubtitlePosition::STEP_PX`), Size by `SubtitleSize::STEP_PX`, Font,
//! Color and Aspect to the next or previous choice (a held key repeats; the lists wrap). The focused tab's
//! value hangs under it between an up and a down chevron; that is the page's only read-out, but for one
//! line under the Font value when the face lacks the letters of the account's subtitle language (they
//! are drawn in the bundled Noto faces: `plx_media::player::text_style::falls_back`). OK (on a tab
//! or the confirm button) saves every setting the page changed, Back (the button or the remote's key)
//! leaves without saving.
//!
//! **The save** is the pickers' local transaction ([`Txn::save_local`]), once per changed setting, one
//! after the other: each publishes its live value before the write lands, and the page pops on the last
//! durable receipt. A setting already in force and stored is not written; a failed write stops the run and
//! the page stays, saying so.
use super::*;
use plx_plex::plex::session::{stored_effective, SubtitleFontPref, SubtitlePositionPref, SubtitleSizePref, SubtitleTonePref};
use plx_ui::a11y::{A11y, A11yPath, Role, Seg};
use plx_ui::preview_controls::PreviewControls;
use plx_ui::screen::{At, Dir, Focusable, GroupSpec, Placed, Step};
use plx_ui::theme;
use plx_ui::hstack::Item;
use plx_ui::icons::Icon;
use plx_ui::label::{HAlign, Label, VAlign};
use plx_ui::vstack::{Anchor, VStack};
use plx_ui::widgets::TabStrip;

pub const SHAPE: &str = "SubtitleStyleV1{field:u8,gap:u16,size:u16,font:u8,tone:u8,ratio:u8,selected:u32,busy:bool,status:str}";

/// The settings the top row's tabs adjust, in tab order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Position,
    Size,
    Font,
    Color,
    Aspect,
}

const FIELDS: [Field; 5] = [Field::Position, Field::Size, Field::Font, Field::Color, Field::Aspect];

impl Field {
    fn label(self) -> &'static str {
        use plx_os::i18n::msg;
        match self {
            Field::Position => msg::widgets_tracks_style_position(),
            Field::Size => msg::widgets_tracks_style_size(),
            Field::Font => msg::widgets_tracks_style_font(),
            Field::Color => msg::widgets_tracks_color(),
            Field::Aspect => msg::settings_subtitle_style_aspect(),
        }
    }

    /// The tab's name in the page's accessibility ids.
    fn a11y_name(self) -> &'static str {
        match self {
            Field::Position => "position",
            Field::Size => "size",
            Field::Font => "font",
            Field::Color => "color",
            Field::Aspect => "aspect",
        }
    }
}

/// The next (`steps` 1) or previous (-1) entry of a list of `len`, wrapping.
fn cycle(index: usize, len: usize, steps: i32) -> usize {
    (index as i64 + steps as i64).rem_euclid(len as i64) as usize
}

/// One aspect ratio the sample frame is shown at: its read-out and its width over its height.
struct Ratio {
    label: &'static str,
    aspect: f32,
}

/// The ratios the Aspect tab steps through, in order.
const RATIOS: [Ratio; 5] = [
    Ratio { label: "16:9", aspect: 16.0 / 9.0 },
    Ratio { label: "1.85:1", aspect: 1.85 },
    Ratio { label: "2.00:1", aspect: 2.0 },
    Ratio { label: "2.39:1", aspect: 2.39 },
    Ratio { label: "4:3", aspect: 4.0 / 3.0 },
];

/// The rect a picture of `aspect` fills on the 16:9 screen: full width with bars above and below for a
/// wider picture, full height with bars at the sides for a narrower one.
fn picture_rect(aspect: f32) -> Rect {
    let (sw, sh) = (plx_ui::consts::SCR_W, plx_ui::consts::SCR_H);
    if aspect >= sw / sh {
        let h = (sw / aspect).round();
        Rect::new(0.0, ((sh - h) * 0.5).round(), sw, h)
    } else {
        let w = (sh * aspect).round();
        Rect::new(((sw - w) * 0.5).round(), 0.0, w, sh)
    }
}

struct StyleState {
    /// The focused setting's index in [`FIELDS`].
    field: u8,
    gap: u16,
    size: u16,
    font: u8,
    tone: u8,
    /// The aspect ratio shown, its index in [`RATIOS`] (not a setting: never saved).
    ratio: u8,
    selected: u32,
    io: Io,
}

impl LogicalState for StyleState {
    fn write(&self, c: &mut Canon) {
        c.u8(self.field).u32(self.gap as u32).u32(self.size as u32).u8(self.font).u8(self.tone).u8(self.ratio)
            .u32(self.selected).bool(self.io.busy).str(&self.io.status);
    }
    fn probe(&self, out: &mut String) {
        out.push_str(&format!("subtitle-style field={} gap={} size={} font={} tone={} ratio={} busy={}", self.field, self.gap,
            self.size, self.font, self.tone, self.ratio, self.io.busy));
    }
}

pub struct SubtitleStylePage {
    /// The host's captured inputs (the session, the seated profile and the effective preferences), taken
    /// again at the head of every step: what the save compares the working settings against.
    inputs: crate::registry::ScreenInputs,
    entry: EntryId,
    state: StyleState,
    /// The working settings: the effective ones at open, then whatever Up and Down set.
    position: SubtitlePosition,
    size: SubtitleSize,
    font: SubtitleFont,
    tone: SubtitleTone,
    txn: Txn,
    /// The changed settings still to be written after the one in flight.
    queue: Vec<Value>,
    controls: Option<PreviewControls>,
    strip: TabStrip,
}

impl SubtitleStylePage {
    pub fn new(entry: EntryId, inputs: &crate::registry::ScreenInputs) -> Self {
        let position = inputs.preference::<SubtitlePositionPref>();
        let size = inputs.preference::<SubtitleSizePref>();
        let font = inputs.preference::<SubtitleFontPref>();
        let tone = inputs.preference::<SubtitleTonePref>();
        Self {
            inputs: inputs.clone(),
            entry,
            state: StyleState {
                field: 0,
                gap: position.gap_px(),
                size: size.px(),
                font: font.index(),
                tone: tone.index(),
                ratio: 0,
                // the first setting's tab (element 0 is the Back button)
                selected: 1,
                io: Io { busy: false, status: String::new() },
            },
            position,
            size,
            font,
            tone,
            txn: Txn::new(true, &inputs.profile),
            queue: Vec::new(),
            controls: None,
            strip: TabStrip::new(),
        }
    }

    fn field(&self) -> Field {
        FIELDS[(self.state.field as usize).min(FIELDS.len() - 1)]
    }

    /// Change the focused setting one step up (`steps` 1) or down (-1); `false` at the end of a range.
    fn step_field(&mut self, steps: i32) -> bool {
        match self.field() {
            Field::Position => {
                let moved = self.position.stepped(steps);
                let changed = moved != self.position;
                self.position = moved;
                self.state.gap = moved.gap_px();
                changed
            }
            Field::Size => {
                let moved = self.size.stepped(steps);
                let changed = moved != self.size;
                self.size = moved;
                self.state.size = moved.px();
                changed
            }
            Field::Font => {
                let i = cycle(self.font.index() as usize, SubtitleFont::LADDER.len(), steps);
                self.font = SubtitleFont::LADDER[i];
                self.state.font = i as u8;
                true
            }
            Field::Color => {
                let i = cycle(self.tone.index() as usize, SubtitleTone::LADDER.len(), steps);
                self.tone = SubtitleTone::LADDER[i];
                self.state.tone = i as u8;
                true
            }
            Field::Aspect => {
                self.state.ratio = cycle(self.state.ratio as usize, RATIOS.len(), steps) as u8;
                true
            }
        }
    }

    /// The working settings the save writes: each one that is not already in force (the captured
    /// effective value) AND stored for the profile seated now (its own value, else the legacy
    /// install-wide key it falls back to: the pickers' `durable` rule, since an optimistic pick is
    /// published before its write lands and can differ from disk after a failed write).
    fn changes(&self) -> Vec<Value> {
        let (inputs, seat) = (&self.inputs, self.inputs.profile.seat());
        let session = &inputs.session;
        let mut out = Vec::new();
        if !(inputs.preference::<SubtitlePositionPref>() == self.position
            && stored_effective::<SubtitlePositionPref>(session, &seat) == self.position)
        {
            out.push(Value::SubtitlePosition(self.position));
        }
        if !(inputs.preference::<SubtitleSizePref>() == self.size && stored_effective::<SubtitleSizePref>(session, &seat) == self.size) {
            out.push(Value::SubtitleSize(self.size));
        }
        if !(inputs.preference::<SubtitleFontPref>() == self.font && stored_effective::<SubtitleFontPref>(session, &seat) == self.font) {
            out.push(Value::SubtitleFont(self.font));
        }
        if !(inputs.preference::<SubtitleTonePref>() == self.tone && stored_effective::<SubtitleTonePref>(session, &seat) == self.tone) {
            out.push(Value::SubtitleTone(self.tone));
        }
        out
    }

    fn focus(&self, fx: &mut Effects<'_, InnerHost>) {
        fx.push(Fx::Deliver(MachineId::Instance(InstanceId(0)), Delivery::Screen(ScreenEvent::Enter(Enter::Fresh {
            focus: FocusTarget::Elem(FocusKey { entry: self.entry, elem: self.state.selected }),
        }))));
    }

    fn pop(&self, fx: &mut Effects<'_, InnerHost>) {
        fx.push(Fx::Nav(plx_machine::machine::NavOp::Pop));
        fx.invalidate(plx_machine::present::Provenance::Input);
    }

    /// Write every changed setting, one after another, or pop at once when nothing changed.
    fn save(&mut self, fx: &mut Effects<'_, InnerHost>) {
        if self.state.io.busy {
            return;
        }
        self.queue = self.changes();
        if self.queue.is_empty() {
            self.pop(fx);
            return;
        }
        self.save_next(fx);
    }

    fn save_next(&mut self, fx: &mut Effects<'_, InnerHost>) {
        let value = self.queue.remove(0);
        self.txn.save_local(&mut self.state.io, value, fx);
        fx.invalidate(plx_machine::present::Provenance::Input);
    }

    /// Back pops; OK on a tab or on the confirm button saves.
    fn activate(&mut self, elem: u32, fx: &mut Effects<'_, InnerHost>) -> Handled {
        if elem == 0 {
            self.pop(fx);
        } else {
            self.save(fx);
        }
        Handled::Yes
    }

    /// The focused element's tab, `None` while Back or the confirm button has focus.
    fn focused_tab(&self) -> Option<usize> {
        self.controls.as_ref().and_then(|c| c.tab_of(self.state.selected))
    }

    fn ratio(&self) -> &'static Ratio {
        &RATIOS[(self.state.ratio as usize).min(RATIOS.len() - 1)]
    }

    /// Whether Up (`steps` 1) or Down (-1) would move the focused setting: `false` at the end of a range.
    /// The lists (Font, Color, Aspect) wrap, so only Position and Size have an end.
    fn can_step(&self, steps: i32) -> bool {
        match self.field() {
            Field::Position => self.position.stepped(steps) != self.position,
            Field::Size => self.size.stepped(steps) != self.size,
            Field::Font | Field::Color | Field::Aspect => true,
        }
    }

    /// What the read-out says under the Font value when the face lacks the letters of the account's
    /// subtitle language, so libass draws them in the bundled Noto faces and the pick changes nothing
    /// for them (`plx_media::player::text_style::falls_back`). `None` with no subtitle language set.
    fn font_note(&self) -> Option<String> {
        let code = self.txn.prefs()?.subtitle_language.as_deref().filter(|code| !code.is_empty())?;
        let code = plx_plex::plex::languages::canonical(code);
        plx_media::player::text_style::falls_back(self.font, code)
            .then(|| plx_os::i18n::msg::widgets_tracks_style_font_fallback(plx_plex::plex::languages::label(code)))
    }

    /// The focused setting's value as the read-out under its tab says it.
    fn value(&self, field: Field) -> String {
        match field {
            Field::Position => plx_appkit::track_menu::subtitle_gap_label(self.position),
            Field::Size => plx_appkit::track_menu::subtitle_size_px_label(self.size),
            Field::Font => plx_appkit::track_menu::subtitle_font_label(self.font).into(),
            Field::Color => plx_appkit::track_menu::subtitle_tone_label(self.tone).into(),
            Field::Aspect => self.ratio().label.into(),
        }
    }
}

impl Machine<InnerHost> for SubtitleStylePage {
    type Ev = ScreenEvent<InnerHost>;
    fn step(&mut self, ev: &Self::Ev, cx: &Cx<'_, InnerHost>, fx: &mut Effects<'_, InnerHost>) -> Handled {
        self.inputs = cx.views.inputs.clone();
        match ev {
            ScreenEvent::Tick(t) => {
                if self.txn.stale(&self.inputs.profile) {
                    // The profile changed under the page: nothing here can be saved any more.
                    self.txn.snapshot = None;
                    self.txn.pending = None;
                    self.state.io.busy = false;
                    self.queue.clear();
                    self.pop(fx);
                    return Handled::Yes;
                }
                match self.txn.poll(&mut self.state.io, fx, &self.inputs.profile) {
                    Landed::Saved if self.queue.is_empty() => self.pop(fx),
                    Landed::Saved => self.save_next(fx),
                    Landed::Changed => {
                        // a failed write: the rest are not attempted, and the status says why
                        self.queue.clear();
                        fx.invalidate(plx_machine::present::Provenance::Landing(MachineId::Session));
                    }
                    Landed::Nothing => {}
                }
                if self.controls.is_none() {
                    self.controls = Some(PreviewControls::with_confirm(FIELDS.iter().map(|f| f.label().to_string()), cx.measure));
                }
                if let Some(controls) = &mut self.controls {
                    controls.update(&mut self.strip, self.state.field as usize, cx.focus.current.map(|k| k.elem), t.dt());
                    if cx.focus.current.is_none() {
                        self.state.selected = controls.seat(self.entry, self.state.field as usize).elem;
                        self.focus(fx);
                    }
                }
                Handled::Yes
            }
            ScreenEvent::FocusMoved { to, .. } => {
                self.state.selected = to.elem;
                // A setting's tab is the one Up and Down change as soon as it has focus.
                if let Some(field) = self.focused_tab() {
                    self.state.field = field as u8;
                }
                fx.invalidate(plx_machine::present::Provenance::Input);
                Handled::Yes
            }
            ScreenEvent::Activate(key) => self.activate(*key, fx),
            ScreenEvent::PressCommit(_) => match cx.focus.current.filter(|key| key.entry == self.entry) {
                Some(key) => self.activate(key.elem, fx),
                None => Handled::No,
            },
            ScreenEvent::Input(InputEvent { kind: InputKind::Key { key: key @ (Key::Up | Key::Down), edge, .. }, .. })
                if *edge != Edge::Up =>
            {
                if !self.state.io.busy && self.focused_tab().is_some() && self.step_field(if *key == Key::Up { 1 } else { -1 }) {
                    fx.invalidate(plx_machine::present::Provenance::Input);
                }
                Handled::Yes
            }
            _ => Handled::No,
        }
    }
}

impl Focusable<InnerHost> for SubtitleStylePage {
    fn groups(&self, _cx: &Cx<'_, InnerHost>, out: &mut Vec<GroupSpec>) {
        if let Some(controls) = &self.controls {
            out.push(controls.group(GroupId(0)));
        }
    }
    fn group_of(&self, key: &u32, _cx: &Cx<'_, InnerHost>) -> Option<GroupId> {
        self.controls.as_ref().filter(|c| c.contains(*key)).map(|_| GroupId(0))
    }
    fn neighbour(&self, key: FocusKey<u32>, dir: Dir, _cx: &Cx<'_, InnerHost>) -> Step<u32> {
        self.controls.as_ref().map_or(Step::Edge, |c| c.neighbour(key, dir))
    }
    fn place(&self, key: &u32, _cx: &Cx<'_, InnerHost>, _at: At) -> Option<Placed> {
        self.controls.as_ref()?.place(*key)
    }
    fn reconcile(&self, want: FocusKey<u32>, _cx: &Cx<'_, InnerHost>) -> FocusKey<u32> {
        self.controls.as_ref().map_or(want, |c| c.reconcile(want, self.state.field as usize))
    }
    fn seat(&self, _g: GroupId, _from: Placed, _cx: &Cx<'_, InnerHost>) -> FocusKey<u32> {
        self.controls
            .as_ref()
            .map_or(FocusKey { entry: self.entry, elem: self.state.selected }, |c| c.seat(self.entry, self.state.field as usize))
    }
    // The controls answer `back`, one tab per setting (`position`, `size`, `font`, `color`, `aspect`) and `save`.
    fn a11y(&self, key: &u32, _cx: &Cx<'_, InnerHost>) -> Option<A11y<'_>> {
        let controls = self.controls.as_ref().filter(|c| c.contains(*key))?;
        Some(match controls.tab_of(*key).and_then(|i| FIELDS.get(i)) {
            Some(field) => A11y::new(A11yPath::new().name(field.a11y_name()), Role::Tab).with_label(field.label()),
            None if Some(*key) == controls.confirm_elem() => {
                A11y::new(A11yPath::new().name("save"), Role::Button).with_label(plx_os::i18n::msg::settings_subtitle_style_save())
            }
            None => A11y::new(A11yPath::new().name("back"), Role::Button),
        })
    }
    fn a11y_elems(&self, g: GroupId, _cx: &Cx<'_, InnerHost>, out: &mut Vec<u32>) {
        if let Some(controls) = self.controls.as_ref().filter(|_| g == GroupId(0)) {
            out.extend(0..controls.len() as u32);
        }
    }
    fn a11y_find(&self, path: &A11yPath, _cx: &Cx<'_, InnerHost>) -> Option<u32> {
        let controls = self.controls.as_ref()?;
        let mut segs = path.segs();
        match (segs.next(), segs.next()) {
            (Some(Seg::Name("back")), None) => Some(0),
            (Some(Seg::Name("save")), None) => controls.confirm_elem(),
            (Some(Seg::Name(name)), None) => FIELDS.iter().position(|f| f.a11y_name() == name).map(|i| i as u32 + 1),
            _ => None,
        }
    }
}

impl Screen<InnerHost> for SubtitleStylePage {
    fn name(&self) -> &'static str {
        word::SUBTITLE_STYLE
    }
    fn state(&self) -> &dyn LogicalState {
        &self.state
    }
    fn crumb(&self, _cx: &Cx<'_, InnerHost>) -> Option<Cow<'_, str>> {
        Some(Cow::Borrowed(plx_os::i18n::msg::settings_audio_title()))
    }
    fn prepare(&mut self, _b: &mut Budget, _cx: &Cx<'_, InnerHost>) {}
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, InnerHost>) {
        let p = f.painter.alpha(f.page_alpha);
        let black = theme::scrim_black(1.0);
        p.rect(Rect::FULL, 0.0, black, black, 0.0);
        p.ambient(picture_rect(self.ratio().aspect), 1.0, theme::SUBTITLE_SAMPLE_GROUND.map(|c| [c[0], c[1], c[2]]), false);

        plx_appkit::player_hud::draw_caption_sample(
            p,
            plx_os::i18n::msg::settings_subtitle_style_sample(),
            self.size,
            self.position,
            self.tone,
            self.font,
            f.cx.measure,
        );

        // what the read-out under the focused tab says, taken before the controls are borrowed to draw
        let readout = self.focused_tab().map(|i| {
            let note = (self.field() == Field::Font).then(|| self.font_note()).flatten();
            (i, self.value(self.field()), self.can_step(1), self.can_step(-1), note)
        });
        let Some(controls) = &mut self.controls else { return };
        let focused = f.cx.focus.current.map(|k| k.elem);
        controls.draw(p, &self.strip, focused);
        for elem in 0..controls.len() as u32 {
            if let Some(at) = controls.place(elem) {
                f.stop(p, plx_ui::screen::Stop {
                    key: FocusKey { entry: self.entry, elem },
                    rect: at.rect,
                    rest_rect: at.rest_rect,
                    clip: at.clip,
                    hover: plx_ui::screen::Hover::Focus,
                    activate: plx_ui::screen::Activate::Press,
                });
            }
        }
        let row_bottom = controls.place(0).map_or(plx_ui::consts::SAFE.y, |at| at.rect.y + at.rect.h);
        if !self.state.io.status.is_empty() {
            // What the save is doing, centred under the row in the tab's place.
            if let Ok(cs) = std::ffi::CString::new(self.state.io.status.as_str()) {
                Label::new(cs.as_ptr(), theme::size::BODY, theme::TEXT_PRIMARY)
                    .h(HAlign::Center)
                    .v(VAlign::CapTop)
                    .bold()
                    .draw(p, Rect::new(0.0, row_bottom + theme::space::MD, Rect::FULL.w, theme::size::BODY as f32));
            }
            return;
        }
        // The focused tab's value, hung under the tab between the chevrons Up and Down step it by: dimmed
        // at the end of a range. Nothing while Back or the confirm button has focus.
        let Some((i, value, up, down, note)) = readout else { return };
        let Some(tab) = controls.tab_rect(i) else { return };
        let Ok(value) = std::ffi::CString::new(value) else { return };
        // under the Font value: the face lacks the letters of the account's subtitle language
        let note = note.and_then(|n| std::ffi::CString::new(n).ok());
        let glyph = theme::size::BODY as f32;
        let text_h = theme::size::BODY as f32;
        let note_h = theme::size::CAPTION as f32;
        let mut items = vec![Item::new(glyph), Item::new(text_h), Item::new(glyph)];
        if note.is_some() {
            items.push(Item::new(note_h));
        }
        let stack = VStack::new(&items, theme::space::XS, Anchor::Top(row_bottom + theme::space::SM));
        let centre = tab.x + tab.w * 0.5;
        let ink = |on: bool| if on { theme::TEXT_PRIMARY } else { theme::TEXT_TERTIARY };
        // as wide as the screen allows around the tab's centre, so the value is centred on the tab
        let half = centre.min(Rect::FULL.w - centre);
        for span in stack.placed() {
            match span.i {
                0 => plx_ui::icons::draw(p, Icon::ChevronUp, Rect::new(centre - glyph * 0.5, span.y, glyph, glyph), ink(up)),
                1 => {
                    Label::new(value.as_ptr(), theme::size::BODY, theme::TEXT_PRIMARY)
                        .h(HAlign::Center)
                        .v(VAlign::CapTop)
                        .bold()
                        .draw(p, Rect::new(centre - half, span.y, 2.0 * half, text_h));
                }
                2 => plx_ui::icons::draw(p, Icon::ChevronDown, Rect::new(centre - glyph * 0.5, span.y, glyph, glyph), ink(down)),
                _ => {
                    if let Some(note) = &note {
                        Label::new(note.as_ptr(), theme::size::CAPTION, theme::TEXT_SECONDARY)
                            .h(HAlign::Center)
                            .v(VAlign::CapTop)
                            .draw(p, Rect::new(centre - half, span.y, 2.0 * half, note_h));
                    }
                }
            }
        }
    }
    fn render(&self) -> RenderStrategy {
        RenderStrategy::Page
    }
    fn focus_source(&self) -> FocusSource {
        FocusSource::Engine
    }
    fn hit_source(&self) -> HitSource {
        HitSource::Engine
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use super::super::tests::{context, drive, tick};

    /// **The page's controls name themselves**: `back`, one tab per setting and `save`, each found again by
    /// its id (the registry's accessibility census, `registry::a11y_coverage`).
    pub(crate) fn subtitle_style_conforms() -> plx_ui::a11y::Namespaces {
        let mut page = SubtitleStylePage::new(EntryId(0), &crate::registry::capture_fixture());
        drive(&mut page, tick(), 1);
        let cx = context(1);
        let namespaces = vec![plx_ui::a11y::conform::<InnerHost, _>(&page, &cx)];
        let mut keys = Vec::new();
        Focusable::<InnerHost>::a11y_elems(&page, GroupId(0), &cx, &mut keys);
        assert_eq!(keys, [0, 1, 2, 3, 4, 5, 6]);
        for (key, id, role) in
            [(0, "back", Role::Button), (1, "position", Role::Tab), (3, "font", Role::Tab), (5, "aspect", Role::Tab), (6, "save", Role::Button)]
        {
            let a = Focusable::<InnerHost>::a11y(&page, &key, &cx).expect("a control projects");
            let want = A11yPath::parse_relative(id).unwrap();
            assert_eq!((a.path.clone(), a.role), (want.clone(), role));
            assert_eq!(Focusable::<InnerHost>::a11y_find(&page, &want, &cx), Some(key));
        }
        assert_eq!(Focusable::<InnerHost>::a11y_find(&page, &A11yPath::parse_relative("scene").unwrap(), &cx), None);
        namespaces
    }

    #[test]
    fn a_wide_picture_is_letterboxed_and_a_narrow_one_pillarboxed() {
        let scope = picture_rect(2.39);
        assert_eq!((scope.x, scope.w), (0.0, 1920.0));
        assert!(scope.y > 130.0 && scope.y + scope.h < 950.0, "bars above and below: {scope:?}");
        let tv = picture_rect(4.0 / 3.0);
        assert_eq!((tv.y, tv.h, tv.w), (0.0, 1080.0, 1440.0));
        assert_eq!(tv.x, 240.0);
        assert_eq!(picture_rect(16.0 / 9.0), Rect::FULL);
    }

    /// Up and Down change the focused tab's setting only: position and size in px steps within their
    /// ranges, font, colour and aspect ratio to the next choice, wrapping.
    #[test]
    fn up_and_down_change_the_focused_setting_only() {
        let mut page = SubtitleStylePage::new(EntryId(1), &crate::registry::capture_fixture());
        let (position, size, font, tone) = (page.position, page.size, page.font, page.tone);
        page.state.field = 1; // Size
        page.size = SubtitleSize::Medium;
        assert!(page.step_field(1));
        assert_eq!(page.size.px(), 38);
        assert_eq!((page.position, page.font, page.tone), (position, font, tone), "only the focused setting moves");
        page.size = SubtitleSize::Large; // 45 px, between two even rungs
        assert!(page.step_field(-1));
        assert_eq!(page.size.px(), 44, "an odd named size steps to the nearer even rung");
        page.size = SubtitleSize::from_px(SubtitleSize::MAX_PX);
        assert!(!page.step_field(1), "the top of the size range");
        assert!(!page.can_step(1) && page.can_step(-1), "the read-out dims the Up chevron at the top");

        page.state.field = 0; // Position
        page.position = SubtitlePosition::LOW;
        assert!(page.step_field(-1));
        assert_eq!(page.position.gap_px(), SubtitlePosition::LOW.gap_px() - SubtitlePosition::STEP_PX);
        page.position = SubtitlePosition::HIGH;
        assert!(!page.step_field(1), "the top of the ladder");

        page.state.field = 2; // Font
        page.font = *SubtitleFont::LADDER.last().unwrap();
        page.step_field(1);
        assert_eq!(page.font, SubtitleFont::LADDER[0], "the fonts wrap");

        page.state.field = 3; // Color
        page.tone = SubtitleTone::LADDER[0];
        page.step_field(-1);
        assert_eq!(page.tone, *SubtitleTone::LADDER.last().unwrap(), "the colours wrap");

        page.state.field = 4; // Aspect
        page.state.ratio = 0;
        page.step_field(1);
        assert_eq!(page.ratio().label, "1.85:1");
        assert_eq!(page.size, SubtitleSize::from_px(SubtitleSize::MAX_PX), "the aspect ratio is not a setting");
        let _ = size;
    }

    /// Only what differs from the captured (and stored) settings is written; the aspect ratio never is.
    #[test]
    fn the_save_writes_only_the_settings_that_changed() {
        let mut page = SubtitleStylePage::new(EntryId(1), &crate::registry::capture_fixture());
        page.state.field = 4;
        page.step_field(1);
        assert_eq!(page.changes(), Vec::new(), "the aspect ratio is not a setting");
        page.state.field = 1;
        page.step_field(1);
        assert_eq!(page.changes(), vec![Value::SubtitleSize(page.size)], "the size adds one write");
    }

    /// **A face that lacks the account's subtitle language's letters says so** under the Font read-out:
    /// Inter and Arimo have no Arabic, Latin is theirs, and nothing is said of LG Display until the set's
    /// own file has been read, nor before the account's settings have loaded.
    #[test]
    fn a_font_without_the_subtitle_languages_letters_says_so() {
        use plx_plex::plex::account::AudioPreferences;
        let _serial = plx_base::testlock::serial();
        let mut page = SubtitleStylePage::new(EntryId(1), &crate::registry::capture_fixture());
        page.font = SubtitleFont::Inter;
        assert_eq!(page.font_note(), None, "no account settings yet: nothing to say");
        for (code, said) in [("ar", true), ("fa", true), ("fi", false), ("", false)] {
            let account = super::super::tests::Account::new("style-note", 3,
                AudioPreferences { subtitle_language: Some(code.into()), ..Default::default() });
            page.txn.snapshot = Some(account.snapshot.clone());
            // named as the account's own language row names it
            let note = plx_os::i18n::msg::widgets_tracks_style_font_fallback(plx_plex::plex::languages::label(code));
            for font in [SubtitleFont::Inter, SubtitleFont::Arimo] {
                page.font = font;
                assert_eq!(page.font_note(), said.then(|| note.clone()), "{code:?} {font:?}");
            }
            page.font = SubtitleFont::LgDisplay;
            assert_eq!(page.font_note(), None, "{code:?}: the set's face is unread in a test");
        }
    }

    /// A profile's own pick that differs from the legacy install-wide key is what the page opens on.
    #[test]
    fn the_page_opens_on_the_profiles_own_pick() {
        use plx_plex::plex::session::ProfilePrefs;
        let own = SubtitleSize::from_px(48);
        let inputs = crate::registry::ScreenInputs {
            preferences: Some(ProfilePrefs { subtitle_size: Some(own), subtitle_font: Some(SubtitleFont::Arimo), ..Default::default() }),
            ..crate::registry::capture_fixture()
        };
        let page = SubtitleStylePage::new(EntryId(1), &inputs);
        assert_eq!((page.size, page.font), (own, SubtitleFont::Arimo));
    }
}
