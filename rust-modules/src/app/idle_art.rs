//! Foreground inactivity on browse pages and parked playback (paused, terminal error, or
//! decoder-revoked). Nothing here opens a route, changes playback state, or touches the
//! platform's screen saver. The first gesture wakes the existing navigation stack.
use super::{App, AppArg, HostEvent, PointerEdge};
use plx_data::browse::SecKind;
use plx_data::stores::browse::DirectoryView;
use plx_data::pms::{parse_item, PmsMovie};
use plx_plex::plex::{SectionQuery, SectionTotal, ServerId};
use plx_screens::home::{BrandAssets, IdleSlides};
use plx_ui::consts::{Action, RawKey};
use std::collections::HashSet;
use std::io::Read;
use std::sync::{Arc, Mutex};

const START: u32 = 120_000;
const BLACK: u32 = 600_000;
/// Items fetched per PMS section page while cycling across the full library.
const LIBRARY_PAGE_SIZE: i64 = 24;
/// How many pages one background fetch may probe before returning if an earlier page holds no art.
const PAGES_PER_FETCH: usize = 4;
/// Cooldown before retrying after a failed or empty library fetch (avoids spinning when offline).
const RETRY_BACKOFF_MS: u32 = 15_000;

type SectionTarget = (ServerId, i64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PageCoord {
    sid: ServerId,
    section_key: i64,
    start: i64,
}

enum DeckReply {
    Probed {
        generation: u64,
        all_pages: Vec<PageCoord>,
        remaining: Vec<PageCoord>,
        items: Vec<PmsMovie>,
    },
    Page {
        generation: u64,
        unconsumed: Vec<PageCoord>,
        items: Vec<PmsMovie>,
    },
}

fn urandom_u64() -> Option<u64> {
    let mut bytes = [0u8; 8];
    std::fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut bytes)
        .ok()?;
    Some(u64::from_le_bytes(bytes))
}

fn shuffle_with_seed<T>(items: &mut [T], seed: u64) {
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    if state == 0 {
        state = 0xD1B5_4A32_D192_ED03;
    }
    for i in (1..items.len()).rev() {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let j = (z as usize) % (i + 1);
        items.swap(i, j);
    }
}

fn build_page_coords(counts: &[(ServerId, i64, i64)]) -> Vec<PageCoord> {
    let mut pages = Vec::new();
    for &(sid, section_key, total) in counts {
        if total <= 0 {
            continue;
        }
        let mut start = 0;
        while start < total {
            pages.push(PageCoord {
                sid,
                section_key,
                start,
            });
            start = start.saturating_add(LIBRARY_PAGE_SIZE);
        }
    }
    pages
}

fn eligible_sections(dir: DirectoryView<'_>) -> Vec<SectionTarget> {
    let collect = |predicate: fn(SecKind, bool) -> bool| -> Vec<SectionTarget> {
        let mut out: Vec<SectionTarget> = dir
            .sections()
            .iter()
            .filter_map(|s| {
                let sid = s.sid?;
                predicate(s.kind, s.row.pinned).then_some((sid, s.key))
            })
            .collect();
        out.sort_unstable_by_key(|(sid, key)| (sid.raw(), *key));
        out.dedup();
        out
    };
    let pinned_cinema = collect(|k, pinned| pinned && matches!(k, SecKind::Movie | SecKind::Show));
    if !pinned_cinema.is_empty() {
        return pinned_cinema;
    }
    let all_cinema = collect(|k, _| matches!(k, SecKind::Movie | SecKind::Show));
    if !all_cinema.is_empty() {
        return all_cinema;
    }
    collect(|k, _| matches!(k, SecKind::Video))
}

fn fetch_page_items(page: PageCoord) -> Option<Vec<PmsMovie>> {
    let client = plx_plex::plex::client_for(page.sid)?;
    if !client.has_token() || client.data_io_disabled() || !client.credential_transport_open() {
        return None;
    }
    let query = SectionQuery {
        section_key: page.section_key,
        sort: "titleSort",
        filters: &[],
        start: page.start,
        size: LIBRARY_PAGE_SIZE,
        include_meta: false,
    };
    let mc = client.section_items_query(&query)?;
    Some(
        mc.metadata
            .iter()
            .map(|it| parse_item(it, page.sid))
            .filter(|m| !m.art.is_empty())
            .collect(),
    )
}

fn probe_section_count(sid: ServerId, section_key: i64) -> Option<i64> {
    let client = plx_plex::plex::client_for(sid)?;
    if !client.has_token() || client.data_io_disabled() || !client.credential_transport_open() {
        return None;
    }
    match client.section_total(section_key, &[]) {
        Some(SectionTotal::Count(n)) => Some(n),
        Some(SectionTotal::Ignored) => {
            let mc = client.section_items_query(&SectionQuery {
                section_key,
                sort: "titleSort",
                filters: &[],
                start: 0,
                size: 1,
                include_meta: false,
            })?;
            Some(mc.total_size.max(mc.metadata.len() as i64))
        }
        None => None,
    }
}

/// Persistent full-library page deck kept across wake/idle cycles within one profile session so
/// the screensaver walks every movie and TV show without restarting from the same items.
#[derive(Default)]
struct LibraryDeck {
    session_gen: u64,
    targets: Vec<SectionTarget>,
    generation: u64,
    all_pages: Vec<PageCoord>,
    remaining: Vec<PageCoord>,
    probed: bool,
    seen: HashSet<(u16, String)>,
    in_flight: bool,
    retry_after_ms: Option<u32>,
    seed_counter: u64,
    mailbox: Arc<Mutex<Option<DeckReply>>>,
}

impl LibraryDeck {
    fn next_seed(&mut self, now: u32) -> u64 {
        self.seed_counter = self.seed_counter.wrapping_add(1);
        let entropy = urandom_u64().unwrap_or(0);
        entropy
            ^ (now as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ self.seed_counter.wrapping_mul(0xBF58_476D_1CE4_E5B9)
    }

    fn sync_scope(&mut self, session_gen: u64, targets: Vec<SectionTarget>) {
        if self.session_gen == session_gen && self.targets == targets {
            return;
        }
        self.session_gen = session_gen;
        self.targets = targets;
        self.generation = self.generation.wrapping_add(1);
        self.all_pages.clear();
        self.remaining.clear();
        self.probed = false;
        self.seen.clear();
        self.in_flight = false;
        self.retry_after_ms = None;
        if let Ok(mut g) = self.mailbox.try_lock() {
            *g = None;
        }
    }

    fn dedup_lap_items(&mut self, items: Vec<PmsMovie>) -> Vec<PmsMovie> {
        let mut out = Vec::with_capacity(items.len());
        for m in items {
            if m.art.is_empty() || m.rk.is_empty() {
                continue;
            }
            if self.seen.insert((m.sid.raw(), m.rk.clone())) {
                out.push(m);
            }
        }
        out
    }

    fn apply_reply(&mut self, reply: DeckReply, now: u32) -> Vec<PmsMovie> {
        match reply {
            DeckReply::Probed {
                generation,
                all_pages,
                remaining,
                items,
            } => {
                if generation != self.generation {
                    return Vec::new();
                }
                self.in_flight = false;
                if all_pages.is_empty() {
                    self.retry_after_ms = Some(now.wrapping_add(RETRY_BACKOFF_MS));
                    return Vec::new();
                }
                self.all_pages = all_pages;
                self.remaining = remaining;
                self.probed = true;
                let fresh = self.dedup_lap_items(items);
                if fresh.is_empty() {
                    self.retry_after_ms = Some(now.wrapping_add(RETRY_BACKOFF_MS));
                } else {
                    self.retry_after_ms = None;
                }
                fresh
            }
            DeckReply::Page {
                generation,
                unconsumed,
                items,
            } => {
                if generation != self.generation {
                    return Vec::new();
                }
                self.in_flight = false;
                // Push back untouched candidates in reverse so the next pop preserves order.
                for page in unconsumed.into_iter().rev() {
                    self.remaining.push(page);
                }
                let fresh = self.dedup_lap_items(items);
                if fresh.is_empty() {
                    self.retry_after_ms = Some(now.wrapping_add(RETRY_BACKOFF_MS));
                } else {
                    self.retry_after_ms = None;
                }
                fresh
            }
        }
    }

    fn poll(&mut self, now: u32) -> Vec<PmsMovie> {
        let reply = self.mailbox.try_lock().ok().and_then(|mut g| g.take());
        match reply {
            Some(r) => self.apply_reply(r, now),
            None => Vec::new(),
        }
    }

    fn in_backoff(&self, now: u32) -> bool {
        self.retry_after_ms
            .is_some_and(|until| (until.wrapping_sub(now) as i32) > 0)
    }

    fn maybe_fetch(&mut self, now: u32) {
        if self.in_flight || self.targets.is_empty() || self.in_backoff(now) {
            return;
        }
        let generation = self.generation;
        let seed = self.next_seed(now);
        let mailbox = Arc::clone(&self.mailbox);
        if !self.probed {
            let targets = self.targets.clone();
            self.in_flight = true;
            if !plx_base::task::spawn_small("idle-art-probe", move || {
                let mut counts = Vec::with_capacity(targets.len());
                for (sid, key) in targets {
                    if let Some(total) = probe_section_count(sid, key) {
                        counts.push((sid, key, total));
                    }
                }
                let all_pages = build_page_coords(&counts);
                let mut remaining = all_pages.clone();
                shuffle_with_seed(&mut remaining, seed);
                let mut items = Vec::new();
                for _ in 0..PAGES_PER_FETCH {
                    let Some(page) = remaining.pop() else {
                        break;
                    };
                    if let Some(mut fetched) = fetch_page_items(page) {
                        if !fetched.is_empty() {
                            shuffle_with_seed(&mut fetched, seed ^ page.start as u64);
                            items = fetched;
                            break;
                        }
                    }
                }
                if let Ok(mut g) = mailbox.lock() {
                    *g = Some(DeckReply::Probed {
                        generation,
                        all_pages,
                        remaining,
                        items,
                    });
                }
                plx_machine::present::wake_from_worker();
            }) {
                self.in_flight = false;
                self.retry_after_ms = Some(now.wrapping_add(RETRY_BACKOFF_MS));
            }
            return;
        }
        if self.remaining.is_empty() {
            if self.all_pages.is_empty() {
                self.probed = false;
                return;
            }
            // Completed a full lap of every library page: reshuffle and start a new lap.
            self.remaining = self.all_pages.clone();
            shuffle_with_seed(&mut self.remaining, seed);
            self.seen.clear();
        }
        let mut candidates = Vec::with_capacity(PAGES_PER_FETCH);
        for _ in 0..PAGES_PER_FETCH {
            let Some(page) = self.remaining.pop() else {
                break;
            };
            candidates.push(page);
        }
        if candidates.is_empty() {
            return;
        }
        let mut worker_candidates = candidates.clone();
        self.in_flight = true;
        if !plx_base::task::spawn_small("idle-art-page", move || {
            let mut items = Vec::new();
            let mut consumed = 0;
            for (idx, &page) in worker_candidates.iter().enumerate() {
                consumed = idx + 1;
                if let Some(mut fetched) = fetch_page_items(page) {
                    if !fetched.is_empty() {
                        shuffle_with_seed(&mut fetched, seed ^ page.start as u64);
                        items = fetched;
                        break;
                    }
                }
            }
            let unconsumed = worker_candidates.split_off(consumed);
            if let Ok(mut g) = mailbox.lock() {
                *g = Some(DeckReply::Page {
                    generation,
                    unconsumed,
                    items,
                });
            }
            plx_machine::present::wake_from_worker();
        }) {
            // Put popped candidates back if the thread pool refused the spawn.
            for page in candidates.into_iter().rev() {
                self.remaining.push(page);
            }
            self.in_flight = false;
            self.retry_after_ms = Some(now.wrapping_add(RETRY_BACKOFF_MS));
        }
    }
}

#[derive(Default)]
pub(super) struct Assets {
    brand: Option<BrandAssets>,
    dvd: Option<(u32, i32, i32)>,
    library: LibraryDeck,
}

#[derive(Default)]
pub(super) enum Idle {
    #[default]
    Off,
    Waiting(u32),
    Showing(u32, IdleSlides),
    Dark(u32),
    // The remote can deliver repeats and an Up after the wake Down. Neither belongs
    // to the page. A new Down always wins, even after a lost release.
    Waking(u32, RawKey),
    Clicking(u32),
}

impl Idle {
    pub(super) fn input(&mut self, event: &HostEvent, now: u32) -> bool {
        let visible = self.covers_page();
        match event {
            HostEvent::Lifecycle(_) | HostEvent::Quit => {
                *self = Self::Off;
                false
            }
            // The input ladder still needs the notification to stop edge scrolling.
            HostEvent::Key(key) if key.action() == Some(Action::PointerHidden) => false,
            HostEvent::Key(key) => {
                if let Self::Waking(at, held) = self {
                    if *held != key.pair() {
                        *at = now;
                        return false;
                    }
                }
                if let Self::Clicking(at) = self {
                    *at = now;
                    return false;
                }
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
                match self {
                    Self::Waking(at, _) | Self::Clicking(at) => *at = now,
                    _ => *self = Self::Waiting(now),
                }
                visible
            }
        }
    }

    pub(super) fn covers_page(&self) -> bool {
        matches!(self, Self::Showing(..) | Self::Dark(_))
    }

    fn tick(&mut self, now: u32, allowed: bool) -> bool {
        if !allowed {
            // A second input device can open a menu or depress a pointer
            // while the first device still owns a swallowed wake gesture.
            if let Self::Waking(at, _) | Self::Clicking(at) = self {
                *at = now;
                return false;
            }
            let redraw = self.covers_page();
            *self = Self::Off;
            return redraw;
        }
        match *self {
            Self::Off => *self = Self::Waiting(now),
            Self::Dark(_) => return false,
            Self::Waiting(start)
            | Self::Waking(start, _)
            | Self::Clicking(start)
            | Self::Showing(start, _) => {
                let age = now.wrapping_sub(start);
                if age >= START && (!self.covers_page() || age >= BLACK) {
                    *self = if age >= BLACK {
                        Self::Dark(now)
                    } else {
                        let seed = urandom_u64().unwrap_or(0) ^ (now as u64);
                        Self::Showing(start, IdleSlides::with_seed(seed))
                    };
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn slide_time_ms(&self, now: u32) -> Option<u32> {
        match *self {
            Self::Showing(start, _) => Some(now.wrapping_sub(start).saturating_sub(START)),
            Self::Dark(since) => Some(now.wrapping_sub(since)),
            _ => None,
        }
    }
}

fn player_idle_allowed(app: &App) -> bool {
    let ps = &app.player.session;
    match plx_media::player::state(ps) {
        plx_media::player::PlaybackState::Error => true,
        plx_media::player::PlaybackState::Paused | plx_media::player::PlaybackState::Playing => {
            plx_media::player::transport::viewer_paused_for(ps, &app.adapters.player)
                && !plx_media::player::seek_preroll_active(ps)
        }
        plx_media::player::PlaybackState::Idle => {
            app.decoder_parked && app.player.lifecycle.awaiting_load()
        }
        plx_media::player::PlaybackState::Resolving
        | plx_media::player::PlaybackState::Connecting
        | plx_media::player::PlaybackState::Buffering
        | plx_media::player::PlaybackState::Seeking => false,
    }
}

pub(super) fn publish(app: &mut App, now: u32) {
    let route_allowed = match app.pages.top_arg() {
        Some(
            AppArg::Home
            | AppArg::Library
            | AppArg::LibraryRecommended { .. }
            | AppArg::LibraryCollections { .. }
            | AppArg::Watchlist
            | AppArg::Content(_),
        ) => {
            !app.pages.surface_up()
                && !app.player.video_plane_bound
                && plx_media::player::state(&app.player.session)
                    == plx_media::player::PlaybackState::Idle
        }
        // Paused/error/decoder-parked playback stays covered even with a player menu open so a
        // forgotten pause or Tracks/More popover never burns in on OLED panels.
        Some(AppArg::Player) => player_idle_allowed(app),
        _ => false,
    };
    let live_io = matches!(app.rec, super::recorder::Recplay::Off);
    let allowed = app.window_activity.allow_present(true)
        && live_io
        && route_allowed
        && !app.pages.system_keyboard_up()
        && !app.pages.has_pending_navigation()
        && !app.pages.nav.tabs.stack.transition.in_flight()
        && !app.ptr.button_down;
    let changed = app.idle_art.tick(now, allowed);
    let mut library_landed = false;
    let moving = match &mut app.idle_art {
        Idle::Showing(start, slides) => {
            let age = now.wrapping_sub(*start);
            let bridge = app.runtime.bridge(&mut app.bridge);
            let views = bridge.views();
            if live_io {
                let targets = eligible_sections(views.directory);
                let session_gen = plx_plex::plex::session::visible_generation();
                app.idle_assets.library.sync_scope(session_gen, targets);
                let landed = app.idle_assets.library.poll(now);
                if !landed.is_empty() {
                    slides.push_library_items(landed);
                    library_landed = true;
                }
                if slides.needs_library_batch() {
                    app.idle_assets.library.maybe_fetch(now);
                }
            }
            slides.moving(views.hubs, age >= BLACK - 2000)
        }
        Idle::Dark(_) => true,
        _ => false,
    };
    if changed || library_landed || moving {
        app.pages
            .present
            .note(plx_machine::present::PresentEvent::Wake);
    }
}

// Decode once in the admitted resource window. The textures live with the GL context.
pub(super) fn prepare(app: &mut App) {
    match &mut app.idle_art {
        Idle::Showing(_, slides) => {
            let bridge = app.runtime.bridge(&mut app.bridge);
            slides.prepare(bridge.views().hubs, bridge.measure());
            if app.idle_assets.brand.is_none() {
                let upload = |bytes: &[u8]| {
                    plx_gfx::img::img_decode_owned(bytes).map_or(0, |(w, h, pixels)| {
                        plx_gfx::img::img_upload_rgba(pixels.as_ptr(), w as i32, h as i32)
                    })
                };
                app.idle_assets.brand = Some(BrandAssets {
                    white_clean: upload(include_bytes!("../../../assets/plyn-wordmark-dark.png")),
                    white_shadow: upload(include_bytes!(
                        "../../../assets/plyn-wordmark-dark-shadow.png"
                    )),
                    graphite_clean: upload(include_bytes!(
                        "../../../assets/plyn-wordmark-light.png"
                    )),
                });
            }
        }
        Idle::Dark(_) => {
            if app.idle_assets.dvd.is_none() {
                let bytes = include_bytes!("../../../assets/plyn-dvd.png");
                app.idle_assets.dvd = Some(plx_gfx::img::img_decode_owned(bytes).map_or(
                    (0, 0, 0),
                    |(w, h, pixels)| {
                        let tex =
                            plx_gfx::img::img_upload_rgba(pixels.as_ptr(), w as i32, h as i32);
                        (tex, w as i32, h as i32)
                    },
                ));
            }
        }
        _ => {}
    }
}

pub(super) fn draw(idle: &mut Idle, ms: u32, assets: &Assets, bridge: &super::bridge::Bridge<'_>) {
    plx_gfx::gfx::frame_clear(0.0, 0.0, 0.0);
    match idle {
        Idle::Showing(_, slides) => {
            let opacity = plx_ui::xfade::smooth(ms as f32 / 800.0)
                * plx_ui::xfade::smooth((BLACK - START - ms) as f32 / 2000.0);
            slides.draw(
                bridge.views().hubs,
                bridge.measure(),
                ms,
                assets.brand.unwrap_or_default(),
                opacity,
            );
        }
        Idle::Dark(since) => {
            let (tex, w, h) = assets.dvd.unwrap_or((0, 0, 0));
            plx_screens::home::draw_dvd(tex, w, h, ms, *since);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movie(sid: ServerId, rk: &str) -> PmsMovie {
        PmsMovie {
            sid,
            rk: rk.into(),
            title: format!("Item {rk}"),
            art: format!("/art/{rk}"),
            ..Default::default()
        }
    }

    #[test]
    fn build_page_coords_covers_every_item_across_sections() {
        let s1 = ServerId::from_raw(1);
        let s2 = ServerId::from_raw(2);
        let pages = build_page_coords(&[(s1, 1, 50), (s1, 2, 0), (s2, 4, 24), (s2, 5, 25)]);
        assert_eq!(
            pages,
            vec![
                PageCoord { sid: s1, section_key: 1, start: 0 },
                PageCoord { sid: s1, section_key: 1, start: 24 },
                PageCoord { sid: s1, section_key: 1, start: 48 },
                PageCoord { sid: s2, section_key: 4, start: 0 },
                PageCoord { sid: s2, section_key: 5, start: 0 },
                PageCoord { sid: s2, section_key: 5, start: 24 },
            ]
        );
    }

    #[test]
    fn library_deck_deduplicates_within_a_lap_and_resets_on_scope_change() {
        let s1 = ServerId::from_raw(1);
        let mut deck = LibraryDeck::default();
        deck.sync_scope(1, vec![(s1, 1)]);
        let gen1 = deck.generation;
        let all_pages = vec![
            PageCoord { sid: s1, section_key: 1, start: 0 },
            PageCoord { sid: s1, section_key: 1, start: 24 },
        ];
        let first = deck.apply_reply(
            DeckReply::Probed {
                generation: gen1,
                all_pages: all_pages.clone(),
                remaining: vec![all_pages[1]],
                items: vec![movie(s1, "1"), movie(s1, "2"), movie(s1, "1")],
            },
            1000,
        );
        assert_eq!(first.len(), 2);
        // Unconsumed candidates are restored in order; duplicates from the same lap are dropped.
        let second = deck.apply_reply(
            DeckReply::Page {
                generation: gen1,
                unconsumed: vec![all_pages[0]],
                items: vec![movie(s1, "2"), movie(s1, "3")],
            },
            2000,
        );
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].rk, "3");
        assert_eq!(deck.remaining.last(), Some(&all_pages[0]));

        // Scope change bumps generation so stale replies are ignored and seen set clears.
        deck.sync_scope(2, vec![(s1, 1)]);
        let stale = deck.apply_reply(
            DeckReply::Page {
                generation: gen1,
                unconsumed: vec![],
                items: vec![movie(s1, "4")],
            },
            3000,
        );
        assert!(stale.is_empty());
        assert!(deck.seen.is_empty());
        assert!(!deck.probed);
    }

    #[test]
    fn idle_art_eats_the_entire_wake_gesture_only() {
        use plx_machine::machine::Edge;
        use plx_ui::consts::Action;
        let mut idle = Idle::Showing(0, Default::default());
        let ok = |edge| {
            HostEvent::Key(super::super::KeyPress::new(Some(Action::Ok), edge, None).unwrap())
        };
        let hidden = HostEvent::Key(
            super::super::KeyPress::new(Some(Action::PointerHidden), Edge::Down, None).unwrap(),
        );
        assert!(!idle.input(&hidden, START));
        assert!(matches!(idle, Idle::Showing(..)));
        assert!(idle.input(&ok(Edge::Down), START));
        assert!(!idle.input(
            &HostEvent::Pointer {
                x: 1.0,
                y: 1.0,
                edge: PointerEdge::Move,
            },
            START + 20
        ));
        assert!(!idle.tick(START + 30, false));
        assert!(!idle.input(&hidden, START + 40));
        assert!(idle.input(&ok(Edge::Repeat), START + 50));
        assert!(idle.input(&ok(Edge::Up), START + 60));
        assert!(!idle.input(&ok(Edge::Down), START + 200));
        let click = |edge| HostEvent::Pointer {
            x: 100.0,
            y: 120.0,
            edge,
        };
        idle = Idle::Dark(BLACK);
        assert!(idle.input(&click(PointerEdge::Down), BLACK));
        assert!(idle.input(&click(PointerEdge::Move), BLACK + 10));
        assert!(idle.input(&click(PointerEdge::Up), BLACK + 20));
        assert!(!idle.input(&click(PointerEdge::Down), BLACK + 30));
    }

    #[test]
    fn idle_art_rearms_after_background_and_tracks_dark_elapsed_time() {
        let mut idle = Idle::Off;
        let t = u32::MAX - 500;
        assert!(!idle.tick(t, true));
        assert!(!idle.tick(t.wrapping_add(START - 1), true));
        assert!(idle.tick(t.wrapping_add(START), true));
        assert!(idle.tick(t.wrapping_add(START + 1), false));
        assert!(!idle.tick(START, true));
        assert!(idle.tick(START + BLACK, true));
        assert_eq!(idle.slide_time_ms(START + BLACK), Some(0));
        assert_eq!(idle.slide_time_ms(START + BLACK + 250), Some(250));
        assert!(!idle.tick(START + BLACK + 1, true));
        assert!(idle.input(&HostEvent::Wheel { dy: 1 }, START + BLACK + 2));
        assert!(!idle.input(&HostEvent::Wheel { dy: 1 }, START + BLACK + 3));
    }
}
