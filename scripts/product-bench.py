#!/usr/bin/env python3
"""Times product-catalogue searches (filters, facets, sorts) against one or
more engines that speak the Elasticsearch search API.

    product-bench.py <index> name=url [name=url ...]

Example: product-bench.py prod-x ruskdb=http://127.0.0.1:9311 es=http://127.0.0.1:9200

Field values used in filters are read from the first engine, so every engine
gets identical requests. Prints the median time the server reports (`took`),
p50/p95 measured at the client one request at a time, the hit total each
engine reports, and the throughput of the whole set from 8 clients.

Per engine, <NAME>_AUTH sets the Authorization header and <NAME>_PARAMS a
query string (for Elasticsearch, request_cache=false keeps repeated
aggregations from being answered out of its request cache). BENCH_RUNS and
BENCH_LOAD_SECONDS (0 skips the throughput run) adjust the work.
"""

import json
import os
import statistics
import sys
import threading
import time
import urllib.request

WARMUP, CLIENTS = 5, 8
RUNS = int(os.environ.get("BENCH_RUNS", "40"))
LOAD_SECONDS = int(os.environ.get("BENCH_LOAD_SECONDS", "8"))
ENGINES = {}


def search(url, index, body):
    auth, params = ENGINES.get(url, (None, None))
    headers = {"Content-Type": "application/json", "User-Agent": "product-bench/1.0"}
    if auth:
        headers["Authorization"] = auth
    req = urllib.request.Request(
        f"{url}/{index}/_search" + (f"?{params}" if params else ""), data=json.dumps(body).encode(), headers=headers)
    with urllib.request.urlopen(req, timeout=60) as resp:
        return json.loads(resp.read())


def top_values(url, index, field, n):
    body = {"size": 0, "aggs": {"v": {"terms": {"field": field, "size": n}}}}
    return [b["key"] for b in search(url, index, body)["aggregations"]["v"]["buckets"]]


def queries(url, index):
    brands = top_values(url, index, "brand_name", 12)
    cats = top_values(url, index, "categories", 6)
    live = [{"term": {"active": True}}]
    facets = {
        "brands": {"terms": {"field": "brand_name", "size": 20}},
        "categories": {"terms": {"field": "categories", "size": 20}},
        "manufacturers": {"terms": {"field": "manufacturer_name", "size": 20}},
    }
    text = lambda q: {"match": {"short_desc": q}}
    exact = {"track_total_hits": True}
    return [
        ("text, top 10", {"query": text("ball valve"), **exact}),
        ("text, both words required", {"query": {"match": {"short_desc": {"query": "copper elbow", "operator": "and"}}}, **exact}),
        ("text + active filter", {"query": {"bool": {"must": [text("valve")], "filter": live}}, **exact}),
        ("text + brand + category filter", {"query": {"bool": {"must": [text("valve")], "filter": live + [
            {"term": {"brand_name": brands[0]}}, {"term": {"categories": cats[0]}}]}}, **exact}),
        ("filter only: brand in 12 brands", {"query": {"bool": {"filter": [{"terms": {"brand_name": brands}}]}}, **exact}),
        ("text across 3 fields", {"query": {"bool": {"should": [
            {"match": {"short_desc": "pvc pipe"}}, {"match": {"long_desc": "pvc pipe"}},
            {"match": {"master_search": "pvc pipe"}}]}}, **exact}),
        ("text + 3 facets", {"size": 10, "query": {"bool": {"must": [text("valve")], "filter": live}}, "aggs": facets, **exact}),
        ("category filter + 3 facets", {"size": 10, "query": {"bool": {"filter": live + [{"term": {"categories": cats[0]}}]}}, "aggs": facets, **exact}),
        ("3 facets over everything", {"size": 0, "aggs": facets}),
        ("brand facet inside a category", {"size": 0, "query": {"term": {"categories": cats[1]}},
                                         "aggs": {"brands": facets["brands"]}}),
        ("best sellers of a brand (sort)", {"query": {"bool": {"filter": live + [{"term": {"brand_name": brands[1]}}]}},
                                           "sort": [{"sales_hits": "desc"}], **exact}),
        ("sales stats per filtered set", {"size": 0, "query": {"bool": {"filter": [{"terms": {"brand_name": brands[:4]}}]}},
                                         "aggs": {"sales": {"stats": {"field": "sales_hits"}}}}),
        ("range filter + facet", {"size": 0, "query": {"range": {"sales_hits": {"gte": 1}}},
                                 "aggs": {"brands": facets["brands"]}}),
        ("text, default hit count", {"query": text("valve")}),
    ]


def measure(url, index, body):
    for _ in range(WARMUP):
        result = search(url, index, body)
    times, took = [], []
    for _ in range(RUNS):
        started = time.perf_counter()
        result = search(url, index, body)
        times.append((time.perf_counter() - started) * 1000)
        took.append(result["took"])
    times.sort()
    total = result["hits"]["total"]
    hits = f"{total['value']}{'+' if total['relation'] != 'eq' else ''}"
    return statistics.median(took), statistics.median(times), times[int(len(times) * 0.95) - 1], hits


def throughput(url, index, bodies):
    done, stop = [0] * CLIENTS, time.time() + LOAD_SECONDS

    def run(i):
        n = i
        while time.time() < stop:
            search(url, index, bodies[n % len(bodies)])
            n += 1
            done[i] += 1
    threads = [threading.Thread(target=run, args=(i,)) for i in range(CLIENTS)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    return sum(done) / LOAD_SECONDS


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    index = sys.argv[1]
    engines = [arg.split("=", 1) for arg in sys.argv[2:]]
    for name, url in engines:
        ENGINES[url] = (os.environ.get(f"{name.upper()}_AUTH"), os.environ.get(f"{name.upper()}_PARAMS"))
    qs = queries(engines[0][1], index)
    header = "| Query | " + " | ".join(f"{n} took | {n} p50 | {n} p95 | {n} hits" for n, _ in engines) + " |"
    print(header)
    print("|---|" + "---:|" * (4 * len(engines)))
    for name, body in qs:
        cells = []
        for _, url in engines:
            took, p50, p95, total = measure(url, index, body)
            cells.append(f"{took:g} | {p50:.2f} | {p95:.2f} | {total}")
        print(f"| {name} | " + " | ".join(cells) + " |", flush=True)
    bodies = [b for _, b in qs]
    print()
    for name, url in engines if LOAD_SECONDS else []:
        print(f"{name}: {throughput(url, index, bodies):.0f} queries/s with {CLIENTS} clients")


if __name__ == "__main__":
    main()
