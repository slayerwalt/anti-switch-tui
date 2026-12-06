//! Estimate a weekly quota from the usage this machine recorded and the share
//! of the quota it used: whole week ≈ local usage ÷ used share.
#[cfg(test)]
pub(crate) mod tests;
mod usage;

use std::collections::{BTreeMap, HashSet};

use chrono::DateTime;
use serde::{Deserialize, Serialize};

use crate::{
    model::{AppConfig, Credential},
    quota::{AccountCheck, QuotaBucket},
};
use usage::{LocalUsage, Pool};

const WEEK_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const RESET_JITTER_MS: i64 = 60_000;
const MAX_READINGS: usize = 64;
const MIN_REQUESTS: u64 = 3;
const MIN_DROP: f64 = 0.01;
/// A smaller drop without local requests is rounding, not use elsewhere.
const NOISE: f64 = 0.001;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WeeklyEstimate {
    pub total_tokens: u64,
    pub remaining_tokens: u64,
    pub total_usd: Option<f64>,
    pub remaining_usd: Option<f64>,
    pub observed_requests: u64,
    pub observed_fraction: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeeklyPending {
    MissingCycle,
    UnknownPool,
    UnattributedUsage,
    /// Saved by earlier versions; new results use `Insufficient`.
    Sampling,
    Unused,
    ReadFailed,
    Insufficient { requests: u64, used: f64 },
}

impl WeeklyPending {
    pub(crate) fn label(self) -> String {
        match self {
            Self::MissingCycle => "缺少本周剩余比例或重置时间".into(),
            Self::UnknownPool => "未匹配到此额度对应的模型".into(),
            Self::UnattributedUsage => "本机没有此账号的使用记录".into(),
            Self::Sampling => "样本不足".into(),
            Self::Unused => "本周未使用".into(),
            Self::ReadFailed => "本机会话记录读取失败".into(),
            Self::Insufficient { requests, used } => {
                format!("样本不足：{requests} 次请求，用掉 {:.1}%", used * 100.0)
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Usage {
    requests: u64,
    tokens: u64,
    cost: f64,
    unpriced: bool,
    /// Requests of models that cannot be matched to a bucket.
    unknown: u64,
}

impl Usage {
    fn add(&mut self, other: &Self) {
        self.requests = self.requests.saturating_add(other.requests);
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.cost += other.cost;
        self.unpriced |= other.unpriced;
        self.unknown = self.unknown.saturating_add(other.unknown);
    }
}

/// Usage that local records fully explain, and the share of quota it used.
#[derive(Default)]
struct Sample {
    drop: f64,
    usage: Usage,
}

impl Sample {
    fn include(&mut self, drop: f64, usage: &Usage) {
        if drop > 0.0 && usage.tokens > 0 {
            self.drop += drop;
            self.usage.add(usage);
        }
    }

    fn estimate(&self, remaining: f64) -> Result<WeeklyEstimate, WeeklyPending> {
        if self.drop + 1e-12 < MIN_DROP || self.usage.requests < MIN_REQUESTS {
            return Err(WeeklyPending::Insufficient {
                requests: self.usage.requests,
                used: self.drop,
            });
        }
        let tokens = self.usage.tokens as f64 / self.drop;
        let usd =
            (!self.usage.unpriced && self.usage.cost > 0.0).then(|| self.usage.cost / self.drop);
        Ok(WeeklyEstimate {
            total_tokens: tokens.round() as u64,
            remaining_tokens: (tokens * remaining).round() as u64,
            total_usd: usd,
            remaining_usd: usd.map(|total| total * remaining),
            observed_requests: self.usage.requests,
            observed_fraction: self.drop,
        })
    }
}

/// Quota readings of one weekly bucket in its current cycle. Local usage is
/// measured again at every refresh, so records saved late still count.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WeeklyTracker {
    group: String,
    bucket: String,
    reset_ms: i64,
    #[serde(default)]
    readings: Vec<Reading>,
    /// The cycle began before the previous one was due to end, so the time
    /// since its nominal start may hold requests of the previous cycle.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    early_reset: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Reading {
    at_ms: i64,
    remaining: f64,
}

impl WeeklyTracker {
    fn same_cycle(&self, reset: i64) -> bool {
        self.reset_ms.abs_diff(reset) <= RESET_JITTER_MS as u64
    }

    fn record(&mut self, at_ms: i64, remaining: f64) {
        match self.readings.last().map(|r| r.at_ms) {
            Some(last) if at_ms < last => return,
            Some(last) if at_ms == last => {
                if let Some(reading) = self.readings.last_mut() {
                    reading.remaining = remaining;
                }
            }
            _ => self.readings.push(Reading { at_ms, remaining }),
        }
        if self.readings.len() > MAX_READINGS {
            self.readings.remove(0);
        }
    }

    /// Measures the time local records cover, from the cycle start when they
    /// reach back that far. A drop no local request explains was spent
    /// elsewhere and is left out together with its interval.
    fn sample(&self, since: i64, measure: impl Fn(i64, i64) -> Usage) -> Sample {
        let cycle_start = self.reset_ms - WEEK_MS;
        // A full quota after use means the cycle restarted at that reading.
        let restart = self.readings.iter().rposition(|r| r.remaining >= 1.0);
        let mut points = Vec::new();
        if restart.is_none() && !self.early_reset && since <= cycle_start {
            points.push(Reading {
                at_ms: cycle_start,
                remaining: 1.0,
            });
        }
        points.extend(
            self.readings[restart.unwrap_or(0)..]
                .iter()
                .filter(|r| r.at_ms >= since.max(cycle_start)),
        );
        let mut sample = Sample::default();
        let (Some(first), Some(last)) = (points.first(), points.last()) else {
            return sample;
        };
        let mut run_start = first.remaining;
        let mut run = Usage::default();
        for pair in points.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let usage = measure(a.at_ms, b.at_ms);
            if usage.unknown > 0 || (usage.requests == 0 && a.remaining - b.remaining > NOISE) {
                sample.include(run_start - a.remaining, &run);
                run_start = b.remaining;
                run = Usage::default();
            } else {
                run.add(&usage);
            }
        }
        sample.include(run_start - last.remaining, &run);
        sample
    }
}

impl QuotaBucket {
    fn cycle(&self, now: i64) -> Option<(i64, f64)> {
        if self.disabled || self.id.is_empty() || !self.is_weekly() {
            return None;
        }
        let reset = DateTime::parse_from_rfc3339(self.reset_time.as_deref()?)
            .ok()?
            .timestamp_millis();
        let remaining = self.remaining_fraction?;
        (reset > now && reset - WEEK_MS <= now && (0.0..=1.0).contains(&remaining))
            .then_some((reset, remaining))
    }
}

pub(crate) fn observe(
    config: &AppConfig,
    credential: &Credential,
    check: &mut AccountCheck,
    history: &mut Vec<WeeklyTracker>,
) {
    let now = check
        .checked_at_ms
        .unwrap_or_else(|| check.checked_at.saturating_mul(1000));
    let active: HashSet<_> = check
        .groups
        .iter()
        .flat_map(|g| {
            g.weekly_buckets()
                .map(|b| (g.name.as_str(), b.id.as_str()))
        })
        .collect();
    history.retain(|h| {
        h.reset_ms > now.saturating_sub(WEEK_MS)
            && (check.groups.is_empty() || active.contains(&(h.group.as_str(), h.bucket.as_str())))
    });
    // Local usage is needed from the earliest cycle start still in use.
    let start = check
        .groups
        .iter()
        .flat_map(|g| &g.buckets)
        .filter_map(|b| b.cycle(now))
        .filter(|(_, remaining)| *remaining < 1.0)
        .map(|(reset, _)| reset - WEEK_MS - RESET_JITTER_MS)
        .min();
    let data = start
        .map(|start| LocalUsage::read(config, credential, start, now))
        .unwrap_or_default();
    calibrate(check, history, now, &data);
}

fn calibrate(
    check: &mut AccountCheck,
    history: &mut Vec<WeeklyTracker>,
    now: i64,
    data: &LocalUsage,
) {
    let mut pools = BTreeMap::new();
    for group in &check.groups {
        for b in group.weekly_buckets() {
            if let Some(pool) = Pool::bucket(&group.name, &b.id) {
                *pools.entry(pool).or_insert(0_usize) += 1;
            }
        }
    }
    for group in &mut check.groups {
        for bucket in &mut group.buckets {
            if !bucket.is_weekly() || bucket.disabled {
                continue;
            }
            let result = estimate_bucket(&group.name, bucket, &pools, history, now, data);
            bucket.weekly_pending = result.as_ref().err().copied();
            bucket.weekly_estimate = result.ok();
        }
    }
}

fn estimate_bucket(
    group: &str,
    bucket: &QuotaBucket,
    pools: &BTreeMap<Pool, usize>,
    history: &mut Vec<WeeklyTracker>,
    now: i64,
    data: &LocalUsage,
) -> Result<WeeklyEstimate, WeeklyPending> {
    let Some((reset, remaining)) = bucket.cycle(now) else {
        return Err(if bucket.remaining_fraction == Some(1.0) {
            WeeklyPending::Unused
        } else {
            WeeklyPending::MissingCycle
        });
    };
    let tracker = cycle_tracker(history, group, &bucket.id, reset);
    tracker.record(now, remaining);
    if remaining >= 1.0 {
        return Err(WeeklyPending::Unused);
    }
    let pool = Pool::bucket(group, &bucket.id)
        .filter(|pool| pools.get(pool) == Some(&1))
        .ok_or(WeeklyPending::UnknownPool)?;
    let since = data.coverage()?;
    tracker
        .sample(since, |start, end| data.measure(pool, pools, start, end))
        .estimate(remaining)
}

fn cycle_tracker<'a>(
    history: &'a mut Vec<WeeklyTracker>,
    group: &str,
    bucket: &str,
    reset: i64,
) -> &'a mut WeeklyTracker {
    let previous = history
        .iter()
        .position(|h| h.group == group && h.bucket == bucket);
    let index = match previous {
        Some(i) if history[i].same_cycle(reset) => i,
        _ => {
            let early_reset = previous
                .is_some_and(|i| history[i].reset_ms > reset - WEEK_MS + RESET_JITTER_MS);
            let new = WeeklyTracker {
                group: group.into(),
                bucket: bucket.into(),
                reset_ms: reset,
                readings: Vec::new(),
                early_reset,
            };
            match previous {
                Some(i) => {
                    history[i] = new;
                    i
                }
                None => {
                    history.push(new);
                    history.len() - 1
                }
            }
        }
    };
    &mut history[index]
}
