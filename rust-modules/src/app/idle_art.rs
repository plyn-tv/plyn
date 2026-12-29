//! Foreground-only browse inactivity. Nothing here opens a route, plays media or changes
//! the platform's screen saver. The first gesture wakes the existing navigation stack.
use super::{App, AppArg, HostEvent, PointerEdge};
use plx_ui::consts::RawKey;

const START: u32 = 120_000;
const BLACK: u32 = 600_000;

#[derive(Default)]
pub(super) enum Idle {
    #[default]
    Off,
    Waiting(u32),
    Showing(u32),
    Dark,
    // The remote can deliver repeats and an Up after the wake Down. Neither belongs
    // to the page. A new Down always wins, even after a lost release.
    Waking(u32, RawKey),
    Clicking(u32),
}

impl Idle {
    pub(super) fn input(&mut self, event: &HostEvent, now: u32) -> bool {
        let visible = matches!(self, Self::Showing(_) | Self::Dark);
        match event {
            HostEvent::Lifecycle(_) | HostEvent::Quit => {
                *self = Self::Off;
                false
            }
            HostEvent::Key(key) => {
                let held =
                    matches!(self, Self::Waking(_, k) if *k == key.pair() && key.state() != 1);
                *self = if (visible || held) && key.state() != 0 {
                    Self::Waking(now, key.pair())
                } else {
                    Self::Waiting(now)
                };
                visible || held
            }
            HostEvent::Pointer {
                edge: PointerEdge::Down,
                ..
            } if visible => {
                *self = Self::Clicking(now);
                true
            }
            HostEvent::Pointer {
                edge: PointerEdge::Move,
                ..
            } if matches!(self, Self::Clicking(_)) => true,
            HostEvent::Pointer {
                edge: PointerEdge::Up,
                ..
            } if matches!(self, Self::Clicking(_)) => {
                *self = Self::Waiting(now);
                true
            }
            _ => {
                *self = Self::Waiting(now);
                visible
            }
        }
    }

    fn tick(&mut self, now: u32, allowed: bool) -> bool {
        if !allowed {
            let redraw = matches!(self, Self::Showing(_) | Self::Dark);
            *self = Self::Off;
            return redraw;
        }
        match *self {
            Self::Off => *self = Self::Waiting(now),
            Self::Dark => return false,
            Self::Waiting(start)
            | Self::Waking(start, _)
            | Self::Clicking(start)
            | Self::Showing(start) => {
                let age = now.wrapping_sub(start);
                if age >= START {
                    *self = if age >= BLACK {
                        Self::Dark
                    } else {
                        Self::Showing(start)
                    };
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn slide_time_ms(&self, now: u32) -> Option<u32> {
        match *self {
            Self::Showing(start) => Some(now.wrapping_sub(start).saturating_sub(START)),
            Self::Dark => Some(BLACK - START),
            _ => None,
        }
    }
}

pub(super) fn publish(app: &mut App, now: u32) {
    let allowed = app.window_activity.allow_present(true)
        && matches!(app.rec, super::recorder::Recplay::Off)
        && matches!(
            app.pages.top_arg(),
            Some(
                AppArg::Home
                    | AppArg::Library
                    | AppArg::LibraryRecommended { .. }
                    | AppArg::LibraryCollections { .. }
                    | AppArg::Watchlist
                    | AppArg::Content(_)
            )
        )
        && !app.pages.surface_up()
        && !app.pages.system_keyboard_up()
        && !app.pages.has_pending_navigation()
        && !app.pages.nav.tabs.stack.transition.in_flight()
        && !app.ptr.button_down
        && !app.player.video_plane_bound
        && plx_media::player::state(&app.player.session) == plx_media::player::PlaybackState::Idle;
    if app.idle_art.tick(now, allowed) {
        app.pages
            .present
            .note(plx_machine::present::PresentEvent::Wake);
    }
}

// Decode once in the admitted resource window. The texture lives with the GL context.
pub(super) fn prepare(app: &mut App) {
    if matches!(app.idle_art, Idle::Showing(_)) && app.brand_tex.is_none() {
        let bytes = include_bytes!("../../../site/icons/plyn-wordmark.png");
        app.brand_tex = Some(
            plx_gfx::img::img_decode_owned(bytes).map_or(0, |(w, h, pixels)| {
                plx_gfx::img::img_upload_rgba(pixels.as_ptr(), w as i32, h as i32)
            }),
        );
    }
}

pub(super) fn draw(ms: u32, brand: u32, bridge: &super::bridge::Bridge<'_>) {
    plx_gfx::gfx::frame_clear(0.0, 0.0, 0.0);
    if ms < BLACK - START {
        let opacity = plx_ui::xfade::smooth(ms as f32 / 800.0)
            * plx_ui::xfade::smooth((BLACK - START - ms) as f32 / 2000.0);
        plx_screens::home::draw_idle_art(bridge.views().hubs, bridge.measure(), ms, brand, opacity);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_art_eats_the_entire_wake_gesture_only() {
        use plx_machine::machine::Edge;
        use plx_ui::consts::Action;
        let mut idle = Idle::Showing(0);
        let ok = |edge| {
            HostEvent::Key(super::super::KeyPress::new(Some(Action::Ok), edge, None).unwrap())
        };
        assert!(idle.input(&ok(Edge::Down), START));
        assert!(idle.input(&ok(Edge::Repeat), START + 50));
        assert!(idle.input(&ok(Edge::Up), START + 60));
        assert!(!idle.input(&ok(Edge::Down), START + 200));
        let click = |edge| HostEvent::Pointer {
            x: 100.0,
            y: 120.0,
            edge,
        };
        idle = Idle::Dark;
        assert!(idle.input(&click(PointerEdge::Down), BLACK));
        assert!(idle.input(&click(PointerEdge::Move), BLACK + 10));
        assert!(idle.input(&click(PointerEdge::Up), BLACK + 20));
        assert!(!idle.input(&click(PointerEdge::Down), BLACK + 30));
    }

    #[test]
    fn idle_art_rearms_after_background_and_sleeps_once_black() {
        let mut idle = Idle::Off;
        let t = u32::MAX - 500;
        assert!(!idle.tick(t, true));
        assert!(!idle.tick(t.wrapping_add(START - 1), true));
        assert!(idle.tick(t.wrapping_add(START), true));
        assert!(idle.tick(t.wrapping_add(START + 1), false));
        assert!(!idle.tick(START, true));
        assert!(idle.tick(START + BLACK, true));
        assert!(!idle.tick(START + BLACK + 1, true));
        assert!(idle.input(&HostEvent::Wheel { dy: 1 }, START + BLACK + 2));
        assert!(!idle.input(&HostEvent::Wheel { dy: 1 }, START + BLACK + 3));
    }
}
