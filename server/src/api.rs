//! JSON API: ingest from the Python client, chart data for the UI, media files.

use crate::{
    AppError, St, bad_request, blocking,
    db::{self, LogRow},
    query::{self, Range, XMode},
};
use axum::{
    Json,
    body::Body,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tower::ServiceExt;

pub fn parse_ids(s: &str) -> Vec<i64> {
    s.split(',').filter_map(|p| p.trim().parse().ok()).collect()
}

#[derive(Deserialize)]
pub struct CreateRun {
    project: Option<String>,
    name: Option<String>,
    #[serde(default)]
    config: Value,
    /// Id of an existing run to continue logging into.
    resume: Option<i64>,
}

pub async fn create_run(State(st): State<St>, Json(req): Json<CreateRun>) -> Result<Json<Value>, AppError> {
    let out = blocking(&st, move |app| {
        let run = app.db.write(|w| match req.resume {
            Some(id) => w.resume_run(id, &req.config),
            None => {
                let project = req.project.as_deref().map(str::trim).filter(|p| !p.is_empty()).unwrap_or("default");
                w.create_run(project, req.name.as_deref(), &req.config)
            }
        })?;
        // Highest training step so far, so a resumed client keeps counting from it.
        let last_step = app.db.read(|c| {
            let metrics = db::series_of_runs(c, &[run.id])?;
            let media = db::media_of_runs(c, &[run.id])?;
            let steps = metrics.iter().filter(|s| !s.name.starts_with("system/")).filter_map(|s| s.last_step);
            Ok(steps.chain(media.iter().map(|m| m.step)).chain(db::keyed_last_step(c, run.id)?).max())
        })?;
        Ok(json!({
            "id": run.id, "name": run.name, "project": run.project,
            "created_at": run.created_at, "server_time": db::now(), "last_step": last_step, "path": format!("/r/{}", run.id),
        }))
    })
    .await?;
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct LogReq {
    #[serde(default)]
    rows: Vec<LogRow>,
}

pub async fn log(State(st): State<St>, Path(id): Path<i64>, Json(req): Json<LogReq>) -> Result<Json<Value>, AppError> {
    let (accepted, dropped) = blocking(&st, move |app| app.db.write(|w| w.ingest(id, &req.rows))).await?;
    Ok(Json(json!({ "accepted": accepted, "dropped": dropped })))
}

#[derive(Deserialize)]
pub struct FinishReq {
    state: Option<String>,
}

pub async fn finish(State(st): State<St>, Path(id): Path<i64>, Json(req): Json<FinishReq>) -> Result<Json<Value>, AppError> {
    let state = match req.state.as_deref() {
        None | Some("finished") => "finished",
        Some("failed") => "failed",
        Some(other) => return Err(bad_request(format!("unknown state {other:?}; use finished or failed"))),
    };
    blocking(&st, move |app| app.db.write(|w| w.finish_run(id, state))).await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct ConfigReq {
    config: Value,
}

pub async fn config(State(st): State<St>, Path(id): Path<i64>, Json(req): Json<ConfigReq>) -> Result<Json<Value>, AppError> {
    blocking(&st, move |app| app.db.write(|w| w.update_config(id, &req.config))).await?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn delete_run(State(st): State<St>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let run = blocking(&st, move |app| {
        let run = app.db.write(|w| w.delete_run(id))?;
        let dir = app.media_dir.join(id.to_string());
        if dir.exists() {
            std::fs::remove_dir_all(dir)?;
        }
        Ok(run)
    })
    .await?;
    // Sends an htmx caller back to the project the run belonged to.
    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&format!("/p/{}", crate::web::enc(&run.project))) {
        headers.insert("HX-Redirect", v);
    }
    Ok((headers, Json(json!({ "ok": true }))).into_response())
}

#[derive(Deserialize)]
pub struct SeriesQ {
    runs: String,
    metric: String,
    x: Option<String>,
    w: Option<usize>,
    lo: Option<f64>,
    hi: Option<f64>,
    /// Return one mean per bucket instead of the min/max envelope.
    mean: Option<String>,
}

/// Downsampled points of one metric for several runs.
pub async fn series(State(st): State<St>, Query(q): Query<SeriesQ>) -> Result<Json<Value>, AppError> {
    let ids = parse_ids(&q.runs);
    let x = if q.x.as_deref() == Some("time") { XMode::Time } else { XMode::Step };
    let mean = q.mean.is_some();
    let out = blocking(&st, move |app| {
        app.db.read(|c| {
            let mut runs = Vec::new();
            for run in db::runs_by_ids(c, &ids)? {
                let Some(s) = db::series_named(c, run.id, &q.metric)? else { continue };
                let r = Range { x, lo: q.lo, hi: q.hi, w: q.w.unwrap_or(600), t0: run.created_at };
                let buckets = query::bucketize(c, s.id, &r)?;
                let (xs, ys) = if mean { query::means(&buckets, &r) } else { query::m4(&buckets, &r) };
                runs.push(json!({ "id": run.id, "x": xs, "y": ys, "points": s.count }));
            }
            Ok(json!({ "metric": q.metric, "runs": runs }))
        })
    })
    .await?;
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct KeyedQ {
    run: i64,
    metric: String,
    w: Option<usize>,
    lo: Option<f64>,
    hi: Option<f64>,
}

/// One keyed metric of one run as sparse heatmap cells: cell `i` is the value
/// `v[i]` of key `keys[k[i]]` in column `c[i]`, whose step is `steps[c[i]]`.
/// With more steps than `w`, steps share a column and the latest value wins.
pub async fn keyed(State(st): State<St>, Query(q): Query<KeyedQ>) -> Result<Json<Value>, AppError> {
    let out = blocking(&st, move |app| {
        app.db.read(|c| {
            let Some(k) = db::keyed_named(c, q.run, &q.metric)? else {
                return Err(db::not_found(format!("keyed metric {:?} of run {}", q.metric, q.run)));
            };
            let points = db::keyed_points(c, k.id, q.lo.map(|v| v.ceil() as i64), q.hi.map(|v| v.floor() as i64))?;
            Ok(query::heatmap(&points, q.w.unwrap_or(600).clamp(1, 4000), k.domain))
        })
    })
    .await?;
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct UploadQ {
    key: String,
    step: i64,
    filename: String,
    caption: Option<String>,
}

fn media_kind(filename: &str) -> Option<&'static str> {
    let ext = filename.rsplit('.').next()?.to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "webm" | "mov" | "m4v" => Some("video"),
        "png" | "jpg" | "jpeg" | "gif" | "webp" => Some("image"),
        _ => None,
    }
}

/// Store an uploaded file. The request body is the raw file.
pub async fn upload(State(st): State<St>, Path(run_id): Path<i64>, Query(q): Query<UploadQ>, body: Body) -> Result<Json<Value>, AppError> {
    let filename: String = q
        .filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    let Some(kind) = media_kind(&filename) else {
        return Err(AppError(StatusCode::UNSUPPORTED_MEDIA_TYPE, format!("unsupported media type: {filename}")));
    };
    let io = |e: std::io::Error| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());

    // Stream to a temp file first: the final name needs the row id.
    let dir = st.media_dir.join(run_id.to_string());
    tokio::fs::create_dir_all(&dir).await.map_err(io)?;
    let tmp = dir.join(format!(".upload-{:x}-{}", (db::now() * 1e6) as u64, filename));
    let mut file = tokio::fs::File::create(&tmp).await.map_err(io)?;
    let mut size = 0i64;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let written = match chunk {
            Ok(bytes) => {
                size += bytes.len() as i64;
                file.write_all(&bytes).await.map_err(io)
            }
            Err(e) => Err(bad_request(format!("upload interrupted: {e}"))),
        };
        if let Err(e) = written {
            drop(file);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
    }
    file.flush().await.map_err(io)?;
    drop(file);

    let tmp2 = tmp.clone();
    let res = blocking(&st, move |app| {
        let m = app.db.write(|w| w.add_media(run_id, &q.key, q.step, kind, &filename, size, q.caption.as_deref()))?;
        if let Err(e) = std::fs::rename(&tmp2, app.media_dir.join(m.rel_path())) {
            app.db.write(|w| w.remove_media(m.id))?;
            return Err(e.into());
        }
        Ok(m)
    })
    .await;
    match res {
        Ok(m) => Ok(Json(json!({ "id": m.id, "url": m.url() }))),
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            Err(e)
        }
    }
}

/// Serve a media file, with range requests so video can seek.
pub async fn media_file(State(st): State<St>, Path((id, _name)): Path<(i64, String)>, req: Request) -> Result<Response, AppError> {
    let m = blocking(&st, move |app| app.db.read(|c| db::media(c, id))).await?;
    let path = st.media_dir.join(m.rel_path());
    let mut res = tower_http::services::ServeFile::new(path)
        .oneshot(req)
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .into_response();
    // Uploaded files never change once stored.
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=31536000, immutable"));
    Ok(res)
}
