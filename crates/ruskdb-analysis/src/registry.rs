//! Builds the analyzers and normalizers of an index from its settings.

use std::collections::BTreeMap;
use std::sync::Arc;

use ruskdb_common::{AnalysisConfig, Error, Result};
use serde_json::{Value, json};

use crate::analyze::VALUE_GAP;
use crate::chars::CharFilter;
use crate::filters::{self, Filter};
use crate::options::Options;
use crate::synonyms::{self, Rules, Shelf, Source, SynonymMap, SynonymSets};
use crate::tokenizers::Tokenizer;
use crate::{
    Analyzer, Expansion, Inner, MAX_OLDER_WORD, MAX_WORD, Named, SHORT_TEXT, Tokens, bad, builtin, chars,
};

/// The analyzers and normalizers of one index.
pub struct Registry {
    config: AnalysisConfig,
    built: BTreeMap<String, Analyzer>,
    normalizers: BTreeMap<String, Analyzer>,
    /// Set for a new index and for `_analyze`. An index that exists is
    /// opened even if something in it would be refused today.
    strict: bool,
    limits: GramLimits,
    /// Set when there is no index.
    global: bool,
    /// The sets of synonyms, if anybody has looked them up.
    sets: Option<SynonymSets>,
    /// Whether somebody wants to see what synonyms from sets do to a text,
    /// besides what they do to a query.
    shows_sets: bool,
    /// See [`for_index`](Self::for_index).
    drops_empty: bool,
    /// Bytes that a word may have.
    longest: usize,
}

/// An analyzer put together for one request: names or definitions.
#[derive(Default)]
pub struct Custom<'a> {
    /// Without one, the rest is a normalizer.
    pub tokenizer: Option<&'a Value>,
    pub char_filters: &'a [Value],
    pub filters: &'a [Value],
}

/// What stands before a filter in an analyzer. The rules of a synonym
/// filter are analyzed by it.
pub(crate) struct Parts {
    pub(crate) char_filters: Vec<Named<CharFilter>>,
    pub(crate) tokenizer: Named<Tokenizer>,
    pub(crate) filters: Vec<Named<Arc<Filter>>>,
}

impl Parts {
    /// The tokens of a rule of a synonym filter, on which other synonyms
    /// have no effect.
    pub(crate) fn tokens_for_rules(&self, text: &str) -> Tokens {
        let filtered = chars::apply(&self.char_filters, text);
        let filters = self.filters.iter().filter(|filter| !filter.part.is_synonyms());
        filters.fold(self.tokenizer.part.tokenize(&filtered), |tokens, filter| filter.part.apply(tokens))
    }
}

/// What a filter may need to know about where it is used.
pub(crate) struct Place<'a> {
    pub(crate) registry: &'a Registry,
    pub(crate) before: &'a Parts,
}

impl Place<'_> {
    /// The filters an entry of a multiplexer names.
    pub(crate) fn chain(&self, owner: &str, names: &[String]) -> Result<Vec<Arc<Filter>>> {
        // Elasticsearch spells it in two ways.
        let what = if owner.starts_with("Multiplexing") { "tokenfilter" } else { "token filter" };
        let build = |name: &String| {
            let def = self.registry.config.filter.get(name);
            let kind = kind_of(name, def);
            if filters::is_synonym(kind) {
                return Err(bad(format!(
                    "filter [{name}] of type [{kind}] cannot be used inside another filter"
                )));
            }
            self.registry.filter(name, def, self.before).map(Arc::new).map_err(|e| match e {
                Error::NotFound(_) => bad(format!("{owner} refers to undefined {what} [{name}]")),
                other => other,
            })
        };
        names.iter().map(build).collect()
    }
}

pub(crate) fn kind_of<'a>(name: &'a str, def: Option<&'a Value>) -> &'a str {
    def.and_then(|d| d.get("type")).and_then(Value::as_str).unwrap_or(name)
}

/// Whether an analyzer is put together from parts.
pub(crate) fn is_custom(def: &Value) -> bool {
    matches!(def.get("type").and_then(Value::as_str), None | Some("custom"))
}

/// What an entry of such a list is called, and its definition if it has one.
pub(crate) fn name_of(item: &Value) -> (String, Option<&Value>) {
    match item {
        Value::String(name) => (name.clone(), None),
        _ => (kind_of("", Some(item)).to_string(), Some(item)),
    }
}

/// The entries of a list of filters: names, or definitions given in place.
pub(crate) fn named_or_inline(def: &Value, key: &str) -> Vec<Value> {
    match def.get(key) {
        Some(Value::Array(items)) if items.iter().any(Value::is_object) => items.clone(),
        _ => Options::new(Some(def)).list(key).unwrap_or_default().into_iter().map(Value::String).collect(),
    }
}

impl Registry {
    /// Builds every analyzer and normalizer the settings define. Those with
    /// synonyms from sets do without them.
    pub fn new(config: &AnalysisConfig) -> Result<Self> {
        Self::for_index(config, false, None)
    }

    /// The same for an index, for searches with the sets of synonyms.
    ///
    /// Those of an `older` format do not have the words that a filter has
    /// taken every letter from, nor very long ones, so they are not to be
    /// looked for either.
    pub fn for_index(config: &AnalysisConfig, older: bool, sets: Option<SynonymSets>) -> Result<Self> {
        let longest = if older { MAX_OLDER_WORD } else { MAX_WORD };
        let config = config.clone();
        let mut registry = Self { config, sets, drops_empty: older, longest, ..Self::empty(false, false) };
        registry.define_all()?;
        Ok(registry)
    }

    /// Whether the sets of synonyms are what the filters of an index need
    /// that are not lenient: that they are all there, and every rule means
    /// something.
    pub fn check_sets(config: &AnalysisConfig, sets: SynonymSets) -> Result<()> {
        let names = synonyms::exacting(config);
        let registry =
            Self { config: config.clone(), sets: Some(sets), shows_sets: true, ..Self::empty(false, false) };
        names.iter().try_for_each(|name| registry.define(name, &config.analyzer[name]).map(|_| ()))
    }

    /// The same for a new index: everything that is not supported is
    /// refused, whether or not an analyzer uses it.
    pub fn strict(config: &AnalysisConfig, limits: GramLimits) -> Result<Self> {
        let mut registry = Self { config: config.clone(), limits, ..Self::empty(true, false) };
        for (name, def) in &config.tokenizer {
            check("tokenizer", name, def, |def| registry.tokenizer(name, def))?;
        }
        for (name, def) in &config.char_filter {
            check("char_filter", name, def, |def| registry.char_filter(name, def))?;
        }
        let nothing = Parts {
            char_filters: Vec::new(),
            tokenizer: Named { name: "keyword".into(), part: Tokenizer::Keyword },
            filters: Vec::new(),
        };
        for (name, def) in &config.filter {
            check("filter", name, def, |def| match filters::is_synonym(kind_of(name, def)) {
                true => synonyms::check_unused(&Options::new(def)),
                false => registry.filter(name, def, &nothing).map(|_| ()),
            })?;
        }
        if let Some(name) = config.analyzer.keys().find(|name| name.starts_with('_')) {
            return Err(bad(format!("analyzer name must not start with '_'. got \"{name}\"")));
        }
        registry.define_all()?;
        Ok(registry)
    }

    /// For requests that name no index and can only use what is built in.
    pub fn global(sets: SynonymSets) -> Self {
        Self { sets: Some(sets), shows_sets: true, ..Self::empty(true, true) }
    }

    /// For requests about an index: it may have parts that would be refused
    /// today, but what a request defines is new. Analyzers are built when
    /// they are asked for.
    pub fn for_requests(config: &AnalysisConfig, limits: GramLimits, sets: SynonymSets) -> Self {
        Self { config: config.clone(), limits, global: false, ..Self::global(sets) }
    }

    fn empty(strict: bool, global: bool) -> Self {
        Self {
            config: AnalysisConfig::default(),
            built: BTreeMap::new(),
            normalizers: BTreeMap::new(),
            strict,
            limits: GramLimits::default(),
            global,
            sets: None,
            shows_sets: false,
            drops_empty: false,
            longest: MAX_WORD,
        }
    }

    /// This one for what the index has already.
    fn of_index(&self) -> Self {
        let (config, sets) = (self.config.clone(), self.sets.clone());
        Self { config, sets, shows_sets: self.shows_sets, ..Self::empty(false, false) }
    }

    pub(crate) fn sets(&self) -> Option<&SynonymSets> {
        self.sets.as_ref()
    }

    pub(crate) fn shows_sets(&self) -> bool {
        self.shows_sets
    }

    /// The analyzers that the settings define.
    pub fn defined(&self) -> impl Iterator<Item = &Analyzer> {
        self.built.values()
    }

    fn define_all(&mut self) -> Result<()> {
        for (name, def) in &self.config.analyzer {
            let analyzer = self.define(name, def)?;
            self.built.insert(name.clone(), analyzer);
        }
        for (name, def) in &self.config.normalizer {
            let normalizer = self.define_normalizer(name, def)?;
            self.normalizers.insert(name.clone(), normalizer);
        }
        Ok(())
    }

    /// A defined analyzer, or one of the built-in ones.
    pub fn analyzer(&self, name: &str) -> Result<Analyzer> {
        self.find_analyzer(name)?.ok_or_else(|| bad(format!("analyzer [{name}] is not defined")))
    }

    /// Nothing when there is no analyzer of this name.
    pub fn find_analyzer(&self, name: &str) -> Result<Option<Analyzer>> {
        match (self.built.get(name), self.config.analyzer.get(name)) {
            (Some(analyzer), _) => Ok(Some(analyzer.clone())),
            (None, Some(def)) => self.of_index().define(name, def).map(Some),
            (None, None) => match builtin::definition(
                if name == "default" { "standard" } else { name },
                &Options::new(None),
            )? {
                Some(def) => self.built_in(name, &def).map(Some),
                None => Ok(None),
            },
        }
    }

    pub fn normalizer(&self, name: &str) -> Result<Analyzer> {
        self.find_normalizer(name)?.ok_or_else(|| bad(format!("normalizer [{name}] is not defined")))
    }

    pub fn find_normalizer(&self, name: &str) -> Result<Option<Analyzer>> {
        if let (None, Some(def)) = (self.normalizers.get(name), self.config.normalizer.get(name)) {
            return self.of_index().define_normalizer(name, def).map(Some);
        }
        match (self.normalizers.get(name), name) {
            (Some(normalizer), _) => Ok(Some(normalizer.clone())),
            (None, "lowercase") => self.define_normalizer(name, &json!({ "type": name })).map(Some),
            _ => Ok(None),
        }
    }

    fn define(&self, name: &str, def: &Value) -> Result<Analyzer> {
        if is_custom(def) {
            return self.custom_analyzer(name, def);
        }
        let kind = kind_of("", Some(def));
        match builtin::definition(kind, &Options::new(Some(def)))? {
            Some(def) => self.built_in(name, &def),
            None => Err(bad(format!("Unknown analyzer type [{kind}] for [{name}]"))),
        }
    }

    /// Builds an analyzer that comes with us, which does not see what an
    /// index calls `stop` or `lowercase`.
    fn built_in(&self, name: &str, def: &Value) -> Result<Analyzer> {
        let plain = Self { longest: self.longest, ..Self::empty(self.strict, false) };
        let analyzer = plain.custom_analyzer(name, def)?;
        Ok(analyzer.built_in())
    }

    fn custom_analyzer(&self, name: &str, def: &Value) -> Result<Analyzer> {
        let missing = || bad(format!("Custom Analyzer [{name}] must be configured with a tokenizer"));
        let item = def.get("tokenizer").ok_or_else(missing)?;
        let (tokenizer, tokenizer_def) = match item {
            Value::String(name) => (name.as_str(), self.config.tokenizer.get(name)),
            _ => (item.get("type").and_then(Value::as_str).ok_or_else(missing)?, Some(item)),
        };
        // What the words depend on, for `identity`.
        let mut steps: Vec<Value> = vec![tokenizer.into()];
        steps.extend(tokenizer_def.cloned());
        let part = self.tokenizer(tokenizer, tokenizer_def).map_err(|e| match e {
            Error::NotFound(_) => {
                bad(format!("Custom Analyzer [{name}] failed to find tokenizer under name [{tokenizer}]"))
            }
            other => other,
        })?;
        self.assemble(name, false, Named { name: tokenizer.into(), part }, def, steps)
    }

    fn define_normalizer(&self, name: &str, def: &Value) -> Result<Analyzer> {
        match def.get("type").and_then(Value::as_str) {
            None | Some("custom") => {}
            Some("lowercase") => {
                let plain = Self::empty(self.strict, false);
                let normalizer = plain.define_normalizer(name, &json!({ "filter": ["lowercase"] }))?;
                return Ok(normalizer.built_in());
            }
            Some(kind) => return Err(bad(format!("Unknown normalizer type [{kind}] for [{name}]"))),
        }
        if self.strict && def.get("tokenizer").is_some() {
            return Err(bad(format!("Custom normalizer [{name}] cannot configure a tokenizer")));
        }
        let steps = vec![def.get("tokenizer").cloned().unwrap_or(Value::Null)];
        let tokenizer = Named { name: "keyword".into(), part: Tokenizer::Keyword };
        self.assemble(name, true, tokenizer, def, steps)
    }

    /// Adds the filters of a definition to its tokenizer.
    fn assemble(
        &self,
        owner: &str,
        normalizer: bool,
        tokenizer: Named<Tokenizer>,
        def: &Value,
        mut steps: Vec<Value>,
    ) -> Result<Analyzer> {
        let context = |what: &str, name: &str, e: Error| match e {
            Error::NotFound(_) => {
                let sort = if normalizer && what == "char_filter" { "normalizer" } else { "Analyzer" };
                bad(format!("Custom {sort} [{owner}] failed to find {what} under name [{name}]"))
            }
            other => other,
        };
        let mut parts = Parts { char_filters: Vec::new(), tokenizer, filters: Vec::new() };
        for item in named_or_inline(def, "char_filter") {
            let (name, inline) = name_of(&item);
            let def = inline.or_else(|| self.config.char_filter.get(&name));
            steps.push(json!(["char_filter", name, def]));
            let part = self.char_filter(&name, def).map_err(|e| context("char_filter", &name, e))?;
            if self.strict && normalizer && !part.normalizes() {
                return Err(bad(format!("Custom normalizer [{owner}] may not use char filter [{name}]")));
            }
            parts.char_filters.push(Named { name, part });
        }
        let mut synonyms = Synonyms::default();
        for item in named_or_inline(def, "filter") {
            let (name, inline) = name_of(&item);
            if name.is_empty() {
                return Err(bad(format!("[filter] of [{owner}] must be names or definitions with a [type]")));
            }
            let def = inline.or_else(|| self.config.filter.get(&name));
            let kind = kind_of(&name, def);
            if self.strict && normalizer && filters::known(kind) && !filters::normalizes(kind) {
                return Err(bad(format!("Custom normalizer [{owner}] may not use filter [{name}]")));
            }
            if filters::is_synonym(kind) {
                synonyms.add(&name, def, self).map_err(|e| context("filter", &name, e))?;
            } else {
                steps.push(json!(["filter", name, def]));
            }
            let part = self.filter(&name, def, &parts).map_err(|e| context("filter", &name, e))?;
            parts.filters.push(Named { name, part: Arc::new(part) });
        }
        let gap = match normalizer {
            // A normalizer makes one word of a value, and leaves no gap.
            true => 0,
            false => Options::new(Some(def)).number("position_increment_gap", VALUE_GAP)?,
        };
        Ok(finish(parts, steps, &synonyms, gap, self.drops_empty, self.longest))
    }

    /// Puts an analyzer together from the parts a request names or defines.
    pub fn custom(&self, custom: &Custom<'_>) -> Result<Analyzer> {
        let normalizer = custom.tokenizer.is_none();
        let tokenizer = match custom.tokenizer {
            None => Named { name: "keyword".into(), part: Tokenizer::Keyword },
            Some(item) => {
                let (name, def) = self.component("tokenizer", item, &self.config.tokenizer)?;
                let part = self.tokenizer(&name, def).map_err(|e| self.not_found("tokenizer", item, e))?;
                Named { name, part }
            }
        };
        let mut parts = Parts { char_filters: Vec::new(), tokenizer, filters: Vec::new() };
        for item in custom.char_filters {
            let (name, def) = self.component("char_filter", item, &self.config.char_filter)?;
            let part = self.char_filter(&name, def).map_err(|e| self.not_found("char_filter", item, e))?;
            parts.char_filters.push(Named { name, part });
        }
        for item in custom.filters {
            let (name, def) = self.component("filter", item, &self.config.filter)?;
            let part = self.filter(&name, def, &parts).map_err(|e| self.not_found("filter", item, e))?;
            if normalizer && !filters::normalizes(kind_of(&name, def)) {
                return Err(bad(format!("Custom normalizer may not use filter [{name}]")));
            }
            parts.filters.push(Named { name, part: Arc::new(part) });
        }
        Ok(finish(parts, Vec::new(), &Synonyms::default(), VALUE_GAP, self.drops_empty, self.longest))
    }

    /// The name and the definition of a part of a request.
    fn component<'a>(
        &'a self,
        what: &str,
        item: &'a Value,
        defined: &'a BTreeMap<String, Value>,
    ) -> Result<(String, Option<&'a Value>)> {
        match item {
            Value::String(name) => Ok((name.clone(), defined.get(name))),
            def => match def.get("type").and_then(Value::as_str) {
                Some(kind) => Ok((format!("__anonymous__{kind}"), Some(def))),
                None => Err(bad(format!("Missing [type] setting for anonymous {what}: {def}"))),
            },
        }
    }

    fn not_found(&self, what: &str, item: &Value, e: Error) -> Error {
        let Error::NotFound(_) = e else { return e };
        let name = item.as_str().or_else(|| item.get("type").and_then(Value::as_str)).unwrap_or_default();
        let global = if self.global { "global " } else { "" };
        bad(format!("failed to find {global}{what} under [{name}]"))
    }

    fn tokenizer(&self, name: &str, def: Option<&Value>) -> Result<Tokenizer> {
        Tokenizer::build(name, def, self.limits())
    }

    fn char_filter(&self, name: &str, def: Option<&Value>) -> Result<CharFilter> {
        CharFilter::build(name, def, self.strict)
    }

    fn filter(&self, name: &str, def: Option<&Value>, before: &Parts) -> Result<Filter> {
        Filter::build(name, def, &Place { registry: self, before })
    }

    pub(crate) fn is_strict(&self) -> bool {
        self.strict
    }

    /// How much the sizes of an n-gram or shingle filter may differ, which
    /// is only checked for new indexes.
    pub(crate) fn limits(&self) -> Option<GramLimits> {
        self.strict.then_some(self.limits)
    }
}

/// How far the sizes of an n-gram or shingle filter may lie apart: the
/// index settings `max_ngram_diff` and `max_shingle_diff`.
#[derive(Debug, Clone, Copy)]
pub struct GramLimits {
    pub ngram: usize,
    pub shingle: usize,
}

impl Default for GramLimits {
    fn default() -> Self {
        Self { ngram: 1, shingle: 3 }
    }
}

/// Builds a part an index defines, to see whether it can be.
fn check<T>(what: &str, name: &str, def: &Value, build: impl Fn(Option<&Value>) -> Result<T>) -> Result<()> {
    let Some(kind) = def.get("type").and_then(Value::as_str) else {
        return Err(bad(format!("{what} [{name}] must specify either an analyzer type, or a tokenizer")));
    };
    match build(Some(def)) {
        Err(Error::NotFound(_)) => Err(bad(format!("Unknown {what} type [{kind}] for [{name}]"))),
        other => other.map(|_| ()),
    }
}

/// The rules of all filters of synonyms of an analyzer.
#[derive(Default)]
struct Synonyms<'a> {
    rules: Vec<Rules>,
    /// What tells them from others, as far as they are from sets.
    keys: Vec<Value>,
    shelf: Option<&'a Arc<dyn Shelf>>,
}

impl<'a> Synonyms<'a> {
    fn add(&mut self, name: &str, def: Option<&Value>, registry: &'a Registry) -> Result<()> {
        let options = Options::new(def);
        self.rules.push(synonyms::rules(name, &options, registry.strict, registry.sets())?);
        let mut key = vec![json!(def)];
        if let (Some(Source::Sets(names)), Some(sets)) = (Source::of(&options)?, registry.sets()) {
            key.push(json!(sets.keys(&names)));
            self.shelf = sets.shelf();
        }
        self.keys.push(key.into());
        Ok(())
    }

    /// Analyzes the rules with the steps that the text goes through which
    /// they will be compared with.
    fn analyzed(&self, analyzer: &Analyzer) -> Option<Arc<SynonymMap>> {
        let rules = || self.rules.iter().flat_map(|rules| &rules.list).map(|(_, rule)| rule);
        rules().next()?;
        let mut make = || Arc::new(SynonymMap::new(rules(), analyzer));
        Some(match self.shelf {
            Some(shelf) => {
                let key = json!([analyzer.identity(), analyzer.0.drops_empty, self.keys]);
                shelf.get_or_make(key.to_string(), &mut make)
            }
            None => make(),
        })
    }
}

/// Works out which filters an index runs, and what it leaves to the query.
fn finish(
    parts: Parts,
    mut steps: Vec<Value>,
    synonyms: &Synonyms<'_>,
    value_gap: usize,
    drops_empty: bool,
    longest: usize,
) -> Analyzer {
    let mut indexed: Vec<Arc<Filter>> = parts
        .filters
        .iter()
        .filter(|filter| !filter.part.is_synonyms())
        .map(|filter| filter.part.for_index().map_or_else(|| filter.part.clone(), Arc::new))
        .collect();
    let expansion = indexed.last().and_then(|filter| filter.expansion());
    let expansion = match expansion {
        Some(expansion) => {
            steps.pop();
            indexed.pop().map(|filter| (expansion, filter))
        }
        None => None,
    };
    let identity = Value::Array(steps).to_string();
    let keeps_words = parts.char_filters.is_empty()
        && matches!(parts.tokenizer.part, Tokenizer::Keyword)
        && indexed.iter().all(|filter| filter.keeps_words());
    // Beginnings are short, whatever the word is.
    let is_cut = matches!(expansion, Some((Expansion::Prefix { .. }, _)));
    let may_be_long = parts.tokenizer.part.longest().is_none_or(|longest| longest > SHORT_TEXT);
    let inner = Inner {
        longest,
        refuses_long: may_be_long && longest == MAX_WORD && !is_cut,
        keeps_words,
        reads_offsets: parts.filters.iter().any(|filter| filter.part.reads_offsets),
        parts,
        indexed,
        expansion,
        synonyms: None,
        identity,
        value_gap,
        custom: true,
        drops_empty,
    };
    let mut analyzer = Analyzer(Arc::new(inner));
    if let Some(synonyms) = synonyms.analyzed(&analyzer)
        && let Some(inner) = Arc::get_mut(&mut analyzer.0)
    {
        inner.synonyms = Some(synonyms);
    }
    analyzer
}
