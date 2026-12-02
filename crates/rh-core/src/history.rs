//! The lamp's history on disk: one JSON line each time what the lamp says
//! changes, in `$ROUNDHOUSE_STATE_DIR/history.jsonl`. It survives restarts,
//! so "what happened while I was away" has an answer, and it is what the
//! Timeline tab will read.
//!
//! The file is capped: past 1 MiB it moves to `history.1.jsonl` (replacing
//! the one before) and a new file starts. A line is a few hundred bytes, so
//! that is thousands of changes.

use crate::model::{Level, Reason, Snapshot};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

const CAP: u64 = 1 << 20;

/// One change of the lamp.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    /// Unix seconds.
    pub t: f64,
    pub level: Level,
    pub reasons: Vec<EntryReason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acked: Vec<EntryReason>,
    #[serde(default)]
    pub session: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EntryReason {
    pub key: String,
    pub level: Level,
    pub text: String,
}

pub fn file() -> PathBuf {
    crate::paths::state_dir().join("history.jsonl")
}

fn rotated(path: &Path) -> PathBuf {
    path.with_file_name("history.1.jsonl")
}

/// Writes a line when the lamp's state changes: its level, which rules are
/// lit at which level, or the session. A reason's numbers changing
/// ("87°C" to "88°C") is not a change.
#[derive(Default)]
pub struct Recorder {
    last: Option<String>,
    path: Option<PathBuf>,
}

fn reasons_sig(list: &[Reason]) -> String {
    list.iter()
        .map(|r| format!("{}={}", r.key, r.level.as_str()))
        .collect::<Vec<_>>()
        .join(",")
}

fn entry_reasons_sig(list: &[EntryReason]) -> String {
    list.iter()
        .map(|r| format!("{}={}", r.key, r.level.as_str()))
        .collect::<Vec<_>>()
        .join(",")
}

fn snap_sig(s: &Snapshot) -> String {
    format!(
        "{}|{}|{}|{}",
        s.lamp.level.as_str(),
        reasons_sig(&s.lamp.reasons),
        reasons_sig(&s.lamp.acked),
        s.session.is_some()
    )
}

fn entry_sig(e: &Entry) -> String {
    format!(
        "{}|{}|{}|{}",
        e.level.as_str(),
        entry_reasons_sig(&e.reasons),
        entry_reasons_sig(&e.acked),
        e.session
    )
}

fn last_entry(path: &Path) -> Option<Entry> {
    for p in [path.to_path_buf(), rotated(path)] {
        if let Ok(t) = std::fs::read_to_string(&p) {
            if let Some(e) = t
                .lines()
                .rev()
                .find_map(|l| serde_json::from_str::<Entry>(l).ok())
            {
                return Some(e);
            }
        }
    }
    None
}

impl Recorder {
    pub fn new() -> Recorder {
        Recorder::default()
    }

    /// Records into `path` instead of the state directory (tests).
    pub fn at(path: PathBuf) -> Recorder {
        Recorder {
            last: None,
            path: Some(path),
        }
    }

    pub fn record(&mut self, s: &Snapshot) {
        let sig = snap_sig(s);
        if self.last.as_deref() == Some(sig.as_str()) {
            return;
        }
        let path = self.path.clone().unwrap_or_else(file);
        // The first sample after a start is skipped only when it matches the
        // last entry on disk, or when both disk and now are plain calm.
        let first = self.last.is_none();
        self.last = Some(sig.clone());
        if first {
            let prev = last_entry(&path);
            if prev.as_ref().is_some_and(|p| entry_sig(p) == sig) {
                return;
            }
            let now_plain =
                s.lamp.level == Level::Calm && s.lamp.acked.is_empty() && s.session.is_none();
            let prev_plain = prev
                .as_ref()
                .is_none_or(|p| p.level == Level::Calm && p.acked.is_empty() && !p.session);
            if now_plain && prev_plain {
                return;
            }
        }
        let to_entry = |r: &Reason| EntryReason {
            key: r.key.clone(),
            level: r.level,
            text: r.text.clone(),
        };
        let e = Entry {
            t: s.now,
            level: s.lamp.level,
            reasons: s.lamp.reasons.iter().map(to_entry).collect(),
            acked: s.lamp.acked.iter().map(to_entry).collect(),
            session: s.session.is_some(),
        };
        let _ = append(&path, &e);
    }
}

fn append(path: &Path, e: &Entry) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        crate::paths::ensure_state_dir(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > CAP) {
        std::fs::rename(path, rotated(path))?;
    }
    let mut f = crate::paths::open_private_append(path)?;
    let mut line = serde_json::to_string(e).map_err(std::io::Error::other)?;
    line.push('\n');
    f.write_all(line.as_bytes())
}

/// Every entry at or after `since` (Unix seconds), oldest first, from the
/// rotated file and the current one. Lines that do not parse are skipped.
pub fn read(path: &Path, since: f64) -> Vec<Entry> {
    [rotated(path), path.to_path_buf()]
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .flat_map(|t| {
            t.lines()
                .filter_map(|l| serde_json::from_str::<Entry>(l).ok())
                .collect::<Vec<_>>()
        })
        .filter(|e| e.t >= since)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Reason;

    fn snap(t: f64, level: Level, text: &str) -> Snapshot {
        let mut s = Snapshot {
            now: t,
            ..Default::default()
        };
        s.lamp.level = level;
        if level != Level::Calm {
            s.lamp.reasons.push(Reason {
                level,
                text: text.into(),
                tab: "machine".into(),
                key: "cpu.temp".into(),
                ..Default::default()
            });
        }
        s
    }

    #[test]
    fn records_changes_only() {
        let dir = std::env::temp_dir().join(format!("rh-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("history.jsonl");
        let mut r = Recorder::at(path.clone());
        r.record(&snap(1.0, Level::Calm, ""));
        r.record(&snap(2.0, Level::HeadsUp, "CPU is at 87°C (limit 95°C)"));
        r.record(&snap(3.0, Level::HeadsUp, "CPU is at 88°C (limit 95°C)"));
        r.record(&snap(4.0, Level::Calm, ""));
        let all = read(&path, 0.0);
        // The calm start is not an event; the second reading is the same
        // state with another number.
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].reasons[0].text, "CPU is at 87°C (limit 95°C)");
        assert_eq!(all[1].level, Level::Calm);
        assert_eq!(read(&path, 3.5).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_past_the_cap() {
        let dir = std::env::temp_dir().join(format!("rh-history-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.jsonl");
        std::fs::write(&path, vec![b'\n'; (CAP + 1) as usize]).unwrap();
        let mut r = Recorder::at(path.clone());
        r.record(&snap(
            5.0,
            Level::Act,
            "CPU is slowing itself down for heat",
        ));
        assert!(rotated(&path).exists());
        assert_eq!(read(&path, 0.0).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn records_recovery_after_restart_and_acked_transitions() {
        let dir = std::env::temp_dir().join(format!("rh-history-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("history.jsonl");
        let mut r1 = Recorder::at(path.clone());
        r1.record(&snap(1.0, Level::HeadsUp, "CPU is at 87°C (limit 95°C)"));

        // Acknowledging the reason logs a distinct entry rather than plain calm.
        let mut acked = snap(2.0, Level::Calm, "");
        acked.lamp.acked.push(Reason {
            level: Level::HeadsUp,
            text: "CPU is at 87°C (limit 95°C)".into(),
            tab: "machine".into(),
            key: "cpu.temp".into(),
            ..Default::default()
        });
        r1.record(&acked);
        let all = read(&path, 0.0);
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].acked.len(), 1);

        // Restarting when now calm records the recovery instead of leaving the
        // prior non-calm entry open forever.
        let mut r2 = Recorder::at(path.clone());
        r2.record(&snap(10.0, Level::Calm, ""));
        let all = read(&path, 0.0);
        assert_eq!(all.len(), 3);
        assert_eq!(all[2].level, Level::Calm);
        assert!(all[2].acked.is_empty());

        // Restarting again while still plain calm adds nothing.
        let mut r3 = Recorder::at(path.clone());
        r3.record(&snap(20.0, Level::Calm, ""));
        assert_eq!(read(&path, 0.0).len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
