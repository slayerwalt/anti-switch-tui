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
    // Each request uses 1.05M tokens, worth $2.60 at the Carbon standard rate.
    let usage = [
        num(1, 1427),
        num(2, 358_000),
        num(5, 640_000),
        num(3, 52_000),
    ]
    .concat();
    for idx in 1..=4_u64 {
        let time = blob(1, &num(1, BASE as u64 + idx * 15));
        let request = format!("request-{}", idx.min(3));
        if idx == 3 || idx == 4 {
            // A usage-only checkpoint and a mirrored checkpoint with its request ID.
            let metadata = [
                time,
                blob(
                    28,
                    &blob(2, &[usage.clone(), blob(7, request.as_bytes())].concat()),
                ),
            ]
            .concat();
            db.execute(
                "INSERT INTO steps VALUES (?1,23,?2)",
                params![idx, metadata],
            )
            .unwrap();
        } else {
            db.execute("INSERT INTO steps VALUES (?1,1,?2)", params![idx, time])
                .unwrap();
            let chat = [
                blob(4, &usage),
                blob(21, b"Gemini 4 Carbon (High)"),
                blob(
                    20,
                    &[blob(1, b"request_id"), blob(2, request.as_bytes())].concat(),
                ),
            ]
            .concat();
            let generation = [blob(1, &chat), blob(2, &varint(idx))].concat();
            db.execute(
                "INSERT INTO gen_metadata VALUES (?1,?2)",
                params![idx, generation],
            )
            .unwrap();
        }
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
    assert!(run(BASE, 0.97, reset, &user, &mut history)
        .weekly_estimate
        .is_none());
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
    let new_cycle = run(BASE + 100, 0.98, BASE + 7 * DAY + 90, &user, &mut history);
    assert!(new_cycle.weekly_estimate.is_none());
    assert_eq!(history.len(), 1);
}

#[test]
fn whole_cycle_requires_coverage_and_unpriced_usage_keeps_token_estimate() {
    let usage = Usage {
        requests: 3,
        tokens: 80_000,
        cost: 1.0,
        unpriced: true,
    };
    let estimate = Calibration::start(1, 0.9, Some(usage.clone()))
        .estimate()
        .unwrap();
    assert_eq!(
        (
            estimate.total_tokens,
            estimate.total_usd,
            estimate.remaining_usd
        ),
        (800_000, None, None)
    );
    assert!(Calibration::start(1, 0.995, Some(usage.clone()))
        .estimate()
        .is_none());
    assert!(Calibration::start(
        1,
        0.9,
        Some(Usage {
            requests: 2,
            ..usage.clone()
        })
    )
    .estimate()
    .is_none());
    let mut current = Calibration::start(1, 0.8, None);
    current.advance(2, 0.7, Some(Usage::default())); // Unobserved remote spend.
    current.advance(3, 0.65, Some(usage));
    assert_eq!(current.estimate().unwrap().total_tokens, 1_600_000);
}

#[test]
fn live_wal_is_visible_and_a_changed_login_excludes_the_crossing_interval() {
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
    let measure = || {
        LocalUsage::read(&config, &user, start, end).measure(
            Pool::Gemini,
            &BTreeMap::from([(Pool::Gemini, 1)]),
            start,
            end,
        )
    };
    let found = measure().unwrap();
    assert_eq!((found.requests, found.tokens), (1, 10));
    modified(
        &config.gemini_dir.join("jetski-standalone-oauth-token"),
        BASE + 140,
    );
    assert!(measure().is_none());
}

#[test]
fn delayed_records_only_fill_their_billed_interval_and_eviction_preserves_calibration() {
    let mut tracker = WeeklyTracker {
        group: "Gemini".into(),
        bucket: "gemini-weekly".into(),
        reset_ms: 100,
        base: Calibration::start(0, 0.97, None),
        readings: vec![],
    };
    assert!(tracker
        .record(1, 0.91, |_, _| Some(Usage::default()))
        .is_none());
    let estimate = tracker
        .record(2, 0.91, |start, end| {
            Some(if (start, end) == (0, 1) {
                Usage {
                    requests: 3,
                    tokens: 3_150_000,
                    cost: 7.8,
                    unpriced: false,
                }
            } else {
                Usage::default()
            })
        })
        .unwrap();
    assert_eq!(estimate.total_tokens, 52_500_000);
    for at in 3..40 {
        assert_eq!(
            tracker.record(at, 0.91, |_, _| None).unwrap().total_tokens,
            estimate.total_tokens
        );
    }
    assert_eq!(tracker.readings.len(), RECHECK_INTERVALS);
}

#[test]
fn missing_ambiguous_disabled_and_expired_weekly_buckets_do_not_get_estimates() {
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
    assert!(buckets.iter().all(|b| b.weekly_estimate.is_none()));
    assert!(buckets[0].cycle((BASE + DAY) * 1000).is_none());
}
