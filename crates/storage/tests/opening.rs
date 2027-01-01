//! Opening a store when the power goes out, a flush fails or the disk is full, at
//! every step, and again at some steps of the next two. A model of the drive keeps
//! what can be read apart from what can be on it.
#![expect(clippy::unwrap_used, reason = "test helpers")]

include!("cases/storage_opening_model.rs");

/// Finds the stopping points itself: each change that an opening makes to `log`,
/// `log.new`, `pages` and the names in the store's directory, each in every way of
/// [`plans`]; then the same for the opening after it, then one of a third. One place
/// behind the last change is tried too, where the opening is not stopped. Of the
/// second ones it takes every 216th, from a place that a fixed seed picks for each
/// first one. OPENING_STEP=1 takes them all; so do nine runs with OPENING_STEP=9 and
/// OPENING_FROM=0 to 8. The seed also picks the third one and what a power loss leaves.
/// Every kind of change must come up as a third one.
#[test]
fn an_opening_stopped_anywhere_keeps_every_confirmed_save() {
    let step = std::env::var("OPENING_STEP").map_or(216, |step| step.parse().unwrap());
    let from = std::env::var("OPENING_FROM").map(|from| from.parse().unwrap());
    // Otherwise some second ones would be left out without a word.
    assert!(step > 0 && from.as_ref().map_or(true, |from| *from < step));
    let thirds = Mutex::new(BTreeMap::new());
    from_every_start("stops", |place, name, start| {
        let seed = name.len() as u64;
        println!("{name}: seed {seed}");
        let mut rng = Rng(seed);
        let count = |world: &World| {
            let mut world = place.start(world);
            place.open(&mut world, Plan::Nothing).1.changes
        };
        let (mut tried, changes) = (0, count(start));
        for (i, first) in (0..=changes).flat_map(|i| plans(i).map(|plan| (i, plan))) {
            let mut once = place.start(start);
            let hit = place.open(&mut once, first).1.hit;
            assert_eq!(hit, i < changes, "{name}, {first:?}");
            still_works(place, &mut place.start(&once), &mut rng);
            let changes = count(&once);
            let from = from.clone().unwrap_or_else(|_| rng.below(step));
            let seconds = (0..=changes).flat_map(|i| plans(i).map(|plan| (i, plan)));
            for (i, second) in seconds.skip(from).step_by(step) {
                let mut world = place.start(&once);
                let hit = place.open(&mut world, second).1.hit;
                assert_eq!(hit, i < changes, "{name}, {first:?}, {second:?}");
                let changes = count(&world);
                let third = rng.below(changes + 1);
                world.drive.put(&place.dir);
                let plan = plans(third)[rng.below(9)];
                let seen = place.open(&mut world, plan).1;
                assert_eq!(
                    seen.hit,
                    third < changes,
                    "{name}, {first:?}, {second:?}, {plan:?}"
                );
                if seen.hit {
                    let mut thirds = thirds.lock().unwrap();
                    *thirds.entry(seen.ops[third].clone()).or_insert(0) += 1;
                }
                still_works(place, &mut world, &mut rng);
                tried += 1;
            }
        }
        println!("{name}: {changes} changes, {tried} ways tried");
        assert!(tried > 0, "{name}: no second opening was tried");
    });
    let thirds = thirds.into_inner().unwrap();
    println!("stopped in a third opening: {thirds:?}");
    for kind in [
        "Create", "Remove", "Write", "SetLen", "Flush", "Rename", "FlushDir",
    ] {
        let hit = thirds.keys().any(|op| op.split(' ').next() == Some(kind));
        assert!(hit, "no third opening was stopped at {kind}");
    }
}

/// Long lives, drawn from a seed: saves, openings and planned errors in between.
#[test]
fn a_store_keeps_every_confirmed_save_whatever_happens() {
    // Set OPENING_SEED to the number of a failed run to see it again.
    let seed = std::env::var("OPENING_SEED").map_or_else(
        |_| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64
        },
        |seed| seed.parse().unwrap(),
    );
    println!("seed {seed}");
    std::thread::scope(|scope| {
        for part in 0..4 {
            scope.spawn(move || {
                let mut rng = Rng(seed.wrapping_add(part));
                let (place, empty) = Place::new(&format!("life-{part}"));
                for _ in 0..60 {
                    let mut world = place.start(&empty);
                    world.drive.rng = Rng(rng.next());
                    for _ in 0..25 {
                        live(&place, &mut world, &mut rng);
                    }
                    still_works(&place, &mut world, &mut rng);
                }
            });
        }
    });
}

/// One opening and up to five saves. About every second time something is planned to
/// go wrong, at a change that may not come.
fn live(place: &Place, world: &mut World, rng: &mut Rng) {
    let plan = |rng: &mut Rng, most: usize| {
        if rng.below(2) == 0 {
            return Plan::Nothing;
        }
        let change = rng.below(most);
        plans(change)[rng.below(9)]
    };
    let Some(mut session) = place.open(world, plan(rng, 30)).0 else {
        return;
    };
    for _ in 0..rng.below(6) {
        let most = if rng.below(8) == 0 { 24 } else { 6 };
        let size = 1 + rng.below(most) as u32;
        let some = 1 + rng.below(size as usize);
        let pages: BTreeSet<u32> = (0..some)
            .map(|_| 1 + rng.below(size as usize) as u32)
            .collect();
        let pages: Vec<u32> = pages.into_iter().collect();
        let plan = plan(rng, 12);
        let seen = place.save(world, &mut session, (size, &pages), plan);
        // After a loss, also one after the last change, the files are other ones.
        if seen.hit || matches!(plan, Plan::Loss(..)) {
            return;
        }
        assert_eq!(state(&session), world.known, "{:#?}", world.trace);
    }
}

/// Each number of blocks that is too few: the error says so, up to three times in a
/// row (a try may use what the one before it got), nothing adds up, and with room the
/// store is as it was. Blocks as the model counts them; a file system needs its own too.
#[test]
fn a_full_disk_while_opening_costs_nothing_and_takes_no_more_room() {
    from_every_start("full", |place, name, start| {
        let mut world = place.start(start);
        let (session, seen) = place.open(&mut world, Plan::Nothing);
        let (expected, clean) = (state(&session.unwrap()), seen.in_place == 0);
        // Blocks of `pages` that were holes, and of the saves in the log.
        let pages = expected.1.len();
        let mut log = start.clone();
        let log = log.drive.file("log").len.read - FRONT / BLOCK;
        let most = 5 + log + pages;
        for room in 0.. {
            assert!(room <= most, "{name}: does not open with {most} blocks");
            let mut world = place.start(start);
            let before = world.drive.room();
            let mut opened = false;
            for _ in 0..3 {
                let free = (before + room).saturating_sub(world.drive.room());
                if let Some(session) = place.open(&mut world, Plan::Room(free)).0 {
                    assert_eq!(state(&session), expected, "{name}, room {room}");
                    opened = true;
                    break;
                }
                assert!(world.drive.names["log.new"].read.is_none());
                assert!(world.drive.room() <= before + pages.min(room));
            }
            if opened {
                println!("{name}: opens with {room} blocks");
                assert!(if clean { room == 0 } else { room >= 4 });
                break;
            }
            let session = place.open(&mut world, Plan::Nothing).0.unwrap();
            assert_eq!(state(&session), expected, "{name}, room {room}");
        }
    });
}

/// Also a flush or a rename can find the disk full. Three openings in a row fail at
/// the change with the same number, if they get that far, then there is room.
#[test]
fn a_full_disk_at_any_change_costs_nothing() {
    from_every_start("full-at", |place, name, start| {
        let mut world = place.start(start);
        let before = world.drive.room();
        let (session, seen) = place.open(&mut world, Plan::Nothing);
        let expected = state(&session.unwrap());
        let pages = expected.1.len();
        let log = start.clone().drive.file("log").len.read;
        assert!(seen.changes >= 2);
        for change in 0..seen.changes {
            let mut world = place.start(start);
            for time in 0..3 {
                let (session, seen) = place.open(&mut world, Plan::Full(change));
                assert!(seen.hit || time > 0, "{name}, change {change}");
                assert_eq!(session.is_none(), seen.hit, "{name}, change {change}");
                if let Some(session) = &session {
                    assert_eq!(state(session), expected, "{name}, change {change}");
                }
                assert!(world.drive.names["log.new"].read.is_none());
                assert!(world.drive.room() <= before + log + 5 + pages);
            }
            let session = place.open(&mut world, Plan::Nothing).0.unwrap();
            assert_eq!(state(&session), expected, "{name}, change {change}");
        }
    });
}

/// Two openings fail, each at any change, and no power is lost between them. So
/// what the first one could not flush, like the new name of the log, may come back
/// after the second one.
#[test]
fn a_change_that_comes_back_after_two_failed_openings_costs_nothing() {
    let (place, mut world) = Place::new("back");
    place.go_on(&mut world, (3, &[1, 2, 3]));
    place.go_on(&mut world, (3, &[1, 2]));
    let mut rng = Rng(1);
    let mut look = place.start(&world);
    let changes = place.open(&mut look, Plan::Nothing).1.changes;
    let mut came_back = 0;
    for first in 0..changes {
        let mut once = place.start(&world);
        let plan = Plan::Fail(first, Some(Pick::Old));
        assert!(place.open(&mut once, plan).1.hit);
        let mut look = place.start(&once);
        let changes = place.open(&mut look, Plan::Nothing).1.changes;
        for second in 0..changes {
            for pick in [Pick::Old, Pick::New] {
                let mut twice = place.start(&once);
                let plan = Plan::Fail(second, Some(pick));
                assert!(place.open(&mut twice, plan).1.hit);
                for loss in PICKS {
                    let mut cut = twice.clone();
                    cut.trace.push(format!("power loss, {loss:?}"));
                    cut.drive.power_loss(loss);
                    // The log of the first opening, which the second one did not find.
                    let log = &once.drive.names["log"];
                    let of_first = log.drive.last().unwrap();
                    came_back += u32::from(
                        *of_first != log.read && *of_first == cut.drive.names["log"].read,
                    );
                    let mut cut = place.start(&cut);
                    still_works(&place, &mut cut, &mut rng);
                }
                let mut twice = place.start(&twice);
                still_works(&place, &mut twice, &mut rng);
            }
        }
    }
    assert!(came_back > 0);
}

/// Neither `log` nor `pages` is written, and a left-over `log.new` is removed.
#[test]
fn a_store_with_nothing_to_repair_is_not_written() {
    let (place, empty) = Place::new("read");
    let mut worlds: Vec<World> = starts(&place, &empty).into_iter().map(|s| s.1).collect();
    for world in &mut worlds {
        world.drive.put(&place.dir);
        place.open(world, Plan::Nothing).0.unwrap();
        let left_over = place.dir.join("log.new");
        fs::write(&left_over, "left over").unwrap();
        let (session, seen) = place.open(world, Plan::Nothing);
        session.unwrap();
        assert!(!left_over.exists());
        // The owner's folder is flushed and a left-over `log.new` removed.
        assert_eq!(seen.ops, ["FlushDir names", "Remove log.new"]);
    }
}

/// Cuts the power at each change of an opening, `times` openings in a row, and looks at
/// the store after each. What was not flushed is all old, all new or, where
/// the model allows them, random bytes.
fn cut_openings(place: &Place, start: &World, times: usize) {
    let mut look = place.start(start);
    let changes = place.open(&mut look, Plan::Nothing).1.changes;
    for change in 0..changes {
        for pick in [Pick::Garbage, Pick::Old, Pick::New] {
            let mut world = place.start(start);
            assert!(place.open(&mut world, Plan::Loss(change, pick)).1.hit);
            let opens = place.open(&mut world.clone(), Plan::Nothing).0.is_some();
            assert!(opens || world.may_refuse);
            if times > 1 {
                cut_openings(place, &world, times - 1);
            }
        }
    }
}

/// A last save that is written again over itself can be lost.
#[test]
fn a_power_loss_while_opening_does_not_lose_the_last_save() {
    let (place, mut world) = Place::new("last-save");
    place.go_on(&mut world, (3, &[1, 2, 3]));
    place.go_on(&mut world, (3, &[1, 2]));
    cut_openings(&place, &world, 1);
}

/// The only good slot must not be written again in place.
#[test]
fn a_power_loss_while_opening_next_to_a_damaged_slot_does_not_refuse_the_store() {
    let (place, mut world) = Place::new("slot");
    place.go_on(&mut world, (3, &[1, 2, 3]));
    for slot in [1, 2] {
        let mut world = world.clone();
        world.drive.file("log").blocks[slot] = Doubt::new(Rc::from([0xA5; BLOCK]));
        cut_openings(&place, &world, 1);
    }
}

/// If opening wrote over both, the first one could damage the last save and the
/// second one the save before it, whose pages are all in `pages` by then.
#[test]
fn two_power_losses_while_opening_do_not_mix_the_last_two_saves() {
    let (place, mut world, all) = large_save("two-saves");
    let mut session = place.open(&mut world, Plan::Nothing).0.unwrap();
    let mut older = vec![world.known.clone()];
    for pages in [&[3][..], &[1, 2], &[3]] {
        place.save(&mut world, &mut session, (all, pages), Plan::Nothing);
        older.push(world.known.clone());
    }
    drop(session);
    no_mix(&place, &world, older);
}

/// An opening is stopped while it copies the last save to `pages`. If the next ones
/// wrote over the log, the first power loss could damage the mark, the second one the
/// save before it.
#[test]
fn two_power_losses_while_opening_do_not_mix_a_save_behind_a_mark() {
    let (place, mut world, all) = large_save("mark");
    let older = world.known.clone();
    place.go_on(&mut world, (all, &[1, 2]));
    let copied = place.open(&mut place.start(&world), Plan::Nothing).1.copied;
    let mut world = place.start(&world);
    place.open(&mut world, Plan::Loss(copied.unwrap(), Pick::New));
    no_mix(&place, &world, vec![older]);
}

/// First only a mix fails: an older save as a whole or an error is no mix. Then
/// those fail too.
fn no_mix(place: &Place, start: &World, older: Vec<State>) {
    let lenient = World {
        maybe: older,
        may_refuse: true,
        ..start.clone()
    };
    cut_openings(place, &lenient, 2);
    cut_openings(place, start, 2);
}

/// A store whose one save was larger than the log, so the log no longer has it and
/// opening cannot put its pages back.
fn large_save(name: &str) -> (Place, World, u32) {
    let (place, mut world) = Place::new(name);
    let pages: Vec<u32> = (1..=20).collect();
    place.go_on(&mut world, (20, &pages));
    (place, world, 20)
}

/// The flush of a save fails. Its record cannot be read any more, the length it
/// gave the log can, but only the old one is on disk.
#[test]
fn a_length_that_never_reached_the_disk_does_not_cost_the_next_save() {
    let (place, mut world) = Place::new("length");
    place.go_on(&mut world, (3, &[1, 2, 3]));
    let mut session = place.open(&mut world, Plan::Nothing).0.unwrap();
    // The length, the write, the flush.
    let seen = place.save(&mut world, &mut session, (3, &[1, 2]), Plan::Fail(2, None));
    assert!(seen.hit && seen.ops[2] == "Flush log");
    drop(session);
    let records = FRONT / BLOCK;
    for block in &mut world.drive.file("log").blocks[records..] {
        block.pick(Pick::Old, &mut Rng(0));
    }
    let log = world.drive.file("log");
    assert!(log.len.drive.len() > 1 && log.len.read > log.len.drive[0]);
    world.drive.put(&place.dir);

    let (session, seen) = place.open(&mut world, Plan::Nothing);
    assert_eq!((session.as_ref().unwrap().last(), seen.in_place), (1, 0));
    let change = (3, &[2][..]);
    place.save(&mut world, &mut session.unwrap(), change, Plan::Nothing);
    world.drive.power_loss(Pick::Old);
    world.drive.put(&place.dir);
    let session = place.open(&mut world, Plan::Nothing).0.unwrap();
    assert_eq!(session.last(), 2);
}
