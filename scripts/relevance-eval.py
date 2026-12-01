#!/usr/bin/env python3
"""Known-item relevance eval for a product index.

    relevance-eval.py <export.ndjson.gz> <index> <template> name=url [name=url ...]

Samples products from an export made by es-import.py, writes the queries a
person looking for each product might type (its part number, the part number
without punctuation or without its last character, words from its title, the same with a
typo, a phrase from the title, its UPC), runs them, and reports how often the
product comes back in the top 10 (recall@10) and how high (MRR@10).

No human judgments are needed, which makes it repeatable, but it only
measures finding a specific product. Title queries often match many near
identical products, so their absolute numbers are low for every engine; read
them as a comparison between engines or between templates.

Templates (how the typed text becomes a query):
  basic   bool/should of match and term clauses; no boosts, typos or prefixes
  rich    multi_match with field boosts and fuzziness, prefix and phrase clauses
  analyzed  the same, through sub-fields with stemming, synonyms and
            part-number analyzers

Per engine, <NAME>_AUTH sets the Authorization header. EVAL_SAMPLE (default
300) sets how many products are sampled.
"""

import gzip
import json
import os
import re
import sys
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor

SAMPLE = int(os.environ.get("EVAL_SAMPLE", "300"))
STOP = {"with", "and", "for", "the", "inch", "x", "in", "of", "to", "a"}


def words(text):
    return [w for w in re.findall(r"[A-Za-z]{3,}", text or "") if w.lower() not in STOP]


def typo(word):
    """Swaps two middle letters: 'valve' -> 'vlave'."""
    i = len(word) // 2
    return word[: i - 1] + word[i] + word[i - 1] + word[i + 1:]


def cases(doc):
    """(kind, text) queries that should find this product."""
    src = doc["_source"]
    out = []
    part, mpn, upc = src.get("part_number"), src.get("manufacturer_part_number"), src.get("upc")
    title = src.get("short_desc") or ""
    if part:
        out.append(("part number", part))
        if len(part) >= 6:
            out.append(("part number, last character missing", part[:-1]))
    if mpn and mpn != part:
        out.append(("maker part number", mpn))
        stripped = re.sub(r"[^A-Za-z0-9]", "", mpn).lower()
        if stripped != mpn.lower() and len(stripped) >= 4:
            out.append(("maker part number, no punctuation", stripped))
    if upc:
        out.append(("upc", upc))
    title_words = words(title)
    if len(title_words) >= 4:
        picked = title_words[:4]
        out.append(("title words", " ".join(picked)))
        longest = max(picked, key=len)
        if len(longest) >= 5:
            out.append(("title words, one typo", " ".join(typo(w) if w is longest else w for w in picked)))
    tokens = re.findall(r"[A-Za-z0-9]+", title)
    if len(tokens) >= 6:
        middle = len(tokens) // 2
        out.append(("title phrase", " ".join(tokens[middle - 1: middle + 2])))
    return out


def basic(text):
    should = [{"match": {f: text}} for f in ("short_desc", "long_desc", "master_search", "part_number_search")]
    should += [{"term": {f: text}} for f in ("part_number", "manufacturer_part_number", "upc")]
    return {"bool": {"should": should}}


def rich(text):
    return {"bool": {"should": [
        {"multi_match": {"query": text, "type": "best_fields", "tie_breaker": 0.3, "fuzziness": "AUTO",
                         "fields": ["short_desc^3", "long_desc", "master_search", "part_number_search^2"]}},
        {"match_phrase": {"short_desc": {"query": text, "slop": 2, "boost": 2}}},
        # An identifier typed exactly beats any near miss in the text.
        {"match": {"part_number_search": {"query": text, "operator": "and", "boost": 10}}},
        {"term": {"part_number": {"value": text, "boost": 20}}},
        {"term": {"manufacturer_part_number": {"value": text, "boost": 20}}},
        {"term": {"upc": {"value": text, "boost": 20}}},
        {"term": {"part_number_clean": {"value": text.lower(), "boost": 15}}},
        {"term": {"manufacturer_part_number_clean": {"value": text.lower(), "boost": 15}}},
        {"prefix": {"part_number": {"value": text, "boost": 40}}},
        {"prefix": {"manufacturer_part_number": {"value": text, "boost": 40}}},
    ]}}


def analyzed(text):
    """For an index whose sub-fields carry stemming, synonyms and part-number
    analyzers (the names are those of the catalogue this was written for)."""
    return {"bool": {"should": [
        {"multi_match": {"query": text, "type": "best_fields", "tie_breaker": 0.3, "fuzziness": "AUTO",
                         "fields": ["short_desc^3", "short_desc.full_text^2", "long_desc.full_text",
                                    "master_search", "part_number_search^2"]}},
        {"match": {"short_desc.synonym": {"query": text, "boost": 2}}},
        {"match_phrase": {"short_desc": {"query": text, "slop": 2, "boost": 2}}},
        {"match": {"part_number_search": {"query": text, "operator": "and", "boost": 10}}},
        {"match": {"part_number.text": {"query": text, "boost": 8}}},
        {"match": {"manufacturer_part_number.text": {"query": text, "boost": 8}}},
        {"match": {"part_number.ngram": {"query": text, "boost": 40}}},
        {"match": {"manufacturer_part_number.ngram": {"query": text, "boost": 40}}},
        {"term": {"part_number.normalized": {"value": text, "boost": 60}}},
        {"term": {"manufacturer_part_number.normalized": {"value": text, "boost": 60}}},
        {"term": {"upc": {"value": text, "boost": 60}}},
    ]}}


TEMPLATES = {"basic": basic, "rich": rich, "analyzed": analyzed}


def top_ids(url, auth, index, query):
    headers = {"Content-Type": "application/json", "User-Agent": "relevance-eval/1.0"}
    if auth:
        headers["Authorization"] = auth
    body = json.dumps({"size": 10, "_source": False, "query": query}).encode()
    req = urllib.request.Request(f"{url}/{index}/_search", data=body, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            return [h["_id"] for h in json.loads(resp.read())["hits"]["hits"]]
    except urllib.error.HTTPError as e:
        return RuntimeError(e.read().decode(errors="replace")[:300])


def main():
    if len(sys.argv) < 5 or sys.argv[3] not in TEMPLATES:
        sys.exit(__doc__)
    export, index, template = sys.argv[1:4]
    engines = [arg.split("=", 1) for arg in sys.argv[4:]]

    docs = []
    with gzip.open(export, "rt") as f:
        for line in f:
            if '"active":true' in line:
                docs.append(line)
    step = max(1, len(docs) // SAMPLE)
    sample = [json.loads(line) for line in docs[::step][:SAMPLE]]
    queries = [(doc["_id"], kind, text) for doc in sample for kind, text in cases(doc)]
    kinds = list(dict.fromkeys(kind for _, kind, _ in queries))
    print(f"{len(sample)} products, {len(queries)} queries, template: {template}\n")

    results = {}
    for name, url in engines:
        auth = os.environ.get(f"{name.upper()}_AUTH")
        with ThreadPoolExecutor(6) as pool:
            ranked = list(pool.map(lambda q: top_ids(url, auth, index, TEMPLATES[template](q[2])), queries))
        errors = [r for r in ranked if isinstance(r, RuntimeError)]
        if errors:
            print(f"{name}: {len(errors)} of {len(ranked)} queries failed, first: {errors[0]}\n")
        results[name] = ranked

    print("| Query kind | n | " + " | ".join(f"{n} recall@10 | {n} MRR@10" for n, _ in engines) + " |")
    print("|---|---:|" + "---:|" * (2 * len(engines)))
    for kind in kinds + ["all"]:
        rows = [i for i, q in enumerate(queries) if kind in (q[1], "all")]
        cells = []
        for name, _ in engines:
            found = rr = 0.0
            for i in rows:
                ranked = results[name][i]
                if not isinstance(ranked, RuntimeError) and queries[i][0] in ranked:
                    found += 1
                    rr += 1 / (ranked.index(queries[i][0]) + 1)
            cells.append(f"{found / len(rows):.2f} | {rr / len(rows):.2f}")
        print(f"| {kind} | {len(rows)} | " + " | ".join(cells) + " |")


if __name__ == "__main__":
    main()
