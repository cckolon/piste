//! SQLite storage: one writer connection, a small pool of readers (WAL mode).

use crate::query::{Agg, CHUNK, P, encode_point};
use anyhow::{Result, anyhow};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS runs(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  project TEXT NOT NULL,
  name TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'running',
  created_at REAL NOT NULL,
  updated_at REAL NOT NULL,
  finished_at REAL,
  config TEXT NOT NULL DEFAULT '{}',
  color INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS runs_project ON runs(project, id);
CREATE TABLE IF NOT EXISTS series(
  id INTEGER PRIMARY KEY,
  run_id INTEGER NOT NULL,
  name TEXT NOT NULL,
  cnt INTEGER NOT NULL DEFAULT 0,
  n INTEGER NOT NULL DEFAULT 0,
  sum REAL NOT NULL DEFAULT 0,
  min_v REAL, max_v REAL,
  first_step INTEGER, first_t REAL,
  last_step INTEGER, last_t REAL, last_v REAL,
  tail_n INTEGER NOT NULL DEFAULT 0,
  UNIQUE(run_id, name)
);
CREATE TABLE IF NOT EXISTS chunks(
  series_id INTEGER NOT NULL, start_step INTEGER NOT NULL, end_step INTEGER NOT NULL,
  start_t REAL NOT NULL, end_t REAL NOT NULL, cnt INTEGER NOT NULL, agg BLOB NOT NULL,
  PRIMARY KEY(series_id, start_step)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS chunk_data(
  series_id INTEGER NOT NULL, start_step INTEGER NOT NULL, data BLOB NOT NULL,
  PRIMARY KEY(series_id, start_step)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS tail(
  series_id INTEGER NOT NULL, step INTEGER NOT NULL, t REAL NOT NULL, v REAL,
  PRIMARY KEY(series_id, step)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS media(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id INTEGER NOT NULL,
  key TEXT NOT NULL,
  step INTEGER NOT NULL,
  t REAL NOT NULL,
  kind TEXT NOT NULL,
  filename TEXT NOT NULL,
  size INTEGER NOT NULL,
  caption TEXT
);
CREATE INDEX IF NOT EXISTS media_run ON media(run_id, key, step);
CREATE TABLE IF NOT EXISTS keyed(
  id INTEGER PRIMARY KEY,
  run_id INTEGER NOT NULL,
  name TEXT NOT NULL,
  lo REAL, hi REAL,
  kind TEXT NOT NULL DEFAULT 'heat',
  key_order TEXT,
  colors TEXT,
  UNIQUE(run_id, name)
);
CREATE TABLE IF NOT EXISTS keyed_points(
  keyed_id INTEGER NOT NULL, step INTEGER NOT NULL, key TEXT NOT NULL, t REAL NOT NULL, v REAL,
  PRIMARY KEY(keyed_id, step, key)
) WITHOUT ROWID;
";

/// A run that is nominally running but has not been heard from for this long
/// is shown as stalled. The client heartbeats well inside this window.
const STALL_SECS: f64 = 180.0;

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

#[derive(Debug)]
pub struct NotFound(pub String);
impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} not found", self.0)
    }
}
impl std::error::Error for NotFound {}
pub fn not_found(what: impl Into<String>) -> anyhow::Error {
    anyhow!(NotFound(what.into()))
}

#[derive(Clone, Debug, Serialize)]
pub struct Run {
    pub id: i64,
    pub project: String,
    pub name: String,
    pub state: String,
    pub created_at: f64,
    pub updated_at: f64,
    pub finished_at: Option<f64>,
    #[serde(skip)]
    pub config: String,
    pub color: i64,
}

impl Run {
    /// Stored state, except that a silent "running" run reads as "stalled".
    pub fn display_state(&self) -> &str {
        if self.state == "running" && now() - self.updated_at > STALL_SECS { "stalled" } else { &self.state }
    }
    pub fn duration(&self) -> f64 {
        let end = match self.display_state() {
            "running" => now(),
            _ => self.finished_at.unwrap_or(self.updated_at),
        };
        (end - self.created_at).max(0.0)
    }
    pub fn config_json(&self) -> serde_json::Value {
        serde_json::from_str(&self.config).unwrap_or(serde_json::Value::Null)
    }
}

const RUN_COLS: &str = "id, project, name, state, created_at, updated_at, finished_at, config, color";
fn run_row(r: &rusqlite::Row) -> rusqlite::Result<Run> {
    Ok(Run {
        id: r.get(0)?,
        project: r.get(1)?,
        name: r.get(2)?,
        state: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
        finished_at: r.get(6)?,
        config: r.get(7)?,
        color: r.get(8)?,
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct Series {
    #[serde(skip)]
    pub id: i64,
    #[serde(skip)]
    pub run_id: i64,
    pub name: String,
    /// Points logged, including NaNs.
    pub count: i64,
    #[serde(skip)]
    pub n: i64,
    #[serde(skip)]
    pub sum: f64,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub first_step: Option<i64>,
    pub last_step: Option<i64>,
    pub last: Option<f64>,
}
impl Series {
    pub fn mean(&self) -> Option<f64> {
        (self.n > 0).then(|| self.sum / self.n as f64)
    }
}
const SERIES_COLS: &str = "id, run_id, name, cnt, n, sum, min_v, max_v, first_step, last_step, last_v";
fn series_row(r: &rusqlite::Row) -> rusqlite::Result<Series> {
    Ok(Series {
        id: r.get(0)?,
        run_id: r.get(1)?,
        name: r.get(2)?,
        count: r.get(3)?,
        n: r.get(4)?,
        sum: r.get(5)?,
        min: r.get(6)?,
        max: r.get(7)?,
        first_step: r.get(8)?,
        last_step: r.get(9)?,
        last: r.get(10)?,
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct Media {
    pub id: i64,
    pub run_id: i64,
    pub key: String,
    pub step: i64,
    pub kind: String,
    pub filename: String,
    pub size: i64,
    pub caption: Option<String>,
}
impl Media {
    pub fn url(&self) -> String {
        format!("/media/{}/{}", self.id, self.filename)
    }
    pub fn rel_path(&self) -> PathBuf {
        PathBuf::from(self.run_id.to_string()).join(format!("{}_{}", self.id, self.filename))
    }
}
const MEDIA_COLS: &str = "id, run_id, key, step, kind, filename, size, caption";
fn media_row(r: &rusqlite::Row) -> rusqlite::Result<Media> {
    Ok(Media {
        id: r.get(0)?,
        run_id: r.get(1)?,
        key: r.get(2)?,
        step: r.get(3)?,
        kind: r.get(4)?,
        filename: r.get(5)?,
        size: r.get(6)?,
        caption: r.get(7)?,
    })
}

/// A metric with one value per key at each step, drawn as a heatmap or as
/// stacked areas.
#[derive(Clone, Debug)]
pub struct Keyed {
    pub id: i64,
    pub run_id: i64,
    pub name: String,
    /// Fixed value range, if the client asked for one.
    pub domain: Option<(f64, f64)>,
    /// "heat" or "stack".
    pub kind: String,
    /// Keys in the order to draw them; keys not listed follow, sorted.
    pub order: Vec<String>,
    /// A colour per entry of `order`, if the client chose them.
    pub colors: Vec<String>,
}
const KEYED_COLS: &str = "id, run_id, name, lo, hi, kind, key_order, colors";
fn keyed_row(r: &rusqlite::Row) -> rusqlite::Result<Keyed> {
    let lo: Option<f64> = r.get(3)?;
    let list = |i: usize| -> rusqlite::Result<Vec<String>> {
        Ok(r.get::<_, Option<String>>(i)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default())
    };
    Ok(Keyed {
        id: r.get(0)?,
        run_id: r.get(1)?,
        name: r.get(2)?,
        domain: lo.zip(r.get::<_, Option<f64>>(4)?),
        kind: r.get(5)?,
        order: list(6)?,
        colors: list(7)?,
    })
}

pub struct ProjectInfo {
    pub name: String,
    pub runs: i64,
    pub running: i64,
    pub updated_at: f64,
}

/// One `log()` call from the client: a step, a wall-clock time, and its values.
/// A null value is a NaN.
#[derive(Deserialize)]
pub struct LogRow {
    pub step: i64,
    pub t: Option<f64>,
    #[serde(default)]
    pub m: HashMap<String, Option<f64>>,
    /// Keyed metrics: name -> its values at this step.
    #[serde(default)]
    pub k: HashMap<String, KeyedValues>,
}

#[derive(Deserialize)]
pub struct KeyedValues {
    /// key -> value
    pub v: HashMap<String, Option<f64>>,
    /// Fixed value range [lo, hi].
    pub d: Option<(f64, f64)>,
    /// How to draw it: "heat" (the default) or "stack".
    pub s: Option<String>,
    /// Keys in drawing order.
    pub o: Option<Vec<String>>,
    /// A colour per key of `o`: a status or palette name, or #rrggbb.
    pub c: Option<Vec<String>>,
}

fn in_list(ids: &[i64]) -> String {
    ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")
}

// ---------------------------------------------------------------- reads

pub fn projects(c: &Connection) -> Result<Vec<ProjectInfo>> {
    let mut s = c.prepare_cached(
        "SELECT project, COUNT(*), SUM(state='running' AND updated_at > ?1), MAX(updated_at)
         FROM runs GROUP BY project ORDER BY MAX(updated_at) DESC",
    )?;
    let rows = s.query_map([now() - STALL_SECS], |r| {
        Ok(ProjectInfo { name: r.get(0)?, runs: r.get(1)?, running: r.get(2)?, updated_at: r.get(3)? })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Runs of a project (or of every project), newest first.
pub fn runs(c: &Connection, project: Option<&str>) -> Result<Vec<Run>> {
    let sql = format!("SELECT {RUN_COLS} FROM runs WHERE (?1 IS NULL OR project=?1) ORDER BY id DESC");
    let mut s = c.prepare_cached(&sql)?;
    let rows = s.query_map([project], run_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn run(c: &Connection, id: i64) -> Result<Run> {
    c.prepare_cached(&format!("SELECT {RUN_COLS} FROM runs WHERE id=?1"))?
        .query_row([id], run_row)
        .optional()?
        .ok_or_else(|| not_found(format!("run {id}")))
}

pub fn runs_by_ids(c: &Connection, ids: &[i64]) -> Result<Vec<Run>> {
    let sql = format!("SELECT {RUN_COLS} FROM runs WHERE id IN ({}) ORDER BY id", in_list(ids));
    let mut s = c.prepare(&sql)?;
    let rows = s.query_map([], run_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn series_of_runs(c: &Connection, ids: &[i64]) -> Result<Vec<Series>> {
    let sql = format!("SELECT {SERIES_COLS} FROM series WHERE run_id IN ({}) ORDER BY name, run_id", in_list(ids));
    let mut s = c.prepare(&sql)?;
    let rows = s.query_map([], series_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn series_named(c: &Connection, run_id: i64, name: &str) -> Result<Option<Series>> {
    Ok(c.prepare_cached(&format!("SELECT {SERIES_COLS} FROM series WHERE run_id=?1 AND name=?2"))?
        .query_row(params![run_id, name], series_row)
        .optional()?)
}

pub fn media_of_runs(c: &Connection, ids: &[i64]) -> Result<Vec<Media>> {
    let sql = format!("SELECT {MEDIA_COLS} FROM media WHERE run_id IN ({}) ORDER BY key, step, run_id, id", in_list(ids));
    let mut s = c.prepare(&sql)?;
    let rows = s.query_map([], media_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn keyed_of_runs(c: &Connection, ids: &[i64]) -> Result<Vec<Keyed>> {
    let sql = format!("SELECT {KEYED_COLS} FROM keyed WHERE run_id IN ({}) ORDER BY name, run_id", in_list(ids));
    let mut s = c.prepare(&sql)?;
    let rows = s.query_map([], keyed_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn keyed_named(c: &Connection, run_id: i64, name: &str) -> Result<Option<Keyed>> {
    Ok(c.prepare_cached(&format!("SELECT {KEYED_COLS} FROM keyed WHERE run_id=?1 AND name=?2"))?
        .query_row(params![run_id, name], keyed_row)
        .optional()?)
}

pub fn keyed_last_step(c: &Connection, run_id: i64) -> Result<Option<i64>> {
    Ok(c.prepare_cached("SELECT MAX(step) FROM keyed_points WHERE keyed_id IN (SELECT id FROM keyed WHERE run_id=?1)")?
        .query_row([run_id], |r| r.get(0))?)
}

/// (step, key, value) of a keyed metric in step order; a null value is a NaN.
pub fn keyed_points(c: &Connection, keyed_id: i64, lo: Option<i64>, hi: Option<i64>) -> Result<Vec<(i64, String, Option<f64>)>> {
    let mut s = c.prepare_cached(
        "SELECT step, key, v FROM keyed_points
         WHERE keyed_id=?1 AND (?2 IS NULL OR step>=?2) AND (?3 IS NULL OR step<=?3) ORDER BY step",
    )?;
    let rows = s.query_map(params![keyed_id, lo, hi], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn media(c: &Connection, id: i64) -> Result<Media> {
    c.prepare_cached(&format!("SELECT {MEDIA_COLS} FROM media WHERE id=?1"))?
        .query_row([id], media_row)
        .optional()?
        .ok_or_else(|| not_found(format!("media {id}")))
}

// ---------------------------------------------------------------- writes

#[derive(Default)]
struct SeriesState {
    id: i64,
    cnt: i64,
    n: i64,
    sum: f64,
    min: Option<f64>,
    max: Option<f64>,
    first: Option<(i64, f64)>,
    last: Option<(i64, f64)>,
    last_v: Option<f64>,
    tail_n: usize,
    dirty: bool,
}

pub struct Writer {
    pub conn: Connection,
    /// Per-run, per-metric append state, so ingest never reads before writing.
    cache: HashMap<i64, HashMap<String, SeriesState>>,
}

const ADJ: &[&str] = &[
    "amber", "brisk", "calm", "crisp", "dusty", "eager", "fleet", "gentle", "hazy", "icy", "jolly", "keen", "lucid",
    "mellow", "nimble", "open", "polar", "quiet", "rapid", "steep", "tidy", "vivid", "wild", "young",
];
const NOUN: &[&str] = &[
    "alp", "arete", "basin", "bowl", "cairn", "chute", "col", "cornice", "couloir", "crest", "drift", "glade",
    "gully", "ledge", "mogul", "pass", "peak", "piste", "powder", "ridge", "slope", "spur", "summit", "traverse",
];

impl Writer {
    pub fn create_run(&mut self, project: &str, name: Option<&str>, config: &serde_json::Value) -> Result<Run> {
        let tx = self.conn.transaction()?;
        let t = now();
        let color: i64 = tx.query_row("SELECT COUNT(*) FROM runs WHERE project=?1", [project], |r| r.get(0))?;
        tx.execute(
            "INSERT INTO runs(project, name, created_at, updated_at, config, color) VALUES(?1, '', ?2, ?2, ?3, ?4)",
            params![project, t, config.to_string(), color],
        )?;
        let id = tx.last_insert_rowid();
        let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => n.to_string(),
            None => {
                let h = (id as usize).wrapping_mul(2654435761) >> 7;
                format!("{}-{}-{}", ADJ[h % ADJ.len()], NOUN[(h / ADJ.len()) % NOUN.len()], id)
            }
        };
        tx.execute("UPDATE runs SET name=?1 WHERE id=?2", params![name, id])?;
        tx.commit()?;
        run(&self.conn, id)
    }

    /// Reopen an existing run for more logging; new config keys are merged in.
    pub fn resume_run(&mut self, id: i64, config: &serde_json::Value) -> Result<Run> {
        let r = run(&self.conn, id)?;
        let merged = merge_config(r.config_json(), config);
        self.conn.execute(
            "UPDATE runs SET state='running', finished_at=NULL, updated_at=?1, config=?2 WHERE id=?3",
            params![now(), merged.to_string(), id],
        )?;
        run(&self.conn, id)
    }

    pub fn update_config(&mut self, id: i64, config: &serde_json::Value) -> Result<()> {
        let r = run(&self.conn, id)?;
        let merged = merge_config(r.config_json(), config);
        self.conn.execute("UPDATE runs SET config=?1 WHERE id=?2", params![merged.to_string(), id])?;
        Ok(())
    }

    pub fn finish_run(&mut self, id: i64, state: &str) -> Result<()> {
        let n = self
            .conn
            .execute("UPDATE runs SET state=?1, finished_at=?2, updated_at=?2 WHERE id=?3", params![state, now(), id])?;
        if n == 0 {
            return Err(not_found(format!("run {id}")));
        }
        Ok(())
    }

    pub fn delete_run(&mut self, id: i64) -> Result<Run> {
        let r = run(&self.conn, id)?;
        self.cache.remove(&id);
        let tx = self.conn.transaction()?;
        for table in ["chunk_data", "chunks", "tail"] {
            tx.execute(&format!("DELETE FROM {table} WHERE series_id IN (SELECT id FROM series WHERE run_id=?1)"), [id])?;
        }
        tx.execute("DELETE FROM series WHERE run_id=?1", [id])?;
        tx.execute("DELETE FROM keyed_points WHERE keyed_id IN (SELECT id FROM keyed WHERE run_id=?1)", [id])?;
        tx.execute("DELETE FROM keyed WHERE run_id=?1", [id])?;
        tx.execute("DELETE FROM media WHERE run_id=?1", [id])?;
        tx.execute("DELETE FROM runs WHERE id=?1", [id])?;
        tx.commit()?;
        Ok(r)
    }

    pub fn add_media(&mut self, run_id: i64, key: &str, step: i64, kind: &str, filename: &str, size: i64, caption: Option<&str>) -> Result<Media> {
        run(&self.conn, run_id)?;
        self.conn.execute(
            "INSERT INTO media(run_id, key, step, t, kind, filename, size, caption) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![run_id, key, step, now(), kind, filename, size, caption],
        )?;
        let id = self.conn.last_insert_rowid();
        self.conn.execute("UPDATE runs SET updated_at=?1 WHERE id=?2", params![now(), run_id])?;
        media(&self.conn, id)
    }

    pub fn remove_media(&mut self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM media WHERE id=?1", [id])?;
        Ok(())
    }

    /// Append points. Returns (accepted, dropped); a point is dropped when its
    /// step does not advance its series. An empty batch is a heartbeat.
    pub fn ingest(&mut self, run_id: i64, rows: &[LogRow]) -> Result<(usize, usize)> {
        let r = self.ingest_inner(run_id, rows);
        if r.is_err() {
            // The transaction rolled back; cached append state may be ahead of the db.
            self.cache.remove(&run_id);
        }
        r
    }

    fn ingest_inner(&mut self, run_id: i64, rows: &[LogRow]) -> Result<(usize, usize)> {
        let Writer { conn, cache } = self;
        let tx = conn.transaction()?;
        let t_now = now();
        if tx.execute("UPDATE runs SET updated_at=?1 WHERE id=?2", params![t_now, run_id])? == 0 {
            return Err(not_found(format!("run {run_id}")));
        }
        let states = cache.entry(run_id).or_default();
        let (mut accepted, mut dropped) = (0, 0);
        {
            let mut ins = tx.prepare_cached("INSERT INTO tail(series_id, step, t, v) VALUES(?1, ?2, ?3, ?4)")?;
            for row in rows {
                let t = row.t.unwrap_or(t_now);
                for (name, v) in &row.m {
                    if !states.contains_key(name.as_str()) {
                        states.insert(name.clone(), load_or_create(&tx, run_id, name)?);
                    }
                    let st = states.get_mut(name.as_str()).unwrap();
                    if st.last.is_some_and(|(last, _)| row.step <= last) {
                        dropped += 1;
                        continue;
                    }
                    let v = v.filter(|v| v.is_finite());
                    ins.execute(params![st.id, row.step, t, v])?;
                    st.cnt += 1;
                    st.tail_n += 1;
                    st.first.get_or_insert((row.step, t));
                    st.last = Some((row.step, t));
                    if let Some(v) = v {
                        st.n += 1;
                        st.sum += v;
                        st.min = Some(st.min.map_or(v, |m| m.min(v)));
                        st.max = Some(st.max.map_or(v, |m| m.max(v)));
                        st.last_v = Some(v);
                    }
                    st.dirty = true;
                    accepted += 1;
                }
            }
        }
        {
            let mut create = tx.prepare_cached("INSERT OR IGNORE INTO keyed(run_id, name) VALUES(?1, ?2)")?;
            let mut find = tx.prepare_cached("SELECT id FROM keyed WHERE run_id=?1 AND name=?2")?;
            let mut domain = tx.prepare_cached("UPDATE keyed SET lo=?2, hi=?3 WHERE id=?1")?;
            let mut shape = tx.prepare_cached("UPDATE keyed SET kind=?2, key_order=?3 WHERE id=?1")?;
            let mut paint = tx.prepare_cached("UPDATE keyed SET colors=?2 WHERE id=?1")?;
            // A step logged again replaces what it held, so a retried batch is harmless.
            let mut put = tx.prepare_cached("INSERT OR REPLACE INTO keyed_points(keyed_id, step, key, t, v) VALUES(?1, ?2, ?3, ?4, ?5)")?;
            for row in rows {
                let t = row.t.unwrap_or(t_now);
                for (name, values) in &row.k {
                    create.execute(params![run_id, name])?;
                    let id: i64 = find.query_row(params![run_id, name], |r| r.get(0))?;
                    if let Some((lo, hi)) = values.d.filter(|(lo, hi)| lo.is_finite() && hi.is_finite() && lo < hi) {
                        domain.execute(params![id, lo, hi])?;
                    }
                    if let Some(kind) = values.s.as_deref().filter(|k| matches!(*k, "heat" | "stack")) {
                        shape.execute(params![id, kind, values.o.as_ref().map(|o| serde_json::json!(o).to_string())])?;
                    }
                    if let Some(colors) = values.c.as_ref().filter(|c| c.iter().all(|c| is_color(c))) {
                        paint.execute(params![id, serde_json::json!(colors).to_string()])?;
                    }
                    for (key, v) in &values.v {
                        put.execute(params![id, row.step, key, t, v.filter(|v| v.is_finite())])?;
                        accepted += 1;
                    }
                }
            }
        }
        for st in states.values_mut().filter(|s| s.dirty) {
            while st.tail_n >= CHUNK {
                compact(&tx, st)?;
            }
            tx.prepare_cached(
                "UPDATE series SET cnt=?2, n=?3, sum=?4, min_v=?5, max_v=?6, first_step=?7, first_t=?8,
                 last_step=?9, last_t=?10, last_v=?11, tail_n=?12 WHERE id=?1",
            )?
            .execute(params![
                st.id,
                st.cnt,
                st.n,
                st.sum,
                st.min,
                st.max,
                st.first.map(|f| f.0),
                st.first.map(|f| f.1),
                st.last.map(|l| l.0),
                st.last.map(|l| l.1),
                st.last_v,
                st.tail_n as i64
            ])?;
            st.dirty = false;
        }
        tx.commit()?;
        Ok((accepted, dropped))
    }
}

fn is_color(c: &str) -> bool {
    c.len() <= 16 && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '#')
}

fn load_or_create(tx: &Transaction, run_id: i64, name: &str) -> Result<SeriesState> {
    let found = tx
        .prepare_cached(
            "SELECT id, cnt, n, sum, min_v, max_v, first_step, first_t, last_step, last_t, last_v, tail_n
             FROM series WHERE run_id=?1 AND name=?2",
        )?
        .query_row(params![run_id, name], |r| {
            let first: Option<i64> = r.get(6)?;
            let last: Option<i64> = r.get(8)?;
            Ok(SeriesState {
                id: r.get(0)?,
                cnt: r.get(1)?,
                n: r.get(2)?,
                sum: r.get(3)?,
                min: r.get(4)?,
                max: r.get(5)?,
                first: first.zip(r.get::<_, Option<f64>>(7)?),
                last: last.zip(r.get::<_, Option<f64>>(9)?),
                last_v: r.get(10)?,
                tail_n: r.get::<_, i64>(11)? as usize,
                dirty: false,
            })
        })
        .optional()?;
    if let Some(st) = found {
        return Ok(st);
    }
    tx.prepare_cached("INSERT INTO series(run_id, name) VALUES(?1, ?2)")?.execute(params![run_id, name])?;
    Ok(SeriesState { id: tx.last_insert_rowid(), ..Default::default() })
}

/// Move the oldest `CHUNK` tail rows of a series into one immutable chunk.
fn compact(tx: &Transaction, st: &mut SeriesState) -> Result<()> {
    let pts: Vec<P> = tx
        .prepare_cached("SELECT step, t, v FROM tail WHERE series_id=?1 ORDER BY step LIMIT ?2")?
        .query_map(params![st.id, CHUNK as i64], |r| {
            Ok(P { step: r.get(0)?, t: r.get(1)?, v: r.get::<_, Option<f64>>(2)?.unwrap_or(f64::NAN) })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let (Some(first), Some(last)) = (pts.first(), pts.last()) else {
        st.tail_n = 0;
        return Ok(());
    };
    let mut agg = Agg::default();
    let mut blob = Vec::with_capacity(pts.len() * 24);
    for p in &pts {
        agg.push(*p);
        encode_point(&mut blob, *p);
    }
    tx.prepare_cached(
        "INSERT INTO chunks(series_id, start_step, end_step, start_t, end_t, cnt, agg) VALUES(?1,?2,?3,?4,?5,?6,?7)",
    )?
    .execute(params![st.id, first.step, last.step, first.t, last.t, pts.len() as i64, agg.to_bytes()])?;
    tx.prepare_cached("INSERT INTO chunk_data(series_id, start_step, data) VALUES(?1,?2,?3)")?
        .execute(params![st.id, first.step, blob])?;
    tx.prepare_cached("DELETE FROM tail WHERE series_id=?1 AND step<=?2")?.execute(params![st.id, last.step])?;
    st.tail_n = st.tail_n.saturating_sub(pts.len());
    Ok(())
}

fn merge_config(mut base: serde_json::Value, add: &serde_json::Value) -> serde_json::Value {
    match (base.as_object_mut(), add.as_object()) {
        (Some(b), Some(a)) => {
            for (k, v) in a {
                b.insert(k.clone(), v.clone());
            }
            base
        }
        (None, Some(_)) => add.clone(),
        _ => base,
    }
}

// ---------------------------------------------------------------- handle

pub struct Db {
    path: PathBuf,
    writer: Mutex<Writer>,
    readers: Mutex<Vec<Connection>>,
}

fn open_conn(path: &Path) -> Result<Connection> {
    let c = Connection::open(path)?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    c.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-65536;
         PRAGMA mmap_size=1073741824; PRAGMA temp_store=MEMORY;",
    )?;
    c.set_prepared_statement_cache_capacity(64);
    Ok(c)
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        let conn = open_conn(path)?;
        conn.execute_batch(SCHEMA)?;
        // Columns added since the table first shipped; CREATE IF NOT EXISTS leaves an old table as it was.
        for (column, decl) in [("kind", "TEXT NOT NULL DEFAULT 'heat'"), ("key_order", "TEXT"), ("colors", "TEXT")] {
            let has: bool = conn.query_row("SELECT COUNT(*) FROM pragma_table_info('keyed') WHERE name=?1", [column], |r| r.get(0))?;
            if !has {
                conn.execute_batch(&format!("ALTER TABLE keyed ADD COLUMN {column} {decl}"))?;
            }
        }
        Ok(Db { path: path.to_path_buf(), writer: Mutex::new(Writer { conn, cache: HashMap::new() }), readers: Mutex::new(Vec::new()) })
    }

    /// Run `f` on a pooled read connection inside one snapshot.
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let pooled = self.readers.lock().unwrap().pop();
        let conn = match pooled {
            Some(c) => c,
            None => open_conn(&self.path)?,
        };
        conn.execute_batch("BEGIN")?;
        let out = f(&conn);
        let ended = conn.execute_batch("COMMIT");
        if ended.is_ok() {
            self.readers.lock().unwrap().push(conn);
        }
        out
    }

    pub fn write<T>(&self, f: impl FnOnce(&mut Writer) -> Result<T>) -> Result<T> {
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut w)
    }
}
