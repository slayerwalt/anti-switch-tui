//! Calibrate one weekly quota bucket from dated local usage and server readings.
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
const RECHECK_INTERVALS: usize = 16;
const MIN_REQUESTS: u64 = 3;
const MIN_DROP: f64 = 0.01;

/// 按 agy-powertools 的样本阈值标记可信度；不是统计置信区间。
/// 缺少参考费率时保持未知。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeeklyConfidence {
    #[default]
    Unknown,
    Low,
    Medium,
}

impl WeeklyConfidence {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Unknown => "未知",
            Self::Low => "低",
            Self::Medium => "中",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WeeklyEstimate {
    pub total_tokens: u64,
    pub remaining_tokens: u64,
    pub total_usd: Option<f64>,
    pub remaining_usd: Option<f64>,
    pub observed_requests: u64,
    pub observed_fraction: f64,
    #[serde(default)]
    pub confidence: WeeklyConfidence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeeklyPending {
    MissingCycle,
    UnknownPool,
    UnattributedUsage,
    Sampling,
}

impl WeeklyPending {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::MissingCycle => "缺少本期有效的剩余比例或重置时间，请再刷新。",
            Self::UnknownPool => "无法唯一确定此额度桶对应的模型用量。",
            Self::UnattributedUsage => "缺少能归属到此账号和采样区间的本机会话用量。",
            Self::Sampling => {
                "继续使用此账号后刷新，累计至少 3 次请求和 1 个百分点的净降幅即可估算。"
            }
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Usage {
    requests: u64,
    tokens: u64,
    cost: f64,
    unpriced: bool,
}

impl Usage {
    fn add(&mut self, other: &Self) {
        self.requests = self.requests.saturating_add(other.requests);
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.cost += other.cost;
        self.unpriced |= other.unpriced;
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Segment {
    drop: f64,
    usage: Usage,
}

impl Segment {
    fn include(&mut self, drop: f64, usage: &Usage) {
        if drop > 0.0 && usage.tokens > 0 {
            self.drop += drop;
            self.usage.add(usage);
        }
    }

    fn estimate(&self, remaining: f64) -> Option<WeeklyEstimate> {
        if self.drop + 1e-12 < MIN_DROP
            || self.usage.requests < MIN_REQUESTS
            || self.usage.tokens == 0
        {
            return None;
        }
        let tokens = self.usage.tokens as f64 / self.drop;
        let usd =
            (!self.usage.unpriced && self.usage.cost > 0.0).then(|| self.usage.cost / self.drop);
        let confidence = if usd.is_none() {
            WeeklyConfidence::Unknown
        } else if self.drop + 1e-12 >= 0.05 && self.usage.requests >= 8 {
            WeeklyConfidence::Medium
        } else {
            WeeklyConfidence::Low
        };
        Some(WeeklyEstimate {
            total_tokens: tokens.round() as u64,
            remaining_tokens: (tokens * remaining).round() as u64,
            total_usd: usd,
            remaining_usd: usd.map(|total| total * remaining),
            observed_requests: self.usage.requests,
            observed_fraction: self.drop,
            confidence,
        })
    }
}

// Only bounded per-bucket aggregates are stored in the private account record.
// Closed runs survive switches and gaps. A live run uses its net fraction so
// intermediate rebounds and requests between equal readings are not lost.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WeeklyTracker {
    group: String,
    bucket: String,
    reset_ms: i64,
    base: Calibration,
    readings: Vec<Reading>,
    // Recheck the initial cycle prefix while the original baseline is retained.
    // Older stores omit this field and keep their existing calibration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prefix_start_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Reading {
    at_ms: i64,
    remaining: f64,
    usage: Option<Usage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Calibration {
    at_ms: i64,
    remaining: f64,
    run_start: f64,
    run_usage: Usage,
    closed: Segment,
    prefix: Option<Segment>,
}

impl Calibration {
    fn start(at_ms: i64, remaining: f64, usage: Option<Usage>) -> Self {
        let prefix = usage
            .filter(|u| remaining < 1.0 && u.tokens > 0)
            .map(|usage| Segment {
                drop: 1.0 - remaining,
                usage,
            });
        Self {
            at_ms,
            remaining,
            run_start: remaining,
            run_usage: Usage::default(),
            closed: Segment::default(),
            prefix,
        }
    }

    fn advance(&mut self, at_ms: i64, remaining: f64, usage: Option<Usage>) {
        if at_ms < self.at_ms || (at_ms == self.at_ms && remaining == self.remaining) {
            return;
        }
        if remaining == 1.0 && self.remaining < 1.0 {
            *self = Self::start(at_ms, remaining, None);
            return;
        }
        match usage {
            Some(u) if u.requests > 0 || remaining >= self.remaining => self.run_usage.add(&u),
            None if remaining == self.remaining => {}
            _ => {
                self.closed
                    .include(self.run_start - self.remaining, &self.run_usage);
                self.run_start = remaining;
                self.run_usage = Usage::default();
                self.prefix = None;
            }
        }
        self.remaining = remaining;
        self.at_ms = at_ms;
    }

    fn estimate(&self) -> Option<WeeklyEstimate> {
        if self.remaining >= 1.0 {
            return None;
        }
        let mut measured = self.closed.clone();
        measured.include(self.run_start - self.remaining, &self.run_usage);
        measured.estimate(self.remaining).or_else(|| {
            // The prefix is usable only while local history covers the cycle.
            let mut entire = self.prefix.clone()?;
            entire.drop = 1.0 - self.remaining;
            entire.usage.add(&self.run_usage);
            entire.estimate(self.remaining)
        })
    }
}

impl WeeklyTracker {
    fn scan_start(&self) -> i64 {
        self.prefix_start_ms.unwrap_or(self.base.at_ms)
    }

    fn same_cycle(&self, reset: i64) -> bool {
        self.reset_ms.abs_diff(reset) <= 60_000
    }

    fn record(
        &mut self,
        at_ms: i64,
        remaining: f64,
        measure: impl Fn(i64, i64) -> Option<Usage>,
    ) -> Option<WeeklyEstimate> {
        let last = self.readings.last_mut();
        let last_at = last.as_ref().map_or(self.base.at_ms, |p| p.at_ms);
        if at_ms < last_at {
            return None;
        }
        if at_ms == last_at {
            if let Some(p) = last {
                p.remaining = remaining;
            } else {
                self.base.advance(at_ms, remaining, None);
            }
        } else {
            self.readings.push(Reading {
                at_ms,
                remaining,
                usage: None,
            });
        }

        // Requests completed before the first reading can be flushed later too.
        // Never substitute newer usage or a partial rescan for this exact prefix.
        if let Some(usage) = self
            .prefix_start_ms
            .and_then(|start| measure(start, self.base.at_ms))
        {
            if self.base.remaining < 1.0
                && usage.tokens > 0
                && self.base.prefix.as_ref().is_none_or(|prefix| {
                    usage.requests >= prefix.usage.requests && usage.tokens >= prefix.usage.tokens
                })
            {
                self.base.prefix = Some(Segment {
                    drop: 1.0 - self.base.remaining,
                    usage,
                });
            }
        }

        // Native writers can flush a completed request after our first scan.
        // Reevaluate its actual interval; a later request cannot fill an earlier gap.
        let mut current = self.base.clone();
        let trim = self.readings.len() > RECHECK_INTERVALS;
        for (index, reading) in self.readings.iter_mut().enumerate() {
            if let Some(usage) = measure(current.at_ms, reading.at_ms) {
                if reading
                    .usage
                    .as_ref()
                    .is_none_or(|old| usage.requests >= old.requests && usage.tokens >= old.tokens)
                {
                    reading.usage = Some(usage);
                }
            }
            current.advance(reading.at_ms, reading.remaining, reading.usage.clone());
            if trim && index == 0 {
                self.base = current.clone();
                self.prefix_start_ms = None;
            }
        }
        if trim {
            self.readings.remove(0);
        }
        current.estimate()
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
            g.buckets
                .iter()
                .filter(|b| b.is_weekly() && !b.disabled)
                .map(|b| (g.name.as_str(), b.id.as_str()))
        })
        .collect();
    history.retain(|h| {
        h.reset_ms > now.saturating_sub(WEEK_MS)
            && (check.groups.is_empty() || active.contains(&(h.group.as_str(), h.bucket.as_str())))
    });
    let start = check
        .groups
        .iter()
        .flat_map(|g| g.buckets.iter().map(move |b| (&g.name, b)))
        .filter_map(|(name, b)| {
            let (reset, _) = b.cycle(now)?;
            Some(
                history
                    .iter()
                    .find(|h| h.group == *name && h.bucket == b.id && h.same_cycle(reset))
                    .map_or(reset - WEEK_MS, WeeklyTracker::scan_start),
            )
        })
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
        for b in group
            .buckets
            .iter()
            .filter(|b| b.is_weekly() && !b.disabled)
        {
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
            bucket.weekly_estimate = None;
            bucket.weekly_pending = Some(WeeklyPending::MissingCycle);
            let Some((reset, fraction)) = bucket.cycle(now) else {
                continue;
            };
            bucket.weekly_pending = Some(WeeklyPending::UnknownPool);
            let Some(pool) = Pool::bucket(&group.name, &bucket.id) else {
                continue;
            };
            if pools.get(&pool) != Some(&1) {
                continue;
            }
            let previous = history
                .iter()
                .position(|h| h.group == group.name && h.bucket == bucket.id);
            let measure = |start, end| data.measure(pool, &pools, start, end);
            bucket.weekly_pending = Some(WeeklyPending::Sampling);
            match previous {
                Some(i) if history[i].same_cycle(reset) => {
                    let tracker = &mut history[i];
                    bucket.weekly_estimate = tracker.record(now, fraction, measure);
                    if tracker.readings.last().is_none_or(|r| r.usage.is_none()) {
                        bucket.weekly_pending = Some(WeeklyPending::UnattributedUsage);
                    }
                }
                _ => {
                    let start = reset - WEEK_MS;
                    // An early reset can overlap the preceding cycle. Start a
                    // new baseline rather than counting the same requests twice.
                    let prefix_start_ms = previous
                        .is_none_or(|i| history[i].reset_ms <= start)
                        .then_some(start);
                    let usage = prefix_start_ms.and_then(|start| measure(start, now));
                    if usage.is_none() {
                        bucket.weekly_pending = Some(WeeklyPending::UnattributedUsage);
                    }
                    let base = Calibration::start(now, fraction, usage);
                    bucket.weekly_estimate = base.estimate();
                    let new = WeeklyTracker {
                        group: group.name.clone(),
                        bucket: bucket.id.clone(),
                        reset_ms: reset,
                        base,
                        readings: Vec::new(),
                        prefix_start_ms: prefix_start_ms.filter(|_| fraction < 1.0),
                    };
                    if let Some(i) = previous {
                        history[i] = new;
                    } else {
                        history.push(new);
                    }
                }
            }
            if bucket.weekly_estimate.is_some() {
                bucket.weekly_pending = None;
            }
        }
    }
}
