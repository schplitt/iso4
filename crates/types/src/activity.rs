//! What a child is doing, as a table of fixed size that outlives it: which
//! programs have running work and which one each core thread takes a turn for.
//! The child writes it with plain memory writes, its supervisor reads the bytes
//! once the process is gone. Both sides are here, so they cannot disagree on the
//! layout; opening and mapping is theirs.
//!
//! Words of 8 bytes in the machine's own order: [`MAGIC`], two counters, one
//! word per core thread, then the slots of prefixes and of one-off runs. A slot
//! is a state word (owner and count) and the code hash; a prefix's also has the
//! length of the id and the id.

use std::collections::HashMap;
use std::sync::atomic::{fence, AtomicU64, Ordering};

const MAGIC: u64 = u64::from_be_bytes(*b"iso4act1");
/// Running runs of programs that found no slot.
const MORE_RUNNING: usize = 1;
/// Turns on core threads that have no word.
const MORE_TURNS: usize = 2;
const CORES: usize = 3;
const MAX_CORES: usize = 256;
const SLOTS: usize = CORES + MAX_CORES;
const MAX_PROGRAMS: usize = 256;
const HASH: usize = 1;
const ID_LEN: usize = 3;
const ID: usize = 4;
/// The longest prefix id on the wire.
const MAX_ID_BYTES: usize = 200;
const SLOT_WORDS: usize = ID + MAX_ID_BYTES / 8;
const ONE_OFFS: usize = SLOTS + MAX_PROGRAMS * SLOT_WORDS;
const MAX_ONE_OFFS: usize = 128;
/// No id.
const ONE_OFF_WORDS: usize = ID_LEN;

/// The table's length in words.
pub const WORDS: usize = ONE_OFFS + MAX_ONE_OFFS * ONE_OFF_WORDS;
/// The size of its file; any other size is no table. On Linux it is locked in
/// memory, where some systems allow a process 64 KiB.
pub const BYTES: usize = WORDS * 8;
const _: () = assert!(BYTES <= 64 * 1024);

const COUNT_BITS: u32 = 24;
/// No more than this counts as a number of runs.
const MAX_COUNT: u64 = (1 << COUNT_BITS) - 2;
/// Set in the owner number of a one-off run, in no prefix's.
const ONE_OFF: u64 = 1 << (u64::BITS - COUNT_BITS - 1);
/// The owner whose number does not fit: it has no slot, so its runs count as more
/// and its turns as unavailable.
const NO_SLOT: Owner = Owner(ONE_OFF);
/// A slot whose hash and id are being written.
const BUSY: u64 = u64::MAX;

const fn owner_of(state: u64) -> u64 {
    state >> COUNT_BITS
}

const fn count_of(state: u64) -> u64 {
    state & ((1 << COUNT_BITS) - 1)
}

/// The writer's side. It takes no lock and makes no system call.
#[derive(Clone, Copy, Debug)]
pub struct Activity {
    words: &'static [AtomicU64; WORDS],
}

/// Whose slot it is, and whose turn: a number, never 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner(u64);

impl Owner {
    /// The prefix with this number in this process.
    pub fn prefix(alias: u64) -> Self {
        match alias.checked_add(1) {
            Some(number) if number < ONE_OFF => Self(number),
            _ => NO_SLOT,
        }
    }

    /// The one-off run with this token, which is never 0 and never used again in
    /// this process. Not the code: a part of its hash could be another one's too.
    pub fn one_off(token: u64) -> Self {
        if token < ONE_OFF {
            Self(ONE_OFF | token)
        } else {
            NO_SLOT
        }
    }
}

/// One run in the table until it is dropped.
#[derive(Debug)]
pub struct Running {
    count: &'static AtomicU64,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::Release);
    }
}

impl Activity {
    /// Starts the table in `words`, which must be all zeros.
    pub fn new(words: &'static [AtomicU64; WORDS]) -> Self {
        words[0].store(MAGIC, Ordering::Release);
        Self { words }
    }

    fn count(&self, counter: usize) -> Running {
        let count = &self.words[counter];
        count.fetch_add(1, Ordering::Release);
        Running { count }
    }

    /// A run of the prefix `id` with this code hash. `alias` is the prefix's
    /// number in this process, never used for another one.
    pub fn run(&self, alias: u64, id: &str, hash: &[u8; 16]) -> Running {
        if id.len() > MAX_ID_BYTES {
            return self.count(MORE_RUNNING);
        }
        let (slots, _) = self.words[SLOTS..ONE_OFFS].as_chunks::<SLOT_WORDS>();
        self.claim(slots, Owner::prefix(alias), hash, id)
    }

    /// The one-off run with this token, of code with this hash.
    pub fn one_off(&self, token: u64, hash: &[u8; 16]) -> Running {
        let (slots, _) = self.words[ONE_OFFS..].as_chunks::<ONE_OFF_WORDS>();
        self.claim(slots, Owner::one_off(token), hash, "")
    }

    fn claim<const N: usize>(
        &self,
        slots: &'static [[AtomicU64; N]],
        owner: Owner,
        hash: &[u8; 16],
        id: &str,
    ) -> Running {
        if owner == NO_SLOT {
            return self.count(MORE_RUNNING);
        }
        let home = (owner.0 % slots.len() as u64) as usize;
        // Slots nobody uses now are taken over only once none is empty: until
        // then a program stays readable after its last run.
        let (before, from) = slots.split_at(home);
        for take_over in [false, true] {
            for slot in from.iter().chain(before) {
                if let Some(running) = claim(slot, owner, take_over, hash, id) {
                    return running;
                }
            }
        }
        self.count(MORE_RUNNING)
    }

    /// The core thread `core` begins a turn for this owner.
    pub fn turn_begins(&self, core: usize, owner: Owner) {
        if core >= MAX_CORES {
            self.words[MORE_TURNS].fetch_add(1, Ordering::Release);
            return;
        }
        self.words[CORES + core].store(owner.0, Ordering::Release);
    }

    pub fn turn_ends(&self, core: usize) {
        if core >= MAX_CORES {
            self.words[MORE_TURNS].fetch_sub(1, Ordering::Release);
            return;
        }
        self.words[CORES + core].store(0, Ordering::Release);
    }
}

/// Counts a run in `slot` if it is this owner's or can become it.
fn claim(
    slot: &'static [AtomicU64],
    Owner(owner): Owner,
    take_over: bool,
    hash: &[u8; 16],
    id: &str,
) -> Option<Running> {
    let state = &slot[0];
    let mut seen = state.load(Ordering::Acquire);
    loop {
        // `BUSY` has neither this owner nor the count 0.
        let next = if owner_of(seen) == owner && count_of(seen) < MAX_COUNT {
            seen + 1
        } else if seen == 0 || (take_over && count_of(seen) == 0) {
            BUSY
        } else {
            return None;
        };
        match state.compare_exchange_weak(seen, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) if next == BUSY => break,
            Ok(_) => return Some(Running { count: state }),
            Err(now) => seen = now,
        }
    }
    // Nothing of the new program is there before `BUSY` is.
    fence(Ordering::Release);
    let store = |at: usize, bytes: &[u8]| {
        for (word, chunk) in slot[at..].iter().zip(bytes.chunks(8)) {
            let mut whole = [0; 8];
            whole[..chunk.len()].copy_from_slice(chunk);
            word.store(u64::from_ne_bytes(whole), Ordering::Relaxed);
        }
    };
    store(HASH, hash);
    if let Some(len) = slot.get(ID_LEN) {
        len.store(id.len() as u64, Ordering::Relaxed);
        store(ID, id.as_bytes());
    }
    state.store(owner << COUNT_BITS | 1, Ordering::Release);
    Some(Running { count: state })
}

/// What the table of a dead child says. The child wrote it, so code that
/// escaped the sandbox can have put anything here: never decide from it, and
/// escape the ids before showing them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Those with running work or a turn, in the order of the table.
    pub programs: Vec<Program>,
    /// What the table had no room for.
    pub more: Load,
    /// Entries that were half written, make no sense or contradict another one.
    pub unavailable: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// `None` for one-off code.
    pub id: Option<String>,
    pub hash: [u8; 16],
    pub load: Load,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Load {
    /// Runs admitted and not over, also those that wait.
    pub running: u32,
    /// Core threads in a turn for it.
    pub on_cpu: u32,
}

impl Load {
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }
}

impl Snapshot {
    /// `None` if these bytes are no table.
    pub fn read(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != BYTES {
            return None;
        }
        let (words, _) = bytes.as_chunks();
        let words: Vec<u64> = words.iter().map(|w| u64::from_ne_bytes(*w)).collect();
        if words[0] != MAGIC {
            return None;
        }
        let mut read = Self::default();
        let mut counter = |at: usize| {
            let count = u32::try_from(words[at]).ok();
            let count = count.filter(|n| u64::from(*n) <= MAX_COUNT);
            read.unavailable += u32::from(count.is_none());
            count.unwrap_or(0)
        };
        read.more.running = counter(MORE_RUNNING);
        read.more.on_cpu = counter(MORE_TURNS);

        let (prefixes, _) = words[SLOTS..ONE_OFFS].as_chunks::<SLOT_WORDS>();
        let (one_offs, _) = words[ONE_OFFS..].as_chunks::<ONE_OFF_WORDS>();
        let slots = prefixes.iter().map(|slot| &slot[..]);
        let mut slots: Vec<_> = slots
            .chain(one_offs.iter().map(|slot| &slot[..]))
            .filter(|slot| slot.iter().any(|word| *word != 0))
            .collect();
        let used = slots.len();
        // Its bits would read as the owner number of the highest token.
        slots.retain(|slot| slot[0] != BUSY);
        read.unavailable += (used - slots.len()) as u32;

        // Whose program is known: `None` if any slot of the owner makes no sense,
        // they name different ones, or a one-off run has two. Settled before
        // anything is counted, so the order of the slots does not matter.
        let mut owners: HashMap<u64, Option<Identity>> = HashMap::new();
        for slot in &slots {
            let (owner, identity) = (owner_of(slot[0]), identity(slot));
            owners
                .entry(owner)
                .and_modify(|known| {
                    if owner & ONE_OFF != 0 || *known != identity {
                        *known = None;
                    }
                })
                .or_insert(identity);
        }
        let identity_of = |owner: u64| owners.get(&owner).and_then(Option::as_ref);
        // One program can have several slots: claimed at the same moment, prepared
        // anew, or one per run of one-off code.
        let mut known: HashMap<&Identity, usize> = HashMap::new();
        for slot in &slots {
            let Some(identity) = identity_of(owner_of(slot[0])) else {
                read.unavailable += 1;
                continue;
            };
            let at = *known.entry(identity).or_insert_with(|| {
                read.programs.push(Program {
                    id: identity.0.clone(),
                    hash: identity.1,
                    load: Load::default(),
                });
                read.programs.len() - 1
            });
            read.programs[at].load.running += count_of(slot[0]) as u32;
        }
        for word in words[CORES..SLOTS].iter().filter(|word| **word != 0) {
            match identity_of(*word).and_then(|identity| known.get(identity)) {
                Some(at) => read.programs[*at].load.on_cpu += 1,
                None => read.unavailable += 1,
            }
        }
        read.programs.retain(|program| !program.load.is_none());
        Some(read)
    }
}

/// The id, which one-off code has not, and the code hash.
type Identity = (Option<String>, [u8; 16]);

/// The program in a slot; `None` if no writer leaves a slot like this.
fn identity(slot: &[u64]) -> Option<Identity> {
    let bytes = |words: &[u64]| -> Vec<u8> { words.iter().flat_map(|w| w.to_ne_bytes()).collect() };
    let hash = bytes(&slot[HASH..ID_LEN]).try_into().ok()?;
    let (owner, count) = (owner_of(slot[0]), count_of(slot[0]));
    let Some(len) = slot.get(ID_LEN) else {
        let is_run = owner > ONE_OFF && count <= 1;
        return is_run.then_some((None, hash));
    };
    if !(1..ONE_OFF).contains(&owner) || count > MAX_COUNT {
        return None;
    }
    let mut id = bytes(&slot[ID..]);
    let len = usize::try_from(*len).ok();
    id.truncate(len.filter(|len| (1..=MAX_ID_BYTES).contains(len))?);
    Some((Some(String::from_utf8(id).ok()?), hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Activity {
        let words: Box<[AtomicU64; WORDS]> = Box::new([const { AtomicU64::new(0) }; WORDS]);
        Activity::new(Box::leak(words))
    }

    fn bytes(activity: &Activity) -> Vec<u8> {
        let words = activity.words.iter();
        words
            .flat_map(|w| w.load(Ordering::Relaxed).to_ne_bytes())
            .collect()
    }

    fn read(activity: &Activity) -> Snapshot {
        Snapshot::read(&bytes(activity)).unwrap()
    }

    fn load(running: u32, on_cpu: u32) -> Load {
        Load { running, on_cpu }
    }

    /// One-off code has the id `-` here.
    fn loads(read: &Snapshot) -> Vec<(&str, u8, Load)> {
        let programs = read.programs.iter();
        programs
            .map(|p| (p.id.as_deref().unwrap_or("-"), p.hash[0], p.load))
            .collect()
    }

    /// Where the prefix with this alias gets its slot in an empty table.
    fn slot(alias: usize) -> usize {
        SLOTS + (alias + 1) * SLOT_WORDS
    }

    #[test]
    fn running_work_and_turns_are_there_until_they_end() {
        let table = table();
        assert_eq!(read(&table), Snapshot::default());
        let first = table.run(0, "one", &[1; 16]);
        let again = table.run(0, "one", &[1; 16]);
        let other = table.run(1, "two", &[2; 16]);
        let one_off = table.one_off(7, &[3; 16]);
        let same_code = table.one_off(8, &[3; 16]);
        table.turn_begins(0, Owner::prefix(1));
        table.turn_begins(5, Owner::one_off(8));
        let now = read(&table);
        assert_eq!(
            loads(&now),
            [
                ("one", 1, load(2, 0)),
                ("two", 2, load(1, 1)),
                ("-", 3, load(2, 1))
            ]
        );
        assert_eq!((now.more, now.unavailable), (load(0, 0), 0));
        drop((first, other, one_off, same_code));
        table.turn_ends(5);
        // Its last run is over, but not the turn.
        let now = read(&table);
        assert_eq!(
            loads(&now),
            [("one", 1, load(1, 0)), ("two", 2, load(0, 1))]
        );
        drop(again);
        table.turn_ends(0);
        assert_eq!(read(&table), Snapshot::default());
    }

    #[test]
    fn a_program_prepared_anew_is_one_and_other_code_is_another() {
        let table = table();
        let _runs = [
            table.run(0, "one", &[1; 16]),
            table.run(1, "one", &[1; 16]),
            table.run(2, "one", &[2; 16]),
        ];
        assert_eq!(
            loads(&read(&table)),
            [("one", 1, load(2, 0)), ("one", 2, load(1, 0))]
        );
    }

    #[test]
    fn what_finds_no_place_is_counted() {
        let table = table();
        let all: Vec<_> = (0..MAX_PROGRAMS as u64 + 3)
            .map(|n| table.run(n, &format!("p{n}"), &[0; 16]))
            .collect();
        let too_long = table.run(9_999, &"x".repeat(MAX_ID_BYTES + 1), &[0; 16]);
        let too_high = table.run(u64::MAX, "high", &[0; 16]);
        let one_offs: Vec<_> = (0..MAX_ONE_OFFS as u8 + 2)
            .map(|n| table.one_off(1 + u64::from(n), &[n; 16]))
            .collect();
        let no_number = table.one_off(ONE_OFF, &[0; 16]);
        table.turn_begins(MAX_CORES, Owner::prefix(0));
        let now = read(&table);
        assert_eq!(now.programs.len(), MAX_PROGRAMS + MAX_ONE_OFFS);
        assert_eq!((now.more, now.unavailable), (load(8, 1), 0));
        table.turn_ends(MAX_CORES);
        drop((all, too_long, too_high, one_offs, no_number));
        assert_eq!(read(&table), Snapshot::default());
    }

    #[test]
    fn a_slot_is_taken_over_only_once_none_is_empty() {
        let table = table();
        drop(table.run(0, "first", &[0; 16]));
        let mut runs = vec![table.run(MAX_PROGRAMS as u64, "second", &[0; 16])];
        // Still known: the turn of its last run can outlast the run.
        table.turn_begins(0, Owner::prefix(0));
        let now = read(&table);
        assert_eq!(now.programs.len(), 2);
        runs.extend((1..MAX_PROGRAMS as u64).map(|n| table.run(n, "more", &[0; 16])));
        let now = read(&table);
        assert_eq!((now.more, now.unavailable), (load(0, 0), 1));
        assert!(now
            .programs
            .iter()
            .all(|p| p.id.as_deref() != Some("first")));
    }

    #[test]
    fn versions_whose_hashes_differ_in_the_last_byte_only_stay_apart() {
        let table = table();
        let (one, mut other) = ([0xAB; 16], [0xAB; 16]);
        other[15] = 0xAC;
        let _runs = [
            table.one_off(1, &one),
            table.one_off(2, &other),
            table.one_off(3, &one),
        ];
        table.turn_begins(0, Owner::one_off(2));
        let programs: Vec<_> = read(&table)
            .programs
            .iter()
            .map(|p| (p.hash, p.load))
            .collect();
        assert_eq!(programs, [(one, load(2, 0)), (other, load(1, 1))]);
    }

    #[test]
    fn a_turn_never_names_a_run_that_is_not_its_own() {
        let table = table();
        let last = MAX_ONE_OFFS as u64;
        // Its last turn outlasts the run, whose slot the next one takes over.
        drop(table.one_off(1, &[1; 16]));
        table.turn_begins(0, Owner::one_off(1));
        let mut runs: Vec<_> = (2..=last + 1).map(|n| table.one_off(n, &[2; 16])).collect();
        // One without a slot, and numbers that do not fit.
        runs.push(table.one_off(last + 2, &[1; 16]));
        table.turn_begins(1, Owner::one_off(last + 2));
        table.turn_begins(2, Owner::one_off(ONE_OFF + 2));
        table.turn_begins(3, Owner::prefix(ONE_OFF + 1));
        table.turn_begins(4, Owner::prefix(u64::MAX));
        let now = read(&table);
        assert_eq!(loads(&now), [("-", 2, load(last as u32, 0))]);
        assert_eq!((now.more, now.unavailable), (load(1, 0), 5));
    }

    #[test]
    fn the_longest_id_fits_and_leaves_nothing_in_a_slot_taken_over() {
        let table = table();
        let long = "ä".repeat(MAX_ID_BYTES / 2);
        for n in 0..MAX_PROGRAMS as u64 {
            let run = table.run(n, &long, &[n as u8; 16]);
            assert_eq!(read(&table).programs[0].id.as_ref(), Some(&long));
            drop(run);
        }
        let _run = table.run(MAX_PROGRAMS as u64, "short", &[7; 16]);
        assert_eq!(loads(&read(&table)), [("short", 7, load(1, 0))]);
    }

    #[test]
    fn nothing_but_a_whole_table_is_read() {
        let table = table();
        let whole = bytes(&table);
        assert!(Snapshot::read(&whole).is_some());
        assert_eq!(Snapshot::read(&[]), None);
        assert_eq!(Snapshot::read(&whole[1..]), None);
        assert_eq!(Snapshot::read(&[&whole[..], &[0]].concat()), None);
        // Never mapped by the child.
        assert_eq!(Snapshot::read(&vec![0; BYTES]), None);
        // Whatever is in it, it is read.
        let mut all_ones = vec![0xFF; BYTES];
        all_ones[..8].copy_from_slice(&MAGIC.to_ne_bytes());
        let read = Snapshot::read(&all_ones).unwrap();
        assert_eq!(read.programs, []);
        assert_eq!(
            read.unavailable as usize,
            2 + MAX_CORES + MAX_PROGRAMS + MAX_ONE_OFFS
        );
    }

    #[test]
    fn an_entry_that_is_partial_or_makes_no_sense_is_unavailable() {
        type Damage = fn(&Activity);
        let set = |table: &Activity, at: usize, word: u64| {
            table.words[at].store(word, Ordering::Relaxed);
        };
        let damages: [Damage; 11] = [
            // Died while it wrote the slot.
            |t| t.words[slot(0)].store(BUSY, Ordering::Relaxed),
            |t| t.words[slot(0) + ID_LEN].store(0, Ordering::Relaxed),
            |t| t.words[slot(0) + ID_LEN].store(201, Ordering::Relaxed),
            |t| t.words[slot(0) + ID_LEN].store(u64::MAX, Ordering::Relaxed),
            |t| t.words[slot(0) + ID].store(u64::MAX, Ordering::Relaxed),
            // No owner, with and without a count.
            |t| t.words[slot(0)].store(1, Ordering::Relaxed),
            |t| t.words[slot(0)].store(0, Ordering::Relaxed),
            // More runs than are ever counted, and a one-off run's number.
            |t| t.words[slot(0)].store(1 << COUNT_BITS | (MAX_COUNT + 1), Ordering::Relaxed),
            |t| t.words[slot(0)].store(ONE_OFF << COUNT_BITS | 1, Ordering::Relaxed),
            |t| t.words[slot(0)].store((ONE_OFF | 5) << COUNT_BITS | 1, Ordering::Relaxed),
            // A count below zero.
            |t| t.words[MORE_RUNNING].store(u64::MAX, Ordering::Relaxed),
        ];
        for (n, damage) in damages.into_iter().enumerate() {
            let table = table();
            let _runs = [
                table.run(0, "bad", &[1; 16]),
                table.run(1, "good", &[2; 16]),
            ];
            damage(&table);
            let read = read(&table);
            assert_eq!(read.unavailable, 1, "{n}");
            assert!(loads(&read).contains(&("good", 2, load(1, 0))), "{n}");
        }
        // A core that names no slot, and one whose owner has two programs.
        let table = table();
        let _runs = [table.run(0, "one", &[1; 16]), table.run(1, "two", &[2; 16])];
        set(&table, CORES, 77);
        set(&table, CORES + 1, 1);
        set(&table, slot(1), 1 << COUNT_BITS | 1);
        let read = read(&table);
        // Both cores, and both slots of that owner.
        assert_eq!((loads(&read), read.unavailable), (vec![], 4));
    }

    #[test]
    fn a_one_off_slot_that_no_run_leaves_is_unavailable() {
        let of = |owner: u64, count: u64| owner << COUNT_BITS | count;
        for state in [
            BUSY,
            // Nobody's, a prefix's, no token, and more than the one run. The other
            // run's is in the test of owners in doubt.
            0,
            of(0, 1),
            of(5, 1),
            of(ONE_OFF, 1),
            of(ONE_OFF | 1, 2),
        ] {
            let table = table();
            let _runs = [table.one_off(2, &[2; 16]), table.one_off(3, &[3; 16])];
            let bad = &table.words[ONE_OFFS + 3 * ONE_OFF_WORDS];
            assert_eq!(bad.load(Ordering::Relaxed), of(ONE_OFF | 3, 1));
            bad.store(state, Ordering::Relaxed);
            table.turn_begins(0, Owner::one_off(3));
            let read = read(&table);
            assert_eq!(loads(&read), [("-", 2, load(1, 0))], "{state:#x}");
            // The slot and the turn.
            assert_eq!(read.unavailable, 2, "{state:#x}");
        }
    }

    /// The words of a slot; an id only for a prefix.
    fn slot_words(state: u64, id: &str, hash: u8) -> Vec<u64> {
        let mut words = vec![state, u64::from_ne_bytes([hash; 8])];
        words.push(words[1]);
        if !id.is_empty() {
            words.push(id.len() as u64);
            words.extend(id.bytes().collect::<Vec<_>>().chunks(8).map(|chunk| {
                let mut whole = [0; 8];
                whole[..chunk.len()].copy_from_slice(chunk);
                u64::from_ne_bytes(whole)
            }));
        }
        words
    }

    fn put(table: &Activity, at: usize, words: &[u64]) {
        for (n, word) in words.iter().enumerate() {
            table.words[at + n].store(*word, Ordering::Relaxed);
        }
    }

    #[test]
    fn an_owner_in_doubt_gets_neither_runs_nor_turns_in_any_order() {
        let of = |owner: u64, count: u64| owner << COUNT_BITS | count;
        let (alias, token) = (Owner::prefix(40), Owner::one_off(90));
        let prefix = |count, id, hash| slot_words(of(alias.0, count), id, hash);
        let one_off = |count, hash| slot_words(of(token.0, count), "", hash);
        let nameless = |hash| {
            let mut words = prefix(1, "alpha", hash);
            words[ID_LEN] = 0;
            words
        };
        let (prefixes, one_offs) = ((SLOTS, SLOT_WORDS), (ONE_OFFS, ONE_OFF_WORDS));
        let cases = [
            // Two versions, the same one, and one whose run is over.
            (one_offs, token, one_off(1, 0xA1), one_off(1, 0xB2)),
            (one_offs, token, one_off(1, 0xA1), one_off(1, 0xA1)),
            (one_offs, token, one_off(1, 0xA1), one_off(0, 0xB2)),
            // More than the one run.
            (one_offs, token, one_off(1, 0xA1), one_off(2, 0xB2)),
            (one_offs, token, one_off(2, 0xA1), one_off(2, 0xB2)),
            // Another id, another version, and no id.
            (
                prefixes,
                alias,
                prefix(2, "alpha", 0xA1),
                prefix(3, "beta", 0xA1),
            ),
            (
                prefixes,
                alias,
                prefix(2, "alpha", 0xA1),
                prefix(3, "alpha", 0xB2),
            ),
            (
                prefixes,
                alias,
                prefix(2, "alpha", 0xA1),
                prefix(0, "beta", 0xB2),
            ),
            (prefixes, alias, prefix(2, "alpha", 0xA1), nameless(0xA1)),
            (prefixes, alias, nameless(0xA1), nameless(0xB2)),
        ];
        for (n, ((start, size), owner, one, other)) in cases.into_iter().enumerate() {
            for (first, second) in [(&one, &other), (&other, &one)] {
                let table = table();
                let _runs = [table.run(0, "sound", &[3; 16]), table.one_off(1, &[4; 16])];
                put(&table, start + 20 * size, first);
                put(&table, start + 60 * size, second);
                table.turn_begins(0, owner);
                table.turn_begins(1, Owner::prefix(0));
                let read = read(&table);
                let sound = [("sound", 3, load(1, 1)), ("-", 4, load(1, 0))];
                assert_eq!(loads(&read), sound, "{n}");
                // Both slots and the turn.
                assert_eq!((read.more, read.unavailable), (load(0, 0), 3), "{n}");
            }
        }
        // In the other region: the slot in doubt comes after or before the sound one.
        for (sound, owner, at, bad) in [
            (prefix(1, "alpha", 0xA1), alias, ONE_OFFS, one_off(1, 0xB2)),
            (one_off(1, 0xA1), token, SLOTS, prefix(1, "beta", 0xB2)),
        ] {
            let table = table();
            let sound_at = if at == SLOTS { ONE_OFFS } else { SLOTS };
            put(&table, sound_at, &sound);
            put(&table, at, &bad);
            table.words[at].store(of(owner.0, 1), Ordering::Relaxed);
            table.turn_begins(0, owner);
            let read = read(&table);
            assert_eq!((loads(&read), read.unavailable), (vec![], 3));
        }
    }

    #[test]
    fn an_owner_once_in_doubt_stays_so_and_takes_nothing_from_its_program() {
        let of = |alias: u64, count: u64| Owner::prefix(alias).0 << COUNT_BITS | count;
        let table = table();
        for (n, state, id) in [
            (5, of(40, 1), "alpha"),
            (6, of(40, 1), "beta"),
            (7, of(40, 1), "alpha"),
            (8, of(41, 2), "alpha"),
        ] {
            put(&table, SLOTS + n * SLOT_WORDS, &slot_words(state, id, 0xA1));
        }
        table.turn_begins(0, Owner::prefix(40));
        table.turn_begins(1, Owner::prefix(41));
        let read = read(&table);
        assert_eq!(loads(&read), [("alpha", 0xA1, load(2, 1))]);
        assert_eq!(read.unavailable, 4);
    }

    #[test]
    fn a_prefix_that_claimed_several_slots_at_once_is_one_program() {
        let table = table();
        let owner = Owner::prefix(40);
        for (n, count) in [(20, 2), (60, 3), (90, 0)] {
            let words = slot_words(owner.0 << COUNT_BITS | count, "alpha", 0xA1);
            put(&table, SLOTS + n * SLOT_WORDS, &words);
        }
        table.turn_begins(0, owner);
        table.turn_begins(1, owner);
        let read = read(&table);
        assert_eq!(loads(&read), [("alpha", 0xA1, load(5, 2))]);
        assert_eq!(read.unavailable, 0);
    }

    #[test]
    fn a_half_written_slot_is_nobodys() {
        for at in [SLOTS, ONE_OFFS] {
            let table = table();
            let token = ONE_OFF - 1;
            assert_eq!(Owner::one_off(token).0, owner_of(BUSY));
            let _run = table.one_off(token, &[1; 16]);
            // It can be back in the queue, and on another core, before its turn ends.
            table.turn_begins(0, Owner::one_off(token));
            table.turn_begins(1, Owner::one_off(token));
            table.words[at].store(BUSY, Ordering::Relaxed);
            let read = read(&table);
            assert_eq!(loads(&read), [("-", 1, load(1, 2))]);
            assert_eq!(read.unavailable, 1);
        }
    }

    #[test]
    fn a_program_in_several_slots_can_have_more_runs_than_one_slot_counts() {
        let table = table();
        let full = |alias: u64| (alias + 1) << COUNT_BITS | MAX_COUNT;
        for n in 0..MAX_PROGRAMS {
            // In the order of the slots: the last alias has the first one.
            let alias = (n + MAX_PROGRAMS - 1) % MAX_PROGRAMS;
            drop(table.run(alias as u64, "one", &[1; 16]));
            let state = &table.words[SLOTS + n * SLOT_WORDS];
            state.store(full(alias as u64), Ordering::Relaxed);
        }
        let read = read(&table);
        let all = u32::try_from(MAX_PROGRAMS as u64 * MAX_COUNT).unwrap();
        assert_eq!(
            (loads(&read), read.unavailable),
            (vec![("one", 1, load(all, 0))], 0)
        );
    }

    #[test]
    fn runs_on_many_threads_leave_nothing_behind() {
        let table = table();
        std::thread::scope(|scope| {
            for thread in 0..8 {
                scope.spawn(move || {
                    for n in 0..2_000u64 {
                        // More programs than slots, some shared by all threads.
                        let alias = (n * 7 + thread) % (MAX_PROGRAMS as u64 + 40);
                        let id = format!("p{alias}");
                        table.turn_begins(thread as usize, Owner::prefix(alias));
                        let one_off = table.one_off(1 + n * 8 + thread, &[n as u8; 16]);
                        let run = table.run(alias, &id, &[alias as u8; 16]);
                        drop((run, one_off));
                        table.turn_ends(thread as usize);
                    }
                });
            }
        });
        assert_eq!(read(&table), Snapshot::default());
    }
}
