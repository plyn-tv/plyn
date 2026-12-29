//! Non-interactive idle presentation of the current profile's Home carousel.
use super::{
    hero_line, hero_logo_source, hero_title, HeroLine, HubsView, Measure, Painter, PmsMovie, Rect,
};
use plx_ui::consts::{SCR_H, SCR_W};
use plx_ui::hero_logo::{HeroLogo, LogoRung};
use plx_ui::xfade::smooth;
use plx_ui::{tex, theme, widgets, Zoom};

const PERIOD: u32 = 9_000;
const CROSS: u32 = 1_500;

// Pick one continuous camera path per slide. Keep both endpoints within the
// overscan available at their own zoom, including the much tighter wide end.
fn camera(seed: u64, progress: f32) -> Rect {
    let fraction = |shift: u32| ((seed >> shift) & 255) as f32 / 255.0;
    let t = if seed & 1 == 0 {
        progress
    } else {
        1.0 - progress
    };
    let direction = if seed & 2 == 0 { 1.0 } else { -1.0 };
    let start = 1.05 + fraction(8) * 0.035;
    let end = 1.112 + fraction(16) * 0.018;
    let zoom = start + (end - start) * t;
    let dx = direction * (t - 0.5) * (122.0 + 24.0 * fraction(24));
    let dy = (t - 0.5) * (30.0 * fraction(32) - 15.0);
    let extra_w = SCR_W * (zoom - 1.0);
    let extra_h = SCR_H * (zoom - 1.0);
    Rect::new(
        (dx - extra_w * 0.5).clamp(-extra_w, 0.0),
        (dy - extra_h * 0.26).clamp(-extra_h, 0.0),
        SCR_W * zoom,
        SCR_H * zoom,
    )
}

fn art(p: Painter, item: &PmsMovie, slot: u32, age: u32) -> bool {
    let (id, w, h) = tex::resolve_wh_on(item.sid.raw(), &item.art, 1280, 720, false);
    if id == 0 {
        return false;
    }
    let seed = plx_ui::cards::elem_key(&(item.sid.raw(), &item.rk, slot));
    let bounds = camera(seed, age as f32 / (PERIOD + CROSS) as f32);
    p.tex(id, bounds.cover(w, h), 0.0, theme::TINT_WHITE);
    true
}

fn caption(p: Painter, item: &PmsMovie, age: u32, measure: &dyn Measure) {
    let enter = smooth((age as f32 - 760.0) / 1350.0);
    let leave = smooth((9650.0 - age as f32) / 800.0);
    let band = Rect::new(
        116.0,
        740.0,
        theme::logo::HERO_W_MAX,
        theme::logo::HERO_BAND_H,
    );
    let title = p
        .alpha(enter * leave)
        .translate(0.0, 20.0 * (1.0 - enter))
        .zoomed(Zoom::about(band, (0.0, 1.0), 1.275 * (0.97 + 0.03 * enter)));
    HeroLogo::new(
        item.sid.raw(),
        hero_logo_source(item),
        hero_title(item),
        LogoRung::Hero,
    )
    .draw(title, band, measure);
    if let Some(HeroLine::Metadata {
        genres,
        date,
        length,
        identity,
        ..
    }) = hero_line(item)
    {
        let first = if genres.is_empty() { identity } else { genres };
        let row = Rect::new(band.x, 896.0, 920.0, 48.0);
        let facts = p.alpha(leave * smooth((age as f32 - 1080.0) / 940.0));
        widgets::hero_metadata(
            facts,
            row,
            &[&first, &date, &length],
            None,
            None,
            "",
            measure,
        );
    }
}

/// The runner supplies elapsed foreground time and clears the output to black.
/// Re-resolve from the retained view each frame, never hold texture IDs across eviction.
pub fn draw_idle_art(view: HubsView<'_>, measure: &dyn Measure, ms: u32, brand: u32, opacity: f32) {
    let n = view.hero_count();
    if n == 0 {
        return;
    }
    let slot = ms / PERIOD;
    let age = ms % PERIOD;
    let at = |i: usize| {
        view.hero(i % n)
            .map(|h| h.item)
            .filter(|m| !m.art.is_empty())
    };
    let index = slot as usize;
    let p = Painter::root();
    let mix = smooth(age as f32 / CROSS as f32);
    let previous = at(index + n - 1);
    let current = at(index);
    let outgoing = slot > 0
        && age < CROSS
        && previous.is_some_and(|item| art(p, item, slot - 1, PERIOD + age));
    let incoming =
        current.is_some_and(|item| art(p.alpha(if outgoing { mix } else { 1.0 }), item, slot, age));
    if let Some(next) = at(index + 1).filter(|_| n > 1 && age > CROSS) {
        tex::warm_on(next.sid.raw(), &next.art, 1280, 720, false, None);
        tex::logo_warm(next.sid.raw(), hero_logo_source(next));
    }
    let black = theme::scrim_black;
    p.grad4(
        Rect::new(0.0, 0.0, 1050.0, 400.0),
        [black(0.66), black(0.0), black(0.0), black(0.0)],
    );
    p.grad4(
        Rect::new(0.0, 310.0, 1500.0, SCR_H - 310.0),
        [black(0.0), black(0.0), black(0.0), black(0.96)],
    );
    if brand != 0 {
        p.tex(
            brand,
            Rect::new(106.0, 74.0, 168.0, 78.0),
            0.0,
            theme::TINT_WHITE,
        );
    }
    if outgoing && age < CROSS / 2 {
        if let Some(item) = previous {
            caption(p, item, PERIOD + age, measure);
        }
    } else if incoming {
        if let Some(item) = current {
            caption(p, item, age, measure);
        }
    }
    if opacity < 1.0 {
        p.rrect(Rect::FULL, 0.0, 0.0, black(1.0 - opacity));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_art_camera_covers_screen_even_at_wide_end() {
        for seed in [0, 1, 2, 3, u64::MAX, u64::MAX ^ 2, 0xff00_0000] {
            for step in 0..=100 {
                let r = camera(seed, step as f32 / 100.0);
                assert!(r.x <= 0.0 && r.y <= 0.0 && r.x + r.w >= SCR_W && r.y + r.h >= SCR_H);
            }
        }
    }
}
