#!/usr/bin/env python3
"""Copy indexes from Elasticsearch into RuskDB.

    es-import.py export  <dir> <index>...    # Elasticsearch -> <dir>/<index>.ndjson.gz
    es-import.py mapping <dir> <index>...    # refresh <dir>/<index>.mapping.json only
    es-import.py load    <dir> <index>...    # <dir> -> RuskDB (creates each index)

Environment: ES_URL, ES_API_KEY for export; RUSKDB_URL (default
http://127.0.0.1:9200) and optional RUSKDB_KEY for load. LOAD_PLAIN=1 loads
with field types only, leaving out analyzers and sub-fields.
LOAD_SUBFIELD_COLUMNS=1 also makes keyword sub-fields sortable.

The mapping keeps what RuskDB has: text, keyword, long, double, boolean and
date fields, with their analyzers, normalizers and sub-fields, and the
index's analysis settings. Flattened objects, vectors and wildcard fields are
not indexed; everything except vectors stays in `_source`. Loading an index
twice replaces its documents.
"""

import gzip
import json
import os
import sys
import time
import urllib.error
import urllib.request

TYPES = {
    "text": "text", "keyword": "keyword", "boolean": "boolean", "date": "date",
    "long": "long", "integer": "long", "short": "long", "byte": "long",
    "double": "double", "float": "double", "half_float": "double", "scaled_float": "double",
}
PAGE = 1000
BATCH_DOCS = int(os.environ.get("LOAD_BATCH_DOCS", "1000"))
BATCH_BYTES = 8 << 20


def call(method, url, body=None, headers=None, tries=6):
    data = None
    if body is not None:
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
    for attempt in range(tries):
        # Some proxies refuse urllib's default user agent.
        headers = {"User-Agent": "es-import/1.0", **(headers or {})}
        req = urllib.request.Request(url, data=data, method=method, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=180) as resp:
                return json.loads(resp.read() or b"{}")
        except urllib.error.HTTPError as e:
            text = e.read().decode(errors="replace")[:500]
            if e.code < 500 and e.code != 429:
                raise RuntimeError(f"{method} {url}: {e.code} {text}") from None
            last = f"{e.code} {text}"
        except OSError as e:
            last = str(e)
        time.sleep(min(60, 2 ** attempt))
    raise RuntimeError(f"{method} {url}: gave up: {last}")


def es(method, path, body=None):
    headers = {"Authorization": "ApiKey " + os.environ["ES_API_KEY"], "Content-Type": "application/json"}
    return call(method, os.environ["ES_URL"].rstrip("/") + path, body, headers)


def rusk(method, path, body=None, content_type="application/json", compress=False):
    headers = {"Content-Type": content_type}
    if compress:
        body, headers["Content-Encoding"] = gzip.compress(body, 3), "gzip"
    if os.environ.get("RUSKDB_KEY"):
        headers["Authorization"] = "Bearer " + os.environ["RUSKDB_KEY"]
    return call(method, os.environ.get("RUSKDB_URL", "http://127.0.0.1:9200").rstrip("/") + path, body, headers)


def convert_field(spec):
    """One field's mapping in RuskDB's terms, or None if it cannot be indexed."""
    kind = spec.get("type", "object")
    if kind not in TYPES or spec.get("index") is False:
        return None
    field = {"type": TYPES[kind]}
    if kind == "text":
        field.update({k: spec[k] for k in ("analyzer", "search_analyzer") if k in spec})
    if kind == "keyword" and "normalizer" in spec:
        field["normalizer"] = spec["normalizer"]
    return field


def convert_mapping(properties):
    """Returns (RuskDB properties, vector field names, {skipped field: why}).

    Analyzers, normalizers and sub-fields are carried over. Sub-fields of a
    kind RuskDB lacks are dropped, and named with their parent in `skipped`.
    """
    kept, vectors, skipped = {}, [], {}
    for name, spec in properties.items():
        kind = spec.get("type", "object")
        field = convert_field(spec)
        if kind == "dense_vector":
            vectors.append(name)
            skipped[name] = kind
        elif name.startswith("_"):
            skipped[name] = "reserved name"
        elif field is None:
            skipped[name] = kind if kind not in TYPES else "not indexed"
        else:
            subs = {}
            for sub, sub_spec in spec.get("fields", {}).items():
                converted = convert_field(sub_spec)
                if converted is None:
                    skipped[f"{name}.{sub}"] = sub_spec.get("type", "object")
                else:
                    subs[sub] = converted
            if subs:
                field["fields"] = subs
            kept[name] = field
    return kept, vectors, skipped


def write_mapping(out_dir, index):
    """Writes <index>.mapping.json and returns the vector field names."""
    os.makedirs(out_dir, exist_ok=True)
    mapping = es("GET", f"/{index}/_mapping")[index]["mappings"].get("properties", {})
    settings = es("GET", f"/{index}/_settings")[index]["settings"]["index"]
    kept, vectors, skipped = convert_mapping(mapping)
    with open(f"{out_dir}/{index}.mapping.json", "w") as f:
        json.dump({"properties": kept, "analysis": settings.get("analysis", {}), "skipped": skipped},
                  f, indent=1, sort_keys=True)
    return vectors


def export(out_dir, index):
    vectors = write_mapping(out_dir, index)

    pit = es("POST", f"/{index}/_pit?keep_alive=5m")["id"]
    body = {"size": PAGE, "sort": ["_shard_doc"], "track_total_hits": False,
            "_source": {"excludes": vectors}, "pit": {"id": pit, "keep_alive": "5m"}}
    done, started = 0, time.time()
    tmp = f"{out_dir}/{index}.ndjson.gz.tmp"
    try:
        with gzip.open(tmp, "wt", compresslevel=4) as out:
            while True:
                page = es("POST", "/_search", body)
                hits = page["hits"]["hits"]
                if not hits:
                    break
                for hit in hits:
                    out.write(json.dumps({"_id": hit["_id"], "_source": hit["_source"]}, separators=(",", ":")))
                    out.write("\n")
                done += len(hits)
                body["search_after"] = hits[-1]["sort"]
                body["pit"]["id"] = page.get("pit_id", pit)
                if done % 20000 == 0:
                    print(f"{index}: {done} exported, {done / (time.time() - started):.0f} docs/s", flush=True)
    finally:
        try:
            es("DELETE", "/_pit", {"id": body["pit"]["id"]})
        except RuntimeError:
            pass
    os.replace(tmp, f"{out_dir}/{index}.ndjson.gz")
    print(f"{index}: exported {done} documents in {time.time() - started:.0f}s", flush=True)


def load(out_dir, index):
    """Sends bulk requests from LOAD_WORKERS threads (default 8) at once."""
    from concurrent.futures import ThreadPoolExecutor
    from threading import BoundedSemaphore, Lock

    workers = int(os.environ.get("LOAD_WORKERS", "8"))
    # Gzip bodies unless LOAD_GZIP=0 (Elasticsearch and RuskDB both accept them).
    compress = os.environ.get("LOAD_GZIP", "1") != "0"
    with open(f"{out_dir}/{index}.mapping.json") as f:
        saved = json.load(f)
    if os.environ.get("LOAD_PLAIN") == "1":
        # Field types only: no analyzers, normalizers or sub-fields.
        saved = {"properties": {name: {"type": field["type"]} for name, field in saved["properties"].items()}}
    # Keyword sub-fields are copies to match in other ways. Being able to sort
    # and aggregate on them as well takes a tenth more space.
    if os.environ.get("LOAD_SUBFIELD_COLUMNS") != "1":
        for field in saved["properties"].values():
            for copy in field.get("fields", {}).values():
                if copy["type"] == "keyword":
                    copy.setdefault("doc_values", False)
    # Only the fields the export describes: new ones are not to be indexed.
    rusk("PUT", f"/{index}", {"mappings": {"dynamic": False, "properties": saved["properties"]},
                              "settings": {"analysis": saved.get("analysis", {})}})
    lock, slots = Lock(), BoundedSemaphore(workers * 2)
    state = {"sent": 0, "failed": 0, "first_error": None}
    started = time.time()

    def send(lines, count):
        try:
            result = rusk("POST", f"/{index}/_bulk", "".join(lines).encode(), "application/x-ndjson", compress)
            errors = [e for e in (next(iter(i.values())).get("error") for i in result.get("items", [])) if e]
        except RuntimeError as e:
            errors = [str(e)] * count
        finally:
            slots.release()
        with lock:
            before = state["sent"]
            state["sent"] += count
            state["failed"] += len(errors)
            if errors and not state["first_error"]:
                state["first_error"] = errors[0]
            if state["sent"] // 20000 > before // 20000:
                rate = state["sent"] / (time.time() - started)
                print(f"{index}: {state['sent']} loaded, {rate:.0f} docs/s", flush=True)

    # A line is {"_id":<id>,"_source":<source>}; cut it without parsing the source.
    decoder, marker = json.JSONDecoder(), ',"_source":'
    batch, size, count, total = [], 0, 0, 0
    with ThreadPoolExecutor(workers) as pool, gzip.open(f"{out_dir}/{index}.ndjson.gz", "rt") as src:
        def submit():
            slots.acquire()
            pool.submit(send, batch, count)
        for line in src:
            doc_id, end = decoder.raw_decode(line, 7)
            batch.append('{"index":{"_id":%s}}\n' % json.dumps(doc_id))
            batch.append(line[end + len(marker):-2] + "\n")
            size += len(line)
            count += 1
            total += 1
            if count >= BATCH_DOCS or size >= BATCH_BYTES:
                submit()
                batch, size, count = [], 0, 0
        if batch:
            submit()
    elapsed = time.time() - started
    failed = state["failed"]
    print(f"{index}: loaded {total - failed} of {total} in {elapsed:.0f}s, {total / elapsed:.0f} docs/s, "
          f"{workers} streams" + (f"; {failed} failed, first error: {state['first_error']}" if failed else ""),
          flush=True)


def main():
    actions = {"export": export, "load": load, "mapping": write_mapping}
    if len(sys.argv) < 4 or sys.argv[1] not in actions:
        sys.exit(__doc__)
    action = actions[sys.argv[1]]
    for index in sys.argv[3:]:
        action(sys.argv[2], index)


if __name__ == "__main__":
    main()
