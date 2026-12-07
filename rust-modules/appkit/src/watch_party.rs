#![deny(clippy::wildcard_enum_match_arm)]

pub const CLOCK_SLACK_MS: i64 = 250;
pub const CODE_LETTERS: &str = "23456789ABCDEFGHJKMNPQRSTUVWXYZ";
pub const CODE_LENGTH: usize = 6;

pub fn code_from(typed: &str) -> String {
    typed
        .chars()
        .map(|c| c.to_ascii_uppercase())
        .filter(|c| CODE_LETTERS.contains(*c))
        .take(CODE_LENGTH)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Outside,
    Connecting,
    Room,
    Reconnecting,
    Ended(Ending),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    Ended,
    Kicked,
    Expired,
    Replaced,
    Lost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Joining,
    Playing,
    Choosing,
    NotWatching,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub peer: String,
    pub name: String,
    pub you: bool,
    pub host: bool,
    pub status: Option<Status>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Episode {
    pub show: String,
    pub season: Option<i64>,
    pub episode: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomMedia {
    pub title: String,
    pub year: Option<i64>,
    pub episode: Option<Episode>,
    pub duration_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Here {
    #[default]
    NoMedia,
    Looking,
    Watching,
    Away,
    Mismatch { delta_ms: i64 },
    NoCopy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    Create,
    Join,
    Leave,
    End,
    Control,
    Lock,
    MakeHost,
    Accept,
    Decline,
    SearchAgain,
    Notice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NotFound,
    Full,
    Locked,
    InvalidCode,
    RelayFull,
    Unreachable,
    Busy,
    NotAllowed,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failure {
    pub asked: Asked,
    pub refusal: Refusal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchPartyReq {
    Create,
    Join { code: String },
    Leave,
    End,
    EveryoneControls(bool),
    Lock(bool),
    MakeHost { peer: String },
    AcceptMismatch,
    DeclineMismatch,
    SearchAgain,
    AcceptNotice,
}

impl WatchPartyReq {
    pub fn asked(&self) -> Asked {
        match self {
            WatchPartyReq::Create => Asked::Create,
            WatchPartyReq::Join { .. } => Asked::Join,
            WatchPartyReq::Leave => Asked::Leave,
            WatchPartyReq::End => Asked::End,
            WatchPartyReq::EveryoneControls(_) => Asked::Control,
            WatchPartyReq::Lock(_) => Asked::Lock,
            WatchPartyReq::MakeHost { .. } => Asked::MakeHost,
            WatchPartyReq::AcceptMismatch => Asked::Accept,
            WatchPartyReq::DeclineMismatch => Asked::Decline,
            WatchPartyReq::SearchAgain => Asked::SearchAgain,
            WatchPartyReq::AcceptNotice => Asked::Notice,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoomClock {
    pub position_ms: i64,
    pub running: bool,
    pub rate: f64,
    pub at_tick: u32,
}

impl RoomClock {
    pub fn at(&self, tick: u32) -> i64 {
        if !self.running {
            return self.position_ms;
        }
        let elapsed = i64::from(tick.wrapping_sub(self.at_tick));
        self.position_ms.saturating_add((elapsed as f64 * self.rate).round() as i64)
    }

    pub fn same_course(&self, other: &RoomClock) -> bool {
        self.running == other.running && self.rate == other.rate && (self.at(other.at_tick) - other.position_ms).abs() <= CLOCK_SLACK_MS
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PartyView {
    pub phase: Phase,
    pub code: String,
    pub host: bool,
    pub everyone_controls: bool,
    pub locked: bool,
    pub can_control: bool,
    pub people: Vec<Person>,
    pub media: Option<RoomMedia>,
    pub here: Here,
    pub clock: Option<RoomClock>,
    pub waiting_on: Vec<String>,
    pub failure: Option<Failure>,
    pub name: String,
    pub notice_due: bool,
    pub offered: bool,
}

impl PartyView {
    pub fn in_room(&self) -> bool {
        matches!(self.phase, Phase::Room | Phase::Reconnecting)
    }

    pub fn people_in_room(&self) -> Option<usize> {
        self.in_room().then_some(self.people.len())
    }

    pub fn host_name(&self) -> Option<&str> {
        self.people.iter().find(|person| person.host).map(|person| person.name.as_str())
    }

    pub fn carry_from(&mut self, before: &PartyView) {
        if let (Some(now), Some(then)) = (self.clock, before.clock) {
            if then.same_course(&now) {
                self.clock = Some(then);
            }
        }
        if matches!(self.phase, Phase::Ended(_)) && self.code.is_empty() {
            self.code.clone_from(&before.code);
        }
    }
}

#[cfg(test)]
#[path = "watch_party_tests.rs"]
mod tests;
