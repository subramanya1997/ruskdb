//! Where Elasticsearch would keep a document among the shards of its index.
//!
//! Here an index has no shards: how its data is split up follows from when it
//! came. But a document that was written with a routing value is not found
//! without it if that leads to another shard, and callers may count on that.

use serde_json::{Map, Value};

use crate::mapping::settle_flag;
use crate::murmur3::hash32;
use crate::{IndexConfig, IndexMode, Mapping, Problem, Result, java_text, mapping_error};

/// What a mapping can say about `_routing`. None of it holds unless it does.
const OPTIONS: &[&str] = &["required", "doc_values"];

/// Checks what a mapping says about `_routing`.
pub(crate) fn settle_routing(options: &mut Value) -> Result<()> {
    let Value::Object(options) = options else {
        return Err(mapping_error("[_routing] config must be an object"));
    };
    for (option, value) in options.iter_mut() {
        if !OPTIONS.contains(&option.as_str()) {
            return Err(mapping_error(format!("unknown parameter [{option}] on metadata field [_routing]")));
        }
        settle_flag(value)?;
    }
    Ok(())
}

/// Refuses to change what the mapping of an index says about `_routing`: its
/// documents are there already.
pub(crate) fn check_change(known: &Mapping, new: &Mapping) -> Result<()> {
    let said = |mapping: &Mapping| {
        let options = mapping.options.get("_routing").and_then(Value::as_object);
        options.filter(|options| !options.is_empty()).cloned()
    };
    let (Some(known), Some(new)) = (said(known), said(new)) else { return Ok(()) };
    let mut reason = "Mapper for [_routing] conflicts with existing mapper:".to_string();
    let mut differs = false;
    for option in OPTIONS {
        let value = |of: &Map<String, Value>| of.get(*option).map_or("false".to_string(), java_text);
        let (from, to) = (value(&known), value(&new));
        if from != to {
            differs = true;
            reason.push_str(&format!("\n\tCannot update parameter [{option}] from [{from}] to [{to}]"));
        }
    }
    if differs { Err(Problem::bad("illegal_argument_exception", reason).into()) } else { Ok(()) }
}

/// What an index makes of the routing values its documents come with.
#[derive(Debug, Clone)]
pub struct Routing {
    index: String,
    /// Whether documents may only be named together with one.
    required: bool,
    /// Whether documents can be sorted and counted by their values, which
    /// getting one then does not tell.
    has_column: bool,
    shards: u32,
    /// For an index of time series, whose documents go by their dimensions
    /// and by nothing else: whether their ids have the longer form.
    series: Option<bool>,
}

impl Routing {
    pub fn of(config: &IndexConfig) -> Self {
        let shards = config.number("number_of_shards").and_then(|n| u32::try_from(n).ok());
        let options = config.mapping.options.get("_routing");
        let is_on = |name: &str| {
            let given = options.and_then(|options| options.get(name));
            given.is_some_and(|given| given == true || given == "true")
        };
        Self {
            index: config.name.clone(),
            required: is_on("required"),
            has_column: is_on("doc_values"),
            shards: shards.unwrap_or(1).max(1),
            series: (config.mode() == IndexMode::TimeSeries).then(|| config.has_long_ids()),
        }
    }

    /// Whether documents can be sorted and counted by their values.
    pub fn has_column(&self) -> bool {
        self.has_column
    }

    /// Whether it can make a difference which value is given.
    pub fn matters(&self) -> bool {
        self.shards > 1
    }

    /// The number of the shard for a document.
    fn shard(&self, id: &str, routing: Option<&str>) -> i64 {
        let text: Vec<u8> = routing.unwrap_or(id).encode_utf16().flat_map(u16::to_le_bytes).collect();
        let hash = hash32(&text) as i32;
        i64::from(hash).rem_euclid(self.shards.into())
    }

    /// Whether looking with the value `given` leads to a document that was
    /// written with the value `kept`.
    pub fn leads_to(&self, id: &str, kept: Option<&str>, given: Option<&str>) -> bool {
        kept == given || !self.matters() || self.shard(id, kept) == self.shard(id, given)
    }

    /// Refuses `what` is to be done for the mode of the index.
    fn not_here(&self, what: &str) -> Problem {
        let index = &self.index;
        let reason =
            format!("{what} is not supported because the destination index [{index}] is in time_series mode");
        Problem::bad("illegal_argument_exception", reason)
    }

    /// Refuses to change parts of documents where these say what it is.
    pub fn check_update(&self) -> Result<(), Problem> {
        if self.series.is_some() { Err(self.not_here("update")) } else { Ok(()) }
    }

    /// Refuses to look only where a value leads if it leads nowhere.
    pub fn check_search(&self, given: Option<&str>) -> Result<(), Problem> {
        match (self.series, given) {
            (Some(_), Some(_)) => Err(self.not_here("searching with a specified routing")),
            _ => Ok(()),
        }
    }

    /// Refuses an id that no document of the index can have.
    pub fn check_known(&self, id: &str) -> Result<(), Problem> {
        let fits = match self.series {
            None => true,
            // The form of Base64 of at least 45 bytes, or of exactly 20.
            Some(true) => id.len() >= 60,
            Some(false) => id.len() == 27,
        };
        let is_plain =
            |id: &str| id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte));
        if fits && (self.series.is_none() || is_plain(id)) {
            return Ok(());
        }
        let reason = format!("invalid id [{id}] for index [{}] in time_series mode", self.index);
        Err(Problem::new(404, "resource_not_found_exception", reason))
    }

    /// Refuses to name a document without a value if there has to be one, and
    /// with one if there cannot be any.
    pub fn check(&self, id: &str, given: Option<&str>) -> Result<(), Problem> {
        if self.series.is_some() && given.is_some() {
            return Err(self.not_here("specifying routing"));
        }
        if !self.required || given.is_some() {
            return Ok(());
        }
        let reason = format!("routing is required for [{}]/[{id}]", self.index);
        let problem = Problem::bad("routing_missing_exception", reason);
        Err(problem.with("index_uuid", "_na_").with("index", self.index.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Mapping;

    fn routing(settings: &[(&str, &str)]) -> Routing {
        let settings = settings.iter().map(|(name, value)| (name.to_string(), (*value).into())).collect();
        Routing::of(&IndexConfig { settings, ..Default::default() })
    }

    #[test]
    fn values_decide_where_a_document_is() {
        let one = routing(&[]);
        assert!(!one.matters() && one.leads_to("1", Some("5"), None));
        let five = routing(&[("number_of_shards", "5")]);
        assert!(five.matters());
        // Asked of Elasticsearch: which of the documents 0 to 39, each routed
        // by an r and its number, it finds without that.
        let is_found = |n: &u32| five.leads_to(&n.to_string(), Some(&format!("r{n}")), None);
        let found: Vec<u32> = (0..40).filter(is_found).collect();
        assert_eq!(found, [2, 3, 6, 7, 8, 26, 39]);
        assert!(!five.leads_to("1", Some("5"), None));
        assert!(five.leads_to("1", Some("5"), Some("5")));
        assert!(routing(&[("number_of_shards", "0")]).leads_to("1", Some("5"), None));
    }

    #[test]
    fn time_series_are_not_routed_by_values() {
        let mut settings = vec![("mode", "time_series"), ("mapping.synthetic_id", "false")];
        let short = routing(&settings);
        assert!(short.check("x", Some("a")).is_err() && short.check("x", None).is_ok());
        assert!(short.check_search(Some("a")).is_err() && short.check_search(None).is_ok());
        assert!(short.check_update().is_err() && routing(&[]).check_update().is_ok());
        assert!(short.check_known("cn4excfoxSs_KdA5AAABeRnRFAY").is_ok());
        assert_eq!(
            short.check_known("abc").unwrap_err().reason,
            "invalid id [abc] for index [] in time_series mode"
        );
        settings.pop();
        let long = routing(&settings);
        assert!(long.check_known("cn4excfoxSs_KdA5AAABeRnRFAY").is_err());
        assert!(long.check_known(&"a".repeat(74)).is_ok() && long.check_known(&"é".repeat(37)).is_err());
        assert!(routing(&[]).check_known("abc").is_ok());
    }

    #[test]
    fn values_may_be_required() {
        let mapping = Mapping::from_request(&json!({ "_routing": { "required": true } })).unwrap();
        let routing = Routing::of(&IndexConfig { name: "logs".into(), mapping, ..Default::default() });
        assert!(routing.check("1", Some("a")).is_ok());
        assert_eq!(routing.check("1", None).unwrap_err().reason, "routing is required for [logs]/[1]");
    }
}
