//! Which indexes a request means: `logs`, `a,b`, `logs-*,-logs-old`, `_all`,
//! an alias, `<logs-{now/d}>`.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_dates::{DateError, DateFormat, TimeZone};
use serde_json::{Value, json};

use crate::aliases::{Alias, Aliases, Member};
use crate::streams::{Expired, Row, Stream, Streams};
use crate::{Access, Manifest, Metastore, missing, now_ms};

/// How long a listing of the indexes is used. It takes a request to the
/// bucket, and patterns are common in searches.
const LISTING_TTL: Duration = Duration::from_secs(5);

/// Names and patterns one expression may consist of.
const MAX_PARTS: usize = 1024;

/// What patterns match, and what becomes of names that stand for nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expand {
    /// Patterns match open indexes.
    pub open: bool,
    /// Patterns match closed indexes.
    pub closed: bool,
    /// Patterns match hidden indexes and aliases.
    pub hidden: bool,
    /// Names of indexes that cannot be used are passed over.
    pub ignore_unavailable: bool,
    /// Patterns may match nothing.
    pub allow_no_indices: bool,
    /// Closed indexes cannot be used.
    pub open_only: bool,
    /// Aliases stand for their indexes. Otherwise patterns pass them over,
    /// and to name one is an error.
    pub aliases: bool,
    /// Data streams stand for their indexes. Otherwise they are passed over,
    /// and to name one is to name nothing.
    pub streams: bool,
    /// `::failures` after a name means what its data streams could not take,
    /// and `::data` says that this is not meant.
    pub rows: bool,
}

impl Expand {
    /// For what looks at documents.
    pub const DOCUMENTS: Self = Self {
        open: true,
        closed: false,
        hidden: false,
        ignore_unavailable: false,
        allow_no_indices: true,
        open_only: true,
        aliases: true,
        streams: true,
        rows: true,
    };
    /// For what looks at indexes themselves.
    pub const INDEXES: Self = Self { open_only: false, ..Self::DOCUMENTS };
    /// Whatever there is.
    pub const EVERYTHING: Self = Self { closed: true, hidden: true, ..Self::INDEXES };
    /// For changes that must not reach further than whoever makes them
    /// thinks: every name has to be that of an index.
    pub const EXACTLY: Self =
        Self { allow_no_indices: false, aliases: false, streams: false, rows: false, ..Self::INDEXES };
}

/// One of the indexes a request means.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub index: String,
    /// Only documents that match are meant: it was reached only through
    /// aliases, and all of them have filters.
    pub filter: Option<Arc<Value>>,
    /// It was asked for by name, so if it cannot be used that is an error.
    pub named: bool,
}

/// How an index was reached.
#[derive(Default)]
struct Reached<'a> {
    whole: bool,
    filters: Vec<&'a Value>,
    named: bool,
}

impl<'a> Reached<'a> {
    fn through(&mut self, alias: &'a Alias, named: bool) {
        match &alias.filter {
            None => self.whole = true,
            Some(filter) if !self.filters.contains(&filter) => self.filters.push(filter),
            Some(_) => {}
        }
        self.named |= named;
    }

    fn itself(&mut self, named: bool) {
        self.whole = true;
        self.named |= named;
    }

    fn filter(&self) -> Option<Arc<Value>> {
        match self.filters.as_slice() {
            _ if self.whole => None,
            [] => None,
            [filter] => Some(Arc::new((*filter).clone())),
            several => Some(Arc::new(json!({ "bool": { "should": several } }))),
        }
    }
}

/// A map that remembers in which order things were put in.
struct Ordered<T> {
    places: HashMap<String, usize>,
    entries: Vec<Option<(String, T)>>,
}

impl<T: Default> Ordered<T> {
    fn new() -> Self {
        Self { places: HashMap::new(), entries: Vec::new() }
    }

    fn entry(&mut self, name: &str) -> &mut T {
        let place = match self.places.get(name) {
            Some(place) => *place,
            None => {
                self.places.insert(name.to_string(), self.entries.len());
                self.entries.push(Some((name.to_string(), T::default())));
                self.entries.len() - 1
            }
        };
        &mut self.entries[place].get_or_insert_with(|| (name.to_string(), T::default())).1
    }

    fn remove(&mut self, name: &str) {
        if let Some(place) = self.places.remove(name) {
            self.entries[place] = None;
        }
    }

    fn into_iter(self) -> impl Iterator<Item = (String, T)> {
        self.entries.into_iter().flatten()
    }
}

/// The names of all indexes, as listed last.
#[derive(Default)]
pub(crate) struct Listing {
    last: Mutex<Option<(Instant, Arc<Vec<String>>)>>,
    /// How often names have come or gone through this node.
    changes: AtomicU64,
}

impl Listing {
    pub(crate) fn changed(&self) {
        let mut last = self.last.lock();
        self.changes.fetch_add(1, Relaxed);
        *last = None;
    }
}

/// True when `name` matches `pattern`, where `*` stands for any characters.
pub fn matches(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(mut rest) = name.strip_prefix(parts.next().unwrap_or("")) else { return false };
    let parts: Vec<&str> = parts.collect();
    for (i, part) in parts.iter().enumerate() {
        if i + 1 == parts.len() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.is_empty()
}

fn invalid_name(name: &str, why: &str) -> Error {
    let reason = format!("Invalid index name [{name}], {why}");
    Problem::bad("invalid_index_name_exception", reason).with("index_uuid", "_na_").with("index", name).into()
}

/// What stands between a name and which indexes of it are meant.
const SELECTS: &str = "::";
const FAILURES: &str = "::failures";

/// Refuses `logs::failures` where only names are understood.
pub fn check_plain(expression: &str) -> Result<()> {
    if !expression.contains(SELECTS) {
        return Ok(());
    }
    let reason = format!(
        "Index component selectors are not supported in this context but found selector in expression [{expression}]"
    );
    Err(Problem::bad("unsupported_selector_exception", reason).into())
}

/// Takes `logs::failures` apart.
pub fn row_of(name: &str) -> Result<(&str, Row)> {
    let Some((base, row)) = name.split_once(SELECTS) else { return Ok((name, Row::Data)) };
    match row {
        "data" => Ok((base, Row::Data)),
        "failures" => Ok((base, Row::Failures)),
        row if row.contains(SELECTS) => Err(invalid_name(
            name,
            "Invalid usage of :: separator, only one :: separator is allowed per expression",
        )),
        row => {
            let why = format!("invalid usage of :: separator, [{row}] is not a recognized selector");
            Err(invalid_name(name, &why))
        }
    }
}

pub fn is_an_alias(name: &str) -> Error {
    Error::invalid(format!(
        "The provided expression [{name}] matches an alias, specify the corresponding concrete indices instead."
    ))
}

impl Metastore {
    /// Lists the indexes afresh for whoever needs them next. To be called
    /// when there is reason to think that what was listed is wrong.
    pub fn names_changed(&self) {
        self.listing.changed();
    }

    /// The names of all indexes, at most a few seconds old.
    pub async fn index_names(&self) -> Result<Arc<Vec<String>>> {
        if let Some((listed, names)) = &*self.listing.last.lock()
            && listed.elapsed() < LISTING_TTL
        {
            return Ok(names.clone());
        }
        let changes = self.listing.changes.load(Relaxed);
        let names = Arc::new(self.list_indexes().await?);
        let mut last = self.listing.last.lock();
        // Not if a name came or went meanwhile: it may have been listed before.
        if self.listing.changes.load(Relaxed) == changes {
            *last = Some((Instant::now(), names.clone()));
        }
        Ok(names)
    }

    pub async fn aliases(&self, max_staleness: Duration) -> Result<Arc<Aliases>> {
        self.registry().read(max_staleness).await
    }

    pub async fn streams(&self, max_staleness: Duration) -> Result<Arc<Streams>> {
        self.registry().read(max_staleness).await
    }

    /// The indexes that streams have given up, and that are to be deleted.
    pub async fn expired(&self, max_staleness: Duration) -> Result<Arc<Expired>> {
        self.registry().read(max_staleness).await
    }

    async fn names(&self, max_staleness: Duration) -> Result<Names> {
        let (aliases, streams) = self.registry().read_both(max_staleness).await?;
        Ok(Names { aliases, streams })
    }

    /// Changes aliases, data streams or both. After that they have to go
    /// with each other.
    pub async fn change_names<T>(
        &self,
        mut edit: impl FnMut(&mut Aliases, &mut Streams) -> Result<T>,
    ) -> Result<T> {
        let edit = |aliases: &mut Aliases, streams: &mut Streams| {
            let before = aliases.clone();
            let result = edit(aliases, streams)?;
            let mut changed = aliases.iter().filter(|(name, members)| before.members(name) != *members);
            changed.try_for_each(|(name, members)| streams.check_alias(name, members))?;
            Ok(result)
        };
        self.registry().update_both(edit).await
    }

    /// The indexes an expression means. One plain name that is no alias is
    /// taken as it is, whether or not there is such an index; whoever looks
    /// at it finds out. All else is looked up.
    pub async fn resolve(
        &self,
        expression: &str,
        expand: &Expand,
        max_staleness: Duration,
    ) -> Result<Vec<Target>> {
        let names = self.names(max_staleness).await?;
        let plain = !expression.contains([',', '*', '<'])
            && !expression.starts_with(['-', '_'])
            && !expression.contains(SELECTS);
        if plain && !expression.is_empty() && names.is_unknown(expression) {
            let named = !(expand.ignore_unavailable && expand.allow_no_indices);
            return Ok(vec![Target { index: expression.to_string(), filter: None, named }]);
        }
        self.expand(expression, expand, &names, max_staleness).await
    }

    async fn expand(
        &self,
        expression: &str,
        expand: &Expand,
        names: &Names,
        max_staleness: Duration,
    ) -> Result<Vec<Target>> {
        let Names { aliases, streams } = names;
        let expression = if expression.is_empty() { "_all" } else { expression };
        // Commas at the end mean nothing, unless there is nothing else.
        let expression = match expression.trim_end_matches(',') {
            "" => expression,
            names => names,
        };
        if expression.split(',').count() > MAX_PARTS {
            return Err(Error::invalid(format!("more than {MAX_PARTS} names in one index expression")));
        }
        // Names as they were given, and the indexes that patterns matched.
        let mut chosen: Ordered<Reached<'_>> = Ordered::new();
        for part in expression.split(',') {
            if part.is_empty() {
                return Err(invalid_name("", "expression cannot be empty"));
            }
            let (exclude, part) = match part.strip_prefix('-') {
                Some(part) => (true, part),
                None => (false, part),
            };
            if !expand.rows {
                check_plain(part)?;
            }
            let (part, row) = row_of(part)?;
            let name = date_name(part, now_ms())?;
            let is_all = part == "_all" && (expression == "_all" || row == Row::Failures);
            let name = if is_all { Cow::Borrowed("*") } else { name };
            if !name.contains('*') {
                let full = match row {
                    Row::Data => Cow::Borrowed(&*name),
                    Row::Failures => Cow::Owned(format!("{name}{FAILURES}")),
                };
                if exclude {
                    chosen.remove(&full);
                    continue;
                }
                if name.starts_with('_') {
                    return Err(invalid_name(&name, "must not start with '_'."));
                }
                if !expand.streams && streams.get(&name).is_some() {
                    match expand.ignore_unavailable {
                        true => continue,
                        false => return Err(is_a_stream(&name)),
                    }
                }
                if !expand.aliases && !aliases.members(&name).is_empty() {
                    // While one takes the place of an index there are both.
                    match self.manifest(&name, max_staleness).await {
                        Ok(_) => chosen.entry(&name).itself(true),
                        Err(Error::NotFound(_)) if expand.ignore_unavailable => {}
                        Err(Error::NotFound(_)) if self.exists(&name, names, max_staleness).await? => {
                            return Err(is_an_alias(&name));
                        }
                        Err(e) => return Err(e),
                    }
                    continue;
                }
                let there = self.exists(&name, names, max_staleness).await?;
                // Only data streams have failures.
                let has_row = row == Row::Data || names.has_streams(&name);
                if there && has_row {
                    chosen.entry(&full).named = true;
                } else if !expand.ignore_unavailable {
                    return Err(missing(if there { &full } else { &name }));
                }
                continue;
            }
            if !expand.open && !expand.closed {
                match expand.ignore_unavailable {
                    true => continue,
                    false => return Err(missing(&name)),
                }
            }
            let matching = self.matching(&name, row, expand, names, max_staleness).await?;
            if matching.is_empty() && !expand.allow_no_indices {
                return Err(missing(&name));
            }
            for (index, via) in matching {
                match via {
                    _ if exclude => chosen.remove(&index),
                    None => chosen.entry(&index).itself(false),
                    Some(alias) => chosen.entry(&index).through(alias, false),
                }
            }
        }
        // What was given by name may be an alias or a data stream, and is
        // still to be told apart.
        let mut found: Ordered<Reached<'_>> = Ordered::new();
        for (name, reached) in chosen.into_iter() {
            let (plain, row) = match name.strip_suffix(FAILURES) {
                Some(plain) => (plain, Row::Failures),
                None => (&*name, Row::Data),
            };
            let reaches = if reached.named { names.indexes_of(plain, row, expand) } else { Vec::new() };
            for reach in &reaches {
                if self.is_live(reach.index, reach.uuid, max_staleness).await? {
                    let (entry, named) = (found.entry(reach.index), !expand.ignore_unavailable);
                    match reach.via {
                        Some(alias) => entry.through(alias, named),
                        None => entry.itself(named),
                    }
                }
            }
            if reaches.is_empty() && row == Row::Data {
                let entry = found.entry(&name);
                entry.whole |= reached.whole || reached.named;
                entry.filters.extend(reached.filters);
                entry.named |= reached.named && !expand.ignore_unavailable;
            }
        }
        let targets: Vec<Target> = found
            .into_iter()
            .map(|(index, reached)| Target { index, filter: reached.filter(), named: reached.named })
            .collect();
        if targets.is_empty() && !expand.allow_no_indices {
            return Err(missing(expression));
        }
        Ok(targets)
    }

    /// Whether this is an alias of something that is still there.
    pub async fn is_alias(&self, name: &str, max_staleness: Duration) -> Result<bool> {
        let names = self.names(max_staleness).await?;
        for member in names.aliases.members(name) {
            if names.stream_of(member).is_some()
                || self.is_live(&member.index, &member.uuid, max_staleness).await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn exists(&self, name: &str, names: &Names, max_staleness: Duration) -> Result<bool> {
        if names.streams.get(name).is_some() {
            return Ok(true);
        }
        for reach in names.indexes_of(name, Row::Data, &Expand::EVERYTHING) {
            if self.is_live(reach.index, reach.uuid, max_staleness).await? {
                return Ok(true);
            }
        }
        match self.manifest(name, max_staleness).await {
            // One that cannot be read exists all the same.
            Ok(_) | Err(Error::Internal(_)) => Ok(true),
            Err(Error::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether an index known by another name is still there.
    async fn is_live(&self, index: &str, uuid: &str, max_staleness: Duration) -> Result<bool> {
        match self.manifest(index, max_staleness).await {
            Ok(manifest) => Ok(manifest.uuid == uuid),
            Err(Error::Internal(_)) => Ok(true),
            Err(Error::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The indexes with a name, or an alias or a data stream, that matches a
    /// pattern, and in the case of an alias that.
    async fn matching<'a>(
        &self,
        pattern: &str,
        row: Row,
        expand: &Expand,
        names: &'a Names,
        max_staleness: Duration,
    ) -> Result<Vec<(String, Option<&'a Alias>)>> {
        let shown = |name: &str, hidden: bool| expand.hidden || may_match(pattern, name, hidden);
        let mut out = Vec::new();
        let indexes = if row == Row::Data { self.index_names().await? } else { Arc::default() };
        for name in indexes.iter().filter(|name| matches(pattern, name)) {
            let (is_closed, hidden) = match self.manifest(name, max_staleness).await {
                Ok(manifest) => (manifest.config.closed, manifest.config.is_hidden()),
                // Whoever asked should hear about it.
                Err(Error::Internal(_)) => (false, false),
                // Deleted since the listing.
                Err(Error::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            if (if is_closed { expand.closed } else { expand.open }) && shown(name, hidden) {
                out.push((name.clone(), None));
            }
        }
        let mut reaches = Vec::new();
        if expand.aliases {
            for (name, members) in names.aliases.iter().filter(|(name, _)| matches(pattern, name)) {
                let members =
                    members.iter().filter(|member| shown(name, member.alias.is_hidden == Some(true)));
                members.for_each(|member| names.add_member(member, row, expand, &mut reaches));
            }
        }
        if expand.streams {
            let matching = names.streams.iter().filter(|(name, _)| matches(pattern, name));
            let streams = matching.filter(|(name, stream)| shown(name, stream.hidden));
            streams.for_each(|(_, stream)| reaches.extend(Reach::of(stream, row, None)));
        }
        for Reach { index, uuid, via } in reaches {
            let is_closed = match self.manifest(index, max_staleness).await {
                Ok(manifest) if manifest.uuid != uuid => continue,
                Ok(manifest) => manifest.config.closed,
                Err(Error::Internal(_)) => false,
                Err(Error::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            if if is_closed { expand.closed } else { expand.open } {
                out.push((index.to_string(), via));
            }
        }
        Ok(out)
    }

    /// The manifest of an index a request means. `None` if there is nothing
    /// to be done about it: it was not asked for by name, and has been
    /// deleted or closed in the meantime.
    pub async fn manifest_of(
        &self,
        target: &Target,
        expand: &Expand,
        max_staleness: Duration,
    ) -> Result<Option<Arc<Manifest>>> {
        match self.manifest(&target.index, max_staleness).await {
            Ok(manifest) if manifest.config.closed && expand.open_only => match target.named || expand.closed
            {
                true if !expand.ignore_unavailable => manifest.check(Access::Read).map(|()| None),
                _ => Ok(None),
            },
            Ok(manifest) => Ok(Some(manifest)),
            Err(Error::NotFound(_)) if !target.named => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The manifests of all indexes an expression means.
    pub async fn find(
        &self,
        expression: &str,
        expand: &Expand,
        max_staleness: Duration,
    ) -> Result<Vec<Arc<Manifest>>> {
        let mut out = Vec::new();
        for target in self.resolve(expression, expand, max_staleness).await? {
            out.extend(self.manifest_of(&target, expand, max_staleness).await?);
        }
        Ok(out)
    }

    /// The one index in which documents of this name are looked up by id.
    pub async fn index_to_read<'a>(&self, name: &'a str, max_staleness: Duration) -> Result<Cow<'a, str>> {
        check_plain(name)?;
        let name = date_name(name, now_ms())?;
        let names = self.names(max_staleness).await?;
        if names.is_unknown(&name) {
            return Ok(name);
        }
        if names.streams.get(&name).is_some() {
            return Err(is_a_stream(&name));
        }
        let mut live = Vec::new();
        for reach in names.indexes_of(&name, Row::Data, &Expand::EVERYTHING) {
            if self.is_live(reach.index, reach.uuid, max_staleness).await? {
                live.push(reach.index);
            }
        }
        match live.as_slice() {
            [] => Ok(name),
            [index] => Ok(Cow::Owned(index.to_string())),
            several => Err(Error::invalid(format!(
                "alias [{name}] has more than one index associated with it [{}], can't execute a single index \
                 op",
                several.join(", ")
            ))),
        }
    }

    /// What the alias of this name has its documents routed by, if there is
    /// such an alias and it says so.
    pub async fn routing_of(&self, name: &str, max_staleness: Duration) -> Result<Option<String>> {
        let name = date_name(name, now_ms())?;
        let names = self.names(max_staleness).await?;
        for member in names.aliases.members(&name) {
            if let Some(routing) = routing_by(member)
                && self.is_live(&member.index, &member.uuid, max_staleness).await?
            {
                return Ok(Some(routing.clone()));
            }
        }
        Ok(None)
    }

    /// Where documents written under this name go to. If the name is that of
    /// an index this need not exist. With `require_alias` it must be an
    /// alias.
    pub async fn index_to_write<'a>(
        &self,
        name: &'a str,
        require_alias: bool,
        max_staleness: Duration,
    ) -> Result<Destination<'a>> {
        let name = date_name(name, now_ms())?;
        let names = self.names(max_staleness).await?;
        let mut live = Vec::new();
        for member in names.aliases.members(&name) {
            if names.stream_of(member).is_some()
                || self.is_live(&member.index, &member.uuid, max_staleness).await?
            {
                live.push(member);
            }
        }
        let chosen = match live.as_slice() {
            [] if require_alias => {
                let reason = format!(
                    "no such index [{name}] and [require_alias] request flag is [true] and [{name}] is not an \
                     alias"
                );
                return Err(Problem::new(404, "index_not_found_exception", reason)
                    .with("index_uuid", "_na_")
                    .with("index", name.as_ref())
                    .into());
            }
            [] => return Ok(names.destination(name)),
            [only] if only.alias.is_write_index != Some(false) => Some(only),
            several => several.iter().find(|member| member.alias.is_write_index == Some(true)),
        };
        let to = |member: &Member| Destination {
            routing: routing_by(member).cloned(),
            ..names.destination(Cow::Owned(member.index.clone()))
        };
        chosen.map(|member| to(member)).ok_or_else(|| {
            Error::invalid(format!(
                "no write index is defined for alias [{name}]. The write index may be explicitly disabled using \
                 is_write_index=false or the alias points to multiple indices without one being designated as a \
                 write index"
            ))
        })
    }
}

fn routing_by(member: &Member) -> Option<&String> {
    member.alias.index_routing.as_ref().filter(|routing| !routing.is_empty())
}

/// What names stand for, other than indexes of that name.
struct Names {
    aliases: Arc<Aliases>,
    streams: Arc<Streams>,
}

/// An index known by another name.
struct Reach<'a> {
    index: &'a str,
    uuid: &'a str,
    via: Option<&'a Alias>,
}

impl<'a> Reach<'a> {
    fn of(stream: &'a Stream, row: Row, via: Option<&'a Alias>) -> impl Iterator<Item = Self> {
        stream.row(row).iter().map(move |backing| Self { index: &backing.index, uuid: &backing.uuid, via })
    }
}

impl Names {
    /// Whether only an index can have this name.
    fn is_unknown(&self, name: &str) -> bool {
        self.aliases.members(name).is_empty() && self.streams.get(name).is_none()
    }

    /// The data stream that was given an alias, if it is still there.
    fn stream_of(&self, member: &Member) -> Option<&Stream> {
        self.streams.get(&member.index).filter(|stream| stream.id == member.uuid)
    }

    /// Whether this is a data stream or an alias of some.
    fn has_streams(&self, name: &str) -> bool {
        let members = self.aliases.members(name);
        self.streams.get(name).is_some() || members.iter().any(|member| self.stream_of(member).is_some())
    }

    fn add_member<'a>(&'a self, member: &'a Member, row: Row, expand: &Expand, reaches: &mut Vec<Reach<'a>>) {
        match self.stream_of(member) {
            // What the alias asks of documents says nothing about failures:
            // in those the document is only a part.
            Some(stream) if expand.streams => {
                let via = Some(&member.alias).filter(|_| row == Row::Data);
                reaches.extend(Reach::of(stream, row, via));
            }
            Some(_) => {}
            None if row == Row::Failures => {}
            None => {
                let Member { index, uuid, alias } = member;
                reaches.push(Reach { index, uuid, via: Some(alias) });
            }
        }
    }

    /// The indexes that an alias or a data stream stands for. Some may have
    /// been deleted.
    fn indexes_of(&self, name: &str, row: Row, expand: &Expand) -> Vec<Reach<'_>> {
        let mut out = Vec::new();
        if expand.aliases {
            let members = self.aliases.members(name);
            members.iter().for_each(|member| self.add_member(member, row, expand, &mut out));
        }
        if expand.streams {
            out.extend(self.streams.get(name).into_iter().flat_map(|stream| Reach::of(stream, row, None)));
        }
        out
    }

    fn destination<'a>(&self, name: Cow<'a, str>) -> Destination<'a> {
        let within = |name: &str, stream: &Stream, direct| Within {
            stream: name.to_string(),
            direct,
            allow_custom_routing: stream.allow_custom_routing,
            rollover_on_write: stream.rollover_on_write,
        };
        if let Some(stream) = self.streams.get(&name) {
            let index = Cow::Owned(stream.last().index.clone());
            return Destination { index, within: Some(within(&name, stream, false)), routing: None };
        }
        let within = self.streams.of(&name).map(|(stream, about)| within(stream, about, true));
        Destination { index: name, within, routing: None }
    }
}

impl Destination<'_> {
    pub fn into_owned(self) -> Destination<'static> {
        Destination { index: Cow::Owned(self.index.into_owned()), within: self.within, routing: self.routing }
    }
}

/// Where documents go.
#[derive(Debug, Clone, PartialEq)]
pub struct Destination<'a> {
    pub index: Cow<'a, str>,
    /// The data stream that index is part of.
    pub within: Option<Within>,
    /// What the alias they were sent to has all of them routed by.
    pub routing: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Within {
    pub stream: String,
    /// The index was called by its own name.
    pub direct: bool,
    pub allow_custom_routing: bool,
    pub rollover_on_write: bool,
}

fn is_a_stream(name: &str) -> Error {
    Problem::new(404, "index_not_found_exception", format!("no such index [{name}]"))
        .with("resource.type", "index_or_alias")
        .with("excluded_ds", "true")
        .with("resource.id", name)
        .with("index_uuid", "_na_")
        .with("index", name)
        .into()
}

fn parse_error(reason: impl std::fmt::Display) -> Error {
    Problem::bad("parse_exception", reason.to_string()).into()
}

/// The name or the pattern that is meant where only one may be given: with
/// the dates in it, and `*` for `_all`.
pub fn single_name(name: &str, now: u64) -> Result<Cow<'_, str>> {
    if name.is_empty() {
        return Err(invalid_name(name, "expression cannot be empty"));
    }
    let name = if name == "_all" { Cow::Borrowed("*") } else { date_name(name, now)? };
    if name.starts_with('_') {
        return Err(invalid_name(&name, "must not start with '_'."));
    }
    Ok(name)
}

/// Whether a pattern may stand for a name. Those that are hidden it only
/// finds if it begins with a dot as they do.
pub fn may_match(pattern: &str, name: &str, is_hidden: bool) -> bool {
    !is_hidden || (pattern.starts_with('.') && name.starts_with('.'))
}

/// `<logs-{now/d}>` as the name it stands for at `now`: braces hold date
/// math, and in braces of its own how the date is written, with a time zone
/// after `|`. Any other name is returned as it is.
pub fn date_name(name: &str, now: u64) -> Result<Cow<'_, str>> {
    let Some(inner) = name.strip_prefix('<').and_then(|name| name.strip_suffix('>')) else {
        return Ok(Cow::Borrowed(name));
    };
    let refuse = |why: String| parse_error(format!("invalid dynamic name expression [{inner}>]. {why}"));
    let (mut out, mut math) = (String::new(), String::new());
    let (mut depth, mut escaped) = (0, false);
    for (at, c) in inner.char_indices() {
        let into = if depth == 0 { &mut out } else { &mut math };
        match c {
            _ if escaped => {
                into.push(c);
                escaped = false;
            }
            '\\' => escaped = true,
            '{' if depth == 0 => depth = 1,
            '{' if depth == 1 => {
                into.push(c);
                depth = 2;
            }
            '{' => return Err(refuse(format!("invalid character in placeholder at position [{at}]"))),
            '}' if depth == 2 => {
                into.push(c);
                depth = 1;
            }
            '}' if depth == 1 => {
                out.push_str(&date_of(&math, now)?);
                math.clear();
                depth = 0;
            }
            '}' => {
                return Err(refuse(format!(
                    "invalid character at position [{at}]. `{{` and `}}` are reserved characters and should be \
                     escaped when used as part of the index name using `\\` (e.g. `\\{{text\\}}`)"
                )));
            }
            c => into.push(c),
        }
    }
    if depth > 0 {
        return Err(refuse("date math placeholder is open ended".into()));
    }
    if out.is_empty() {
        return Err(parse_error("nothing captured"));
    }
    Ok(Cow::Owned(out))
}

fn date_of(placeholder: &str, now: u64) -> Result<String> {
    let invalid = |e: DateError| Error::invalid(e.to_string());
    let (math, format) = match placeholder.split_once('{') {
        None => (placeholder, None),
        Some((math, format)) => (math, format.strip_suffix('}')),
    };
    if format.is_some_and(str::is_empty) {
        let reason = format!("invalid dynamic name expression [{placeholder}]. missing date format");
        return Err(parse_error(reason));
    }
    let (pattern, zone) = match format {
        None => ("uuuu.MM.dd", None),
        Some(format) => match format.split_once('|') {
            None => (format, None),
            Some((pattern, zone)) => (pattern, Some(TimeZone::parse(zone).map_err(invalid)?)),
        },
    };
    let format = DateFormat::parse_pattern(pattern).map_err(invalid)?;
    let now = i128::from(now) * 1_000_000;
    let moment = format.date_math(math, now, zone.as_ref(), false).map_err(parse_error)?;
    format.format(moment, zone.as_ref()).map_err(invalid)
}

/// The aliases of each index, for those that show them.
pub fn aliases_of(aliases: &Aliases, manifest: &Manifest) -> BTreeMap<String, Alias> {
    let of_index = aliases.of(&manifest.config.name, &manifest.uuid);
    of_index.map(|(name, alias)| (name.to_string(), alias.clone())).collect()
}

#[cfg(test)]
mod tests {
    use ruskdb_common::IndexConfig;
    use ruskdb_storage::{Storage, StorageOptions};

    use super::*;
    use crate::aliases::Change;
    use crate::streams::Backing;

    const FRESH: Duration = Duration::ZERO;

    async fn metastore(indexes: &[(&str, bool, bool)]) -> Metastore {
        let store = Metastore::new(Storage::from_uri("memory://", StorageOptions::default()).unwrap());
        for (name, closed, hidden) in indexes {
            let mut config = IndexConfig { name: name.to_string(), closed: *closed, ..Default::default() };
            if *hidden {
                config.settings.insert("hidden".into(), "true".into());
            }
            store.create_index(config).await.unwrap();
        }
        store
    }

    async fn alias(store: &Metastore, index: &str, name: &str, options: Value) {
        let uuid = store.refresh(index).await.unwrap().uuid.clone();
        let alias: Alias = serde_json::from_value(options).unwrap();
        let add = Change::Add { index: index.into(), uuid, name: name.into(), alias };
        store.registry().update(|aliases: &mut Aliases| aliases.change([add.clone()])).await.unwrap();
    }

    /// Indexes as the reference server names them, with `?` after those
    /// that are filtered, or the type of the error.
    async fn found(store: &Metastore, expression: &str, expand: Expand) -> String {
        let show =
            |target: &Target| format!("{}{}", target.index, if target.filter.is_some() { "?" } else { "" });
        match store.resolve(expression, &expand, FRESH).await {
            Ok(targets) => {
                let mut names: Vec<String> = Vec::new();
                for target in &targets {
                    match store.manifest_of(target, &expand, FRESH).await {
                        Ok(Some(_)) => names.push(show(target)),
                        Ok(None) => {}
                        Err(e) => return e.to_string(),
                    }
                }
                names.sort();
                names.join(" ")
            }
            Err(e) => e.to_string(),
        }
    }

    /// Checked against Elasticsearch 9.6, which gives the same for all of it.
    #[tokio::test]
    async fn expressions() {
        let store =
            metastore(&[("a", false, false), ("b", false, false), ("c", true, false), ("h", false, true)]);
        let store = store.await;
        for index in ["a", "b"] {
            alias(&store, index, "both", json!({})).await;
        }
        alias(&store, "a", "some", json!({ "filter": { "term": { "x": 1 } } })).await;
        alias(&store, "b", "secret", json!({ "is_hidden": true })).await;
        let documents = Expand::DOCUMENTS;
        for (expression, expected) in [
            ("a", "a"),
            ("*", "a b"),
            ("_all", "a b"),
            ("a,-a", ""),
            ("-a", ""),
            ("*,-a", "b"),
            ("a,*,-a", "b"),
            ("*,-z", "a b"),
            ("z", "index [z] not found"),
            ("a,z*,z", "index [z] not found"),
            ("a,c,z", "index [z] not found"),
            ("z*", ""),
            ("both", "a b"),
            ("bo*", "a b"),
            ("both,-a", "a b"),
            ("bo*,-a", "b"),
            ("both,-both", ""),
            ("both,-bo*", "a b"),
            ("some", "a?"),
            ("so*", "a?"),
            ("some,-a", "a?"),
            ("some,a", "a"),
            ("some,both", "a b"),
            ("so*,both", "a b"),
            ("*,-some", "a b"),
            ("c", "closed"),
            ("a,c", "closed"),
            ("h", "h"),
            ("h*", ""),
            ("secret", "b"),
            ("sec*", ""),
            ("a,,", "a"),
            ("a,,b", "Invalid index name [], expression cannot be empty"),
            (",a", "Invalid index name [], expression cannot be empty"),
            ("_x", "Invalid index name [_x], must not start with '_'."),
        ] {
            assert_eq!(found(&store, expression, documents).await, expected, "{expression}");
        }
        let with = |change: fn(&mut Expand)| {
            let mut expand = documents;
            change(&mut expand);
            expand
        };
        let lenient = with(|e| e.ignore_unavailable = true);
        let strict = with(|e| e.allow_no_indices = false);
        let none = with(|e| e.open = false);
        let closed = with(|e| (e.open, e.closed) = (false, true));
        for (expand, expression, expected) in [
            (lenient, "z", ""),
            (lenient, "c", ""),
            (lenient, "a,c,z", "a"),
            (strict, "z*", "index [z*] not found"),
            (strict, "a,z*", "index [z*] not found"),
            (strict, "*", "a b"),
            (none, "*", "index [*] not found"),
            (none, "a", "a"),
            (closed, "*", "closed"),
            (closed, "h*", ""),
            (with(|e| e.hidden = true), "*", "a b h"),
            (with(|e| e.hidden = true), "sec*", "b"),
            (Expand::INDEXES, "c", "c"),
            (Expand::INDEXES, "*", "a b"),
            (Expand::EVERYTHING, "*", "a b c h"),
        ] {
            assert_eq!(found(&store, expression, expand).await, expected, "{expression} {expand:?}");
        }
        for (expression, expected) in [
            ("a", "a"),
            ("*", "a b"),
            ("bo*", "index [bo*] not found"),
            ("z*", "index [z*] not found"),
            ("both", "The provided expression [both] matches an alias"),
            ("a,both", "The provided expression [both] matches an alias"),
        ] {
            let found = found(&store, expression, Expand::EXACTLY).await;
            assert!(found.starts_with(expected), "{expression}: {found}");
        }
        let many = vec!["*"; MAX_PARTS + 1].join(",");
        assert!(found(&store, &many, documents).await.contains("more than"));
    }

    #[tokio::test]
    async fn filters_of_several_aliases_add_up() {
        let store = metastore(&[("a", false, false)]).await;
        let filter = |n: u32| json!({ "filter": { "term": { "n": n } } });
        for (name, n) in [("one", 1), ("same", 1), ("two", 2)] {
            alias(&store, "a", name, filter(n)).await;
        }
        let resolve = async |expression| store.resolve(expression, &Expand::DOCUMENTS, FRESH).await.unwrap();
        let [target] = resolve("one,same").await.try_into().unwrap();
        assert_eq!(target.filter.as_deref(), Some(&filter(1)["filter"]));
        let [target] = resolve("one,t*").await.try_into().unwrap();
        let either = json!({ "bool": { "should": [filter(1)["filter"], filter(2)["filter"]] } });
        assert_eq!(target.filter.as_deref(), Some(&either));
        assert_eq!(resolve("one,a").await[0].filter, None);
    }

    #[tokio::test]
    async fn data_streams() {
        let hidden = ["s-1", "s-2", "t-1", "f-1"].map(|name| (name, false, true));
        let store = metastore(&[&[("a", false, false)][..], &hidden].concat()).await;
        let backing = async |index: &str| Backing::of(&store.manifest(index, FRESH).await.unwrap());
        let gone = Backing { index: "s-0".into(), uuid: "gone".into(), ended_at_ms: None };
        let of_s = vec![gone, backing("s-1").await, backing("s-2").await];
        for (name, indexes, hidden) in [("s", of_s, false), ("t", vec![backing("t-1").await], true)] {
            let stream = Stream {
                id: format!("{name}-id"),
                generation: 2,
                indexes,
                hidden,
                allow_custom_routing: false,
                rollover_on_write: false,
                own: Default::default(),
                lifecycle: None,
                failures: Default::default(),
            };
            let create = |streams: &mut Streams| streams.create(name, stream.clone());
            store.registry().update(create).await.unwrap();
        }
        for (expression, expected) in [
            ("s", "s-1 s-2"),
            ("s,s-1", "s-1 s-2"),
            ("*", "a s-1 s-2"),
            // As with aliases, only what has that name is left out.
            ("*,-s", "a s-1 s-2"),
            ("*,-s*", "a"),
            ("s*,-s-1", "s-2"),
            ("t", "t-1"),
            ("t*", ""),
        ] {
            assert_eq!(found(&store, expression, Expand::DOCUMENTS).await, expected, "{expression}");
        }
        assert_eq!(found(&store, "t*", Expand { hidden: true, ..Expand::DOCUMENTS }).await, "t-1");
        assert_eq!(found(&store, "s*,a", Expand::EXACTLY).await, "index [s*] not found");
        assert_eq!(found(&store, "s", Expand::EXACTLY).await, "no such index [s]");

        // Aliases of streams, by the id the stream has.
        let add = |index: &str, uuid: &str, name: &str, options: Value| Change::Add {
            index: index.into(),
            uuid: uuid.into(),
            name: name.into(),
            alias: serde_json::from_value(options).unwrap(),
        };
        let change = async |changes: Vec<Change>| {
            store.change_names(|aliases, _| aliases.change(changes.clone())).await.map_err(|e| e.to_string())
        };
        let filter = json!({ "term": { "k": 1 } });
        change(vec![add("s", "earlier", "old", json!({}))]).await.unwrap();
        assert_eq!(found(&store, "old", Expand::DOCUMENTS).await, "index [old] not found");
        change(vec![
            add("s", "s-id", "both", json!({ "filter": filter })),
            add("t", "t-id", "both", json!({ "is_write_index": true })),
        ])
        .await
        .unwrap();
        assert_eq!(found(&store, "both", Expand::DOCUMENTS).await, "s-1? s-2? t-1");
        let a = store.manifest("a", FRESH).await.unwrap();
        let mixed = change(vec![add("a", &a.uuid, "both", json!({}))]).await.unwrap_err();
        assert!(mixed.contains("have the same name (both)"), "{mixed}");
        let taken = change(vec![add("a", &a.uuid, "s", json!({}))]).await.unwrap_err();
        assert!(taken.contains("a data stream exists"), "{taken}");

        // New documents go to the last index.
        for (name, index, within) in [
            ("s", "s-2", Some(("s", false))),
            ("both", "t-1", Some(("t", false))),
            ("s-1", "s-1", Some(("s", true))),
            ("a", "a", None),
        ] {
            let to = store.index_to_write(name, false, FRESH).await.unwrap();
            assert_eq!(to.index, index);
            assert_eq!(to.within.as_ref().map(|within| (within.stream.as_str(), within.direct)), within);
        }
        assert!(store.index_to_read("s", FRESH).await.is_err());
        assert_eq!(store.index_to_read("s-1", FRESH).await.unwrap(), "s-1");

        // What a stream could not take is found if it is asked for.
        let first = backing("f-1").await;
        let keep =
            |streams: &mut Streams| streams.move_on("s", crate::Row::Failures, None, first.clone(), 3, None);
        store.registry().update(keep).await.unwrap();
        for (expression, expected) in [
            ("s", "s-1 s-2"),
            ("s::data", "s-1 s-2"),
            ("s::failures", "f-1"),
            ("s,s::failures", "f-1 s-1 s-2"),
            ("both::failures", "f-1"),
            ("*::failures", "f-1"),
            ("_all::failures", "f-1"),
            ("*,*::failures,-a", "f-1 s-1 s-2 t-1"),
            ("s*,s*::failures,-s*::failures", "s-1 s-2"),
            ("a::data", "a"),
            ("a::failures", "index [a::failures] not found"),
            ("x::failures", "index [x] not found"),
            // None so far.
            ("t::failures", ""),
        ] {
            assert_eq!(found(&store, expression, Expand::DOCUMENTS).await, expected, "{expression}");
        }
        for (expression, why) in [
            ("s::x", "[x] is not a recognized selector"),
            ("s::data::failures", "only one :: separator is allowed"),
            ("s::", "[] is not a recognized selector"),
        ] {
            let refused = found(&store, expression, Expand::DOCUMENTS).await;
            assert!(refused.contains(why), "{expression}: {refused}");
        }
        let refused = found(&store, "f-1::data", Expand::EXACTLY).await;
        assert!(refused.contains("not supported in this context"), "{refused}");
        assert!(store.index_to_read("s::failures", FRESH).await.is_err());
    }

    #[tokio::test]
    async fn an_alias_ends_with_its_index() {
        let store = metastore(&[("a", false, false), ("b", false, false)]).await;
        for index in ["a", "b"] {
            alias(&store, index, "x", json!({})).await;
        }
        store.delete_index("a").await.unwrap();
        assert_eq!(found(&store, "x", Expand::DOCUMENTS).await, "b");
        // Another index of that name has never been given the alias.
        store.create_index(IndexConfig { name: "a".into(), ..Default::default() }).await.unwrap();
        assert_eq!(found(&store, "x", Expand::DOCUMENTS).await, "b");
        assert_eq!(store.index_to_read("x", FRESH).await.unwrap(), "b");
        store.delete_index("b").await.unwrap();
        assert_eq!(found(&store, "x", Expand::DOCUMENTS).await, "index [x] not found");
    }

    #[tokio::test]
    async fn single_documents_through_an_alias() {
        let store = metastore(&[("a", false, false), ("b", false, false)]).await;
        alias(&store, "a", "one", json!({ "filter": { "term": { "x": 1 } } })).await;
        alias(&store, "a", "read-only", json!({ "is_write_index": false })).await;
        for index in ["a", "b"] {
            alias(&store, index, "both", json!({})).await;
            alias(&store, index, "current", json!({ "is_write_index": index == "b" })).await;
        }
        let read = async |name| store.index_to_read(name, FRESH).await.map(Cow::into_owned);
        let write =
            async |name| store.index_to_write(name, false, FRESH).await.map(|to| to.index.into_owned());
        assert_eq!(read("one").await.unwrap(), "a");
        assert_eq!(read("new").await.unwrap(), "new");
        assert!(read("both").await.unwrap_err().to_string().contains("[a, b], can't execute"));
        assert_eq!(write("one").await.unwrap(), "a");
        assert_eq!(write("current").await.unwrap(), "b");
        assert_eq!(write("new").await.unwrap(), "new");
        for name in ["both", "read-only"] {
            assert!(
                write(name).await.unwrap_err().to_string().contains("no write index is defined"),
                "{name}"
            );
        }
        assert_eq!(store.index_to_write("one", true, FRESH).await.unwrap().index, "a");
        for name in ["a", "new"] {
            let refused = store.index_to_write(name, true, FRESH).await.unwrap_err();
            assert!(refused.to_string().contains("is not an alias"), "{refused}");
        }
    }

    #[tokio::test]
    async fn a_plain_name_costs_no_request() {
        let store = metastore(&[("a", false, false)]).await;
        let long = Duration::from_secs(60);
        store.resolve("a", &Expand::DOCUMENTS, long).await.unwrap();
        let before = store.storage.stats();
        for _ in 0..10 {
            let targets = store.resolve("a", &Expand::DOCUMENTS, long).await.unwrap();
            store.manifest_of(&targets[0], &Expand::DOCUMENTS, long).await.unwrap();
        }
        let after = store.storage.stats();
        assert_eq!((after.gets, after.lists), (before.gets, before.lists));
    }

    #[test]
    fn names_with_dates() {
        // 2026-12-25T23:30:00Z
        let now = 1_798_241_400_000;
        for (name, expected) in [
            ("logs", "logs"),
            ("<logs", "<logs"),
            ("<logs>", "logs"),
            ("<x-{now/d}>", "x-2026.12.25"),
            ("<x-{now/M{yyyy.MM}}>", "x-2026.12"),
            ("<x-{now/d{yyyy.MM.dd|+12:00}}>", "x-2026.12.26"),
            ("<x-{now}-y-{now/M-1M}>", "x-2026.12.25-y-2026.11.01"),
            (r"<x-\{a\}-{now/d}>", "x-{a}-2026.12.25"),
            ("<x-{2022-12-31||/d{yyyy-MM-dd}}>", "x-2022-12-31"),
            ("<x-{now/d}*>", "x-2026.12.25*"),
        ] {
            assert_eq!(date_name(name, now).unwrap(), expected, "{name}");
        }
        for (name, why) in [
            ("<x-{now/d>", "open ended"),
            ("<x-now/d}>", "invalid character at position [7]"),
            ("<x-{}>", "cannot parse empty datetime"),
            ("<x-{now/d{}}>", "missing date format"),
            ("<x-{foo}>", "failed to parse date field [foo]"),
            ("<>", "nothing captured"),
            ("<x-{now/d{yyyy|Foo/Bar}}>", "Foo/Bar"),
            ("<x-{now/d{yyyy{x}}}>", "invalid character in placeholder"),
        ] {
            let error = date_name(name, now).unwrap_err().to_string();
            assert!(error.contains(why), "{name}: {error}");
        }
    }

    #[test]
    fn patterns() {
        for (pattern, name) in [("*", "a"), ("a*", "a"), ("*-x-*", "a-x-b"), ("a*b*c", "a1b2c"), ("ab", "ab")]
        {
            assert!(matches(pattern, name), "{pattern} {name}");
        }
        for (pattern, name) in [("a*", "ba"), ("*-x-*", "a-x"), ("a*b*c", "acb"), ("ab", "abc"), ("a*a", "a")]
        {
            assert!(!matches(pattern, name), "{pattern} {name}");
        }
    }
}
