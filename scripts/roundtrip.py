#!/usr/bin/env python3
"""Round-trip time of searches over one kept-alive connection.

    roundtrip.py <url> <index> [runs]

RUSKDB_KEY sets the bearer key. Prints, per query, the median and p95 time
at the client, the median time the server reports (`took`), and the
difference: network plus anything between the client and the engine.
"""
import http.client, json, os, statistics, sys, time, urllib.parse

url, index = sys.argv[1], sys.argv[2]
runs = int(sys.argv[3]) if len(sys.argv) > 3 else 30
parsed = urllib.parse.urlparse(url)
Conn = http.client.HTTPSConnection if parsed.scheme == "https" else http.client.HTTPConnection
headers = {"Content-Type": "application/json", "User-Agent": "roundtrip/1.0", "Accept-Encoding": "gzip"}
if os.environ.get("RUSKDB_KEY"):
    headers["Authorization"] = "Bearer " + os.environ["RUSKDB_KEY"]

started = time.perf_counter()
conn = Conn(parsed.netloc, timeout=60)
conn.connect()
print(f"connect (TCP{' + TLS' if parsed.scheme == 'https' else ''}): {(time.perf_counter() - started) * 1000:.0f} ms")

def call(method, path, body=None):
    started = time.perf_counter()
    conn.request(method, path, body=json.dumps(body) if body is not None else None, headers=headers)
    response = conn.getresponse()
    data = response.read()
    timing = dict(part.strip().split(";dur=") for part in (response.getheader("Server-Timing") or "").split(",") if ";dur=" in part)
    call.timing = {name: float(ms) for name, ms in timing.items()}
    call.encoding = response.getheader("Content-Encoding")
    return (time.perf_counter() - started) * 1000, response.status, data

def response_encoding(call):
    return getattr(call, "encoding", None)

text = {"multi_match": {"query": "brass ball valve", "fields": ["short_desc^3", "long_desc", "master_search"]}}
queries = [
    ("health check (no search)", "GET", "/_cluster/health", None),
    ("text, top 10", "POST", f"/{index}/_search", {"query": {"match": {"short_desc": "ball valve"}}}),
    ("complex: text + filters + 3 facets", "POST", f"/{index}/_search", {
        "size": 10,
        "query": {"bool": {"must": [text], "filter": [{"term": {"active": True}}]}},
        "aggs": {f: {"terms": {"field": f, "size": 20}} for f in ("brand_name", "categories", "manufacturer_name")},
        "highlight": {"fields": {"short_desc": {}}}}),
    ("complex, ids only", "POST", f"/{index}/_search", {
        "size": 10, "_source": False,
        "query": {"bool": {"must": [text], "filter": [{"term": {"active": True}}]}},
        "aggs": {f: {"terms": {"field": f, "size": 20}} for f in ("brand_name", "categories", "manufacturer_name")}}),
]
print("| Request | round trip p50 | p95 | server took | outside the engine | in Worker | waiting on node | response |")
print("|---|---:|---:|---:|---:|---:|---:|---:|")
for name, method, path, body in queries:
    for _ in range(3):
        call(method, path, body)
    times, took, size, worker, node = [], [], 0, [], []
    for _ in range(runs):
        elapsed, status, data = call(method, path, body)
        assert status == 200, (status, data[:200])
        times.append(elapsed)
        size = len(data)  # bytes on the wire
        if response_encoding(call) == "gzip":
            import gzip
            data = gzip.decompress(data)
        took.append(json.loads(data).get("took", 0) if body else 0)
        worker.append(call.timing.get("worker", 0))
        node.append(call.timing.get("node", 0))
    times.sort()
    p50, server = statistics.median(times), statistics.median(took)
    print(f"| {name} | {p50:.0f} ms | {times[int(len(times) * 0.95) - 1]:.0f} ms | {server:g} ms | {p50 - server:.0f} ms | {statistics.median(worker):.0f} ms | {statistics.median(node):.0f} ms | {size / 1024:.0f} KB |")
