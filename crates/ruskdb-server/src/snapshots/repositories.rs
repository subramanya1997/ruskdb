//! Repositories for snapshots: what the cluster knows about them, and those
//! that this node has opened.
//!
//! What is kept is what users have written, and nothing that is secret is
//! ever taken from them: a node goes to a bucket with the credentials that it
//! was started with, or not at all. Where repositories may be is up to the
//! operator, see [`Allowed`](ruskdb_snapshots::Allowed).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result, flag_text};
use ruskdb_metastore::Section;
use ruskdb_metastore::names::matches;
use ruskdb_snapshots::{Allowed, Id, Location, Patience, Repository, Terms};
use ruskdb_storage::Pace;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Node;
use crate::units::parse_size;

/// Repositories that a cluster may have.
const MOST: usize = 500;
/// Snapshots in one, if it does not say.
const USUAL_SNAPSHOTS: usize = 500;
/// More than that may say; the catalogue has to be read and written whole.
const MOST_SNAPSHOTS: usize = 20_000;

/// Types that Elasticsearch has and that are not here.
const OTHER_TYPES: [&str; 5] = ["azure", "gcs", "hdfs", "source", "url"];

/// Settings that every type has.
const SHARED: [&str; 7] = [
    "chunk_size",
    "compress",
    "max_number_of_snapshots",
    "max_restore_bytes_per_sec",
    "max_snapshot_bytes_per_sec",
    "read_only",
    "readonly",
];
const OF_FOLDERS: [&str; 1] = ["location"];
const OF_BUCKETS: [&str; 5] = ["base_path", "bucket", "buffer_size", "canned_acl", "client"];
/// Those of buckets that are up to the operator, or that a store would do
/// something about that is not asked of it here.
const NOT_OF_BUCKETS: [&str; 7] = [
    "data_storage_class",
    "endpoint",
    "metadata_storage_class",
    "protocol",
    "region",
    "server_side_encryption",
    "storage_class",
];

/// Parts of names under which people send credentials.
const SECRETS: [&str; 7] = ["access_key", "account", "credential", "password", "sas", "secret", "token"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Definition {
    #[serde(rename = "type")]
    pub kind: String,
    /// By their full names, as they were written.
    pub settings: BTreeMap<String, String>,
    /// Another one whenever a repository is registered that was not there. In
    /// between somebody may have emptied its place, so what a node remembers
    /// of one is good for no other.
    #[serde(default)]
    registration: String,
}

/// The repositories of the cluster.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Repositories(pub BTreeMap<String, Definition>);

impl Section for Repositories {
    const NAME: &'static str = "repositories";
}

pub(crate) fn missing(name: &str) -> Error {
    Problem::new(404, "repository_missing_exception", format!("[{name}] missing")).into()
}

pub(crate) fn unusable(name: &str, why: &str) -> Problem {
    Problem::new(500, "repository_exception", format!("[{name}] {why}"))
}

impl Repositories {
    /// Those that a list of names and patterns stands for. A name that is
    /// not there is an error, a pattern may match nothing. What has a `-`
    /// before it is taken out of what patterns have matched.
    pub fn select(&self, expression: &str) -> Result<Vec<(&String, &Definition)>> {
        let mut wanted = expression.split(',').map(str::trim).filter(|name| !name.is_empty()).peekable();
        if wanted.peek().is_none() {
            return Ok(self.0.iter().collect());
        }
        let mut chosen = BTreeSet::new();
        let mut had_pattern = false;
        for name in wanted {
            // After a pattern: before one it can only be a name.
            if let Some(name) = name.strip_prefix('-').filter(|_| had_pattern) {
                chosen.retain(|chosen: &&String| !matches(name, chosen));
            } else if name == "_all" || name.contains('*') {
                had_pattern = true;
                chosen.extend(self.0.keys().filter(|there| name == "_all" || matches(name, there)));
            } else {
                chosen.insert(self.0.get_key_value(name).ok_or_else(|| missing(name))?.0);
            }
        }
        Ok(self.0.iter().filter(|(name, _)| chosen.contains(name)).collect())
    }
}

/// Names become part of paths of requests, and nothing else.
fn check_name(name: &str) -> Result<()> {
    let why = if name.is_empty() {
        "cannot be empty"
    } else if name.len() > 255 {
        "cannot be longer than 255 bytes"
    } else if name.contains('#') {
        "must not contain '#'"
    } else if name.starts_with('_') && name != "_all" {
        "must not start with '_'"
    } else if name.chars().any(|c| c.is_whitespace() || c.is_control() || r#""*,/<>?\|"#.contains(c)) {
        r#"must not contain the following characters [' ','"','*',',','/','<','>','?','\','|']"#
    } else {
        return Ok(());
    };
    Err(unusable(name, why).into())
}

impl Definition {
    pub fn new(kind: String, settings: BTreeMap<String, String>) -> Self {
        Self { kind, settings, registration: String::new() }
    }

    /// Where it is, if it may be there.
    fn location(&self, allowed: &Allowed) -> Result<Location> {
        match self.kind.as_str() {
            "fs" => allowed.locate_folder(self.setting("location")),
            _ => allowed.locate_bucket(self.setting("bucket"), self.setting("base_path")),
        }
    }

    /// The definition as far as it can be told right or wrong without looking
    /// at the place. If a setting is not one of those that there are, its
    /// value is not repeated: it may be a password.
    pub fn check(&self, name: &str) -> Result<()> {
        let refuse = |why: String| -> Result<()> { Err(Error::invalid(why)) };
        if OTHER_TYPES.contains(&&*self.kind) {
            return refuse(format!(
                "repositories of type [{}] are not supported: there are [fs] and [s3]",
                self.kind
            ));
        }
        let own: &[&str] = match self.kind.as_str() {
            "fs" => &OF_FOLDERS,
            "s3" => &OF_BUCKETS,
            kind => {
                let why = format!("repository type [{kind}] does not exist for project [default]");
                return Err(unusable(name, &why).into());
            }
        };
        for (setting, value) in &self.settings {
            let known = SHARED.contains(&&**setting) || own.contains(&&**setting);
            if !known && SECRETS.iter().any(|secret| setting.to_ascii_lowercase().contains(secret)) {
                return refuse(format!(
                    "setting [{setting}] is not taken from requests: a node uses the credentials that it was \
                     started with"
                ));
            }
            if self.kind == "s3" && NOT_OF_BUCKETS.contains(&&**setting) {
                match (setting.as_str(), value.as_str()) {
                    ("server_side_encryption", "false") => continue,
                    ("storage_class" | "data_storage_class" | "metadata_storage_class", "standard") => {
                        continue;
                    }
                    ("endpoint" | "protocol" | "region", _) => {
                        return refuse(format!(
                            "setting [{setting}] is not taken from requests: it is that of the node"
                        ));
                    }
                    _ => return refuse(format!("setting [{setting}] is not supported yet")),
                }
            }
            if !known {
                return refuse(format!(
                    "unknown setting [{setting}] of a repository of type [{}]",
                    self.kind
                ));
            }
        }
        if self.settings.get("client").is_some_and(|client| client != "default") {
            return refuse(
                "setting [client] can only be [default]: a node has one set of credentials".into(),
            );
        }
        if self.settings.get("canned_acl").is_some_and(|acl| acl != "private") {
            return refuse("setting [canned_acl] can only be [private]".into());
        }
        for sizes in ["chunk_size", "buffer_size"] {
            if let Some(size) = self.settings.get(sizes) {
                parse_size(sizes, size)?;
            }
        }
        if let Some(compress) = self.settings.get("compress") {
            flag_text(compress)?;
        }
        self.terms().map(|_| ())
    }

    pub fn is_readonly(&self) -> Result<bool> {
        let is_on = |name: &str| self.settings.get(name).map_or(Ok(false), |value| flag_text(value));
        Ok(is_on("readonly")? | is_on("read_only")?)
    }

    fn terms(&self) -> Result<Terms> {
        let pace = |name: &str| -> Result<Arc<Pace>> {
            let limit = self.settings.get(name).filter(|value| *value != "-1");
            Ok(Arc::new(Pace::new(limit.map(|value| parse_size(name, value)).transpose()?)))
        };
        let most = match self.settings.get("max_number_of_snapshots") {
            None => USUAL_SNAPSHOTS,
            Some(most) => {
                most.parse().ok().filter(|most| (1..=MOST_SNAPSHOTS).contains(most)).ok_or_else(|| {
                    Error::invalid(format!(
                        "[max_number_of_snapshots] must be between [1] and [{MOST_SNAPSHOTS}]"
                    ))
                })?
            }
        };
        Ok(Terms {
            readonly: self.is_readonly()?,
            most,
            writing: pace("max_snapshot_bytes_per_sec")?,
            reading: pace("max_restore_bytes_per_sec")?,
            patience: Patience::default(),
        })
    }

    fn setting(&self, name: &str) -> &str {
        self.settings.get(name).map_or("", |value| value)
    }
}

/// Repositories that this node has opened, as they were defined then.
#[derive(Default)]
pub(crate) struct Opened(Mutex<HashMap<String, (Definition, Repository)>>);

impl Node {
    pub(crate) async fn repositories(&self, max_staleness: Duration) -> Result<Arc<Repositories>> {
        self.metastore.registry().read(max_staleness).await
    }

    fn allowed_places(&self) -> Result<Allowed> {
        Allowed::new(&self.config.snapshot_folders, &self.config.snapshot_buckets)
    }

    /// Refuses a repository within another one, or around it: each would take
    /// what the other has for its own.
    fn check_apart(&self, name: &str, definition: &Definition, all: &Repositories) -> Result<()> {
        let allowed = self.allowed_places()?;
        // Why it cannot be there is said when it is opened.
        let Ok(own) = definition.location(&allowed) else { return Ok(()) };
        let is_in_the_way = |(other, there): &(&String, &Definition)| {
            *other != name && there.location(&allowed).is_ok_and(|there| own.overlaps(&there))
        };
        let Some((other, _)) = all.0.iter().find(is_in_the_way) else { return Ok(()) };
        let why =
            format!("it would be within repository [{other}], or around it: each needs a place of its own");
        let cause = Problem::bad("illegal_argument_exception", why);
        Err(unusable(name, "failed to create repository").because(cause).into())
    }

    fn open_as_defined(&self, name: &str, definition: &Definition) -> Result<Repository> {
        let allowed = self.allowed_places()?;
        let place = match definition.kind.as_str() {
            "fs" => match definition.setting("location") {
                "" => return Err(Error::invalid("missing location")),
                location => allowed.open_folder(location, &self.storage),
            },
            _ => match definition.setting("bucket") {
                "" => return Err(Error::invalid("No bucket defined for s3 repository")),
                bucket => allowed.open_bucket(bucket, definition.setting("base_path"), &self.storage),
            },
        }?;
        if Allowed::is_beside(&place, &self.storage) {
            tracing::warn!(
                repository = name,
                "this repository is in the bucket that the cluster keeps its data in: snapshots there help against \
                 mistakes, but are lost together with the bucket"
            );
        }
        Ok(Repository::new(name, place, definition.terms()?))
    }

    /// A repository, ready to be used. Opening one does not look whether it
    /// can be reached.
    pub(crate) fn open_repository(&self, name: &str, definition: &Definition) -> Result<Repository> {
        if let Some((known, repository)) = self.opened.0.lock().get(name)
            && known == definition
        {
            return Ok(repository.clone());
        }
        let opened = self.open_as_defined(name, definition).map_err(|error| {
            let why = match error {
                Error::Problem(why) => why,
                error => Problem::bad("illegal_argument_exception", error.to_string()).into(),
            };
            Error::from(unusable(name, "failed to create repository").because(*why))
        })?;
        self.opened.0.lock().insert(name.to_string(), (definition.clone(), opened.clone()));
        Ok(opened)
    }

    pub(crate) async fn repository(&self, name: &str) -> Result<Repository> {
        let known = self.repositories(Duration::ZERO).await?;
        self.open_repository(name, known.0.get(name).ok_or_else(|| missing(name))?)
    }

    /// Refuses to change or to forget a repository that somebody works with.
    async fn check_nobody_uses(&self, name: &str, definition: &Definition) -> Result<()> {
        // One that cannot be reached can still be forgotten.
        let Ok(repository) = self.open_repository(name, definition) else { return Ok(()) };
        let catalogue = match repository.catalogue(Duration::ZERO).await {
            Ok(catalogue) => catalogue,
            Err(error) => {
                tracing::warn!(repository = name, %error, "cannot tell whether a repository is in use");
                return Ok(());
            }
        };
        let mut is_used = catalogue.reading().next().is_some();
        for (id, _) in catalogue.running() {
            is_used |= !repository.seems_dead(id).await?;
        }
        if !is_used {
            return Ok(());
        }
        let why = "trying to modify or unregister repository that is currently used";
        Err(Problem::new(409, "repository_conflict_exception", format!("[{name}] {why}")).into())
    }

    /// Makes a repository known to the cluster, or changes one. What is in
    /// it stays as it is.
    pub(crate) async fn put_repository(
        &self,
        name: &str,
        mut definition: Definition,
        verify: bool,
    ) -> Result<()> {
        check_name(name)?;
        definition.check(name).map_err(|error| match error {
            Error::InvalidRequest(why) => {
                let cause = Problem::bad("illegal_argument_exception", why);
                unusable(name, "failed to create repository").because(cause).into()
            }
            error => error,
        })?;
        let known = self.repositories(Duration::ZERO).await?;
        if let Some(before) = known.0.get(name) {
            definition.registration = before.registration.clone();
            if *before != definition {
                self.check_nobody_uses(name, before).await?;
            }
        } else {
            definition.registration = Id::new().to_string();
        }
        self.check_apart(name, &definition, &known)?;
        let repository = self.open_repository(name, &definition)?;
        if verify {
            repository.verify().await?;
        }
        let stored = self.metastore.registry().update(|all: &mut Repositories| {
            if all.0.len() >= MOST && !all.0.contains_key(name) {
                return Err(Error::invalid(format!(
                    "there are {MOST} repositories, and no more can be added"
                )));
            }
            self.check_apart(name, &definition, all)?;
            all.0.insert(name.to_string(), definition.clone());
            Ok(())
        });
        stored.await?;
        tracing::info!(repository = name, kind = definition.kind, "repository registered");
        Ok(())
    }

    /// Forgets repositories. What is in them stays.
    pub(crate) async fn delete_repositories(&self, expression: &str) -> Result<()> {
        let known = self.repositories(Duration::ZERO).await?;
        // Whoever only looks may leave out the names, and means all.
        if expression.split(',').all(|name| name.trim().is_empty()) {
            return Err(missing(expression));
        }
        let chosen = known.select(expression)?;
        if chosen.is_empty() && !["_all", "*"].contains(&expression) {
            return Err(missing(expression));
        }
        for (name, definition) in &chosen {
            self.check_nobody_uses(name, definition).await?;
        }
        let names: Vec<&String> = chosen.into_iter().map(|(name, _)| name).collect();
        let forgotten = self.metastore.registry().update(|all: &mut Repositories| {
            all.0.retain(|name, _| !names.contains(&name));
            Ok(())
        });
        forgotten.await?;
        self.opened.0.lock().retain(|name, _| !names.contains(&name));
        tracing::info!(?names, "repositories forgotten");
        Ok(())
    }

    /// How long this node has held itself back to keep to the limits of a
    /// repository, on the way there and back.
    pub(crate) fn repository_waits(&self, name: &str) -> Value {
        let opened = self.opened.0.lock();
        let (writing, reading) = opened.get(name).map_or((0, 0), |(_, repository)| {
            let terms = repository.terms();
            (terms.writing.waited().as_nanos() as u64, terms.reading.waited().as_nanos() as u64)
        });
        json!({ "total_read_throttled_time_nanos": reading, "total_write_throttled_time_nanos": writing })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(kind: &str, settings: &[(&str, &str)]) -> Result<()> {
        let settings = settings.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
        Definition::new(kind.into(), settings).check("r")
    }

    #[test]
    fn what_is_refused_is_named_and_its_value_is_not() {
        let folder = ("location", "a");
        check("fs", &[folder, ("compress", "true"), ("max_snapshot_bytes_per_sec", "40mb")]).unwrap();
        check("s3", &[("bucket", "a"), ("client", "default"), ("storage_class", "standard")]).unwrap();
        for (kind, name) in [
            ("s3", "access_key"),
            ("s3", "secret_key"),
            ("s3", "session_token"),
            ("s3", "client.default.secret_key"),
            ("fs", "password"),
            ("s3", "endpoint"),
            ("s3", "client"),
            ("s3", "canned_acl"),
            ("s3", "storage_class"),
            ("s3", "server_side_encryption"),
            ("s3", "location"),
            ("fs", "bucket"),
            ("fs", "locatoin"),
            ("fs", "max_number_of_snapshots"),
        ] {
            let refused = check(kind, &[(name, "hush-hush")]).unwrap_err().to_string();
            assert!(refused.contains(name) && !refused.contains("hush"), "{refused}");
        }
        for (kind, status) in [("url", 400), ("gcs", 400), ("azure", 400), ("nope", 500)] {
            let refused = check(kind, &[]).unwrap_err();
            assert!(refused.to_string().contains(kind));
            assert_eq!(matches!(refused, Error::Problem(why) if why.status == 500), status == 500, "{kind}");
        }
    }

    #[test]
    fn names_of_repositories() {
        for name in ["a", "Backups-2", "ä", "a.b"] {
            check_name(name).unwrap();
        }
        for name in ["", "_a", "a b", "a/b", "a*", "a#b", "a,b", "a\nb", &"a".repeat(256)] {
            assert!(check_name(name).is_err(), "{name}");
        }
        let one = Definition::new("fs".into(), BTreeMap::new());
        let all =
            Repositories([("a", one.clone()), ("b", one)].map(|(name, d)| (name.to_string(), d)).into());
        let select = |expression: &str| {
            all.select(expression)
                .map(|found| found.into_iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>())
        };
        assert_eq!(select("_all").unwrap(), ["a", "b"]);
        assert_eq!(select("b,a*").unwrap(), ["a", "b"]);
        assert!(select("x*").unwrap().is_empty());
        assert_eq!(select("*,-a").unwrap(), ["b"]);
        assert!(select("a,*,-*").unwrap().is_empty());
        assert_eq!(select("*,-a*,a").unwrap(), ["a", "b"]);
        for wrong in ["a,x", "-a", "a,-a", "-a,*"] {
            assert!(select(wrong).is_err(), "{wrong}");
        }
    }
}
