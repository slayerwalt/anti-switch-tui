//! Read numeric usage metadata from native conversation databases. No chat
//! content, login database, keyring, or Powertools installation is needed.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs, io,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, OpenFlags};

use super::Usage;
use crate::{
    model::{AppConfig, Credential, Target},
    platform,
    protocol::{fields, read_varint, Field, Value},
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Pool {
    Gemini,
    Argon,
    Carbon,
    Neon,
    Hydrogen,
    Partner,
}

impl Pool {
    fn named(text: &str) -> Option<Self> {
        let words = text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .collect::<Vec<_>>();
        if words.iter().any(|w| matches!(*w, "claude" | "gpt" | "3p")) {
            return Some(Self::Partner);
        }
        for (name, pool) in [
            ("argon", Self::Argon),
            ("carbon", Self::Carbon),
            ("neon", Self::Neon),
            ("hydrogen", Self::Hydrogen),
        ] {
            if words.contains(&name) {
                return Some(pool);
            }
        }
        (words.contains(&"gemini") || words.contains(&"orchestrator")).then_some(Self::Gemini)
    }

    pub(super) fn bucket(group: &str, id: &str) -> Option<Self> {
        Self::named(&id.to_ascii_lowercase()).or_else(|| Self::named(&group.to_ascii_lowercase()))
    }
}

// Standard reference API rates in USD per million tokens, as published in the
// v2.19.8 pricing table. Unknown model versions retain token-only estimates.
fn reference_cost(model: &str, input: u64, cache: u64, output: u64) -> Option<f64> {
    let label = model
        .split('(')
        .next()?
        .trim()
        .trim_start_matches("models/")
        .replace([' ', '.'], "-");
    let base = ["-extra-low", "-low", "-medium", "-high", "-xhigh"]
        .iter()
        .find_map(|s| label.strip_suffix(s))
        .unwrap_or(&label);
    let (i, c, o) = match base {
        "gemini-4-carbon" | "gemini-4-argon" => (4., 0.2, 20.),
        "gemini-4-neon" => (3., 0.15, 15.),
        "gemini-4-hydrogen" => (1.5, 0.075, 7.5),
        "claude-opus-5-5" => (4., 0.2, 20.),
        "claude-sonnet-5-5" => (2., 0.1, 10.),
        _ => return None,
    };
    Some((input as f64 * i + cache as f64 * c + output as f64 * o) / 1_000_000.)
}

struct Event {
    pool: Option<Pool>,
    billed_ms: i64,
    usage: Usage,
}

#[derive(Default)]
pub(super) struct LocalUsage {
    since: Option<i64>,
    events: Vec<Event>,
}

impl LocalUsage {
    pub(super) fn read(config: &AppConfig, credential: &Credential, start: i64, now: i64) -> Self {
        // An unreadable source must never turn a partial sum into a full budget.
        Self::load(config, credential, start, now).unwrap_or_default()
    }

    fn load(config: &AppConfig, credential: &Credential, start: i64, now: i64) -> Result<Self> {
        let mut unique = HashMap::new();
        let mut matched = false;
        let mut since = start;
        for (dir, target) in [
            ("antigravity", Target::Desktop),
            ("antigravity-cli", Target::Cli),
        ] {
            let path = config.gemini_dir.join(dir).join("conversations");
            let files = match fs::read_dir(&path) {
                Ok(files) => files,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let mut recent = Vec::new();
            let mut has_database = false;
            for entry in files {
                let entry = entry?;
                let db = entry.path();
                if db.extension().is_none_or(|ext| ext != "db") {
                    continue;
                }
                has_database = true;
                ensure!(entry.file_type()?.is_file(), "会话数据库不是普通文件");
                let wal = db.with_extension("db-wal");
                if modified_ms(&db)?.max(modified_ms(&wal)?) >= start {
                    recent.push(db);
                }
            }
            if !has_database {
                continue;
            }
            let mut owner = None;
            // Both the shared and CLI-specific native files can identify CLI
            // usage. A disagreement or an interval crossing a login is unsafe.
            for (file, _) in platform::credential_files(config, target)? {
                let before = modified_ms(&file)?;
                if let Some((_, native)) = platform::read_native(&file)? {
                    let same = native.same_account(credential);
                    ensure!(
                        owner.is_none_or(|prev| prev == same) && modified_ms(&file)? == before,
                        "本机账号归属不明确"
                    );
                    owner = Some(same);
                    since = since.max(before);
                }
            }
            if !owner.context("会话缺少账号归属")? {
                continue;
            }
            matched = true;
            for db in recent {
                platform::validate_file_path(&db)?;
                read_database(&db, since, now, &mut unique)?;
            }
        }
        let mut events: Vec<_> = unique.into_values().collect();
        events.sort_unstable_by_key(|e| e.billed_ms);
        Ok(Self {
            since: matched.then_some(since),
            events,
        })
    }

    pub(super) fn measure(
        &self,
        wanted: Pool,
        pools: &BTreeMap<Pool, usize>,
        start: i64,
        end: i64,
    ) -> Option<Usage> {
        if self.since? > start || end < start {
            return None;
        }
        let mut sum = Usage::default();
        let from = self.events.partition_point(|e| e.billed_ms <= start);
        for e in self.events[from..]
            .iter()
            .take_while(|e| e.billed_ms <= end)
        {
            let pool = e.pool?;
            let pool = if pool != Pool::Partner && !pools.contains_key(&pool) {
                Pool::Gemini
            } else {
                pool
            };
            if pool != wanted {
                continue;
            }
            sum.add(&e.usage);
        }
        Some(sum)
    }
}

fn modified_ms(path: &Path) -> Result<i64> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    ensure!(meta.is_file(), "用量来源不是普通文件");
    Ok(i64::try_from(
        meta.modified()?.duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

struct Message<'a>(Vec<Field<'a>>);
impl<'a> Message<'a> {
    fn parse(data: &'a [u8]) -> Result<Self> {
        Ok(Self(fields(data)?))
    }
    fn bytes(&self, n: u64) -> Option<&'a [u8]> {
        self.0.iter().find_map(|f| match f.value {
            Value::Bytes(b) if f.number == n => Some(b),
            _ => None,
        })
    }
    fn number(&self, n: u64) -> Option<u64> {
        self.0.iter().find_map(|f| match f.value {
            Value::Number(v) if f.number == n => Some(v),
            _ => None,
        })
    }
    fn text(&self, n: u64) -> Option<&'a str> {
        std::str::from_utf8(self.bytes(n)?)
            .ok()
            .filter(|s| !s.is_empty() && s.len() <= 512)
    }
    fn nested(&self, n: u64) -> Result<Self> {
        Self::parse(self.bytes(n).unwrap_or_default())
    }
    fn millis(&self, n: u64) -> Result<Option<i64>> {
        if self.bytes(n).is_none() {
            return Ok(None);
        }
        let ts = self.nested(n)?;
        let sec = i64::try_from(ts.number(1).unwrap_or(0))?;
        let nanos = ts.number(2).unwrap_or(0);
        ensure!(nanos < 1_000_000_000, "会话时间无效");
        Ok(Some(
            sec.checked_mul(1000)
                .and_then(|v| v.checked_add((nanos / 1_000_000) as i64))
                .context("会话时间无效")?,
        ))
    }
}

fn enum_model(n: Option<u64>) -> &'static str {
    match n {
        Some(1417..=1419) => "gemini-4-argon",
        Some(1427 | 1437) => "gemini-4-carbon",
        Some(1525 | 1526 | 1528 | 1530 | 1669) => "gemini-4-hydrogen",
        Some(1532 | 1533 | 1535) => "gemini-4-neon",
        Some(1537) => "orchestrator (neon)",
        Some(1668) => "orchestrator (argon)",
        Some(1401 | 1402) => "claude-opus-5-5",
        Some(1035) => "claude-sonnet-4-6",
        Some(1026) => "claude-opus-4-6",
        Some(342) => "gpt-oss-120b",
        Some(1016 | 1071 | 1132 | 1298 | 1318..=1320) => "gemini-3",
        _ => "",
    }
}

struct Tokens {
    input: u64,
    cache: u64,
    output: u64,
}

impl Tokens {
    fn read(usage: &Message<'_>) -> Result<Option<Self>> {
        let count = |n| u32::try_from(usage.number(n).unwrap_or(0)).map(u64::from);
        let (input, cache, output) = (count(2)?, count(5)?, count(3)?);
        Ok((input + cache + output > 0).then_some(Self {
            input,
            cache,
            output,
        }))
    }

    fn event(self, billed_ms: i64, model: &str) -> Event {
        let model = model.to_ascii_lowercase();
        let cost = reference_cost(&model, self.input, self.cache, self.output);
        Event {
            billed_ms,
            pool: Pool::named(&model),
            usage: Usage {
                requests: 1,
                tokens: self.input + self.cache + self.output,
                cost: cost.unwrap_or(0.0),
                unpriced: cost.is_none(),
            },
        }
    }
}

fn step_indices(generation: &Message<'_>) -> Result<Vec<u64>> {
    let mut steps = Vec::new();
    for f in generation.0.iter().filter(|f| f.number == 2) {
        match f.value {
            Value::Number(idx) => steps.push(idx),
            Value::Bytes(bytes) => {
                let mut cursor = 0;
                while cursor < bytes.len() {
                    steps.push(read_varint(bytes, &mut cursor)?);
                }
            }
            _ => {}
        }
    }
    Ok(steps)
}

struct Checkpoint {
    idx: u64,
    id: String,
    model: Option<u64>,
    end: i64,
    tokens: Tokens,
}

#[derive(Default)]
struct Steps {
    times: HashMap<u64, i64>,
    checkpoints: Vec<Checkpoint>,
}

fn read_steps(db: &Connection, conversation: &str, since: i64, now: i64) -> Result<Steps> {
    let mut steps = Steps::default();
    let has_type: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('steps') WHERE name='step_type')",
        [],
        |r| r.get(0),
    )?;
    let query = if has_type {
        "SELECT idx, metadata, step_type FROM steps"
    } else {
        "SELECT idx, metadata, 0 FROM steps"
    };
    let mut stmt = db.prepare(query)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let idx = row.get::<_, u64>(0)?;
        let meta = Message::parse(row.get_ref(1)?.as_blob_or_null()?.unwrap_or_default())?;
        let start = meta.millis(1)?;
        if let Some(start) = start {
            steps.times.insert(idx, start);
        }
        if row.get::<_, Option<i64>>(2)? == Some(23) {
            let end = meta
                .millis(8)?
                .or(meta.millis(7)?)
                .or(start)
                .or(meta.millis(32)?);
            let Some(end) = end.filter(|t| since < *t && *t <= now) else {
                continue;
            };
            let mut usage = meta.nested(9)?;
            if [2, 3, 5].iter().all(|n| usage.number(*n).unwrap_or(0) == 0) {
                usage = meta.nested(28)?.nested(2)?;
            }
            if let Some(tokens) = Tokens::read(&usage)? {
                let id = usage
                    .text(7)
                    .or(usage.text(11))
                    .or(meta.text(35))
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{conversation}:step:{idx}"));
                steps.checkpoints.push(Checkpoint {
                    idx,
                    id,
                    model: usage.number(1),
                    end,
                    tokens,
                });
            }
        }
    }
    Ok(steps)
}

fn read_database(
    path: &Path,
    since: i64,
    now: i64,
    events: &mut HashMap<String, Event>,
) -> Result<()> {
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_millis(250))?;
    let db = db.transaction()?;
    let conversation = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("会话文件名无效")?;
    let Steps { times, checkpoints } = read_steps(&db, conversation, since, now)?;
    let mut covered = HashSet::new();
    let mut models_by_step = BTreeMap::new();
    let mut stmt = db.prepare("SELECT idx, data FROM gen_metadata ORDER BY idx")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let g = Message::parse(row.get_ref(1)?.as_blob_or_null()?.unwrap_or_default())?;
        let steps = step_indices(&g)?;
        let start = steps.iter().filter_map(|i| times.get(i)).min().copied();
        let chat = g.nested(1)?;
        let usage = chat.nested(4)?;
        let model = chat
            .text(21)
            .or(chat.text(19))
            .unwrap_or_else(|| enum_model(chat.number(3)));
        if !checkpoints.is_empty() && !model.is_empty() {
            if let Some(idx) = steps.iter().max() {
                models_by_step.insert(*idx, (chat.number(3), model.to_owned()));
            }
        }
        covered.extend(steps);
        let Some(tokens) = Tokens::read(&usage)? else {
            continue;
        };
        let start = start.context("用量缺少请求时间")?;
        let billed_ms = start
            .saturating_add(chat.millis(11)?.unwrap_or(0))
            .saturating_add(chat.millis(12)?.unwrap_or(0));
        if billed_ms <= since || billed_ms > now {
            continue;
        }
        let mut id = None;
        for f in chat.0.iter().filter(|f| f.number == 20) {
            if let Value::Bytes(b) = f.value {
                let entry = Message::parse(b)?;
                if entry.text(1) == Some("request_id") {
                    id = entry.text(2);
                    break;
                }
            }
        }
        let idx = row.get::<_, u64>(0)?;
        events
            .entry(
                id.map(str::to_owned)
                    .unwrap_or_else(|| format!("{conversation}:gen:{idx}")),
            )
            .or_insert_with(|| tokens.event(billed_ms, model));
    }
    for cp in checkpoints {
        if covered.contains(&cp.idx) {
            continue;
        }
        // Some compaction records carry only a model enum, or omit it. Use
        // the recorded preceding generation when the conversation identifies it.
        let known = enum_model(cp.model);
        let model = if known.is_empty() {
            models_by_step
                .range(..cp.idx)
                .rev()
                .find(|(_, (tag, _))| cp.model.is_none() || cp.model == *tag)
                .map_or("", |(_, (_, name))| name.as_str())
        } else {
            known
        };
        events
            .entry(cp.id)
            .or_insert_with(|| cp.tokens.event(cp.end, model));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_pools_and_prices_are_independent_and_intervals_are_half_open() {
        let event = |at, model| {
            Tokens {
                input: 100,
                cache: 50,
                output: 10,
            }
            .event(at, model)
        };
        let data = LocalUsage {
            since: Some(0),
            events: vec![
                event(0, "Gemini 4 Carbon"),
                event(1, "Gemini 4 Argon (High)"),
                event(2, "Gemini 4 Carbon"),
                event(3, "Claude Sonnet 4.6"),
                event(4, "Gemini Future"),
            ],
        };
        let pools = BTreeMap::from([(Pool::Gemini, 1), (Pool::Argon, 1), (Pool::Partner, 1)]);
        let gemini = data.measure(Pool::Gemini, &pools, 0, 3).unwrap();
        assert_eq!((gemini.requests, gemini.tokens), (1, 160));
        assert!(!gemini.unpriced);
        assert!((gemini.cost - 0.00061).abs() < 1e-10);
        assert_eq!(data.measure(Pool::Argon, &pools, 0, 3).unwrap().requests, 1);
        assert!(data.measure(Pool::Partner, &pools, 0, 3).unwrap().unpriced);
        let generic = BTreeMap::from([(Pool::Gemini, 1)]);
        let mixed = data.measure(Pool::Gemini, &generic, 0, 4).unwrap();
        assert_eq!(mixed.requests, 3);
        assert!(mixed.unpriced);
        assert!(data.measure(Pool::Gemini, &pools, -1, 3).is_none());
    }
}
