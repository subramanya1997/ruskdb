#!/usr/bin/env python3
"""Runs Elasticsearch's REST test suite against any server that speaks its API.

    es-conformance.py <elasticsearch-checkout> --server url [--server ...]
                      [--only substring] [--ids file] [--out results.json]

The suite is the YAML tests Elasticsearch runs against itself over HTTP. They
are not part of this repository (they carry Elastic's licence): point this at
a checkout of github.com/elastic/elasticsearch, tagged with the version of
the server you compare with. Needs PyYAML.

EVERY INDEX ON THE SERVER IS DELETED before each test, as the official runner
does, so only loopback addresses are accepted, and a server that has indexes
when this starts is left alone unless --wipe-first is given: it may be somebody
else's. Several --server values are several empty copies of the same server:
the tests are shared out among them.

Behaviour follows the official runner (test/yaml-rest-runner), except:
  - where that picks a path or method at random, this takes a fixed one;
  - unexpected Warning headers are not failures (missing expected ones are);
  - the X-Elastic-Product header is checked and reported per test, but only
    fails a test with --strict-header;
  - a test that passes although a step reached no route at all (an empty 404
    or 405, which satisfies `catch: missing`) is reported as `hollow`.

Prerequisites (`requires`, `skip`) ask the server for its features. A server
that cannot say is run against everything with --ignore-prerequisites;
compare it with the tests a real Elasticsearch passes (--ids).

--assume api[,api] answers those calls with an empty success when the server
has no such route, to see what a missing endpoint is hiding.
"""

import argparse
import base64
import collections
import glob
import http.client
import json
import multiprocessing
import os
import re
import sys
import time
import urllib.parse

import yaml

LOOPBACK = {"127.0.0.1", "localhost", "::1"}

RUNNER_FEATURES = {
    "catch_unauthorized", "default_shards", "embedded_stash_key", "headers", "node_selector", "stash_in_key",
    "stash_in_path", "stash_path_replace", "warnings", "warnings_regex", "yaml", "contains", "matches_in_any_order",
    "transform_and_set", "arbitrary_key", "allowed_warnings", "allowed_warnings_regex", "close_to", "is_after",
    "capabilities",
}

CATCHES = {
    "bad_request": {400}, "unauthorized": {401}, "forbidden": {403}, "missing": {404}, "request_timeout": {408},
    "conflict": {409}, "unavailable": {503},
}


# --- Reading the suite -----------------------------------------------------

def loader(base):
    """YAML as Elasticsearch's parser (Jackson) reads it: no dates, no
    yes/no/on/off booleans, no base-60 or octal numbers."""
    made = type("Loader", (base,), {"yaml_implicit_resolvers": {}})
    for tag, pattern, first in (
        ("bool", r"^(?:true|True|TRUE|false|False|FALSE)$", list("tTfF")),
        ("null", r"^(?:~|null|Null|NULL|)$", ["~", "n", "N", ""]),
        ("int", r"^[-+]?(?:0|[1-9][0-9_]*)$", list("-+0123456789")),
        ("float", r"^[-+]?[0-9][0-9_]*(?:\.[0-9]*(?:[eE][-+]?[0-9]+)?|[eE][-+]?[0-9]+)$", list("-+0123456789")),
        ("merge", r"^(?:<<)$", ["<"]),
    ):
        made.add_implicit_resolver("tag:yaml.org,2002:" + tag, re.compile(pattern), first)
    return made


PlainLoader = loader(yaml.SafeLoader)
Loader = loader(getattr(yaml, "CSafeLoader", yaml.SafeLoader))


def read_yaml(path):
    with open(path, encoding="utf-8") as f:
        text = f.read()
    try:
        return list(yaml.load_all(text, Loader))
    except yaml.YAMLError:
        # libyaml refuses a few things the format allows.
        return list(yaml.load_all(text, PlainLoader))


def load_suite(root):
    """[(id, setup, teardown, steps)] for every test, and the files that are
    templates for Elasticsearch's build to fill in, not tests yet."""
    tests, unreadable = [], []
    patterns = [("core", f"{root}/rest-api-spec/src/yamlRestTest/resources/rest-api-spec/test")]
    for module in sorted(glob.glob(f"{root}/modules/*/src/yamlRestTest/resources/rest-api-spec/test")):
        patterns.append((module.split("/modules/")[1].split("/")[0], module))
    for area, base in patterns:
        for path in sorted(glob.glob(f"{base}/**/*.yml", recursive=True)):
            name = f"{area}/{os.path.relpath(path, base)[:-4]}"
            setup, teardown, found = [], [], []
            try:
                documents = read_yaml(path)
            except yaml.YAMLError:
                unreadable.append(name)
                continue
            for document in documents:
                for title, steps in (document or {}).items():
                    if title == "setup":
                        setup = steps or []
                    elif title == "teardown":
                        teardown = steps or []
                    else:
                        found.append((str(title), steps or []))
            tests += [(f"{name}::{title}", setup, teardown, steps) for title, steps in found]
    return tests, unreadable


def load_specs(root):
    """API name to its URL patterns, from the machine-readable API spec."""
    specs = {}
    places = [f"{root}/rest-api-spec/src/main/resources/rest-api-spec/api"]
    places += glob.glob(f"{root}/modules/*/src/*/resources/rest-api-spec/api")
    for place in places:
        for path in glob.glob(f"{place}/*.json"):
            if os.path.basename(path) == "_common.json":
                continue
            with open(path, encoding="utf-8") as f:
                for name, spec in json.load(f).items():
                    specs[name] = [(p["path"], p["methods"], set(p.get("parts", {}))) for p in spec["url"]["paths"]]
    return specs


# --- Values kept between steps ---------------------------------------------

class Failure(Exception):
    pass


class Unsupported(Exception):
    """The test needs something this runner cannot do."""


def walk(path, value, stash):
    """The value at a dotted path; `\\.` is a dot inside a key."""
    parts = [re.sub(r"\\+\.", ".", p) for p in re.split(r"(?<!\\)\.", path)] if path else []
    for part in parts:
        if part == "":
            continue
        if stash is not None and is_stashed(part):
            part = to_text(stash_value(part, stash))
        if isinstance(value, dict):
            if part == "_arbitrary_key_":
                if not value:
                    raise Failure(f"[{path}]: no key to take from an empty object")
                value = next(iter(value))
            else:
                value = value.get(part)
        elif isinstance(value, list):
            try:
                index = int(part)
                if index < 0:
                    raise ValueError
                value = value[index]
            except (ValueError, IndexError):
                raise Failure(f"[{path}]: [{part}] is not in a list of {len(value)}") from None
        else:
            raise Failure(f"[{path}]: nothing named [{part}] inside {type(value).__name__}")
        if value is None:
            return None
    return value


def to_text(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (dict, list)):
        return json.dumps(value, ensure_ascii=False)
    return "null" if value is None else str(value)


def is_stashed(value):
    return isinstance(value, str) and (value.startswith("$") and len(value) > 1 or "${" in value)


def stash_value(key, stash):
    if "${" in key:
        whole = re.fullmatch(r"\$\{([^}]+)\}", key)
        if whole:
            return walk(whole.group(1), stash, None)
        return re.sub(r"\$\{([^}]+)\}", lambda m: to_text(walk(m.group(1), stash, None)), key)
    name = key[1:]
    if re.split(r"(?<!\\)\.", name)[0] not in stash:
        raise Failure(f"nothing was stored as [{key}]")
    return walk(name, stash, stash)


def fill(value, stash):
    """Replaces `$name` in a request body or an expected value."""
    if isinstance(value, dict):
        return {(to_text(stash_value(k, stash)) if is_stashed(k) else to_text(k)): fill(v, stash) for k, v in value.items()}
    if isinstance(value, list):
        return [fill(v, stash) for v in value]
    if is_stashed(value):
        return stash_value(value, stash)
    return value


# --- Talking to the server -------------------------------------------------

class Response:
    def __init__(self, status, headers, data, head):
        self.status, self.headers, self.head = status, headers, head
        self.text = data.decode("utf-8", "replace")
        self.parsed = None
        self.is_parsed = False
        kind = (headers.get("content-type") or "").split(";")[0].strip().lower()
        if data and not head:
            if "json" in kind:
                try:
                    self.parsed, self.is_parsed = json.loads(self.text), True
                except ValueError:
                    pass
            elif "yaml" in kind:
                self.parsed, self.is_parsed = yaml.load(self.text, Loader), True
        # No handler ran: a framework's bare 404 or 405, not an API's error.
        self.unrouted = status in (404, 405) and not data

    def mistaken(self, path):
        """True when `/_name` was taken for an index called `_name`."""
        first = path.strip("/").split("/")[0].split("?")[0]
        return first.startswith("_") and self.status in (400, 404) and re.search(
            r"index (?:name )?\[%s\]" % re.escape(first), self.text) is not None

    def body(self):
        if self.head:
            return None
        return self.parsed if self.is_parsed else self.text

    def value(self, path, stash):
        if self.is_parsed:
            return walk(path, self.parsed, stash)
        if path == "" and self.head:
            return self.status < 400
        return None


class Server:
    def __init__(self, url, timeout):
        parsed = urllib.parse.urlparse(url)
        if parsed.hostname not in LOOPBACK:
            sys.exit(f"refusing to run against {url}: this deletes every index on the server")
        self.host, self.port, self.timeout, self.conn = parsed.hostname, parsed.port, timeout, None

    def request(self, method, path, body=None, headers=None):
        for attempt in (0, 1):
            if self.conn is None:
                self.conn = http.client.HTTPConnection(self.host, self.port, timeout=self.timeout)
            try:
                self.conn.request(method, path, body=body, headers=headers or {})
                raw = self.conn.getresponse()
                data = raw.read()
                names = {}
                for key, value in raw.getheaders():
                    names[key.lower()] = value if key.lower() not in names else names[key.lower()] + "\n" + value
                if (names.get("connection") or "").lower() == "close":
                    self.conn.close()
                    self.conn = None
                return Response(raw.status, names, data, method == "HEAD")
            except (http.client.HTTPException, OSError) as e:
                self.conn.close()
                self.conn = None
                # A kept-alive connection the server closed: once more.
                if attempt or isinstance(e, TimeoutError):
                    raise Failure(f"no answer to {method} {path}: {type(e).__name__} {e}") from None


def documents(body):
    """A step's body as the list of JSON objects to send."""
    if isinstance(body, list):
        return [d for item in body for d in documents(item)]
    if isinstance(body, str):
        out, at, decoder = [], 0, json.JSONDecoder(strict=False)
        while True:
            while at < len(body) and body[at] in " \t\r\n":
                at += 1
            if at >= len(body):
                return out
            try:
                value, at = decoder.raw_decode(body, at)
            except ValueError as e:
                raise Unsupported(f"a body this runner cannot read: {e}") from None
            out.append(value)
    return [] if body is None else [body]


def param_text(value):
    if isinstance(value, list):
        return ",".join(to_text(v) for v in value)
    return to_text(value)


# --- Assertions ------------------------------------------------------------

def is_number(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def same(actual, expected):
    if is_number(actual) and is_number(expected):
        return float(actual) == float(expected)
    if isinstance(actual, bool) or isinstance(expected, bool):
        return actual is expected
    if isinstance(actual, dict) and isinstance(expected, dict):
        return actual.keys() == expected.keys() and all(same(actual[k], expected[k]) for k in expected)
    if isinstance(actual, list) and isinstance(expected, list):
        return len(actual) == len(expected) and all(map(same, actual, expected))
    return type(actual) is type(expected) and actual == expected


def java_text(value):
    """A value as Java prints it, which `catch` patterns are matched with."""
    if isinstance(value, dict):
        return "{" + ", ".join(f"{k}={java_text(v)}" for k, v in value.items()) + "}"
    if isinstance(value, list):
        return "[" + ", ".join(map(java_text, value)) + "]"
    return to_text(value)


def java_regex(pattern):
    """Java's regex syntax, in the comments mode the suite is written for."""
    pattern = pattern.replace(r"\p{Alpha}", "[A-Za-z]").replace(r"\h", r"[ \t]").replace(r"\R", r"(?:\r\n|\n|\r)")
    try:
        # Python has no possessive quantifiers before 3.11, nor nested classes.
        return re.compile(re.sub(r"([+*?])\+", r"\1", pattern), re.VERBOSE)
    except re.error as e:
        raise Unsupported(f"a pattern this runner cannot compile: {e}") from None


def short(value):
    text = to_text(value)
    return text if len(text) <= 160 else text[:157] + "..."


def check_match(field, actual, expected):
    if isinstance(expected, str):
        pattern = expected.strip()
        if len(pattern) > 2 and pattern.startswith("/") and pattern.endswith("/"):
            if not isinstance(actual, str):
                raise Failure(f"[{field}] should be text matching a pattern, was {short(actual)}")
            if not java_regex(pattern[1:-1]).search(actual):
                raise Failure(f"[{field}] does not match the pattern, was {short(actual)}")
            return
    if not same(actual, expected):
        raise Failure(f"[{field}] should be {short(expected)}, was {short(actual)}")


def compare(kind, field, actual, expected):
    if actual is None:
        raise Failure(f"[{field}] is missing")
    if is_number(actual) != is_number(expected):
        raise Failure(f"[{field}] cannot be compared: {short(actual)} with {short(expected)}")
    held = {"gt": actual > expected, "gte": actual >= expected, "lt": actual < expected, "lte": actual <= expected}
    if not held[kind]:
        raise Failure(f"[{field}] should be {kind} {short(expected)}, was {short(actual)}")


# --- Running one test ------------------------------------------------------

class Run:
    def __init__(self, server, specs, options):
        self.server, self.specs, self.options = server, specs, options
        self.features = None
        self.capabilities = {}

    def reset(self):
        self.stash, self.last, self.apis, self.trace = {}, None, [], {}
        self.hollow, self.no_header, self.assumed, self.calls = [], False, [], []

    # What the server says it has.
    def has_feature(self, name):
        if self.features is None:
            state = self.server.request("GET", "/_cluster/state?filter_path=nodes_features").parsed or {}
            nodes = [set(n.get("features", [])) for n in state.get("nodes_features", [])]
            self.features = set.intersection(*nodes) if nodes else set()
            info = self.server.request("GET", "/").parsed or {}
            self.version = tuple(int(n) for n in re.findall(r"\d+", info["version"]["number"])[:3])
        gate = re.fullmatch(r"gte_v(\d+)\.(\d+)\.(\d+)", name)
        if gate:
            return self.version >= tuple(map(int, gate.groups()))
        return name in self.features

    def has_capability(self, check):
        query = {k: param_text(check[k]) for k in ("method", "path", "parameters", "capabilities") if check.get(k)}
        query.setdefault("method", "GET")
        key = urllib.parse.urlencode(query)
        if key not in self.capabilities:
            answer = self.server.request("GET", "/_capabilities?" + key)
            self.capabilities[key] = answer.status == 200 and (answer.parsed or {}).get("supported") is True
        return self.capabilities[key]

    def skip_reason(self, steps):
        as_list = lambda v: v if isinstance(v, list) else [] if v is None else [v]
        for step in steps:
            if not isinstance(step, dict):
                continue
            for section in ("skip", "requires"):
                rule = step.get(section)
                if not isinstance(rule, dict):
                    continue
                features = as_list(rule.get("features")) + as_list(rule.get("test_runner_features"))
                for feature in features:
                    if feature in ("xpack", "no_xpack"):
                        if self.options.ignore_prerequisites or feature == "xpack":
                            continue
                        return "only for a build without x-pack"
                    if feature not in RUNNER_FEATURES:
                        return f"runner feature [{feature}]"
                if rule.get("awaits_fix"):
                    return "awaits a fix in Elasticsearch"
                if self.options.ignore_prerequisites:
                    continue
                named = as_list(rule.get("cluster_features"))
                checks = as_list(rule.get("capabilities"))
                if section == "requires":
                    lacking = [f for f in named if not self.has_feature(f)]
                    lacking += [c.get("path") for c in checks if not self.has_capability(c)]
                    if lacking:
                        return f"server lacks {lacking}"
                else:
                    if any(self.has_feature(f) for f in named) or any(self.has_capability(c) for c in checks):
                        return f"skipped for this server: {rule.get('reason')}"
                    for issue in as_list(rule.get("known_issues")):
                        if self.has_feature(issue["cluster_feature"]) and not self.has_feature(issue["fixed_by"]):
                            return "known issue in this server"
        return None

    def call(self, api, arguments, headers):
        if api == "raw":
            arguments = dict(arguments)
            method, path = arguments.pop("method"), "/" + str(arguments.pop("path")).lstrip("/")
            bodies, params = documents(arguments.pop("body", None)), arguments
            query = {k: param_text(v) for k, v in params.items()}
        else:
            if api not in self.specs:
                raise Unsupported(f"no specification for the API [{api}]")
            params = {}
            for name, value in (arguments or {}).items():
                if name in ("body", "method") or value is None:
                    continue
                value = param_text(value)
                params[name] = to_text(stash_value(value, self.stash)) if is_stashed(value) else value
            fitting = [p for p in self.specs[api] if p[2] <= params.keys()]
            if not fitting:
                raise Unsupported(f"[{api}] has no path for {sorted(params)}")
            path, methods, parts = max(fitting, key=lambda p: len(p[2]))
            for part in parts:
                path = path.replace("{%s}" % part, urllib.parse.quote(params[part], safe="!$&'()*+,;=:@~"))
            query = {k: v for k, v in params.items() if k not in parts}
            bodies = documents((arguments or {}).get("body"))
            method = (arguments or {}).get("method")
            if not method:
                method = "POST" if bodies and "POST" in methods and "GET" in methods else methods[0]
        query.pop("ignore", None)
        if query.setdefault("error_trace", "true") == "false":
            del query["error_trace"]
        sent = {k: to_text(stash_value(v, self.stash)) if is_stashed(v) else to_text(v) for k, v in (headers or {}).items()}
        payload = None
        if bodies:
            kind = next((v for k, v in sent.items() if k.lower() == "content-type"), None)
            filled = [fill(b, self.stash) for b in bodies]
            if kind and "yaml" in kind:
                payload = yaml.safe_dump(filled[0], allow_unicode=True).encode()
            elif kind and ("cbor" in kind or "smile" in kind):
                raise Unsupported("binary request bodies")
            else:
                lines = [json.dumps(b, ensure_ascii=False) for b in filled]
                payload = (lines[0] if len(lines) == 1 else "\n".join(lines) + "\n").encode()
            if not kind:
                sent["Content-Type"] = "application/json"
        self.trace = {"request": f"{method} {path}", "query": query}
        if payload is not None:
            self.trace["body"] = payload.decode()[:600]
        target = path + ("?" + urllib.parse.urlencode(query) if query else "")
        response = self.server.request(method, target, payload, sent)
        response.unrouted = response.unrouted or response.mistaken(path)
        self.trace["status"] = response.status
        self.calls.append([api, response.status if not response.unrouted else 0])
        if response.unrouted and api in self.options.assume:
            self.assumed.append(api)
            response = Response(200, {"content-type": "application/json"}, b"{}", False)
        self.last = response
        self.stash["body"] = response.body()
        if sent:
            self.stash["request_headers"] = sent
        if response.unrouted:
            self.hollow.append(api)
        return response

    def do(self, step):
        step = dict(step)
        catch, headers = step.pop("catch", None), step.pop("headers", None)
        expected, patterns = step.pop("warnings", None) or [], step.pop("warnings_regex", None) or []
        for ignored in ("allowed_warnings", "allowed_warnings_regex", "node_selector"):
            step.pop(ignored, None)
        (api, arguments), = step.items()
        self.apis.append(api)
        self.trace = {}
        if catch == "param":
            return
        arguments = arguments or {}
        response = self.call(api, arguments, headers)
        ignored = {int(s) for s in re.findall(r"\d+", param_text(arguments.get("ignore", "")))}
        failed = response.status >= 400 and response.status not in ignored
        if response.head and response.status == 404:
            failed = False
        if catch is None:
            if failed:
                raise Failure(f"{api} answered {response.status}: {short(self.reason(response))}")
            if response.status < 400 and response.headers.get("x-elastic-product") != "Elasticsearch":
                self.no_header = True
                if self.options.strict_header:
                    raise Failure("no X-Elastic-Product header")
            found = [m.replace('\\"', '"') for m in re.findall(r'299 \S+ "((?:[^"\\]|\\.)*)"', response.headers.get("warning", ""))]
            for warning in expected:
                if warning not in found:
                    raise Failure(f"{api} did not warn: {short(warning)}")
            for pattern in patterns:
                if not any(re.fullmatch(pattern, w) for w in found):
                    raise Failure(f"{api} gave no warning matching: {short(pattern)}")
            return
        if response.status < 400:
            raise Failure(f"{api} succeeded, but should have failed ({short(catch)})")
        if catch in CATCHES:
            if response.status not in CATCHES[catch]:
                raise Failure(f"{api} answered {response.status}, not {catch}: {short(self.reason(response))}")
        elif len(catch) > 2 and catch.startswith("/") and catch.endswith("/"):
            text = response.text
            if response.is_parsed and isinstance(response.parsed, dict) and isinstance(response.parsed.get("error"), dict):
                text = java_text(response.parsed["error"])
            try:
                pattern = re.compile(catch[1:-1])
            except re.error:
                pattern = java_regex(catch[1:-1])
            if not pattern.search(text):
                raise Failure(f"{api} failed with another message: {short(self.reason(response))}")
        elif catch != "request":
            raise Unsupported(f"catch [{catch}]")

    @staticmethod
    def reason(response):
        if response.unrouted:
            return "no such route"
        error = response.parsed.get("error") if isinstance(response.parsed, dict) else None
        if isinstance(error, dict):
            return f"{error.get('type')}: {error.get('reason')}"
        return error or response.text or "(empty)"

    def actual(self, field):
        field = to_text(field) if field is not None else ""
        if field.startswith("$") and is_stashed(field):
            return stash_value(field, self.stash)
        if self.last is None:
            raise Failure("no response to look at")
        return self.last.value(field, self.stash)

    def step(self, step):
        (kind, detail), = step.items() if len(step) == 1 else [next(iter(step.items()))]
        if kind in ("skip", "requires"):
            return
        if kind == "do":
            return self.do(detail)
        if kind in ("is_true", "is_false", "exists", "not_exists"):
            value = self.actual(detail)
            empty = value is None or to_text(value).lower() in ("", "false", "0")
            if kind == "is_true" and empty:
                raise Failure(f"[{detail}] should be true, was {short(value)}")
            if kind == "is_false" and not empty:
                raise Failure(f"[{detail}] should be false or missing, was {short(value)}")
            if kind == "exists" and value is None:
                raise Failure(f"[{detail}] is missing")
            if kind == "not_exists" and value is not None:
                raise Failure(f"[{detail}] should be missing, was {short(value)}")
            return
        if kind == "set":
            for field, name in detail.items():
                self.stash[name] = self.actual(field)
            return
        if kind == "transform_and_set":
            for name, expression in detail.items():
                parts = re.fullmatch(r"#base64EncodeCredentials\((.*?),(.*?)\)", expression)
                if not parts:
                    raise Unsupported(f"transform [{expression}]")
                values = [to_text(self.actual(p.strip())) for p in parts.groups()]
                self.stash[name] = base64.b64encode(":".join(values).encode()).decode()
            return
        for field, expected in detail.items():
            field = to_text(field) if field is not None else ""
            actual, expected = self.actual(field), fill(expected, self.stash)
            if kind == "match":
                check_match(field, actual, expected)
            elif kind == "length":
                if not isinstance(actual, (str, list, dict)):
                    raise Failure(f"[{field}] has no length, was {short(actual)}")
                if len(actual) != int(expected):
                    raise Failure(f"[{field}] should have length {expected}, had {len(actual)}")
            elif kind in ("gt", "gte", "lt", "lte"):
                compare(kind, field, actual, expected)
            elif kind == "close_to":
                if not is_number(actual) or abs(actual - expected["value"]) > expected["error"]:
                    raise Failure(f"[{field}] should be close to {expected['value']}, was {short(actual)}")
            elif kind == "contains":
                if isinstance(expected, dict) and isinstance(actual, list):
                    held = any(isinstance(a, dict) and all(k in a and same(a[k], v) for k, v in expected.items()) for a in actual)
                elif isinstance(expected, str) and isinstance(actual, str):
                    held = expected in actual
                else:
                    held = False
                if not held:
                    raise Failure(f"[{field}] should contain {short(expected)}, was {short(actual)}")
            elif kind == "matches_in_any_order":
                left = list(actual) if isinstance(actual, list) else [actual]
                for wanted in expected if isinstance(expected, list) else [expected]:
                    at = next((i for i, a in enumerate(left) if same(a, wanted)), None)
                    if at is None:
                        raise Failure(f"[{field}] should contain {short(wanted)}, was {short(actual)}")
                    left.pop(at)
                if left:
                    raise Failure(f"[{field}] also contains {short(left)}")
            elif kind == "is_after":
                if not isinstance(actual, str) or actual <= to_text(expected):
                    raise Failure(f"[{field}] should be after {short(expected)}, was {short(actual)}")
            else:
                raise Unsupported(f"step [{kind}]")

    def indexes(self):
        """The names of the indexes that somebody made."""
        rows = self.server.request("GET", "/_cat/indices?format=json").parsed
        return sorted(row["index"] for row in rows or [] if not row["index"].startswith("."))

    def wipe(self):
        """An empty server for the next test. Only what the last test may
        have touched is looked at, besides indexes."""
        ask, used = self.server.request, " ".join(self.apis)
        if self.options.plain_wipe:
            ask("DELETE", "/_data_stream/*?expand_wildcards=all")
            for row in ask("GET", "/_cat/indices?format=json&expand_wildcards=all").parsed or []:
                ask("DELETE", "/" + urllib.parse.quote(row["index"], safe=""))
        else:
            if "snapshot" in used or "searchable" in used:
                for name in ask("GET", "/_snapshot/_all").parsed or {}:
                    for snapshot in (ask("GET", f"/_snapshot/{name}/_all").parsed or {}).get("snapshots", []):
                        ask("DELETE", f"/_snapshot/{name}/{snapshot['snapshot']}")
                    ask("DELETE", f"/_snapshot/{name}")
            ask("DELETE", "/_data_stream/*?expand_wildcards=all")
            ask("DELETE", "/*,-.ds-ilm-history-*?expand_wildcards=open,closed,hidden")
        if "template" in used or "data_stream" in used or "indices.create" not in used:
            for kind, key in (("_index_template", "index_templates"), ("_component_template", "component_templates")):
                for row in (ask("GET", f"/{kind}").parsed or {}).get(key, []):
                    inner = row.get("index_template") or row.get("component_template") or {}
                    if not (inner.get("_meta") or {}).get("managed") and not row["name"].startswith("."):
                        ask("DELETE", f"/{kind}/{urllib.parse.quote(row['name'], safe='')}")
            for name in ask("GET", "/_template").parsed or {}:
                if not name.startswith("."):
                    ask("DELETE", "/_template/" + urllib.parse.quote(name, safe=""))
        if "put_settings" in used or not used:
            persistent = {"*": None}
            if self.options.plain_wipe:
                # As the test clusters of Elasticsearch are started.
                persistent["action.destructive_requires_name"] = False
            reset = json.dumps({"persistent": persistent, "transient": {"*": None}})
            ask("PUT", "/_cluster/settings", reset, {"Content-Type": "application/json"})
        if "synonym" in used:
            for row in (ask("GET", "/_synonyms?size=1000").parsed or {}).get("results", []):
                ask("DELETE", f"/_synonyms/{row['synonyms_set']}")
        if "desired_nodes" in used:
            ask("DELETE", "/_internal/desired_nodes")

    def test(self, test):
        name, setup, teardown, steps = test
        self.reset()
        started = time.time()
        out = {"id": name, "status": "pass"}
        try:
            reason = self.skip_reason(setup) or self.skip_reason(teardown) or self.skip_reason(steps)
            if reason:
                return {"id": name, "status": "skip", "why": reason}
            where, number = "setup", 0
            try:
                for number, step in enumerate(setup):
                    self.step(step)
                where, self.stash, self.last = "test", {}, None
                self.stash["_project_id_prefix_"] = ""
                for number, step in enumerate(steps):
                    self.step(step)
            except (Failure, Unsupported) as e:
                out.update(status="fail" if isinstance(e, Failure) else "unsupported", why=str(e), where=where, step=number)
                out["kind"] = next(iter((setup if where == "setup" else steps)[number]))
                out["api"] = self.apis[-1] if self.apis else None
                out["trace"] = self.trace
            for step in teardown:
                try:
                    self.step(step)
                except (Failure, Unsupported) as e:
                    if out["status"] == "pass":
                        out.update(status="fail", why=str(e), where="teardown", api=self.apis[-1] if self.apis else None)
        except Failure as e:
            out.update(status="fail", why=str(e), where="runner")
        except Exception as e:  # a bug here must not pass for a result
            out.update(status="error", why=f"{type(e).__name__}: {e}")
        try:
            self.wipe()
        except Failure as e:
            out["wipe"] = str(e)
        # [api, status] per request; status 0 where no route was reached.
        out.update(apis=sorted(set(self.apis)), calls=self.calls, seconds=round(time.time() - started, 3))
        if self.hollow and out["status"] == "pass":
            out["hollow"] = sorted(set(self.hollow))
        if self.no_header:
            out["no_header"] = True
        if self.assumed:
            out["assumed"] = sorted(set(self.assumed))
        return out


# --- Sharing out the work --------------------------------------------------

def worker(url, specs, options, queue, results):
    try:
        work(url, specs, options, queue, results)
    except Exception as e:  # A worker that dies unheard leaves the others' results waiting for ever.
        results.put(("dead", f"{url}: {type(e).__name__}: {e}"))


def work(url, specs, options, queue, results):
    run = Run(Server(url, options.timeout), specs, options)
    run.reset()
    try:
        if not options.wipe_first and (names := run.indexes()):
            raise Failure(f"has indexes, which would be deleted (--wipe-first allows it): {', '.join(names[:5])}")
        run.wipe()
    except Failure as e:
        results.put(("dead", f"{url}: {e}"))
        return
    while True:
        batch = queue.get()
        if batch is None:
            results.put(("done", url))
            return
        for test in batch:
            results.put(("result", run.test(test)))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("suite")
    parser.add_argument("--server", action="append", required=True, help="http://127.0.0.1:PORT; repeat for more copies")
    parser.add_argument("--only", action="append", default=[], help="run tests whose id contains this")
    parser.add_argument("--ids", help="run only the tests listed in this file, one id per line")
    parser.add_argument("--out", help="write every result to this JSON file")
    parser.add_argument("--ignore-prerequisites", action="store_true")
    parser.add_argument("--strict-header", action="store_true")
    parser.add_argument("--wipe-first", action="store_true", help="delete the indexes that a server has at the start")
    parser.add_argument("--plain-wipe", action="store_true", help="clean up index by index, for servers that take no DELETE /*")
    parser.add_argument("--assume", default="", help="APIs to answer with an empty success if the server has no route")
    parser.add_argument("--timeout", type=float, default=30)
    options = parser.parse_args()
    options.assume = set(filter(None, options.assume.split(",")))

    (tests, unreadable), specs = load_suite(options.suite), load_specs(options.suite)
    if unreadable:
        print(f"{len(unreadable)} files need Elasticsearch's build to fill them in, left out: {', '.join(unreadable)}")
    if options.only:
        tests = [t for t in tests if any(o in t[0] for o in options.only)]
    if options.ids:
        with open(options.ids) as f:
            wanted = {line.rstrip("\n") for line in f}
        tests = [t for t in tests if t[0] in wanted]
    print(f"{len(tests)} tests on {len(options.server)} server(s)", flush=True)

    queue, results = multiprocessing.Queue(), multiprocessing.Queue()
    # Whole files stay together, large ones first, so no server is left with
    # a long file at the end.
    files = collections.defaultdict(list)
    for test in tests:
        files[test[0].split("::")[0]].append(test)
    for batch in sorted(files.values(), key=len, reverse=True):
        for start in range(0, len(batch), 25):
            queue.put(batch[start:start + 25])
    for _ in options.server:
        queue.put(None)
    workers = [multiprocessing.Process(target=worker, args=(url, specs, options, queue, results)) for url in options.server]
    started = time.time()
    for process in workers:
        process.start()
    found, running = [], len(workers)
    while running:
        kind, value = results.get()
        if kind == "result":
            found.append(value)
            if len(found) % 500 == 0:
                print(f"  {len(found)} done, {time.time() - started:.0f}s", flush=True)
        else:
            running -= 1
            if kind == "dead":
                print(f"  lost a server: {value}", flush=True)
    for process in workers:
        process.join()

    found.sort(key=lambda r: r["id"])
    if options.out:
        with open(options.out, "w") as f:
            json.dump(found, f, indent=1, ensure_ascii=False)
    count = collections.Counter(r["status"] for r in found)
    print(f"{time.time() - started:.0f}s: " + ", ".join(f"{n} {status}" for status, n in count.most_common()))
    hollow = sum(1 for r in found if r.get("hollow"))
    if hollow:
        print(f"{hollow} of the passes are hollow (a step reached no route)")


if __name__ == "__main__":
    main()
