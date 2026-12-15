//! Server-rendered pages and the HTML fragments htmx and app.js swap in.

use crate::{
    AppError, St, api::parse_ids, blocking,
    db::{self, Media, Run, Series},
};
use axum::{
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use maud::{DOCTYPE, Html, html};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Percent-encode a path segment or query value.
pub fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn fnum(v: f64) -> String {
    let a = v.abs();
    if v == 0.0 {
        "0".into()
    } else if a >= 1e7 || a < 1e-4 {
        format!("{v:.3e}")
    } else if v.fract() == 0.0 {
        format!("{v:.0}")
    } else {
        let digits = (3 - a.log10().floor() as i32).clamp(0, 8) as usize;
        let s = format!("{v:.digits$}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn fopt(v: Option<f64>) -> String {
    v.map(fnum).unwrap_or_else(|| "–".into())
}

fn fdur(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        3600..86400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d {}h", s / 86400, s % 86400 / 3600),
    }
}

fn state_badge(r: &Run) -> Html {
    let state = r.display_state();
    let icon = match state {
        "running" => "●",
        "finished" => "✓",
        "failed" => "✕",
        _ => "◌",
    };
    html! { span class={"state " (state)} { span.icon aria-hidden="true" { (icon) } " " (state) } }
}

/// Line key in the run's series colour; the dash pattern separates runs that
/// share a hue once a project has more runs than the palette has slots.
fn swatch(r: &Run) -> Html {
    html! { span class={"sw c" (r.color.rem_euclid(8)) " d" ((r.color / 8).rem_euclid(3))} {} }
}

fn shell(st: &St, title: &str, crumbs: Html, body: Html) -> Html {
    let v = &st.build;
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " · piste" }
                link rel="stylesheet" href={"/static/uplot.min.css?v=" (v)};
                link rel="stylesheet" href={"/static/app.css?v=" (v)};
                script defer src={"/static/htmx.min.js?v=" (v)} {}
                script defer src={"/static/uplot.min.js?v=" (v)} {}
                script defer src={"/static/app.js?v=" (v)} {}
            }
            body {
                header.top {
                    a.brand href="/" { "piste" }
                    (crumbs)
                }
                (body)
            }
        }
    }
}

fn page(m: Html) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], axum::response::Html(m.into_string())).into_response()
}

pub async fn asset(Path(name): Path<String>) -> Response {
    let (ctype, body): (&str, &'static str) = match name.as_str() {
        "app.js" => ("text/javascript; charset=utf-8", include_str!("../assets/app.js")),
        "app.css" => ("text/css; charset=utf-8", include_str!("../assets/app.css")),
        "htmx.min.js" => ("text/javascript; charset=utf-8", include_str!("../assets/htmx.min.js")),
        "uplot.min.js" => ("text/javascript; charset=utf-8", include_str!("../assets/uplot.min.js")),
        "uplot.min.css" => ("text/css; charset=utf-8", include_str!("../assets/uplot.min.css")),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    // Asset URLs carry a per-build token, so they can be cached for good.
    ([(header::CONTENT_TYPE, ctype), (header::CACHE_CONTROL, "public, max-age=31536000, immutable")], body).into_response()
}

// ---------------------------------------------------------------- pages

pub async fn index(State(st): State<St>) -> Result<Response, AppError> {
    let projects = blocking(&st, |app| app.db.read(db::projects)).await?;
    let body = html! {
        main.narrow {
            h1 { "Projects" }
            @if projects.is_empty() {
                div.empty {
                    p { "No runs yet. Log one from Python:" }
                    pre { "import piste\n\nrun = piste.init(project=\"my-project\", config={\"lr\": 3e-4})\nfor step in range(1000):\n    run.log({\"train/loss\": loss})\nrun.finish()" }
                }
            } @else {
                ul.projects {
                    @for p in &projects {
                        li {
                            a href={"/p/" (enc(&p.name))} { (p.name) }
                            span.muted {
                                (p.runs) @if p.runs == 1 { " run" } @else { " runs" }
                                @if p.running > 0 { " · " (p.running) " running" }
                                " · updated " time data-t=(p.updated_at) {}
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(page(shell(&st, "Projects", html! {}, body)))
}

fn run_list(runs: &[Run]) -> Html {
    html! {
        @if runs.is_empty() { p.muted.pad { "No runs in this project." } }
        @for r in runs {
            div.run data-id=(r.id) data-name=(r.name) data-state=(r.display_state()) data-color=(r.color) {
                label {
                    input type="checkbox" value=(r.id);
                    (swatch(r))
                    span.rname title=(r.name) { (r.name) }
                }
                (state_badge(r))
                a.open href={"/r/" (r.id)} title="Open run" aria-label={"Open run " (r.name)} { "→" }
            }
        }
    }
}

fn toolbar(third_tab: &str) -> Html {
    html! {
        div.toolbar {
            nav.tabs role="tablist" {
                button.tab type="button" data-tab="charts" { "Charts" }
                button.tab type="button" data-tab="media" { "Media" }
                button.tab type="button" data-tab="table" { (third_tab) }
            }
            div.controls #chart-controls {
                label { "X axis "
                    select #ctl-x {
                        option value="step" { "Step" }
                        option value="time" { "Relative time" }
                    }
                }
                label { "Smoothing "
                    input #ctl-smooth type="range" min="0" max="0.99" step="0.01" value="0";
                    output #ctl-smooth-out { "0" }
                }
                label.check { input #ctl-log type="checkbox"; " Log scale" }
                input #ctl-filter type="search" placeholder="Filter metrics" aria-label="Filter metrics";
            }
        }
    }
}

pub async fn project(State(st): State<St>, Path(project): Path<String>) -> Result<Response, AppError> {
    let p = project.clone();
    let runs = blocking(&st, move |app| app.db.read(|c| db::runs(c, Some(&p)))).await?;
    let body = html! {
        div.ws #ws data-project=(project) data-fixed="" {
            aside.side {
                div.side-head {
                    input #runq type="search" placeholder="Filter runs" aria-label="Filter runs";
                    button #sel-all type="button" { "All" }
                    button #sel-none type="button" { "None" }
                }
                div #runs hx-get={"/frag/runs?project=" (enc(&project))} hx-trigger="every 5s" hx-swap="innerHTML" {
                    (run_list(&runs))
                }
            }
            section.main {
                (toolbar("Runs"))
                div #panel {}
            }
        }
    };
    let crumbs = html! { span.sep { "/" } span { (project) } };
    Ok(page(shell(&st, &project, crumbs, body)))
}

pub async fn run_page(State(st): State<St>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let r = blocking(&st, move |app| app.db.read(|c| db::run(c, id))).await?;
    let body = html! {
        div.ws.single #ws data-project=(r.project) data-fixed=(r.id) {
            section.main {
                div.run-head {
                    h1 { (swatch(&r)) (r.name) }
                    (state_badge(&r))
                    span.muted { "run " (r.id) " · started " time data-t=(r.created_at) {} " · " (fdur(r.duration())) }
                    button.danger type="button" hx-delete={"/api/runs/" (r.id)} hx-swap="none"
                        hx-confirm={"Delete run " (r.name) " with all its metrics and media?"} { "Delete run" }
                }
                div #runs hidden hx-get={"/frag/runs?only=" (r.id)} hx-trigger="every 5s" hx-swap="innerHTML" {
                    (run_list(std::slice::from_ref(&r)))
                }
                (toolbar("Overview"))
                div #panel {}
            }
        }
    };
    let crumbs = html! {
        span.sep { "/" } a href={"/p/" (enc(&r.project))} { (r.project) }
        span.sep { "/" } span { (r.name) }
    };
    Ok(page(shell(&st, &r.name, crumbs, body)))
}

// ---------------------------------------------------------------- fragments

#[derive(Deserialize)]
pub struct RunsQ {
    project: Option<String>,
    only: Option<i64>,
}

pub async fn frag_runs(State(st): State<St>, Query(q): Query<RunsQ>) -> Result<Response, AppError> {
    let runs = blocking(&st, move |app| {
        app.db.read(|c| match q.only {
            Some(id) => db::runs_by_ids(c, &[id]),
            None => db::runs(c, q.project.as_deref()),
        })
    })
    .await?;
    Ok(page(run_list(&runs)))
}

#[derive(Deserialize)]
pub struct IdsQ {
    #[serde(default)]
    runs: String,
}

pub async fn frag_charts(State(st): State<St>, Query(q): Query<IdsQ>) -> Result<Response, AppError> {
    let ids = parse_ids(&q.runs);
    let (series, keyed) = blocking(&st, move |app| app.db.read(|c| Ok((db::series_of_runs(c, &ids)?, db::keyed_of_runs(c, &ids)?)))).await?;
    // Group by the part of the name before the first slash; system stats go last.
    // A keyed metric carries the runs that logged it, since its heatmap shows one run.
    // The string beside a name is its keyed kind, empty for a plain series.
    let mut groups: BTreeMap<(bool, String), BTreeMap<(String, String), Vec<i64>>> = BTreeMap::new();
    let named = series.into_iter().map(|s| (s.name, String::new(), None)).chain(keyed.into_iter().map(|k| (k.name, k.kind, Some(k.run_id))));
    for (name, kind, keyed_run) in named {
        let group = name.split_once('/').map(|(g, _)| g.to_string()).unwrap_or_else(|| "metrics".into());
        groups.entry((group == "system", group)).or_default().entry((name, kind)).or_default().extend(keyed_run);
    }
    Ok(page(html! {
        @if groups.is_empty() {
            p.empty { "No metrics logged by the selected runs yet." }
        }
        @for ((_, group), names) in &groups {
            details.group open {
                summary { (group) " " span.count { (names.len()) } }
                div.grid {
                    @for ((name, kind), runs) in names {
                        @if !kind.is_empty() {
                            div.chart.keyed data-kind=(kind) data-metric=(name) data-runs=(runs.iter().map(|r| r.to_string()).collect::<Vec<_>>().join(",")) {
                                div.chart-title title=(name) { span.chart-name { (name) } span.chart-run {} }
                                div.plot {}
                            }
                        } @else {
                            div.chart data-metric=(name) {
                                div.chart-title title=(name) { (name) }
                                div.plot {}
                            }
                        }
                    }
                }
            }
        }
    }))
}

fn tile(m: &Media, run: Option<&Run>) -> Html {
    html! {
        figure.tile data-run=(m.run_id) data-step=(m.step) {
            @if m.kind == "video" {
                video controls loop playsinline preload="metadata" data-src=(m.url()) {}
            } @else {
                a href=(m.url()) target="_blank" rel="noopener" {
                    img data-src=(m.url()) alt=(m.caption.as_deref().unwrap_or(&m.key));
                }
            }
            figcaption {
                @if let Some(r) = run { (swatch(r)) span.rname { (r.name) } }
                span.muted { "step " (m.step) }
                @if let Some(c) = &m.caption { span.cap { (c) } }
            }
        }
    }
}

pub async fn frag_media(State(st): State<St>, Query(q): Query<IdsQ>) -> Result<Response, AppError> {
    let ids = parse_ids(&q.runs);
    let (runs, media) = blocking(&st, move |app| app.db.read(|c| Ok((db::runs_by_ids(c, &ids)?, db::media_of_runs(c, &ids)?)))).await?;
    let mut by_key: BTreeMap<&str, Vec<&Media>> = BTreeMap::new();
    for m in &media {
        by_key.entry(&m.key).or_default().push(m);
    }
    Ok(page(html! {
        @if by_key.is_empty() {
            p.empty { "No media logged by the selected runs yet." }
        }
        @for (key, items) in &by_key {
            section.mkey {
                div.mkey-head {
                    h3 { (key) }
                    label.step-pick { "Step "
                        input.step-slider type="range" min="0" max="0" step="1" value="0";
                        output.step-out {}
                    }
                    label.check { input.all-steps type="checkbox"; " All steps" }
                    span.muted { (items.len()) @if items.len() == 1 { " file" } @else { " files" } }
                }
                div.tiles {
                    @for m in items { (tile(m, runs.iter().find(|r| r.id == m.run_id))) }
                }
            }
        }
    }))
}

fn flatten(prefix: &str, v: &Value, out: &mut BTreeMap<String, String>) {
    match v {
        Value::Object(o) => {
            for (k, v) in o {
                let key = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                flatten(&key, v, out);
            }
        }
        Value::String(s) => {
            out.insert(prefix.to_string(), s.clone());
        }
        Value::Number(n) => {
            out.insert(prefix.to_string(), n.as_f64().map(fnum).unwrap_or_else(|| n.to_string()));
        }
        other => {
            out.insert(prefix.to_string(), other.to_string());
        }
    }
}

#[derive(Deserialize)]
pub struct TableQ {
    project: String,
}

/// Every run of a project as a row: config values and last metric values.
pub async fn frag_table(State(st): State<St>, Query(q): Query<TableQ>) -> Result<Response, AppError> {
    let (runs, series) = blocking(&st, move |app| {
        app.db.read(|c| {
            let runs = db::runs(c, Some(&q.project))?;
            let ids: Vec<i64> = runs.iter().map(|r| r.id).collect();
            let series = db::series_of_runs(c, &ids)?;
            Ok((runs, series))
        })
    })
    .await?;
    let configs: Vec<BTreeMap<String, String>> = runs
        .iter()
        .map(|r| {
            let mut m = BTreeMap::new();
            flatten("", &r.config_json(), &mut m);
            m
        })
        .collect();
    let cfg_keys: Vec<&String> = configs.iter().flat_map(|c| c.keys()).collect::<BTreeSet<_>>().into_iter().take(16).collect();
    let metric_names: Vec<&String> =
        series.iter().filter(|s| !s.name.starts_with("system/")).map(|s| &s.name).collect::<BTreeSet<_>>().into_iter().take(16).collect();
    let last = |run: i64, name: &str| series.iter().find(|s| s.run_id == run && s.name == name).and_then(|s| s.last);
    Ok(page(html! {
        @if runs.is_empty() { p.empty { "No runs in this project." } }
        @else {
            div.table-wrap {
                table {
                    thead {
                        tr {
                            th { "Run" } th { "State" } th { "Started" } th { "Duration" }
                            @for k in &cfg_keys { th.cfg title="Config" { (k) } }
                            @for n in &metric_names { th.num title="Last logged value" { (n) } }
                        }
                    }
                    tbody {
                        @for (r, cfg) in runs.iter().zip(&configs) {
                            tr {
                                td { a href={"/r/" (r.id)} { (swatch(r)) (r.name) } }
                                td { (state_badge(r)) }
                                td { time data-t=(r.created_at) {} }
                                td.num { (fdur(r.duration())) }
                                @for k in &cfg_keys { td { (cfg.get(*k).map(String::as_str).unwrap_or("")) } }
                                @for n in &metric_names { td.num { (fopt(last(r.id, n))) } }
                            }
                        }
                    }
                }
            }
        }
    }))
}

#[derive(Deserialize)]
pub struct OverviewQ {
    run: i64,
}

fn metric_table(series: &[&Series]) -> Html {
    html! {
        div.table-wrap {
            table {
                thead { tr { th { "Metric" } th.num { "Last" } th.num { "Min" } th.num { "Max" } th.num { "Mean" } th.num { "Points" } th.num { "Last step" } } }
                tbody {
                    @for s in series {
                        tr {
                            td { (s.name) }
                            td.num { (fopt(s.last)) } td.num { (fopt(s.min)) } td.num { (fopt(s.max)) } td.num { (fopt(s.mean())) }
                            td.num { (s.count) }
                            td.num { @if let Some(l) = s.last_step { (l) } }
                        }
                    }
                }
            }
        }
    }
}

/// Config and per-metric summary of a single run.
pub async fn frag_overview(State(st): State<St>, Query(q): Query<OverviewQ>) -> Result<Response, AppError> {
    let (run, series) = blocking(&st, move |app| app.db.read(|c| Ok((db::run(c, q.run)?, db::series_of_runs(c, &[q.run])?)))).await?;
    let mut cfg = BTreeMap::new();
    flatten("", &run.config_json(), &mut cfg);
    let (system, metrics): (Vec<&Series>, Vec<&Series>) = series.iter().partition(|s| s.name.starts_with("system/"));
    Ok(page(html! {
        div.overview {
            h2 { "Config" }
            @if cfg.is_empty() { p.muted { "No config logged." } }
            @else {
                div.table-wrap {
                    table.kv { tbody { @for (k, v) in &cfg { tr { th scope="row" { (k) } td { (v) } } } } }
                }
            }
            h2 { "Metrics" }
            @if metrics.is_empty() { p.muted { "No metrics logged." } } @else { (metric_table(&metrics)) }
            @if !system.is_empty() {
                h2 { "System" }
                (metric_table(&system))
            }
        }
    }))
}
