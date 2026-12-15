//! Point encoding, per-bucket aggregates, and range downsampling.
//!
//! A series is stored as immutable chunks of up to `CHUNK` points plus a small
//! row-per-point tail. Every chunk carries a precomputed `Agg`, so a zoomed-out
//! query merges summaries instead of decoding points wherever a whole chunk
//! falls inside one output bucket.

use anyhow::Result;
use rusqlite::{Connection, params};

pub const CHUNK: usize = 1024;
const PT: usize = 24;

#[derive(Clone, Copy, Default, Debug)]
pub struct P {
    pub step: i64,
    pub t: f64,
    pub v: f64,
}

/// Summary of a run of points in step order. Non-finite values are ignored.
#[derive(Clone, Copy, Default, Debug)]
pub struct Agg {
    pub n: u64,
    pub sum: f64,
    pub first: P,
    pub last: P,
    pub min: P,
    pub max: P,
}

impl Agg {
    pub const BYTES: usize = 16 + 4 * PT;

    pub fn push(&mut self, p: P) {
        if !p.v.is_finite() {
            return;
        }
        if self.n == 0 {
            *self = Agg { n: 1, sum: p.v, first: p, last: p, min: p, max: p };
            return;
        }
        self.n += 1;
        self.sum += p.v;
        self.last = p;
        if p.v < self.min.v {
            self.min = p;
        }
        if p.v > self.max.v {
            self.max = p;
        }
    }

    /// Merge an aggregate covering points that come after this one.
    pub fn merge(&mut self, o: &Agg) {
        if o.n == 0 {
            return;
        }
        if self.n == 0 {
            *self = *o;
            return;
        }
        self.n += o.n;
        self.sum += o.sum;
        self.last = o.last;
        if o.min.v < self.min.v {
            self.min = o.min;
        }
        if o.max.v > self.max.v {
            self.max = o.max;
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(Self::BYTES);
        b.extend_from_slice(&self.n.to_le_bytes());
        b.extend_from_slice(&self.sum.to_le_bytes());
        for p in [self.first, self.last, self.min, self.max] {
            encode_point(&mut b, p);
        }
        b
    }

    pub fn from_bytes(b: &[u8]) -> Agg {
        if b.len() < Self::BYTES {
            return Agg::default();
        }
        let p = |i: usize| decode_point(&b[16 + i * PT..16 + (i + 1) * PT]);
        Agg {
            n: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            sum: f64::from_le_bytes(b[8..16].try_into().unwrap()),
            first: p(0),
            last: p(1),
            min: p(2),
            max: p(3),
        }
    }
}

pub fn encode_point(buf: &mut Vec<u8>, p: P) {
    buf.extend_from_slice(&p.step.to_le_bytes());
    buf.extend_from_slice(&p.t.to_le_bytes());
    buf.extend_from_slice(&p.v.to_le_bytes());
}

fn decode_point(b: &[u8]) -> P {
    P {
        step: i64::from_le_bytes(b[0..8].try_into().unwrap()),
        t: f64::from_le_bytes(b[8..16].try_into().unwrap()),
        v: f64::from_le_bytes(b[16..24].try_into().unwrap()),
    }
}

pub fn decode_points(data: &[u8]) -> impl Iterator<Item = P> + '_ {
    data.chunks_exact(PT).map(decode_point)
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum XMode {
    /// x is the logged step.
    Step,
    /// x is seconds since the run was created.
    Time,
}

pub struct Range {
    pub x: XMode,
    pub lo: Option<f64>,
    pub hi: Option<f64>,
    /// Number of output buckets (roughly the chart's pixel width).
    pub w: usize,
    /// Run creation time, the origin for `XMode::Time`.
    pub t0: f64,
}

impl Range {
    pub fn px(&self, p: &P) -> f64 {
        match self.x {
            XMode::Step => p.step as f64,
            XMode::Time => p.t - self.t0,
        }
    }
}

/// Aggregate one series into `r.w` equal-width buckets over the requested range.
pub fn bucketize(conn: &Connection, sid: i64, r: &Range) -> Result<Vec<Agg>> {
    let w = r.w.clamp(1, 8192);
    let mut buckets = vec![Agg::default(); w];
    let ends: Option<(Option<i64>, Option<f64>, Option<i64>, Option<f64>)> = conn
        .prepare_cached("SELECT first_step, first_t, last_step, last_t FROM series WHERE id=?1")?
        .query_row([sid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
        .ok();
    let Some((Some(fs), Some(ft), Some(ls), Some(lt))) = ends else {
        return Ok(buckets);
    };
    let first = P { step: fs, t: ft, v: 0.0 };
    let last = P { step: ls, t: lt, v: 0.0 };
    let lo = r.lo.unwrap_or_else(|| r.px(&first));
    let hi = r.hi.unwrap_or_else(|| r.px(&last));
    if !(hi >= lo) {
        return Ok(buckets);
    }
    let span = hi - lo;
    let bidx = |x: f64| -> usize {
        if span <= 0.0 { 0 } else { (((x - lo) / span) * w as f64) as usize }.min(w - 1)
    };

    // Chunk summaries that overlap the range, in step order.
    let sql = match r.x {
        XMode::Step => {
            "SELECT start_step, end_step, start_t, end_t, agg FROM chunks
             WHERE series_id=?1 AND start_step<=?3 AND end_step>=?2 ORDER BY start_step"
        }
        XMode::Time => {
            "SELECT start_step, end_step, start_t, end_t, agg FROM chunks
             WHERE series_id=?1 AND start_t<=?3 AND end_t>=?2 ORDER BY start_step"
        }
    };
    let (qlo, qhi) = match r.x {
        XMode::Step => (lo.floor(), hi.ceil()),
        XMode::Time => (lo + r.t0, hi + r.t0),
    };
    let mut metas = conn.prepare_cached(sql)?;
    let mut data = conn.prepare_cached("SELECT data FROM chunk_data WHERE series_id=?1 AND start_step=?2")?;
    let mut rows = metas.query(params![sid, qlo, qhi])?;
    while let Some(row) = rows.next()? {
        let start = P { step: row.get(0)?, t: row.get(2)?, v: 0.0 };
        let end = P { step: row.get(1)?, t: row.get(3)?, v: 0.0 };
        let (xs, xe) = (r.px(&start), r.px(&end));
        if xs >= lo && xe <= hi && bidx(xs) == bidx(xe) {
            let agg = Agg::from_bytes(row.get_ref(4)?.as_blob()?);
            buckets[bidx(xs)].merge(&agg);
            continue;
        }
        let blob: Vec<u8> = data.query_row(params![sid, start.step], |r| r.get(0))?;
        for p in decode_points(&blob) {
            let x = r.px(&p);
            if x >= lo && x <= hi {
                buckets[bidx(x)].push(p);
            }
        }
    }

    let mut tail = conn.prepare_cached("SELECT step, t, v FROM tail WHERE series_id=?1 ORDER BY step")?;
    let mut rows = tail.query([sid])?;
    while let Some(row) = rows.next()? {
        let p = P { step: row.get(0)?, t: row.get(1)?, v: row.get::<_, Option<f64>>(2)?.unwrap_or(f64::NAN) };
        let x = r.px(&p);
        if x >= lo && x <= hi {
            buckets[bidx(x)].push(p);
        }
    }
    Ok(buckets)
}

/// M4 downsampling: first, min, max and last point of every bucket. Preserves
/// the visual envelope (spikes included) of the full-resolution line.
pub fn m4(buckets: &[Agg], r: &Range) -> (Vec<f64>, Vec<f64>) {
    let mut xs = Vec::with_capacity(buckets.len() * 2);
    let mut ys = Vec::with_capacity(buckets.len() * 2);
    for b in buckets.iter().filter(|b| b.n > 0) {
        let mut pts = [b.first, b.min, b.max, b.last];
        pts.sort_by_key(|p| p.step);
        let mut prev = None;
        for p in pts {
            if prev == Some(p.step) {
                continue;
            }
            prev = Some(p.step);
            xs.push(r.px(&p));
            ys.push(p.v);
        }
    }
    (xs, ys)
}

/// One mean per bucket, placed at the middle of the bucket's populated extent.
pub fn means(buckets: &[Agg], r: &Range) -> (Vec<f64>, Vec<f64>) {
    let mut xs = Vec::with_capacity(buckets.len());
    let mut ys = Vec::with_capacity(buckets.len());
    for b in buckets.iter().filter(|b| b.n > 0) {
        xs.push((r.px(&b.first) + r.px(&b.last)) / 2.0);
        ys.push(b.sum / b.n as f64);
    }
    (xs, ys)
}

/// Lay keyed points (in step order) out as at most `w` heatmap columns.
pub fn heatmap(points: &[(i64, String, Option<f64>)], w: usize, keyed: &crate::db::Keyed) -> serde_json::Value {
    use std::collections::{BTreeMap, BTreeSet};
    let distinct: BTreeSet<i64> = points.iter().map(|p| p.0).collect();
    let (first, last) = (distinct.first().copied().unwrap_or(0), distinct.last().copied().unwrap_or(0));
    let span = (last - first + 1) as f64;
    let bucket = |step: i64| if distinct.len() <= w { step } else { ((step - first) as f64 / span * w as f64) as i64 };

    let mut names: Vec<&str> = points.iter().map(|p| p.1.as_str()).collect::<BTreeSet<_>>().into_iter().collect();
    let numbers: Option<Vec<f64>> = names.iter().map(|n| n.parse::<f64>().ok().filter(|v| v.is_finite())).collect();
    if let Some(numbers) = &numbers {
        let mut order: Vec<usize> = (0..names.len()).collect();
        order.sort_by(|&a, &b| numbers[a].total_cmp(&numbers[b]));
        names = order.into_iter().map(|i| names[i]).collect();
    }
    // Keys the client put in order come first, in that order.
    let listed: Vec<&str> = keyed.order.iter().map(String::as_str).filter(|k| names.contains(k)).collect();
    names.retain(|n| !listed.contains(n));
    names = listed.into_iter().chain(names).collect();
    let colors: Vec<Option<&String>> =
        names.iter().map(|n| keyed.order.iter().position(|k| k == n).and_then(|i| keyed.colors.get(i))).collect();
    let index: std::collections::HashMap<&str, usize> = names.iter().enumerate().map(|(i, n)| (*n, i)).collect();

    // bucket -> (its last step, key -> latest value)
    let mut columns: BTreeMap<i64, (i64, BTreeMap<usize, Option<f64>>)> = BTreeMap::new();
    for (step, key, v) in points {
        let column = columns.entry(bucket(*step)).or_default();
        column.0 = *step;
        column.1.insert(index[key.as_str()], *v);
    }
    let (mut steps, mut c, mut k, mut v) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for (i, (step, cells)) in columns.values().enumerate() {
        steps.push(*step);
        for (key, value) in cells {
            let Some(value) = value else { continue };
            c.push(i);
            k.push(*key);
            v.push(*value);
            min = min.min(*value);
            max = max.max(*value);
        }
    }
    serde_json::json!({
        "keys": names, "numeric": numbers.is_some(), "steps": steps, "c": c, "k": k, "v": v,
        "min": min.is_finite().then_some(min), "max": max.is_finite().then_some(max),
        "domain": keyed.domain.map(|(lo, hi)| [lo, hi]), "kind": keyed.kind, "colors": colors,
    })
}
