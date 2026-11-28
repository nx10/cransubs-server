# CRAN submission tracker server

A small [axum](https://github.com/tokio-rs/axum) server that tracks package submissions to CRAN.
It lists every `<pkg>_<version>.tar.gz` file under `ftp://cran.r-project.org/incoming`
(recursively, up to two folder levels deep) and serves the result as JSON to a static
SvelteKit front end.

The snapshot is cached for 5 minutes. Refreshes are lazy and run in the background:
a request for stale data is answered right away with the cached snapshot while a new one
is captured, so CRAN is only contacted while someone is visiting. Only the very first
request after startup waits for the capture, which takes about 20 s, and for at most 60 s.
A failed capture keeps the previous data and is retried after 30 s.

## Endpoints

- `GET /` returns a plain-text greeting. It never contacts CRAN, so it serves as the health check.
- `GET /snap` returns the snapshot: `{ "update_interval": <seconds>, "snapshot": { "capture_time",
  "capture_duration" (ms), "submissions": [{ "request_time", "folder", "file_time", "file_bytes",
  "pkg_name", "pkg_version" }] } }`. Times are UTC. CRAN's FTP server reports Vienna local time,
  which is converted.

## Running locally

```sh
cargo run --release
curl http://localhost:8080/snap
```

Environment variables:

- `PORT`: the port to listen on (default `8080`).
- `RUST_LOG`: the log level: `error`, `warn`, `info` (default), `debug` or `trace`.
- `CACHE_TTL_SECONDS`: how long a snapshot counts as fresh (default `300`).

Each `/snap` request and each FTP capture is logged at INFO level. Usage counters since start
(requests, captures) are logged after every capture and on shutdown. No client data is logged.

`cargo test` runs the unit tests. The project is deployed on Fly.io (see `fly.toml` and `Dockerfile`).
