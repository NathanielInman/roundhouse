//! The drawer: header with the lamp, tabs, and one page per tab.

use crate::anim::{Motion, Spring};
use crate::stage::Stage;
use crate::widgets::{label, Cores, RowData, Rows, Tile};
use bar_anchor::outside::Outside;
use bar_anchor::Anchor;
use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk4_layer_shell::{Edge as LsEdge, Layer, LayerShell};
use rh_core::config::{first_problem, Config};
use rh_core::model::{DiskKind, Level, Snapshot, TempLimit};
use rh_core::protocol::{Event, Request};
use rh_core::{duration, human};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

pub enum Msg {
    /// Another app's drawer opened: close this one.
    OtherDrawerOpened,
    Event(Event),
    /// The daemon went away; what is on screen is no longer news.
    Disconnected,
    /// A watched stylesheet or the config changed.
    Restyle,
}

const TABS: [(&str, &str); 4] = [
    ("machine", "Machine"),
    ("storage", "Storage"),
    ("network", "Network"),
    ("ports", "Ports"),
];

struct ReasonRow {
    row: gtk::Box,
    body: gtk::Button,
    ack_btn: gtk::Button,
    acked: Rc<Cell<bool>>,
    tab: Rc<RefCell<String>>,
    pending_until: Rc<Cell<Option<Instant>>>,
}

struct MachinePage {
    root: gtk::Box,
    verdict: gtk::Box,
    /// The recording session, while one is on; a click ends it.
    session_line: gtk::Button,
    reasons: gtk::Box,
    reason_rows: RefCell<HashMap<String, ReasonRow>>,
    reason_order: RefCell<Vec<String>>,
    cpu: Tile,
    gpu: Tile,
    mem: Tile,
    psi: Tile,
    net: Tile,
    /// Every fan's speed, on one line.
    fans: gtk::Label,
    tiles: Vec<Spring>,
    apps: Rows,
    apps_card: gtk::Box,
    /// The busiest apps on the network, on one line under its tile.
    talkers: gtk::Label,
    /// Load on each core, under the CPU sparkline.
    cores: Cores,
    /// The busiest apps on the CPU, on one line under its tile.
    cpu_line: gtk::Label,
    cpu_apps: Rows,
    cpu_card: gtk::Box,
    /// "CORES · OF 16".
    cpu_aside: gtk::Label,
    audio: Rows,
    audio_card: gtk::Box,
}

struct StoragePage {
    root: gtk::Box,
    rows: Rows,
}

struct PortsPage {
    root: gtk::Box,
    rows: Rows,
}

struct NetworkPage {
    root: gtk::Box,
    links: Rows,
    path: Rows,
    hosts: Rows,
    hosts_card: gtk::Box,
    /// Shows the public IP for a moment; it is hidden otherwise, so a
    /// screenshot or a shared screen does not give it away.
    ip_button: gtk::Button,
    /// Each app's connections off this machine.
    apps: Rows,
    /// "Show all N" under the apps, when there are more than fit.
    apps_more: gtk::Button,
}

pub struct Drawer {
    /// Itself, for handlers created while rendering.
    me: RefCell<std::rc::Weak<Drawer>>,
    window: gtk::ApplicationWindow,
    /// Closes the drawer on an outside press, which still lands.
    outside: Rc<Outside>,
    stage: Stage,
    spring: Spring,
    visible: Cell<bool>,
    /// The config asks for other tabs than these; exit once hidden.
    outdated: Cell<bool>,
    snap: RefCell<Option<Snapshot>>,
    cfg: RefCell<Config>,
    lamp: gtk::Label,
    host: gtk::Label,
    sub: gtk::Label,
    chip: gtk::Label,
    notice: gtk::Label,
    tabs: Vec<(String, gtk::Button)>,
    built_tabs: Vec<String>,
    tab: RefCell<String>,
    stack: gtk::Stack,
    machine: MachinePage,
    storage: StoragePage,
    network: NetworkPage,
    ports: PortsPage,
    foot: gtk::Label,
    /// The public IP is showing.
    ip_shown: Cell<bool>,
    /// The Network tab lists every app, not just the busiest.
    apps_all: Cell<bool>,
    /// Counts reveals, so only the latest one's timer hides it again.
    ip_reveals: Cell<u32>,
}

/// How long a revealed public IP stays on screen.
const IP_SHOWN_FOR: std::time::Duration = std::time::Duration::from_secs(15);

fn send_quiet(req: Request) {
    std::thread::spawn(move || {
        let _ = rh_core::protocol::request(&req);
    });
}

fn find_monitor(name: &str) -> Option<gdk::Monitor> {
    let display = gdk::Display::default()?;
    let list = display.monitors();
    (0..list.n_items())
        .filter_map(|i| list.item(i).and_downcast::<gdk::Monitor>())
        .find(|m| m.connector().is_some_and(|c| c == name))
}

fn card(title: &str, aside: &str) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
    b.add_css_class("card");
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let t = label(title, &["t-label"]);
    t.set_hexpand(true);
    top.append(&t);
    top.append(&label(aside, &["t-label"]));
    b.append(&top);
    b
}

/// A card's aside label, to change it after the card is built.
fn card_aside(card: &gtk::Box) -> Option<gtk::Label> {
    card.first_child()?
        .last_child()?
        .downcast::<gtk::Label>()
        .ok()
}

/// Apps worth a mention on the CPU tile's line, in cores.
const CPU_BUSY: f32 = 0.05;

/// The busiest apps on the CPU on one line, for under its tile:
/// "plos-origins build 11.7 yields · T3code-agents 0.88". Smoothed, so it
/// reads steadily.
fn cpu_line_text(apps: &[rh_core::model::CpuApp]) -> String {
    let busy: Vec<String> = apps
        .iter()
        .filter(|a| !a.gone && a.recent >= CPU_BUSY)
        .take(3)
        .map(|a| {
            let y = if a.yields { " yields" } else { "" };
            format!("{} {}{y}", a.name, rh_core::model::cores_text(a.recent))
        })
        .collect();
    if busy.is_empty() {
        "Nothing is busy".into()
    } else {
        busy.join(" · ")
    }
}

/// Rows for the CPU by app card: cores against every thread, hatched for
/// work that yields, amber for work that waits or hits its cap.
fn cpu_rows(apps: &[rh_core::model::CpuApp], threads: usize) -> Vec<RowData> {
    apps.iter()
        .take(CPU_APPS_SHOWN)
        .map(|a| RowData {
            name: a.name.clone(),
            detail: a.describe(),
            right: rh_core::model::cores_text(a.recent),
            meter: Some(a.recent as f64 / threads.max(1) as f64),
            meter_class: if a.gone {
                ""
            } else if a.waiting.is_some() || a.capped {
                "heads-up"
            } else if a.yields {
                "yield"
            } else {
                ""
            },
            dim: a.gone,
            ..Default::default()
        })
        .collect()
}

/// Apps on the CPU by app card. A fixed count, so the card holds its height.
const CPU_APPS_SHOWN: usize = 5;

fn level_class(pct: f32, warn: f32, act: f32) -> &'static str {
    if pct >= act {
        "act"
    } else if pct >= warn {
        "heads-up"
    } else {
        ""
    }
}

/// Shows a temperature against its limit, green, amber or red by what the
/// lamp says about it: a CPU boosting to its limit for a second is not red.
fn set_temp(w: &gtk::Label, temp: Option<f32>, limit: TempLimit, level: Level) {
    w.set_label(&temp.map(|t| limit.show(t)).unwrap_or_default());
    for c in ["calm", "heads-up", "act"] {
        w.remove_css_class(c);
    }
    if temp.is_some() {
        w.add_css_class(level.as_str());
    }
}

/// Listening ports, widest exposure first.
fn port_rows(ports: &[rh_core::model::Port]) -> Vec<RowData> {
    if ports.is_empty() {
        return vec![RowData {
            name: "Nothing listening".into(),
            ..Default::default()
        }];
    }
    ports
        .iter()
        .map(|p| {
            let who = match (&p.process, &p.cwd) {
                (Some(proc_), Some(cwd)) => format!("{proc_} · {}", tilde(cwd)),
                (Some(proc_), None) => proc_.clone(),
                (None, _) if p.uid == 0 => "system".into(),
                (None, _) => format!("uid {}", p.uid),
            };
            let (right, class) = match p.exposure.as_str() {
                "all" => ("every interface".to_string(), "heads-up"),
                "address" => (p.addr.clone(), ""),
                _ => ("this machine".to_string(), "calm"),
            };
            RowData {
                name: format!(":{}{}", p.port, if p.proto == "udp" { " udp" } else { "" }),
                detail: who,
                right,
                right_class: class,
                ..Default::default()
            }
        })
        .collect()
}

/// The rate an app moves, both ways.
fn both_ways(down: f64, up: f64, units: &str) -> String {
    let rate = |b: f64| rh_core::collect::net::rate_in(b, units);
    format!("↓ {} ↑ {}", rate(down), rate(up))
}

/// Apps whose smoothed rate is worth a mention.
const BUSY: f64 = 1000.0;

/// Apps listed on the Network tab before "Show all".
const APPS_SHOWN: usize = 8;

/// The busiest apps on one line, for under the Machine tab's network tile:
/// "Chrome 2.1 MB/s · Curl 800 kB/s". Smoothed, so it reads steadily.
fn talkers_text(apps: &[rh_core::model::NetApp], units: &str) -> String {
    let busy: Vec<String> = apps
        .iter()
        .filter(|a| a.recent >= BUSY)
        .take(3)
        .map(|a| {
            format!(
                "{} {}",
                a.name,
                rh_core::collect::net::rate_in(a.recent, units)
            )
        })
        .collect();
    if busy.is_empty() {
        "No app is moving data".into()
    } else {
        busy.join(" · ")
    }
}

/// Every app with connections off this machine, busiest first by its
/// smoothed rate, at most `limit`. An app moving data shows its rate, one
/// that is idle its connections, and one whose connections just closed
/// stays a few seconds as a dimmed shadow. When the interfaces carried much
/// more than the apps' TCP connections account for, a last row says so:
/// that is UDP (QUIC) or connections that came and went between samples.
fn app_rows(s: &Snapshot, units: &str, limit: usize) -> Vec<RowData> {
    let apps = &s.net_apps;
    let mut rows: Vec<RowData> = apps
        .iter()
        .take(limit)
        .map(|a| {
            let (detail, right) = if a.gone {
                ("closed".to_string(), String::new())
            } else if a.down + a.up >= BUSY {
                (a.peers_text(2), both_ways(a.down, a.up, units))
            } else {
                (a.peers_text(2), a.counts())
            };
            RowData {
                name: a.name.clone(),
                detail,
                right,
                dim: a.gone,
                ..Default::default()
            }
        })
        .collect();
    if rows.is_empty() {
        rows.push(RowData {
            name: "No connections off this machine".into(),
            ..Default::default()
        });
    }
    let n = &s.machine.network;
    let (down, up) = apps
        .iter()
        .fold((0.0, 0.0), |(d, u), a| (d + a.down, u + a.up));
    let wire = n.down + n.up;
    let missing = wire - (down + up);
    if missing > 100_000.0 && missing > wire * 0.25 {
        rows.push(RowData {
            name: "Not counted".into(),
            detail: "UDP and QUIC, or connections that closed".into(),
            right: both_ways((n.down - down).max(0.0), (n.up - up).max(0.0), units),
            right_class: "calm",
            ..Default::default()
        });
    }
    rows
}

/// The way out, hop by hop: route, router, internet, DNS.
/// `show_ip` reveals the public address; otherwise it reads "hidden".
fn path_rows(n: &rh_core::model::Network, show_ip: bool, units: &str) -> Vec<RowData> {
    let mut rows = vec![];
    let hop = |name: &str, r: &rh_core::model::Reach, detail: String| {
        let (right, class) = match (r.ok, r.ms) {
            (true, Some(ms)) => (format!("{ms:.1} ms"), "calm"),
            (true, None) => ("waiting".to_string(), ""),
            (false, _) if !r.ever => ("does not answer ping".to_string(), ""),
            (false, _) => ("not answering".to_string(), "act"),
        };
        RowData {
            name: name.into(),
            detail,
            right,
            right_class: class,
            ..Default::default()
        }
    };
    match &n.route {
        Some(route) => {
            rows.push(RowData {
                name: "Route".into(),
                detail: route.text(),
                right: route.families().into(),
                ..Default::default()
            });
        }
        None if !n.probed => rows.push(RowData {
            name: "Route".into(),
            detail: "looking".into(),
            ..Default::default()
        }),
        None => rows.push(RowData {
            name: "Route".into(),
            detail: "no default route".into(),
            right_class: "heads-up",
            right: "nothing can leave".into(),
            ..Default::default()
        }),
    }
    if let Some(g) = &n.gateway {
        rows.push(hop("Router", g, g.target.clone()));
    }
    if let Some(i) = &n.internet {
        rows.push(hop("Internet", i, i.target.clone()));
    }
    if let Some(d) = &n.dns {
        rows.push(hop("DNS", d, format!("looks up {}", d.target)));
    }
    if n.probed && n.internet.is_none() {
        rows.push(RowData {
            name: "Internet".into(),
            detail: "check is off, so untested past the router".into(),
            tip: "Off by default because it contacts the internet. To ping an outside \
                  address and test DNS, set internet_check = true under [network] in \
                  config.toml."
                .into(),
            ..Default::default()
        });
    }
    if let Some(t) = &n.tailscale {
        rows.push(RowData {
            name: "Tailscale".into(),
            detail: match t.ips.first() {
                Some(ip) => format!("{} · {ip}", t.state),
                None => t.state.clone(),
            },
            right: format!("{} of {} peers online", t.peers_online, t.peers),
            right_class: match t.state.as_str() {
                "Running" if t.online => "calm",
                "NeedsLogin" => "heads-up",
                _ => "",
            },
            ..Default::default()
        });
    }
    for t in &n.tunnels {
        // Tailscale's interface is already the row above.
        if t.kind == "Tailscale" && n.tailscale.is_some() {
            continue;
        }
        rows.push(RowData {
            name: t.name.clone(),
            detail: t.text(),
            right: match (t.up, t.idle()) {
                (false, _) => "down".into(),
                (true, true) => "idle".into(),
                (true, false) => both_ways(t.down, t.up_rate, units),
            },
            right_class: if t.up { "" } else { "heads-up" },
            ..Default::default()
        });
    }
    if n.public_ip.is_some() || n.public_ipv6.is_some() {
        let ips: Vec<&str> = [&n.public_ip, &n.public_ipv6]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        rows.push(RowData {
            name: "Public IP".into(),
            detail: if show_ip {
                ips.join(" · ")
            } else {
                "hidden".into()
            },
            right: match n.nat_keeps_port {
                Some(true) => "NAT keeps ports".into(),
                Some(false) => "NAT changes ports per peer".into(),
                None => String::new(),
            },
            ..Default::default()
        });
    }
    rows
}

/// "48 kHz", "44.1 kHz".
fn khz(rate: u32) -> String {
    let k = rate as f32 / 1000.0;
    if k.fract() == 0.0 {
        format!("{k:.0} kHz")
    } else {
        format!("{k:.1} kHz")
    }
}

/// The audio card: PipeWire's graph, each running stream, and MIDI devices.
fn audio_rows(a: &rh_core::model::Audio) -> Vec<RowData> {
    let mut rows = vec![];
    if let Some(g) = &a.graph {
        let mut right = format!(
            "{} @ {} · {:.1} ms · DSP {:.0}%",
            g.quantum,
            khz(g.rate),
            g.latency_ms(),
            g.load
        );
        let mut class = "";
        if g.xruns_minute > 0 {
            right.push_str(&format!(" · {} dropouts/min", g.xruns_minute));
            class = "heads-up";
        }
        rows.push(RowData {
            name: "PipeWire".into(),
            detail: g.driver.clone(),
            right,
            right_class: class,
            head: true,
            ..Default::default()
        });
    }
    for s in &a.streams {
        let what = if s.capture { "recording" } else { "playing" };
        let detail = match &s.owner {
            Some(o) => format!("{what} · {o}"),
            None => what.to_string(),
        };
        let mut right = vec![];
        if let Some(r) = s.rate {
            right.push(khz(r));
        }
        if !s.format.is_empty() {
            right.push(s.format.clone());
        }
        if let Some(c) = s.channels {
            right.push(format!("{c} ch"));
        }
        if let Some(l) = s.latency_ms {
            right.push(format!("{l:.1} ms"));
        }
        rows.push(RowData {
            name: s.card.clone(),
            detail,
            right: right.join(" · "),
            ..Default::default()
        });
    }
    if !a.midi.is_empty() {
        rows.push(RowData {
            name: "MIDI".into(),
            detail: a.midi.join(", "),
            ..Default::default()
        });
    }
    rows
}

fn tilde(p: &str) -> String {
    let home = rh_core::paths::home();
    let h = home.to_string_lossy();
    match p.strip_prefix(h.as_ref()) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => p.to_string(),
    }
}

impl Drawer {
    pub fn new(app: &gtk::Application) -> Rc<Drawer> {
        let (cfg, _) = Config::load();
        let window = gtk::ApplicationWindow::new(app);
        window.add_css_class("roundhouse");
        window.set_decorated(false);
        window.set_title(Some("Roundhouse"));
        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        window.set_namespace(Some("roundhouse"));
        for e in [LsEdge::Top, LsEdge::Bottom, LsEdge::Left, LsEdge::Right] {
            window.set_anchor(e, true);
        }
        window.set_exclusive_zone(0);

        // ---- header
        let lamp = label("\u{25cf}", &["lamp", "calm"]);
        let host = label("", &["host"]);
        let sub = label("", &["sub"]);
        let who = gtk::Box::new(gtk::Orientation::Vertical, 0);
        who.append(&host);
        who.append(&sub);
        who.set_hexpand(true);
        let chip = label("calm", &["chip", "calm"]);
        chip.set_valign(gtk::Align::Center);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        header.append(&lamp);
        header.append(&who);
        header.append(&chip);

        // ---- tabs
        let tabs_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        tabs_box.add_css_class("tabs");
        tabs_box.set_homogeneous(true);
        let mut tabs = vec![];
        let order: Vec<String> = cfg
            .drawer
            .tabs
            .iter()
            .filter(|t| TABS.iter().any(|(id, _)| id == t))
            .cloned()
            .collect();
        for id in &order {
            let title = TABS
                .iter()
                .find(|(i, _)| i == id)
                .map(|(_, t)| *t)
                .unwrap_or(id);
            let b = gtk::Button::with_label(title);
            b.set_focus_on_click(false);
            tabs_box.append(&b);
            tabs.push((id.clone(), b));
        }

        let notice = label("", &["notice"]);
        notice.set_wrap(true);
        notice.set_visible(false);

        // ---- machine page
        let verdict = gtk::Box::new(gtk::Orientation::Vertical, 2);
        verdict.add_css_class("verdict");
        let reasons = gtk::Box::new(gtk::Orientation::Vertical, 0);
        verdict.append(&reasons);
        verdict.set_visible(false);
        let session_line = gtk::Button::with_label("");
        session_line.add_css_class("line-button");
        session_line.add_css_class("session");
        if let Some(l) = session_line.child().and_downcast::<gtk::Label>() {
            l.set_xalign(0.0);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        }
        session_line.set_tooltip_text(Some("End the recording session"));
        session_line.set_visible(false);
        let (cpu, gpu, mem, psi) = (
            Tile::new("CPU"),
            Tile::new("GPU"),
            Tile::new("MEMORY"),
            Tile::new("PRESSURE"),
        );
        let net = Tile::new("NETWORK");
        // Under the CPU sparkline: each core, then who is using them.
        let cores = Cores::new();
        cpu.root.append(&cores.area);
        let cpu_line = label(" ", &["talkers", "num"]);
        cpu_line.set_ellipsize(gtk::pango::EllipsizeMode::End);
        cpu_line.set_tooltip_text(Some("By cgroup, in cores; the card below has the rest"));
        cpu.root.append(&cpu_line);
        psi.spark.area.set_visible(false);
        let grid = gtk::Grid::new();
        grid.set_column_spacing(8);
        grid.set_row_spacing(8);
        grid.set_column_homogeneous(true);
        let mut tiles = vec![];
        for (i, t) in [&cpu, &gpu, &mem, &psi].iter().enumerate() {
            let s = Spring::new(&t.root, Motion::TILE);
            grid.attach(&s, (i % 2) as i32, (i / 2) as i32, 1, 1);
            tiles.push(s);
        }
        // Network spans the grid: its sparkline reads better wide.
        let talkers = label("", &["talkers", "num"]);
        talkers.set_ellipsize(gtk::pango::EllipsizeMode::End);
        talkers.set_tooltip_text(Some("By TCP connection; the Network tab has every app"));
        net.root.append(&talkers);
        let s = Spring::new(&net.root, Motion::TILE);
        grid.attach(&s, 0, 2, 2, 1);
        tiles.push(s);
        let cpu_card = card("CPU BY APP", "CORES");
        let cpu_aside = card_aside(&cpu_card).unwrap_or_else(|| label("", &[]));
        let cpu_apps = Rows::new();
        cpu_card.append(&cpu_apps.root);
        cpu_card.set_visible(false);
        let apps_card = card("MEMORY BY APP", "NOT BY PID");
        let apps = Rows::new();
        apps_card.append(&apps.root);
        let fans = label("", &["fans", "num"]);
        fans.set_wrap(true);
        fans.set_visible(false);
        let audio_card = card("AUDIO", "");
        let audio = Rows::new();
        audio_card.append(&audio.root);
        let mroot = gtk::Box::new(gtk::Orientation::Vertical, 8);
        mroot.append(&verdict);
        mroot.append(&session_line);
        mroot.append(&grid);
        mroot.append(&fans);
        mroot.append(&audio_card);
        mroot.append(&cpu_card);
        mroot.append(&apps_card);
        let machine = MachinePage {
            root: mroot,
            verdict,
            session_line,
            reasons,
            reason_rows: RefCell::new(HashMap::new()),
            reason_order: RefCell::new(Vec::new()),
            cpu,
            gpu,
            mem,
            psi,
            net,
            fans,
            tiles,
            apps,
            apps_card,
            talkers,
            cores,
            cpu_line,
            cpu_apps,
            cpu_card,
            cpu_aside,
            audio,
            audio_card,
        };

        // ---- storage page
        let srows = Rows::new();
        let scard = card("DISKS AND SHARES", "");
        scard.append(&srows.root);
        let sroot = gtk::Box::new(gtk::Orientation::Vertical, 8);
        sroot.append(&scard);
        let storage = StoragePage {
            root: sroot,
            rows: srows,
        };

        // ---- network page
        let lrows = Rows::new();
        let lcard = card("LINKS", "");
        lcard.append(&lrows.root);
        let prows = Rows::new();
        let pcard = card("WAY OUT", "");
        pcard.append(&prows.root);
        let ip_button = gtk::Button::with_label("Show public IP");
        ip_button.add_css_class("line-button");
        ip_button.set_tooltip_text(Some("Shows it for 15 seconds"));
        ip_button.set_visible(false);
        pcard.append(&ip_button);
        let hrows = Rows::new();
        let hcard = card("OTHER MACHINES", "");
        hcard.append(&hrows.root);
        hcard.set_visible(false);
        // Apps last: the one list whose length changes, so it moves
        // nothing below it.
        let arows = Rows::new();
        let acard = card("APPS", "TCP · BY APP");
        acard.append(&arows.root);
        let apps_more = gtk::Button::with_label("");
        apps_more.add_css_class("line-button");
        apps_more.set_visible(false);
        acard.append(&apps_more);
        let nroot = gtk::Box::new(gtk::Orientation::Vertical, 8);
        nroot.append(&hcard);
        nroot.append(&pcard);
        nroot.append(&lcard);
        nroot.append(&acard);
        let network = NetworkPage {
            root: nroot,
            links: lrows,
            path: prows,
            hosts: hrows,
            hosts_card: hcard,
            ip_button,
            apps: arows,
            apps_more,
        };

        // ---- ports page
        let porows = Rows::new();
        let pocard = card("LISTENING", "WHO CAN REACH IT");
        pocard.append(&porows.root);
        let poroot = gtk::Box::new(gtk::Orientation::Vertical, 8);
        poroot.append(&pocard);
        let ports = PortsPage {
            root: poroot,
            rows: porows,
        };

        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::SlideLeftRight);
        stack.set_transition_duration(220);
        stack.set_vhomogeneous(false);
        stack.set_interpolate_size(true);
        for (id, page) in [
            ("machine", &machine.root),
            ("storage", &storage.root),
            ("network", &network.root),
            ("ports", &ports.root),
        ] {
            stack.add_named(page, Some(id));
        }
        let scroller = gtk::ScrolledWindow::new();
        scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroller.set_propagate_natural_height(true);
        scroller.set_child(Some(&stack));
        scroller.set_vexpand(true);

        let foot = label("", &["foot"]);

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 10);
        panel.add_css_class("panel");
        panel.append(&header);
        panel.append(&tabs_box);
        panel.append(&notice);
        panel.append(&scroller);
        panel.append(&foot);

        let spring = Spring::new(&panel, Motion::PANEL);
        let stage = Stage::new(
            &spring,
            cfg.drawer.width,
            cfg.drawer.max_height,
            cfg.drawer.gap,
        );
        window.set_child(Some(&stage));

        let first = order.first().cloned().unwrap_or_else(|| "machine".into());
        let outside = Outside::new(&window, "roundhouse");
        let d = Rc::new(Drawer {
            me: RefCell::new(std::rc::Weak::new()),
            window,
            outside,
            stage,
            spring,
            visible: Cell::new(false),
            outdated: Cell::new(false),
            snap: RefCell::new(None),
            cfg: RefCell::new(cfg),
            lamp,
            host,
            sub,
            chip,
            notice,
            tabs,
            built_tabs: order,
            tab: RefCell::new(first),
            stack,
            machine,
            storage,
            network,
            ports,
            foot,
            ip_shown: Cell::new(false),
            apps_all: Cell::new(false),
            ip_reveals: Cell::new(0),
        });

        *d.me.borrow_mut() = Rc::downgrade(&d);
        {
            let w = Rc::downgrade(&d);
            d.stage.connect_outside(move || {
                if let Some(d) = w.upgrade() {
                    d.hide();
                }
            });
            let w = Rc::downgrade(&d);
            d.outside.connect(move || {
                if let Some(d) = w.upgrade() {
                    d.hide();
                }
            });
            let w = Rc::downgrade(&d);
            d.stage.connect_placed(move |(x, y)| {
                if let Some(d) = w.upgrade() {
                    d.spring.set_origin(x, y);
                    d.outside.placed(d.stage.rect());
                }
            });
        }
        for (id, b) in &d.tabs {
            let w = Rc::downgrade(&d);
            let id = id.clone();
            b.connect_clicked(move |_| {
                if let Some(d) = w.upgrade() {
                    d.select(&id);
                }
            });
        }
        {
            let w = Rc::downgrade(&d);
            d.network.ip_button.connect_clicked(move |_| {
                if let Some(d) = w.upgrade() {
                    d.toggle_ip();
                }
            });
        }
        {
            let w = Rc::downgrade(&d);
            d.network.apps_more.connect_clicked(move |_| {
                if let Some(d) = w.upgrade() {
                    d.apps_all.set(!d.apps_all.get());
                    d.render();
                }
            });
        }
        d.machine.session_line.connect_clicked(move |_| {
            send_quiet(Request::Session { on: Some(false) });
        });
        {
            let keys = gtk::EventControllerKey::new();
            let w = Rc::downgrade(&d);
            keys.connect_key_pressed(move |_, key, _, _| {
                let Some(d) = w.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                d.key(key)
            });
            d.window.add_controller(keys);
        }
        d.select_quiet();
        d
    }

    pub fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::OtherDrawerOpened => self.hide(),
            Msg::Disconnected => {
                *self.snap.borrow_mut() = None;
                if self.visible.get() {
                    self.render();
                }
            }
            Msg::Event(Event::Snapshot { proto, snapshot }) => {
                if proto > rh_core::protocol::PROTO {
                    // This drawer is older than the daemon and would misread
                    // it. The daemon starts the installed one on the next
                    // click.
                    eprintln!(
                        "rh-board: the daemon speaks protocol {proto}, this drawer {}; install the matching rh-board",
                        rh_core::protocol::PROTO
                    );
                    self.outside.shutdown();
                    std::process::exit(1);
                }
                // The daemon was away, so it does not know the drawer is open.
                if self.snap.borrow().is_none() && self.visible.get() {
                    send_quiet(Request::BoardVisible { visible: true });
                }
                *self.snap.borrow_mut() = Some(*snapshot);
                if self.visible.get() {
                    self.render();
                }
            }
            Msg::Event(Event::Show { anchor, tab }) => self.show(anchor, tab),
            Msg::Event(Event::Toggle { anchor, tab }) => {
                let same = tab.as_ref().is_none_or(|t| *t == *self.tab.borrow());
                if self.visible.get() && same {
                    self.hide();
                } else if !(self.outside.swallow_toggle() && same) {
                    self.show(anchor, tab);
                }
            }
            Msg::Event(Event::Unknown) => {}
            Msg::Event(Event::Hide) => self.hide(),
            // The daemon is restarting or was upgraded; it starts the new
            // drawer the next time one is asked for.
            Msg::Event(Event::Quit) => {
                // Its mouse binds would stay in the compositor.
                self.outside.shutdown();
                std::process::exit(0)
            }
            Msg::Restyle => {
                crate::linux::apply_styles();
                let (cfg, err) = Config::load_over(&self.cfg.borrow());
                self.stage
                    .set_geometry(cfg.drawer.width, cfg.drawer.max_height, cfg.drawer.gap);
                // The tabs are built once: a drawer with other tabs is a new
                // drawer, which the daemon starts on the next click. Ignore
                // broken TOML mid-edit so we never flap `outdated`.
                if err.is_none() {
                    let want: Vec<String> = cfg
                        .drawer
                        .tabs
                        .iter()
                        .filter(|t| TABS.iter().any(|(id, _)| id == t))
                        .cloned()
                        .collect();
                    if want != self.built_tabs {
                        self.outdated.set(true);
                        if !self.visible.get() {
                            self.outside.shutdown();
                            std::process::exit(0);
                        }
                    } else {
                        self.outdated.set(false);
                    }
                }
                *self.cfg.borrow_mut() = cfg;
            }
        }
    }

    fn key(self: &Rc<Self>, key: gdk::Key) -> glib::Propagation {
        if key == gdk::Key::Escape {
            self.hide();
            return glib::Propagation::Stop;
        }
        let visible: Vec<String> = self
            .tabs
            .iter()
            .filter(|(_, b)| b.is_visible())
            .map(|(id, _)| id.clone())
            .collect();
        if let Some(n) = key.to_unicode().and_then(|c| c.to_digit(10)) {
            if let Some(id) = visible.get((n as usize).wrapping_sub(1)) {
                self.select(id);
                return glib::Propagation::Stop;
            }
        }
        let step: isize = match key {
            gdk::Key::Tab | gdk::Key::Right | gdk::Key::l => 1,
            gdk::Key::ISO_Left_Tab | gdk::Key::Left | gdk::Key::h => -1,
            _ => return glib::Propagation::Proceed,
        };
        let cur = visible
            .iter()
            .position(|t| *t == *self.tab.borrow())
            .unwrap_or(0) as isize;
        let n = visible.len() as isize;
        if n > 0 {
            let next = ((cur + step) % n + n) % n;
            self.select(&visible[next as usize]);
        }
        glib::Propagation::Stop
    }

    fn select_quiet(&self) {
        let tab = self.tab.borrow().clone();
        for (id, b) in &self.tabs {
            if *id == tab {
                b.add_css_class("active");
            } else {
                b.remove_css_class("active");
            }
        }
        self.stack.set_visible_child_name(&tab);
    }

    fn select(self: &Rc<Self>, id: &str) {
        if !self.tabs.iter().any(|(t, b)| t == id && b.is_visible()) {
            return;
        }
        *self.tab.borrow_mut() = id.to_string();
        self.select_quiet();
        self.render();
    }

    fn show(self: &Rc<Self>, anchor: Option<Anchor>, tab: Option<String>) {
        self.outside.opened();
        if let Some(name) = anchor.as_ref().and_then(|a| a.monitor.clone()) {
            if let Some(m) = find_monitor(&name) {
                self.window.set_monitor(Some(&m));
            }
        }
        self.stage.set_anchor(anchor);
        let was_visible = self.visible.replace(true);
        self.render();
        if let Some(t) = tab {
            if self.tabs.iter().any(|(id, _)| *id == t) {
                *self.tab.borrow_mut() = t;
                self.select_quiet();
            }
        }
        self.window.set_visible(true);
        self.window.present();
        if !was_visible {
            bar_anchor::drawers::opened("roundhouse");
            self.spring.play_in(0);
            if *self.tab.borrow() == "machine" {
                for (i, t) in self.machine.tiles.iter().enumerate() {
                    t.play_in(90 + i as u32 * 45);
                }
            }
            send_quiet(Request::BoardVisible { visible: true });
        }
    }

    /// Shows the public IP for 15 s, or hides it now.
    fn toggle_ip(self: &Rc<Self>) {
        let shown = !self.ip_shown.get();
        self.ip_shown.set(shown);
        let n = self.ip_reveals.get().wrapping_add(1);
        self.ip_reveals.set(n);
        if shown {
            let w = Rc::downgrade(self);
            glib::timeout_add_local_once(IP_SHOWN_FOR, move || {
                if let Some(d) = w.upgrade() {
                    if d.ip_reveals.get() == n {
                        d.ip_shown.set(false);
                        d.render();
                    }
                }
            });
        }
        self.render();
    }

    fn hide(self: &Rc<Self>) {
        if !self.visible.replace(false) {
            return;
        }
        self.outside.closing();
        self.ip_shown.set(false);
        self.machine.reason_order.borrow_mut().clear();
        let w = Rc::downgrade(self);
        self.spring.play_out(move || {
            if let Some(d) = w.upgrade() {
                if !d.visible.get() {
                    d.window.set_visible(false);
                    if d.outdated.get() {
                        d.outside.shutdown();
                        std::process::exit(0);
                    }
                }
            }
        });
        send_quiet(Request::BoardVisible { visible: false });
    }

    // ------------------------------------------------------------- render

    fn render(&self) {
        let snap = self.snap.borrow();
        let Some(s) = snap.as_ref() else {
            self.host.set_label("Roundhouse");
            self.sub.set_label("waiting for the daemon");
            for c in ["calm", "heads-up", "act"] {
                self.lamp.remove_css_class(c);
                self.chip.remove_css_class(c);
            }
            self.chip.set_label("offline");
            self.foot
                .set_label("These numbers are from before the daemon stopped");
            return;
        };
        let cfg = self.cfg.borrow();

        self.host.set_label(&s.host.name.to_uppercase());
        let kernel = s.host.kernel.split('-').next().unwrap_or(&s.host.kernel);
        self.sub
            .set_label(&format!("up {} · linux {kernel}", duration(s.host.uptime)));
        let level = s.lamp.level.as_str();
        for c in ["calm", "heads-up", "act"] {
            self.lamp.remove_css_class(c);
            self.chip.remove_css_class(c);
        }
        self.lamp.add_css_class(level);
        self.chip.add_css_class(level);
        let n = s.lamp.reasons.len();
        self.chip.set_label(&match s.lamp.level {
            _ if s.lamp.blind => "unknown".to_string(),
            Level::Calm => "calm".to_string(),
            Level::HeadsUp => format!("{n} heads-up"),
            Level::Act => "needs you".to_string(),
        });
        match &s.config_error {
            Some(e) => {
                self.notice
                    .set_label(&format!("Config problem: {}", first_problem(e)));
                self.notice.set_visible(true);
            }
            None => self.notice.set_visible(false),
        }

        self.render_machine(s, &cfg);
        self.render_storage(s, &cfg);
        self.render_network(s, &cfg);
        self.ports.rows.set(&port_rows(&s.ports));
        let n_tabs = self.tabs.iter().filter(|(_, b)| b.is_visible()).count();
        let mut foot = format!("1-{n_tabs} tabs · Esc close · {}", s.host.os);
        if !s.lamp.unwatched.is_empty() {
            foot.push_str(&format!(" · not watched: {}", s.lamp.unwatched.join(", ")));
        }
        self.foot.set_label(&foot);
    }

    fn render_machine(&self, s: &Snapshot, cfg: &Config) {
        let m = &s.machine;
        let p = &self.machine;

        // Verdict: the reasons behind the lamp, each one a link to its tab.
        // Rows stay in place while the drawer is open and update text in-place
        // so 1 Hz ticks never cancel an active button press or jump rows.
        let lit_keys: Vec<&str> = s.lamp.reasons.iter().map(|r| r.key.as_str()).collect();
        let acked_keys: Vec<&str> = s.lamp.acked.iter().map(|r| r.key.as_str()).collect();
        let order = stable_reason_order(&p.reason_order.borrow(), &lit_keys, &acked_keys);
        *p.reason_order.borrow_mut() = order.clone();
        {
            let mut rows = p.reason_rows.borrow_mut();
            rows.retain(|k, rr| {
                if order.iter().any(|ok| ok == k) {
                    true
                } else {
                    p.reasons.remove(&rr.row);
                    false
                }
            });
            let now = Instant::now();
            let me = self.me.borrow().clone();
            let mut prev_widget: Option<gtk::Widget> = None;
            for key in &order {
                let (r, acked) = if let Some(r) = s.lamp.reasons.iter().find(|r| &r.key == key) {
                    (r, false)
                } else if let Some(r) = s.lamp.acked.iter().find(|r| &r.key == key) {
                    (r, true)
                } else {
                    continue;
                };
                if let Some(rr) = rows.get(key) {
                    if let Some(l) = rr.body.child().and_downcast::<gtk::Label>() {
                        if l.text() != r.text {
                            l.set_text(&r.text);
                        }
                    } else if rr.body.label().as_deref() != Some(r.text.as_str()) {
                        rr.body.set_label(&r.text);
                    }
                    *rr.tab.borrow_mut() = r.tab.clone();
                    let pending = rr.pending_until.get().is_some_and(|until| now < until);
                    if !pending {
                        if !rr.ack_btn.is_sensitive() {
                            rr.ack_btn.set_sensitive(true);
                        }
                        if rr.acked.get() != acked {
                            rr.acked.set(acked);
                            apply_ack_style(&rr.row, &rr.ack_btn, acked);
                        }
                    }
                    p.reasons.reorder_child_after(&rr.row, prev_widget.as_ref());
                    prev_widget = Some(rr.row.clone().upcast());
                } else {
                    let rr = build_reason_row(me.clone(), r, acked);
                    p.reasons.append(&rr.row);
                    p.reasons.reorder_child_after(&rr.row, prev_widget.as_ref());
                    prev_widget = Some(rr.row.clone().upcast());
                    rows.insert(key.clone(), rr);
                }
            }
        }
        for c in ["heads-up", "act"] {
            p.verdict.remove_css_class(c);
        }
        if s.lamp.level != Level::Calm {
            p.verdict.add_css_class(s.lamp.level.as_str());
        }
        p.verdict
            .set_visible(!s.lamp.reasons.is_empty() || !s.lamp.acked.is_empty());

        // A recording session watches for dropouts and loud fans; one click
        // ends it.
        p.session_line.set_visible(s.session.is_some());
        if let Some(x) = &s.session {
            let text = format!(
                "\u{25cf} Recording session · {} · watching for dropouts",
                duration(s.now - x.since)
            );
            if p.session_line.label().as_deref() != Some(text.as_str()) {
                p.session_line.set_label(&text);
            }
        }

        p.cpu
            .title
            .set_label(&format!("CPU · {}", m.cpu.model.to_uppercase()));
        set_temp(
            &p.cpu.aside,
            m.cpu.temp,
            cfg.lamp.cpu_temp(m.cpu.temp_limit),
            s.lamp
                .level_of("cpu.temp")
                .max(s.lamp.level_of("cpu.throttle")),
        );
        p.cpu.value.set_label(&format!("{:.0}", m.cpu.usage));
        p.cpu.unit.set_label(&match m.cpu.mhz {
            Some(mhz) => format!("% · {:.1} GHz", mhz / 1000.0),
            None => "%".into(),
        });
        p.cpu.spark.set(&m.cpu.history, &m.times, 100.0);
        p.cores.area.set_visible(!m.cpu.cores.is_empty());
        p.cores.set(&m.cpu.cores);
        // Empty only on the first sample after opening: hold the line's
        // place rather than claim nothing is busy.
        let line = if s.cpu_apps.is_empty() {
            " ".to_string()
        } else {
            cpu_line_text(&s.cpu_apps)
        };
        if p.cpu_line.label() != line.as_str() {
            p.cpu_line.set_label(&line);
        }
        p.cpu_card.set_visible(!s.cpu_apps.is_empty());
        p.cpu_aside
            .set_label(&format!("CORES · OF {}", m.cpu.threads.max(1)));
        p.cpu_apps.set(&cpu_rows(&s.cpu_apps, m.cpu.threads));

        match m.gpus.first() {
            Some(g) => {
                p.tiles[1].set_visible(true);
                p.gpu
                    .title
                    .set_label(&format!("GPU · {}", g.name.to_uppercase()));
                let gid = g.key_id();
                set_temp(
                    &p.gpu.aside,
                    g.temp,
                    cfg.lamp.gpu_temp(g.temp_limit),
                    s.lamp
                        .level_of(&format!("gpu:{gid}"))
                        .max(s.lamp.level_of(&format!("gpu.throttle:{gid}"))),
                );
                p.gpu.value.set_label(
                    &g.usage
                        .map(|u| format!("{u:.0}"))
                        .unwrap_or_else(|| "-".into()),
                );
                let mut unit = "%".to_string();
                if let (Some(u), Some(t)) = (g.vram_used, g.vram_total) {
                    unit.push_str(&format!(" · {} / {}", human(u), human(t)));
                }
                p.gpu.unit.set_label(&unit);
                p.gpu.spark.set(&g.history, &m.times, 100.0);
            }
            None => p.tiles[1].set_visible(false),
        }

        let mem = &m.memory;
        p.mem.aside.set_label(&if mem.swap_total > 0 {
            format!("SWAP {}", human(mem.swap_used))
        } else {
            String::new()
        });
        p.mem.value.set_label(&human(mem.used()).replace(' ', ""));
        p.mem.unit.set_label(&format!("/ {}", human(mem.total)));
        p.mem.spark.set(&mem.history, &m.times, 100.0);

        let psi = |x: Option<rh_core::model::Psi>| {
            x.map(|p| format!("{:.1}", p.some10))
                .unwrap_or_else(|| "-".into())
        };
        p.psi.aside.set_label("SOME · 10 S");
        p.psi.value.set_label(&psi(m.pressure.memory));
        p.psi.unit.set_label(&format!(
            "mem · cpu {} · io {}",
            psi(m.pressure.cpu),
            psi(m.pressure.io)
        ));

        let n = &m.network;
        let units = cfg.network.units.clone();
        let rate = |b: f64| rh_core::collect::net::rate_in(b, &units);
        p.net.title.set_label(&match n.interfaces.as_slice() {
            [] => "NETWORK".to_string(),
            ifs => format!("NETWORK · {}", ifs.join(" + ").to_uppercase()),
        });
        // The public IP lives on the Network tab, hidden until asked for.
        p.net.aside.set_label("");
        p.net.value.set_label(&format!("↓ {}", rate(n.down)));
        p.net.unit.set_label(&format!("↑ {}", rate(n.up)));
        // Scale to the busiest moment on screen, at least 100 kB/s.
        let peak = crate::widgets::place(&n.down_history, &m.times)
            .iter()
            .map(|(_, v)| *v)
            .fold(100_000.0f32, f32::max);
        p.net.spark.set(&n.down_history, &m.times, peak);

        let mut fans: Vec<String> = m
            .fans
            .iter()
            .map(|f| format!("{} {} RPM", f.name, f.rpm))
            .collect();
        fans.extend(
            m.gpus
                .iter()
                .filter_map(|g| g.fan.map(|f| format!("{} {f:.0}%", g.name))),
        );
        p.fans.set_visible(!fans.is_empty());
        p.fans.set_label(&format!("FANS · {}", fans.join(" · ")));

        let total = mem.total.max(1) as f64;
        let rows: Vec<RowData> = s
            .apps
            .iter()
            .take(6)
            .map(|a| {
                let (right, meter, class) = match a.cap {
                    Some(cap) => {
                        let pct = a.mem as f32 / cap.max(1) as f32 * 100.0;
                        (
                            format!("{} / {}", human(a.mem), human(cap)),
                            a.mem as f64 / cap.max(1) as f64,
                            level_class(pct, 75.0, 90.0),
                        )
                    }
                    None => (human(a.mem), a.mem as f64 / total, ""),
                };
                RowData {
                    name: a.name.clone(),
                    detail: a.detail.clone(),
                    right,
                    meter: Some(meter),
                    meter_class: if a.cap.is_some() && class.is_empty() {
                        "calm"
                    } else {
                        class
                    },
                    ..Default::default()
                }
            })
            .collect();
        p.apps_card.set_visible(!rows.is_empty());
        p.apps.set(&rows);

        p.talkers
            .set_label(&talkers_text(&s.net_apps, &cfg.network.units));

        let rows = audio_rows(&s.audio);
        p.audio_card.set_visible(!rows.is_empty());
        p.audio.set(&rows);
    }

    fn render_network(&self, s: &Snapshot, cfg: &Config) {
        let units = &cfg.network.units;
        let rate = |b: f64| rh_core::collect::net::rate_in(b, units);
        let rows: Vec<RowData> = s
            .machine
            .network
            .links
            .iter()
            .map(|l| {
                let mut detail = vec![];
                if l.wireless {
                    detail.push("Wi-Fi".to_string());
                }
                if let Some(sp) = l.speed {
                    detail.push(rh_core::collect::net::speed(sp));
                }
                if let Some(dbm) = l.signal_dbm {
                    detail.push(format!("{dbm:.0} dBm"));
                }
                if !l.up {
                    detail.push("down".into());
                }
                let slow = matches!((l.speed, l.best_speed), (Some(a), Some(b)) if a < b);
                let mut right = if l.up {
                    format!("↓ {} ↑ {}", rate(l.down), rate(l.up_rate))
                } else {
                    String::new()
                };
                if l.errors_minute > 0 {
                    right = format!("{} errors/min · {right}", l.errors_minute);
                }
                if l.flaps_minute > 0 {
                    right = format!("{} drops/min · {right}", l.flaps_minute);
                }
                let trouble = slow || l.errors_minute >= 10 || l.flaps_minute >= 2;
                // How full the link is, both directions against its speed.
                let meter = l
                    .speed
                    .filter(|_| l.up)
                    .map(|sp| (l.down.max(l.up_rate) * 8.0) / (sp as f64 * 1_000_000.0));
                RowData {
                    name: l.name.clone(),
                    detail: detail.join(" · "),
                    right,
                    right_class: if trouble { "heads-up" } else { "" },
                    meter,
                    meter_class: if trouble { "heads-up" } else { "calm" },
                    ..Default::default()
                }
            })
            .collect();
        self.network.links.set(&rows);
        let all = self.apps_all.get();
        let limit = if all { usize::MAX } else { APPS_SHOWN };
        self.network.apps.set(&app_rows(s, units, limit));
        let n_apps = s.net_apps.len();
        self.network.apps_more.set_visible(n_apps > APPS_SHOWN);
        let more = if all {
            "Show fewer".to_string()
        } else {
            format!("Show all {n_apps}")
        };
        if self.network.apps_more.label().as_deref() != Some(more.as_str()) {
            self.network.apps_more.set_label(&more);
        }
        let n = &s.machine.network;
        let has_ip = n.public_ip.is_some() || n.public_ipv6.is_some();
        let shown = self.ip_shown.get();
        self.network.path.set(&path_rows(n, shown, units));
        self.network.ip_button.set_visible(has_ip);
        self.network.ip_button.set_label(if shown {
            "Hide public IP"
        } else {
            "Show public IP"
        });
        let hosts: Vec<RowData> = s
            .remotes
            .iter()
            .map(|h| {
                let (right, class) = if h.auth_failed {
                    ("bad token".to_string(), "act")
                } else if h.blind {
                    ("blind".to_string(), "heads-up")
                } else if h.stale {
                    ("stale".to_string(), "heads-up")
                } else if h.online {
                    let words = h
                        .reasons
                        .first()
                        .map(|r| r.text.clone())
                        .unwrap_or_else(|| "calm".into());
                    (words, h.level.as_str())
                } else if h.ever && h.sleeps {
                    ("asleep or off".to_string(), "")
                } else if h.ever || h.overdue {
                    ("not answering".to_string(), "heads-up")
                } else {
                    ("never answered".to_string(), "")
                };
                let mut detail = if h.hostname.is_empty() {
                    h.addr.clone()
                } else {
                    format!("{} · {}", h.hostname, h.addr)
                };
                if h.session {
                    detail.push_str(" · recording");
                }
                RowData {
                    name: h.name.clone(),
                    detail,
                    right,
                    right_class: class,
                    ..Default::default()
                }
            })
            .collect();
        self.network.hosts_card.set_visible(!hosts.is_empty());
        self.network.hosts.set(&hosts);
    }

    fn render_storage(&self, s: &Snapshot, cfg: &Config) {
        let t = &cfg.lamp;
        let mut rows = vec![];
        for d in &s.disks {
            let name = match (d.kind, &d.model) {
                (DiskKind::Network, _) => {
                    let src = d.name.trim_start_matches("//");
                    match src.split_once('/') {
                        Some((host, share)) => format!("{host} · {share}"),
                        None => src.to_string(),
                    }
                }
                (DiskKind::OnDemand, _) => d.name.clone(),
                (_, Some(m)) => m.clone(),
                (_, None) => d.name.clone(),
            };
            let detail = match d.kind {
                DiskKind::Local => d.name.clone(),
                DiskKind::Network => "network share".into(),
                DiskKind::OnDemand => "automount".into(),
            };
            let (right, right_class) = match (d.kind, d.temp) {
                (DiskKind::OnDemand, _) => ("not mounted, not woken".to_string(), ""),
                (_, Some(temp)) => {
                    let limit = t.drive_temp(d.temp_limit);
                    let level = s.lamp.level_of(&format!("drive:{}", d.name));
                    (limit.show(temp), level.as_str())
                }
                _ => (String::new(), ""),
            };
            rows.push(RowData {
                name,
                detail,
                right,
                right_class,
                head: true,
                ..Default::default()
            });
            if d.kind == DiskKind::OnDemand {
                continue;
            }
            for f in &d.filesystems {
                let more = if f.mounts.len() > 1 {
                    format!(" +{}", f.mounts.len() - 1)
                } else {
                    String::new()
                };
                let pct = f.used_pct();
                let (right, right_class) = if f.turned_readonly {
                    ("turned read-only".to_string(), "act")
                } else if f.stale {
                    (f.stale_text(), "heads-up")
                } else if f.slow() {
                    (
                        format!("slow · {} / {} · {pct:.0}%", human(f.used), human(f.total)),
                        "heads-up",
                    )
                } else {
                    (
                        format!("{} / {} · {pct:.0}%", human(f.used), human(f.total)),
                        "",
                    )
                };
                let detail = match f.probe_ms {
                    Some(ms) => format!("{} · {ms:.0} ms", f.fstype),
                    None => f.fstype.clone(),
                };
                rows.push(RowData {
                    name: format!("{}{more}", tilde(&f.mounts[0])),
                    detail,
                    right,
                    right_class,
                    meter: Some(pct as f64 / 100.0),
                    meter_class: match s.lamp.level_of(&format!("fs:{}", f.mounts[0])) {
                        Level::Calm => "",
                        l => l.as_str(),
                    },
                    ..Default::default()
                });
            }
        }
        self.storage.rows.set(&rows);
    }
}

/// Computes the display order of verdict reason keys while keeping existing rows
/// anchored in place across 1 Hz updates until the drawer hides or a condition clears.
fn stable_reason_order(prev: &[String], lit: &[&str], acked: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(lit.len() + acked.len());
    for k in prev {
        if (lit.contains(&k.as_str()) || acked.contains(&k.as_str())) && !out.contains(k) {
            out.push(k.clone());
        }
    }
    for k in lit.iter().chain(acked.iter()) {
        if !out.iter().any(|x| x == k) {
            out.push((*k).to_string());
        }
    }
    out
}

fn apply_ack_style(row: &gtk::Box, btn: &gtk::Button, acked: bool) {
    if acked {
        row.add_css_class("acked");
        if btn.label().as_deref() != Some("Undo") {
            btn.set_label("Undo");
        }
        btn.set_tooltip_text(Some("Light the lamp for this again"));
    } else {
        row.remove_css_class("acked");
        if btn.label().as_deref() != Some("Ack") {
            btn.set_label("Ack");
        }
        btn.set_tooltip_text(Some(
            "Stop lighting the lamp for this until it clears or gets worse",
        ));
    }
}

fn build_reason_row(
    me: std::rc::Weak<Drawer>,
    r: &rh_core::model::Reason,
    acked: bool,
) -> ReasonRow {
    let b = gtk::Button::with_label(&r.text);
    b.set_hexpand(true);
    if let Some(l) = b.child().and_downcast::<gtk::Label>() {
        l.set_xalign(0.0);
        l.set_wrap(true);
    }
    let tab_cell = Rc::new(RefCell::new(r.tab.clone()));
    {
        let tab_ref = tab_cell.clone();
        let w = me.clone();
        b.connect_clicked(move |_| {
            if let Some(d) = w.upgrade() {
                d.select(&tab_ref.borrow());
            }
        });
    }
    let a = gtk::Button::with_label(if acked { "Undo" } else { "Ack" });
    a.add_css_class("ack");
    a.set_valign(gtk::Align::Center);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    apply_ack_style(&row, &a, acked);
    let acked_cell = Rc::new(Cell::new(acked));
    let pending_until = Rc::new(Cell::new(None));
    {
        let acked_ref = acked_cell.clone();
        let pending_ref = pending_until.clone();
        let row_ref = row.clone();
        let key = r.key.clone();
        let drawer_weak = me;
        a.connect_clicked(move |btn| {
            let was_acked = acked_ref.get();
            let next_acked = !was_acked;
            acked_ref.set(next_acked);
            pending_ref.set(Some(Instant::now() + Duration::from_millis(500)));
            btn.set_sensitive(false);
            apply_ack_style(&row_ref, btn, next_acked);
            send_quiet(if was_acked {
                Request::Unack { key: key.clone() }
            } else {
                Request::Ack {
                    key: key.clone(),
                    secs: None,
                }
            });
            let btn_weak = btn.downgrade();
            let pending_done = pending_ref.clone();
            let drawer_done = drawer_weak.clone();
            glib::timeout_add_local_once(Duration::from_millis(500), move || {
                pending_done.set(None);
                if let Some(b) = btn_weak.upgrade() {
                    b.set_sensitive(true);
                }
                if let Some(d) = drawer_done.upgrade() {
                    d.render();
                }
            });
        });
    }
    row.append(&b);
    row.append(&a);
    ReasonRow {
        row,
        body: b,
        ack_btn: a,
        acked: acked_cell,
        tab: tab_cell,
        pending_until,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_reason_order_keeps_open_rows_in_place_and_drops_cleared_ones() {
        // Initial open sorts lit first, then acked.
        let init = stable_reason_order(&[], &["a", "b"], &["c"]);
        assert_eq!(init, vec!["a", "b", "c"]);

        // Acknowledging "a" while open keeps it in position 0 instead of jumping below "b".
        let after_ack = stable_reason_order(&init, &["b"], &["a", "c"]);
        assert_eq!(after_ack, vec!["a", "b", "c"]);

        // Cleared keys disappear and newly arrived reasons append at the end (lit then acked).
        let after_change = stable_reason_order(&after_ack, &["b", "d"], &["c", "e"]);
        assert_eq!(after_change, vec!["b", "c", "d", "e"]);

        // Reopening with cleared `prev` re-sorts lit first, then acked.
        let reopened = stable_reason_order(&[], &["b", "d"], &["c", "e"]);
        assert_eq!(reopened, vec!["b", "d", "c", "e"]);
    }
}
