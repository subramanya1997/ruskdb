// Runs one RuskDB node in a Cloudflare Container and forwards every request
// to it. The node keeps all data in R2, so the container holds only caches
// and can be stopped and restarted freely.
//
// Secrets (set with `wrangler secret put`):
//   RUSKDB_STORAGE          r2://<account-id>/<bucket>/<prefix>
//   AWS_ACCESS_KEY_ID       R2 API token, access key id
//   AWS_SECRET_ACCESS_KEY   R2 API token, secret
//   RUSKDB_ADMIN_KEY        root admin key for the API and console
import { DurableObject } from "cloudflare:workers";

const PORT = 8080;
// The container is billed while it runs. After this long without a request
// it stops; the next request starts it again and it reloads from R2.
const IDLE_TIMEOUT_MS = 15 * 60 * 1000;
// 1 vCPU, 6 GiB memory, 12 GB disk. Splits are copied to the disk and read
// through memory mapping, so the disk bounds the index size that can be
// served without reading R2 on the query path; memory only needs to hold
// the parts in use. The block cache serves whatever does not fit on disk.
const INSTANCE = "standard-2";
const CACHE_MB = "1024";
const DISK_CACHE_MB = "8192";

// Adds how long a hop took to the response's Server-Timing header, so a
// slow round trip can be split into its parts: `node` is the wait for the
// container to answer, `worker` the whole time inside the Worker. Clocks
// here advance only on I/O, which is what is being measured.
function timed(response, name, started) {
  const out = new Response(response.body, response);
  out.headers.append("Server-Timing", `${name};dur=${Date.now() - started}`);
  return out;
}

export class RuskdbNode extends DurableObject {
  starting;
  // True once the node has passed a readiness check in this object's life.
  ready = false;

  constructor(ctx, env) {
    super(ctx, env);
    if (ctx.container.running) {
      void ctx.blockConcurrencyWhile(() => ctx.container.setInactivityTimeout(IDLE_TIMEOUT_MS));
    }
  }

  async fetch(request) {
    // A deploy does not replace a running container. This stops it, so the
    // next request starts the new image. Root admin key only.
    if (request.method === "POST" && new URL(request.url).pathname === "/_ruskdb/restart") {
      const key = this.env.RUSKDB_ADMIN_KEY;
      if (!key || request.headers.get("authorization") !== `Bearer ${key}`) {
        return Response.json({ error: { type: "security_exception", reason: "admin key required" }, status: 403 }, { status: 403 });
      }
      this.ready = false;
      if (this.ctx.container.running) {
        await this.ctx.container.destroy();
      }
      return Response.json({ acknowledged: true });
    }
    const url = new URL(request.url);
    url.protocol = "http:";
    url.host = "container";
    const forwarded = new Request(url, request);
    forwarded.headers.delete("host");
    // Once the node has answered, requests go straight to it: checking
    // readiness first would double the trips to the container.
    if (this.ready && this.ctx.container.running) {
      try {
        const started = Date.now();
        return timed(await this.ctx.container.getTcpPort(PORT).fetch(forwarded), "node", started);
      } catch (error) {
        // The container went away. The request's body is spent, so this
        // one fails; the next request starts the container again.
        this.ready = false;
        throw error;
      }
    }
    // Concurrent requests share one startup and readiness check.
    this.starting ??= this.startAndWait().finally(() => {
      this.starting = undefined;
    });
    await this.starting;
    this.ready = true;
    return this.ctx.container.getTcpPort(PORT).fetch(forwarded);
  }

  async startAndWait() {
    const container = this.ctx.container;
    if (!container.running) {
      const env = this.env;
      for (const name of ["RUSKDB_STORAGE", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "RUSKDB_ADMIN_KEY"]) {
        if (!env[name]) throw new Error(`secret ${name} is not set`);
      }
      container.start({
        image: container.images.base,
        instance: INSTANCE,
        // The node reaches R2 over its public S3 endpoint.
        enableInternet: true,
        env: {
          RUSKDB_STORAGE: env.RUSKDB_STORAGE,
          AWS_ACCESS_KEY_ID: env.AWS_ACCESS_KEY_ID,
          AWS_SECRET_ACCESS_KEY: env.AWS_SECRET_ACCESS_KEY,
          RUSKDB_ADMIN_KEY: env.RUSKDB_ADMIN_KEY,
          RUSKDB_CACHE_MB: CACHE_MB,
          RUSKDB_DISK_CACHE_MB: DISK_CACHE_MB,
        },
      });
    }
    await container.setInactivityTimeout(IDLE_TIMEOUT_MS);
    const port = container.getTcpPort(PORT);
    let lastError;
    for (let attempt = 0; attempt < 150; attempt++) {
      try {
        const response = await port.fetch("http://container/_cluster/health", { signal: AbortSignal.timeout(1000) });
        await response.body?.cancel();
        if (response.ok) return;
        lastError = new Error(`health check returned ${response.status}`);
      } catch (error) {
        lastError = error;
      }
      await scheduler.wait(200);
    }
    throw new Error("RuskDB did not become ready", { cause: lastError });
  }
}

export default {
  async fetch(request, env) {
    // The console is static files served before this code runs. Send the
    // old address, and the bare path, to it without waking the container.
    const { pathname } = new URL(request.url);
    if (pathname === "/_ui" || pathname === "/console") {
      return Response.redirect(new URL("/console/", request.url), 302);
    }
    // An unknown page is a missing page, not an API call.
    if (pathname.startsWith("/console/") || pathname.startsWith("/_ui/")) {
      return new Response("Not found", { status: 404 });
    }
    // The Content-Encoding header does not reach the container, so a gzip
    // body is decompressed here. Clients on a slow uplink send bulk
    // requests about ten times smaller this way.
    if (request.body && request.headers.get("content-encoding")?.toLowerCase() === "gzip") {
      const headers = new Headers(request.headers);
      headers.delete("content-encoding");
      headers.delete("content-length");
      request = new Request(request.url, {
        method: request.method,
        headers,
        body: request.body.pipeThrough(new DecompressionStream("gzip")),
      });
    }
    try {
      const started = Date.now();
      return timed(await env.NODE.getByName("primary").fetch(request), "worker", started);
    } catch (error) {
      return Response.json(
        { error: { type: "node_unavailable", reason: String(error?.message ?? error) }, status: 503 },
        { status: 503 },
      );
    }
  },
};
