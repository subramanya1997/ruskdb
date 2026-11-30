# RuskDB

A search engine with an Elasticsearch-compatible API that keeps all durable
state in an object store (Cloudflare R2, S3). Written in Rust.

Status: design and skeleton. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
and [docs/ROADMAP.md](docs/ROADMAP.md).

## Run

```bash
cargo run -p ruskdb-server -- serve
```

```bash
curl localhost:9200
```
