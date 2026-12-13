#![deny(clippy::wildcard_enum_match_arm)]

#[derive(Debug, Clone, PartialEq, Eq)]
enum FollowState {
    Outside,
    Epoch { epoch: i64, chosen: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FollowEvent {
    Room { epoch: i64, media: bool, choice: Option<String>, guest: bool, on_choice: bool, on_chosen: bool },
    Outside,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FollowEffect {
    Open,
    Exit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoomFollow {
    state: FollowState,
}

impl RoomFollow {
    pub(crate) fn new() -> RoomFollow {
        RoomFollow { state: FollowState::Outside }
    }

    pub(crate) fn step(&mut self, event: FollowEvent, effects: &mut Vec<FollowEffect>) {
        self.transition(event, effects);
    }

    pub(crate) fn chosen(&self) -> Option<&str> {
        match &self.state {
            FollowState::Epoch { chosen, .. } => chosen.as_deref(),
            FollowState::Outside => None,
        }
    }

    fn transition(&mut self, event: FollowEvent, effects: &mut Vec<FollowEffect>) {
        match event {
            FollowEvent::Outside => self.state = FollowState::Outside,
            FollowEvent::Room { epoch, media, choice, guest, on_choice, on_chosen } => {
                let kept = match &self.state {
                    FollowState::Epoch { epoch: seen, chosen } if *seen == epoch => chosen.clone(),
                    FollowState::Epoch { chosen: Some(_), .. } => {
                        if guest && !media && on_chosen {
                            effects.push(FollowEffect::Exit);
                        }
                        None
                    }
                    FollowState::Epoch { chosen: None, .. } | FollowState::Outside => None,
                };
                let fresh = choice.filter(|choice| kept.as_ref() != Some(choice));
                if fresh.is_some() && guest && !on_choice {
                    effects.push(FollowEffect::Open);
                }
                self.state = FollowState::Epoch { epoch, chosen: fresh.or(kept) };
            }
        }
    }
}

impl Default for RoomFollow {
    fn default() -> RoomFollow {
        RoomFollow::new()
    }
}

#[cfg(test)]
#[path = "watch_party_follow_tests.rs"]
mod tests;
