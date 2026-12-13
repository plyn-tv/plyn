use super::{FollowEffect, FollowEvent, RoomFollow};

const FILM: &str = "m1:11:101";
const NEXT: &str = "m1:12:102";

#[derive(Clone, Copy)]
struct Seen {
    media: bool,
    guest: bool,
    on_choice: bool,
    on_chosen: bool,
}

const GUEST: Seen = Seen { media: true, guest: true, on_choice: false, on_chosen: false };

fn room(epoch: i64, choice: Option<&str>, seen: Seen) -> FollowEvent {
    FollowEvent::Room {
        epoch,
        media: seen.media,
        choice: choice.map(str::to_owned),
        guest: seen.guest,
        on_choice: seen.on_choice,
        on_chosen: seen.on_chosen,
    }
}

fn step(follow: &mut RoomFollow, event: FollowEvent) -> Vec<FollowEffect> {
    let mut effects = Vec::new();
    follow.step(event, &mut effects);
    effects
}

#[test]
fn a_choice_opens_once_in_its_epoch_and_again_in_a_new_one() {
    let mut follow = RoomFollow::new();
    assert_eq!(step(&mut follow, room(2, Some(FILM), GUEST)), [FollowEffect::Open]);
    assert_eq!(follow.chosen(), Some(FILM));
    for _ in 0..100 {
        assert_eq!(step(&mut follow, room(2, Some(FILM), GUEST)), [], "the same epoch and the same reference, as after a reconnect");
    }
    assert_eq!(step(&mut follow, room(3, Some(FILM), GUEST)), [FollowEffect::Open], "a new epoch reopens the same copy");
}

#[test]
fn the_choice_a_new_epoch_clears_opens_the_next_one_when_it_comes() {
    let mut follow = RoomFollow::new();
    step(&mut follow, room(2, Some(FILM), GUEST));
    assert_eq!(step(&mut follow, room(3, None, Seen { on_chosen: true, ..GUEST })), [], "the next episode is still looked for");
    assert_eq!(follow.chosen(), None);
    assert_eq!(step(&mut follow, room(3, Some(NEXT), GUEST)), [FollowEffect::Open]);
}

#[test]
fn a_choice_changed_within_the_epoch_opens_the_new_copy() {
    let mut follow = RoomFollow::new();
    step(&mut follow, room(2, Some(FILM), GUEST));
    assert_eq!(step(&mut follow, room(2, Some(NEXT), GUEST)), [FollowEffect::Open]);
    assert_eq!(step(&mut follow, room(2, None, GUEST)), [], "searching again keeps the copy opened");
    assert_eq!(follow.chosen(), Some(NEXT));
    assert_eq!(step(&mut follow, room(2, Some(NEXT), GUEST)), []);
}

#[test]
fn a_player_already_on_the_choice_or_a_host_spends_it_without_opening() {
    let mut on_it = RoomFollow::new();
    assert_eq!(step(&mut on_it, room(2, Some(FILM), Seen { on_choice: true, ..GUEST })), []);
    assert_eq!(step(&mut on_it, room(2, Some(FILM), GUEST)), [], "leaving the player later does not reopen it");
    let mut host = RoomFollow::new();
    assert_eq!(step(&mut host, room(2, Some(FILM), Seen { guest: false, ..GUEST })), []);
    assert_eq!(step(&mut host, room(2, Some(FILM), GUEST)), [], "a host made guest in the same epoch");
}

#[test]
fn cleared_media_closes_the_player_on_the_room_s_copy_only() {
    let cleared = Seen { media: false, on_chosen: true, ..GUEST };
    let mut follow = RoomFollow::new();
    step(&mut follow, room(2, Some(FILM), GUEST));
    assert_eq!(step(&mut follow, room(3, None, cleared)), [FollowEffect::Exit]);
    assert_eq!(step(&mut follow, room(3, None, cleared)), [], "once, on the new epoch");
    for seen in [Seen { on_chosen: false, ..cleared }, Seen { guest: false, ..cleared }] {
        let mut follow = RoomFollow::new();
        step(&mut follow, room(2, Some(FILM), GUEST));
        assert_eq!(step(&mut follow, room(3, None, seen)), [], "another file, or the host");
    }
    let mut joining = RoomFollow::new();
    assert_eq!(step(&mut joining, room(3, None, cleared)), [], "no epoch followed yet");
}

#[test]
fn leaving_the_room_forgets_what_was_opened() {
    let mut follow = RoomFollow::new();
    step(&mut follow, room(2, Some(FILM), GUEST));
    step(&mut follow, FollowEvent::Outside);
    assert_eq!(follow.chosen(), None);
    assert_eq!(step(&mut follow, room(2, Some(FILM), GUEST)), [FollowEffect::Open]);
}
