//! Acknowledged reasons: "I know, stop telling me". An acknowledged reason
//! stays listed, dimmed, and no longer lights the lamp.
//!
//! An acknowledgement ends when its condition clears or gets worse, so it can
//! never hide a new problem. One with a time limit (`rh ack KEY --for 7d`)
//! outlives the condition clearing, for things that come and go.

use crate::model::{Lamp, Level, Reason};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

/// How long after a start an acknowledged condition may take to show up
/// again (shares, other machines) before it counts as having cleared while
/// nobody was watching.
const SETTLE: f64 = 600.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Ack {
    /// The reason's key.
    pub key: String,
    /// The level it was acknowledged at; a higher one lights the lamp again.
    pub level: Level,
    /// Unix seconds.
    pub at: f64,
    /// When it ends by itself, if it does.
    #[serde(default)]
    pub until: Option<f64>,
}

#[derive(Debug, Default)]
pub struct Acks {
    list: Vec<Ack>,
    /// Keys seen lit since the start, so a condition that is gone is told
    /// from one that has not been sampled yet.
    seen: HashSet<String>,
    started: Option<f64>,
}

impl Acks {
    /// Reads the acknowledgements kept from before a restart.
    pub fn load(path: &Path) -> Acks {
        Acks {
            list: std::fs::read_to_string(path)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default(),
            ..Default::default()
        }
    }

    pub fn save(&self, path: &Path) {
        if self.list.is_empty() {
            let _ = std::fs::remove_file(path);
            return;
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Written beside and renamed over, so a crash leaves the old file.
        let tmp = path.with_extension("json.new");
        if std::fs::write(&tmp, serde_json::to_string(&self.list).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    /// Acknowledges a reason that is lit, for `secs` or until it clears.
    pub fn add(&mut self, reason: &Reason, now: f64, secs: Option<f64>) {
        self.remove(&reason.key);
        self.seen.insert(reason.key.clone());
        self.list.push(Ack {
            key: reason.key.clone(),
            level: reason.level,
            at: now,
            until: secs.map(|s| now + s),
        });
    }

    /// Whether there was one to take back.
    pub fn remove(&mut self, key: &str) -> bool {
        let n = self.list.len();
        self.list.retain(|a| a.key != key);
        self.list.len() < n
    }

    /// Ends what is over and moves the rest's reasons from `reasons` to
    /// `acked`. True when an acknowledgement ended.
    pub fn apply(&mut self, lamp: &mut Lamp, now: f64) -> bool {
        let started = *self.started.get_or_insert(now);
        let mut lit = std::mem::take(&mut lamp.reasons);
        lit.append(&mut lamp.acked);
        let n = self.list.len();
        let seen = &mut self.seen;
        self.list.retain(|a| {
            if a.until.is_some_and(|t| now >= t) {
                return false;
            }
            match lit.iter().find(|r| r.key == a.key) {
                Some(r) => {
                    seen.insert(a.key.clone());
                    r.level <= a.level
                }
                None => a.until.is_some() || (!seen.contains(&a.key) && now - started < SETTLE),
            }
        });
        seen.retain(|k| self.list.iter().any(|a| a.key == *k));
        let (mut acked, mut reasons): (Vec<_>, Vec<_>) = lit
            .into_iter()
            .partition(|r| self.list.iter().any(|a| a.key == r.key));
        for v in [&mut acked, &mut reasons] {
            v.sort_by_key(|r| std::cmp::Reverse(r.level));
        }
        lamp.level = reasons.first().map(|r| r.level).unwrap_or_default();
        lamp.reasons = reasons;
        lamp.acked = acked;
        self.list.len() < n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lamp(of: &[(&str, Level)]) -> Lamp {
        let reasons: Vec<Reason> = of
            .iter()
            .map(|(k, l)| Reason {
                level: *l,
                text: format!("{k} text"),
                tab: "storage".into(),
                key: (*k).into(),
                ..Default::default()
            })
            .collect();
        Lamp {
            level: reasons.iter().map(|r| r.level).max().unwrap_or_default(),
            reasons,
            ..Default::default()
        }
    }

    const DISK: (&str, Level) = ("fs:/data", Level::HeadsUp);

    #[test]
    fn an_acknowledged_reason_stops_lighting_the_lamp() {
        let mut a = Acks::default();
        let mut l = lamp(&[DISK, ("cpu.temp", Level::HeadsUp)]);
        a.add(&l.reasons[0], 0.0, None);
        a.apply(&mut l, 0.0);
        assert_eq!(l.reasons.len(), 1);
        assert_eq!(l.reasons[0].key, "cpu.temp");
        assert_eq!(l.acked[0].key, "fs:/data");
        let mut l = lamp(&[DISK]);
        a.apply(&mut l, 5.0);
        assert_eq!(l.level, Level::Calm);
        // Taking it back lights it again.
        assert!(a.remove("fs:/data"));
        a.apply(&mut l, 6.0);
        assert_eq!(l.level, Level::HeadsUp);
        assert!(l.acked.is_empty());
    }

    #[test]
    fn it_ends_when_the_condition_gets_worse() {
        let mut a = Acks::default();
        a.add(&lamp(&[DISK]).reasons[0], 0.0, Some(1e6));
        let mut l = lamp(&[("fs:/data", Level::Act)]);
        assert!(a.apply(&mut l, 5.0));
        assert_eq!(l.level, Level::Act);
        // And stays ended when it is back where it was.
        let mut l = lamp(&[DISK]);
        a.apply(&mut l, 10.0);
        assert_eq!(l.level, Level::HeadsUp);
    }

    #[test]
    fn it_ends_when_the_condition_clears() {
        let mut a = Acks::default();
        a.add(&lamp(&[DISK]).reasons[0], 0.0, None);
        assert!(a.apply(&mut lamp(&[]), 5.0));
        let mut l = lamp(&[DISK]);
        a.apply(&mut l, 10.0);
        assert_eq!(l.level, Level::HeadsUp);
    }

    #[test]
    fn one_with_a_time_limit_outlives_the_condition() {
        let mut a = Acks::default();
        a.add(&lamp(&[DISK]).reasons[0], 0.0, Some(3600.0));
        assert!(!a.apply(&mut lamp(&[]), 5.0));
        let mut l = lamp(&[DISK]);
        a.apply(&mut l, 3599.0);
        assert_eq!(l.level, Level::Calm);
        assert!(a.apply(&mut lamp(&[DISK]), 3600.0));
    }

    #[test]
    fn it_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("rh-acks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("acks.json");
        let mut a = Acks::default();
        a.add(&lamp(&[DISK]).reasons[0], 0.0, None);
        a.save(&path);
        // The share takes a while to be sampled; the acknowledgement waits.
        let mut b = Acks::load(&path);
        assert!(!b.apply(&mut lamp(&[]), 100.0));
        let mut l = lamp(&[DISK]);
        b.apply(&mut l, 160.0);
        assert_eq!(l.level, Level::Calm);
        // One whose condition cleared meanwhile does not wait forever.
        let mut c = Acks::load(&path);
        c.apply(&mut lamp(&[]), 100.0);
        assert!(c.apply(&mut lamp(&[]), 100.0 + SETTLE));
        c.save(&path);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
