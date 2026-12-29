use super::*;

fn photo(uuid: &str, tags: &[&str]) -> PhotoIn {
    PhotoIn { uuid: uuid.into(), tags: tags.iter().map(|t| t.to_string()).collect(), ..Default::default() }
}

/// Three photos, all with copies; the second has a face (id 7) the catalog calls Mila.
fn review() -> Review {
    let mut second = photo("b", &["Tree"]);
    second.faces = vec![FaceIn { face: 7, rect: [0.1, 0.2, 0.3, 0.4], name: Some("Mila".into()) }, FaceIn { face: 8, rect: [0.5, 0.2, 0.2, 0.3], name: None }];
    second.owner_stars = 4;
    let mut r = Review::new("Christmas", Allowed::ALL, TvMode::Owner, vec![photo("a", &["Snow", "Tree"]), second, photo("c", &[])]);
    for _ in 0..3 {
        r.settle_next(Copy::Ready(1920, 1280));
    }
    r
}

fn join(r: &mut Review, name: &str) -> u32 {
    r.join(name, 100).unwrap().0
}

// ── Guests ────────────────────────────────────────────────────────────────────

#[test]
fn guests_are_numbered_as_they_join_and_names_do_not_collide() {
    let mut r = review();
    assert_eq!(r.join("Anna", 10).unwrap(), (1, Change::Joined { guest: 1, name: "Anna".into(), at: 10 }));
    assert_eq!(join(&mut r, "Tom"), 2);
    assert_eq!(join(&mut r, "anna"), 3);
    assert_eq!(r.guests()[2].name, "anna (2)");
    assert_eq!(join(&mut r, " Anna "), 4);
    assert_eq!(r.guests()[3].name, "Anna (3)");
    assert_eq!(r.join("\u{202E}", 10), Err(Refusal::BadText));
    assert_eq!(r.join(&"n".repeat(25), 10), Err(Refusal::BadText));
}

#[test]
fn the_room_is_full_at_the_limit() {
    let mut r = review();
    for i in 0..rules::MAX_GUESTS {
        join(&mut r, &format!("G{i}"));
    }
    assert_eq!(r.join("One more", 10), Err(Refusal::Full));
    // Removing one makes room for one.
    r.remove(1).unwrap();
    assert!(r.join("One more", 10).is_ok());
    assert_eq!(r.join("And another", 10), Err(Refusal::Full));
}

/// Whoever fills the room with made-up guests must not close it for good: once the owner
/// has removed them there is room again, however many there were.
#[test]
fn removed_guests_do_not_use_up_the_room() {
    let mut r = review();
    for round in 0..6 {
        for i in 0..rules::MAX_GUESTS {
            let number = r.join(&format!("G{i}"), 10).unwrap_or_else(|e| panic!("round {round}, guest {i}: {e:?}")).0;
            assert_eq!(number as usize, round * rules::MAX_GUESTS + i + 1, "numbers are never given twice");
        }
        assert_eq!(r.join("One more", 10), Err(Refusal::Full));
        for guest in r.guests().to_vec() {
            if !guest.removed {
                r.remove(guest.number).unwrap();
            }
        }
    }
    assert!(r.join("Anna", 10).is_ok());
}

#[test]
fn someone_who_did_not_join_can_do_nothing() {
    let mut r = review();
    assert_eq!(r.act(1, Action::Pick { photo: 0, on: true }, 1), Err(Refusal::NoSuchGuest));
    assert_eq!(r.act(0, Action::Pick { photo: 0, on: true }, 1), Err(Refusal::NoSuchGuest));
    assert_eq!(r.phone(9, 0).unwrap_err(), Refusal::NoSuchGuest);
}

#[test]
fn removing_a_guest_takes_everything_they_entered() {
    let mut r = review();
    let (anna, tom) = (join(&mut r, "Anna"), join(&mut r, "Tom"));
    for guest in [anna, tom] {
        r.act(guest, Action::Pick { photo: 0, on: true }, 1).unwrap();
        r.act(guest, Action::Stars { photo: 0, stars: 5 }, 1).unwrap();
        r.act(guest, Action::Name { photo: 1, face: 8, name: "Jonas".into() }, 1).unwrap();
    }
    r.act(tom, Action::Tag { photo: 0, text: "rude word".into(), on: true }, 1).unwrap();
    assert!(r.phone(anna, 3).unwrap().chips.contains(&"rude word".to_string()));

    assert_eq!(r.remove(tom), Ok(Change::Removed { guest: tom }));
    assert_eq!(r.picked_by(0), [anna]);
    assert_eq!(r.stars_of(0), [(anna, 5)]);
    assert_eq!(r.suggested(0), []);
    assert_eq!(r.named(1), [(8, "Jonas".to_string(), vec![anna])]);
    assert!(!r.phone(anna, 3).unwrap().chips.contains(&"rude word".to_string()), "nobody is offered it any more");
    assert_eq!(r.tv().guests.len(), 1);
    // And they cannot go on.
    assert_eq!(r.act(tom, Action::Pick { photo: 1, on: true }, 2), Err(Refusal::Removed));
    assert_eq!(r.phone(tom, 0).unwrap_err(), Refusal::Removed);
    assert_eq!(r.remove(tom), Err(Refusal::Removed));
    // The number is not given to the next to join.
    assert_eq!(join(&mut r, "Tom"), 3);
}

// ── Picks and stars ───────────────────────────────────────────────────────────

#[test]
fn a_pick_is_kept_with_who_made_it_and_can_be_taken_back() {
    let mut r = review();
    let (anna, tom) = (join(&mut r, "Anna"), join(&mut r, "Tom"));
    assert_eq!(r.act(anna, Action::Pick { photo: 2, on: true }, 5), Ok(Some(Change::Pick { guest: anna, photo: 2, on: true, at: 5 })));
    assert_eq!(r.act(anna, Action::Pick { photo: 2, on: true }, 6), Ok(None), "twice is once");
    r.act(tom, Action::Pick { photo: 2, on: true }, 7).unwrap();
    assert_eq!(r.picked_by(2), [anna, tom]);
    r.act(anna, Action::Pick { photo: 2, on: false }, 8).unwrap();
    assert_eq!(r.picked_by(2), [tom]);
    assert_eq!(r.act(anna, Action::Pick { photo: 3, on: true }, 9), Err(Refusal::NoSuchPhoto));
    assert_eq!(r.act(anna, Action::Pick { photo: usize::MAX, on: true }, 9), Err(Refusal::NoSuchPhoto));
}

#[test]
fn stars_go_from_one_to_five_and_zero_takes_them_back() {
    let mut r = review();
    let anna = join(&mut r, "Anna");
    assert_eq!(r.act(anna, Action::Stars { photo: 0, stars: 6 }, 1), Err(Refusal::BadStars));
    assert_eq!(r.act(anna, Action::Stars { photo: 0, stars: 255 }, 1), Err(Refusal::BadStars));
    r.act(anna, Action::Stars { photo: 0, stars: 3 }, 1).unwrap();
    r.act(anna, Action::Stars { photo: 0, stars: 5 }, 2).unwrap();
    assert_eq!(r.stars_of(0), [(anna, 5)], "one rating a guest and photo");
    assert_eq!(r.act(anna, Action::Stars { photo: 0, stars: 0 }, 3), Ok(Some(Change::Stars { guest: anna, photo: 0, stars: 0, at: 3 })));
    assert_eq!(r.stars_of(0), []);
    assert_eq!(r.act(anna, Action::Stars { photo: 0, stars: 0 }, 4), Ok(None));
}

#[test]
fn what_is_switched_off_is_refused() {
    let off = Allowed { favourite: false, stars: false, tags: false, people: false };
    let mut r = Review::new("", off, TvMode::Owner, vec![photo("a", &["Snow"])]);
    r.settle_next(Copy::Ready(10, 10));
    let anna = join(&mut r, "Anna");
    for action in [
        Action::Pick { photo: 0, on: true },
        Action::Stars { photo: 0, stars: 3 },
        Action::Tag { photo: 0, text: "x".into(), on: true },
        Action::Name { photo: 0, face: 1, name: "x".into() },
    ] {
        assert_eq!(r.act(anna, action, 1), Err(Refusal::NotAllowed));
    }
    let told = r.phone(anna, 0).unwrap();
    assert_eq!(told.chips, Vec::<String>::new(), "no tags to tap when tags are off");
    assert_eq!(r.record(), Record { photos: r.record().photos, ..Default::default() });
}

#[test]
fn allowed_survives_its_text_form() {
    for bits in 0..16u8 {
        let a = Allowed { favourite: bits & 1 != 0, stars: bits & 2 != 0, tags: bits & 4 != 0, people: bits & 8 != 0 };
        assert_eq!(Allowed::from_text(&a.to_text()), a);
    }
    assert_eq!(Allowed::from_text("stars, nonsense"), Allowed { favourite: false, stars: true, tags: false, people: false });
}

// ── Tags ──────────────────────────────────────────────────────────────────────

#[test]
fn guests_are_offered_only_the_tags_on_the_reviewed_photos_and_what_was_suggested() {
    let mut r = review();
    let (anna, tom) = (join(&mut r, "Anna"), join(&mut r, "Tom"));
    assert_eq!(r.phone(anna, 0).unwrap().chips, ["Snow", "Tree"]);
    r.act(tom, Action::Tag { photo: 2, text: "  Oma's  cake ".into(), on: true }, 1).unwrap();
    assert_eq!(r.phone(anna, 3).unwrap().chips, ["Oma's cake", "Snow", "Tree"]);
}

#[test]
fn a_tag_gets_the_spelling_it_was_first_written_with() {
    let mut r = review();
    let (anna, tom) = (join(&mut r, "Anna"), join(&mut r, "Tom"));
    assert_eq!(r.act(anna, Action::Tag { photo: 2, text: "snow".into(), on: true }, 1), Ok(Some(Change::Tag { guest: anna, photo: 2, text: "Snow".into(), on: true, at: 1 })), "the photos' own spelling");
    r.act(anna, Action::Tag { photo: 2, text: "Lametta".into(), on: true }, 1).unwrap();
    r.act(tom, Action::Tag { photo: 2, text: "LAMETTA".into(), on: true }, 1).unwrap();
    assert_eq!(r.suggested(2), [("Lametta".to_string(), vec![anna, tom]), ("Snow".to_string(), vec![anna])]);
    assert_eq!(r.act(anna, Action::Tag { photo: 2, text: "lametta".into(), on: true }, 2), Ok(None), "once a guest and photo");
    // Taking it back: by any spelling.
    assert_eq!(r.act(tom, Action::Tag { photo: 2, text: "lametta".into(), on: false }, 3), Ok(Some(Change::Tag { guest: tom, photo: 2, text: "Lametta".into(), on: false, at: 3 })));
    assert_eq!(r.act(tom, Action::Tag { photo: 2, text: "lametta".into(), on: false }, 3), Ok(None));
    assert_eq!(r.suggested(2)[0], ("Lametta".to_string(), vec![anna]));
}

#[test]
fn a_tag_the_photo_has_is_not_suggested_again() {
    let mut r = review();
    let anna = join(&mut r, "Anna");
    assert_eq!(r.act(anna, Action::Tag { photo: 0, text: "SNOW".into(), on: true }, 1), Err(Refusal::AlreadyThere));
}

#[test]
fn tags_are_limited_a_photo_and_a_guest() {
    let mut r = review();
    let anna = join(&mut r, "Anna");
    for i in 0..rules::TAGS_PER_PHOTO {
        r.act(anna, Action::Tag { photo: 0, text: format!("t{i}"), on: true }, 1).unwrap();
    }
    assert_eq!(r.act(anna, Action::Tag { photo: 0, text: "one more".into(), on: true }, 1), Err(Refusal::TooMany));
    assert!(r.act(anna, Action::Tag { photo: 1, text: "one more".into(), on: true }, 1).is_ok(), "another photo has its own count");
    assert_eq!(r.act(anna, Action::Tag { photo: 1, text: "a/b".into(), on: true }, 1), Ok(Some(Change::Tag { guest: anna, photo: 1, text: "a b".into(), on: true, at: 1 })), "never a level of the tag tree");
    assert_eq!(r.act(anna, Action::Tag { photo: 1, text: "x".repeat(41), on: true }, 1), Err(Refusal::BadText));
    assert_eq!(r.act(anna, Action::Tag { photo: 1, text: "\n".into(), on: true }, 1), Err(Refusal::BadText));
}

/// What a flood of made-up tags can come to is bounded: so many for one guest, and so many
/// different ones in a review, however many guests there are.
#[test]
fn suggested_tags_are_limited_a_guest_and_a_review() {
    assert!(rules::TAGS_PER_GUEST <= 60 && rules::TAGS_PER_REVIEW <= 300);
    let photos: Vec<PhotoIn> = (0..10).map(|i| photo(&format!("p{i}"), &[])).collect();
    let mut r = Review::new("Flood", Allowed::ALL, TvMode::Owner, photos);
    for _ in 0..10 {
        r.settle_next(Copy::Ready(60, 40));
    }
    let tag = |r: &mut Review, guest: u32, n: usize, text: String| r.act(guest, Action::Tag { photo: n % 10, text, on: true }, 1);
    let mut different = 0;
    let mut guest = 0;
    while different < rules::TAGS_PER_REVIEW {
        guest = join(&mut r, &format!("G{guest}"));
        for n in 0..rules::TAGS_PER_GUEST.min(rules::TAGS_PER_REVIEW - different) {
            assert!(tag(&mut r, guest, n, format!("made up {different}")).is_ok(), "guest {guest}, tag {n}");
            different += 1;
        }
    }
    // One guest's own limit.
    let first = 1;
    assert_eq!(tag(&mut r, first, 3, "made up 299".into()), Err(Refusal::TooMany), "a guest who gave {} already", rules::TAGS_PER_GUEST);
    // The review's: a new guest can agree with a tag that is there, and add no new one.
    let late = join(&mut r, "Late");
    assert_eq!(tag(&mut r, late, 0, "something new".into()), Err(Refusal::TooMany));
    assert!(tag(&mut r, late, 0, "MADE UP 17".into()).is_ok());
    assert_eq!(r.phone(late, 10).unwrap().chips.len(), rules::TAGS_PER_REVIEW);
    // Taking one back makes room for one.
    r.act(first, Action::Tag { photo: 0, text: "made up 0".into(), on: false }, 1).unwrap();
    assert!(tag(&mut r, late, 1, "something new".into()).is_ok());
}

// ── Faces ─────────────────────────────────────────────────────────────────────

#[test]
fn a_name_goes_to_a_face_of_that_photo_only() {
    let mut r = review();
    let (anna, tom) = (join(&mut r, "Anna"), join(&mut r, "Tom"));
    assert_eq!(r.act(anna, Action::Name { photo: 0, face: 7, name: "Mila".into() }, 1), Err(Refusal::NoSuchFace), "face 7 is on the second photo");
    assert_eq!(r.act(anna, Action::Name { photo: 1, face: 99, name: "Mila".into() }, 1), Err(Refusal::NoSuchFace));
    r.act(anna, Action::Name { photo: 1, face: 8, name: "Jonas".into() }, 1).unwrap();
    assert_eq!(r.act(tom, Action::Name { photo: 1, face: 8, name: "jonas".into() }, 2), Ok(Some(Change::Name { guest: tom, photo: 1, face: 8, name: Some("Jonas".into()), at: 2 })), "one spelling of one person");
    r.act(tom, Action::Name { photo: 1, face: 8, name: "Lea".into() }, 3).unwrap();
    assert_eq!(r.named(1), [(8, "Jonas".to_string(), vec![anna]), (8, "Lea".to_string(), vec![tom])], "two opinions are two lines");
    assert_eq!(r.act(tom, Action::Name { photo: 1, face: 8, name: " ".into() }, 4), Ok(Some(Change::Name { guest: tom, photo: 1, face: 8, name: None, at: 4 })));
    assert_eq!(r.named(1).len(), 1);
    assert_eq!(r.act(tom, Action::Name { photo: 1, face: 8, name: "a/b".into() }, 5).unwrap(), Some(Change::Name { guest: tom, photo: 1, face: 8, name: Some("a b".into()), at: 5 }));
}

#[test]
fn faces_are_told_only_when_naming_is_allowed() {
    let mut second = photo("b", &[]);
    second.faces = vec![FaceIn { face: 7, rect: [0.1, 0.2, 0.3, 0.4], name: Some("Mila".into()) }];
    let quiet = Allowed { people: false, ..Allowed::ALL };
    let mut r = Review::new("", quiet, TvMode::Owner, vec![second]);
    r.settle_next(Copy::Ready(10, 10));
    let anna = join(&mut r, "Anna");
    assert_eq!(r.phone(anna, 0).unwrap().photos[0].faces, [], "no boxes and no names of the family");
    r.remote(Remote::Begin);
    assert_eq!(r.tv().now.unwrap().photo.faces, []);
}

// ── What a phone is told ──────────────────────────────────────────────────────

#[test]
fn a_phone_is_told_its_own_entries_and_nobody_elses() {
    let mut r = review();
    let (anna, tom) = (join(&mut r, "Anna"), join(&mut r, "Tom"));
    r.act(anna, Action::Pick { photo: 0, on: true }, 1).unwrap();
    r.act(anna, Action::Stars { photo: 2, stars: 4 }, 1).unwrap();
    r.act(tom, Action::Pick { photo: 1, on: true }, 1).unwrap();
    r.act(tom, Action::Tag { photo: 1, text: "Lametta".into(), on: true }, 1).unwrap();
    r.act(tom, Action::Name { photo: 1, face: 8, name: "Jonas".into() }, 1).unwrap();
    let told = r.phone(anna, 0).unwrap();
    assert_eq!(told.mine, [
        Mine { i: 0, pick: true, stars: 0, tags: vec![], names: vec![] },
        Mine { i: 2, pick: false, stars: 4, tags: vec![], names: vec![] },
    ]);
    assert_eq!(r.phone(tom, 0).unwrap().mine, [Mine { i: 1, pick: true, stars: 0, tags: vec!["Lametta".into()], names: vec![(8, "Jonas".into())] }]);
    let json = serde_json::to_string(&told).unwrap();
    assert!(!json.contains("Jonas") && !json.contains("\"uuid\"") && !json.contains("owner"), "{json}");
    assert_eq!(told.you, "Anna");
    assert_eq!(told.results, [], "no results before the results round");
}

#[test]
fn a_phone_gets_each_photo_once_as_the_copies_are_made() {
    let mut r = Review::new("", Allowed::ALL, TvMode::Owner, vec![photo("a", &[]), photo("b", &[]), photo("c", &[])]);
    let anna = join(&mut r, "Anna");
    assert_eq!(r.phone(anna, 0).unwrap().photos, []);
    let shared = r.shared();
    r.settle_next(Copy::Ready(1920, 1080));
    r.settle_next(Copy::Missing);
    assert!(r.shared() > shared, "phones are woken for a new copy");
    let told = r.phone(anna, 0).unwrap();
    assert_eq!(told.photos.iter().map(|p| (p.i, p.state, p.w)).collect::<Vec<_>>(), [(0, 1, 1920), (1, 2, 0)]);
    assert_eq!((told.settled, told.total), (2, 3));
    assert_eq!(r.phone(anna, 2).unwrap().photos, [], "it has those");
    r.settle_next(Copy::Ready(800, 1200));
    assert_eq!(r.phone(anna, 2).unwrap().photos.iter().map(|p| p.i).collect::<Vec<_>>(), [2]);
    assert_eq!(r.phone(anna, 99).unwrap().photos, [], "a made-up count gets nothing");
    r.settle_next(Copy::Ready(1, 1));
    assert_eq!(r.settled(), 3, "no more copies than photos");
}

#[test]
fn one_guests_swipe_does_not_wake_the_other_phones() {
    let mut r = review();
    let (anna, _tom) = (join(&mut r, "Anna"), join(&mut r, "Tom"));
    let (shared, version) = (r.shared(), r.version());
    r.act(anna, Action::Look { photo: 2 }, 1).unwrap();
    r.act(anna, Action::Pick { photo: 2, on: true }, 1).unwrap();
    r.act(anna, Action::Stars { photo: 2, stars: 5 }, 1).unwrap();
    assert_eq!(r.shared(), shared);
    assert_eq!(r.version(), version + 3, "the TV and the owner hear of each");
    r.act(anna, Action::Tag { photo: 2, text: "new".into(), on: true }, 1).unwrap();
    assert_eq!(r.shared(), shared + 1, "a new tag to tap is for everyone");
}

// ── The TV ────────────────────────────────────────────────────────────────────

#[test]
fn the_tv_starts_with_the_lobby_and_follows_the_owners_remote() {
    let mut r = review();
    join(&mut r, "Anna");
    let tv = r.tv();
    assert_eq!((tv.phase, tv.now.is_none(), tv.guests.len()), ("lobby", true, 1));
    r.remote(Remote::Begin);
    assert_eq!(r.tv().now.unwrap().photo.i, 0);
    r.remote(Remote::Next);
    r.remote(Remote::Next);
    r.remote(Remote::Next);
    assert_eq!(r.tv_photo(), 2, "it stays on the last");
    r.remote(Remote::Previous);
    assert_eq!(r.tv_photo(), 1);
    r.remote(Remote::Show(99));
    assert_eq!(r.tv_photo(), 2);
    r.remote(Remote::Show(0));
    r.remote(Remote::Previous);
    assert_eq!(r.tv_photo(), 0);
    let version = r.version();
    r.remote(Remote::Previous);
    assert_eq!(r.version(), version, "nothing moved, nobody is woken");
}

#[test]
fn a_following_tv_shows_what_most_guests_look_at() {
    let mut r = Review::new("", Allowed::ALL, TvMode::Follow, vec![photo("a", &[]), photo("b", &[]), photo("c", &[])]);
    let guests: Vec<u32> = ["Anna", "Tom", "Mila"].iter().map(|n| join(&mut r, n)).collect();
    assert_eq!(r.act(guests[0], Action::Look { photo: 2 }, 1), Err(Refusal::NoSuchPhoto), "no copy yet: nobody can be looking at it");
    for _ in 0..3 {
        r.settle_next(Copy::Ready(1, 1));
    }
    r.remote(Remote::Show(1));
    assert_eq!(r.tv_photo(), 1, "the owner's choice until someone looks");
    r.act(guests[0], Action::Look { photo: 2 }, 1).unwrap();
    assert_eq!(r.tv_photo(), 2);
    r.act(guests[1], Action::Look { photo: 0 }, 1).unwrap();
    assert_eq!(r.tv_photo(), 0, "of equals the earlier photo");
    let shared = r.shared();
    r.act(guests[2], Action::Look { photo: 2 }, 1).unwrap();
    assert_eq!(r.tv_photo(), 2);
    assert_eq!(r.shared(), shared + 1, "the phones hear that the TV moved");
    r.remove(guests[0]).unwrap();
    assert_eq!(r.tv_photo(), 0, "a removed guest no longer counts");
}

#[test]
fn the_tv_shows_who_picked_and_the_tags_as_they_come_in() {
    let mut r = review();
    let (anna, tom) = (join(&mut r, "Anna"), join(&mut r, "Tom"));
    r.remote(Remote::Begin);
    r.act(tom, Action::Pick { photo: 0, on: true }, 1).unwrap();
    r.act(anna, Action::Tag { photo: 0, text: "Lametta".into(), on: true }, 1).unwrap();
    let now = r.tv().now.unwrap();
    assert_eq!(now.picked, [tom]);
    assert_eq!(now.suggested, [TagTold { text: "Lametta".into(), by: vec![anna] }]);
    assert_eq!(now.photo.tags, ["Snow", "Tree"]);
}

#[test]
fn the_average_shows_only_when_everyone_has_rated_or_in_the_results() {
    let mut r = review();
    let (anna, tom) = (join(&mut r, "Anna"), join(&mut r, "Tom"));
    r.remote(Remote::Begin);
    assert_eq!(r.tv_average(0), None, "nobody rated");
    r.act(anna, Action::Stars { photo: 0, stars: 5 }, 1).unwrap();
    assert_eq!(r.tv_average(0), None, "Tom has not: he would see what Anna gave");
    assert_eq!(r.tv().now.unwrap().rated, 1, "but that one of two has, yes");
    r.act(tom, Action::Stars { photo: 0, stars: 2 }, 1).unwrap();
    assert_eq!(r.tv_average(0), Some(3.5));
    let mila = join(&mut r, "Mila");
    assert_eq!(r.tv_average(0), None, "someone new in the room has not rated");
    r.remove(mila).unwrap();
    assert_eq!(r.tv_average(0), Some(3.5));
    // In the results every average shows.
    r.act(anna, Action::Stars { photo: 2, stars: 4 }, 1).unwrap();
    assert_eq!(r.tv_average(2), None);
    r.remote(Remote::Results);
    assert_eq!(r.tv_average(2), Some(4.0));
}

#[test]
fn an_empty_room_shows_no_average() {
    let mut r = review();
    r.remote(Remote::Begin);
    assert_eq!(r.tv_average(0), None);
}

// ── The results ───────────────────────────────────────────────────────────────

#[test]
fn results_are_most_chosen_first_then_better_rated_then_earlier() {
    let mut photos: Vec<PhotoIn> = ["a", "b", "c", "d", "e"].iter().map(|u| photo(u, &[])).collect();
    photos[0].label = Some("first".into());
    let mut r = Review::new("", Allowed::ALL, TvMode::Owner, photos);
    for copy in [Copy::Ready(1, 1), Copy::Ready(1, 1), Copy::Missing, Copy::Ready(1, 1), Copy::Ready(1, 1)] {
        r.settle_next(copy);
    }
    let (anna, tom) = (join(&mut r, "Anna"), join(&mut r, "Tom"));
    r.act(anna, Action::Pick { photo: 3, on: true }, 1).unwrap();
    r.act(tom, Action::Pick { photo: 3, on: true }, 1).unwrap();
    r.act(anna, Action::Pick { photo: 1, on: true }, 1).unwrap();
    r.act(tom, Action::Pick { photo: 4, on: true }, 1).unwrap();
    r.act(tom, Action::Stars { photo: 4, stars: 5 }, 1).unwrap();
    r.act(tom, Action::Stars { photo: 1, stars: 2 }, 1).unwrap();
    r.act(anna, Action::Pick { photo: 2, on: true }, 1).unwrap_err();
    let order: Vec<usize> = r.results().iter().map(|row| row.photo).collect();
    assert_eq!(order, [3, 4, 1], "not the photo without a copy, and not the one nobody chose or rated");
    r.act(anna, Action::Stars { photo: 0, stars: 3 }, 1).unwrap();
    let order: Vec<usize> = r.results().iter().map(|row| row.photo).collect();
    assert_eq!(order, [3, 4, 1, 0], "rated by someone: last");
    assert_eq!(r.results()[0].by, [anna, tom]);

    r.remote(Remote::Results);
    let tv = r.tv();
    assert_eq!((tv.phase, tv.rank, tv.now.is_none()), ("results", None, true));
    assert_eq!(tv.results.iter().map(|row| row.i).collect::<Vec<_>>(), [3, 4, 1, 0]);
    assert_eq!(r.phone(anna, 5).unwrap().results.len(), 4, "the phones get the results too");
    r.remote(Remote::Next);
    assert_eq!((r.tv().rank, r.tv().now.unwrap().photo.i), (Some(0), 3), "then one at a time, the winner first");
    r.remote(Remote::Next);
    assert_eq!(r.tv().now.unwrap().photo.i, 4);
    for _ in 0..9 {
        r.remote(Remote::Next);
    }
    assert_eq!((r.tv().rank, r.tv().now.unwrap().photo.i), (Some(3), 0), "the last place is the end");
    for _ in 0..4 {
        r.remote(Remote::Previous);
    }
    assert_eq!(r.tv().rank, None, "back to the overview");
    r.remote(Remote::Photos);
    assert_eq!(r.tv().phase, "showing");
}

// ── What the owner is offered ─────────────────────────────────────────────────

#[test]
fn proposals_gather_who_said_what() {
    let mut r = review();
    let (anna, tom, mila) = (join(&mut r, "Anna"), join(&mut r, "Tom"), join(&mut r, "Mila"));
    r.act(anna, Action::Tag { photo: 2, text: "Lametta".into(), on: true }, 1).unwrap();
    r.act(tom, Action::Tag { photo: 2, text: "lametta".into(), on: true }, 1).unwrap();
    r.act(tom, Action::Tag { photo: 2, text: "Snow".into(), on: true }, 1).unwrap();
    r.act(anna, Action::Name { photo: 1, face: 8, name: "Jonas".into() }, 1).unwrap();
    r.act(tom, Action::Name { photo: 1, face: 8, name: "Jonas".into() }, 1).unwrap();
    r.act(mila, Action::Name { photo: 1, face: 8, name: "Lea".into() }, 1).unwrap();
    r.act(mila, Action::Name { photo: 1, face: 7, name: "mila".into() }, 1).unwrap();
    r.act(anna, Action::Stars { photo: 0, stars: 5 }, 1).unwrap();
    r.act(tom, Action::Stars { photo: 0, stars: 4 }, 1).unwrap();
    r.act(mila, Action::Stars { photo: 1, stars: 2 }, 1).unwrap();
    r.act(anna, Action::Pick { photo: 2, on: true }, 1).unwrap();
    r.act(tom, Action::Pick { photo: 2, on: true }, 1).unwrap();
    r.act(mila, Action::Pick { photo: 0, on: true }, 1).unwrap();

    let p = proposals(&r.record());
    assert_eq!(p.tags, [
        TagProposal { photo: 2, text: "Lametta".into(), by: vec![anna, tom] },
        TagProposal { photo: 2, text: "Snow".into(), by: vec![tom] },
    ]);
    assert_eq!(p.names, [
        NameProposal { photo: 1, face: 8, name: "Jonas".into(), by: vec![anna, tom], current: None },
        NameProposal { photo: 1, face: 8, name: "Lea".into(), by: vec![mila], current: None },
    ], "the name the face has (Mila, face 7) is not offered again");
    assert_eq!(p.ratings.len(), 2);
    assert_eq!((p.ratings[0].photo, p.ratings[0].average, p.ratings[0].rounded, p.ratings[0].open()), (0, 4.5, 5, true));
    assert!(p.ratings[0].offers(5) && p.ratings[0].offers(4) && !p.ratings[0].offers(3));
    assert_eq!((p.ratings[1].photo, p.ratings[1].owner, p.ratings[1].open()), (1, 4, false), "the owner rated the second photo: it keeps that");
    assert_eq!(p.picks, [PickTally { photo: 2, by: vec![anna, tom] }, PickTally { photo: 0, by: vec![mila] }]);
    assert_eq!(p.picked_by_at_least(2), [2]);
    assert_eq!(p.picked_by_at_least(0), [2, 0], "at least one");
    assert!(!p.is_empty());
}

#[test]
fn a_record_from_elsewhere_is_read_with_care() {
    // As it is read back from the tables: places and faces that are not there are left out.
    let record = Record {
        photos: vec![RecordPhoto { tags: vec!["Snow".into()], faces: vec![(7, None)], owner_stars: 0 }],
        picks: vec![(1, 0), (1, 5)],
        stars: vec![(1, 0, 9), (1, 0, 0), (2, 7, 3)],
        tags: vec![(1, 0, "snow".into()), (1, 3, "x".into())],
        names: vec![(1, 0, 8, "x".into()), (1, 2, 7, "x".into())],
    };
    let p = proposals(&record);
    assert_eq!((p.tags.len(), p.names.len(), p.ratings.len()), (0, 0, 0));
    assert_eq!(p.picks, [PickTally { photo: 0, by: vec![1] }]);
    assert!(proposals(&Record::default()).is_empty());
}

#[test]
fn the_average_rounds_a_half_up() {
    assert_eq!([1.0, 1.4, 1.5, 2.49, 3.5, 4.5, 4.99, 5.0].map(rounded_stars), [1, 1, 2, 2, 4, 5, 5, 5]);
}

#[test]
fn a_review_takes_no_more_photos_than_the_limit() {
    let photos = (0..rules::MAX_PHOTOS + 5).map(|i| photo(&i.to_string(), &[])).collect();
    assert_eq!(Review::new("", Allowed::ALL, TvMode::Owner, photos).len(), rules::MAX_PHOTOS);
}
