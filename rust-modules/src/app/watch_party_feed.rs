#![deny(clippy::wildcard_enum_match_arm)]

use plx_owp::party::{Outcome, PartyEvent, PartyState};

pub(crate) fn outcome_line(call: u64, outcome: &Outcome) -> String {
    let said = match outcome {
        Outcome::Done => "done".to_owned(),
        Outcome::Code(_) => "room ok".to_owned(),
        Outcome::Answer(answer) => format!("answer {answer}"),
        Outcome::Failed(error) => format!("failed: {}", error.code),
    };
    format!("watchparty: call {call} {said}")
}

pub(crate) fn event_line(event: &PartyEvent) -> String {
    let said = match event {
        PartyEvent::Action { kind, by_me, .. } => format!("action {kind}{}", if *by_me { " (mine)" } else { "" }),
        PartyEvent::ParticipantJoined { .. } => "a participant joined".to_owned(),
        PartyEvent::ParticipantLeft { .. } => "a participant left".to_owned(),
        PartyEvent::Error { error } => format!("error {}", error.code),
        PartyEvent::ResolveFailed { .. } => "resolve failed".to_owned(),
        PartyEvent::PlayBlocked { .. } => "play blocked".to_owned(),
        PartyEvent::Ended { reason, error } => {
            format!("ended: {}{}", reason.name(), error.as_ref().map(|error| format!(" ({})", error.code)).unwrap_or_default())
        }
    };
    format!("watchparty: {said}")
}

pub(crate) fn state_line(state: &PartyState) -> String {
    format!("watchparty: {} host={} control={}", state.connection.name(), state.is_host, state.can_control)
}

pub(crate) fn lines(outcomes: &[(u64, Outcome)], events: &[PartyEvent], state: Option<&PartyState>) -> Vec<String> {
    let mut lines: Vec<String> = outcomes.iter().map(|(call, outcome)| outcome_line(*call, outcome)).collect();
    lines.extend(events.iter().map(event_line));
    if !lines.is_empty() {
        lines.extend(state.map(state_line));
    }
    lines
}

#[cfg(test)]
#[path = "watch_party_feed_tests.rs"]
mod tests;
