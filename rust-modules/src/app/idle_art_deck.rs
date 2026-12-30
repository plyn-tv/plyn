//! Sans-IO state machine for full-library screensaver page probing, lap shuffling, and retry
//! backoff. Driven by `app/idle_art.rs`, which executes `DeckEffect`s on background workers and
//! returns results as addressed `DeckEvent`s.
#![deny(clippy::wildcard_enum_match_arm)]

use plx_data::pms::PmsMovie;
use plx_plex::plex::ServerId;
use std::collections::HashSet;

/// Items fetched per PMS section page while cycling across the full library.
pub(crate) const LIBRARY_PAGE_SIZE: i64 = 24;
/// How many pages one background fetch may probe before returning if an earlier page holds no art.
pub(crate) const PAGES_PER_FETCH: usize = 4;
/// Cooldown before retrying after a failed or empty library fetch (avoids spinning when offline).
pub(crate) const RETRY_BACKOFF_MS: u32 = 15_000;

pub(crate) type SectionTarget = (ServerId, i64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageCoord {
    pub sid: ServerId,
    pub section_key: i64,
    pub start: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeckScope {
    pub profile_scope: u32,
    pub roster_gen: u32,
    pub targets: Vec<SectionTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LapState {
    all_pages: Vec<PageCoord>,
    remaining: Vec<PageCoord>,
    seen: HashSet<(u16, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DeckPhase {
    Unprobed,
    UnprobedBackoff { retry_at: u32 },
    Probing,
    Ready { lap: LapState },
    ReadyBackoff { lap: LapState, retry_at: u32 },
    FetchingPage { lap: LapState, dispatched: Vec<PageCoord> },
}

#[derive(Clone, PartialEq)]
pub(crate) enum DeckEvent {
    SyncScope {
        scope: DeckScope,
    },
    RequestFetch {
        now: u32,
        seed: u64,
    },
    SpawnFailed {
        generation: u64,
        now: u32,
    },
    ProbeCompleted {
        generation: u64,
        now: u32,
        all_pages: Vec<PageCoord>,
        remaining: Vec<PageCoord>,
        items: Vec<PmsMovie>,
    },
    PageCompleted {
        generation: u64,
        now: u32,
        unconsumed: Vec<PageCoord>,
        items: Vec<PmsMovie>,
    },
}

#[derive(Clone, PartialEq)]
pub(crate) enum DeckEffect {
    CancelInFlight,
    SpawnProbe {
        generation: u64,
        seed: u64,
        targets: Vec<SectionTarget>,
    },
    SpawnPage {
        generation: u64,
        seed: u64,
        candidates: Vec<PageCoord>,
    },
    DeliverItems(Vec<PmsMovie>),
}

/// Persistent full-library page deck kept across wake/idle cycles within one profile session so
/// the screensaver walks every movie and TV show without restarting from the same items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LibraryDeck {
    state: DeckPhase,
    scope: DeckScope,
    generation: u64,
}

impl LibraryDeck {
    pub(crate) fn new() -> LibraryDeck {
        LibraryDeck {
            state: DeckPhase::Unprobed,
            scope: DeckScope {
                profile_scope: 0,
                roster_gen: 0,
                targets: Vec::new(),
            },
            generation: 0,
        }
    }

    pub(crate) fn step(&mut self, event: DeckEvent, effects: &mut Vec<DeckEffect>) {
        self.transition(event, effects);
    }

    pub(crate) fn can_fetch(&self, now: u32) -> bool {
        if self.scope.targets.is_empty() {
            return false;
        }
        match &self.state {
            DeckPhase::Unprobed | DeckPhase::Ready { .. } => true,
            DeckPhase::UnprobedBackoff { retry_at } | DeckPhase::ReadyBackoff { retry_at, .. } => {
                !backoff_active(*retry_at, now)
            }
            DeckPhase::Probing | DeckPhase::FetchingPage { .. } => false,
        }
    }

    fn transition(&mut self, event: DeckEvent, effects: &mut Vec<DeckEffect>) {
        match event {
            DeckEvent::SyncScope { scope } => {
                if self.scope == scope {
                    return;
                }
                let prev = std::mem::replace(&mut self.state, DeckPhase::Unprobed);
                self.scope = scope;
                self.generation = self.generation.wrapping_add(1);
                match prev {
                    DeckPhase::Probing | DeckPhase::FetchingPage { .. } => {
                        effects.push(DeckEffect::CancelInFlight);
                    }
                    DeckPhase::Unprobed
                    | DeckPhase::UnprobedBackoff { .. }
                    | DeckPhase::Ready { .. }
                    | DeckPhase::ReadyBackoff { .. } => {}
                }
            }
            DeckEvent::RequestFetch { now, seed } => {
                if self.scope.targets.is_empty() {
                    return;
                }
                let prev = std::mem::replace(&mut self.state, DeckPhase::Unprobed);
                match prev {
                    DeckPhase::Unprobed => {
                        self.state = DeckPhase::Probing;
                        effects.push(DeckEffect::SpawnProbe {
                            generation: self.generation,
                            seed,
                            targets: self.scope.targets.clone(),
                        });
                    }
                    DeckPhase::UnprobedBackoff { retry_at } => {
                        if backoff_active(retry_at, now) {
                            self.state = DeckPhase::UnprobedBackoff { retry_at };
                        } else {
                            self.state = DeckPhase::Probing;
                            effects.push(DeckEffect::SpawnProbe {
                                generation: self.generation,
                                seed,
                                targets: self.scope.targets.clone(),
                            });
                        }
                    }
                    DeckPhase::Probing => {
                        self.state = DeckPhase::Probing;
                    }
                    DeckPhase::FetchingPage { lap, dispatched } => {
                        self.state = DeckPhase::FetchingPage { lap, dispatched };
                    }
                    DeckPhase::ReadyBackoff { lap, retry_at } => {
                        if backoff_active(retry_at, now) {
                            self.state = DeckPhase::ReadyBackoff { lap, retry_at };
                        } else {
                            let (next, maybe_fx) =
                                dispatch_next_page(lap, self.generation, seed, &self.scope.targets);
                            self.state = next;
                            if let Some(fx) = maybe_fx {
                                effects.push(fx);
                            }
                        }
                    }
                    DeckPhase::Ready { lap } => {
                        let (next, maybe_fx) =
                            dispatch_next_page(lap, self.generation, seed, &self.scope.targets);
                        self.state = next;
                        if let Some(fx) = maybe_fx {
                            effects.push(fx);
                        }
                    }
                }
            }
            DeckEvent::SpawnFailed { generation, now } => {
                if generation != self.generation {
                    return;
                }
                let prev = std::mem::replace(&mut self.state, DeckPhase::Unprobed);
                let retry_at = now.wrapping_add(RETRY_BACKOFF_MS);
                self.state = match prev {
                    DeckPhase::Probing => DeckPhase::UnprobedBackoff { retry_at },
                    DeckPhase::FetchingPage {
                        mut lap,
                        dispatched,
                    } => {
                        for page in dispatched.into_iter().rev() {
                            lap.remaining.push(page);
                        }
                        DeckPhase::ReadyBackoff { lap, retry_at }
                    }
                    DeckPhase::Unprobed => DeckPhase::Unprobed,
                    DeckPhase::UnprobedBackoff { retry_at: existing } => {
                        DeckPhase::UnprobedBackoff { retry_at: existing }
                    }
                    DeckPhase::Ready { lap } => DeckPhase::Ready { lap },
                    DeckPhase::ReadyBackoff {
                        lap,
                        retry_at: existing,
                    } => DeckPhase::ReadyBackoff {
                        lap,
                        retry_at: existing,
                    },
                };
            }
            DeckEvent::ProbeCompleted {
                generation,
                now,
                all_pages,
                remaining,
                items,
            } => {
                if generation != self.generation {
                    return;
                }
                let prev = std::mem::replace(&mut self.state, DeckPhase::Unprobed);
                self.state = match prev {
                    DeckPhase::Probing => {
                        if all_pages.is_empty() {
                            DeckPhase::UnprobedBackoff {
                                retry_at: now.wrapping_add(RETRY_BACKOFF_MS),
                            }
                        } else {
                            let mut seen = HashSet::new();
                            let fresh = dedup_lap_items(&mut seen, items);
                            let lap = LapState {
                                all_pages,
                                remaining,
                                seen,
                            };
                            if fresh.is_empty() {
                                DeckPhase::ReadyBackoff {
                                    lap,
                                    retry_at: now.wrapping_add(RETRY_BACKOFF_MS),
                                }
                            } else {
                                effects.push(DeckEffect::DeliverItems(fresh));
                                DeckPhase::Ready { lap }
                            }
                        }
                    }
                    DeckPhase::Unprobed => DeckPhase::Unprobed,
                    DeckPhase::UnprobedBackoff { retry_at } => {
                        DeckPhase::UnprobedBackoff { retry_at }
                    }
                    DeckPhase::Ready { lap } => DeckPhase::Ready { lap },
                    DeckPhase::ReadyBackoff { lap, retry_at } => {
                        DeckPhase::ReadyBackoff { lap, retry_at }
                    }
                    DeckPhase::FetchingPage { lap, dispatched } => {
                        DeckPhase::FetchingPage { lap, dispatched }
                    }
                };
            }
            DeckEvent::PageCompleted {
                generation,
                now,
                unconsumed,
                items,
            } => {
                if generation != self.generation {
                    return;
                }
                let prev = std::mem::replace(&mut self.state, DeckPhase::Unprobed);
                self.state = match prev {
                    DeckPhase::FetchingPage {
                        mut lap,
                        dispatched: _,
                    } => {
                        // Push back untouched candidates in reverse so the next pop preserves order.
                        for page in unconsumed.into_iter().rev() {
                            lap.remaining.push(page);
                        }
                        let fresh = dedup_lap_items(&mut lap.seen, items);
                        if fresh.is_empty() {
                            DeckPhase::ReadyBackoff {
                                lap,
                                retry_at: now.wrapping_add(RETRY_BACKOFF_MS),
                            }
                        } else {
                            effects.push(DeckEffect::DeliverItems(fresh));
                            DeckPhase::Ready { lap }
                        }
                    }
                    DeckPhase::Unprobed => DeckPhase::Unprobed,
                    DeckPhase::UnprobedBackoff { retry_at } => {
                        DeckPhase::UnprobedBackoff { retry_at }
                    }
                    DeckPhase::Probing => DeckPhase::Probing,
                    DeckPhase::Ready { lap } => DeckPhase::Ready { lap },
                    DeckPhase::ReadyBackoff { lap, retry_at } => {
                        DeckPhase::ReadyBackoff { lap, retry_at }
                    }
                };
            }
        }
    }
}

impl Default for LibraryDeck {
    fn default() -> LibraryDeck {
        LibraryDeck::new()
    }
}

fn backoff_active(retry_at: u32, now: u32) -> bool {
    (retry_at.wrapping_sub(now) as i32) > 0
}

fn dedup_lap_items(seen: &mut HashSet<(u16, String)>, items: Vec<PmsMovie>) -> Vec<PmsMovie> {
    let mut out = Vec::with_capacity(items.len());
    for m in items {
        if m.art.is_empty() || m.rk.is_empty() {
            continue;
        }
        if seen.insert((m.sid.raw(), m.rk.clone())) {
            out.push(m);
        }
    }
    out
}

fn dispatch_next_page(
    mut lap: LapState,
    generation: u64,
    seed: u64,
    targets: &[SectionTarget],
) -> (DeckPhase, Option<DeckEffect>) {
    if lap.remaining.is_empty() {
        if lap.all_pages.is_empty() {
            return (
                DeckPhase::Probing,
                Some(DeckEffect::SpawnProbe {
                    generation,
                    seed,
                    targets: targets.to_vec(),
                }),
            );
        }
        // Completed a full lap of every library page: reshuffle and start a new lap.
        lap.remaining = lap.all_pages.clone();
        shuffle_with_seed(&mut lap.remaining, seed);
        lap.seen.clear();
    }
    let mut candidates = Vec::with_capacity(PAGES_PER_FETCH);
    for _ in 0..PAGES_PER_FETCH {
        let Some(page) = lap.remaining.pop() else {
            break;
        };
        candidates.push(page);
    }
    if candidates.is_empty() {
        return (DeckPhase::Ready { lap }, None);
    }
    let dispatched = candidates.clone();
    (
        DeckPhase::FetchingPage { lap, dispatched },
        Some(DeckEffect::SpawnPage {
            generation,
            seed,
            candidates,
        }),
    )
}

pub(crate) fn shuffle_with_seed<T>(items: &mut [T], seed: u64) {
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

pub(crate) fn build_page_coords(counts: &[(ServerId, i64, i64)]) -> Vec<PageCoord> {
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
        let mut deck = LibraryDeck::new();
        let mut fx = Vec::new();
        deck.step(
            DeckEvent::SyncScope {
                scope: DeckScope {
                    profile_scope: 1,
                    roster_gen: 1,
                    targets: vec![(s1, 1)],
                },
            },
            &mut fx,
        );
        assert!(fx.is_empty());

        // First fetch emits SpawnProbe.
        deck.step(DeckEvent::RequestFetch { now: 100, seed: 7 }, &mut fx);
        let Some(DeckEffect::SpawnProbe { generation: gen1, .. }) = fx.pop() else {
            panic!("expected SpawnProbe");
        };

        let all_pages = vec![
            PageCoord { sid: s1, section_key: 1, start: 0 },
            PageCoord { sid: s1, section_key: 1, start: 24 },
        ];
        deck.step(
            DeckEvent::ProbeCompleted {
                generation: gen1,
                now: 1000,
                all_pages: all_pages.clone(),
                remaining: vec![all_pages[1]],
                items: vec![movie(s1, "1"), movie(s1, "2"), movie(s1, "1")],
            },
            &mut fx,
        );
        let Some(DeckEffect::DeliverItems(first)) = fx.pop() else {
            panic!("expected DeliverItems");
        };
        assert_eq!(first.len(), 2);

        // Request next page -> SpawnPage -> PageCompleted restores unconsumed candidates and dedups.
        deck.step(DeckEvent::RequestFetch { now: 1500, seed: 11 }, &mut fx);
        let Some(DeckEffect::SpawnPage {
            generation,
            candidates,
            ..
        }) = fx.pop()
        else {
            panic!("expected SpawnPage");
        };
        assert_eq!(generation, gen1);
        assert_eq!(candidates, vec![all_pages[1]]);

        deck.step(
            DeckEvent::PageCompleted {
                generation: gen1,
                now: 2000,
                unconsumed: vec![all_pages[0]],
                items: vec![movie(s1, "2"), movie(s1, "3")],
            },
            &mut fx,
        );
        let Some(DeckEffect::DeliverItems(second)) = fx.pop() else {
            panic!("expected DeliverItems");
        };
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].rk, "3");

        // SpawnFailed while FetchingPage restores candidates and enters backoff until RETRY_BACKOFF_MS.
        deck.step(DeckEvent::RequestFetch { now: 2500, seed: 13 }, &mut fx);
        assert!(matches!(fx.pop(), Some(DeckEffect::SpawnPage { .. })));
        deck.step(
            DeckEvent::SpawnFailed {
                generation: gen1,
                now: 2500,
            },
            &mut fx,
        );
        assert!(fx.is_empty());
        // Still inside backoff -> no effect.
        deck.step(
            DeckEvent::RequestFetch {
                now: 2500 + RETRY_BACKOFF_MS - 1,
                seed: 15,
            },
            &mut fx,
        );
        assert!(fx.is_empty());
        // Backoff elapsed -> re-dispatches the restored candidate.
        deck.step(
            DeckEvent::RequestFetch {
                now: 2500 + RETRY_BACKOFF_MS,
                seed: 17,
            },
            &mut fx,
        );
        let Some(DeckEffect::SpawnPage { candidates, .. }) = fx.pop() else {
            panic!("expected restored SpawnPage");
        };
        assert_eq!(candidates, vec![all_pages[0]]);

        // Scope change while in flight emits CancelInFlight and bumps generation so stale replies drop.
        deck.step(
            DeckEvent::SyncScope {
                scope: DeckScope {
                    profile_scope: 2,
                    roster_gen: 1,
                    targets: vec![(s1, 1)],
                },
            },
            &mut fx,
        );
        assert!(matches!(fx.as_slice(), [DeckEffect::CancelInFlight]));
        fx.clear();

        deck.step(
            DeckEvent::PageCompleted {
                generation: gen1,
                now: 20_000,
                unconsumed: vec![],
                items: vec![movie(s1, "4")],
            },
            &mut fx,
        );
        assert!(fx.is_empty());
        // New scope starts fresh with SpawnProbe.
        deck.step(DeckEvent::RequestFetch { now: 20_001, seed: 19 }, &mut fx);
        assert!(matches!(
            fx.pop(),
            Some(DeckEffect::SpawnProbe { generation, .. }) if generation != gen1
        ));
    }
}
