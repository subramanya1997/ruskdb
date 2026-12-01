# RuskDB on Cloudflare Containers

A Worker forwards every request to one RuskDB node running in a Cloudflare
Container. All data is in R2; the container holds only caches, so it can stop
and restart at any time.

Needs the Workers Paid plan, Docker running locally (Wrangler builds the
image from the repository's `Dockerfile`), and an R2 API token with read and
write access to the bucket.

## Deploy

```bash
npm install
```

Build the console into `assets/` (from `console/`, after `npm install` there):

```bash
npm --prefix ../../console run build:worker
```

```bash
npx wrangler deploy
```

Then set four secrets with `npx wrangler secret put <NAME>`:

| Secret | Value |
|---|---|
| `RUSKDB_STORAGE` | `r2://<account-id>/<bucket>/<prefix>` |
| `AWS_ACCESS_KEY_ID` | R2 API token access key id |
| `AWS_SECRET_ACCESS_KEY` | R2 API token secret |
| `RUSKDB_ADMIN_KEY` | Root admin key, 16 characters or more |

The console is at `https://<worker>.workers.dev/console/`. It is static files
served from the edge, so opening it does not start the container. Sign in with the admin
key and create scoped keys there.

A deploy does not replace a running container. After deploying a new
image, restart the node (it reloads from R2):

```bash
curl -XPOST -H "Authorization: Bearer $RUSKDB_ADMIN_KEY" https://<worker>.workers.dev/_ruskdb/restart
```

## What to expect

- **Size and cost.** `src/index.js` starts a `standard-2` instance (1 vCPU,
  6 GiB memory, 12 GB disk) with 8 GiB of disk for local split copies and a
  1 GiB block cache, and stops it after 15 minutes without requests. It is
  billed while running. Change `INSTANCE`, `DISK_CACHE_MB`, `CACHE_MB` and
  `IDLE_TIMEOUT_MS` there.
- **Cold start.** The first request after a stop waits for the container to
  boot (about 7 s when measured) and then for splits to reload from R2.
- **One node.** Every request goes to a single instance named `primary`.
  More instances would each be a full node sharing the bucket; search scales
  that way, but only one should ingest into an index at a time for now.
- **Index size.** Queries avoid R2 for the splits that fit in the disk
  cache (newest data first); older splits beyond it are read from R2 through
  the block cache. The disk is empty after every start, so the node
  downloads the index again each time it wakes.
