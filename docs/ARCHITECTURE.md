# RuskDB architecture

Status: the single-node engine is implemented and tested (storage, manifest,
splits with hotcache, group-commit ingest, compaction, search, replacing,
deleting and updating documents, text analysis, REST API). Vector search, the
write-ahead log and distribution are designed below but not built.
[ROADMAP.md](ROADMAP.md) tracks which is which, [PRIOR_ART.md](PRIOR_ART.md)
explains where the design came from, and [BENCHMARKS.md](BENCHMARKS.md) has
measurements.

## What it is

A search engine with an Elasticsearch-compatible REST API whose only durable
state lives in an object store (Cloudflare R2, S3, or any S3-compatible
bucket). Nodes are stateless: local disk and memory are caches, never the
source of truth. Written in Rust, shipped as one binary.

## Where the advantage over Elasticsearch comes from

| Elasticsearch | RuskDB | Effect |
|---|---|---|
| Data on node-local disks, replicated 2-3x by the cluster | Data in the bucket, replicated by the object store | No replica indexing cost, no shard relocation, storage several times cheaper |
| Compute and storage scale together | Indexers and searchers scale separately, down to zero | Pay for query compute only while querying |
| JVM, GC pauses, heap sizing | Rust, no GC | Lower and steadier tail latency, less memory per node |
| Lucene | Tantivy | Faster on most query shapes in public benchmarks |
| Every shard is searched unless routed | Split metadata (time range, tags) prunes before any I/O | Queries touch a small fraction of the data |
| Cluster state, master election, shard allocation | A manifest file in the bucket | Far less to operate and far fewer failure modes |

Where it will be worse, by design, and what we do about it:

- **Cold queries.** A first read from object storage costs tens of milliseconds
  per request. Mitigation: one-request split open (hotcache), a memory and
  NVMe block cache, request coalescing, and routing a split to the same
  searcher each time.
- **Freshness.** Elasticsearch refreshes in about 1 second from local disk.
  Our floor is one object-store PUT plus an indexing interval. Target: durable
  ack under 200 ms, searchable within 1-2 seconds.
- **Frequent updates and deletes.** Immutable files in a bucket suit
  append-heavy data. Replacing or deleting a document by `_id` marks the old
  copy in a small file of its own, and never becomes as cheap as appending.

"Much better" is a claim to earn with benchmarks, so the benchmark harness is
part of milestone 1, not an afterthought.

## Core concepts

- **Index**: a named collection with a mapping (field names and types).
- **Split**: one immutable, self-contained piece of an index, stored as a
  single object. Roughly what a Lucene segment is, but sized and laid out for
  range reads over HTTP. Target size after compaction: 1-5 GB.
- **Manifest**: the list of live splits for an index, plus the mapping and
  per-split metadata (doc count, time range, size). The manifest is the
  database; a split not in the manifest does not exist.
- **WAL object**: a raw batch of ingested documents, written to the bucket
  before the request is acknowledged.

## Bucket layout

```
<prefix>/indexes/<index>/manifest/00000000000000000042.json   # one file per version
<prefix>/indexes/<index>/wal/<epoch>-<seq>.wal                # raw batches, deleted once indexed
<prefix>/indexes/<index>/splits/<ulid>.split                  # immutable index data
<prefix>/indexes/<index>/deletes/<ulid>.del                   # which documents of one split were replaced or deleted
<prefix>/system/registry/00000000000000000007.json            # what belongs to no single index, one file per version
<prefix>/system/synonyms/<ulid>.json                          # the rules of a set of synonyms, one file per version
<prefix>/system/keys/<id>.json                                # API keys
<prefix>/system/tasks/{running,done,ended}/...                # tasks nobody waits for, and their results
<prefix>/system/tasks/{cancel,speed}/...                      # what is asked of tasks that another node runs
```

## Components

```mermaid
flowchart LR
  C[Clients / ES SDKs] --> API[REST API]
  API -->|_bulk, _doc| ING[Indexer]
  API -->|_search| SRCH[Searcher]
  ING -->|1. PUT WAL object, ack| OBJ[(R2 / S3 bucket)]
  ING -->|2. build split, PUT| OBJ
  ING -->|3. publish manifest version| OBJ
  CMP[Compactor] -->|merge small splits| OBJ
  SRCH -->|read manifest| OBJ
  SRCH --> CACHE[Memory + NVMe block cache]
  CACHE -->|range GET on miss| OBJ
```

All four roles (API, indexer, searcher, compactor) live in the same binary and
are switched on by flags. A laptop runs all of them in one process; production
runs them as separate pools.

### Storage layer

A thin wrapper over the `object_store` crate: S3, R2, and local filesystem
behind one interface. It adds what search needs on top:

- Range reads aligned to fixed blocks (default 1 MiB), so cache keys are stable.
- Coalescing: adjacent missing blocks become one GET, and a block that is
  already being fetched is waited for instead of fetched again.
- Two tiers. Whole splits are copied to a size-bounded directory on local
  disk and memory-mapped, so reading one is a memory access with no lookup
  and no copy, and the operating system decides which pages stay in memory.
  The newest splits that fit are kept there; a split built on the node is
  kept as it is uploaded, and a restart reuses the files it finds. Anything
  else is read from the bucket through an in-memory block cache.
- Request accounting per query, because on R2 and S3 the request count is the
  bill and the latency.

### Metastore

No external database. Each manifest version is a new object written with
put-if-absent (`If-None-Match: *`, supported by S3 and R2). Two writers racing
for version 43 cannot both win; the loser re-reads and retries. A reader that
holds version N checks for N+1 with a single GET and only lists the prefix
on a cold start, because LIST is billed at 12 times a GET on R2.

Every creation of an index has an id of its own, kept in its manifests.
Deleting an index publishes a last version that says so, then removes the
objects; creating it again continues the version numbers under a new id. A
writer, a merge or a cache that still holds the deleted index can therefore
neither publish into the new one nor answer for it. Objects a crash left
behind are removed when the index is created again, or by a sweep that runs
after start and every hour. The version that records the last deletion stays
for good, and the next index of the name counts on from it; it costs one small
read whenever the indexes are listed. (What this does not cover is a node that
stands still for more than five minutes just before it writes a manifest, while
the index is deleted, created and deleted again. It can then write a version
that was removed, and has to be restarted.) Files in the manifest folder that
are not named like a version are ignored. The sweep leaves the folder of a live index
alone: if the node stops in the seconds in which a deleted and recreated
index is being cleared, what is left takes up space until the index is
deleted again. A deletion, once begun, does not depend on the
client waiting for it, and works on an index whose manifest is damaged; such an
index is listed with health `red` and does not keep the others from working.

Not built yet: garbage collection of old versions (which needs care, see the
fencing hazard in [PRIOR_ART.md](PRIOR_ART.md)), a checkpoint-plus-delta
layout for large manifests, and a single committer per index.

### Registry

What belongs to the whole cluster (aliases, templates, cluster settings) is one
more versioned object, changed the way a manifest is: read the newest version,
put the next one if nobody else has. So a change is atomic even if it concerns
several indexes, and changes made through different nodes at the same time all
take effect, one after the other. It is divided into named sections, each with
a type of its own (`ruskdb_metastore::Section`); a version of RuskDB keeps the
sections it does not know. Nodes hold the parsed registry in memory. The node a
change was made through sees it at once; others ask for the next version every
`--refresh-interval-ms` (2 seconds by default) and act on what they know until
then. A decision that depends on the registry, such as whether a name is taken,
is made against the version it is committed on. Versions that have been
superseded for five minutes are removed by the hourly sweep. The object is
limited to 16 MiB, because every node reads all of it after a change: what is
larger should be an object of its own that a section refers to. The rules of
sets of synonyms are: the registry has the name, the version, the number of
rules and the size of each set, and the id of the object that has the rules.

`PUT /_cluster/settings` takes three kinds of settings. `action.*` for
automatic creation and for deleting by pattern do what they say, and so do
`search.aggs.*` for which scripts a `scripted_metric` may have and
`synonyms.max_synonym_rules`. Those about moving shards, electing a master,
recovery, log levels and memory limits (`indices.breaker.*`,
`cluster.max_shards_per_node`) are kept and returned for clients that set them,
**and have no effect**. All others are refused. Voting exclusions are likewise
only remembered, `_cluster/reroute` declines every command, and
`_cluster/allocation/explain` says where the one shard of an index is: on any
node that is asked. `_internal/desired_balance` says the same of all of them.
Nothing there is ever computed, moved or forecast, so its counts and times are
zero, the disk usage it forecasts is what is used now, and the weight that
Elasticsearch's balancer gives to a node is left out.

`_internal/desired_nodes` keeps, in the registry, which nodes an orchestrator
wants the cluster to have. That changes nothing about what nodes do. Nodes do
not know each other, so each that finds its `--node-name` in a new version
notes there that it is running: once, at its next `--refresh-interval-ms`, and
again when it has been restarted. One that cannot write there warns, and tries
again after ten minutes. `_cluster/state` shows these notes as the `status` of
a node, 1 or 0. A 1 means that the node has been seen since that version was
put: one that has stopped keeps it until the next version. A plan takes at most
1 MiB. `_internal/prevalidate_node_removal` finds the node that answers and
those that have noted that they are there, and says of each that it can be
taken away: what has been acknowledged is in the bucket.

`_health_report` is about the bucket and the node that answers. An index whose
manifest cannot be read makes it red, and so does a node with less than 512 MiB
of disk left; below 5 GiB it is yellow.

One indexer owns an index (later: a shard of an index) at a time. Ownership is
an epoch number stored in the manifest; a stale indexer's publish fails the
put-if-absent check, so a paused or partitioned node cannot corrupt anything.

### Names, aliases and templates

A request names indexes by an expression: names, patterns, `-` to leave some
out, aliases, dates (`<logs-{now/d}>`). It is resolved once per request into
the indexes it means and the filters that aliases put on them; the rest of the
code only sees those. One plain name that is no alias is taken as it is, at the
price of one lookup in memory. Patterns go over a listing of the bucket that is
at most five seconds old; the node that creates or deletes an index lists
again.

An alias belongs to an index with a certain id, so it is gone with the index
even if removing it from the registry fails, and does not come back with a new
index of the same name. An alias and an index cannot be created under one name
through the same node. Through two nodes at the same moment they can; then the
alias wins wherever both would do, and the index can still be deleted.

Templates are merged when an index is created, whether by request or by the
first write to it, and leave no trace afterwards. What a composed template
amounts to is checked when it is stored.

The files of an index are in a folder of its name. Names may be in any script;
all but `a-z`, digits, `-`, `_` and `.` is written as `=` and two hexadecimal
digits, so that no two names share a folder, not even where the file system
takes no notice of case. So is a dot at the start. Names that begin with one
are like others, except that patterns with a dot find them when they are
hidden, and that whoever creates such an index is warned: Elasticsearch
means to keep these names for itself. Warnings are `Warning` headers. They tell
of what the API has deprecated, never of something that was left out.

`_rollover` creates the next index first and then moves the alias, as one
change of the registry that is only made if the alias still stands for the old
index. Of several nodes that do it at once, one succeeds. A node that stops
between the two steps leaves an index nobody uses; the next attempt says that
the name is taken. Unless the request or a template says what the alias is to be
for the new index, it keeps its filter and routing. (Elasticsearch drops them,
which lets a filtered alias show everything from then on.)

A data stream is an entry in the registry: its indexes in order, of which the
last one takes new documents, and the highest number one of them has had. A
name of a stream is resolved like an alias, into its indexes; aliases of a
stream belong to the stream and so need no change when it goes on. To give a
stream an alias again leaves the filter that it has there, and of the streams of
an alias only the last that was given `is_write_index` is written to. The first
document for a name that a template with `data_stream` matches creates the
stream, even if it is then refused: only `create` may write to one. An index is
created before it joins a stream and deleted after it has left, so that a
stream never refers to an index that does not exist. A node that stops in
between leaves a hidden index that belongs to nothing
(`.ds-<stream>-<date>-<number>`); the next one takes the next number that is
free. Of several nodes that roll a stream over at once, one succeeds and the
others delete the index they made; those that only wanted to write then write
to the new one. Another node may add documents to the previous index until it
asks for the registry again (`--refresh-interval-ms`), which is harmless: they
are part of the stream all the same. Indexes of a stream take one `@timestamp`
per document, and use it to leave out segments a search for a time cannot find
anything in.

The entry also holds settings and mappings the stream has itself
(`_data_stream/{name}/_settings`, `_mappings`), which its next indexes get over
what the template says. A refresh interval is also given to the indexes it has,
and a number of replicas to the last one, after the entry has been changed, so
that an index created meanwhile has them too. An index that does not let its
settings be changed is reported, and the others are changed all the same.

A stream can have a second row of indexes, its failure store
(`.fs-<stream>-<date>-<number>`), which `<stream>::failures` names. A document
that a pipeline or the mapping refuses is written there, with the reason, and
the answer says so instead of an error. Nothing is looked up for this until a
document has been refused, so that those that are taken cost what they did
before. Whether there is a store is decided by what the stream says itself
(`_options`, at first from its template) and otherwise by the setting
`data_streams.failure_store.enabled` of the cluster. As a document that is kept
is answered like one that was written, only what is wrong with the document
itself is kept: the mapping or a pipeline refuses it, or somebody has set a
block on writes, as in Elasticsearch. All else goes back to whoever has sent
it: conflicts of versions, a full disk, faults of the bucket, limits that the
documents of a request reach only together, and what the request is to blame
for, such as a missing or forbidden routing or a name that must be an alias.
`fate_of` decides about all of these in one place. Nor is anything kept that
names an index of the stream instead of the stream, as such a request changes a
document that it knows. What `_reindex` copies into a stream is treated the same
and counts as created. A document that cannot be kept either, such as one that
is no JSON, is answered with the error it was refused for, and the other one as
`suppressed`.

A data stream can have a lifecycle (`_data_stream/{name}/_lifecycle`, at first
from its template): its indexes are deleted when all in them is older than
`data_retention`. A failure store has one unless it is turned off, with 30 days.
Settings of the cluster say for how long documents are kept if a stream has a
lifecycle that does not say it, and at most
(`data_streams.lifecycle.retention.default`, `.max` and `.failures_default`).
They do not give a lifecycle to a stream without one, and are not for streams
whose names begin with a dot.
The last index of a stream that has a lifecycle is followed by the next when it
is too old, by how long documents are kept, or has 200 million documents or
50 GB. Every node sees to all that every five minutes, unless it was started
with `--no-lifecycles`. As this deletes data without being asked, these rules
hold:

- Only an index that the registry has in the row of a stream with a lifecycle is
  deleted, never the last one of the row, which takes the next document. A
  stream that has not been given a lifecycle, like all those from before there
  were any, keeps its documents for ever.
- Its age counts from its rollover, which is recorded in the registry by the
  clock of the bucket: the time the bucket gives to the empty object `clock`
  when that is written. If an index has no such record, the time of its last
  change is noted, and only the next pass may act on it. If the index says
  itself from when on its age counts (`index.lifecycle.origination_date`), that
  is taken instead, be it earlier or later. Other nodes may notice an earlier
  one up to an hour late.
- What is to be deleted is announced in the log one pass before, with its age,
  the retention and who has set that. So whoever has shortened a retention by
  mistake has five minutes at least to take it back. A node only deletes what it
  has announced itself in the pass directly before.
- A time in the future is never old. If the clock of the bucket has not gone on
  like that of the process since the last pass, the pass is left out; so is the
  first one of a node, and any while the clock of the node differs from that of
  the bucket by more than a minute.
- The index is taken out of the stream in one conditional change of the
  registry, by what the stream and the settings of the cluster say at that
  moment. The same change notes its name, its uuid and the time, so whoever
  stops after it leaves the rest to the others.
- It is deleted after waiting for as long as replaced splits stay in the bucket
  (five minutes, and what a node may know the registry late by), so five to ten
  minutes after it has left its stream. Until then it is a hidden index of its
  own that takes no documents. Whoever began to read it through its stream is
  done by then or has pinned it, so short scrolls need no pin for this. If nodes
  keep replaced splits for different times the shortest counts, here as there.
- The deletion is conditional on that note and the uuid. Putting the index into
  a stream again takes the note back, and so does deleting it by hand. To delete
  it, a node first seals the note, after which that is refused, and looks for
  pins then. Whoever opens a scroll or a point in time on such an index by its
  own name pins it at once and looks for the seal after. So one of the two sees
  the other. Every deletion is logged with the index, its age and the retention.
- An index that somebody has blocked, in whatever way, or closed stays, with a
  warning in the log and in `_health_report`. Elasticsearch deletes some of them.
  This is looked at once more in the very change that deletes the index. Nothing
  can be cloned, shrunk or split that is not blocked for writes, so what is
  being copied that way stays as well.
- An index with a pin stays in its stream: a scroll or a point in time that
  lasts for more than some minutes, an operation by query, or a snapshot, which
  pins what it copies.
- An index that names a policy (`index.lifecycle.name`) is left alone, unless it
  does not prefer that (`index.lifecycle.prefer_ilm`): there are no such policies
  here, but whoever named one did not ask for this. An index of time series stays
  until its time is over.

`_lifecycle/explain` says how old an index is by what is counted here: for one
that was put into its stream, `generation_time` is the time since its last
change, not since its creation as in Elasticsearch.

`downsampling` is kept for streams that are not time series, for which it means
nothing, and refused for those that are. `frozen_after` changes nothing: old
documents are in the bucket like all others.

`_clone`, `_shrink` and `_split` all make a copy, since the number of shards is
only a setting here. The bucket copies the files, which get new names, so
the copy has nothing in common with the original. It appears complete or not at
all: the name is first recorded as that of a deleted index, which has the sweep
clear up if the node stops halfway, and the manifest is written last. An index
whose files take more than 200 seconds to copy cannot be copied yet.

### Snapshots

A snapshot is a copy of the files of indexes as they were at one moment, in a
repository: a folder (`fs`) or a bucket (`s3`) that is not the cluster's. Files
never change, so one that the repository already has is not copied again.

```
<repository>/system/registry/<version>.json   # the catalogue: one line per snapshot, one file per version
<repository>/snapshots/<S>.json               # what is in a snapshot, with streams, aliases and cluster state
<repository>/indexes/<index uuid>/<S>.json    # the manifest of an index, and where each of its files is
<repository>/indexes/synonyms/<S>.json        # the same for the sets of synonyms
<repository>/files/<S>/<ulid>                 # splits, lists of deleted documents and rules of synonyms that S has copied
<repository>/plans/<S>.json, alive/<S>        # while S is being made
```

`S` is the id of one attempt to make a snapshot, and only that attempt ever
writes a key with it. **A snapshot is what the catalogue has a line `complete`
for, and nothing else.** The catalogue is changed like the registry, by putting
the next version if nobody else has. So a crash at any moment leaves either all
of a snapshot or something that is seen to be nothing.

- **Making one.** A line `running` takes the name. The current manifest of each
  index is read and pinned, so merges and lifecycles leave alone what it refers
  to, and the index cannot be deleted while it is copied. That is asked before
  anything is changed, such as the stream that the index is in. Whoever has gone
  further than that sees it through: the index is gone, and its files stay until
  the pins are. An index that somebody has deleted before the pin was there is
  left out, of its stream as well, and whoever deletes one looks for pins again
  before any file goes. Files that an earlier snapshot has are
  referred to where they are, once a listing has shown that they are there and
  as long as they should be; only snapshots that were complete when the line was
  added count for that. The others are copied, by the store itself within one
  bucket and else through the node, in parts. Then come the lists and the
  record, and with the last step the line becomes `complete`, if it is still
  there. In a folder every file is flushed to the disk, and the folder that
  names it, before the next step relies on it.
- **Signs of life.** Whoever makes a snapshot writes `alive/<S>` every 30
  seconds. After ten minutes without that, by the clock of the store, any node
  that begins or deletes a snapshot calls it failed and removes its files. If it
  comes back after all, its last step fails. Its pins would keep indexes from
  being deleted for some minutes more, so whoever is refused that asks all
  repositories whether the snapshot is still being made, and removes the pins if
  each has answered and none knows of it. A snapshot that has a record keeps its
  files when it is given up, and is listed as `FAILED` until somebody deletes it:
  it may have been complete before somebody put an older catalogue back, and
  others may refer to its files.
- **Deleting one.** The line becomes `removed` and notes which snapshots are
  running at that moment, as they may refer to its files. Once these have ended, a
  file goes if no list of a snapshot that is complete, or that still waits like
  this, has it. The lists are read between two looks at the catalogue, and again
  if anything that is needed has gone in between: whoever deletes that could have
  relied on lists that were on their way out. Only lists of the same indexes
  are read.
- **What is damaged.** A snapshot whose record or lists cannot be read, or are
  gone, can be deleted like any other. As long as it is there, what it could need
  stays: files of the same index, or all if it is the record. The next snapshot
  goes by the newest list that can be read, and copies again what it does not
  find there.
- **What the catalogue does not know.** A snapshot may have a record, which is
  written last of all, and yet no line: somebody has put an older catalogue
  back, or a node was given up, went on, and was killed before its last step. It
  can be whole, so neither its files nor those it refers to are ever deleted, and
  the log names it. Whoever knows that it is of no use can remove
  `snapshots/<S>.json`, and `_cleanup` takes the rest.
- **Sets of synonyms** go with the state of the cluster, as Elasticsearch has
  them in the state of a feature: `feature_states` takes `synonyms` and `none`. A
  snapshot has the newest rules of each set and not those that an index searched
  with, since an index that is restored uses the sets of the cluster it is in.
  Nothing pins them, so if one changes while it is being copied they are read
  again.
- **`_cleanup`** removes what belongs to no snapshot. It lists the files first and
  reads the catalogue after, and leaves alone whoever is still at work. Only
  objects are touched whose whole key is one that a snapshot could have written,
  with an id in each place where one belongs, and that are older than the ten
  minutes after which an attempt is given up. Without a catalogue it refuses.
  Files that a killed node has left half written in a folder go, too. A bucket
  does not show parts of uploads that were never completed: it needs a rule of
  its own that removes them after some days.
- **What is copied is what was written.** Lists of deleted documents and of
  versions, and rules of synonyms, are small: each is read as a whole and has to
  make sense before it is written. Splits have a CRC-32 in the manifest.
  Whatever passes through the node is compared with it. What the store copies by
  itself is not looked at then, but when it is restored. Splits from before the
  checksum was recorded are only known by their size.

Unlike with the cluster's registry, somebody may empty a repository, or put
another in its place. So a node never goes by the version of the catalogue that
it remembers without a look at which versions there are. The first version of a
catalogue is 1, and the second has the time of the first as its number, so that
a node which stood still while somebody began anew cannot write over a version
of the new catalogue, nor take it for an old one and remove it. Nodes from before
that was so take 2 for the second one. As long as one of them is running, no
repository should be used for the first time: a snapshot that it makes could get
lost. Repositories with a snapshot in them are not concerned. A repository that
is registered anew is another one to every node, even with the same settings.

Each repository has a place of its own. One within another, around it, or in the
place of a cluster's data is refused when it is registered and once more before
a node first writes to it, whether or not this cluster knows of the other. Two
names for one place are fine. Beside the data of a cluster in a bucket there is
room for a repository, not in a folder. Repositories within each other that an
older version has allowed can still be used, as none touches the keys of
another, but not registered again. Of what is below a new place only 1,000 files
or objects are looked at, in a folder the nearest ones, so an operator should not
rely on that alone.

A store has to refuse to create a key twice, or two nodes could overwrite each
other's catalogue. This is tried when a repository is made, and once more by
every node before it first writes to one; a store that does not is refused.

Where repositories may be is up to the operator: only below the folders given
with `--snapshot-folder` and in the buckets, or below the prefixes, given with
`--snapshot-bucket`. Otherwise an admin key could have a node send all data to
any place it can write to. That holds for prefixes of the cluster's own bucket,
too. Locations with `..` or links in them are refused, and links that somebody
puts into a repository later, or in its place, are not followed. If the folder
of a repository is gone it is made again, but the folder that the operator has
named has to be there. So on a disk that may not be mounted that should be a
folder of the disk, and not the one it is mounted at. Credentials are those the
node was started with; settings that would carry some are refused without
repeating their values. All routes take the admin role, reading included, since a
repository tells names of buckets, folders and indexes of the past. Where
repositories turn up elsewhere (`_nodes/stats`, `_health_report`, `_tasks`), other
keys are not told their names, and tasks that make snapshots cannot be cancelled
with them.

A repository in the cluster's own bucket helps against mistakes, not against
the loss of the bucket. The node says so in its log when it opens one.

Repositories of the type `s3` have not been tried with a real bucket yet: they
are tested as far as what is refused, and all that happens in a repository with
folders and with a store in memory.

Left out: `_mount`, as all data is in the bucket anyway; policies that make
snapshots by the clock, which a cron job can do; `_clone`; the states of
features other than `synonyms`: what came of tasks stays where it is;
`_verify_integrity` and `_analyze`. They cannot be restored yet.

### What a node tells about itself

`_stats`, `_segments`, `_recovery`, `_cat`, `_cluster` and `_nodes` answer in
the shape of Elasticsearch with what is true here:

- An index is one shard, and its segments are its splits. There are no
  replicas to assign, since the bucket keeps the copies, so an index is
  `green` whatever `number_of_replicas` says, or `red` if its manifest cannot
  be read.
- A node knows of no other. `_nodes` and `_cat/nodes` are about the node that
  answers, and so are counters: how many documents were written,
  searches run, splits merged or responses taken from the cache. They are kept
  in memory, begin at zero with the node and with every new index, and have to
  be added up over all nodes by whoever wants the total. Sizes and numbers of
  documents come from the manifest and are the same everywhere.
- The load averages in `_stats` are how many writes and searches a node had at
  a time. For the recent ones, what is five minutes ago counts for half.
- What does not exist (translog, shards on the move, messages between nodes)
  is zero where clients expect a number. What is there but not measured is left
  out, or refused by name if somebody asks for just that (`jvm`, `breaker`).
- `_nodes/stats` counts bytes of documents being written, connections, scripts
  compiled, and searches at work and waiting for a turn. Files, time and memory
  of the process come from `/proc`, so other systems than Linux tell less.
- What says something about all indexes together (`_nodes/stats`,
  `_cluster/stats`, `_cat/nodes`) opens no split. It goes by manifests that may
  be thirty times as old as those a search trusts, half a minute that is, so
  that asking every few seconds does not ask the bucket about every index. What
  the node itself has written shows at once.
- The size of mappings in memory is worked out from their fields, not measured.
- Waiting (`_cluster/health?wait_for_...`) waits until it is so or the time is
  up, for at most ten minutes.
- `/_cluster/health` without a key says that the node is up, without looking at
  the bucket. With one it looks at every index.

Settings of the cluster are accepted if they do something here
(`action.auto_create_index`, `action.destructive_requires_name`,
`search.aggs.*metric_scripts`, `search.aggs.rewrite_to_filter_by_filter`,
`search.max_buckets`, `search.default_allow_partial_results`,
`search.default_keep_alive`, `search.max_keep_alive`) or are about moving shards, which changes nothing. `persistent` ones are in the registry.
`transient` ones hold for the node that was asked, until it stops.

Clients of Elasticsearch that insist on talking to it are told so with
`--es-compatible-info`: `/` then gives version 9 and every response carries
`X-Elastic-Product`. It is off by default. `version.compatible_version` is
always there.

### Replacing documents

An index holds one live document per `_id`. A commit that brings an `_id`
already present publishes, in one manifest version, the split with the new
copy and a deletion file for each split that held an old one. So a reader
sees the old document or the new one, never both and never neither.

- **Finding the old copy.** Every split has a Bloom filter over its ids, built
  when first needed and kept in memory; only splits whose filter matches are
  looked up. Loading new ids therefore costs next to nothing extra.
- **Deletion files** hold the numbers of the deleted documents and are written
  anew at each change, under a new name: the split itself stays immutable. The
  manifest names the current one, and searches use the split and the file as a
  pair, which is also what caches are keyed by.
- **Merging** leaves the deleted documents out. A split more than half deleted
  is rewritten on its own. If documents of the inputs are replaced while a
  merge runs, their deletion is carried over to the output. For keywords and
  other fields without recorded lengths the words that remain are counted
  anew, since Tantivy only estimates them: so replacing the same documents over
  and over does not shift their scores, or make the tokens of a `sparse_vector`
  look more frequent than they are. The same is done where a request writes a
  document twice. A split says in its `meta.json` that its counts are right;
  one from before that was noted is counted at its next merge.
- **Automatic ids** are unique by construction and skip the lookup.
- **Recreated indexes.** Documents prepared for an index that was deleted and
  created again meanwhile are prepared anew for the new mapping. If that keeps
  happening, or too many commits are lost in a row, the answer is a 503, which
  clients retry, not a 409, which they do not.
- **Manifest format.** A manifest that names deletion files is marked format 2
  and written so that builds from before they existed cannot read it, instead
  of bringing replaced documents back. Before going back to such a build, run
  `_forcemerge` on every index, which drops deleted documents and with them
  the mark. Merges by such a build leave scores of rarely filled keyword fields
  too high until a newer build next merges replaced documents of the index.
  The formats can otherwise be mixed: an index moves to format 2 with
  the first document replaced. Stop nodes of such a build before starting newer
  ones on the same bucket: they know nothing of index identities either, so
  deleting and recreating an index while both run breaks it.

### Deleting and updating documents

Deleting a document is the commit above without a new copy: a deletion file
for each split that holds one, and a manifest that names them. If nothing
else was written in the same interval, no split is built. If there is nothing
to delete, nothing is written at all, but the node makes sure that it looked
at the latest manifest before it says so. A split whose last document goes is
dropped with it.

An update is a read followed by a replacement, and must not undo what
somebody else did in between:

- What an update leads to depends on the document there is, so nothing can be
  prepared when it arrives. The commit takes everything its batch does with an
  id that is updated (deletions and replacements included), applies it in
  order to the live document, and writes the result as one new copy. A hundred
  updates of one document in one interval cost one document.
- The result is published on the condition that the copy it was made from is
  still the live one, which is a place: split, segment and number. As splits
  never change, the same place means the same content. The condition is
  checked against the very manifest being replaced, so it cannot be outdated.
- If the copy is no longer there, because another node changed the document or
  a merge moved it, only that document is left out of the commit and worked
  out again from what there is now. This is repeated up to 32 times before the
  answer is a 409. Callers do not have to retry, and `retry_on_conflict` has
  no effect.
- Updates are committed apart from the rest of their batch, which is
  acknowledged without waiting for them. Those that arrive while earlier ones
  are worked on gather, and become one commit.
- The new document is merged as text, so that fields an update does not
  mention keep every digit and the order they were written in. An update that
  changes nothing writes nothing (`noop`).

`GET /{index}/_doc/{id}` and `_mget` are searches for ids. By default they
first ask the bucket whether there is a newer manifest, one small request, so
they see every write acknowledged by any node. Searches do not: they see
another node's writes at the next refresh. What one request can have returned
is bounded (10,000 documents and 128 MiB per `_mget`), since naming one
document many times costs next to nothing.

Every document has a version and a sequence number, and a write can be made to
depend on either (`if_seq_no`, `version_type=external`).

Sequence numbers are not a column. A split knows which number each of its
commits began with, and a document its place in one. Queries, sorting and
`docvalue_fields` on `_seq_no` work it out from there, and look at all documents
of the splits that are searched.

An index with `index.disable_sequence_numbers` does not tell them: writes answer
with -2, and queries and conditions on them are refused. They are still
there, since commits and operations by query need them to notice other writers,
so the setting makes nothing smaller here.

### Changing what a query finds

`_delete_by_query`, `_update_by_query` and `_reindex` are one operation: go
through a snapshot of the source page by page, and write each page like any
other write.

- **Reading.** The snapshot is a point in time, so an operation comes to each
  document once and to none that is written meanwhile, its own included. Pages
  follow the order in which documents are stored, and each begins where the
  last one ended, without looking at what is before. If files of the snapshot
  are gone, the operation fails; it never leaves documents out. The snapshot is
  held for two minutes at a time, so only operations that take longer than a
  few minutes need a pin in the bucket.
- **Writing.** Deletions and updates carry the sequence number of the document
  that was found. If another writer was faster, on whatever node, that is a
  version conflict and the document stays as it is. They also carry the uuid of
  the index, so one that was deleted and created again under the same name is
  not touched, even if the node that writes has not heard of it yet.
- **Speed.** A write is answered with a commit of its index, so a page at a
  time would mean a page per commit. The first page is written alone. If all
  goes well, the next come in rounds of 4 pages, each of up to 10,000
  documents or 8 MiB, and two rounds are under way at once. A round is one
  commit, which begins when all of it has arrived instead of waiting for the
  interval. An operation that stops at a conflict still finishes the rounds
  under way. All operations of a node together hold 32 pages at most.
- **Deletions** come in rounds of 10 pages, since every commit writes anew
  which documents of a split are deleted, at 4 bytes each. Deleting most of a
  large split therefore writes several times that list. Merging removes both.
- **Order.** A copy with `sort` is written in that order, one round after the
  other: of documents that end up with the same id, the last one stays.
- **`requests_per_second`** is kept by when pages begin, at the page size that
  was asked for. It can be changed while the operation runs.
- **`slices`** share the work out by places in the snapshot. An index is one
  shard whatever its settings say, but `auto` goes by what they say: as many as
  `number_of_shards` of the source, the least of them if there are several
  sources, and 20 at most. A slice that a client asks for by itself is
  made by a hash of `_id`, as the others may come from later snapshots.
- **Scripts** (`by_query/change.rs`) run on a page before any of it is written,
  on at most half of the cores, and after them the pipelines, if there are any.
- **Limits.** `remote` is refused as a host that is not on the list of allowed
  ones. Writes are visible as soon as they are
  acknowledged, so `refresh` changes nothing.

### Tasks

What takes a while is a task of the node that was asked: the operations above
and `_forcemerge`. It goes on if the client goes away. If nobody is to wait for
it (`wait_for_completion=false`), any node can tell how it is doing:

- The node writes a record to the bucket before it gives out the id, and again
  every 5 seconds. The result replaces it, and is kept for 7 days, or until
  there are 10,000 later ones.
- `_cancel` and `_rethrottle` sent to another node are left in the bucket, where
  the one that runs the task finds them within 5 seconds.
- A node that is told to stop, by SIGTERM or Ctrl-C, ends its tasks first. What
  they have done so far is their result. One that stops without a word leaves
  a record that nobody renews, and after a minute the task counts as failed.
  That minute is measured by the clocks of two nodes. No other node takes a
  task over: whoever sent it has to send it again.
- `_tasks` lists all tasks of the node that answers, and of the others those
  that have a record.

### Split format

One object per split:

```
[ tantivy segment files, concatenated ]
[ files of vectors, if there are any ]
[ files of nested objects, if there are any ]
[ hotcache: the bytes tantivy reads on open (footers, term dictionary index, fast field headers) ]
[ footer: file name -> byte range, hotcache range, format version ]
[ footer length: u64 ]
```

Opening a split is one range GET on the tail of the object. After that, a
query reads only the posting lists and column blocks it needs, through a
tantivy `Directory` implementation backed by the storage layer.

The index core is **Tantivy**. Writing a competitive inverted index, columnar
store, and query executor from scratch is years of work and not where this
project differentiates; the storage, caching, and distribution layers are.

### Write path

1. `_bulk` request arrives; documents are validated against the mapping.
2. Group commit: batches from concurrent requests are combined and written as
   one WAL object (every 50-100 ms or 8 MiB, whichever comes first).
3. Requests are acknowledged. The data is now durable in the bucket.
4. The indexer builds a split from accumulated WAL objects (every 1-2 s or
   N MiB), uploads it, and publishes a manifest version that adds the split and
   records the WAL position it covers.
5. Covered WAL objects are deleted. On restart, an indexer replays any WAL
   objects past the recorded position.

What is built today skips steps 2-3: a request is acknowledged once its
split is published, so an acknowledged write is durable and already
searchable. Commits are pipelined (the indexer fills the next batch while
earlier ones upload) with a bound on how many are in flight, which is the
backpressure. The cost is ack latency of about one commit interval.

How durable that is depends on the storage. A bucket has stored an object once
it says so. If the storage is a local folder, files are written and renamed but
not flushed to the disk: an acknowledged write survives a crash of the node, and
not a power cut or a crash of the operating system. Repositories of snapshots in
folders are flushed.

Nothing of a split has to survive a crash before it is uploaded. Its files
are therefore held in memory while they are small, together up to 8 MB, and
only larger ones go to the scratch directory, without being synced: a disk
that is busy or slow to sync does not hold up small batches.

Hits that are equally good come in the order in which their documents are kept,
which is that of the request, for documents that updates wrote as for others.
One that a request writes twice stands where it was written last. With several
indexing threads this holds for its first 128 documents. Those after them are
written in groups, each in order, and the groups follow each other in the
order in which they arrived at a thread. For the sake of this order, a request
that updates documents, or writes some under a condition, is committed as a
whole: it makes one split, and if the bucket fails, nothing of it is written.

The write-ahead log (milestone 6) changes more than ack latency. Following
turbopuffer and Elasticsearch serverless, queries will read the unindexed
log tail directly, so freshness no longer depends on how often splits are
built. Splits can then be cut every 10-60 seconds instead of every second,
which removes most small splits and most manifest churn. The log will be one
object per node per interval shared by all indexes, so the number of PUTs
does not grow with the number of indexes.

### Read path

1. Parse the ES query DSL into an internal query AST.
2. Load the manifest (cached, revalidated with a conditional GET).
3. Prune splits: time range against the index's timestamp field, then tag
   fields. For a typical "last 15 minutes" query this removes almost everything.
4. Fan out to the remaining splits concurrently; each returns its top-k hits
   and partial aggregation state.
5. Merge, then fetch `_source` only for the final hits.

Hits of different splits are ranked against each other, so their scores must
mean the same. What a word is worth goes by how common it is in all splits
that are searched, not in the one it was found in, and so does which words
stand in for a mistyped one or for a prefix. A search by score therefore opens
all its splits before it looks into the first. How documents are spread over
splits, and when those are merged, makes no difference to scores. Good to know:

- Splits that pruning by time leaves out do not count, so the same words are
  worth something else in a search of the last hour.
- Documents whose text comes to no words do not count for how rare a word is,
  nor for how long texts are.
- What is scored once more, by a retriever above another, is worth what it is
  in the search that found it: the same splits count, also those that none of
  the documents left is in.
- Each index of a search counts by itself, as each shard does in
  Elasticsearch. With `search_type=dfs_query_then_fetch` all of them count
  together, and so they do in a search that has a `knn` section or begins with
  a `knn` retriever.

In a cluster, the node receiving the request assigns each split to a searcher
by rendezvous hashing on the split id, so the same split lands on the same
node and finds a warm cache.

### Highlighting

Nothing is kept in the index for it: the values of the hits that are shown
are analyzed again. What to look for is read from the built query
(`query/sought/`), so every clause marks the words that it finds, and
`highlight/` cuts the text around them.

- `unified`, the default, cuts at the ends of sentences and shows the best
  five fragments in the order of the text. It marks what made the document
  match: a phrase as one, and nothing of a clause that does not match as a
  whole. In a search for vectors too, a hit need not match any words, so
  every word is marked by itself.
- `plain` marks every word by itself and cuts after so many characters.
- `fvh` puts the matches in the middle of a fragment. It is refused for
  fields without `term_vector: with_positions_offsets`. The option stores
  nothing here, but clients rely on being told. A fragment ends with its own
  value. In Elasticsearch it goes on into the next one if a better fragment
  of a later value was written before it.
  It marks what a `script_score` around a phrase has found, which
  Elasticsearch does not.

The rules for sentences and words are those of Java, which Elasticsearch
uses. A text is gone through once, from the front to the back, however many
fragments it has. The work that all hits of an index may take together is
limited, and so is the length of a value
(`index.highlight.max_analyzed_offset`).

### Aggregations

`ruskdb-search/src/aggs` reads a request into a tree, binds it to the mapping
of each index, and runs one collector per segment. Collectors take blocks of
matching documents with the bucket each is in, and read whole columns of them;
words stay ordinals until a segment is done. What segments, splits and indexes
find is joined first. Only then are lists cut, other aggregations computed
from the results, and documents fetched, those of the final answer alone.

Terms without documents (`min_doc_count: 0`) are told once per segment, not for
each bucket they are asked in. A bucket takes those it can show when it is
finished, so its answer does not depend on which splits have its documents. As
in Elasticsearch, these are only terms of indexes that have the bucket.

Memory is counted per request, an answer has at most 65,536 buckets (the
cluster setting `search.max_buckets` can lower that), and scripts over results
have ten seconds together. A few things are not as in Elasticsearch, where a
search goes to shards that know nothing of each other:

- `significant_terms` and `significant_text` count over all splits, and
  without deleted documents. `rare_terms` is exact, also where indexes have the
  same whole numbers with different types.
- `sampler` and `diversified_sampler` take their best documents from each
  segment. `random_sampler` takes the same documents for the same seed as long
  as a segment exists.
- `variable_width_histogram` joins the closest means exactly, for up to 50,000
  numbers of a segment.
- A `scripted_metric` has one state per segment that has matches, and its
  answer is never kept.
- `geo_distance` refuses a `script` beside its `field`. Elasticsearch takes it
  and leaves it out without a word.
- A composite source `geotile_grid` with `bounds` and `missing_bucket` counts
  every document without a point inside the bounds as missing. Elasticsearch
  counts only some of them.
- In a histogram source of `composite`, zeros of both signs are one bucket.
- What stands in for a `missing` value has the type that the field has in the
  first of the searched indexes that knows it. Elasticsearch goes by the first
  index alone, and refuses the request or leaves documents out.
- A value that is not a number is in no range, and percentiles refuse those
  and infinite ones, with `hdr` as well.
- An order by another aggregation may take more buckets than an answer can
  have. A request gets a thousand times that limit for them.
- `geo_line` puts up to `size` points in order and cuts off the rest. In a
  `time_series` it leaves out the points that bend the line the least instead.
  Each split does that by itself first, so which points stay can depend on how
  documents are spread over splits. A line of one point is a `Point`, since
  GeoJSON has no line with one end.
- `roaring_bitmap` holds eight bytes per number until it is written, and
  counts them against the memory of the request.
- `geohex_grid` is not supported yet.

Gaps between buckets are only filled once it is known that their number stays
within the limit, so two dates at both ends of time cost as much as any two.

A profile tells only what was measured, so details of Lucene that have no
equal are missing from it.

### Scrolls and points in time

Both are searches of a manifest version that may have been replaced since. The
id says all there is to know: the indexes, their versions, and for a scroll the
search and how far it has come. It is signed with a secret from the bucket, so
any node can go on with it, and one that was changed is refused. A node
remembers how far the scrolls it has served have come, for clients that keep
sending the first id instead of the last. They have to stay with one node.

Splits that were replaced stay in the bucket for a while, which is enough for
most. A context that is to stay longer pins its versions: a pin is an empty
object whose name says until when, and whoever removes old splits lists the
pins first. It ends by itself, so a node that dies leaves nothing behind for
good. A context stays for a day at most without being used and for seven days
in all, and an index can be held at some 500 versions at a time. Clocks of
nodes may differ by a minute. Before a node removes pins that have ended, or
splits that were replaced long enough ago, it asks the bucket for the time, so
one whose clock is ahead takes nothing away too early.

### Compaction

Fresh splits are small and numerous. A background compactor merges them in
size tiers (similar to an LSM tree), restricted to splits in the same time
window so time pruning stays sharp. A merge publishes one manifest version that
removes the inputs and adds the output atomically. An explicit `_forcemerge`
takes the splits there are when it is called, so it ends even while documents
keep arriving. The checksums of the inputs are verified before anything is
merged, since the inputs are removed after. Retention is a manifest edit
followed by deferred object deletion.

### Field types

A field costs what its type needs and what its mapping asks for, no more: an
index that uses none of the types below has the same fields and files as if
they did not exist.

- `date`: milliseconds in a column, so that any year from 1 to 9999 and beyond
  has a place and a time has the precision Elasticsearch gives it.
  `date_nanos` counts nanoseconds, which ends in 2262. Indexes made before
  format 3 count nanoseconds in both, and are read as such.
- `binary`: base64 text, read only if `doc_values` or `store` is asked for.
  With `doc_values` the bytes are a column, for `exists` and
  `docvalue_fields`. It cannot be searched, nor sorted by.
- `match_only_text`: words with their positions, but not how long each text is.
  Every match of a clause scores 1. Unlike Elasticsearch, which reads the
  source again to check a phrase, positions are kept.
- `search_as_you_type`: one field with the words of the text. Its sub-fields
  `_2gram`, `_3gram` and `_index_prefix` are not indexed: words side by side
  are found by their positions, and a word that was only begun by its range of
  the dictionary, of which the first 4096 words are taken.
- `token_count`: the number of words, as a column of integers.
- `integer` and `long` with `index_terms`: the index of numbers is one of terms
  here in any case, so nothing is added to it. What changes is that `term`
  scores by how rare the number is, as it does for keywords.
- `text` with `doc_values`: the words in the index and the whole text in a
  column, to sort and to group by. Without `index`, terms and patterns are
  compared with the whole text.
- `text` with `fielddata`: its [words by document](#words-of-texts-by-document),
  in memory.
- `integer_range`, `long_range`, `float_range`, `double_range`, `date_range`
  and `ip_range`: a column for each end, the second one named like the field
  with `..to` behind it. Ends that a range leaves out are taken off before, so
  what comes back always includes both. A query looks at the columns of the
  documents the rest of the query leaves, and passes over splits whose ranges
  are all elsewhere; there is no index to find ranges by. `histogram` and
  `date_histogram` count a document once in each bucket that its ranges touch.
  A range in more buckets than an answer may have is refused, as is one
  without an end unless there are `hard_bounds`. A range cannot have both `gt`
  and `gte`: which of them came last, and would win in Elasticsearch, is not
  known here.
- `flattened`: all texts, numbers and flags in an object, held as texts. Two
  columns and two sets of words, however many keys there are: one has the
  values alone, for `field`, and the other, named like the field with
  `..keyed` behind it, has each with its key before it, for `field.key`. So
  the values of a key lie side by side in the dictionary, and what is asked of
  a key is asked of that stretch. Queries, sorting, aggregations, scripts and
  fetched values take a key like a keyword, but patterns and typos are refused
  as they are in Elasticsearch. Counting per key reads the values of all keys
  of the documents, so a key that is used a lot is better off with a field of
  its own, which `properties` gives it. The keys and values of a document may
  have 64 MiB, and objects go 20 deep unless `depth_limit` says otherwise.
- `geo_point`: 64 bits per point in a column, the upper half for the latitude
  and the lower for the longitude, in the same steps as Lucene, so what comes
  back has the same digits as in Elasticsearch: a point is at most a
  centimetre off. With `index`, a hidden field named like the field with
  `..cells` behind it has the cell of a grid that each point is in, 1.2 km
  high and up to 2.4 km wide. Cells close to each other are mostly close in the
  dictionary, for [queries](#points-on-the-earth) to go through the few that
  they touch instead of through all points. Both together take 10 to 13 bytes
  per point. With
  `ignore_malformed`, a list that is broken as such is left out as a whole.
  Distances are calculated with the tables that Lucene has, and are the same
  to the last digit on every machine.
- `geo_shape`, `shape` and `point`: shapes on the earth, and shapes and places
  on a flat map, given as GeoJSON or as well-known text. The corners of a shape
  on the earth are held in the steps of `geo_point`, and those on a flat map as
  short floating point numbers, as in Elasticsearch. What lies across the date
  line is cut in two there. All shapes that a document has in a field are held
  together: two columns, the second one with `..to` behind its name, have the
  south-western and the north-eastern corner of what they lie in, and a column
  of bytes, `..shape`, all of their edges, if they are more than one place. If
  these take 256 bytes or more, a column of numbers, `..map`, has a coarse map
  of the areas among them, a sixteenth of that or less. The hidden field `..cells` has the few cells that have all of the shapes: not
  more than 16, and one for most. A `point` is held like a `geo_point`. A
  document's shapes may have 16 MiB as held, and a single one a million places.
  One that crosses the date line several times with each edge is refused.
  A polygon whose edges cross each other is refused, and looking for that ends
  with an error if the edges are so close to each other that it would take
  long. Circles can be asked for, but not held.

### Words of texts by document

An index has the documents of each word. To sort by a text, to count its words
in an aggregation or to read them in a script takes the words of each document.
A mapping asks for that with `fielddata: true`, as in Elasticsearch, and it is
the same trade here: memory for what a `keyword` field has on disk.

- **Nothing is made until a request needs it**, and then only for the segments
  it looks at. Fields without `fielddata` pay nothing, nor does a mapping that
  has it until it is used. Nothing of it is in the split.
- **A document has the codes of its words**, which are their places in the
  dictionary. That stays where it is, so memory holds 4 bytes for each word of
  each document and up to 5 for the document.
- **Words that the index leaves out are made.** Where an analyzer ends with
  `edge_ngram` or `shingle`, the index has only the words these start from. The
  beginnings of words are made from its dictionary, and rows of words from
  where each word is in a document. What is made is held in memory with its
  text, and memory is asked for as it grows. Some of it cannot be known from
  the index: synonyms that the analyzer adds, and rows if other filters drop
  or add words, if `index_options` leaves out the places of words, if
  `position_increment_gap` is 0, or in an index of an earlier format. Such a
  field can be mapped, but reading its words by document is refused by name.
- **There is a limit for a node**, 512 MiB unless `--fielddata-mb` says
  otherwise. How much a segment takes is counted from its dictionary before
  anything is built. If that is more than is left, what nobody has read for a
  minute makes room, and if there is none of that the request is refused with
  a `circuit_breaking_exception`, status 429. What running requests hold
  counts as well, even if it has been dropped for others.
- **It goes with its split**: when that is merged away or its index deleted,
  or with `_cache/clear?fielddata=true`. Deleting documents changes nothing.
- `fielddata_frequency_filter` leaves out words by how many documents of a
  segment have them. Segments are cut differently here, so what is left out may
  differ from Elasticsearch.
- `_stats`, `_nodes/stats` and `_cat/fielddata` tell the bytes for each field,
  each node its own.

### New fields

Documents add the fields they bring to the mapping of their index. A request
leaves the mapping that its operations would leave if they were sent one by
one: the first of them to have a field settles its type, and one that is
refused for what it says adds nothing. As in Elasticsearch, one that fails
since the document there is has another version, or since a suggestion lacks
its context, does leave its fields.

All documents of a request are read at once, though, with the mapping there
is. If they bring fields, those are added in one step, and the documents are
read again. An operation has to wait for the next such round if it sees a
field otherwise than one before it does, or if what is before it might be
refused and that would matter to it (`ingest/src/growth.rs`). So a request
whose documents agree takes one round, whatever their number, and only those
that do not agree cost more. After ten rounds nothing waits any more, and a
document that is then refused may have left fields.

What is read again meets the fields of later documents, too. That only matters
if a field was left out for want of room (`ignore_dynamic_beyond_limit`), or
is a runtime field, and a later document of the same request brings it as
something that the first cannot have: the first is refused then, which
Elasticsearch would take.

Updates have the fields of the document they make, which is only known when
they are applied. So in a request that has updates, the fields of new
documents are added then as well.

### Names with dots

A name with dots stands for a field in objects: `a.b` is `b` in `a`. With
`subobjects: false`, for the whole mapping or for one object, there are no
objects below: a field is called `a.b`, and there may be another one called
`a`. Objects written in such a mapping are taken apart into names, and those
of a document are followed by their names. The mapping can say so only when it
is made, as fields that are there would change their names. A field in Tantivy
is named by its whole path in either case, so such an index is searched,
loaded and stored like any other.

What a request adds to a mapping need not say again that names have dots: it
is read with the mapping in mind that it is added to
(`Mapping::from_request_for`). Templates are laid over each other as they are
written, and only what they come to is read. So an index template can only be
looked at together with its component templates. The last one to define an
object says what it is and which options it has; the fields of all of them
stay.

Dots at the end of a name mean nothing (`a.` is `a`), and apart from these no
part of a name may be blank. Only without objects a name is taken as it is,
and may be `a.` or `a..b`. Some types need a second field in Tantivy, which is
named that way: `x..to` belongs to a range `x`, `x..cells` to points and
`x..keyed` to a `flattened` field. A field that has just this name is refused
beside such an `x`.

A few more things follow. A value for the name of a sub-field (`t.raw`) is
passed over, and a field whose name a sub-field has already is refused. Beside a `flattened` field `l` there may be a field `l.e`. Documents reach it
by its whole name only, and an object for `l` keeps its key `e`. A longer name
that is no field, like `l.x`, is a key of `l`; Elasticsearch drops the value.

### Other names of a field

A field has one name that is its own, by which the index holds it, and may have
others. An `alias` field is another name for the field in its `path`. The
fields of a `passthrough` object can be named without the object: `host` is
`attributes.host`, unless the mapping has a `host` itself or an object with a
higher `priority` has one. A `flattened` field with `passthrough` does the same
for the keys among its `properties`.

`Mapping::other_names` lists all of them with the field's own name, and
`DocMapper` keeps that list. Nothing is indexed for them. A request may use any
of the names; it is turned into the own name where a column or a list of terms
is opened (`own_name`, or `whole_name` if it may be a key), and the answer is
labelled with the name that was asked for. In lists of fields to search, a
pattern finds a field once, however many of its names fit. Vectors come back by
any name as well, which Elasticsearch has only for scripts and
`docvalue_fields`.

Documents cannot write to an alias. A value for a name that lies in a
`passthrough` object is kept in the source and not indexed, as in
Elasticsearch. With `time_series_dimension: true` all fields in such an object
are dimensions, and new texts in it become keywords.

A runtime field hides whatever else goes by its name, be it a field, an alias,
the short name of a field in a `passthrough` object or a value that all
documents have. The other names of a hidden field still lead to what documents
have, never to the runtime field. An alias may name a runtime field that no
mapped field has the name of, but then finds nothing, as in Elasticsearch.

### Values that all documents have

A `constant_keyword` field has one value for a whole index, and the mapping is
the only place that has it. Without a `value` the first document to bring one
sets it, in the same way as a new field is added; from then on a document with
another value is refused. There is nothing in the splits, not even for the
documents that repeat it.

So a query on such a field has its answer before any split is opened: all
documents or none (`query/constants.rs`). Patterns, ranges and typos are tried
on the one value. The same code answers for `_index`, which also goes by the
aliases of the index, and `_index_mode`; these are no words, so expressions,
ranges and typos are refused there. As in Elasticsearch, a `*` stands for
anything in every clause on these fields, also in `term`. Sorting, aggregations, scripts and `fields` take it from the
mapping, also for documents whose source does not have it.

### What is kept of a source

A split stores the JSON of each document as it was sent, compressed. An index
can ask for less: nothing (`index.mapping.source.mode: disabled`, or
`_source.enabled: false`), or a part (`_source.includes` and `excludes`). All
of a document is indexed either way, and the schema stays the same; the field
of the source just has no value. This is fixed when the index is created.

Without a source `_update` is refused, and so is a search that wants a part of
the source, because an answer without it would look as if the document lacked
those fields. `fields` and `highlight`, which read the source, find nothing.
Where a part was left out, an update starts from the part that is there.

A name with dots counts as the objects it could have been written as:
`"excludes": ["*.password"]` also leaves out what a document has under
`"user.password.hash"`. Earlier versions kept such fields if the pattern had a
`*`, and documents that they stored go on showing them. A merge copies the
source as it is, `_forcemerge` too. `_update_by_query` without a query or a
script is the cheapest way to take them out, and `_reindex` into an index with
the same `excludes` does so as well: both write the source anew, without them,
and they can still be searched. But both start from the stored source, as in
Elasticsearch, so what was rightly left out of it before cannot be searched
afterwards. A script that sets `ctx.op` to `noop` for documents without such a
name in their source spares these.

Fields with `store: true` do not depend on it. Usually their values are taken
from the source, so that asking for `store` costs nothing. Only an index that
leaves out some of the source holds them a second time, as JSON next to it,
which `stored_fields` and `highlight` then read. Nested objects hold those of
their own fields.

In the mode `synthetic` Elasticsearch stores no source and puts one together
from the columns when it is asked for. RuskDB gives documents the same form,
but does so while it indexes them, and stores the result like any other
source. **That saves no space.** What a client sees is the same: objects
instead of names with dots, lists of objects as one object with lists, no
empty objects and nulls, and the values of a field the way its column has
them. Numbers, dates and booleans are sorted; keywords, addresses, `binary`
and `text` with a column or a keyword sub-field are sorted and lose repeats;
a `float` has the digits that its precision has. All this happens only
because a client asked for that mode: any other index returns what it was
sent.

What the fields could not give back stays as it was: values of fields that
are not mapped or have no column, that are malformed or too long, that are
copied to other fields, and those that `synthetic_source_keep` names. Such
values are not marked, so an update of the document treats them like others.
`force_synthetic_source` gives a source of any index this form when it is
read. The form is made by `synthetic.rs` in `ruskdb-split`, from the document
as it was parsed for indexing.

`_source.mode` in a mapping has no effect but a warning, as in Elasticsearch
9.

### Nested objects

An order with line items has to be found by one item that costs less than 5
and is red, not by a cheap item and a red one. That is what `nested` fields
are for: their objects are indexed one by one. `nested/` in `ruskdb-split`
writes and merges them, `nested/` in `ruskdb-search` searches them.

The objects at one path make up a **level**: a tantivy index with a schema of
its own, in the same split object as the documents. For each segment of the
documents a level has one with their objects, in the order of the documents,
and a small file that says where those of each document begin. Objects within
objects are a level below that one, in the same way. The index of the
documents stays what it is without such fields, and a split without such
objects has no files for them. An index whose mapping has no `nested` field
does nothing of all this.

- **Searching.** A `nested` query runs in the index of its level and turns the
  objects it finds into documents, moving forward through both. As a clause
  of a `bool` with a filter it only looks at the objects of documents that
  the filter leaves. `score_mode`, `ignore_unmapped` and `inner_hits` work as
  in Elasticsearch, also for objects within objects. Scores go by the objects
  of all splits that are searched, as those of documents go by all documents,
  so how documents are spread over splits makes no difference.
- **Aggregating and sorting.** `nested` and `reverse_nested` move between
  documents and their objects in the same way, with other aggregations below
  them. `sort` takes `nested` with `path`, `filter`, `max_children` and a
  `nested` within.
- **Changing.** Objects come and go with their document. A deleted document
  only leaves a mark, as always, and its objects are dropped by the next
  merge. A merge joins the segments of a level as those of the documents were
  joined.
- **Names.** An `alias` stands for a field of the same objects as itself,
  never for one of other objects or of the document. What only the mapping
  knows has no level: a `constant_keyword` field has its value in every
  document and every object, wherever it is declared, and so do runtime
  fields. In an object with `subobjects: false` nested objects keep a name
  with dots, and the fields in them their own rules.
- **Limits.** `index.mapping.nested_fields.limit` and
  `index.mapping.nested_objects.limit` hold as in Elasticsearch.

What is different from Elasticsearch:

- For nested objects, `completion`, `significant_text`, `collapse` in
  `inner_hits` and `explain` in `top_hits` are refused.
- Inner hits cannot be sorted by a field of the document around them, nor
  documents by a `constant_keyword` field with `nested`.
- In the hits themselves, words of objects are marked wherever they are in the
  document, each by itself, whether or not the object matches. That is so in
  Elasticsearch, too, but it marks nothing in fields with `term_vector`. In
  fields with `store` neither does. In `inner_hits` only what matches is
  marked.
- Fields of vectors and features (`dense_vector`, `sparse_vector`,
  `rank_feature`, `rank_features`) cannot be in objects with
  `include_in_parent` or `include_in_root`.
- Objects do not count as documents in `_stats` and `_cat/indices`.
- Scores go by how common a word is among the objects of a path, or among the
  documents. Elasticsearch counts both together, which makes a difference for
  fields with `include_in_parent` or `include_in_root`: it counts their words
  more than once. A search of the documents alone would have to open all
  nested objects to do the same.
- A split from before the mapping had the field has no such objects, until the
  documents are written again.

### Time series

With `index.mode: time_series`, a document is a measurement: it is known by
its dimensions, the fields with `time_series_dimension`, and its
`@timestamp`. `series.rs` in `ruskdb-split` works out its id from these, as
Elasticsearch does, down to the last bit: sent twice it is stored once, and
ids stay valid when data moves from one to the other. Such an index has two
more columns, `_tsid` with a hash of the dimensions and `_ts_routing_hash`
with one of the fields in `routing_path`. No other index has them. They can be
sorted by, counted and fetched, not searched. The aggregation `time_series`
makes a bucket of each series and names it by the values of its dimensions,
which it reads from one of its documents.

The index takes only times from `time_series.start_time` up to `end_time`,
which can be moved to later but not back. Without them it takes all.
`_update` and any `routing` are refused as in
Elasticsearch, `_split` too. `_reindex` gives copies the ids they have in the
index they go to.

In a data stream every index has such a period, whose bounds are in its
settings unless the template sets them: the first begins `look_back_time` ago,
each later one where the one before ends. A document goes to the index whose
period its `@timestamp` is in, be that the last one or not, and is refused if
there is none. The last period ends `look_ahead_time` from now. There is no
clockwork behind this: a write that comes later than the end but not later
than `look_ahead_time` from now moves the end, in the manifest and with some
minutes to spare. If the template has no `routing_path`, the index gets one
from the dimensions of its mapping and of its dynamic templates.

What is different from Elasticsearch:

- **Documents are not sorted by series.** They stay in the order of arrival,
  so `index.sort.*` tells of no order, results without a `sort` come in
  another one, and the columns of measurements are not as small as they could
  be.
- `index.mapping.synthetic_id`, which is on by default, only decides which of
  two forms ids have. They are stored and can be searched like all others.
- The source is stored as it was sent. `index.mapping.source.mode:
  synthetic` gives documents that form, see above.
- `_tsid` is sorted as the text that is shown, where Elasticsearch goes by the
  bytes it stands for. Documents of a series are next to each other either
  way.
- In a stream whose template has no `routing_path`, Elasticsearch gives
  documents ids of a third form, and new dimensions count for routing at once.
  Here ids have the form they have with a `routing_path`, and dimensions that
  are added to a mapping count for it from the next index on.
- There is no downsampling, and no `time_series_metric: position` as long as
  there are no `geo_point` fields.

### Logs

`index.mode: logsdb` is for lines of logs, where a document with a field that
is wrong is better than none. Every document needs one `@timestamp`. Other
values that cannot be read, words of more than 8191 characters and new fields
beyond the limit are left out of the index and noted in `_ignored`. The mode
only has other defaults for the settings that say so (`IndexMode::usual`), and
each can be given to an index of any mode.

Documents stay in the order of arrival, as in all indexes here. In
Elasticsearch they are sorted by `host.name` and `@timestamp`: there results
without a `sort` come in that order, and the columns get smaller.
`index.sort.*` and `index.logsdb.route_on_sort_fields` are refused. The source
is stored as it was sent unless `index.mapping.source.mode` says otherwise.

### Text analysis and synonyms

Each text field has an analyzer: a tokenizer followed by filters. Analyzers
are declared in the index settings using Elasticsearch's JSON shape and give
the same tokens as there; the tables and rules are those of Apache Lucene.

- Tokenizers: standard (Unicode word boundaries), whitespace, keyword, ngram,
  edge-ngram (for search-as-you-type), path hierarchy, patterns and more.
- Filters: lowercase, ASCII folding, stop words, stemming (KStem and
  Porter for English, Snowball and light stemmers for other languages),
  length, word-delimiter splitting, synonyms and more.
- Patterns are written for Java. They are translated to Rust's syntax where
  the two differ, and refused where that is not possible.
- `_analyze` runs the same code as indexing, but every filter: indexing leaves
  out synonyms and a final shingle or edge n-gram filter, and keeps the parts
  that a word-delimiter filter makes of a word at one position. What only
  `_analyze` shows, such as offsets in UTF-16 units, is worked out there.
- A new index is checked in full, also the parts nothing uses. One that
  exists is opened with whatever it was created with.
- A field can have a separate `search_analyzer`, and sub-fields
  (`title`, `title.raw`, `title.autocomplete`) indexed differently.

**Synonyms are applied at query time, not index time.** Splits are immutable,
so index-time synonyms would mean rewriting every split whenever the list
changes. Instead:

- Rules are in the settings of an index, or in a set that several indexes
  share and that `_synonyms` changes while they are open (see below).
- At query time the analyzer expands each term into its synonym group, which
  becomes an OR of terms. Multi-word synonyms ("nyc" = "new york city")
  become phrase queries, the equivalent of Elasticsearch's `synonym_graph`.
- Both equivalent sets (`laptop, notebook`) and one-way rules
  (`iphone => iphone, apple phone`) are supported, in Solr and WordNet format.
- Expanded terms are scored as one term (as Lucene's `SynonymQuery` does), so
  a rare synonym does not outrank the word the user typed.
- Where some of the ways to say a word take several words, a document counts by
  the best of them. Elasticsearch adds them up. On a real product catalogue
  that found fewer of the products searched for, so this difference stays.
- A `minimum_should_match` is not applied to a single typed word, also if it
  has synonyms of several words. Elasticsearch then takes it for one optional
  clause, and finds nothing with a minimum of two.

**Sets of synonyms.** A set is changed by writing all of its rules to a new
object, under an id that has nothing of the name of the set, and then naming
that object in the registry if nobody else has changed the set in between.
Whoever was second starts again with the rules of the first, so no rule gets
lost.

An index says in its manifest which version of each set it searches with
(`IndexConfig::synonym_sets`). It gets the newest when it is created or opened,
when the set changes, and by `_reload_search_analyzers`. That makes a change of
a set a change of the manifest of every index that uses it, and settles what
would be hard otherwise:

- A search learns nothing new to know its rules. One in an index without sets
  does what it did before there were any.
- Everything that is kept for an index is kept for a manifest or a
  configuration: analyzers, expansions, answers. None of it can
  outlive the rules it was made with.
- The node that took the change searches with it before it answers. Others do as
  soon as they see the new manifest, which is when they would see a new
  document: within `--refresh-interval-ms`, 2 seconds by default. What
  `_synonyms` itself answers is the newest on every node.
- A scroll or a point in time goes on with the rules it began with.

`refresh=false` changes the set and leaves the indexes as they are until the
next change or reload. If a node stops after it has changed a set and before
all indexes have followed, the hourly sweep of any node makes up for it: the
registry also says which version all indexes should have at least. An index that
cannot follow, say because a rule is wrong for its analyzer and that is not
`lenient`, goes on with the rules it has, and the answer names it among the
failed shards of `reload_analyzers_details`.

An index can be created with a filter that is not lenient and names a set that
is not there. As in Elasticsearch, it exists then and cannot be used: its shard
is not assigned, and its health is red. It works as soon as the set is there;
after a change with `refresh=false`, once the index is opened again or a reload
or `_cluster/reroute?retry_failed` tries again.

An object that neither the registry nor any index names, nor an earlier version
of an index that a scroll or a point in time holds, is removed five minutes
after a node has found that out, which is longer than any other goes by an
older manifest.

There are limits, as every node that searches has the rules in memory: a set
may have `synonyms.max_synonym_rules` rules (100,000) and 16 MiB, the sets of
one index 32 MiB together, a filter may name 100 sets, and there may be 10,000
sets. What takes long, reading a request, trying rules out and analyzing them
(some 20 microseconds for each), is done away from the threads that answer
requests, and the last two a few at a time. Analyzed rules are shared by
indexes that analyze them alike. Beyond 256 MiB of them the index that has been
ready for longest is made ready again when it is next searched.

Filters with sets are for searching only, so they need `updateable: true` and
cannot be in the `analyzer` of a field without a `search_analyzer` of its own.
Three things are different from Elasticsearch: a phrase of several words is
matched as a whole by `synonym` too and not only by `synonym_graph`, text after
the JSON of a request is refused, and so is half of a surrogate pair.

**How long a text is.** Scores weigh a word by the length of the text it is in,
which is counted as Elasticsearch counts it, with one difference. Where an
analyzer makes several words of one, all in its place (`AB-12` with `ab`, `12`
and `ab12`), Elasticsearch counts one and Tantivy each. So a longer text with
such words in it seems longer here. A value analyzed whole does not: whatever
pieces there are of it, it is one word long.

**Where words stand.** The values of an array are apart by
`position_increment_gap` and by what was dropped at the end of a value, as in
Elasticsearch. Only a value of nothing but dropped words counts as one place, as
nobody notices that there is no word in it. A field that keeps each value as one
word has no places in the index. Its `intervals` find words, any of several or
all of them; rules that go by an order, a distance or a filter are refused.

`index_phrases` and `index_prefixes` are accepted and change nothing. They make
phrases faster in Elasticsearch, and also change some answers, which here are
those of a field without them. The scores are different. A `match_phrase` that
ends in a dropped word only finds texts there that had a word dropped in the
same place, and a `match_phrase_prefix` that begins with one only texts where
something stands before it.

**Shingles are not stored either.** A final shingle filter leaves only words
and positions in the index, which hold all it would add, at a fraction of the
size. Queries count them as if they were there: a word occurs once more for
each typed shingle it begins, a phrase is as rare as its words and shingles
together, and the average field is longer by its shingles. These are the scores of
Elasticsearch; only for shingles of very common words is it estimated how many
documents hold them. `match` adds to that a fifth of the score of each typed
shingle's phrase, which Elasticsearch does not: without it a query of nothing
but `match` clauses found fewer products of the same catalogue.

How many shingles a document has follows from the length of its text, unless it
has several values, as no shingle reaches from one into the next. Such a
document lists in `_field_names` how many it lacks, as the powers of two that
add up to it. That is a few terms for a field, and a merge drops what deleted
documents have listed. In a field without lengths each document lists those it
has.

Some more is different where a field has shingles, and finds more:

- `fuzziness` applies to every typed word. Elasticsearch only looks for words
  near the last one, as all others share their place with a shingle.
- Where a stop word was dropped before the shingles were made, the index does
  not know what stood there. A typed shingle with such a gap finds documents
  with any word in it, or none.
- On a field that keeps its words, a pattern without a space goes by these
  alone, and not by the shingles too.
- `wildcard`, `regexp`, `fuzzy`, `range` and `term` without regard to case are
  refused where only the shingles could answer them, as they are in
  `intervals`. `prefix` is not. On a field without its words it also finds a
  word that no other follows, if the document has a shingle at all: the index
  does not say where a value ends. For the same reason a second space at the
  end of a `prefix` of `search_as_you_type` is taken for the first.
- A `match_phrase_prefix` counts what it may become as one word. Elasticsearch
  does so for `search_as_you_type`, but on any other field with shingles adds
  up all words and shingles that begin so, up to 50.

**Nor are the beginnings of words.** A final edge n-gram filter leaves the whole
words in the index, and a typed beginning stands for all that begin so. For a
single letter these are tens of thousands, where Elasticsearch reads one list.
What such words hold together in a segment is therefore worked out once and
kept, up to 24 MB for each of three kinds: which documents have any of them, how
often a document has the one it has most often, and where they stand. Other
patterns that score every match the same are kept the same way. To read all of
them into memory for a phrase would take too much of it, so words in many
documents are read as the search goes on once there are more than 262,144 places.

The same documents are found, but their scores are not those of Elasticsearch.
There, a document is worth more if several of its words begin as typed, and is
compared with an average length that counts every beginning. Here the best of
these words counts, and the average is one of whole words. How rare a typed
beginning is goes by the documents that have it, as there.

The rest of what a search product expects, by milestone:

- Typo tolerance: `fuzzy` and `match` with `fuzziness`, using Tantivy's
  Levenshtein automata over the words of the field. Those are kept in memory
  once a field has been searched this way, about 17 bytes and the word itself
  each, in order and with the length each shares with the one before, so one
  walk skips every word that starts too differently. A word not looked up
  before takes 0.3 to 0.7 ms among half a million.
- Phrase and proximity: `match_phrase` with `slop`, `match_phrase_prefix`.
- Autocomplete: `completion` fields, `search_as_you_type`, edge n-grams.
- Highlighting, field boosts, `multi_match`, `function_score`, `rescore`.
- Facets through `terms` aggregations on keyword fields.

### Suggestions while somebody types

A field of the type `completion` has texts with weights. Asked for what begins
the way somebody has typed, it gives the heaviest. Elasticsearch keeps these
texts in memory. Here they stay in the split and are read like everything
else, so a field that is not asked costs a node nothing.

- **The terms of a field of their own hold the texts.** A term is the row of
  words that the analyzer makes of a text, then its weight, the greater the
  earlier, then the text itself. With contexts it begins with one of those.
  So what begins the same way is a stretch of neighbours in the dictionary,
  whose blocks are found with a few reads. A document may have several texts.
  The same text may have another weight for each context.
- **A file beside the terms has their weights**, by place, and the greatest of
  every 1024. The heaviest ten of a stretch of any length come from the chunks
  with the greatest weights, which are looked at first; most are never read.
  The file is made from the terms whenever a split is put together, so merging
  needs nothing of its own.
- **`fuzzy` and `regex`** walk the dictionary with an automaton and jump over
  what cannot match. What a request may look at this way is limited, and one
  that asks for more is refused.
- **Documents that are deleted** are passed over, and the next text takes
  their place.
- `_stats` tells the bytes of terms and weights for each field, which are noted
  in the manifest when a split is written.

What is different from Elasticsearch:

- Texts with the same score come in the order of their words, whatever split
  they are in. There it depends on the segments.
- There are always as many as asked for if there are that many. There some may
  be missing.
- The words of the texts are not searched: `match`, `term` and the like on
  such a field are refused, and clauses on all fields leave it out.
- Sub-fields of other types have the texts alone. There the names and values
  that a text comes with are among the words of the sub-field.
- `regex` goes by letters, not by bytes, and `flags` have to be names.
- `size` is 10,000 at most, and a pattern has 1,000 letters at most.

### Scripts

`ruskdb-script` compiles and runs Painless, Lucene expressions and Mustache
templates. It knows nothing of the rest: whoever runs a script implements
`Host`, which finds a field by name once per segment and then reads its values
document by document.

- **Compiling** resolves what it can: variables to slots, methods to
  functions, arithmetic to the types the source declares. What is left is a
  tree, walked by a small interpreter. `def` values find their methods by class
  at run time, and each call site remembers the last one.
- **Contexts** say which variables exist and what is returned, by the names
  Elasticsearch has for them (`score`, `filter`, `update`, `ingest`, ...).
- **Safety.** Whoever may call the API may send a script, and it runs inside
  the server. Loops end after 1,000,000 iterations, as in Elasticsearch, though
  counted over the whole run rather than per function; a query, which can be
  stopped, has a generous limit of steps instead. Memory held by strings,
  lists and maps, steps of work, and nesting of the source, of calls and of
  values are bounded as well. A script reaches no file, no network and no
  environment, only the clock and what the host hands it.
- **Requests** name a stored script or bring their own. Stored ones are a
  section of the cluster's registry, read only when a request asks for one by
  name. What has been compiled is kept, up to 128 MiB, so that a million
  updates by the same script compile it once.
- **Updates** run their script where the changes of a document are worked out,
  right before the commit, so it sees the document as it then is. If another
  writer was faster, the script runs again. All scripts of one request may
  take 30 seconds together.
- **Searches** take scripts as a query, for scores (`script_score`, rescoring),
  for sorting and for fields of the hits. A script is compiled once per
  request and bound to its columns once per segment. It runs only on documents
  that everything else in the query has let through, never on deleted ones:
  a clause that a field exists guards the script beside it that reads the
  field. For this, whatever asks a script matches in two steps
  (`ruskdb-search/src/query/two_steps.rs`). It proposes documents without
  running anything, and is asked to confirm one only after all other clauses
  have agreed to it, however deep in the query they are. The same goes for
  nested objects: a script sees none of a document that is left out. Of the
  clauses that all have to match, one leads from match to match and the others
  are only asked about its documents, as a scorer that does both in turns
  reads the same values again and again.
  Scripted searches give their core back now and then, and end with the
  request's timeout, its cancellation or the client's leaving. The first error
  of a script ends the search and is what the request answers.
- **When the time is up**, clauses that take long say that nothing more
  matches: scripts, and those on places and vectors. What they were to leave
  out or to score would then be found or score too little. So a query with a
  timeout is watched as a whole (`ruskdb-search/src/query/in_time.rs`), and
  nothing counts that any clause has said afterwards. Values that scripts had
  no time to make are not taken for missing ones, neither in sorting nor in
  aggregations.
- **Fields without a column**, texts above all, are there for `field('name')`,
  not for `doc['name']`, which has the [words](#words-of-texts-by-document) of
  a text with `fielddata`. Their values come from the source, sorted and
  rounded as a column would have them (`ruskdb-search/src/scripts/given.rs`).
  A source is read once for each document, however many of its fields a script
  asks for, and that takes far longer than looking into columns. The time is
  looked at before each, as a single source may be long.
- **Aggregations** take a script for their values, alone or to change those of
  a field. Its results for the documents that match are written into columns of
  a segment before the aggregations run (`ruskdb-search/src/aggs/made.rs`), so
  that these need not know where values come from. Runtime fields go the same
  way.
- **Runtime fields** (`ruskdb-split/src/runtime.rs`) are part of a mapping or a
  request and take no space in the index. Their values come from a script, or
  from the document's source if they have none, and are made for one document
  after the other: queries judge them last, sorting and `fields` read them as
  if they were columns, and for aggregations a column is made in memory of the
  documents that matched. Queries, sorting and aggregations see no difference
  but the time it takes: there is no index to skip documents by. Points are
  rounded as a column would, and only `fields` shows them as the script has
  them. What aggregations find in a split is not kept for later requests when
  runtime fields are involved.
- **`lookup` fields** (`ruskdb-search/src/service/elsewhere.rs`) are runtime
  fields that show what documents of another index have, once a page of hits
  is complete. Each different value they are found by takes one small search,
  eight at a time. A request may cause 65,536 of them, through no more than
  five lookups behind each other, and get 128 MiB from them. Answers with such
  fields are not kept, as the other index may change.
- **Fields with a script** (`ruskdb-split/src/scripted.rs`) are calculated when
  a document is indexed, right after its other fields are known, and stored
  like any other. A script may read a field that another one makes; then that
  one runs first. The scripts of one batch may take 30 seconds and a little for
  each document.
- **Regular expressions** run on the `regex` crate, in linear time. Lookaround,
  back references, possessive quantifiers and atomic groups are refused when
  the script is compiled.
- **Errors** say what Elasticsearch's do, down to the position in the source.
  The tests hold several thousand scripts with the answers of Elasticsearch
  9.6; a line with `differs` is a known difference.

### Ingest pipelines

`ruskdb-pipeline` turns documents into documents. It knows nothing of HTTP,
storage or indexes: whoever runs pipelines implements `Pipelines`, which finds
one by name. What takes texts apart (grok, dissect, user agents, URIs) is in
`ruskdb-extract`.

- **Where they are kept.** Pipelines are a section of the cluster's registry.
  Writes read it no older than any other metadata, and once more when a name is
  not found, so a pipeline can be used on every node as soon as it is there,
  while a changed one may run in its earlier form until that time is over.
- **Which ones run.** The one that the request or the item names, or else
  `index.default_pipeline`, and then `index.final_pipeline`. For an index that
  the write is about to create they come from its template. A write to an index
  without pipelines looks at two settings and does nothing else.
- **Compiling.** A pipeline is compiled once: its scripts, its templates, its
  grok patterns. What was compiled is kept by the text it was made of, up to
  256 MiB, and shared by all that use it.
- **Order.** Documents keep the order of their fields, and new fields come
  last.
- **Moving.** A pipeline can give a document another index, by `reroute` or by
  setting `_index`. The pipelines of that index run then, but no index is
  visited twice.
- **Safety.** Patterns run on an engine without backtracking, or, where they
  need lookaround, on one with a limit of steps. The pipelines of one request
  may take 30 seconds together. A document may grow to 100 MiB and 128 levels,
  and all documents of a request together to 512 MiB. A document that does not
  get through because of the others in its request is refused with 429, so that
  it is sent again. Pipelines call each other at most 100 deep, and a circle is
  an error.
  Compiling is bounded as well, by 256 MiB and 30 seconds for all expressions
  of a pipeline.
- **Trying them out.** `_ingest/pipeline/_simulate` runs a pipeline alone.
  `_ingest/_simulate` does all that a write would do up to the commit, with
  other pipelines, templates and mappings than there are if the request brings
  some, and writes nothing. What either keeps for its answer is limited to 100
  MiB. As in Elasticsearch, it takes the last index of a
  stream, also for a measurement whose time would lead it to an earlier one.
- **Compared.** The tests hold inputs with the answers of Elasticsearch 9.6, for
  processors and for every grok pattern of log formats that both read alike.
  The expressions of those patterns were written for this project after the
  formats of the programs; the regular expressions for user agents are those of
  the uap-core project.
- **Known differences.** Some lines are understood here that Elasticsearch
  refuses or cuts off, and stay that way: `HAPROXYHTTP` keeps targets that are
  no URLs (`*`, `[::1]:443`) whole and reads the version after them,
  `HTTPD_ERRORLOG` finds a client without a port in the old naming as well, and
  there `SYSLOGLINE` also reads a host that is followed by a colon. IPv6
  addresses are read with the IPv4 address they may end in.
  When a pipeline gives a document that `_bulk` updates another `_routing`,
  the document is kept with that value only if it leads to the same shard.
  Elasticsearch stores the value in any case, and the document is then not
  where its own routing leads. Here that is where a document is, so the update
  would have hidden it from those who use the routing they wrote it with.

### Vector search

Tantivy has no vector index, so each segment has a file of its own for them,
beside tantivy's and named after the segment: `{segment}.vectors`.

```
for each field:
  [ the vectors, one after the other, in the order of their documents ]
  [ which documents have one, unless all do ]
  [ the lengths of the vectors, where the similarity is the cosine or a script
    could not tell them from numbers rounded to 16 bits ]
[ header: what is where; read when the split is opened ]
```

An index without vectors has no such file, and nothing looks for one.

- **Documents renumbered by merges.** Tantivy puts the segments it merges one
  after the other and leaves out what is deleted. The vectors are joined the
  same way, so they stay with their documents; a merge whose counts do not
  agree fails rather than mix them up.
- **Mapping.** `dense_vector` with `float`, `bfloat16`, `byte` and `bit`
  elements, every similarity of Elasticsearch, and dimensions from the first
  document if the mapping does not say. `index_options` are checked, kept and
  returned as given. The kinds of `flat` that do not rescore match every
  document that has a vector, as in Elasticsearch; all others find `k`.
- **Vectors of documents** can be what is looked for (`lookup`). They are read
  from the file of vectors, whatever the source has, once for a request before
  anything else is done. An alias with a filter gives those of the documents
  that match it.
- **How many** vectors a split has in each field is in its entry in the
  manifest, for `_stats`, `_nodes/stats`, `_cluster/stats` and `_cat`, which
  need not open any split. Deleted documents count until a merge drops them.
- **Sources** leave vectors out unless a request asks for them
  (`index.mapping.exclude_source_vectors`). `fields` and `docvalue_fields`
  read the file of vectors.
- **A vector is stored once** if its text can be made again from the numbers in
  the file of vectors, to the letter. The stored source then has a short mark
  in its place, which names the field, the object (of nested ones) and the way
  the numbers were written: as Rust, Python, JavaScript or Java write them, of
  32 bits or widened to 64, with or without spaces, or as base64 or hexadecimal
  text. Whoever reads a source gets the text back, and vectors that a request
  has no use for are not read. All others are kept as they were written: `0.10`
  or `1e-1`, whole numbers written both ways in one vector, more digits than 32
  bits hold, or numbers that `bfloat16` or the length for the cosine has
  changed. So nothing is lost to rounding when a document is updated or copied.
- **Sources kept in part.** A mapping whose `_source` is to be kept without its
  vectors (`includes`, `excludes`) loses none: they are read from the file of
  vectors and put back into the source when a document is updated or copied,
  or when they are asked for. The index has a `sparse_vector` by token and not
  by document, so that one is held apart from the source, with the weights as
  the index has them. With `exclude_source_vectors: false` a mapping means
  what it says, and what it leaves out is gone with the next update.
- **`index.mode: vectordb_document`** is an ordinary index with other
  defaults: vectors are `bfloat16` where a mapping does not name an
  `element_type`, which takes half the room, and it does not return them
  unasked, whatever the settings say.
- **Nested objects** with vectors have a file of their own at each level. A
  `knn` section finds each document once, by its nearest object, so `k` counts
  documents; the same goes for a clause in `nested`, for whatever that turns
  its objects into. Filters may be about the objects, about what they are in
  and about the documents. `inner_hits` shows the objects that pass them, the
  nearest first.
- **Scripts** read the same file, a window of documents at a time, and compare
  vectors with functions of their own (`cosineSimilarity`, `dotProduct`,
  `l1norm`, `l2norm`, `hamming`).

**Exact search** is what runs today, for every size of index:

1. The filter runs through the inverted index, together with that of the
   alias. It comes before the comparison, so `k` counts only what it lets
   through.
2. The vectors of the documents that are left are compared in units of 32 MB
   (4 MB if they come from the bucket). Each unit waits for its turn at a
   core, so one large search does not keep others waiting. Its timeout is
   looked at between units.
3. The best of all splits are the nearest of the index; a `knn` section goes on
   to the best of all indexes. Only then does the query run, with the
   documents that were found standing in for the clause.

The search for the nearest comes first because `k` is about an index as a
whole: a split alone cannot tell which of its documents are among them. What
aggregations, sorts, scrolls and rescoring see is an ordinary query.

Scores are those of the exact vectors, whatever the `index_options` say.
Elasticsearch gives the scores of quantized vectors for some kinds of index,
which are close to these but not the same.

**A clustered index for large splits** is to come. The choice of clusters (IVF)
over a graph stands: HNSW, which Elasticsearch uses, walks a graph with
hundreds of dependent random reads per query. That is fine in RAM and ruinous
over range GETs. A clustered index reads a small table of centroids, picks the
nearest few clusters, and fetches each as one contiguous range:

1. Compare the query vector with the centroids (in memory after split open).
2. Fetch the nearest clusters, concurrently.
3. Scan quantized codes of 1 bit per dimension (RaBitQ style), so a
   1024-dimension vector scans as 128 bytes.
4. Rerank the best few hundred candidates against the exact vectors, which are
   there already.

Only mature splits get one, so k-means runs once per document rather than at
every merge. Retraining at every merge was the first plan and was dropped
after reviewing turbopuffer's design; a single incrementally updated index per
shard is the longer-term option. With a selective filter the exact search is
both right and faster, and stays.

### Features: tokens with weights

`sparse_vector`, `rank_features` and `rank_feature` fields hold tokens with a
weight each; the last has a single token without a name. No file is added for
them: such a field is a text field of Tantivy whose words are the tokens, and
the position of a word, of which there is just one, is its weight. So merges,
deletes and checksums treat them like any text, and the weights of a token lie
packed in blocks beside its documents. A query reads the tokens it names and
nothing else.

- **Weights** keep nine binary digits, the first of which is not stored, as in
  Elasticsearch. The number that is stored counts from the weight 1 in both
  directions, so that common weights take few bits.
- **Scores** are sums over tokens. They are added up for 4,096 documents at a
  time, one token after the other. If only the best hits are wanted, blocks
  and tokens that cannot lift a document over the least score so far are left
  out. What that takes, the best weight in each block of a token, is found out
  the first time a segment is asked for the token and kept in memory (up to
  64 MB for all). It is not stored, so an index is no larger for it.
- **What is usual in the index**, namely how frequent tokens are (`prune` of
  `sparse_vector`) and the middle weight (`rank_feature` without a pivot), is
  counted over all splits before the query runs, in the same step in which the
  nearest vectors are found. Elasticsearch counts within a shard, and an index
  is one shard here.
- `distance_feature` is no such field: it reads the column of a date or of
  points and scores every document that has one, as Elasticsearch does. In a
  large segment the best hits are found by looking at few: a distance is found
  out first that as many documents as are wanted are not farther away than, for
  points from the documents in the cells around the origin, else from a sample
  of some thousands. After that only documents within this distance are looked
  at. How many match is counted apart from that, without any distance.

### Hybrid search

Hybrid search improves result quality rather than latency: text search finds
exact words and identifiers, vector search finds meaning, and combining them
beats either alone. There are three ways to say it, in the words of
Elasticsearch:

- **`query` and `knn` in one request.** A document has the sum of both scores.
  That is only as good as the two scales are alike.
- **An `rrf` retriever** combines two or more lists by rank (reciprocal rank
  fusion). It needs no tuning, and scales do not matter.
- **A `linear` retriever** adds up scores, normalized if wanted and with a
  weight for each list, when the caller wants control.

A `rescorer` retriever around any of them, or `rescore` beside the first,
scores the best once more. How the retrievers work is told below.

### Points on the earth

`geo_distance`, `geo_bounding_box`, `geo_polygon` and `geo_grid` all come down
to an area that can tell of a point whether it lies inside, and of a cell
whether it lies inside, outside or across the edge (`ruskdb-geo`). Each segment
finds the documents of an area in the cheapest of three ways:

1. **By cells.** An area is covered with at most eight runs of cells, which are
   read from the dictionary. The documents of cells inside of it are taken as
   they are; only the points of those across its edge are looked at.
2. **All points.** Where the dictionary shows that there are too many cells, the
   column is read from one end to the other, at 1 to 7 ns per document. A map
   of the area with 64 times 64 fields decides about most points without a
   distance being worked out, and without a branch the processor would have to
   guess at. If a lookup by cells turns out dearer than was
   thought, it is given up for this, so a bad guess at most doubles the time.
3. **One by one.** If another clause leaves few documents, only their points are
   looked at, until that would have cost as much as asking the index.

No thread is woken for any of it, and an index without points does nothing
more than before. Circles that have a pole in them lie between two parallels
like all others, so nothing loops over longitudes, and a polygon has at most
100,000 corners and 1,000 edges on any one parallel. A lookup that takes long
looks at the time of its request.

The search for the nearest, a sort by `_geo_distance` in ascending order, only
works out distances within the parallels and meridians around the worst hit so
far. That leaves two comparisons of whole numbers for almost all documents.

**The size of the cells** is 28 bits, 1.2 km high and up to 2.4 km wide, for
every index. It was chosen by measuring boxes of 0.5, 5, 50 and 500 km among
100,000 and a million points, spread evenly, clustered in 300 cities, and all
in one city. For a million points (µs, best of 7; bytes per point for the
dictionary and the lists):

| Bits | Cities: 0.5 / 5 / 50 / 500 km | Bytes | One city: 0.5 km | Looked at | Bytes |
|---|---|---|---|---|---|
| 24 | 56 / 176 / 390 / 456 | 2.4 | 455 | 64,088 | 0.9 |
| 28 | 59 / 255 / 579 / 792 | 3.3 | 162 | 9,113 | 1.5 |
| 32 | 166 / 268 / 1,000 / 2,000 | 4.2 | 255 | 2,259 | 2.0 |
| 28 and 18 | 60 / 238 / 310 / 356 | 4.9 | 158 | 9,113 | 1.9 |

Larger cells look at too many points where many are close together, which is
where maps are used most; smaller ones have more words to go through in every
search and take more room. A second, coarser size beside the first halves the
time for areas of 500 km, for half as much room again on every point, and such
searches take less than a millisecond already. With 100,000 points all of them
are within a few dozen microseconds of each other. The size is part of the
format: to change it means to write every split again.

What is not the same as in Elasticsearch: `distance_type: plane` always counts
in a sort, where Elasticsearch leaves it out for a single place in metres; a
`geo_polygon` on a field without an index finds what it should instead of
nothing; and a clause with two fields is refused rather than using the last.
A `geo_grid` query with `geohex` is refused.

### Shapes

`geo_shape` and `shape` ask how what a document has lies to a shape:
`intersects`, `disjoint`, `within` or `contains`. On points this comes down to
an area, as above. The other clauses for the earth but `geo_polygon` also find
`geo_shape` fields, as if they asked for a shape that `intersects`.

The edges of a shape are held in the order they are in, with frames around
runs of them, and around runs of those. So a question about a shape looks only
at the edges close to the place it is about, however many there are. On which
side of an edge a place is, and whether two edges cross, is worked out without
rounding errors.

A document is listed under cells that have all of its shapes, in one of 15
sizes, some times as large as the shapes are. The cells that a query touches,
and all larger ones around these, tell which documents to look at; if they are
too many, all are looked at. The two corners then tell of most documents
whether they are found. As they are those of the smallest box around a shape,
it has a place on each side of that: a box with one side in the area asked for
is found, and one with a side outside is not `within`. Shapes of many corners
have a coarse map as well, a sixteenth as large as they are at most. It divides
the box into four again and again where an edge goes through, and tells of a
small area in a large shape whether it is inside or outside. Of what is left
the edges are read, for many documents at once in the order they are stored in,
or one by one if another clause leaves few.

All of this work is counted, also that of cutting up the shape that is asked
for. It ends when the time of the request is up.

What is found is exact for the coordinates as they are held. That is where it
differs from Elasticsearch, which cuts shapes into triangles: there, edges that
lie on one line count as meeting though they are apart, what only touches at a
corner is not always found, and spikes without an area get lost. Among random
shapes with corners on whole degrees that is about one hit in a hundred, and
with corners a hundredth of a degree apart there was none in 20,000. A query
whose polygon has a hole outside of itself makes no sense, and finds other
things here than there.

Further differences: `MULTIPOINT EMPTY` and other collections of nothing are
taken for a field without a value, where Elasticsearch fails to index the
document; `exists` finds `point` fields without doc values; and in `fields`,
the parts of what is cut at the date line may come in another order. Vector
tiles (`mvt`), scripts over these fields, runtime fields of the type
`geo_shape` and `geohex` cells are refused.

### Retrievers

A `retriever` says what finds documents, and may be made of others. `standard`
and `knn` find them; on their own they are another way to write the `query`,
`knn`, `sort` and so on of a search, and that is what they are turned into
before anything else happens. `rrf` and `linear` make one list of what several
others find. `rescorer`, `diversify` and `pinned` work on what one other
retriever has found. So together they form a tree, whose branches are chains:

1. The search at the beginning of a branch runs in all indexes and returns the
   best documents, as many as the next part wants to look at. Filters of later
   parts are filters of these searches. Up to four branches run at once.
2. Each part makes another list of the list before it. `rescorer` is a search
   with that list in the place of its query. `diversify` reads the vectors of
   the documents and picks one after the other, each as unlike those before it
   as `lambda` wants (maximal marginal relevance); it compares 128 MB of
   vectors at most. `pinned` looks its documents up by id and puts them first.
3. Where branches meet, each document gets a share from every list it is in,
   among the first `rank_window_size` of each. For `rrf` that is
   `weight / (rank_constant + rank)`, for `linear` the weight times the score.
   Scores can be normalized before that, for each list by itself: `minmax`
   makes them go from 0 to 1, or gives all of them 1 if they are the same, and
   `l2_norm` divides them by the root of the sum of their squares. The shares
   are added up, those below `min_score` left out, and as many as before kept.
   With a `query` in the place of `retrievers`, there is one list: that of a
   `multi_match` of the type `most_fields`.
4. The last list is what the search that was asked for then runs on: hits,
   pages, groups, `post_filter`, `highlight` and all that is fetched. Only the
   splits that the documents are in are looked at.

The total and the aggregations are about everything that any of the first
searches matches, and the pinned documents, not only about the list; of a
`knn` retriever that is the documents it has found. A search that wants
aggregations, or a total that several branches, `post_filter`, a slice or
pinned documents change, therefore counts in a search of its own. With a
`min_score` above zero, of the request or of a merged list, only the list
counts. So it does if the search before a `rescorer` or `diversify` has one.
`pinned` right after such a search counts what has the score and what it puts
first.

A retriever may have 64 parts. `rule`, `text_similarity_reranker` and
`random_reranker` are not supported yet and are refused.

What is different from Elasticsearch:

- Pages are not filled up with documents that were never ranked, with a score
  of zero, once a `post_filter`, groups or a slice leave fewer than wanted.
- With pinned documents, those that the `min_score` of the first search leaves
  out are not counted. There they are, though no page shows them.
- A total limited by `track_total_hits` never contradicts the exact one: it
  says `gte` whenever there may be more than was counted. There it may say `eq`
  with fewer than there are.
- `pinned` over another part keeps as many documents as its own
  `rank_window_size`, not as many as that part. Over nothing but a `filter`
  they score 0 and not 1, and over a `standard` without a query it works.
- What is accepted there without an effect is refused: `min_score` of `knn`,
  `rescorer`, `diversify` and `pinned`.
- With pinned documents the `inner_hits` of `nested` queries are shown as with
  all others. There they are left out.
- `rrf` and `linear` follow what is documented. They need a licence there, so
  they could not be held against each other. Not documented is that documents
  with the same score come in the order of their places in the index, that all
  get 1 from `minmax` if they have the same score, and how errors are worded.
  There are no `semantic_text` fields, so a `query` is only about words.
- Not supported yet, and refused: `indices_boost` and the `inner_hits` of
  `collapse` with retrievers that work on lists, `query_vector_builder` of
  `diversify`, `pinned` with the lowest score first, and retrievers in requests
  that change documents by a query.
- Errors say the same with other words, without the line and the column.

### Where details differ

Differences from Elasticsearch in small things that no section above is about.
Most are there because the other answer would hide a mistake or say something
that is not so.

- **Aliases in templates.** A `filter` or a `routing` of the wrong type is
  refused in every template. Elasticsearch drops it from composable ones, and
  the alias then shows everything.
- **Aliases of data streams.** One that stands for a single stream takes
  documents, as that of a single index does, unless `is_write_index` is false.
  Elasticsearch wants the stream to be marked. A stream that has lost the mark to
  another is shown with `false`.
- **`_msearch`.** A search that cannot be read fails by itself, and the others
  are answered. Elasticsearch refuses all of them. What concerns the request as
  a whole is refused as a whole: indexes named next to a point in time, or
  `rest_total_hits_as_int` with a total that is not exact.
- **Contexts.** `search.max_keep_alive` cannot be more than a day, which is as
  long as splits that were replaced can be held.
- **`_routing` with `doc_values`.** A `term` query scores such documents by how
  common the value is, and not 1. The mapping shows options that were given
  even if they are the usual ones.
- **Equal hits.** Hits with the same score or sort value come in the order of
  the splits. Elasticsearch begins with the segment that has the newest
  `@timestamp`, if the mapping had that field from the start.
- **`bitmap_terms`** takes an alias for the field it stands for, where
  Elasticsearch finds nothing. The text of a bitmap may have 100 MiB, and
  nothing is allocated for numbers that it only claims to have. A segment looks
  up each number if there are few, and otherwise asks the bitmap about the
  documents that the other clauses leave.
- **Lengths of vectors.** A document with two vectors for a `dense_vector`
  field without `dims` is refused, and the field stays as it is. In
  Elasticsearch the refused document settles its `dims` if both have the same
  length.
- **`_capabilities`** says `null`, for unknown, about every path but its own.
  Elasticsearch has a list of names there, most of which stand for something in
  its own code.
- **`_features`** has one entry, `tasks`, and there is no `_reset`.
- **Aggregations on `_seq_no` and `_version`** are refused.

## Performance levers

What makes queries fast, in rough order of payoff:

1. **Do not read the split.** Prune by time range, tag values and per-field
   min/max held in the manifest. Answer `match_all` counts from manifest
   doc counts with zero I/O.
2. **Stop early.** For "newest first" queries, search splits in time order
   and stop once the top-k cannot change. Within a split, block-max WAND
   skips posting blocks that cannot reach the current k-th score, which all
   splits of a search share. The best score of a block was judged by the
   average length when it was written, so the k-th score is lowered by how far
   that is from the average now.
3. **Cache at three levels.** Blocks (memory, then NVMe), per-split partial
   results keyed by (split id, query), and the manifest. Splits are
   immutable, so cached per-split results never go stale; a repeated
   dashboard query only computes the newest splits.
4. **Make cold reads cheap.** Hotcache for one-request split open, warm-up
   that fetches every byte range a query needs in one concurrent batch before
   executing, and coalesced range reads.
5. **Keep caches warm.** Rendezvous hashing sends a split to the same
   searcher each time; new splits are prefetched as they are published.
6. **Use the hardware.** SIMD posting-list decoding and vector scans, columnar
   fast fields for sorts and aggregations, one thread per core with no GC.
7. **Scale out, not up.** Searchers share nothing but the bucket, so adding
   nodes adds throughput linearly; indexing scales by sharding ingest.

### API surface

Elasticsearch-compatible subset, grown in order of how much real client
traffic it unlocks:

- Index management: create, get, delete, open and close, mappings, settings,
  blocks, aliases, templates, data streams, rollover, copies.
- Ingest: `_bulk`, `_doc`, `_create`, `_update`.
- By query: `_delete_by_query`, `_update_by_query`, `_reindex`, `_tasks`.
- Single documents: `_doc`, `_source`, `_mget`.
- Stored scripts: `_scripts`, `_script_context`, `_script_language`.
- Search: `match`, `match_phrase`, `term`, `terms`, `range`, `bool`,
  `query_string`, `exists`; `geo_distance`, `geo_bounding_box`, `geo_polygon`,
  `geo_grid`, `geo_shape`, `shape`; `from`/`size`, `sort`, also by `_geo_distance`, `search_after`.
- Aggregations by an engine of our own (`ruskdb-search/src/aggs`): buckets of
  terms, histograms, ranges, filters; metrics, percentiles, `top_hits`; and
  pipeline aggregations over their results. It is bound to the mapping of each
  index, reads columns a block at a time, and joins what segments, splits and
  indexes find before anything is cut off or computed from it.
- `suggest` with `term`, `phrase` and `completion`; `highlight`; `collapse`; `rescore`;
  `profile`.
- Page after page: `_search/scroll`, `_pit`, `search_after`, `slice`.
- `_count`, `_msearch`, `_search/template`, `_msearch/template`,
  `_render/template`.
- About queries and fields: `_validate/query`, `_explain`, `_field_caps`,
  `_termvectors`, `_mtermvectors`, `_rank_eval`.
- Snapshots: `_snapshot` for repositories, and to make, list and delete them.
- `_stats`, `_segments`, `_cat`, `_cluster`, `_nodes`.
- Analysis: custom analyzers in index settings, `_analyze`, `_synonyms`,
  `_reload_search_analyzers`.
- Vectors: `dense_vector` mapping, `knn` search, `rrf` and linear fusion.

The goal is to stand in for Elasticsearch, and the measure is how many of its
own REST tests pass (`scripts/es-conformance.py`). What has no equivalent here
stays out: moving shards between nodes, and searches across clusters.

## Workspace layout

| Crate | Responsibility |
|---|---|
| `ruskdb-common` | Errors, config, mapping and document types |
| `ruskdb-storage` | Object store access, block cache, coalescing |
| `ruskdb-metastore` | Manifest versions, put-if-absent commits, epochs |
| `ruskdb-split` | Split file format, hotcache, tantivy `Directory` |
| `ruskdb-analysis` | Analyzers, tokenizer filters, synonym sets |
| `ruskdb-geo` | Points and shapes: the forms they are written in, how they are held, distances, how they lie to each other; areas, and which cells lie in them |
| `ruskdb-script` | Painless, Lucene expressions and Mustache templates |
| `ruskdb-extract` | Taking texts apart: grok, dissect, URIs, user agents, sizes, HTML |
| `ruskdb-pipeline` | Ingest pipelines: processors, conditions, templates; documents in, documents out |
| `ruskdb-vector` | Clustered vector index: training, quantization, scan, rerank |
| `ruskdb-ingest` | Group commit, split building, compaction |
| `ruskdb-search` | ES DSL parsing, pruning, fan-out, merge, hybrid fusion |
| `ruskdb-snapshots` | Repositories: making snapshots, deleting them, cleaning up |
| `ruskdb-server` | REST API, logging, and the `ruskdb` binary |
| `ruskdb-testkit` | In-memory cluster and deterministic log generator, shared by tests and benchmarks |
| `ruskdb-bench` | Load generator and benchmark report |

Dependencies point one way: `common` <- `storage` <- `metastore`, `split` <-
`ingest`, `search` <- `server`; `metastore` <- `snapshots` <- `server`. `ruskdb-analysis` and `ruskdb-vector` are
placeholders.

## Observability

Every request gets an id, returned as `x-request-id`, and one access-log line
with method, path, status and latency. Commits, merges, index creation and
deletion are logged with their sizes and timings. Searches slower than a
threshold are logged with the query, splits searched and pruned, and
object-store requests made. `--log-format json` emits one JSON object per
line. `GET /_ruskdb/stats` returns object-store request counters, and every
search response carries the splits and requests it cost under `_ruskdb`.

## Open decisions

These change the design enough that they should be settled before milestone 1
is far along. Recommendation first in each case.

1. **Primary workload.** Synonyms, vectors and hybrid ranking point at
   document and product search rather than logs. That workload updates and
   deletes documents by `_id`, so those move ahead of distribution in the
   roadmap. Still open: how frequent updates are. Occasional (catalogue
   edits, re-crawls) fits tombstones applied at merge; constant (counters,
   per-request writes) does not fit this architecture at all.
2. **Index core.** Recommend Tantivy for text. The alternative is a custom
   engine, which only pays off if we find a workload where Tantivy's layout
   is the bottleneck. The vector index is custom either way.
3. **Vector doc-id alignment.** Settled: vectors are joined the way Tantivy
   joins segments (see [Vector search](#vector-search)).
4. **Multi-tenancy.** Recommend one bucket prefix per tenant from the start;
   it costs nothing now and is painful to retrofit.

## Prior art to learn from

Quickwit (Tantivy on object storage, the closest design), turbopuffer
(object-storage-first with WAL objects), OpenSearch remote-backed storage,
Elasticsearch searchable snapshots, and SlateDB (manifest and fencing on
object storage).
