//! Each node's score once an hour (1.23), for the dashboard's trend and
//! `pumasi score --days`. The score is the one placement uses
//! ([`State::provider_score`]); the first monitor flush of each UTC hour
//! records it for every member, and days are kept for
//! [`SCORE_HISTORY_DAYS`].

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use pumasi_proto::verify::{SCORE_HISTORY_DAYS, ScoreSeries};
use tracing::warn;

use crate::state::{State, now_unix};

/// An hour without a score (the node was not a member yet, or the
/// control plane was down).
pub const NO_SCORE: u16 = u16::MAX;

#[derive(Default)]
pub(crate) struct ScoreHistory {
    /// By (node id, UTC day number): 24 hourly scores.
    pub days: BTreeMap<(String, i32), Vec<u16>>,
    dirty: BTreeSet<(String, i32)>,
    last_hour: u64,
    /// Members with a score this hour.
    recorded: usize,
    pruned_day: i32,
}

fn day_hour(unix: u64) -> (i32, usize) {
    ((unix / 86_400) as i32, ((unix % 86_400) / 3_600) as usize)
}

impl State {
    pub(crate) fn load_scores(&mut self) -> Result<()> {
        let (today, _) = day_hour(now_unix());
        for (k, r) in self.store.score_days(today - SCORE_HISTORY_DAYS as i32)? {
            self.scores.days.insert(k, r);
        }
        Ok(())
    }

    /// Records every member's score once per hour: the first flush of
    /// the hour records them all, and a node that joins later in the hour
    /// is recorded at the next flush.
    pub(crate) fn record_scores(&mut self, now: u64) {
        let hour = now / 3_600;
        let new_hour = hour != self.scores.last_hour;
        if !new_hour && self.scores.recorded == self.members.len() {
            return;
        }
        if new_hour {
            self.scores.last_hour = hour;
            self.scores.recorded = 0;
        }
        let (day, h) = day_hour(now);
        let ids: Vec<String> = self.members.keys().cloned().collect();
        let mut recorded = 0;
        for id in ids {
            let key = (id, day);
            if !new_hour
                && self
                    .scores
                    .days
                    .get(&key)
                    .is_some_and(|r| r.get(h).is_some_and(|s| *s != NO_SCORE))
            {
                recorded += 1;
                continue;
            }
            let Some(s) = self.provider_score(&key.0) else {
                continue;
            };
            let rec = self
                .scores
                .days
                .entry(key.clone())
                .or_insert_with(|| vec![NO_SCORE; 24]);
            rec.resize(24, NO_SCORE);
            rec[h] = s.score.min(1000) as u16;
            self.scores.dirty.insert(key);
            recorded += 1;
        }
        self.scores.recorded = recorded;
    }

    /// Records this hour's scores if not done yet, writes the days that
    /// changed, and drops old days once a day (with the monitor's flush).
    pub(crate) fn flush_scores(&mut self) {
        let now = now_unix();
        self.record_scores(now);
        let (today, _) = day_hour(now);
        let dirty = std::mem::take(&mut self.scores.dirty);
        let rows: Vec<((String, i32), Vec<u16>)> = dirty
            .into_iter()
            .filter_map(|k| self.scores.days.get(&k).map(|r| (k, r.clone())))
            .collect();
        let before = today - SCORE_HISTORY_DAYS as i32;
        let prune = (self.scores.pruned_day != today).then_some(before);
        if rows.is_empty() && prune.is_none() {
            return;
        }
        if prune.is_some() {
            self.scores.days.retain(|(_, d), _| *d >= before);
            self.scores.pruned_day = today;
        }
        if let Err(e) = self.store.put_score_days(&rows, prune) {
            warn!("persist scores: {e:#}");
        }
    }

    /// Every node's hourly scores over the last `days` days (today
    /// included), oldest first; nodes no longer members are left out.
    pub fn score_history(&self, days: u32) -> Vec<ScoreSeries> {
        let days = days.clamp(1, SCORE_HISTORY_DAYS);
        let (today, _) = day_hour(now_unix());
        let from = today - days as i32 + 1;
        let mut by_node: BTreeMap<&str, Vec<(u64, u16)>> = BTreeMap::new();
        for ((node, day), hours) in self.scores.days.range((String::new(), from)..) {
            if *day < from || !self.members.contains_key(node) {
                continue;
            }
            let points = by_node.entry(node.as_str()).or_default();
            for (h, s) in hours.iter().enumerate() {
                if *s != NO_SCORE {
                    points.push((*day as u64 * 86_400 + h as u64 * 3_600, *s));
                }
            }
        }
        let mut out: Vec<ScoreSeries> = by_node
            .into_iter()
            .map(|(node, mut points)| {
                points.sort_unstable();
                ScoreSeries {
                    node: node.to_string(),
                    name: self.node_name(node),
                    points,
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name).then(a.node.cmp(&b.node)));
        out
    }
}
