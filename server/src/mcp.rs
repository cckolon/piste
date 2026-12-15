//! Model Context Protocol endpoint (streamable HTTP, stateless, JSON responses).
//!
//! Read-only tools for looking up runs, metric summaries and curves.

use crate::{
    St, blocking,
    db::{self, Run},
    query::{self, Range, XMode},
};
use anyhow::{Result, anyhow, bail};
use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rusqlite::Connection;
use serde_json::{Value, json};

const VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

pub async fn no_stream() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, "this MCP server does not offer a server-initiated stream").into_response()
}

pub async fn handle(State(st): State<St>, Json(body): Json<Value>) -> Response {
    match body {
        Value::Array(msgs) => {
            let mut out = Vec::new();
            for m in msgs {
                if let Some(r) = dispatch(&st, m).await {
                    out.push(r);
                }
            }
            if out.is_empty() { StatusCode::ACCEPTED.into_response() } else { Json(Value::Array(out)).into_response() }
        }
        msg => match dispatch(&st, msg).await {
            Some(r) => Json(r).into_response(),
            None => StatusCode::ACCEPTED.into_response(),
        },
    }
}

async fn dispatch(st: &St, msg: Value) -> Option<Value> {
    // Notifications and responses carry no id (or no method) and get no reply.
    let id = msg.get("id").filter(|v| !v.is_null()).cloned()?;
    let method = msg.get("method")?.as_str()?.to_string();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method.as_str() {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let version = if VERSIONS.contains(&asked) { asked } else { VERSIONS[0] };
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "piste", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Experiment tracking data: training runs, their config, metric curves, system stats and logged media. Start with list_runs, then get_run for a summary of every metric, and get_metric for a curve. Runs are referenced by numeric id or by name.",
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("").to_string();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let res = blocking(st, move |app| app.db.read(|c| call(c, &name, &args))).await;
            Ok(match res {
                Ok(v) => json!({ "content": [{ "type": "text", "text": serde_json::to_string(&v).unwrap_or_default() }] }),
                Err(e) => json!({ "content": [{ "type": "text", "text": e.1 }], "isError": true }),
            })
        }
        other => Err(json!({ "code": -32601, "message": format!("method not found: {other}") })),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e }),
    })
}

fn tools() -> Value {
    let run = json!({ "type": ["integer", "string"], "description": "Run id, or run name (the most recent run with that name)" });
    json!([
        {
            "name": "list_projects",
            "description": "List projects with their run counts.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "list_runs",
            "description": "List training runs, newest first, with state, duration and config.",
            "inputSchema": { "type": "object", "properties": {
                "project": { "type": "string", "description": "Only runs of this project" },
                "state": { "type": "string", "enum": ["running", "finished", "failed", "stalled"] },
                "limit": { "type": "integer", "description": "Maximum runs to return (default 20)" }
            } }
        },
        {
            "name": "get_run",
            "description": "One run in detail: config, state, and for every metric its last, min, max and mean value, point count and last step. Includes system metrics (system/...) such as GPU utilization and memory.",
            "inputSchema": { "type": "object", "properties": { "run": run }, "required": ["run"] }
        },
        {
            "name": "get_metric",
            "description": "The curve of one metric of a run, downsampled into at most max_points buckets over the step range. Each row is [step, mean, min, max] for one bucket.",
            "inputSchema": { "type": "object", "properties": {
                "run": run,
                "metric": { "type": "string", "description": "Metric name, e.g. train/loss" },
                "max_points": { "type": "integer", "description": "Number of buckets (default 50, max 2000)" },
                "from_step": { "type": "integer" },
                "to_step": { "type": "integer" }
            }, "required": ["run", "metric"] }
        },
        {
            "name": "compare_runs",
            "description": "Compare several runs side by side: config keys whose values differ, and the last, min and max of each metric per run.",
            "inputSchema": { "type": "object", "properties": {
                "runs": { "type": "array", "items": run, "description": "Runs to compare" },
                "metrics": { "type": "array", "items": { "type": "string" }, "description": "Metric names to include (default: every non-system metric)" }
            }, "required": ["runs"] }
        },
        {
            "name": "list_media",
            "description": "Videos and images logged by a run, with the step they were logged at and their URL path on this server.",
            "inputSchema": { "type": "object", "properties": {
                "run": run,
                "key": { "type": "string", "description": "Only media logged under this key" }
            }, "required": ["run"] }
        }
    ])
}

fn resolve(c: &Connection, v: &Value) -> Result<Run> {
    let by_id = v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()));
    if let Some(id) = by_id {
        return db::run(c, id);
    }
    let name = v.as_str().ok_or_else(|| anyhow!("run must be an id or a name"))?;
    db::runs(c, None)?.into_iter().find(|r| r.name == name).ok_or_else(|| anyhow!("no run named {name:?}; use list_runs to see what exists"))
}

fn run_json(r: &Run) -> Value {
    json!({
        "id": r.id, "name": r.name, "project": r.project, "state": r.display_state(),
        "created_at_unix": r.created_at.round(), "duration_seconds": r.duration().round(), "config": r.config_json(),
    })
}

fn call(c: &Connection, name: &str, a: &Value) -> Result<Value> {
    match name {
        "list_projects" => Ok(json!(
            db::projects(c)?
                .iter()
                .map(|p| json!({ "project": p.name, "runs": p.runs, "running": p.running }))
                .collect::<Vec<_>>()
        )),
        "list_runs" => {
            let limit = a["limit"].as_u64().unwrap_or(20) as usize;
            let state = a["state"].as_str();
            let all = db::runs(c, a["project"].as_str())?;
            let matching: Vec<&Run> = all.iter().filter(|r| state.is_none_or(|s| r.display_state() == s)).collect();
            Ok(json!({
                "total": matching.len(),
                "runs": matching.iter().take(limit).map(|r| run_json(r)).collect::<Vec<_>>(),
            }))
        }
        "get_run" => {
            let r = resolve(c, &a["run"])?;
            let metrics: Vec<Value> = db::series_of_runs(c, &[r.id])?
                .iter()
                .map(|s| {
                    json!({
                        "name": s.name, "last": s.last, "min": s.min, "max": s.max, "mean": s.mean(),
                        "points": s.count, "last_step": s.last_step,
                    })
                })
                .collect();
            let mut media = std::collections::BTreeMap::<String, usize>::new();
            for m in db::media_of_runs(c, &[r.id])? {
                *media.entry(m.key).or_default() += 1;
            }
            let mut out = run_json(&r);
            out["metrics"] = json!(metrics);
            out["media_counts_by_key"] = json!(media);
            Ok(out)
        }
        "get_metric" => {
            let r = resolve(c, &a["run"])?;
            let metric = a["metric"].as_str().ok_or_else(|| anyhow!("metric is required"))?;
            let Some(s) = db::series_named(c, r.id, metric)? else {
                let names: Vec<String> = db::series_of_runs(c, &[r.id])?.into_iter().map(|s| s.name).collect();
                bail!("run {} has no metric {metric:?}. Its metrics: {}", r.id, names.join(", "));
            };
            let range = Range {
                x: XMode::Step,
                lo: a["from_step"].as_f64(),
                hi: a["to_step"].as_f64(),
                w: (a["max_points"].as_u64().unwrap_or(50) as usize).clamp(1, 2000),
                t0: r.created_at,
            };
            let rows: Vec<Value> = query::bucketize(c, s.id, &range)?
                .iter()
                .filter(|b| b.n > 0)
                .map(|b| json!([(b.first.step + b.last.step) / 2, b.sum / b.n as f64, b.min.v, b.max.v]))
                .collect();
            Ok(json!({
                "run": r.id, "metric": metric, "total_points": s.count,
                "columns": ["step", "mean", "min", "max"], "rows": rows,
            }))
        }
        "compare_runs" => {
            let refs = a["runs"].as_array().ok_or_else(|| anyhow!("runs must be an array"))?;
            let runs: Vec<Run> = refs.iter().map(|v| resolve(c, v)).collect::<Result<_>>()?;
            let ids: Vec<i64> = runs.iter().map(|r| r.id).collect();
            let wanted: Option<Vec<&str>> = a["metrics"].as_array().map(|m| m.iter().filter_map(|v| v.as_str()).collect());

            let configs: Vec<Value> = runs.iter().map(|r| r.config_json()).collect();
            let mut keys = std::collections::BTreeSet::new();
            for cfg in &configs {
                keys.extend(cfg.as_object().into_iter().flat_map(|o| o.keys().cloned()));
            }
            let mut diff = serde_json::Map::new();
            for k in keys {
                let vals: Vec<Value> = configs.iter().map(|cfg| cfg.get(&k).cloned().unwrap_or(Value::Null)).collect();
                if vals.windows(2).any(|w| w[0] != w[1]) {
                    diff.insert(k, json!(ids.iter().zip(vals).map(|(id, v)| (id.to_string(), v)).collect::<serde_json::Map<_, _>>()));
                }
            }

            let mut metrics = serde_json::Map::new();
            for s in db::series_of_runs(c, &ids)? {
                let keep = match &wanted {
                    Some(w) => w.contains(&s.name.as_str()),
                    None => !s.name.starts_with("system/"),
                };
                if !keep {
                    continue;
                }
                let entry = metrics.entry(s.name.clone()).or_insert_with(|| json!({}));
                entry[s.run_id.to_string()] = json!({ "last": s.last, "min": s.min, "max": s.max, "last_step": s.last_step });
            }
            Ok(json!({
                "runs": runs.iter().map(|r| json!({ "id": r.id, "name": r.name, "state": r.display_state() })).collect::<Vec<_>>(),
                "config_differences": diff,
                "metrics_by_run_id": metrics,
            }))
        }
        "list_media" => {
            let r = resolve(c, &a["run"])?;
            let key = a["key"].as_str();
            let items: Vec<Value> = db::media_of_runs(c, &[r.id])?
                .iter()
                .filter(|m| key.is_none_or(|k| m.key == k))
                .map(|m| json!({ "key": m.key, "step": m.step, "kind": m.kind, "caption": m.caption, "bytes": m.size, "path": m.url() }))
                .collect();
            Ok(json!(items))
        }
        other => bail!("unknown tool {other:?}"),
    }
}
