//! Disks and the filesystems on them, found from `/proc/self/mountinfo` with
//! no config.
//!
//! - btrfs subvolumes and bind mounts fold into one filesystem, keyed by its
//!   source device, and filesystems fold into their physical disk.
//! - Network shares are sized on a helper thread with a deadline, so a NAS
//!   that went away never stalls a sample.
//! - Automount points that have nothing mounted show as "on demand". They are
//!   never touched, so opening the drawer does not wake a share.

use super::hwmon::Reading;
use super::{read, read_trim};
use crate::model::{Disk, DiskKind, Filesystem};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const LOCAL: &[&str] = &[
    "ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs", "vfat", "exfat", "ntfs", "ntfs3", "fuseblk",
    "zfs", "bcachefs", "jfs", "reiserfs", "hfsplus", "apfs",
];
const NETWORK: &[&str] = &[
    "cifs",
    "smb3",
    "nfs",
    "nfs4",
    "fuse.sshfs",
    "fuse.rclone",
    "9p",
    "ceph",
    "glusterfs",
];
const SKIP_UNDER: &[&str] = &[
    "/proc",
    "/sys",
    "/dev",
    "/run/user",
    "/run/credentials",
    "/snap",
    "/var/lib/docker",
    "/var/lib/containers",
];

/// How long filesystems get to report their sizes before the sample moves
/// on.
const NET_DEADLINE: Duration = Duration::from_millis(300);
/// A filesystem whose size query has been out this long is "not answering".
const STALE_AFTER: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// The mount's id and the id of the mount it sits on.
    pub id: u32,
    pub parent: u32,
    /// The directory of the filesystem that is mounted (`/` unless it is a
    /// bind mount or a btrfs subvolume).
    pub root: String,
    pub mount: String,
    pub opts: String,
    pub fstype: String,
    pub source: String,
    /// The filesystem itself (not just this mount of it) is read-only.
    pub super_ro: bool,
    /// The kernel stopped writing to it after an error.
    pub emergency: bool,
    /// For a network share, the server it talks to: `addr=` from the
    /// filesystem's options, else the host in the source.
    pub server: Option<String>,
}

/// The server behind a share: `addr=` in its super options (cifs and nfs
/// put the resolved address there), else the host in `//host/share` or
/// `host:/export`.
pub fn share_server(source: &str, super_opts: &str) -> Option<String> {
    if let Some(a) = super_opts.split(',').find_map(|o| o.strip_prefix("addr=")) {
        return Some(a.to_string());
    }
    if let Some(rest) = source.strip_prefix("//") {
        return rest
            .split('/')
            .next()
            .filter(|h| !h.is_empty())
            .map(String::from);
    }
    source
        .split_once(":/")
        .map(|(h, _)| h.to_string())
        .filter(|h| !h.is_empty())
}

/// Decodes the octal escapes mountinfo uses for spaces and friends.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let l: Vec<&str> = left.split(' ').collect();
            let r: Vec<&str> = right.split(' ').collect();
            if l.len() < 6 || r.len() < 2 {
                return None;
            }
            let source = unescape(r[1]);
            let server = NETWORK
                .contains(&r[0])
                .then(|| share_server(&source, r.get(2).copied().unwrap_or("")))
                .flatten();
            let super_opts: Vec<&str> = r.get(2).map_or(vec![], |o| o.split(',').collect());
            Some(MountEntry {
                super_ro: super_opts.contains(&"ro"),
                // ext4 since 6.15; older kernels set plain `ro`.
                emergency: super_opts
                    .iter()
                    .any(|o| ["emergency_ro", "shutdown"].contains(o)),
                id: l[0].parse().ok()?,
                parent: l[1].parse().ok()?,
                root: unescape(l[3]),
                mount: unescape(l[4]),
                opts: l[5].to_string(),
                fstype: r[0].to_string(),
                source,
                server,
            })
        })
        .collect()
}

/// Whether `path` is `at` or inside it.
fn under(path: &str, at: &str) -> bool {
    at == "/"
        || path == at
        || path
            .strip_prefix(at)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The mount a path really leads to, walking the mount tree the way the
/// kernel does. Something mounted over a path (a share over a local disk, an
/// automount over a share) hides what was there, and mountinfo lists both.
fn resolve<'a>(entries: &'a [MountEntry], path: &str) -> Option<&'a MountEntry> {
    let mut cur = entries
        .iter()
        .find(|e| e.mount == "/" && !entries.iter().any(|p| p.id == e.parent && p.id != e.id))?;
    // Each step goes to a mount that sits on the last one, so this ends;
    // the bound is for a mountinfo that does not make sense.
    for _ in 0..entries.len() {
        let next = entries
            .iter()
            .filter(|e| e.parent == cur.id && e.id != cur.id && under(path, &e.mount))
            .min_by_key(|e| e.mount.len());
        match next {
            Some(n) => cur = n,
            None => break,
        }
    }
    Some(cur)
}

fn skipped(mount: &str) -> bool {
    SKIP_UNDER
        .iter()
        .any(|p| mount == *p || mount.starts_with(&format!("{p}/")))
}

/// The disk a block device lives on: through device-mapper slaves (LUKS,
/// LVM) and from partition to whole disk.
fn disk_of(name: &str, depth: usize) -> String {
    let base = Path::new("/sys/class/block").join(name);
    if depth < 4 {
        if let Ok(rd) = std::fs::read_dir(base.join("slaves")) {
            if let Some(first) = rd
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .min()
            {
                return disk_of(&first, depth + 1);
            }
        }
    }
    if base.join("partition").exists() {
        if let Ok(real) = std::fs::canonicalize(&base) {
            if let Some(parent) = real.parent().and_then(|p| p.file_name()) {
                return parent.to_string_lossy().to_string();
            }
        }
    }
    name.to_string()
}

fn model_of(disk: &str) -> Option<String> {
    let dev = Path::new("/sys/class/block").join(disk).join("device");
    read_trim(dev.join("model")).map(|m| m.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// The words of an OS error without its number: "Stale file handle".
fn error_text(e: &std::io::Error) -> String {
    let s = e.to_string();
    match s.split_once(" (os error") {
        Some((words, _)) => words.to_string(),
        None => s,
    }
}

/// Sizes in bytes, and how many files fit where that is a fixed number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sizes {
    pub total: u64,
    pub used: u64,
    pub avail: u64,
    pub inodes: u64,
    pub inodes_free: u64,
}

#[cfg(unix)]
pub fn statvfs(path: &str) -> std::io::Result<Sizes> {
    let c = std::ffi::CString::new(path)?;
    // SAFETY: an all-zero statvfs is valid, and the call only writes into it.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid C string and s is ours.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let f = s.f_frsize as u64;
    let total = s.f_blocks as u64 * f;
    let free = s.f_bfree as u64 * f;
    Ok(Sizes {
        total,
        used: total.saturating_sub(free),
        avail: s.f_bavail as u64 * f,
        inodes: s.f_files as u64,
        inodes_free: s.f_ffree as u64,
    })
}

#[cfg(not(unix))]
pub fn statvfs(_path: &str) -> std::io::Result<Sizes> {
    Err(std::io::ErrorKind::Unsupported.into())
}

struct Probe {
    /// The sizes and how long the query took, in milliseconds.
    rx: Receiver<(std::io::Result<Sizes>, f32)>,
    since: Instant,
}

/// Whether a share's server answers ping, asked while the share is stale.
#[derive(Default)]
struct HostCheck {
    rx: Option<Receiver<bool>>,
    up: Option<bool>,
    at: Option<Instant>,
}

/// How often a stale share's server is pinged.
const HOST_EVERY: Duration = Duration::from_secs(10);

/// What one filesystem's size query came back with.
struct Size {
    sizes: Option<Sizes>,
    stale: bool,
    /// The query answered with an error.
    error: Option<String>,
    /// The error says the filesystem is not ours to look at.
    private: bool,
    ms: Option<f32>,
}

#[derive(Default)]
pub struct Storage {
    probes: HashMap<String, Probe>,
    last: HashMap<String, Sizes>,
    /// How long each filesystem's last answered query took.
    took: HashMap<String, f32>,
    hosts: HashMap<String, HostCheck>,
    models: HashMap<String, Option<String>>,
    /// Sources seen writable since the start.
    writable: HashSet<String>,
}

impl Storage {
    /// Sizes every filesystem on its own helper thread, all under one
    /// deadline, so three slow shares cost 300 ms, not 900. Local ones too: a
    /// failing disk or a FUSE process can hang a query like a share does.
    /// Returns each mount's freshest size and whether it stopped answering.
    fn sizes(&mut self, mounts: &[String]) -> HashMap<String, Size> {
        let start = Instant::now();
        for m in mounts {
            if !self.probes.contains_key(m) {
                let (tx, rx) = mpsc::channel();
                let path = m.clone();
                std::thread::spawn(move || {
                    let t = Instant::now();
                    let sizes = statvfs(&path);
                    let _ = tx.send((sizes, t.elapsed().as_secs_f32() * 1000.0));
                });
                self.probes.insert(m.clone(), Probe { rx, since: start });
            }
        }
        let deadline = start + NET_DEADLINE;
        let mut out = HashMap::new();
        for m in mounts {
            let Some(p) = self.probes.get(m) else {
                continue;
            };
            // One that is already known not to answer is not waited for.
            let left = if p.since.elapsed() > STALE_AFTER {
                Duration::ZERO
            } else {
                deadline.saturating_duration_since(Instant::now())
            };
            let (mut stale, mut error, mut private) = (false, None, false);
            match p.rx.recv_timeout(left) {
                Ok((v, ms)) => {
                    self.probes.remove(m);
                    match v {
                        Ok(v) => {
                            self.last.insert(m.clone(), v);
                            self.took.insert(m.clone(), ms);
                        }
                        Err(e) => {
                            stale = true;
                            // NotFound: a name that is not UTF-8, or a
                            // mount point that was deleted under it.
                            private = matches!(
                                e.kind(),
                                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
                            );
                            error = Some(error_text(&e));
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => stale = p.since.elapsed() > STALE_AFTER,
                Err(RecvTimeoutError::Disconnected) => {
                    self.probes.remove(m);
                    stale = true;
                }
            };
            out.insert(
                m.clone(),
                Size {
                    sizes: self.last.get(m).copied(),
                    stale,
                    error,
                    private,
                    ms: self.took.get(m).copied(),
                },
            );
        }
        out
    }

    /// Whether `server` answers ping, checked on a helper thread at most
    /// every 10 s; `None` until the first answer.
    fn host_up(&mut self, server: &str) -> Option<bool> {
        let h = self.hosts.entry(server.to_string()).or_default();
        if let Some(rx) = &h.rx {
            match rx.try_recv() {
                Ok(up) => {
                    h.up = Some(up);
                    h.rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => h.rx = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if h.rx.is_none() && h.at.is_none_or(|t| t.elapsed() >= HOST_EVERY) {
            let (tx, rx) = mpsc::channel();
            let name = server.to_string();
            std::thread::spawn(move || {
                use std::net::ToSocketAddrs;
                let up = (name.as_str(), 0)
                    .to_socket_addrs()
                    .ok()
                    .and_then(|mut a| a.next())
                    .and_then(|a| super::path::ping(a.ip()))
                    .is_some();
                let _ = tx.send(up);
            });
            h.rx = Some(rx);
            h.at = Some(Instant::now());
        }
        h.up
    }

    pub fn sample(&mut self, hide: &[String], drive_temps: &[(String, Reading)]) -> Vec<Disk> {
        let Some(text) = read("/proc/self/mountinfo") else {
            return vec![];
        };
        let entries = parse_mountinfo(&text);
        // Mounts another one hides are left out: their path leads somewhere
        // else, so asking about it would ask (or wake) the wrong filesystem.
        let entries: Vec<&MountEntry> = entries
            .iter()
            .filter(|e| resolve(&entries, &e.mount).is_some_and(|r| r.id == e.id))
            .collect();

        // source -> (fstype, mounts, readonly)
        let mut by_source: BTreeMap<String, (String, Vec<String>, bool)> = BTreeMap::new();
        // Mount points that show a filesystem's own root rather than a bind
        // of one of its directories.
        let top: Vec<&str> = entries
            .iter()
            .filter(|e| e.root == "/")
            .map(|e| e.mount.as_str())
            .collect();
        let mut on_demand = vec![];
        // Filesystems the kernel stopped writing to: in emergency mode, or
        // read-only as a whole after having been writable.
        let mut turned: HashSet<String> = HashSet::new();
        for e in &entries {
            if !LOCAL.contains(&e.fstype.as_str()) {
                continue;
            }
            if !e.super_ro && !e.emergency {
                self.writable.insert(e.source.clone());
            } else if e.emergency || self.writable.contains(&e.source) {
                turned.insert(e.source.clone());
            }
        }
        let servers: HashMap<String, String> = entries
            .iter()
            .filter_map(|e| Some((e.source.clone(), e.server.clone()?)))
            .collect();
        for e in &entries {
            if skipped(&e.mount) {
                continue;
            }
            if e.fstype == "autofs" {
                if !hide.contains(&e.mount) {
                    on_demand.push(e.mount.clone());
                }
                continue;
            }
            if !LOCAL.contains(&e.fstype.as_str()) && !NETWORK.contains(&e.fstype.as_str()) {
                continue;
            }
            let ro = e.opts.split(',').any(|o| o == "ro");
            let slot = by_source
                .entry(e.source.clone())
                .or_insert_with(|| (e.fstype.clone(), vec![], true));
            if !slot.1.contains(&e.mount) {
                slot.1.push(e.mount.clone());
            }
            slot.2 &= ro;
        }

        let mut found = vec![];
        for (source, (fstype, mut mounts, readonly)) in by_source {
            mounts.retain(|m| !hide.contains(m));
            if mounts.is_empty() {
                continue;
            }
            // The main mount: "/", else one showing the filesystem's root
            // (`/scratch`, not its `/tmp` bind), else the shortest path.
            mounts.sort_by_key(|m| (m != "/", !top.contains(&m.as_str()), m.len(), m.clone()));
            let server = servers.get(&source).cloned();
            found.push((source, fstype, mounts, readonly, server));
        }
        let asked: Vec<String> = found.iter().map(|f| f.2[0].clone()).collect();
        let mut answers = self.sizes(&asked);

        let mut disks: BTreeMap<String, Disk> = BTreeMap::new();
        for (source, fstype, mounts, readonly, server) in found {
            let network = NETWORK.contains(&fstype.as_str());
            let Some(answer) = answers.remove(&mounts[0]) else {
                continue;
            };
            let stale = answer.stale;
            // A share that stopped answering: is its server there at all?
            let host_up = match (&server, stale) {
                (Some(s), true) => self.host_up(s),
                _ => None,
            };
            // One that has never given its size is still listed when it is
            // not answering, unless it is not ours to look at.
            let size = match answer.sizes {
                Some(s) => s,
                None if stale && !answer.private => Sizes::default(),
                None => continue,
            };
            if size.total == 0 && !stale {
                continue;
            }
            let (key, kind) = if network {
                (source.clone(), DiskKind::Network)
            } else {
                // Only device nodes: a ZFS dataset (`tank/data`) is not a
                // path.
                let dev = Some(&source)
                    .filter(|s| s.starts_with("/dev/"))
                    .and_then(|s| std::fs::canonicalize(s).ok())
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()));
                match dev {
                    Some(d) => (disk_of(&d, 0), DiskKind::Local),
                    None => (source.clone(), DiskKind::Local),
                }
            };
            let model = if kind == DiskKind::Local {
                self.models
                    .entry(key.clone())
                    .or_insert_with(|| model_of(&key))
                    .clone()
            } else {
                None
            };
            let reading = drive_temps.iter().find(|(n, _)| *n == key).map(|(_, r)| *r);
            let disk = disks.entry(key.clone()).or_insert_with(|| Disk {
                name: key.clone(),
                model,
                kind,
                temp: reading.map(|r| r.temp),
                temp_limit: reading.and_then(|r| r.limit),
                filesystems: vec![],
            });
            disk.filesystems.push(Filesystem {
                turned_readonly: turned.contains(&source),
                source,
                fstype,
                mounts,
                total: size.total,
                used: size.used,
                avail: size.avail,
                inodes: size.inodes,
                inodes_free: size.inodes_free,
                readonly,
                stale,
                error: answer.error,
                probe_ms: answer.ms.filter(|_| network),
                server,
                server_up: host_up,
            });
        }

        let mut out: Vec<Disk> = disks.into_values().collect();
        for d in &mut out {
            d.filesystems.sort_by(|a, b| {
                let ka = a.mounts.first().map(|m| m != "/").unwrap_or(true);
                let kb = b.mounts.first().map(|m| m != "/").unwrap_or(true);
                ka.cmp(&kb).then(a.mounts.cmp(&b.mounts))
            });
        }
        let has_root = |d: &Disk| {
            d.filesystems
                .iter()
                .any(|f| f.mounts.iter().any(|m| m == "/"))
        };
        out.sort_by(|a, b| {
            (!has_root(a))
                .cmp(&!has_root(b))
                .then((a.kind as u8).cmp(&(b.kind as u8)))
                .then(a.name.cmp(&b.name))
        });
        for m in on_demand {
            out.push(Disk {
                name: Path::new(&m)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| m.clone()),
                model: None,
                kind: DiskKind::OnDemand,
                temp: None,
                temp_limit: None,
                filesystems: vec![Filesystem {
                    source: "automount".into(),
                    fstype: "autofs".into(),
                    mounts: vec![m],
                    ..Default::default()
                }],
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MI: &str = "\
22 1 0:21 /@ / rw,noatime shared:1 - btrfs /dev/nvme0n1p2 rw,compress=zstd:3,ssd,subvol=/@
45 22 0:21 /@home /home rw,noatime shared:2 - btrfs /dev/nvme0n1p2 rw,subvol=/@home
50 22 259:5 / /data rw,relatime shared:3 - ext4 /dev/nvme1n1p1 rw
51 22 259:5 /sites /home/nate/Sites rw,relatime shared:3 - ext4 /dev/nvme1n1p1 rw
26 49 0:34 / /proc/sys/fs/binfmt_misc rw,relatime shared:13 - autofs systemd-1 rw,fd=43
256 67 0:62 / /home/nate/Rime rw,relatime shared:223 - autofs systemd-1 rw,fd=113
499 256 0:87 / /home/nate/Rime rw,relatime shared:614 - cifs //192.168.1.51/private rw,vers=3.1.1
60 22 0:70 / /mnt/My\\040Disk rw - vfat /dev/sda1 rw
";

    #[test]
    fn parses_mountinfo() {
        let e = parse_mountinfo(MI);
        assert_eq!(e.len(), 8);
        assert_eq!(
            e[0],
            MountEntry {
                id: 22,
                parent: 1,
                super_ro: false,
                emergency: false,
                root: "/@".into(),
                mount: "/".into(),
                opts: "rw,noatime".into(),
                fstype: "btrfs".into(),
                source: "/dev/nvme0n1p2".into(),
                server: None,
            }
        );
        assert_eq!(e[6].fstype, "cifs");
        assert_eq!(e[6].source, "//192.168.1.51/private");
        assert_eq!(e[6].server.as_deref(), Some("192.168.1.51"));
        assert_eq!(e[7].mount, "/mnt/My Disk");
    }

    /// A hung share mounted over a local disk, an automount over a mounted
    /// share, and a mount inside a directory another mount covered.
    const STACKED: &str = "\
42 1 0:30 / / rw - ext4 /dev/sda1 rw
50 42 259:5 / /scratch rw - ext4 /dev/sdb1 rw
51 50 0:90 / /scratch rw - fuse.sshfs nas:/scratch rw
60 42 0:91 / /media rw - cifs //nas/media rw
61 60 0:92 / /media rw - autofs systemd-1 rw
70 42 259:6 / /srv/data rw - ext4 /dev/sdc1 rw
71 42 259:7 / /srv rw - ext4 /dev/sdd1 rw
80 42 259:8 / /home rw - ext4 /dev/sde1 rw
81 80 259:9 / /home/nate/Sites rw - ext4 /dev/sdf1 rw
";

    #[test]
    fn a_path_leads_to_the_mount_on_top() {
        let e = parse_mountinfo(STACKED);
        let id = |p: &str| resolve(&e, p).unwrap().id;
        assert_eq!(id("/"), 42);
        assert_eq!(id("/scratch"), 51);
        assert_eq!(id("/scratch/x"), 51);
        assert_eq!(id("/scratchy"), 42);
        assert_eq!(id("/media"), 61);
        assert_eq!(id("/srv/data"), 71);
        assert_eq!(id("/home/nate/Sites"), 81);
        // The ordinary one: everything is where it says.
        let e = parse_mountinfo(MI);
        let e: Vec<MountEntry> = e
            .into_iter()
            .filter(|m| m.parent != 49 && m.parent != 67)
            .collect();
        assert_eq!(resolve(&e, "/home/nate/Sites").unwrap().id, 45);
    }

    #[test]
    fn reads_what_the_kernel_stopped_writing_to() {
        let e = parse_mountinfo(
            "64 42 8:1 / /data rw,noatime - ext4 /dev/sda1 ro,errors=remount-ro\n\
             65 42 8:2 / /srv rw - ext4 /dev/sdb1 rw,emergency_ro\n\
             66 42 8:3 / /home rw - ext4 /dev/sdc1 rw,errors=remount-ro\n",
        );
        let flags: Vec<_> = e.iter().map(|m| (m.super_ro, m.emergency)).collect();
        assert_eq!(flags, [(true, false), (false, true), (false, false)]);
    }

    #[test]
    fn a_dead_filesystem_is_not_waited_for() {
        let mut s = Storage::default();
        let (_tx, rx) = mpsc::channel();
        let Some(since) = Instant::now().checked_sub(Duration::from_secs(60)) else {
            return;
        };
        s.probes.insert("/mnt/dead".into(), Probe { rx, since });
        let start = Instant::now();
        let out = s.sizes(&["/mnt/dead".to_string()]);
        assert!(out["/mnt/dead"].stale && out["/mnt/dead"].sizes.is_none());
        assert!(start.elapsed() < NET_DEADLINE);
    }

    #[cfg(unix)]
    #[test]
    fn an_error_is_not_a_healthy_answer() {
        let mut s = Storage::default();
        let was = Sizes {
            total: 100,
            used: 10,
            avail: 90,
            ..Default::default()
        };
        s.last.insert("/dev/null/x".into(), was);
        let out = s.sizes(&["/dev/null/x".to_string()]);
        let a = &out["/dev/null/x"];
        assert!(a.stale && a.error.is_some() && !a.private);
        assert_eq!(a.sizes, Some(was));
    }

    #[test]
    fn skips_system_trees() {
        assert!(skipped("/proc/sys/fs/binfmt_misc"));
        assert!(skipped("/run/user/1000/doc"));
        assert!(!skipped("/run/media/nate/usb"));
        assert!(!skipped("/home/nate/Rime"));
    }

    #[test]
    fn share_servers() {
        // cifs from a TrueNAS share, and NFS with and without addr=.
        assert_eq!(
            share_server(
                "//192.168.1.51/private",
                "rw,vers=3.1.1,cache=strict,addr=192.168.1.51,soft"
            )
            .as_deref(),
            Some("192.168.1.51")
        );
        assert_eq!(share_server("//rime/media", "rw").as_deref(), Some("rime"));
        assert_eq!(
            share_server("rime:/mnt/tank", "rw,vers=4.2").as_deref(),
            Some("rime")
        );
        assert_eq!(share_server("/dev/sda1", "rw"), None);
    }
}
