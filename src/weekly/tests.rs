use super::*;
use crate::{
    model::{DesktopMode, KeyringMode},
    protocol::{blob, varint},
    quota::QuotaGroup,
};
use rusqlite::{params, Connection};
use std::{
    fs,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

pub(crate) const BASE: i64 = 1_790_000_000;
const DAY: i64 = 86400;

fn num(field: u64, value: u64) -> Vec<u8> {
    [varint(field * 8), varint(value)].concat()
}

pub(crate) fn reading(at: i64, fraction: f64, reset: i64) -> AccountCheck {
    AccountCheck {
        checked_at: at,
        groups: vec![QuotaGroup {
            name: "Gemini".into(),
            buckets: vec![QuotaBucket {
                id: "gemini-weekly".into(),
                window: "WEEKLY".into(),
                remaining_fraction: Some(fraction),
                reset_time: Some(DateTime::from_timestamp(reset, 0).unwrap().to_rfc3339()),
                ..Default::default()
            }],
        }],
        ..Default::default()
    }
}

fn modified(path: &Path, seconds: i64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(seconds as u64))
        .unwrap();
}

/// Requests at `BASE + 15`, `+ 30` and `+ 45` each use 1.05M tokens, worth
/// $2.60 at the Carbon standard rate. Model calls record usage on their step;
/// the compaction call at step 4 mirrors request 3 in field 28.
pub(crate) fn conversations(config: &AppConfig, credential: &Credential) {
    let dir = config.gemini_dir.join("antigravity/conversations");
    fs::create_dir_all(&dir).unwrap();
    let login = config.gemini_dir.join("jetski-standalone-oauth-token");
    let native = crate::account::native_payload(credential, None).unwrap();
    fs::write(&login, serde_json::to_vec(&native).unwrap()).unwrap();
    modified(&login, BASE - 10 * DAY);
    let path = dir.join("fixture.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE steps(idx INTEGER PRIMARY KEY, step_type INTEGER, metadata BLOB);
        CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB);",
    )
    .unwrap();
    let tokens = [
        num(1, 1427),
        num(2, 358_000),
        num(5, 640_000),
        num(3, 52_000),
    ]
    .concat();
    for idx in 1..=4_u64 {
        let time = blob(1, &num(1, BASE as u64 + idx * 15));
        let request = format!("request-{}", idx.min(3));
        let usage = [tokens.clone(), blob(7, request.as_bytes())].concat();
        let (step_type, record) = if idx == 4 {
            (23, blob(28, &blob(2, &usage)))
        } else {
            (15, blob(9, &usage))
        };
        db.execute(
            "INSERT INTO steps VALUES (?1,?2,?3)",
            params![idx, step_type, [time, record].concat()],
        )
        .unwrap();
    }
    drop(db);
    // Both frontends may see copies of the same conversation.
    let cli = config.gemini_dir.join("antigravity-cli/conversations");
    fs::create_dir_all(&cli).unwrap();
    fs::copy(&path, cli.join("fixture.db")).unwrap();
    modified(&path, BASE + 100);
    modified(&cli.join("fixture.db"), BASE + 100);
}

fn config(root: &Path) -> AppConfig {
    AppConfig {
        gemini_dir: root.join("gemini"),
        data_dir: root.join("store"),
        config_dir: root.join("config"),
        db_path: None,
        keyring: KeyringMode::Off,
        desktop_mode: DesktopMode::Native,
    }
}

fn tracker(readings: &[(i64, f64)]) -> WeeklyTracker {
    WeeklyTracker {
        group: "Gemini".into(),
        bucket: "gemini-weekly".into(),
        reset_ms: WEEK_MS,
        readings: readings
            .iter()
            .map(|&(at_ms, remaining)| Reading { at_ms, remaining })
            .collect(),
        early_reset: false,
    }
}

fn usage(requests: u64, tokens: u64, cost: f64) -> Usage {
    Usage {
        requests,
        tokens,
        cost,
        ..Usage::default()
    }
}

#[test]
fn native_usage_is_deduplicated_account_scoped_and_cannot_cross_resets() {
    let temp = crate::test_support::temp_dir();
    let config = config(temp.path());
    let user = crate::account::parse_credential(&serde_json::json!({"refresh_token":"test-rt","access_token":"test-at","email":"one@example.test","expires_at":2_000_000_000})).unwrap();
    conversations(&config, &user);
    let mut history = Vec::new();
    let run = |at, fraction, reset, credential: &Credential, history: &mut Vec<_>| {
        let mut check = reading(at, fraction, reset);
        observe(&config, credential, &mut check, history);
        check.groups.remove(0).buckets.remove(0)
    };
    let reset = BASE + 6 * DAY;
    // No local request explains the drop before the first refresh.
    let first = run(BASE, 0.97, reset, &user, &mut history);
    assert!(first.weekly_estimate.is_none());
    assert_eq!(
        first.weekly_pending,
        Some(WeeklyPending::Insufficient {
            requests: 0,
            used: 0.0
        })
    );
    let sampled = run(BASE + 61, 0.91, reset, &user, &mut history)
        .weekly_estimate
        .unwrap();
    assert_eq!(
        (
            sampled.observed_requests,
            sampled.total_tokens,
            sampled.remaining_tokens
        ),
        (3, 52_500_000, 47_775_000)
    );
    assert!((sampled.total_usd.unwrap() - 130.).abs() < 1e-8);
    assert!((sampled.remaining_usd.unwrap() - 118.30).abs() < 1e-8);
    let idle = run(BASE + 80, 0.91, reset + 1, &user, &mut history)
        .weekly_estimate
        .unwrap();
    assert_eq!(idle.observed_requests, 3);
    let other = Credential {
        email: "two@example.test".into(),
        refresh_token: "other-rt".into(),
        ..user.clone()
    };
    let other_sample = run(BASE + 90, 0.9, reset, &other, &mut vec![]);
    assert_eq!(
        other_sample.weekly_pending,
        Some(WeeklyPending::UnattributedUsage)
    );
    assert!(other_sample.weekly_estimate.is_none());
    // This cycle began before the last one was due to end.
    let new_cycle = run(BASE + 100, 0.98, BASE + 7 * DAY + 90, &user, &mut history);
    assert!(new_cycle.weekly_estimate.is_none());
    assert_eq!(history.len(), 1);
    assert!(history[0].early_reset);
}

#[test]
fn whole_cycle_is_used_only_when_local_records_cover_it() {
    let prefix = |start: i64, end: i64| {
        if (start, end) == (0, 10) {
            usage(3, 80_000, 1.0)
        } else {
            Usage::default()
        }
    };
    let mut week = tracker(&[(10, 0.9)]);
    let estimate = week.sample(0, prefix).estimate(0.9).unwrap();
    assert_eq!(
        (estimate.total_tokens, estimate.remaining_tokens),
        (800_000, 720_000)
    );
    assert!((estimate.total_usd.unwrap() - 10.0).abs() < 1e-8);
    // Records that start later, or a cycle that reset early, miss part of it.
    assert!(week.sample(5, prefix).estimate(0.9).is_err());
    week.early_reset = true;
    assert!(week.sample(0, prefix).estimate(0.9).is_err());

    let unpriced = tracker(&[(10, 0.9)])
        .sample(0, |_, _| Usage {
            unpriced: true,
            ..usage(3, 80_000, 1.0)
        })
        .estimate(0.9)
        .unwrap();
    assert_eq!(
        (
            unpriced.total_tokens,
            unpriced.total_usd,
            unpriced.remaining_usd
        ),
        (800_000, None, None)
    );
    assert!(matches!(
        tracker(&[(10, 0.995)]).sample(0, prefix).estimate(0.995),
        Err(WeeklyPending::Insufficient { requests: 3, .. })
    ));
    assert!(tracker(&[(10, 0.9)])
        .sample(0, |_, _| usage(2, 80_000, 1.0))
        .estimate(0.9)
        .is_err());
}

#[test]
fn drops_without_local_requests_are_left_out() {
    let week = tracker(&[(10, 0.8), (20, 0.7), (25, 0.6995), (30, 0.65)]);
    let estimate = week
        .sample(0, |start, end| match (start, end) {
            (0, 10) => usage(3, 400_000, 4.0),
            (25, 30) => usage(3, 100_000, 1.0),
            // (10, 20] was spent on another device; (20, 25] is rounding.
            _ => Usage::default(),
        })
        .estimate(0.65)
        .unwrap();
    // 500k tokens over the 25 points that local requests explain.
    assert_eq!(estimate.total_tokens, 2_000_000);
    assert_eq!(estimate.observed_requests, 6);
    assert!((estimate.observed_fraction - 0.25).abs() < 1e-9);
    assert!((estimate.total_usd.unwrap() - 20.0).abs() < 1e-8);
}

#[test]
fn late_records_count_only_in_their_billed_interval() {
    let mut week = tracker(&[(10, 0.97), (20, 0.91)]);
    // Until the native client saves the requests, the drop is unexplained.
    assert!(week
        .sample(5, |_, _| Usage::default())
        .estimate(0.91)
        .is_err());
    let flushed = |start: i64, end: i64| {
        if (start, end) == (10, 20) {
            usage(3, 3_150_000, 7.8)
        } else {
            Usage::default()
        }
    };
    let estimate = week.sample(5, flushed).estimate(0.91).unwrap();
    assert_eq!(estimate.total_tokens, 52_500_000);
    assert!((estimate.total_usd.unwrap() - 130.).abs() < 1e-8);
    // Requests billed after a gap cannot explain the drop before them.
    week.record(30, 0.91);
    let later = |start: i64, end: i64| {
        if (start, end) == (20, 30) {
            usage(3, 3_150_000, 7.8)
        } else {
            Usage::default()
        }
    };
    assert!(week.sample(5, later).estimate(0.91).is_err());
}

#[test]
fn a_full_reading_restarts_the_cycle_and_readings_stay_bounded() {
    let week = tracker(&[(10, 0.8), (20, 1.0), (30, 0.9)]);
    let estimate = week
        .sample(0, |_, _| usage(3, 100_000, 1.0))
        .estimate(0.9)
        .unwrap();
    assert_eq!(
        (estimate.total_tokens, estimate.observed_requests),
        (1_000_000, 3)
    );

    let mut week = tracker(&[]);
    week.record(10, 0.9);
    week.record(5, 0.5); // Older than the last reading.
    week.record(10, 0.8);
    assert_eq!(week.readings.len(), 1);
    assert!((week.readings[0].remaining - 0.8).abs() < 1e-12);
    for at in 11..200 {
        week.record(at, 0.8);
    }
    assert_eq!(week.readings.len(), MAX_READINGS);
    assert_eq!(week.readings[0].at_ms, 200 - MAX_READINGS as i64);
}

#[test]
fn missing_ambiguous_unused_disabled_and_expired_weekly_buckets_do_not_get_estimates() {
    let mut check = reading(BASE, 0.91, BASE + DAY);
    let original = check.groups[0].buckets[0].clone();
    check.groups[0].buckets.extend([
        QuotaBucket {
            id: "gemini-weekly-2".into(),
            ..original.clone()
        },
        QuotaBucket {
            id: "gemini-5h".into(),
            window: "5h".into(),
            ..original.clone()
        },
        QuotaBucket {
            disabled: true,
            ..original.clone()
        },
        QuotaBucket {
            reset_time: None,
            ..original.clone()
        },
        QuotaBucket {
            remaining_fraction: None,
            ..original.clone()
        },
        QuotaBucket {
            id: "3p-weekly".into(),
            remaining_fraction: Some(1.0),
            reset_time: None,
            ..original
        },
    ]);
    calibrate(&mut check, &mut vec![], BASE * 1000, &LocalUsage::default());
    let buckets = &check.groups[0].buckets;
    assert_eq!(buckets[0].weekly_pending, Some(WeeklyPending::UnknownPool));
    assert_eq!(buckets[1].weekly_pending, Some(WeeklyPending::UnknownPool));
    assert_eq!(buckets[2].weekly_pending, None);
    assert_eq!(buckets[3].weekly_pending, None);
    assert_eq!(buckets[4].weekly_pending, Some(WeeklyPending::MissingCycle));
    assert_eq!(buckets[5].weekly_pending, Some(WeeklyPending::MissingCycle));
    assert_eq!(buckets[6].weekly_pending, Some(WeeklyPending::Unused));
    assert!(buckets.iter().all(|b| b.weekly_estimate.is_none()));
    assert!(buckets[0].cycle((BASE + DAY) * 1000).is_none());
}

#[test]
fn live_wal_is_visible_and_a_changed_login_moves_the_coverage_start() {
    let temp = crate::test_support::temp_dir();
    let config = config(temp.path());
    let user = crate::account::parse_credential(&serde_json::json!({
        "refresh_token":"fixture-rt","access_token":"fixture-at","email":"wal@example.test","expires_at":2_000_000_000
    })).unwrap();
    conversations(&config, &user);
    let path = config
        .gemini_dir
        .join("antigravity/conversations/fixture.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    let usage = [num(1, 1427), num(3, 10)].concat();
    let meta = [blob(1, &num(1, (BASE + 150) as u64)), blob(9, &usage)].concat();
    writer
        .execute("INSERT INTO steps VALUES(5,23,?1)", [meta])
        .unwrap();
    modified(&path, BASE - DAY);
    modified(&path.with_extension("db-wal"), BASE + 151);
    let start = (BASE + 120) * 1000;
    let end = (BASE + 180) * 1000;
    let read = || LocalUsage::read(&config, &user, start, end);
    let data = read();
    assert_eq!(data.coverage(), Ok(start));
    let found = data.measure(
        Pool::Gemini,
        &BTreeMap::from([(Pool::Gemini, 1)]),
        start,
        end,
    );
    assert_eq!((found.requests, found.tokens), (1, 10));
    modified(
        &config.gemini_dir.join("jetski-standalone-oauth-token"),
        BASE + 140,
    );
    // Usage before the new login cannot be attributed to this account.
    assert_eq!(read().coverage(), Ok((BASE + 140) * 1000));
}

#[test]
fn oversized_generations_and_malformed_steps_do_not_hide_usage() {
    let temp = crate::test_support::temp_dir();
    let config = config(temp.path());
    let user = crate::account::parse_credential(&serde_json::json!({
        "refresh_token":"large-rt","access_token":"large-at","email":"large@example.test","expires_at":2_000_000_000
    })).unwrap();
    conversations(&config, &user);
    let db = Connection::open(
        config
            .gemini_dir
            .join("antigravity/conversations/fixture.db"),
    )
    .unwrap();
    // A model this version does not know is named only by its generation
    // record, which also carries a prompt larger than any login record.
    let usage = [num(1, 9999), num(2, 1000), blob(7, b"request-future")].concat();
    let step = [blob(1, &num(1, (BASE + 60) as u64)), blob(9, &usage)].concat();
    let prompt = vec![0_u8; 9 << 20];
    let chat = [
        num(3, 9999),
        blob(21, b"Gemini 9 Future (High)"),
        blob(2, &prompt),
    ]
    .concat();
    db.execute("INSERT INTO steps VALUES (5,15,?1)", [step])
        .unwrap();
    db.execute("INSERT INTO steps VALUES (6,15,?1)", [vec![0x0f_u8]])
        .unwrap();
    db.execute("INSERT INTO gen_metadata VALUES (1,?1)", [blob(1, &chat)])
        .unwrap();
    drop(db);
    let (start, end) = ((BASE - DAY) * 1000, (BASE + 200) * 1000);
    let data = LocalUsage::read(&config, &user, start, end);
    assert_eq!(data.coverage(), Ok(start));
    let found = data.measure(
        Pool::Gemini,
        &BTreeMap::from([(Pool::Gemini, 1)]),
        start,
        end,
    );
    assert_eq!(
        (found.requests, found.tokens, found.unknown),
        (4, 3_151_000, 0)
    );
    assert!(found.unpriced);
}

#[test]
fn late_first_sample_usage_is_recovered_after_restart() {
    let temp = crate::test_support::temp_dir();
    let config = config(temp.path());
    let user = crate::account::parse_credential(&serde_json::json!({
        "refresh_token":"late-rt","access_token":"late-at","email":"late@example.test","expires_at":2_000_000_000
    })).unwrap();
    conversations(&config, &user);
    // The native writer has not committed its completed requests yet.
    for dir in ["antigravity", "antigravity-cli"] {
        let path = config.gemini_dir.join(dir).join("conversations/fixture.db");
        let writer = Connection::open(path).unwrap();
        writer
            .execute_batch("BEGIN; DELETE FROM steps; COMMIT;")
            .unwrap();
    }
    let reset = BASE + 6 * DAY;
    let mut history = vec![];
    let mut first = reading(BASE + 61, 0.94, reset);
    observe(&config, &user, &mut first, &mut history);
    assert!(first.groups[0].buckets[0].weekly_estimate.is_none());

    // Restore the same dated records only after the first quota sample.
    for dir in ["antigravity", "antigravity-cli"] {
        fs::remove_file(config.gemini_dir.join(dir).join("conversations/fixture.db")).unwrap();
    }
    conversations(&config, &user);
    let mut second = reading(BASE + 80, 0.94, reset);
    // A restart must not lose the interval that still needs backfilling.
    let mut history = serde_json::from_slice(&serde_json::to_vec(&history).unwrap()).unwrap();
    observe(&config, &user, &mut second, &mut history);
    let estimate = second.groups[0].buckets[0]
        .weekly_estimate
        .as_ref()
        .unwrap();
    assert_eq!(estimate.observed_requests, 3);
    assert_eq!(estimate.total_tokens, 52_500_000);
    assert!((estimate.total_usd.unwrap() - 130.).abs() < 1e-8);
}

#[test]
fn snapshots_and_trackers_from_earlier_versions_remain_readable() {
    let estimate: WeeklyEstimate = serde_json::from_value(serde_json::json!({
        "total_tokens":1000,"remaining_tokens":500,"total_usd":null,"remaining_usd":null,
        "observed_requests":3,"observed_fraction":0.1,"confidence":"low"
    }))
    .unwrap();
    assert_eq!(estimate.observed_requests, 3);
    let pending: WeeklyPending = serde_json::from_value(serde_json::json!("sampling")).unwrap();
    assert_eq!(pending, WeeklyPending::Sampling);
    let insufficient = WeeklyPending::Insufficient {
        requests: 2,
        used: 0.004,
    };
    let saved = serde_json::to_value(insufficient).unwrap();
    assert_eq!(
        serde_json::from_value::<WeeklyPending>(saved).unwrap(),
        insufficient
    );
    assert_eq!(insufficient.label(), "样本不足：2 次请求，用掉 0.4%");

    let old: WeeklyTracker = serde_json::from_value(serde_json::json!({
        "group":"Gemini","bucket":"gemini-weekly","reset_ms":WEEK_MS,
        "base":{"at_ms":10,"remaining":0.9,"run_start":0.9,
            "run_usage":{"requests":0,"tokens":0,"cost":0.0,"unpriced":false},
            "closed":{"drop":0.0,"usage":{"requests":0,"tokens":0,"cost":0.0,"unpriced":false}},
            "prefix":null},
        "readings":[{"at_ms":20,"remaining":0.8,"usage":null}],
        "prefix_start_ms":0
    }))
    .unwrap();
    assert_eq!(old.readings.len(), 1);
    assert!(!old.early_reset);
    assert!(serde_json::to_value(&old)
        .unwrap()
        .get("early_reset")
        .is_none());
}
