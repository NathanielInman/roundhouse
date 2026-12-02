//! Lamps from other machines. A daemon can serve a small, read-only view of
//! itself (host name, lamp, recording session) over TCP to anyone holding its
//! token, and can watch other daemons the same way, so the NAS's full pool
//! lights this bar too.
//!
//! The listener binds one explicit address, meant for a private network such
//! as a tailnet (`100.x.y.z`); an unspecified address (`0.0.0.0`, `::`) is
//! refused. One request per connection, a 2 s deadline each way, and only
//! `{"cmd":"lamp","token":"..."}` is answered.

use crate::config::RemoteHostConfig;
use crate::model::{Host, Lamp, Reason, RemoteHost, Session, Snapshot};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The default port, when an address leaves it out.
pub const PORT: u16 = 7461;
const DEADLINE: Duration = Duration::from_secs(2);
/// Asks missed in a row before a host counts as not answering.
pub const MISSES: u32 = 2;

/// What a remote reader gets: enough for a lamp, nothing about apps, ports
/// or disks beyond the reasons' words.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct View {
    /// The wire format; 0 from a daemon before 0.5.
    pub proto: u32,
    pub host: Host,
    pub lamp: Lamp,
    pub session: Option<Session>,
    pub now: f64,
}

/// What a lamp says about its own machine: without the reasons other
/// machines lit. Two machines that watch each other would otherwise hand the
/// same reason back and forth forever.
fn own(lamp: &Lamp) -> Lamp {
    let mine = |v: &[Reason]| -> Vec<Reason> {
        v.iter()
            .filter(|r| !r.key.starts_with(crate::lamp::REMOTE_KEY))
            .cloned()
            .collect()
    };
    let reasons = mine(&lamp.reasons);
    Lamp {
        level: reasons.iter().map(|r| r.level).max().unwrap_or_default(),
        reasons,
        acked: mine(&lamp.acked),
        ..lamp.clone()
    }
}

impl View {
    pub fn of(s: &Snapshot) -> View {
        View {
            proto: crate::protocol::PROTO,
            host: s.host.clone(),
            lamp: own(&s.lamp),
            session: s.session.clone(),
            now: s.now,
        }
    }
}

#[derive(Debug, Deserialize)]
struct Ask {
    cmd: String,
    #[serde(default)]
    token: String,
}

/// Parses `host:port` (or a bare host, on the default port) for listening,
/// refusing an address that would answer on every interface.
pub fn listen_addr(s: &str) -> Result<SocketAddr, String> {
    let a = s
        .parse::<SocketAddr>()
        .or_else(|_| s.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, PORT)))
        .map_err(|_| format!("remote.listen: `{s}` is not an IP address (and port)"))?;
    if a.ip().is_unspecified() {
        return Err(format!(
            "remote.listen: `{s}` would answer on every interface; give one address, such as your tailnet IP"
        ));
    }
    Ok(a)
}

/// Compares in constant time, so a token cannot be guessed byte by byte.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// The reply line to one request line.
pub fn answer(line: &str, token: &str, view: &View) -> String {
    let reply = match serde_json::from_str::<Ask>(line) {
        // Before the first sample there is no lamp to give.
        Ok(a) if a.cmd == "lamp" && view.now <= 0.0 => {
            serde_json::json!({"ok": false, "error": "starting"})
        }
        Ok(a) if a.cmd == "lamp" && !token.is_empty() && same(&a.token, token) => {
            serde_json::json!({"ok": true, "view": view})
        }
        Ok(a) if a.cmd == "lamp" => serde_json::json!({"ok": false, "error": "bad token"}),
        _ => serde_json::json!({"ok": false, "error": "only lamp is served"}),
    };
    reply.to_string()
}

/// Reads one line of at most `cap` bytes, all of it within the deadline: a
/// peer that sends a byte a second does not get longer than one that sends
/// nothing.
fn read_line_by(s: &mut TcpStream, cap: usize, by: Instant) -> Option<String> {
    let mut line = vec![];
    let mut buf = [0u8; 4096];
    loop {
        let left = by.checked_duration_since(Instant::now())?;
        s.set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .ok()?;
        let n = s.read(&mut buf).ok()?;
        line.extend_from_slice(&buf[..n]);
        if let Some(end) = line.iter().position(|b| *b == b'\n') {
            line.truncate(end);
            break;
        }
        if n == 0 {
            break;
        }
        if line.len() >= cap {
            return None;
        }
    }
    String::from_utf8(line).ok()
}

/// Serves one connection: one line in, one line out.
pub fn serve(mut stream: TcpStream, token: &str, view: &View) {
    let _ = stream.set_write_timeout(Some(DEADLINE));
    // A line longer than 4 KiB is not a request.
    if let Some(line) = read_line_by(&mut stream, 4096, Instant::now() + DEADLINE) {
        let _ = writeln!(stream, "{}", answer(line.trim(), token, view));
    }
}

/// Connections served at once, in all and from one address, so one peer
/// cannot keep the others out.
const SERVE_ALL: usize = 32;
const SERVE_EACH: usize = 4;

/// Who is being served.
#[derive(Debug, Default)]
pub struct Serving(Mutex<HashMap<IpAddr, usize>>);

/// One connection's place, given up when it is dropped.
pub struct Place {
    of: Arc<Serving>,
    ip: IpAddr,
}

impl Serving {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, usize>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A place for `ip`, or `None` when it has its share or all are taken.
    pub fn place(self: &Arc<Self>, ip: IpAddr) -> Option<Place> {
        let mut m = self.map();
        let all: usize = m.values().sum();
        let mine = m.get(&ip).copied().unwrap_or(0);
        if all >= SERVE_ALL || mine >= SERVE_EACH {
            return None;
        }
        m.insert(ip, mine + 1);
        Some(Place {
            of: self.clone(),
            ip,
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut m = self.of.map();
        if let Some(n) = m.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.ip);
            }
        }
    }
}

/// Reads a reply into a view.
pub fn parse_reply(line: &str) -> Option<View> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v.get("ok")?.as_bool()? {
        serde_json::from_value(v.get("view")?.clone()).ok()
    } else {
        None
    }
}

/// Asks one remote daemon for its lamp.
pub fn ask(addr: &str, token: &str) -> Option<View> {
    let target = if addr.parse::<SocketAddr>().is_ok() {
        addr.to_string()
    } else if let Ok(ip) = addr.parse::<IpAddr>() {
        SocketAddr::new(ip, PORT).to_string()
    } else if addr.contains(':') {
        addr.to_string()
    } else {
        format!("{addr}:{PORT}")
    };
    let sa = resolve(target)?;
    let mut s = TcpStream::connect_timeout(&sa, DEADLINE).ok()?;
    s.set_write_timeout(Some(DEADLINE)).ok()?;
    let req = serde_json::json!({"cmd": "lamp", "token": token});
    writeln!(s, "{req}").ok()?;
    let line = read_line_by(&mut s, 1 << 20, Instant::now() + DEADLINE)?;
    parse_reply(&line)
}

/// Resolves `host:port` on a thread of its own, since the system resolver has
/// no deadline.
fn resolve(target: String) -> Option<SocketAddr> {
    if let Ok(sa) = target.parse() {
        return Some(sa);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(target.to_socket_addrs().ok().and_then(|mut a| a.next()));
    });
    rx.recv_timeout(DEADLINE).ok()?
}

/// Asks every host at once, each on its own thread, so one that is down does
/// not delay the rest. Resolving, connecting and reading have a deadline
/// each, so this returns within a few seconds.
pub fn ask_all(hosts: &[RemoteHostConfig]) -> Vec<Option<View>> {
    std::thread::scope(|s| {
        let asks: Vec<_> = hosts
            .iter()
            .map(|h| s.spawn(|| ask(&h.addr, &h.token)))
            .collect();
        asks.into_iter().map(|t| t.join().ok().flatten()).collect()
    })
}

/// Folds an answer (or its absence) into what the drawer shows for a host.
pub fn fold(prev: Option<&RemoteHost>, host: &RemoteHostConfig, view: Option<View>) -> RemoteHost {
    let (name, addr) = (host.name.as_str(), host.addr.as_str());
    match view {
        Some(v) => {
            // A daemon from before 0.5 serves its watched machines' reasons
            // too.
            let lamp = own(&v.lamp);
            RemoteHost {
                name: name.into(),
                addr: addr.into(),
                online: true,
                misses: 0,
                sleeps: host.sleeps,
                ever: true,
                hostname: v.host.name,
                level: lamp.level,
                reasons: lamp.reasons,
                session: v.session.is_some(),
                ..Default::default()
            }
        }
        None => {
            let misses = prev.map_or(0, |p| p.misses) + 1;
            RemoteHost {
                name: name.into(),
                addr: addr.into(),
                // An upgrade or a lost packet is one miss, not an alarm.
                online: misses < MISSES && prev.is_some_and(|p| p.online),
                misses,
                sleeps: host.sleeps,
                ..prev.cloned().unwrap_or_default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Level;

    fn host(name: &str, addr: &str) -> RemoteHostConfig {
        RemoteHostConfig {
            name: name.into(),
            addr: addr.into(),
            ..Default::default()
        }
    }

    fn view() -> View {
        let mut v = View {
            now: 1.0,
            ..Default::default()
        };
        v.host.name = "rime".into();
        v.lamp.level = Level::Act;
        v.lamp.reasons.push(Reason {
            level: Level::Act,
            text: "/mnt/tank is 96% full".into(),
            tab: "storage".into(),
            key: "fs:/mnt/tank".into(),
            ..Default::default()
        });
        v
    }

    #[test]
    fn refuses_every_interface() {
        assert!(listen_addr("0.0.0.0:7461").is_err());
        assert!(listen_addr("::").is_err());
        assert_eq!(
            listen_addr("100.101.102.103").unwrap(),
            "100.101.102.103:7461".parse().unwrap()
        );
        assert_eq!(listen_addr("100.101.102.103:9000").unwrap().port(), 9000);
        assert_eq!(
            listen_addr("fd7a:115c:a1e0::1").unwrap(),
            "[fd7a:115c:a1e0::1]:7461".parse().unwrap()
        );
        assert!(listen_addr("rime").is_err());
    }

    /// A peer that keeps sending without ever finishing its line is cut off
    /// at the deadline, not each time it sends.
    #[test]
    fn a_slow_peer_gets_one_deadline() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let peer = std::thread::spawn(move || {
            let mut s = TcpStream::connect(at).unwrap();
            for _ in 0..40 {
                if s.write_all(b" ").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let (mut s, _) = l.accept().unwrap();
        let start = Instant::now();
        let by = start + Duration::from_millis(300);
        assert_eq!(read_line_by(&mut s, 4096, by), None);
        assert!(start.elapsed() < Duration::from_millis(1500));
        drop(s);
        peer.join().unwrap();
    }

    #[test]
    fn one_peer_cannot_take_every_place() {
        let s = Arc::new(Serving::default());
        let a: IpAddr = "100.1.1.1".parse().unwrap();
        let b: IpAddr = "100.1.1.2".parse().unwrap();
        let mut held: Vec<_> = (0..SERVE_EACH).map(|_| s.place(a).unwrap()).collect();
        assert!(s.place(a).is_none());
        assert!(s.place(b).is_some());
        held.pop();
        assert!(s.place(a).is_some());
        drop(held);
        assert!(s.map().is_empty());
    }

    #[test]
    fn hosts_are_asked_at_once() {
        // Two that accept and never answer cost one deadline, not two.
        let ls: Vec<_> = (0..2)
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let hosts: Vec<_> = ls
            .iter()
            .map(|l| host("x", &l.local_addr().unwrap().to_string()))
            .collect();
        let start = Instant::now();
        assert_eq!(ask_all(&hosts), [None, None]);
        assert!(start.elapsed() < DEADLINE + DEADLINE / 2);
    }

    #[test]
    fn answers_only_with_the_token() {
        let v = view();
        let ok = answer(r#"{"cmd":"lamp","token":"s3cret"}"#, "s3cret", &v);
        assert_eq!(parse_reply(&ok), Some(v.clone()));
        let bad = answer(r#"{"cmd":"lamp","token":"guess"}"#, "s3cret", &v);
        assert_eq!(parse_reply(&bad), None);
        assert!(bad.contains("bad token"));
        // No token configured: nothing is served.
        assert_eq!(
            parse_reply(&answer(r#"{"cmd":"lamp","token":""}"#, "", &v)),
            None
        );
        assert!(answer(r#"{"cmd":"toggle"}"#, "s3cret", &v).contains("only lamp"));
        assert!(answer("junk", "s3cret", &v).contains("only lamp"));
        let starting = View::default();
        assert!(
            answer(r#"{"cmd":"lamp","token":"s3cret"}"#, "s3cret", &starting).contains("starting")
        );
    }

    /// Two machines watching each other: a reason one lit must not come
    /// back from the other, and must clear on both when its cause does.
    #[test]
    fn mutual_watchers_do_not_latch() {
        use crate::config::LampConfig;
        use crate::lamp::evaluate;
        let t = LampConfig::default();
        let full = |pct: u64| {
            let mut s = Snapshot {
                now: 1.0,
                ..Default::default()
            };
            s.disks.push(crate::model::Disk {
                name: "nvme0n1".into(),
                filesystems: vec![crate::model::Filesystem {
                    mounts: vec!["/".into()],
                    total: 100,
                    used: pct,
                    avail: 100 - pct,
                    ..Default::default()
                }],
                ..Default::default()
            });
            s
        };
        let (mut a, mut b) = (full(96), full(10));
        let round = |a: &mut Snapshot, b: &mut Snapshot| {
            let (va, vb) = (View::of(a), View::of(b));
            a.remotes = vec![fold(None, &host("bee", "b"), Some(vb))];
            b.remotes = vec![fold(None, &host("ay", "a"), Some(va))];
            a.lamp = evaluate(a, &t);
            b.lamp = evaluate(b, &t);
        };
        for _ in 0..4 {
            round(&mut a, &mut b);
        }
        assert_eq!(a.lamp.reasons.len(), 1);
        assert_eq!(b.lamp.reasons[0].text, "ay: / is 96% full");
        a.disks = full(10).disks;
        for _ in 0..2 {
            round(&mut a, &mut b);
        }
        assert_eq!(a.lamp.level, Level::Calm);
        assert_eq!(b.lamp.level, Level::Calm);
        // A peer that still serves them is filtered on the way in.
        let mut v = view();
        v.lamp.reasons[0].key = "remote:bee".into();
        let h = fold(None, &host("ay", "a"), Some(v));
        assert_eq!((h.level, h.reasons.len()), (Level::Calm, 0));
    }

    #[test]
    fn a_host_that_went_away_keeps_its_last_words() {
        let rime = host("rime", "100.1.2.3");
        let up = fold(None, &rime, Some(view()));
        assert!(up.online && up.ever);
        assert_eq!(up.reasons[0].text, "/mnt/tank is 96% full");
        // One missed ask (it was upgrading) is not news.
        let missed = fold(Some(&up), &rime, None);
        assert!(missed.online && missed.misses == 1);
        assert_eq!(missed.reasons, up.reasons);
        let down = fold(Some(&missed), &rime, None);
        assert!(!down.online && down.ever);
        assert_eq!(down.hostname, "rime");
        assert!(fold(Some(&down), &rime, Some(view())).online);
        let never = fold(None, &host("vps", "100.9.9.9"), None);
        assert!(!never.ever && !never.online);
    }

    /// What other machines' daemons read, whatever version they are: it may
    /// only grow. Add to the fixture when a field is added; never remove one.
    #[test]
    fn the_view_contract_only_grows() {
        let mut v = view();
        v.proto = crate::protocol::PROTO;
        v.session = Some(Session::default());
        crate::lamp::tests::covers(
            &serde_json::from_str(include_str!("../testdata/view-contract.json")).unwrap(),
            &serde_json::to_value(&v).unwrap(),
            "view",
        );
    }

    /// A reply from a daemon newer than this one, with a level and fields it
    /// has never heard of, is an answer.
    #[test]
    fn a_newer_peer_is_not_a_silent_one() {
        let v = parse_reply(
            r#"{"ok":true,"view":{"proto":9,"host":{"name":"rime","rack":3},"lamp":{"level":"muted","reasons":[{"level":"doom","text":"new","colour":"mauve"}]}}}"#,
        )
        .unwrap();
        assert_eq!(v.proto, 9);
        assert_eq!(v.lamp.level, Level::HeadsUp);
        assert_eq!(v.lamp.reasons[0].text, "new");
        // And one from 0.4 is too.
        let v = parse_reply(
            r#"{"ok":true,"view":{"host":{"name":"old","os":"","kernel":"","uptime":1.0},"lamp":{"level":"act","reasons":[{"level":"act","text":"x","tab":"storage","key":"fs:/"}]},"session":null,"now":5.0}}"#,
        )
        .unwrap();
        assert_eq!((v.proto, v.lamp.level), (0, Level::Act));
    }
}
