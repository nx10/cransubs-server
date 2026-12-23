# CRAN submission tracker server

Backend for [cransubs](https://github.com/nx10/cransubs). It lists the package tarballs in CRAN's incoming queue (read from its HTTPS directory listings) and serves them as JSON. Each package is tagged as new, update or unarchival. The snapshot is cached for 5 minutes and refreshed in the background, and only while someone is visiting.

## Endpoints

- `GET /snap`: the queue snapshot. Each submission has a `kind` (`new` | `update` | `unarchival` | `null`), and the snapshot has `latest_publication`. It returns `503` until the first capture after startup.
- `GET /pretest/{pkg}/{version}`: the matching [win-builder pretest](https://win-builder.r-project.org/incoming_pretest/) directory, if any.
- `GET /health`: always `200 ok`. This is the Fly.io health check.

## Development

```sh
cargo run
curl localhost:8080/snap
cargo test
```

| Variable | Default | |
|---|---|---|
| `PORT` | `8080` | |
| `RUST_LOG` | `info` | e.g. `cransubs=debug`; the request log includes a coarse client class, never IPs or user agents |
| `CACHE_TTL_SECONDS` | `300` | snapshot freshness |
| `ENRICHMENT_TTL_SECONDS` | `3600` | CRAN package/archive list freshness |

## Deployment

The server runs on Fly.io. Pushing a version tag that matches `Cargo.toml` runs CI, deploys and creates a GitHub release:

```sh
git tag v0.3.0 && git push origin v0.3.0
```
