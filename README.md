# piste

Self-hosted experiment tracking: a Rust server that stores everything in one
SQLite file, and a small Python client.

- Metrics over time, one chart per metric, runs overlaid or viewed one at a time
- Keyed metrics (one value per key at each step) drawn as a heatmap or as stacked areas
- GPU stats logged automatically (NVIDIA via `nvidia-smi`, Apple silicon via `ioreg`)
- Video and image uploads with a gallery and a step slider
- An MCP endpoint so an assistant can look up runs and curves
- No accounts, no auth: one user

```
server/    Rust (axum) server, binary `piste`
client/    Python package `piste`
examples/  demo.py: simulated training runs
```

## Server

```sh
cd server
cargo build --release
./target/release/piste --host 0.0.0.0 --port 7879 --data ./piste-data
```

`--data` holds `piste.db` and a `media/` folder of uploaded files. The default
`--host` is `127.0.0.1`; pass `0.0.0.0` to accept connections from training
machines. There is no authentication, so only expose it on a network you trust
(a tailnet, a VPN, or an SSH tunnel).

### With Docker

```sh
docker compose up -d
```

This builds the image and serves on port 7879, with data in the `piste-data`
volume. The port is published on all interfaces so training machines can reach
it; set `PISTE_BIND=127.0.0.1` to keep it local, or `PISTE_PORT` to change the
host port.

## Client

```sh
pip install ./client
export PISTE_URL=http://tracking-host:7879
```

```python
import piste

run = piste.init(project="mnist", config={"lr": 3e-4, "batch_size": 64})

for step in range(10_000):
    run.log({"train/loss": loss, "train/lr": lr})          # step advances by one per call
    if step % 500 == 0:
        run.log({"eval/accuracy": acc}, step=step)          # or give the step yourself
        run.log({"samples": piste.Video("rollout.mp4", caption="greedy")}, step=step)

run.finish()
```

- The part of a metric name before the first `/` groups charts in the UI.
- Values can be Python numbers or numpy / torch scalars. `piste.Image` takes a
  file path, a PIL image or an array; `piste.Video` takes a file path.
- `piste.Keyed({key: value, ...})` logs one number per key under a single
  metric name, drawn as one heatmap (steps across, keys up) rather than a chart
  per key. Keys are strings or numbers and may come and go between steps;
  `domain=(lo, hi)` fixes the colour range. A heatmap shows one run at a time.
- `piste.Stacked({key: value, ...})` logs the same kind of data but draws it as
  areas stacked over the steps, first key at the bottom: wins, draws and losses,
  say. `colors={key: "good" | "warning" | "critical" | "neutral" | "#rrggbb"}`
  picks colours; other keys take the chart palette in order. It also shows one
  run at a time.
- Logging never blocks training. Points are batched and sent from a background
  thread; if the server is unreachable they are kept in memory and retried.
  `init` does raise if the server cannot be reached at all.
- `piste.init(resume=<run id>)` continues an existing run.
- `with piste.init(...) as run:` marks the run failed if the block raises. An
  uncaught exception does the same for a run that is never finished.
- Steps of a metric must increase. A point at a step the metric has already
  passed is dropped (the client warns once).
- `system_interval=` sets the seconds between GPU/system samples (default 10);
  `None` turns them off. They appear as `system/...` metrics.

## UI

Open the server's address in a browser.

- **Project page**: tick runs in the sidebar to overlay them. Each run keeps
  its colour everywhere.
- **Run page** (`/r/<id>`): the same charts for one run, plus its config and a
  summary of every metric.
- Drag across a chart to zoom; the range is refetched at full resolution.
  Double-click to reset.
- X axis can be the step or time since the run started. Smoothing is an
  exponential moving average.
- Running runs refresh every five seconds.

## MCP

The server speaks MCP over streamable HTTP at `/mcp`:

```sh
claude mcp add --transport http piste http://tracking-host:7879/mcp
```

Tools: `list_projects`, `list_runs`, `get_run`, `get_metric`, `compare_runs`,
`list_media`. All are read-only.

## How it stays fast

Points of a series are appended as rows, and every 1024 of them are packed into
one immutable chunk that also stores its first, last, min and max point and its
sum. A chart asks for one bucket per pixel column. Chunks that fall entirely
inside a bucket are answered from their summary; only chunks straddling a
bucket edge are decoded. Each bucket returns its first, min, max and last
point, so spikes survive downsampling. A full-range query over a 5-million-point
series takes about 20 ms on an M-series laptop, and a zoomed one a few ms.

## HTTP API

The client uses these; they are plain JSON and easy to call from anything else.

| | |
|---|---|
| `POST /api/runs` | `{project, name?, config?, resume?}` → `{id, name, ...}` |
| `POST /api/runs/{id}/log` | `{rows: [{step, t?, m: {name: value}, k?: {name: {v: {key: value}, d?: [lo, hi], s?: "heat" \| "stack", o?: [key], c?: [colour]}}}]}` (gzip accepted) |
| `PUT /api/runs/{id}/media?key=&step=&filename=&caption=` | body is the file |
| `POST /api/runs/{id}/config` | `{config}` merged into the run's config |
| `POST /api/runs/{id}/finish` | `{state: "finished" \| "failed"}` |
| `DELETE /api/runs/{id}` | removes the run, its points and its media |
| `GET /api/series?runs=1,2&metric=&x=step\|time&w=&lo=&hi=&mean=` | downsampled points |
| `GET /api/keyed?run=&metric=&w=&lo=&hi=` | cells of a keyed metric (heatmap or stack) |

## License

MIT, see [LICENSE](LICENSE). The server embeds [htmx](https://htmx.org) and [uPlot](https://github.com/leeoniya/uPlot); their licenses are in `server/assets/licenses/`.
