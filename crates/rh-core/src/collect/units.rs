//! Failed systemd units, system and user, asked for over D-Bus on a helper
//! thread. It speaks just enough of the protocol for one call
//! (`ListUnitsFiltered`), so no library and no `systemctl`.
//!
//! A one-off from `systemd-run` (a build, a scope) is not a service, and its
//! failing is its caller's business: transient units are left out.

use crate::model::FailedUnit;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
const DEADLINE: Duration = Duration::from_secs(2);
const OPEN_EVERY: Duration = Duration::from_secs(10);
const CLOSED_EVERY: Duration = Duration::from_secs(60);

/// A cursor over a little-endian D-Bus body.
struct Body<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Body<'a> {
    fn align(&mut self, n: usize) {
        self.at = self.at.next_multiple_of(n);
    }

    fn u32(&mut self) -> Option<u32> {
        self.align(4);
        let v = u32::from_le_bytes(self.b.get(self.at..self.at + 4)?.try_into().ok()?);
        self.at += 4;
        Some(v)
    }

    /// A string or an object path: its length, its bytes and a NUL.
    fn str(&mut self) -> Option<&'a str> {
        let n = self.u32()? as usize;
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n + 1;
        std::str::from_utf8(s).ok()
    }
}

/// The units in a `ListUnitsFiltered` reply (`a(ssssssouso)`): name and
/// description.
pub fn parse_units(body: &[u8]) -> Option<Vec<(String, String)>> {
    let mut b = Body { b: body, at: 0 };
    let len = b.u32()? as usize;
    b.align(8);
    let end = b.at.checked_add(len)?;
    if end > body.len() {
        return None;
    }
    let mut out = vec![];
    while b.at < end {
        b.align(8);
        let (name, about) = (b.str()?, b.str()?);
        // Load, active and sub states, what it follows, its path.
        for _ in 0..5 {
            b.str()?;
        }
        b.u32()?;
        b.str()?;
        b.str()?;
        out.push((name.to_string(), about.to_string()));
    }
    Some(out)
}

fn put_str(b: &mut Vec<u8>, s: &str) {
    while !b.len().is_multiple_of(4) {
        b.push(0);
    }
    b.extend((s.len() as u32).to_le_bytes());
    b.extend(s.as_bytes());
    b.push(0);
}

/// One method call. `body` is already encoded with signature `sig`.
pub fn call(
    serial: u32,
    (path, dest, interface, member): (&str, &str, &str, &str),
    sig: &str,
    body: &[u8],
) -> Vec<u8> {
    let mut fields = vec![];
    for (code, ty, value) in [
        (1u8, b'o', path),
        (6, b's', dest),
        (2, b's', interface),
        (3, b's', member),
        (8, b'g', sig),
    ] {
        if value.is_empty() {
            continue;
        }
        while !fields.len().is_multiple_of(8) {
            fields.push(0);
        }
        fields.extend([code, 1, ty, 0]);
        if ty == b'g' {
            fields.push(value.len() as u8);
            fields.extend(value.as_bytes());
            fields.push(0);
        } else {
            put_str(&mut fields, value);
        }
    }
    // Little-endian, a method call, do not start the destination, version 1.
    let mut m = vec![b'l', 1, 0x2, 1];
    m.extend((body.len() as u32).to_le_bytes());
    m.extend(serial.to_le_bytes());
    m.extend((fields.len() as u32).to_le_bytes());
    m.extend(fields);
    while !m.len().is_multiple_of(8) {
        m.push(0);
    }
    m.extend(body);
    m
}

/// `["failed"]`, as the body of the call.
pub fn failed_states() -> Vec<u8> {
    let mut item = vec![];
    put_str(&mut item, "failed");
    let mut b = (item.len() as u32).to_le_bytes().to_vec();
    b.extend(item);
    b
}

/// A message's type and the lengths of its header (padded) and body, from its
/// first 16 bytes.
pub fn frame(head: &[u8]) -> Option<(u8, usize, usize)> {
    if head.first() != Some(&b'l') {
        return None;
    }
    let u32_at =
        |at: usize| Some(u32::from_le_bytes(head.get(at..at + 4)?.try_into().ok()?) as usize);
    let (body, fields) = (u32_at(4)?, u32_at(12)?);
    // The protocol's own limits.
    if body > 1 << 27 || fields > 1 << 26 {
        return None;
    }
    Some((head[1], (16 + fields).next_multiple_of(8), body))
}

#[cfg(unix)]
fn ask(bus: &std::path::Path) -> Option<Vec<(String, String)>> {
    use std::io::{Read, Write};
    let start = Instant::now();
    let s = std::os::unix::net::UnixStream::connect(bus).ok()?;
    s.set_write_timeout(Some(DEADLINE)).ok()?;
    let read = |buf: &mut [u8]| -> Option<()> {
        let left = DEADLINE.checked_sub(start.elapsed())?;
        s.set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .ok()?;
        (&s).read_exact(buf).ok()
    };
    let mut w = &s;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() }.to_string();
    let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
    write!(w, "\0AUTH EXTERNAL {hex}\r\n").ok()?;
    let mut line = vec![];
    while !line.ends_with(b"\r\n") {
        let mut b = [0];
        read(&mut b)?;
        line.push(b[0]);
        if line.len() > 512 {
            return None;
        }
    }
    line.starts_with(b"OK").then_some(())?;
    write!(w, "BEGIN\r\n").ok()?;
    let bus_at = "/org/freedesktop/DBus";
    let bus_name = "org.freedesktop.DBus";
    w.write_all(&call(1, (bus_at, bus_name, bus_name, "Hello"), "", &[]))
        .ok()?;
    w.write_all(&call(
        2,
        (
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1",
            "org.freedesktop.systemd1.Manager",
            "ListUnitsFiltered",
        ),
        "as",
        &failed_states(),
    ))
    .ok()?;
    let mut returns = 0;
    loop {
        let mut head = [0u8; 16];
        read(&mut head)?;
        let (kind, header, body) = frame(&head)?;
        let mut rest = vec![0u8; header - 16 + body];
        read(&mut rest)?;
        match kind {
            // Answers come in the order of the calls: Hello's, then ours.
            2 => returns += 1,
            3 => return None,
            _ => continue,
        }
        if returns == 2 {
            return parse_units(&rest[header - 16..]);
        }
    }
}

#[cfg(not(unix))]
fn ask(_bus: &std::path::Path) -> Option<Vec<(String, String)>> {
    None
}

/// Whether systemd was handed this unit at run time (`systemd-run`) rather
/// than from a file.
fn transient(dirs: &[PathBuf], name: &str) -> bool {
    name.ends_with(".scope") || dirs.iter().any(|d| d.join(name).exists())
}

fn round() -> Vec<FailedUnit> {
    let run = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let mut buses = vec![(
        false,
        PathBuf::from("/run/dbus/system_bus_socket"),
        PathBuf::from("/run/systemd/transient"),
    )];
    if let Some(r) = run {
        buses.push((true, r.join("bus"), r.join("systemd/transient")));
    }
    let mut out = vec![];
    for (user, bus, dir) in buses {
        let dirs = [dir];
        for (name, about) in ask(&bus).unwrap_or_default() {
            if !transient(&dirs, &name) {
                out.push(FailedUnit { name, about, user });
            }
        }
    }
    out.sort_by(|a, b| (a.user, &a.name).cmp(&(b.user, &b.name)));
    out
}

/// Asks on a helper thread, every 10 s while the drawer is open and every
/// minute otherwise.
#[derive(Default)]
pub struct Watcher {
    known: Arc<Mutex<Vec<FailedUnit>>>,
    open: Arc<AtomicBool>,
    started: bool,
}

impl Watcher {
    pub fn sample(&mut self, open: bool) -> Vec<FailedUnit> {
        self.open.store(open, Ordering::Relaxed);
        if !self.started && cfg!(target_os = "linux") {
            self.started = true;
            let (known, open) = (self.known.clone(), self.open.clone());
            std::thread::spawn(move || loop {
                let start = Instant::now();
                let found = round();
                *known.lock().unwrap_or_else(|e| e.into_inner()) = found;
                loop {
                    let every = if open.load(Ordering::Relaxed) {
                        OPEN_EVERY
                    } else {
                        CLOSED_EVERY
                    };
                    if start.elapsed() >= every {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            });
        }
        self.known.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reply to `ListUnitsFiltered(["failed"])` from systemd 262 with two
    /// failed user units.
    const REPLY: &[u8] = include_bytes!("../../testdata/dbus-failed-units.bin");

    #[test]
    fn reads_a_real_reply() {
        let units = parse_units(REPLY).unwrap();
        assert_eq!(units.len(), 2);
        assert_eq!(units[1].0, "xdg-document-portal.service");
        assert_eq!(units[0].0, "rh-test-fail.service");
        assert_eq!(units[0].1, "Roundhouse test unit");
        // Nothing failed: an empty array.
        assert_eq!(parse_units(&[0, 0, 0, 0, 0, 0, 0, 0]), Some(vec![]));
        for n in 0..REPLY.len() {
            assert_eq!(parse_units(&REPLY[..n]), None, "{n}");
        }
    }

    #[test]
    fn frames_a_call() {
        let m = call(7, ("/p", "d.d", "i.i", "M"), "as", &failed_states());
        let (kind, header, body) = frame(&m).unwrap();
        assert_eq!((kind, body), (1, failed_states().len()));
        assert_eq!(m.len(), header + body);
        assert!(m.len() > 16 && header % 8 == 0);
        assert_eq!(frame(b"B\x01"), None);
    }

    #[test]
    fn one_offs_are_not_services() {
        let dir = std::env::temp_dir().join(format!("rh-units-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run-r1.service"), "").unwrap();
        let dirs = [dir.clone()];
        assert!(transient(&dirs, "run-r1.service"));
        assert!(transient(&dirs, "app-x.scope"));
        assert!(!transient(&dirs, "nginx.service"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
