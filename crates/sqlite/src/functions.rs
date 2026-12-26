//! SQLite's `instr`, `replace`, `trim`, `ltrim`, `rtrim`, `unhex`, `like` and
//! `glob` again: with large values its own take up to minutes in a single step,
//! which nothing can stop. These give the same results, but look out for a stop.
//! SQLite uses an index for its own LIKE and GLOB only.

use std::ffi::{c_int, c_void, CStr};
use std::slice;

use rusqlite::{ffi, Connection};

use crate::rules::MAX_VALUE;
use crate::stop;

/// Compared bytes between two checks; takes far below a millisecond.
const WORK: usize = 1 << 20;

const LEFT: usize = 1;
const RIGHT: usize = 2;

const LIKE: usize = 0;
const GLOB: usize = 1;

type Context = *mut ffi::sqlite3_context;
type Values = *mut *mut ffi::sqlite3_value;
type Function = unsafe extern "C" fn(Context, c_int, Values);

pub fn install(connection: &Connection) -> rusqlite::Result<()> {
    let functions: [(&CStr, c_int, usize, Function); 13] = [
        (c"instr", 2, 0, instr),
        (c"replace", 3, 0, replace),
        (c"unhex", 1, 0, unhex),
        (c"unhex", 2, 0, unhex),
        (c"ltrim", 1, LEFT, trim),
        (c"ltrim", 2, LEFT, trim),
        (c"rtrim", 1, RIGHT, trim),
        (c"rtrim", 2, RIGHT, trim),
        (c"trim", 1, LEFT | RIGHT, trim),
        (c"trim", 2, LEFT | RIGHT, trim),
        (c"like", 2, LIKE, like),
        (c"like", 3, LIKE, like),
        (c"glob", 2, GLOB, like),
    ];
    for (name, count, kind, function) in functions {
        // SAFETY: the handle is open and the name is a C string. `kind` is a
        // number, never used as a pointer.
        let rc = unsafe {
            ffi::sqlite3_create_function_v2(
                connection.handle(),
                name.as_ptr(),
                count,
                ffi::SQLITE_UTF8 | ffi::SQLITE_DETERMINISTIC | ffi::SQLITE_INNOCUOUS,
                kind as *mut c_void,
                Some(function),
                None,
                None,
                None,
            )
        };
        if rc != ffi::SQLITE_OK {
            return Err(rusqlite::Error::SqliteFailure(ffi::Error::new(rc), None));
        }
    }
    Ok(())
}

/// Why there is no result, as SQLite's code.
struct Failed(c_int);

/// Counts what is compared, and asks now and then whether to stop.
#[derive(Default)]
struct Work(usize);

impl Work {
    fn add(&mut self, bytes: usize) -> Result<(), Failed> {
        self.0 += bytes;
        if self.0 >= WORK {
            self.0 = 0;
            if stop::must_stop() {
                return Err(Failed(ffi::SQLITE_INTERRUPT));
            }
        }
        Ok(())
    }
}

/// The value as text; `None` for NULL, and if there was no memory for it.
///
/// # Safety
/// `value` is valid or null, as a copy is without memory. The text ends with its
/// next use in any other form.
unsafe fn text<'a>(value: *mut ffi::sqlite3_value) -> Option<&'a [u8]> {
    // SAFETY: by contract. After the conversion the length is that of the text.
    unsafe {
        let start = ffi::sqlite3_value_text(value);
        if start.is_null() {
            return None;
        }
        let len = ffi::sqlite3_value_bytes(value) as usize;
        Some(slice::from_raw_parts(start, len))
    }
}

/// # Safety
/// `context` is that of the running function.
unsafe fn give_text(context: Context, text: &[u8]) {
    // SAFETY: by contract; SQLite copies the text.
    unsafe {
        ffi::sqlite3_result_text64(
            context,
            text.as_ptr().cast(),
            text.len() as u64,
            ffi::SQLITE_TRANSIENT(),
            ffi::SQLITE_UTF8 as u8,
        );
    }
}

/// The byte at `at`, or the zero that ends SQLite's texts.
fn byte(text: &[u8], at: usize) -> u8 {
    text.get(at).copied().unwrap_or(0)
}

fn continues(byte: u8) -> bool {
    byte & 0xc0 == 0x80
}

/// Where the character after the one at `at` starts.
fn next(text: &[u8], at: usize) -> usize {
    let mut end = at + 1;
    if byte(text, at) >= 0xc0 {
        while continues(byte(text, end)) {
            end += 1;
        }
    }
    end
}

/// The character at `at`, broken ones as SQLite reads them, and where the next
/// one starts.
#[inline]
fn read(text: &[u8], at: usize) -> (u32, usize) {
    match byte(text, at) {
        first @ ..0xc0 => (first.into(), at + 1),
        first => read_long(text, at, first),
    }
}

fn read_long(text: &[u8], at: usize, first: u8) -> (u32, usize) {
    let end = next(text, at);
    let bits = match first {
        0xc0..=0xdf => first & 0x1f,
        0xe0..=0xef => first & 0x0f,
        0xf0..=0xf7 => first & 0x07,
        0xf8..=0xfb => first & 0x03,
        0xfc..=0xfd => first & 0x01,
        _ => 0,
    };
    let c = text[at + 1..end].iter().fold(u32::from(bits), |c, next| {
        c.wrapping_shl(6).wrapping_add(u32::from(next & 0x3f))
    });
    let broken = c < 0x80 || c & 0xffff_f800 == 0xd800;
    (if broken { 0xfffd } else { c }, end)
}

/// The place of the first `needle` from 1 on, counted in characters or bytes;
/// 0 if there is none.
fn find(hay: &[u8], needle: &[u8], characters: bool) -> Result<c_int, Failed> {
    let mut work = Work::default();
    let mut number = 1;
    let mut at = 0;
    while at + needle.len() <= hay.len() {
        let same = hay[at] == needle[0];
        work.add(if same { needle.len() } else { 1 })?;
        if same && hay[at..].starts_with(needle) {
            return Ok(number);
        }
        number += 1;
        at += 1;
        while characters && continues(byte(hay, at)) {
            at += 1;
        }
    }
    Ok(0)
}

unsafe extern "C" fn instr(context: Context, _: c_int, values: Values) {
    // SAFETY: SQLite passes two values. A blob next to something else is read as
    // text from a copy, since that changes the value; the copies live until the
    // end, and freeing null does nothing.
    unsafe {
        let (hay, needle) = (*values, *values.add(1));
        let kinds = [hay, needle].map(|v| ffi::sqlite3_value_type(v));
        if kinds.contains(&ffi::SQLITE_NULL) {
            return;
        }
        if ffi::sqlite3_value_bytes(needle) == 0 {
            return ffi::sqlite3_result_int(context, 1);
        }
        let blobs = kinds.iter().filter(|k| **k == ffi::SQLITE_BLOB).count();
        let mut copies = [std::ptr::null_mut(); 2];
        let (hay, needle) = match blobs {
            0 => (text(hay), text(needle)),
            2 => (blob(hay), blob(needle)),
            _ => {
                copies = [hay, needle].map(|v| ffi::sqlite3_value_dup(v));
                (text(copies[0]), text(copies[1]))
            }
        };
        match (hay, needle) {
            (Some(hay), Some(needle)) => match find(hay, needle, blobs != 2) {
                Ok(number) => ffi::sqlite3_result_int(context, number),
                Err(Failed(code)) => ffi::sqlite3_result_error_code(context, code),
            },
            _ => ffi::sqlite3_result_error_nomem(context),
        }
        for copy in copies {
            ffi::sqlite3_value_free(copy);
        }
    }
}

/// # Safety
/// As for [`text`].
unsafe fn blob<'a>(value: *mut ffi::sqlite3_value) -> Option<&'a [u8]> {
    // SAFETY: by contract. An empty blob has no address.
    unsafe {
        let start = ffi::sqlite3_value_blob(value).cast::<u8>();
        match ffi::sqlite3_value_bytes(value) as usize {
            0 => Some(&[]),
            _ if start.is_null() => None,
            len => Some(slice::from_raw_parts(start, len)),
        }
    }
}

/// `text` with every `old`, which is not empty, replaced by `new`.
fn replaced(text: &[u8], old: &[u8], new: &[u8]) -> Result<Vec<u8>, Failed> {
    let mut work = Work::default();
    let mut out = Vec::with_capacity(text.len());
    let mut size = text.len();
    let mut at = 0;
    while at + old.len() <= text.len() {
        let same = text[at] == old[0];
        work.add(if same { old.len() } else { 1 })?;
        if same && text[at..].starts_with(old) {
            size = size + new.len() - old.len();
            if size > MAX_VALUE && new.len() > old.len() {
                return Err(Failed(ffi::SQLITE_TOOBIG));
            }
            out.extend_from_slice(new);
            at += old.len();
        } else {
            out.push(text[at]);
            at += 1;
        }
    }
    out.extend_from_slice(&text[at..]);
    Ok(out)
}

unsafe extern "C" fn replace(context: Context, _: c_int, values: Values) {
    // SAFETY: SQLite passes three values. Each is read in one form only.
    unsafe {
        let (Some(all), Some(old)) = (text(*values), text(*values.add(1))) else {
            return;
        };
        if byte(old, 0) == 0 {
            return give_text(context, all);
        }
        let Some(new) = text(*values.add(2)) else {
            return;
        };
        match replaced(all, old, new) {
            Ok(out) => give_text(context, &out),
            Err(Failed(code)) => ffi::sqlite3_result_error_code(context, code),
        }
    }
}

/// `text` without the characters of `set` at the given sides.
fn trimmed<'a>(mut text: &'a [u8], set: &[u8], sides: usize) -> Result<&'a [u8], Failed> {
    let mut characters = Vec::new();
    let mut at = 0;
    while byte(set, at) != 0 {
        let end = next(set, at);
        characters.push(&set[at..end]);
        at = end;
    }
    let mut work = Work::default();
    let mut find = |fits: &dyn Fn(&[u8]) -> bool| {
        for character in &characters {
            work.add(character.len())?;
            if fits(character) {
                return Ok(Some(character.len()));
            }
        }
        Ok(None)
    };
    if sides & LEFT != 0 {
        while let Some(len) = find(&|c| text.starts_with(c))? {
            text = &text[len..];
        }
    }
    if sides & RIGHT != 0 {
        while let Some(len) = find(&|c| text.ends_with(c))? {
            text = &text[..text.len() - len];
        }
    }
    Ok(text)
}

unsafe extern "C" fn trim(context: Context, count: c_int, values: Values) {
    // SAFETY: SQLite passes `count` values, one or two. Each is read in one form
    // only.
    unsafe {
        let sides = ffi::sqlite3_user_data(context) as usize;
        let Some(all) = text(*values) else {
            return;
        };
        let set = if count == 1 {
            Some(&b" "[..])
        } else {
            text(*values.add(1))
        };
        let Some(set) = set else {
            return;
        };
        match trimmed(all, set, sides) {
            Ok(rest) => give_text(context, rest),
            Err(Failed(code)) => ffi::sqlite3_result_error_code(context, code),
        }
    }
}

/// `None` if `hex` holds anything but pairs of digits and, between them, the
/// characters of `pass`.
fn bytes_of(hex: &[u8], pass: &[u8]) -> Result<Option<Vec<u8>>, Failed> {
    let digit = |at: usize| char::from(byte(hex, at)).to_digit(16);
    let mut work = Work::default();
    let mut out = Vec::with_capacity(hex.len() / 2);
    let mut at = 0;
    while byte(hex, at) != 0 {
        if let Some(high) = digit(at) {
            let Some(low) = digit(at + 1) else {
                return Ok(None);
            };
            out.push((high << 4 | low) as u8);
            at += 2;
            continue;
        }
        let (wanted, end) = read(hex, at);
        at = end;
        let mut from = 0;
        loop {
            if from >= pass.len() {
                return Ok(None);
            }
            let (character, end) = read(pass, from);
            work.add(end - from)?;
            if character == wanted {
                break;
            }
            from = end;
        }
    }
    Ok(Some(out))
}

unsafe extern "C" fn unhex(context: Context, count: c_int, values: Values) {
    // SAFETY: SQLite passes `count` values, one or two. Each is read in one form
    // only, and SQLite copies the result.
    unsafe {
        let pass = if count == 1 {
            Some(&[][..])
        } else {
            text(*values.add(1))
        };
        let (Some(hex), Some(pass)) = (text(*values), pass) else {
            return;
        };
        match bytes_of(hex, pass) {
            Ok(None) => {}
            Ok(Some(out)) => ffi::sqlite3_result_blob64(
                context,
                out.as_ptr().cast(),
                out.len() as u64,
                ffi::SQLITE_TRANSIENT(),
            ),
            Err(Failed(code)) => ffi::sqlite3_result_error_code(context, code),
        }
    }
}

/// What the wildcards of a pattern are; 0 for one it does not have.
struct Wildcards {
    /// Any number of characters.
    all: u32,
    one: u32,
    /// Starts a list of characters in GLOB; the ESCAPE character in LIKE.
    other: u32,
    glob: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Compared {
    Same,
    Different,
    /// Different, and no later start in the text helps.
    Never,
}

impl Wildcards {
    /// Compares as SQLite's `patternCompare` does. A call takes no longer than
    /// the pattern, which is short, except for looking for a place to go on at.
    fn compare(&self, pattern: &[u8], text: &[u8], work: &mut Work) -> Result<Compared, Failed> {
        work.add(pattern.len())?;
        let (mut p, mut t) = (0, 0);
        // Where the pattern goes on after an escaped character.
        let mut escaped = None;
        loop {
            let (mut c, after) = read(pattern, p);
            if c == 0 {
                let end = byte(text, t) == 0;
                return Ok(if end {
                    Compared::Same
                } else {
                    Compared::Different
                });
            }
            p = after;
            if c == self.all {
                loop {
                    (c, p) = read(pattern, p);
                    if c != 0 && c == self.one {
                        let (skipped, after) = read(text, t);
                        if skipped == 0 {
                            return Ok(Compared::Never);
                        }
                        t = after;
                    } else if c != self.all {
                        break;
                    }
                }
                if c == 0 {
                    return Ok(Compared::Same);
                }
                if c == self.other {
                    if self.glob {
                        // The list again, from its bracket on.
                        return self.search(&pattern[p - 1..], text, t, None, work);
                    }
                    (c, p) = read(pattern, p);
                    if c == 0 {
                        return Ok(Compared::Never);
                    }
                }
                return self.search(&pattern[p..], text, t, Some(c), work);
            }
            if c == self.other {
                if self.glob {
                    match self.listed(pattern, p, text, t) {
                        Some(after) => (p, t) = after,
                        None => return Ok(Compared::Different),
                    }
                    continue;
                }
                (c, p) = read(pattern, p);
                if c == 0 {
                    return Ok(Compared::Different);
                }
                escaped = Some(p);
            }
            let (found, after) = read(text, t);
            t = after;
            let same = c == found
                || !self.glob && same_letter(c, found)
                || c == self.one && escaped != Some(p) && found != 0;
            if !same {
                return Ok(Compared::Different);
            }
        }
    }

    /// Compares `pattern` at every place of `text` from `t` on, only behind
    /// each `first` if there is one.
    fn search(
        &self,
        pattern: &[u8],
        text: &[u8],
        mut t: usize,
        first: Option<u32>,
        work: &mut Work,
    ) -> Result<Compared, Failed> {
        let ascii = first
            .and_then(|c| u8::try_from(c).ok())
            .filter(u8::is_ascii);
        // An ordinary character next in the pattern rules out most places.
        let ahead = Some(byte(pattern, 0)).filter(|b| {
            let c = u32::from(*b);
            b.is_ascii() && ![0, self.all, self.one, self.other].contains(&c)
        });
        let both = |b: u8| match self.glob {
            true => [b, b],
            false => [b.to_ascii_lowercase(), b.to_ascii_uppercase()],
        };
        let (ascii, ahead) = (ascii.map(both), ahead.map(both));
        loop {
            let from = t;
            if let Some([a, b]) = ascii {
                let rest = text.get(t..).unwrap_or_default();
                let Some(skipped) = first_of(rest, [a, b, 0]) else {
                    return Ok(Compared::Never);
                };
                t += skipped;
            }
            let (found, after) = read(text, t);
            if found == 0 {
                return Ok(Compared::Never);
            }
            work.add(after - from)?;
            let start = if first.is_some() { after } else { t };
            t = after;
            let fits = match (ascii, first) {
                (Some(_), _) => ahead.is_none_or(|a| a.contains(&byte(text, t))),
                (None, Some(c)) => c == found,
                (None, None) => true,
            };
            if fits {
                let compared = self.compare(pattern, &text[start..], work)?;
                if compared != Compared::Different {
                    return Ok(compared);
                }
            }
        }
    }

    /// Whether the character at `t` is one of the list that starts at `p`, behind
    /// its bracket; both places behind it if so.
    fn listed(
        &self,
        pattern: &[u8],
        mut p: usize,
        text: &[u8],
        t: usize,
    ) -> Option<(usize, usize)> {
        const END: u32 = b']' as u32;
        let (c, t) = read(text, t);
        if c == 0 {
            return None;
        }
        let mut step = || {
            let (c, after) = read(pattern, p);
            p = after;
            (c, after)
        };
        let (mut item, mut at) = step();
        let inverted = item == u32::from(b'^');
        if inverted {
            (item, at) = step();
        }
        let mut seen = false;
        if item == END {
            seen = c == END;
            (item, at) = step();
        }
        let mut before = 0;
        while item != 0 && item != END {
            let range = item == u32::from(b'-') && before > 0;
            if range && ![0, b']'].contains(&byte(pattern, at)) {
                (item, _) = step();
                seen |= (before..=item).contains(&c);
                before = 0;
            } else {
                seen |= c == item;
                before = item;
            }
            (item, at) = step();
        }
        (item != 0 && seen != inverted).then_some((at, t))
    }
}

/// Where the first of `wanted` is. Written so that the compiler compares 16
/// bytes at once, which halves the time of a LIKE that starts with `%`.
fn first_of(text: &[u8], wanted: [u8; 3]) -> Option<usize> {
    let fits = |c: &u8| (*c == wanted[0]) | (*c == wanted[1]) | (*c == wanted[2]);
    let (blocks, _) = text.as_chunks::<16>();
    let without = |block: &&[u8; 16]| !block.iter().fold(false, |any, c| any | fits(c));
    let from = blocks.iter().take_while(without).count() * 16;
    text[from..].iter().position(fits).map(|at| from + at)
}

/// The same ASCII letter, large or small.
fn same_letter(a: u32, b: u32) -> bool {
    match (u8::try_from(a), u8::try_from(b)) {
        (Ok(a), Ok(b)) => a.eq_ignore_ascii_case(&b),
        _ => false,
    }
}

unsafe extern "C" fn like(context: Context, count: c_int, values: Values) {
    // SAFETY: SQLite passes `count` values, two or three. Each is read as text
    // only, and the messages are C strings.
    unsafe {
        let glob = ffi::sqlite3_user_data(context) as usize == GLOB;
        let pattern = text(*values);
        let db = ffi::sqlite3_context_db_handle(context);
        let most = ffi::sqlite3_limit(db, ffi::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, -1);
        if pattern.is_some_and(|p| p.len() > most as usize) {
            let message = c"LIKE or GLOB pattern too complex";
            return ffi::sqlite3_result_error(context, message.as_ptr(), -1);
        }
        let [all, one, other] = if glob { *b"*?[" } else { *b"%_\0" }.map(u32::from);
        let mut wildcards = Wildcards {
            all,
            one,
            other,
            glob,
        };
        if count == 3 {
            let Some(escape) = text(*values.add(2)) else {
                return;
            };
            let (character, end) = read(escape, 0);
            if character == 0 || byte(escape, end) != 0 {
                let message = c"ESCAPE expression must be a single character";
                return ffi::sqlite3_result_error(context, message.as_ptr(), -1);
            }
            wildcards.other = character;
            for wildcard in [&mut wildcards.all, &mut wildcards.one] {
                if *wildcard == character {
                    *wildcard = 0;
                }
            }
        }
        let (Some(pattern), Some(text)) = (pattern, text(*values.add(1))) else {
            return;
        };
        match wildcards.compare(pattern, text, &mut Work::default()) {
            Ok(result) => ffi::sqlite3_result_int(context, (result == Compared::Same).into()),
            Err(Failed(code)) => ffi::sqlite3_result_error_code(context, code),
        }
    }
}
