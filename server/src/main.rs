mod api;
mod db;
mod mcp;
mod query;
mod web;

use axum::{
    Router,
    extract::{DefaultBodyLimit, Request},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use clap::Parser;
use std::{path::PathBuf, sync::Arc};
use tower_http::{compression::CompressionLayer, decompression::RequestDecompressionLayer};

/// Experiment tracking server: metrics, system stats, media and an MCP endpoint.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Address to listen on. Use 0.0.0.0 to accept connections from other machines.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 7879)]
    port: u16,
    /// Directory holding piste.db and uploaded media.
    #[arg(long, default_value = "piste-data")]
    data: PathBuf,
}

pub struct App {
    pub db: db::Db,
    pub media_dir: PathBuf,
    /// Cache-busting token for static assets.
    pub build: String,
}
pub type St = Arc<App>;

pub struct AppError(pub StatusCode, pub String);
impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}
impl From<anyhow::Error> for AppError {
    fn from(e: anyhow::Error) -> Self {
        if e.downcast_ref::<db::NotFound>().is_some() {
            AppError(StatusCode::NOT_FOUND, e.to_string())
        } else {
            eprintln!("error: {e:#}");
            AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}
pub fn bad_request(msg: impl Into<String>) -> AppError {
    AppError(StatusCode::BAD_REQUEST, msg.into())
}

/// Run blocking database work off the async runtime.
pub async fn blocking<T: Send + 'static>(st: &St, f: impl FnOnce(&App) -> anyhow::Result<T> + Send + 'static) -> Result<T, AppError> {
    let st = st.clone();
    tokio::task::spawn_blocking(move || f(&st))
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(AppError::from)
}

/// There is no auth, so refuse state-changing requests that a web page on
/// another origin made the browser send.
async fn same_origin(req: Request, next: Next) -> Response {
    if req.method() != Method::GET && req.method() != Method::HEAD {
        let h = req.headers();
        let origin = h.get(header::ORIGIN).and_then(|v| v.to_str().ok());
        let host = h.get(header::HOST).and_then(|v| v.to_str().ok());
        if let (Some(origin), Some(host)) = (origin, host) {
            let origin_host = origin.split("://").nth(1).unwrap_or(origin);
            if origin_host != host {
                return (StatusCode::FORBIDDEN, "cross-origin request refused").into_response();
            }
        }
    }
    next.run(req).await
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let media_dir = args.data.join("media");
    std::fs::create_dir_all(&media_dir)?;
    let st: St = Arc::new(App {
        db: db::Db::open(&args.data.join("piste.db"))?,
        media_dir,
        build: format!("{:x}", db::now() as u64),
    });

    let ingest = Router::new()
        .route("/api/runs/{id}/log", post(api::log))
        .layer(DefaultBodyLimit::max(256 << 20));

    let compressed = Router::new()
        .route("/", get(web::index))
        .route("/p/{project}", get(web::project))
        .route("/r/{id}", get(web::run_page))
        .route("/frag/runs", get(web::frag_runs))
        .route("/frag/charts", get(web::frag_charts))
        .route("/frag/media", get(web::frag_media))
        .route("/frag/table", get(web::frag_table))
        .route("/frag/overview", get(web::frag_overview))
        .route("/static/{name}", get(web::asset))
        .route("/api/health", get(|| async { "ok" }))
        .route("/api/series", get(api::series))
        .route("/api/keyed", get(api::keyed))
        .route("/api/runs", post(api::create_run))
        .route("/api/runs/{id}", delete(api::delete_run))
        .route("/api/runs/{id}/finish", post(api::finish))
        .route("/api/runs/{id}/config", post(api::config))
        .route("/mcp", post(mcp::handle).get(mcp::no_stream))
        .layer(CompressionLayer::new());

    let app = Router::new()
        .merge(ingest)
        .merge(compressed)
        .route("/api/runs/{id}/media", put(api::upload).layer(DefaultBodyLimit::disable()))
        .route("/media/{id}/{filename}", get(api::media_file))
        .layer(RequestDecompressionLayer::new())
        .layer(middleware::from_fn(same_origin))
        .with_state(st);

    let addr = format!("{}:{}", args.host, args.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("piste listening on http://{addr}  (data: {})", args.data.display());
    println!("  MCP endpoint: http://{addr}/mcp");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

/// Resolves on Ctrl-C or, on Unix, SIGTERM (what `docker stop` sends).
async fn shutdown() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}
