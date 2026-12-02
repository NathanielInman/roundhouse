//! The daemon: samples the machine, keeps the latest snapshot, serves the
//! socket, feeds the bar module, and starts the drawer the first time it is
//! asked for.
//!
//! It samples every second while the drawer is open and every five seconds
//! while it is closed, when only the lamp and the pinned number need data.
//!
//! Nothing writes to a socket while holding the state lock: each subscriber
//! has its own writer thread fed by a small queue, so a frozen drawer can
//! never stall a snapshot reply. Other machines are asked on their own thread
//! for the same reason.

use rh_core::collect::Collector;
use rh_core::config::Config;
use rh_core::model::Snapshot;
use rh_core::protocol::{Event, Reply, Request, SubKind};
use rh_core::transport::{Listener, Stream};
use std::io::{BufRead, BufReader, Write};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

const OPEN_EVERY: Duration = Duration::from_secs(1);
const CLOSED_EVERY: Duration = Duration::from_secs(5);

struct State {
    cfg: Config,
    cfg_error: Option<String>,
    snap: Snapshot,
    visible: bool,
    boards: Vec<Sub>,
    bars: Vec<Sub>,
    /// The recording session started with `rh session on`, while one is on.
    session: Option<rh_core::model::Session>,
    /// The session `session.auto` started because an app is recording.
    auto: AutoSession,
    /// Reasons acknowledged with `rh ack`.
    acks: rh_core::ack::Acks,
    /// Take a sample now rather than at the next tick.
    wake: bool,
    /// Deep samples still owed to `rh status` with the drawer closed.
    deep: u32,
    /// Deep samples taken so far.
    deep_done: u64,
    /// Other machines' lamps, kept by their own thread.
    remotes: Vec<rh_core::model::RemoteHost>,
    bar_line: String,
    /// A show the drawer has not received yet because it is still starting.
    pending: Option<Event>,
    board_started: Option<Instant>,
}

/// When this daemon started, for `ping`.
static STARTED: std::sync::OnceLock<f64> = std::sync::OnceLock::new();

type Shared = Arc<(Mutex<State>, Condvar)>;

/// How long a recording must stay stopped before an automatic session ends.
const AUTO_RELEASE: f64 = 30.0;

/// A session started by a recording app (`session.auto`).
#[derive(Default)]
struct AutoSession {
    on: Option<rh_core::model::Session>,
    /// When the recording stopped, while it has.
    quiet_since: Option<f64>,
    /// `rh session off` ended it; stay off until the recording stops.
    dismissed: bool,
}

impl AutoSession {
    /// Follows whether a matching app is recording, at `now`.
    fn update(&mut self, recording: bool, now: f64) {
        if recording {
            self.quiet_since = None;
            if !self.dismissed {
                self.on.get_or_insert(rh_core::model::Session {
                    since: now,
                    auto: true,
                });
            }
            return;
        }
        self.dismissed = false;
        let quiet = *self.quiet_since.get_or_insert(now);
        if now - quiet >= AUTO_RELEASE {
            self.on = None;
        }
    }
}

impl State {
    /// The session in effect: one started by hand wins.
    fn session(&self) -> Option<rh_core::model::Session> {
        self.session.clone().or_else(|| self.auto.on.clone())
    }
}

/// Whether an app is recording from a card that may start a session.
fn recording(audio: &rh_core::model::Audio, cards: &[String]) -> bool {
    audio
        .streams
        .iter()
        .any(|s| s.capture && (cards.is_empty() || cards.iter().any(|c| c == &s.card)))
}

/// Lines a subscriber may fall behind before it misses some.
const QUEUE: usize = 8;

fn send_line(s: &mut Stream, line: &str) -> bool {
    s.write_all(line.as_bytes())
        .and_then(|_| s.write_all(b"\n"))
        .and_then(|_| s.flush())
        .is_ok()
}

/// A subscriber: the queue its writer thread drains.
struct Sub {
    id: u64,
    tx: SyncSender<Arc<str>>,
    writer: std::thread::JoinHandle<()>,
}

impl Sub {
    /// Waits until everything queued is written, or the socket gave up.
    fn finish(self) {
        let Sub { tx, writer, .. } = self;
        drop(tx);
        let _ = writer.join();
    }
}

/// Gives a subscribed stream its own writer thread. The thread ends, and the
/// queue disconnects, when a write fails or times out.
fn subscriber(mut stream: Stream, first: &[String]) -> Option<Sub> {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let (tx, rx) = sync_channel::<Arc<str>>(QUEUE);
    for line in first {
        tx.try_send(line.as_str().into()).ok()?;
    }
    let writer = std::thread::spawn(move || {
        for line in rx {
            if !send_line(&mut stream, &line) {
                break;
            }
        }
        // Closed for both directions, so a drawer that was frozen finds out
        // and subscribes again.
        let _ = stream.shutdown(std::net::Shutdown::Both);
    });
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    Some(Sub {
        id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        tx,
        writer,
    })
}

/// Drops a drawer that went away. With none left nothing is visible: a drawer
/// that crashed while open must not keep the daemon sampling for it.
fn drop_board(st: &mut State, cv: &Condvar, id: u64) {
    st.boards.retain(|s| s.id != id);
    if st.boards.is_empty() && st.visible {
        st.visible = false;
        cv.notify_all();
    }
}

/// Queues a line for every subscriber without blocking, and drops the ones
/// that went away. A subscriber whose queue is full skips this line. Returns
/// how many are still subscribed.
fn broadcast(subs: &mut Vec<Sub>, line: &str) -> usize {
    let line: Arc<str> = line.into();
    subs.retain(|s| {
        !matches!(
            s.tx.try_send(line.clone()),
            Err(TrySendError::Disconnected(_))
        )
    });
    subs.len()
}

/// Tells the drawer to quit and exits: `rh restart`, or an upgrade replaced
/// this binary. Bars see their stream end; a replaced bar restarts itself,
/// and the new one starts the new daemon. The drawer starts again on the
/// next click.
fn retire(st: &mut State) -> ! {
    let quit: Arc<str> = event_line(&Event::Quit).into();
    for b in std::mem::take(&mut st.boards) {
        // Waits for room rather than skipping: the drawer must hear this.
        // The writer's timeout bounds the wait.
        let _ = b.tx.send(quit.clone());
        b.finish();
    }
    // The lock is still held, so no new daemon has bound it yet.
    let _ = std::fs::remove_file(rh_core::paths::socket_path());
    eprintln!("rh: exiting");
    std::process::exit(0)
}

fn event_line(e: &Event) -> String {
    serde_json::to_string(e).unwrap_or_default()
}

fn load_session() -> Option<rh_core::model::Session> {
    let text = std::fs::read_to_string(rh_core::paths::session_file()).ok()?;
    serde_json::from_str(&text).ok()
}

/// Keeps the session on disk so it survives a daemon restart.
fn save_session(s: Option<&rh_core::model::Session>) {
    let path = rh_core::paths::session_file();
    match s {
        Some(s) => {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&path, serde_json::to_string(s).unwrap_or_default());
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn config_mtime() -> Option<SystemTime> {
    std::fs::metadata(rh_core::paths::config_file())
        .and_then(|m| m.modified())
        .ok()
}

/// How a drawer that just started ended, once it has.
type Ended = std::sync::mpsc::Receiver<std::process::ExitStatus>;

/// How long a click waits to hear that the drawer it started gave up (a
/// missing library, no display).
const BOARD_GRACE: Duration = Duration::from_millis(400);

/// Starts `rh-board` (see `paths::board`).
fn spawn_board() -> Result<Ended, String> {
    let bin = rh_core::paths::board().ok_or(
        "cannot find rh-board: install it next to rh or on the daemon's PATH, then run `rh doctor`",
    )?;
    let log = rh_core::paths::board_log();
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log);
    let mut cmd = std::process::Command::new(&bin);
    cmd.stdin(std::process::Stdio::null());
    if let Ok(f) = out {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(f).stderr(f2);
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", bin.display()))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if let Ok(status) = child.wait() {
            let _ = tx.send(status);
        }
    });
    Ok(rx)
}

/// Waits a moment to see whether a drawer that just started gave up, and says
/// why a click did nothing if it did.
fn board_verdict(shared: &Shared, started: Result<Option<Ended>, String>) -> Reply {
    let why = match started {
        Ok(None) => return Reply::ok(),
        Ok(Some(ended)) => match ended.recv_timeout(BOARD_GRACE) {
            Ok(status) if !status.success() => {
                let mut why = format!(
                    "the drawer stopped as it started ({status}); see {}",
                    rh_core::paths::board_log().display()
                );
                if std::env::var_os("WAYLAND_DISPLAY").is_none() {
                    why.push_str(
                        ". The daemon has no WAYLAND_DISPLAY: run `systemctl --user import-environment WAYLAND_DISPLAY`, then `rh restart`",
                    );
                }
                why
            }
            // Still running, or a stand-in that ended well.
            _ => return Reply::ok(),
        },
        Err(why) => why,
    };
    eprintln!("rh: {why}");
    // The next click tries again at once.
    let mut st = shared.0.lock().unwrap();
    st.board_started = None;
    st.pending = None;
    Reply::err(why)
}

/// Delivers a show or toggle to the drawer, starting it when none is
/// connected.
fn to_board(st: &mut State, ev: Event) -> Result<Option<Ended>, String> {
    if broadcast(&mut st.boards, &event_line(&ev)) > 0 {
        return Ok(None);
    }
    // Nobody to toggle: whatever was asked, the answer is to show.
    let show = match ev {
        Event::Toggle { anchor, tab } | Event::Show { anchor, tab } => Event::Show { anchor, tab },
        other => other,
    };
    if matches!(show, Event::Hide) {
        return Ok(None);
    }
    st.pending = Some(show);
    if st
        .board_started
        .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
    {
        st.board_started = Some(Instant::now());
        return spawn_board().map(Some);
    }
    Ok(None)
}

fn handle(shared: Shared, stream: Stream) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut writer = stream;
    let reader = BufReader::new(read_half);
    let mut reader = reader.lines();
    while let Some(line) = reader.next() {
        let Ok(line) = line else { return };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::err(format!("bad request: {e}")))
                        .unwrap_or_default(),
                );
                continue;
            }
        };
        let (lock, cv) = &*shared;
        let reply = match req {
            Request::Ping => Reply {
                version: Some(env!("CARGO_PKG_VERSION").into()),
                pid: Some(std::process::id()),
                proto: Some(rh_core::protocol::PROTO),
                started: Some(*STARTED.get_or_init(rh_core::now)),
                stale: rh_core::paths::exe_replaced(),
                ..Reply::ok()
            },
            Request::Quit => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::ok()).unwrap_or_default(),
                );
                retire(&mut lock.lock().unwrap());
            }
            Request::Snapshot { full } => {
                let mut st = lock.lock().unwrap();
                if full && !st.visible {
                    st = full_sample(st, cv);
                }
                Reply {
                    snapshot: Some(Box::new(st.snap.clone())),
                    ..Reply::ok()
                }
            }
            Request::Subscribe { kind } => {
                let mut st = lock.lock().unwrap();
                match kind {
                    SubKind::Board => {
                        let mut first = vec![event_line(&Event::Snapshot {
                            proto: rh_core::protocol::PROTO,
                            snapshot: Box::new(st.snap.clone()),
                        })];
                        if let Some(p) = st.pending.take() {
                            first.push(event_line(&p));
                        }
                        let Some(sub) = subscriber(writer, &first) else {
                            return;
                        };
                        let id = sub.id;
                        st.boards.push(sub);
                        drop(st);
                        // A drawer sends nothing more here; its end closing
                        // is how it is known to be gone before the next
                        // snapshot fails to reach it.
                        for line in reader {
                            if line.is_err() {
                                break;
                            }
                        }
                        drop_board(&mut lock.lock().unwrap(), cv, id);
                        return;
                    }
                    SubKind::Bar => {
                        let first: Vec<String> = Some(st.bar_line.clone())
                            .filter(|l| !l.is_empty())
                            .into_iter()
                            .collect();
                        if let Some(sub) = subscriber(writer, &first) {
                            st.bars.push(sub);
                        }
                    }
                }
                // The stream now belongs to its writer thread.
                return;
            }
            Request::Toggle { anchor, tab } => {
                let r = to_board(&mut lock.lock().unwrap(), Event::Toggle { anchor, tab });
                board_verdict(&shared, r)
            }
            Request::Show { anchor, tab } => {
                let r = to_board(&mut lock.lock().unwrap(), Event::Show { anchor, tab });
                board_verdict(&shared, r)
            }
            Request::Hide => {
                let mut st = lock.lock().unwrap();
                st.pending = None;
                broadcast(&mut st.boards, &event_line(&Event::Hide));
                Reply::ok()
            }
            Request::Session { on } => {
                let mut st = lock.lock().unwrap();
                let on = on.unwrap_or(st.session().is_none());
                if on != st.session().is_some() {
                    st.session = on.then(|| rh_core::model::Session {
                        since: rh_core::now(),
                        auto: false,
                    });
                    if !on && st.auto.on.take().is_some() {
                        st.auto.dismissed = true;
                    }
                    save_session(st.session.as_ref());
                    st.wake = true;
                    cv.notify_all();
                }
                let mut snap = st.snap.clone();
                snap.session = st.session();
                Reply {
                    snapshot: Some(Box::new(snap)),
                    ..Reply::ok()
                }
            }
            Request::Ack { key, secs } => {
                let mut st = lock.lock().unwrap();
                let lamp = &st.snap.lamp;
                let mut lit = lamp.reasons.iter().chain(&lamp.acked);
                match lit.find(|r| r.key == key).cloned() {
                    Some(r) => {
                        st.acks.add(&r, rh_core::now(), secs);
                        acks_changed(&mut st, cv)
                    }
                    None => Reply::err(format!("nothing lit has the key `{key}`")),
                }
            }
            Request::Unack { key } => {
                let mut st = lock.lock().unwrap();
                if st.acks.remove(&key) {
                    acks_changed(&mut st, cv)
                } else {
                    Reply::err(format!("`{key}` is not acknowledged"))
                }
            }
            Request::BoardVisible { visible } => {
                let mut st = lock.lock().unwrap();
                st.visible = visible;
                cv.notify_all();
                Reply::ok()
            }
        };
        if !send_line(
            &mut writer,
            &serde_json::to_string(&reply).unwrap_or_default(),
        ) {
            return;
        }
    }
}

/// Saves the acknowledgements, shows them in the latest snapshot and has the
/// bar and the drawer hear about it now.
fn acks_changed(st: &mut State, cv: &Condvar) -> Reply {
    let State { acks, snap, .. } = st;
    acks.apply(&mut snap.lamp, rh_core::now());
    acks.save(&rh_core::paths::acks_file());
    let snapshot = Some(Box::new(snap.clone()));
    st.wake = true;
    cv.notify_all();
    Reply {
        snapshot,
        ..Reply::ok()
    }
}

/// Rates are the difference between two samples, so a full snapshot takes
/// two deep ones, this far apart.
const DEEP_GAP: Duration = Duration::from_millis(400);

/// Has the sampler take the two deep samples a full snapshot needs and waits
/// for them, for at most 3 s.
fn full_sample<'a>(
    mut st: std::sync::MutexGuard<'a, State>,
    cv: &Condvar,
) -> std::sync::MutexGuard<'a, State> {
    let want = st.deep_done + 2;
    st.deep = 2;
    st.wake = true;
    cv.notify_all();
    cv.wait_timeout_while(st, Duration::from_secs(3), |s| s.deep_done < want)
        .unwrap()
        .0
}

/// Asks each machine in `remote.hosts` for its lamp, every 5 s while the
/// drawer is open or a host is not answering, and every 15 s otherwise.
fn remote_watcher(shared: Shared) {
    let (lock, cv) = &*shared;
    loop {
        let (hosts, visible, prev) = {
            let st = lock.lock().unwrap();
            (st.cfg.remote.hosts.clone(), st.visible, st.remotes.clone())
        };
        let remotes: Vec<_> = hosts
            .iter()
            .zip(rh_core::remote::ask_all(&hosts))
            .map(|(h, view)| {
                let before = prev.iter().find(|p| p.name == h.name);
                rh_core::remote::fold(before, h, view)
            })
            .collect();
        // A host that is not answering is asked again sooner, so one that
        // was starting or rebooting shows up quickly.
        let missing = remotes.iter().any(|h| h.misses > 0 && !h.sleeps);
        let mut st = lock.lock().unwrap();
        // A host that changed its mind is news: sample now, not at the
        // next tick.
        let changed = st
            .remotes
            .iter()
            .map(|h| (h.online, h.level))
            .ne(remotes.iter().map(|h| (h.online, h.level)));
        st.remotes = remotes;
        if changed {
            st.wake = true;
            cv.notify_all();
        }
        let every = if visible || missing {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(15)
        };
        let _ = cv
            .wait_timeout_while(st, every, |s| s.visible == visible)
            .unwrap();
    }
}

/// Serves this machine's lamp to other machines on `remote.listen`.
fn remote_server(shared: Shared, addr: std::net::SocketAddr) {
    let listener = match std::net::TcpListener::bind(addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("rh: cannot serve the lamp on {addr}: {e}");
            return;
        }
    };
    eprintln!("rh: serving the lamp on {addr}");
    let serving = Arc::new(rh_core::remote::Serving::default());
    for stream in listener.incoming().flatten() {
        // Anyone past their share waits for the next try.
        let place = match stream.peer_addr() {
            Ok(a) => serving.place(a.ip()),
            Err(_) => None,
        };
        let Some(place) = place else { continue };
        let (view, token) = {
            let st = shared.0.lock().unwrap();
            (
                rh_core::remote::View::of(&st.snap),
                st.cfg.remote.token.clone(),
            )
        };
        std::thread::spawn(move || {
            let _place = place;
            rh_core::remote::serve(stream, &token, &view);
        });
    }
}

/// Runs a thread the daemon is no use without. If it panics, the daemon
/// exits instead of staying up with a frozen lamp: systemd or the bar starts
/// a fresh one, and until then the bar says offline.
fn essential(name: &'static str, f: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        // The panic's own message is already on stderr (the daemon log).
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
            eprintln!("rh: the {name} thread failed; exiting");
            std::process::exit(PANICKED);
        }
    });
}

/// The exit status after an essential thread panicked (what Rust uses when
/// the main thread does).
const PANICKED: i32 = 101;

fn sampler(shared: Shared) {
    let mut collector = Collector::new();
    let mut mtime = config_mtime();
    let mut lamp = rh_core::lamp::LampState::new();
    let mut history = rh_core::history::Recorder::new();
    let (lock, cv) = &*shared;
    // Ticks keep a fixed rate: the next one is due an interval after the
    // last was due, not an interval after the work finished.
    let mut due = Instant::now();
    let mut was_visible = false;
    loop {
        // Tests make the sampler panic, to see that the daemon goes with it.
        if cfg!(debug_assertions) && std::env::var_os("ROUNDHOUSE_TEST_PANIC").is_some() {
            panic!("asked to by ROUNDHOUSE_TEST_PANIC");
        }
        let (cfg, cfg_error, visible, deep, watch, remotes) = {
            let mut st = lock.lock().unwrap();
            // An upgrade that replaced this binary is noticed here, within a
            // tick, and the old daemon retires instead of serving old code.
            if rh_core::paths::exe_replaced() {
                retire(&mut st);
            }
            st.wake = false;
            let now_mtime = config_mtime();
            if now_mtime != mtime {
                mtime = now_mtime;
                let (cfg, err) = Config::load_over(&st.cfg);
                st.cfg = cfg;
                st.cfg_error = err;
            }
            (
                st.cfg.clone(),
                st.cfg_error.clone(),
                st.visible,
                st.deep > 0,
                st.session().is_some(),
                st.remotes.clone(),
            )
        };

        collector.watch_audio = watch;
        let mut snap = collector.sample(visible, deep, &cfg);
        let session = {
            let mut st = lock.lock().unwrap();
            if cfg.session.auto {
                let rec = recording(&snap.audio, &cfg.session.cards);
                st.auto.update(rec, snap.now);
            } else {
                st.auto = AutoSession::default();
            }
            st.session()
        };
        snap.session = session;
        snap.remotes = remotes;
        snap.lamp = lamp.update(&snap, &cfg.lamp);
        snap.config_error = cfg_error;
        {
            let mut st = lock.lock().unwrap();
            if st.acks.apply(&mut snap.lamp, snap.now) {
                st.acks.save(&rh_core::paths::acks_file());
            }
        }
        history.record(&snap);
        let bar = serde_json::to_string(&crate::bar::line(&snap, &cfg)).unwrap_or_default();
        let mut st = lock.lock().unwrap();
        // Serialized only for a drawer: with none running nobody reads it.
        let ev = (!st.boards.is_empty()).then(|| {
            event_line(&Event::Snapshot {
                proto: rh_core::protocol::PROTO,
                snapshot: Box::new(snap.clone()),
            })
        });
        st.snap = snap;
        if deep || visible {
            st.deep = st.deep.saturating_sub(1);
            st.deep_done += 1;
            cv.notify_all();
        }
        if let Some(ev) = ev {
            broadcast(&mut st.boards, &ev);
        }
        if bar != st.bar_line {
            st.bar_line = bar.clone();
            broadcast(&mut st.bars, &bar);
        }
        // Sleep until the next tick, or until the drawer opens or closes.
        let every = if st.visible { OPEN_EVERY } else { CLOSED_EVERY };
        let now = Instant::now();
        if st.visible != was_visible {
            due = now + every;
        } else if due <= now {
            due += every;
        }
        // Else something woke this sample early, and the tick is still due.
        if due < now {
            // Fell behind (a suspend, a slow share): start over from now.
            due = now + every;
        }
        was_visible = st.visible;
        let wait = if st.deep > 0 {
            DEEP_GAP.min(due - now)
        } else {
            due - now
        };
        let _ = cv
            .wait_timeout_while(st, wait, |s| s.visible == was_visible && !s.wake)
            .unwrap();
    }
}

pub fn run() -> anyhow::Result<i32> {
    let listener = match Listener::bind() {
        Ok(l) => l,
        Err(e) if e.is::<rh_core::transport::AlreadyRunning>() => {
            eprintln!("rh: {e}");
            return Ok(rh_core::transport::ALREADY_RUNNING);
        }
        Err(e) => return Err(e),
    };
    listener.cleanup_on_signal();
    STARTED.get_or_init(rh_core::now);
    let (cfg, cfg_error) = Config::load();
    if let Some(e) = &cfg_error {
        eprintln!("rh: {e}");
    }
    let shared: Shared = Arc::new((
        Mutex::new(State {
            cfg,
            cfg_error,
            snap: Snapshot::default(),
            visible: false,
            boards: vec![],
            bars: vec![],
            bar_line: String::new(),
            pending: None,
            board_started: None,
            session: load_session(),
            auto: AutoSession::default(),
            remotes: vec![],
            acks: rh_core::ack::Acks::load(&rh_core::paths::acks_file()),
            wake: false,
            deep: 0,
            deep_done: 0,
        }),
        Condvar::new(),
    ));
    {
        let s = shared.clone();
        essential("sampler", move || sampler(s));
        let s = shared.clone();
        essential("remote", move || remote_watcher(s));
        let listen = shared.0.lock().unwrap().cfg.remote.listen.clone();
        if let Some(l) = listen {
            match rh_core::remote::listen_addr(&l) {
                Ok(addr) => {
                    let s = shared.clone();
                    std::thread::spawn(move || remote_server(s, addr));
                }
                Err(e) => eprintln!("rh: {e}"),
            }
        }
    }
    eprintln!(
        "rh: listening on {}",
        rh_core::paths::socket_path().display()
    );
    loop {
        match listener.accept() {
            Ok(stream) => {
                let s = shared.clone();
                std::thread::spawn(move || handle(s, stream));
            }
            Err(e) => {
                eprintln!("rh: accept failed: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_sessions_follow_the_recording() {
        let mut a = AutoSession::default();
        a.update(true, 0.0);
        assert!(a.on.as_ref().is_some_and(|s| s.auto && s.since == 0.0));
        a.update(false, 10.0);
        assert!(a.on.is_some());
        a.update(true, 20.0);
        a.update(false, 25.0);
        assert!(a.on.is_some());
        a.update(false, 55.0);
        assert!(a.on.is_none());
    }

    #[test]
    fn a_dismissed_session_waits_for_the_next_recording() {
        let mut a = AutoSession::default();
        a.update(true, 0.0);
        a.on = None;
        a.dismissed = true;
        a.update(true, 5.0);
        assert!(a.on.is_none());
        a.update(false, 6.0);
        a.update(true, 7.0);
        assert!(a.on.is_some());
    }

    #[test]
    fn only_listed_cards_start_a_session() {
        let mut audio = rh_core::model::Audio::default();
        audio.streams.push(rh_core::model::AudioStream {
            card: "Cam Link 4K".into(),
            capture: true,
            ..Default::default()
        });
        assert!(recording(&audio, &[]));
        assert!(!recording(&audio, &["Yeti X".into()]));
    }
}
