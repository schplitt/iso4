//! The first message on `ctl.sock` and its two answers, as `docs/protocol.md`
//! §9 lays them out.

use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use iso4_pool::{HostProcess, Settings};
use iso4_types::DESCRIPTOR_TOKEN_LEN;
use iso4_wire::frame::{read_frame_with_limit, VERSION};

use crate::control::{push_text, Message};

/// For the whole message, from the connect.
const JOIN_WAIT: Duration = Duration::from_secs(2);
/// One path of the longest kind fits.
const JOIN_MAX_FRAME: u32 = 8 * 1024;

pub(crate) type Secret = [u8; DESCRIPTOR_TOKEN_LEN];

/// What the members of one pool have in common.
pub(crate) struct Common {
    pub(crate) settings: Settings,
    /// The name of the app whose directory this is, if it has one.
    pub(crate) app: Option<String>,
}

/// Absent fields were not set explicitly.
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct Join {
    warm_budget_bytes: Option<u64>,
    host_reserve_bytes: Option<u64>,
    binary: Option<String>,
    /// Whether the process must lock itself; absent where it cannot.
    os_sandbox: Option<bool>,
    /// From an earlier `Welcome`.
    pub(crate) secret: Option<Secret>,
    app: Option<String>,
}

#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) enum Request {
    Join(Join),
    /// Past the version its layout may differ.
    OtherVersion,
}

/// The first message, if a whole one comes in time.
pub(crate) fn read(stream: &UnixStream) -> io::Result<Request> {
    let mut reader = InTime {
        stream,
        until: Instant::now() + JOIN_WAIT,
    };
    let frame = read_frame_with_limit(&mut reader, JOIN_MAX_FRAME)?;
    stream.set_read_timeout(None)?;
    (frame.message_type == 1)
        .then(|| parse(&frame.payload))
        .flatten()
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// Bounds the whole message, not each read of it.
struct InTime<'a> {
    stream: &'a UnixStream,
    until: Instant,
}

impl Read for InTime<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(bytes)
    }
}

fn parse(payload: &[u8]) -> Option<Request> {
    let mut rest = payload;
    if text(&mut rest)? != VERSION {
        return Some(Request::OtherVersion);
    }
    let join = Join {
        warm_budget_bytes: optional(&mut rest, number)?,
        host_reserve_bytes: optional(&mut rest, number)?,
        binary: optional(&mut rest, text)?,
        os_sandbox: optional(&mut rest, flag)?,
        secret: optional(&mut rest, |rest| bytes(rest)?.try_into().ok())?,
        app: optional(&mut rest, text)?,
    };
    rest.is_empty().then_some(Request::Join(join))
}

/// The outer `None` is a malformed payload.
fn optional<T>(rest: &mut &[u8], read: impl FnOnce(&mut &[u8]) -> Option<T>) -> Option<Option<T>> {
    let (present, after) = rest.split_first()?;
    *rest = after;
    match present {
        0 => Some(None),
        1 => read(rest).map(Some),
        _ => None,
    }
}

fn flag(rest: &mut &[u8]) -> Option<bool> {
    let (flag, after) = rest.split_first()?;
    *rest = after;
    (*flag <= 1).then_some(*flag == 1)
}

fn number(rest: &mut &[u8]) -> Option<u64> {
    let (number, after) = rest.split_first_chunk()?;
    *rest = after;
    Some(u64::from_be_bytes(*number))
}

fn bytes<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (len, after) = rest.split_first_chunk()?;
    let (bytes, after) = after.split_at_checked(u32::from_be_bytes(*len) as usize)?;
    *rest = after;
    Some(bytes)
}

fn text(rest: &mut &[u8]) -> Option<String> {
    String::from_utf8(bytes(rest)?.to_vec()).ok()
}

/// What a member may not have different, as `Refused` numbers it, and the value
/// that counts here.
#[derive(Debug, PartialEq)]
pub(crate) struct Refusal {
    setting: u8,
    running: String,
}

impl Refusal {
    pub(crate) fn version() -> Self {
        Self {
            setting: 0,
            running: VERSION.to_string(),
        }
    }

    pub(crate) fn message(&self) -> Message {
        let mut payload = Vec::new();
        push_text(&mut payload, VERSION);
        payload.push(self.setting);
        push_text(&mut payload, &self.running);
        Message { kind: 5, payload }
    }
}

impl Common {
    /// A member that names no value takes the running one. The app is no such
    /// value: another one's directory may have been put in the place of its own.
    pub(crate) fn check(&self, join: &Join) -> Result<(), Refusal> {
        if join.app != self.app {
            return Err(Refusal {
                setting: 4,
                running: self.app.clone().unwrap_or_default(),
            });
        }
        let numbers = [
            (1, join.warm_budget_bytes, self.settings.warm_budget_bytes),
            (2, join.host_reserve_bytes, self.settings.host_reserve_bytes),
        ];
        for (setting, wanted, running) in numbers {
            if wanted.is_some_and(|wanted| wanted != running) {
                let running = running.to_string();
                return Err(Refusal { setting, running });
            }
        }
        // Nobody may get a process with another lock than it asked for.
        if join
            .os_sandbox
            .is_some_and(|wanted| wanted != self.settings.os_sandbox)
        {
            let running = if self.settings.os_sandbox {
                "on"
            } else {
                "off"
            };
            return Err(Refusal {
                setting: 5,
                running: running.to_string(),
            });
        }
        let other = |path: &String| real_path(PathBuf::from(path)) != self.settings.binary;
        if join.binary.as_ref().is_some_and(other) {
            let running = self.settings.binary.to_string_lossy().into_owned();
            return Err(Refusal {
                setting: 3,
                running,
            });
        }
        Ok(())
    }

    pub(crate) fn welcome(&self, main: &HostProcess, secret: &Secret) -> Message {
        let mut payload = Vec::new();
        push_text(&mut payload, VERSION);
        payload.extend(self.settings.warm_budget_bytes.to_be_bytes());
        payload.extend(self.settings.host_reserve_bytes.to_be_bytes());
        push_text(&mut payload, &self.settings.binary.to_string_lossy());
        payload.extend(main.pid().to_be_bytes());
        payload.extend(main.start().to_be_bytes());
        payload.extend((secret.len() as u32).to_be_bytes());
        payload.extend(secret);
        Message { kind: 4, payload }
    }
}

/// The path itself where there is none: a bare name, or a program that is missing.
pub(crate) fn real_path(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(version: &str, rest: &[u8]) -> Vec<u8> {
        let mut payload = Vec::new();
        push_text(&mut payload, version);
        payload.extend(rest);
        payload
    }

    #[test]
    fn a_join_is_read_whole_or_not_at_all() {
        let nothing = Join {
            warm_budget_bytes: None,
            host_reserve_bytes: None,
            binary: None,
            os_sandbox: None,
            secret: None,
            app: None,
        };
        let empty = payload(VERSION, &[0; 6]);
        assert_eq!(parse(&empty), Some(Request::Join(nothing)));

        let mut rest = [&[1][..], &7u64.to_be_bytes(), &[1], &8u64.to_be_bytes()].concat();
        rest.extend([1, 0, 0, 0, 2, b'/', b'x', 1, 0, 1, 0, 0, 0, 16]);
        rest.extend([9; 16]);
        rest.extend([1, 0, 0, 0, 1, b'a']);
        let whole = payload(VERSION, &rest);
        let all = Join {
            warm_budget_bytes: Some(7),
            host_reserve_bytes: Some(8),
            binary: Some("/x".to_string()),
            os_sandbox: Some(false),
            secret: Some([9; 16]),
            app: Some("a".to_string()),
        };
        assert_eq!(parse(&whole), Some(Request::Join(all)));

        for cut in 0..whole.len() {
            assert_eq!(parse(&whole[..cut]), None, "{cut}");
        }
        for rest in [
            &[0; 7][..],
            &[2, 0, 0, 0, 0, 0],
            &[0, 0, 1, 0, 0, 0, 1, 0xFF, 0, 0, 0],
            &[0, 0, 0, 1, 2, 0, 0],
            &[0, 0, 0, 0, 1, 0, 0, 0, 1, 9, 0],
            &[0, 0, 0, 0, 1, 0xFF, 0xFF, 0xFF, 0xFF, 9, 0],
            &[0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0xFF],
        ] {
            assert_eq!(parse(&payload(VERSION, rest)), None, "{rest:?}");
        }
    }

    #[test]
    fn another_version_is_read_whatever_follows_it() {
        for rest in [&[][..], &[7; 3]] {
            let request = parse(&payload("0.0.0", rest));
            assert_eq!(request, Some(Request::OtherVersion));
        }
    }
}
