//! Elasticsearch query DSL to tantivy queries.
//!
//! One clause becomes one query. What a clause may say is read strictly; an
//! option nobody knows is an error. [`QueryBuilder`] knows the index, and
//! [`Building`] one request: what time it is, what has been spent on it and
//! which clauses have names.

pub(crate) mod across;
pub(crate) mod automaton;
mod beginnings;
pub(crate) mod bitmap;
pub(crate) mod combined;
pub(crate) mod compound;
pub(crate) mod constant;
pub(crate) mod constants;
pub(crate) mod covering;
mod dates;
pub(crate) mod distance;
mod features;
mod flags;
mod flat;
mod full_text;
pub(crate) mod functions;
mod geo;
pub(crate) mod guarded;
mod handed_down;
pub(crate) mod in_time;
mod intervals;
mod kinds;
pub(crate) mod lookups;
pub(crate) mod mishap;
pub(crate) mod more_like_this;
mod nested;
mod options;
pub(crate) mod pattern;
mod phrases;
mod places;
mod positions;
pub(crate) mod ranges;
pub(crate) mod regexp;
pub(crate) mod runtime;
pub(crate) mod same_word;
pub(crate) mod scripts;
mod sequence;
mod shapes;
pub(crate) mod shingles;
pub(crate) mod similarity;
pub(crate) mod sought;
mod spans;
mod steps;
mod stretches;
mod strings;
pub(crate) mod sums;
pub(crate) mod telling;
mod term_level;
pub(crate) mod two_steps;
mod typed_shingles;
mod vectors;
mod with_shingles;
mod word_stats;
pub(crate) mod wrapper;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::Arc;

use ruskdb_analysis::{Analyzer, Piece, SynonymSets};
use ruskdb_common::{
    DOC_COUNT, Error, FieldType, IndexConfig, Kind, Mapping, MetricScripts, Part, Problem, Result,
    StoredScripts, glob,
};
use ruskdb_geo::Plane;
use ruskdb_split::{DocMapper, MappedField};
use serde_json::{Map, Value};
use tantivy::Term;
use tantivy::query::{AllQuery, EmptyQuery, Query};
use tantivy::schema::{Field, Schema};
use tantivy::tokenizer::{TextAnalyzer, TokenizerManager};

use self::beginnings::Lengths;
pub(crate) use self::constant::{everything_scored, narrowed, no_match};
use self::constants::{INDEX_FIELD, asks_index_name};
pub(crate) use self::distance::text as distance_text;
pub(crate) use self::flat::flat_score;
use self::kinds::{Shingling, is_searched_by_pattern};
use self::mishap::Mishap;
pub(crate) use self::nested::shown_twice;
pub(crate) use self::options::Fuzziness;
pub(crate) use self::options::{
    ON_SHARDS, Options, illegal, is_not_yet, not_created, not_yet, on_shard, only_why, scalar_text,
    unreadable,
};
use self::options::{token, unfit};
pub(crate) use self::pattern::boosted;
use self::positions::{PositionalQuery, Shape, Wanted};
use self::telling::{Bare, Named};
use self::typed_shingles::Shingles;
pub(crate) use self::vectors::{Clauses, in_filter};
use self::wrapper::is_inside;
use crate::knn::{Place, refused};
use crate::nested::inner::Shown;
use crate::nested::query::NestedQuery;
use crate::scripts::{Copies, Fields, SEQ_NO, Splits, VERSION};
use crate::together::Together;

/// Clauses in all of a query, and words a pattern may stand for where each
/// is looked up on its own. Elasticsearch's limit depends on its memory.
pub(crate) const MAX_CLAUSES: usize = 16_384;
/// Clauses within clauses. Elasticsearch counts only some of them.
const MAX_DEPTH: usize = 30;

/// What all patterns of a query may cost, in the units of an [`Effort`].
///
/// [`Effort`]: automaton::Effort
const MAX_PATTERN_EFFORT: u64 = 2_000_000;

/// Builds queries for one index. Cheap to share; build once per mapping.
pub struct QueryBuilder {
    mapper: Arc<DocMapper>,
    /// The same for scripts.
    fields: Arc<Fields>,
    /// For text fields that name no analyzer of their own.
    analyzer: TextAnalyzer,
    settings: Arc<Settings>,
    /// The number of the nested objects it is for. `None` for documents.
    level: Option<usize>,
    /// For the nested objects further in, by their paths.
    inside: BTreeMap<Arc<str>, Arc<QueryBuilder>>,
    /// The paths of all nested objects of the index.
    paths: Arc<[Arc<str>]>,
}

/// The settings of an index that queries heed.
#[derive(Clone)]
struct Settings {
    /// Letters in a regular expression.
    max_regex_length: usize,
    /// The same for the beginning of a word, which costs little however long
    /// it is.
    max_prefix_length: usize,
    /// Values of a `terms` clause.
    max_terms_count: usize,
    /// Hits a page may reach to, and values of an `ids` clause.
    max_result_window: usize,
    /// What query strings search if they do not say.
    default_fields: Vec<String>,
    /// Whether they let a field have no value like what is looked for.
    lenient: bool,
    /// Whether a field that is not mapped is one nobody has a value in,
    /// rather than a mistake.
    takes_unmapped: bool,
    /// Whether patterns pass over the name of the index.
    is_hidden: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_regex_length: 1000,
            max_prefix_length: 1000,
            max_terms_count: 65_536,
            max_result_window: 10_000,
            default_fields: vec!["*".to_string()],
            lenient: false,
            takes_unmapped: true,
            is_hidden: false,
        }
    }
}

impl Settings {
    fn of(config: &IndexConfig) -> Self {
        let defaults = Self::default();
        let number = |name: &str, default: usize| {
            let value = config.settings.get(name);
            let number = value.and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
            number.map_or(default, |n| n as usize)
        };
        let default_fields = match config.settings.get("query.default_field") {
            Some(Value::String(names)) => names.split(',').map(|name| name.trim().to_string()).collect(),
            Some(Value::Array(names)) => {
                names.iter().filter_map(|name| Some(name.as_str()?.to_string())).collect()
            }
            _ => defaults.default_fields,
        };
        let lenient = config.settings.get("query_string.lenient");
        let max_prefix_length = number("max_regex_length", defaults.max_prefix_length);
        Self {
            max_regex_length: max_prefix_length.min(MAX_REGEX_LENGTH),
            max_prefix_length,
            max_terms_count: number("max_terms_count", defaults.max_terms_count),
            max_result_window: number("max_result_window", defaults.max_result_window),
            default_fields,
            lenient: lenient.is_some_and(|value| value == true || value == "true"),
            takes_unmapped: config
                .settings
                .get("query.parse.allow_unmapped_fields")
                .is_none_or(|value| value.as_bool() != Some(false) && value.as_str() != Some("false")),
            is_hidden: config.is_hidden(),
        }
    }
}

/// However an index is set up.
const MAX_REGEX_LENGTH: usize = 10_000;

/// The one entry of an object: `{"match": {...}}`.
pub(crate) fn single_entry<'a>(value: &'a Value, what: &str) -> Result<(&'a str, &'a Value)> {
    match value.as_object() {
        Some(object) if object.len() == 1 => {
            let (key, value) = object.iter().next().expect("length checked");
            Ok((key.as_str(), value))
        }
        _ => Err(Error::invalid(format!("[{what}] must be an object with exactly one key, got {value}"))),
    }
}

/// The field of a clause, its main value, and its options as they are.
type BuiltClause<'a> = (&'a str, &'a Value, Option<&'a Map<String, Value>>);

/// A clause body split into its field, its main value, and any options. For
/// looking at a query that has been built, and so is known to be right.
pub(crate) fn field_and_body<'a>(body: &'a Value, clause: &str, key: &str) -> Result<BuiltClause<'a>> {
    let (field, value) = single_entry(body, clause)?;
    match value {
        Value::Object(options) => match options.get(key) {
            Some(inner) => Ok((field, inner, Some(options))),
            None => Err(Error::invalid(format!("[{clause}] on [{field}] requires [{key}]"))),
        },
        other => Ok((field, other, None)),
    }
}

/// The kind of the error for a field that is not mapped. It does not get
/// out: such a field matches nothing.
const UNMAPPED: &str = "unmapped_field";

/// A query that is only looked at, to see which words it asks for.
pub(crate) struct ToMark {
    pub query: Box<dyn Query>,
    /// Whether every word counts by itself. If it asks for vectors too,
    /// nothing in a document need be what the words ask for, and where it
    /// asks for nested objects, Elasticsearch does not look any closer.
    pub by_words: bool,
}

/// A query with the clauses in it that have a `_name`.
pub struct Built {
    pub query: Box<dyn Query>,
    pub named: Vec<(String, Box<dyn Query>)>,
    /// What to show of nested objects.
    pub(crate) shown: Vec<Shown>,
    /// The clauses about nested objects, those in others included.
    pub(crate) nested: Vec<NestedQuery>,
}

impl Built {
    pub fn everything() -> Self {
        let (named, shown, nested) = Default::default();
        Self { query: Box::new(AllQuery), named, shown, nested }
    }
}

/// A word of a text.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Span {
    pub text: String,
    /// Which word of the text it is.
    pub position: usize,
    /// Where it is, in bytes.
    pub range: std::ops::Range<usize>,
    /// It is made of several words.
    pub joined: bool,
}

impl QueryBuilder {
    pub fn new(mapper: DocMapper) -> Self {
        Self::with_settings(mapper, "", Settings::default(), Copies::default())
    }

    /// For an index as it is set up.
    pub fn for_index(config: &IndexConfig) -> Result<Self> {
        let (mapper, copies) = (DocMapper::new(config)?, Copies::of(&config.mapping));
        Ok(Self::with_settings(mapper, &config.name, Settings::of(config), copies))
    }

    /// The same with the sets of synonyms that the index uses.
    pub(crate) fn with_synonyms(config: &IndexConfig, sets: SynonymSets) -> Result<Self> {
        let (mapper, copies) = (DocMapper::with_synonyms(config, sets)?, Copies::of(&config.mapping));
        Ok(Self::with_settings(mapper, &config.name, Settings::of(config), copies))
    }

    fn with_settings(mapper: DocMapper, index: &str, settings: Settings, copies: Copies) -> Self {
        Self::of(Arc::new(mapper), &index.into(), &Arc::new(settings), &Arc::new(copies))
    }

    fn of(mapper: Arc<DocMapper>, index: &Arc<str>, settings: &Arc<Settings>, copies: &Arc<Copies>) -> Self {
        let paths: Arc<[Arc<str>]> = mapper.levels().iter().map(|level| level.path.clone()).collect();
        let (whole, numbers) = (mapper.clone(), Arc::default());
        let fields = |mapper: &Arc<DocMapper>, level| {
            let (whole, numbers) = (whole.clone(), Arc::clone(&numbers));
            Fields::new(mapper.clone(), index.clone(), level, whole, numbers, copies.clone())
        };
        let make = |mapper: &Arc<DocMapper>, level, inside| Self {
            mapper: mapper.clone(),
            fields: Arc::new(fields(mapper, level)),
            analyzer: mapper.tokenizers().get("default").expect("tantivy registers a default tokenizer"),
            settings: settings.clone(),
            level,
            inside,
            paths: paths.clone(),
        };
        // Those further in come later, and are made first.
        let mut made: BTreeMap<Arc<str>, Arc<Self>> = BTreeMap::new();
        for (number, level) in mapper.levels().iter().enumerate().rev() {
            let inside = made.iter().filter(|(path, _)| level.has(path));
            let inside = inside.map(|(path, inner)| (path.clone(), inner.clone())).collect();
            made.insert(level.path.clone(), Arc::new(make(&level.mapper, Some(number), inside)));
        }
        make(&mapper, None, made)
    }

    /// The number of the nested objects it is for. `None` for documents.
    pub(crate) fn level(&self) -> Option<usize> {
        self.level
    }

    /// The splits of a search, as far as they are about what this is for.
    pub(crate) fn among(&self, occasion: &Occasion) -> Arc<Together> {
        match self.level {
            Some(level) => occasion.together.inside(&self.paths[level]),
            None => occasion.together.clone(),
        }
    }

    /// The one for the nested objects at `path`, if they are further in.
    pub(crate) fn inside(&self, path: &str) -> Option<&Arc<Self>> {
        self.inside.get(path)
    }

    /// The same, or this one if it is for the objects at `path` itself.
    pub(crate) fn at_path(&self, path: &str) -> Option<&Self> {
        let is_own = self.level().and_then(|level| self.paths.get(level)).is_some_and(|own| **own == *path);
        if is_own { Some(self) } else { self.inside(path).map(|inner| &**inner) }
    }

    /// The one that knows the field `name`: for nested objects further in, if
    /// it is in some.
    pub(crate) fn holding(&self, name: &str) -> &Self {
        let name = self.mapper.own_name(name);
        let around = |path: &str| name.strip_prefix(path).is_some_and(|rest| rest.starts_with('.'));
        let inside = self.inside.iter().filter(|(path, _)| around(path));
        inside.max_by_key(|(path, _)| path.len()).map_or(self, |(_, builder)| builder)
    }

    /// This one and all for nested objects further in.
    pub(crate) fn each(self: &Arc<Self>) -> impl Iterator<Item = &Arc<Self>> {
        std::iter::once(self).chain(self.inside.values())
    }

    /// Whether there are nested objects at `path`, further in or not.
    pub(crate) fn is_nested(&self, path: &str) -> bool {
        self.paths.iter().any(|known| **known == *path)
    }

    /// Whether this is for nested objects at `path`, or for some in them.
    fn is_within(&self, path: &str) -> bool {
        let own = self.level().and_then(|level| self.paths.get(level));
        let rest = own.and_then(|own| own.strip_prefix(path));
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    }

    /// The same with the runtime fields that a request brings along.
    pub(crate) fn with_runtime(&self, definitions: &Map<String, Value>) -> Result<Self> {
        let mapper = Arc::new(self.mapper.with_runtime(definitions)?);
        Ok(Self::of(mapper, &self.fields.index, &self.settings, &self.fields.copies))
    }

    /// What scripts can name in the index.
    pub(crate) fn fields(&self) -> &Arc<Fields> {
        &self.fields
    }

    pub fn mapper(&self) -> &Arc<DocMapper> {
        &self.mapper
    }

    /// Tantivy's tokenizers plus this index's analyzers.
    pub fn tokenizers(&self) -> &TokenizerManager {
        self.mapper.tokenizers()
    }

    /// Whether this is an index of one of the older formats, whose answers
    /// stay what they were.
    fn is_old(&self) -> bool {
        self.mapper.system_fields().is_none()
    }

    fn field(&self, name: &str) -> Result<(Field, FieldType)> {
        let keyed = || self.mapper.keyed(name).map(|keyed| (keyed.field.field, keyed.field.field_type));
        // Neither words nor numbers, so clauses for these do not go for it.
        let features = || self.mapper.feature_field(name).map(|field| (field.field, FieldType::Binary));
        // There is nothing at all of these.
        let lookup = || self.mapper.lookup(name).map(|_| (self.mapper.source_field(), FieldType::Binary));
        let completion = || self.mapper.completion(name).map(|field| (field.field, FieldType::Binary));
        let own = || keyed().or_else(features).or_else(lookup).or_else(completion);
        match self.mapper.field(name).or_else(own) {
            Some(field) => Ok(field),
            None if self.mapper.vector(name).is_some() => {
                Err(refused(format!("Field [{name}] of type [dense_vector] doesn't support term queries")))
            }
            None if NOT_SEARCHED.contains(&name) || name == SEQ_NO => {
                Err(not_yet(format!("searching the field [{name}] like this")))
            }
            // What looks for a word in it does not come here, see `constants`.
            None if self.is_constant(name) => {
                Err(not_yet(format!("this query on the field [{name}] of type [{}]", self.kind_name(name))))
            }
            None if self.mapper.series_column(name).is_some() => {
                let why = Problem::bad("illegal_argument_exception", format!("[{name}] is not searchable"));
                let reason = format!("failed to create query: {}", why.reason);
                Err(Problem::bad("query_shard_exception", reason).because(why).into())
            }
            None if !self.settings.takes_unmapped => {
                Err(unfit(format!("No field mapping can be found for the field with name [{name}]")))
            }
            None => Err(Problem::bad(UNMAPPED, format!("no mapping found for field [{name}]")).into()),
        }
    }

    /// What a field is searched as.
    fn type_of(&self, name: &str) -> Result<FieldType> {
        match name {
            SEQ_NO => Ok(FieldType::Long),
            VERSION | SOURCE => Err(unfit(format!("The {name} field is not searchable"))),
            DOC_COUNT => Err(unfit(format!("Field [{name}] of type [{name}] is not searchable"))),
            _ if self.is_constant(name) => Ok(FieldType::Keyword),
            _ => self.field(name).map(|(_, field_type)| field_type),
        }
    }

    /// Whether there is anything to search under a name.
    fn is_known(&self, name: &str) -> bool {
        let own = || self.mapper.keyed(name).is_some() || self.mapper.special(name).is_some();
        name == SEQ_NO || self.mapper.field(name).is_some() || own() || self.is_constant(name)
    }

    /// What holds the values of a field, or of a key of a flattened one.
    fn mapped<'a>(&'a self, name: &'a str) -> Option<&'a MappedField> {
        self.mapper.mapped(name).or_else(|| self.mapper.keyed(name).map(|keyed| keyed.field))
    }

    /// Whether the index knows where in a text field a word stands.
    fn has_positions(&self, field: Field) -> bool {
        let entry = self.mapper.schema().get_field_entry(field);
        entry.field_type().get_index_record_option().is_some_and(|option| option.has_positions())
    }

    /// Whether nobody is to ask for that, as the mapping has it.
    fn refuses_positions(&self, name: &str, field: Field) -> bool {
        !self.has_positions(field) && !self.mapped(name).is_some_and(|field| field.placeless)
    }

    /// The fields a `fields` list names, with their boosts. `name^2` sets a
    /// boost and `*` matches any characters; with no list, every text field.
    /// Names that are not mapped are ignored, as in Elasticsearch.
    pub(crate) fn expand_fields(&self, spec: Option<&Value>) -> Result<Vec<(String, f32)>> {
        let items = match spec {
            None | Some(Value::Null) => {
                let is_text = |field: &&MappedField| field.field_type == FieldType::Text && !field.sub_field;
                let top_level_text = self.mapper.all().filter(is_text);
                return Ok(top_level_text.map(|field| (field.name.clone(), 1.0)).collect());
            }
            Some(Value::Array(items)) => &items[..],
            Some(single @ Value::String(_)) => std::slice::from_ref(single),
            Some(other) => {
                return Err(illegal(format!("[fields] must be a list of field names, got {other}")));
            }
        };
        let mut asked: Vec<(&str, f32)> = Vec::with_capacity(items.len());
        for item in items {
            let text = item.as_str().ok_or_else(|| {
                illegal(format!("[fields] entries must be strings, but found {}", token(item)))
            })?;
            let (pattern, boost) = match text.rsplit_once('^') {
                Some((name, boost)) => match boost.parse::<f32>() {
                    Ok(boost) if boost.is_finite() && boost >= 0.0 => (name, boost),
                    Ok(_) => return Err(illegal(format!("negative [boost] are not allowed in [{text}]"))),
                    Err(_) => {
                        let why = format!("For input string: \"{boost}\"");
                        return Err(Problem::bad("number_format_exception", why).into());
                    }
                },
                None => (text, 1.0),
            };
            match asked.iter_mut().find(|(seen, _)| *seen == pattern) {
                // The last boost counts.
                Some((_, before)) if !self.is_old() => *before = boost,
                _ => asked.push((pattern, boost)),
            }
        }
        let mut out: Vec<(String, f32)> = Vec::new();
        let mut places: HashMap<&str, usize> = HashMap::new();
        for (pattern, boost) in asked {
            let by_name = !pattern.contains('*');
            if self.mapper.mapped(pattern).is_none() && self.is_known(pattern) {
                // Fields every document has, such as `_id`, a key of a
                // flattened one, or what is held in a way of its own.
                out.push((pattern.to_string(), boost));
                continue;
            }
            let fields = self.mapper.called(pattern);
            let fields = fields.filter(|(field, _)| by_name || is_searched_by_pattern(field));
            let constants = self.mapper.constants_called(pattern);
            let constants = constants.map(|(name, _)| self.mapper.own_name(name));
            for name in fields.map(|(_, name)| name).chain(constants) {
                match places.get(name) {
                    // Older formats go by the first that names a field.
                    Some(_) if self.is_old() => {}
                    Some(place) => out[*place].1 *= boost,
                    None => {
                        places.insert(name, out.len());
                        out.push((name.to_string(), boost));
                    }
                }
            }
            for field in self.mapper.feature_fields().filter(|_| !by_name) {
                if field.options.kind != Kind::RankFeature && glob(pattern, &field.name) {
                    out.push((field.name.to_string(), boost));
                }
            }
        }
        Ok(out)
    }

    /// The words of a query on field `name`, with their positions.
    pub(crate) fn tokens(&self, name: &str, text: &str) -> Vec<(usize, String)> {
        if let Some(analyzer) = self.mapper.search_analyzer(name) {
            let words = analyzer.words(text).into_iter();
            if let Some(Part::Shingles(size)) = self.part(name) {
                let words = words.map(|t| (t.position, (), t.text)).collect();
                let words = kinds::shingled(words, size, |_, _| ()).into_iter();
                return words.map(|(position, (), text)| (position, text)).collect();
            }
            return words.map(|t| (t.position, t.text)).collect();
        }
        let mut analyzer = self.analyzer.clone();
        let mut stream = analyzer.token_stream(text);
        let mut out = Vec::new();
        while let Some(token) = stream.next() {
            out.push((token.position, token.text.clone()));
        }
        out
    }

    /// The words of a text for field `name`, with where they are in it, as
    /// `analyzer` makes them or that of the field. Only text is taken apart.
    pub(crate) fn spans(&self, name: &str, analyzer: Option<&Analyzer>, text: &str) -> Vec<Span> {
        let is_text = matches!(self.mapper.field(name), Some((_, FieldType::Text)));
        let analyzer = analyzer.or(self.mapper.search_analyzer(name).filter(|_| is_text));
        if analyzer.is_none() && !is_text {
            let whole = self.keyword(name, text.to_string());
            return vec![Span { text: whole, position: 0, range: 0..text.len(), joined: false }];
        }
        self.taken_apart(analyzer, text)
    }

    /// The words of a value that `field` has in a document, likewise.
    pub(crate) fn spans_of_index(
        &self,
        field: &MappedField,
        analyzer: Option<&Analyzer>,
        value: &str,
    ) -> Vec<Span> {
        let is_text = field.field_type == FieldType::Text;
        let analyzer = analyzer.or(self.mapper.index_analyzer(&field.name).filter(|_| is_text));
        if analyzer.is_none() && !is_text {
            return vec![Span { text: value.to_string(), position: 0, range: 0..value.len(), joined: false }];
        }
        self.taken_apart(analyzer, value)
    }

    /// The words that `analyzer` makes of a text, or the default one.
    fn taken_apart(&self, analyzer: Option<&Analyzer>, text: &str) -> Vec<Span> {
        if let Some(analyzer) = analyzer {
            let words = analyzer.words_in_place(text).into_iter();
            return words
                .map(|word| Span {
                    position: word.position,
                    joined: word.joins_words(),
                    range: word.start..word.end,
                    text: word.text,
                })
                .collect();
        }
        let mut analyzer = self.analyzer.clone();
        let mut stream = analyzer.token_stream(text);
        let mut words = Vec::new();
        while let Some(word) = stream.next() {
            let range = word.offset_from..word.offset_to;
            words.push(Span { text: word.text.clone(), position: word.position, range, joined: false });
        }
        words
    }

    /// The words of a query on field `name`, with the alternatives the
    /// field's synonyms allow.
    pub(crate) fn pieces(&self, name: &str, text: &str) -> Result<Vec<Piece>> {
        match self.mapper.search_analyzer(name) {
            Some(analyzer) => pieces_by(analyzer, text),
            None => {
                let tokens = self.tokens(name, text).into_iter();
                Ok(tokens.map(|(position, text)| Piece::Word { position, text }).collect())
            }
        }
    }

    /// A keyword value as it is indexed.
    fn keyword(&self, name: &str, text: String) -> String {
        match (self.mapper.normalizer(name), self.mapper.keyed(name)) {
            (Some(normalizer), _) => normalizer.normalize(&text),
            (None, Some(keyed)) => keyed.word(&text),
            (None, None) => text,
        }
    }

    /// How to count the matches of `dsl` most cheaply. Only shapes whose
    /// count is exactly derivable from index statistics get a special plan.
    pub(crate) fn count_plan(&self, dsl: &Value) -> crate::leaf::CountPlan {
        use crate::leaf::{CountPlan, Separate};
        let single_pass = CountPlan::Query { separate: Separate::Never };
        let Ok((kind, body)) = single_entry(dsl, "query") else { return single_pass };
        // Options that do not change what matches one word or value.
        let harmless = |options: Option<&Map<String, Value>>, main: &str| {
            let known = |key: &String| {
                key == main
                    || matches!(
                        key.as_str(),
                        "boost" | "_name" | "operator" | "minimum_should_match" | "lenient"
                    )
            };
            options.is_none_or(|options| options.iter().all(|(key, value)| known(key) || value.is_null()))
        };
        match kind {
            // A term's document frequency is its count. (Dates are matched
            // through the column, not a term.)
            "term" => match field_and_body(body, "term", "value") {
                Ok((name, value, options)) if harmless(options, "value") => {
                    self.only_term(name, value).map_or(single_pass, CountPlan::Term)
                }
                _ => single_pass,
            },
            "match" => {
                let Ok((name, value, options)) = field_and_body(body, "match", "query") else {
                    return single_pass;
                };
                let conjunction = options
                    .and_then(|o| o.get("operator"))
                    .and_then(Value::as_str)
                    .is_some_and(|op| op.eq_ignore_ascii_case("and"));
                let plain = harmless(options, "query");
                let own_words = options.is_some_and(|o| o.contains_key("analyzer"));
                let tokens = match self.field(name) {
                    // Not worth finding out how many words it is for a plan.
                    Ok((_, FieldType::Text)) if own_words => 2,
                    Ok((_, FieldType::Text)) if !matches!(self.in_dictionary(name), Ok(true)) => 2,
                    Ok((field, FieldType::Text)) => {
                        let pieces =
                            scalar_text(value).and_then(|t| self.pieces(name, &t)).unwrap_or_default();
                        let as_indexed = self.mapper.index_expansion(name).is_none()
                            && Lengths::of(self.mapper.search_expansion(name)).is_none()
                            && Shingling::between(self.shingles(name), self.searched_shingles(name))
                                .is_none();
                        if let ([Piece::Word { text, .. }], true, true) = (&pieces[..], plain, as_indexed) {
                            return CountPlan::Term(Term::from_field_text(field, text));
                        }
                        pieces.len()
                    }
                    Err(_) => 1,
                    Ok(_) if self.mapped(name).is_some_and(|field| field.splits_queries) => 2,
                    Ok(_) => match self.only_term(name, value) {
                        Some(term) if plain => return CountPlan::Term(term),
                        _ => 1,
                    },
                };
                // One term is counted for free; a union of terms lets the
                // top hits skip most postings. An intersection does neither.
                let separate = if tokens <= 1 || !conjunction { Separate::Always } else { Separate::Never };
                CountPlan::Query { separate }
            }
            // Unions of terms, like `match` with several words.
            "match_bool_prefix" | "rank_feature" | "sparse_vector" | "weighted_tokens" => {
                CountPlan::Query { separate: Separate::Always }
            }
            // The best are found by looking at few, unless a script makes the
            // values.
            "distance_feature" => {
                let field = body.get("field").and_then(Value::as_str).and_then(|name| self.mapped(name));
                match field.is_some_and(|field| field.runtime.is_none()) {
                    true => CountPlan::Query { separate: Separate::Always },
                    false => single_pass,
                }
            }
            "match_phrase" => {
                let slop = field_and_body(body, "match_phrase", "query")
                    .ok()
                    .and_then(|(_, _, options)| options?.get("slop").cloned())
                    .is_some_and(|slop| slop != 0);
                if slop { single_pass } else { CountPlan::Query { separate: Separate::WhenCapped } }
            }
            "terms" => {
                let Ok((name, Value::Array(values))) = single_entry(body, "terms") else {
                    return single_pass;
                };
                // Text is tokenized, so it has no one term per value.
                match self.field(name) {
                    Ok((_, FieldType::Text)) | Err(_) => return single_pass,
                    Ok(_) if matches!(self.in_dictionary(name), Ok(true)) => {}
                    Ok(_) => return single_pass,
                }
                // Which documents have several values is not known of keys.
                if values.iter().any(term_level::is_network) || self.mapper.keyed(name).is_some() {
                    return single_pass;
                }
                let terms = values.iter().filter_map(|v| self.term(name, v).transpose());
                let Ok(mut terms) = terms.collect::<Result<Vec<_>>>() else { return single_pass };
                // Frequencies of the same term must not be added twice.
                terms.sort();
                terms.dedup();
                CountPlan::TermSum { field: self.mapper.own_name(name).to_string(), terms }
            }
            _ => single_pass,
        }
    }

    /// The one term that finds `value`, if there is one.
    fn only_term(&self, name: &str, value: &Value) -> Option<Term> {
        let several = || self.is_shingle(name, value) || self.beginnings(name).is_some();
        if self.part(name).is_some() || several() {
            return None;
        }
        match (self.in_dictionary(name), self.term(name, value)) {
            (Ok(true), Ok(Some(term))) if !term_level::is_network(value) => Some(term),
            _ => None,
        }
    }

    /// The query for `dsl` at this moment, which may call no stored script.
    pub fn build(&self, dsl: &Value) -> Result<Box<dyn Query>> {
        self.build_on(dsl, &Occasion::now()).map(|built| built.query)
    }

    pub(crate) fn build_on(&self, dsl: &Value, occasion: &Occasion) -> Result<Built> {
        let spent = Spent::new(false);
        self.built(Building::new(self, occasion, &spent), dsl)
    }

    /// The same for the nested objects of a level that is further in.
    pub(crate) fn build_among(
        &self,
        level: Option<usize>,
        dsl: &Value,
        occasion: &Occasion,
    ) -> Result<Built> {
        let spent = Spent::new(false);
        let building = Building::new(self, occasion, &spent);
        let building = match level.and_then(|level| self.at(level)) {
            Some(index) => {
                building.at(index, Place { level, around: None, scopes: level.into_iter().collect() })
            }
            None => building,
        };
        self.built(building, dsl)
    }

    /// A filter for the vectors at a place.
    pub(crate) fn build_filter(&self, dsl: &Value, place: &Place, occasion: &Occasion) -> Result<Built> {
        let spent = Spent::new(false);
        let building = Building::new(self, occasion, &spent);
        self.built(building.filtering(place)?, dsl)
    }

    fn built(&self, building: Building<'_>, dsl: &Value) -> Result<Built> {
        let spent = building.spent;
        let query = building.clause(dsl)?;
        let built = building.done(query);
        Ok(Built { nested: spent.nested.take(), ..built })
    }

    /// The clauses with a name in a query that nested objects may match, when
    /// it is not that query that has found them. The number is that of their
    /// level.
    pub(crate) fn names_among(
        &self,
        level: usize,
        dsl: &Value,
        occasion: &Occasion,
    ) -> Vec<(String, Box<dyn Query>)> {
        let Some(index) = self.paths.get(level).and_then(|path| self.inside(path)) else { return Vec::new() };
        let spent = Spent::new(false);
        let place = Place { level: Some(level), around: Some(level), ..Place::default() };
        Building::new(self, occasion, &spent).at(index, place).named_elsewhere(dsl, Vec::new())
    }

    /// The same for a query within an aggregation.
    pub(crate) fn build_within(&self, dsl: &Value, occasion: &Occasion) -> Result<Built> {
        self.build_on(dsl, occasion).map_err(only_why)
    }

    /// The same query in a form that [`Sought`] can be made of.
    pub(crate) fn build_to_mark(&self, dsl: &Value, occasion: &Occasion) -> Result<ToMark> {
        let spent = Spent::new(true);
        let query = Building::new(self, occasion, &spent).clause(dsl)?;
        Ok(ToMark { query, by_words: spent.by_words.get() })
    }

    /// The inclusive range of timestamps (microseconds) a query can match
    /// on `timestamp_field`, derived from `range` clauses that every hit
    /// must satisfy. Used to skip splits without opening them.
    /// Conservative: when in doubt it returns an unbounded side.
    /// Whether scores may depend on how common words are. It says so unless
    /// it is sure.
    pub(crate) fn weighs_words(&self, dsl: &Value) -> bool {
        let Ok((kind, body)) = single_entry(dsl, "query") else { return true };
        let any = |clauses: &str| match body.get(clauses) {
            None | Some(Value::Null) => false,
            Some(Value::Array(all)) => all.iter().any(|clause| self.weighs_words(clause)),
            Some(one) => self.weighs_words(one),
        };
        match kind {
            _ if self.is_old() => true,
            "match_all" | "match_none" | "constant_score" | "range" | "exists" | "ids" | "terms"
            | "bitmap_terms" => false,
            "bool" => any("must") || any("should"),
            "nested" if body.get("score_mode").and_then(Value::as_str) == Some("none") => false,
            "nested" => body
                .get("path")
                .and_then(Value::as_str)
                .and_then(|path| self.inside(path))
                .is_none_or(|inside| body.get("query").is_none_or(|clause| inside.weighs_words(clause))),
            _ => true,
        }
    }

    pub fn time_bounds(&self, dsl: &Value, timestamp_field: &str, now: i128) -> (Option<i64>, Option<i64>) {
        let Ok((kind, body)) = single_entry(dsl, "query") else {
            return (None, None);
        };
        match kind {
            "range" => match self.mapper.mapped(timestamp_field).filter(|field| field.runtime.is_none()) {
                Some(field) if body.get(timestamp_field).is_some_and(Value::is_object) => {
                    self.moments(field, &body[timestamp_field], now)
                }
                _ => (None, None),
            },
            "constant_score" => match body.get("filter") {
                Some(filter) => self.time_bounds(filter, timestamp_field, now),
                None => (None, None),
            },
            "bool" => {
                let mut bounds: (Option<i64>, Option<i64>) = (None, None);
                for key in ["must", "filter"] {
                    let clauses: Vec<&Value> = match body.get(key) {
                        Some(Value::Array(items)) => items.iter().collect(),
                        Some(Value::Null) | None => Vec::new(),
                        Some(single) => vec![single],
                    };
                    for clause in clauses {
                        let (lo, hi) = self.time_bounds(clause, timestamp_field, now);
                        bounds.0 = match (bounds.0, lo) {
                            (Some(a), Some(b)) => Some(a.max(b)),
                            (a, b) => a.or(b),
                        };
                        bounds.1 = match (bounds.1, hi) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (a, b) => a.or(b),
                        };
                    }
                }
                bounds
            }
            _ => (None, None),
        }
    }

    fn moments(&self, field: &MappedField, body: &Value, now: i128) -> (Option<i64>, Option<i64>) {
        let range = body.as_object().map(|map| Options::of("range", map));
        let range = range.and_then(|options| dates::range(field, &options, now, self.is_old()).ok());
        let micros = |bound: Bound<i64>| match bound {
            Bound::Included(count) | Bound::Excluded(count) => {
                let micros = field.reading().date_of_count(count).div_euclid(1000);
                Some(micros.clamp(i64::MIN.into(), i64::MAX.into()) as i64)
            }
            Bound::Unbounded => None,
        };
        range.map_or((None, None), |(lower, upper)| (micros(lower), micros(upper)))
    }
}

/// Nanoseconds since the epoch.
pub fn now() -> i128 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |since| since.as_nanos() as i128)
}

/// Whether the answer to a request may change although no document does.
pub fn changes_with_time(request: &Value) -> bool {
    // An index may be given another alias.
    let names_index = match request {
        Value::String(text) => text.contains(INDEX_FIELD),
        request => asks_index_name(request),
    };
    names_index || goes_by_time(request)
}

/// Whether an index has fields that a script may calculate in another way
/// the next time.
pub(crate) fn has_fleeting_fields(mapping: &Mapping) -> bool {
    mapping.runtime().any(|(_, field)| changes_with_time(field))
}

fn goes_by_time(request: &Value) -> bool {
    // As a word of its own: `now-1d/d`, `[now TO *]`, but not `snow`.
    let says_now = |text: &str| {
        text.match_indices("now").any(|(at, word)| {
            let letter = |c: char| c.is_alphanumeric();
            !text[..at].ends_with(letter) && !text[at + word.len()..].starts_with(letter)
        })
    };
    match request {
        Value::String(text) => says_now(text),
        Value::Array(items) => items.iter().any(goes_by_time),
        // What is in a document of another index may have changed.
        Value::Object(object) if ["index", "id", "path"].iter().all(|key| object.contains_key(*key)) => true,
        Value::Object(object) => object.iter().any(|(key, value)| {
            (key == "random_score" && value.get("seed").is_none_or(Value::is_null))
                || (matches!(key.as_str(), "gauss" | "exp" | "linear") && lacks_origin(value))
                // The cluster may allow their scripts no longer.
                || key == "scripted_metric"
                || (key.contains("script") && script_may_change(value))
                // Shows what is in another index.
                || (key == "type" && value == "lookup")
                || is_inside(key, value, goes_by_time)
                || goes_by_time(value)
        }),
        _ => false,
    }
}

/// Whether a decay function goes by how long ago something was.
fn lacks_origin(decay: &Value) -> bool {
    let lacks = |field: &Value| field.is_object() && field.get("origin").is_none_or(Value::is_null);
    decay.as_object().is_some_and(|decay| decay.values().any(lacks))
}

/// Whether a script may give another answer the next time: one that is stored
/// may be replaced, and some look at the clock or leave things to chance.
fn script_may_change(script: &Value) -> bool {
    match script {
        Value::String(source) => ruskdb_script::may_change(source),
        Value::Object(script) => {
            let source = script.get("source").and_then(Value::as_str);
            is_stored(script) || source.is_some_and(ruskdb_script::may_change)
        }
        _ => false,
    }
}

fn is_stored(script: &Map<String, Value>) -> bool {
    script.contains_key("id") || script.contains_key("stored")
}

/// Whether anything in a request may call a script that is stored. Says yes
/// too often rather than not often enough.
pub(crate) fn calls_stored_scripts(request: &Value) -> bool {
    match request {
        Value::Array(items) => items.iter().any(calls_stored_scripts),
        Value::Object(object) => object.iter().any(|(key, value)| {
            (key.contains("script") && value.as_object().is_some_and(is_stored))
                || is_inside(key, value, calls_stored_scripts)
                || calls_stored_scripts(value)
        }),
        _ => false,
    }
}

/// What a query comes to depends on more than the index.
#[derive(Debug, Clone, Default)]
pub(crate) struct Occasion {
    /// What `now` stands for, in nanoseconds since the epoch.
    pub now: i128,
    /// Those of the cluster, if any may be called.
    pub scripts: Arc<StoredScripts>,
    /// What is told if something goes wrong when the query runs.
    pub mishap: Mishap,
    /// Which scripts scripted metrics may have, if there are any.
    pub metric_scripts: Arc<MetricScripts>,
    /// The splits it is run on.
    pub together: Arc<Together>,
    /// Where scripts find what is not in a column.
    pub splits: Splits,
    /// What is known for clauses that are about all of the index.
    pub nearest: Clauses,
    /// What the index may be called besides its name, if a query asks for
    /// that, and whether patterns pass over it.
    pub other_names: Arc<[(String, bool)]>,
    /// Documents are read by their ids, however many these are.
    pub reads_by_id: bool,
}

impl Occasion {
    pub fn now() -> Self {
        Self { now: now(), ..Self::default() }
    }
}

/// The work on one request, or on what it asks of nested objects.
struct Building<'a> {
    index: &'a QueryBuilder,
    /// The one that the request was given to.
    root: &'a QueryBuilder,
    /// Where vectors are looked for.
    place: Place,
    /// Whether clauses may be on fields of what is further out, as those in
    /// a filter for vectors may.
    reaches_out: bool,
    /// Whether every vector is compared, however many are asked for. That is
    /// how the objects in the hits are found.
    is_exact: bool,
    now: i128,
    occasion: &'a Occasion,
    splits: Arc<Together>,
    spent: &'a Spent,
    named: RefCell<Vec<(String, Box<dyn Query>)>>,
    shown: RefCell<Vec<Shown>>,
}

/// What a request has cost so far, and what is true for all of it.
struct Spent {
    /// Whether this is only to tell which words to mark. Clauses then say
    /// which field they are on, and those on vectors match everything.
    is_to_mark: bool,
    /// See [`ToMark::by_words`].
    by_words: Cell<bool>,
    /// What all patterns together may still cost.
    patterns: Cell<u64>,
    clauses: Cell<usize>,
    depth: Cell<usize>,
    /// The clauses about nested objects so far.
    nested: RefCell<Vec<NestedQuery>>,
    /// Whether nothing is shown of the objects that clauses are about.
    hides: Cell<bool>,
    /// Whether this is only to tell which of the clauses with a name match
    /// something else than what they are about.
    is_elsewhere: bool,
    /// Whether that is to be found out about clauses in others.
    names_all: bool,
    /// Clauses with a name so far.
    names: Cell<usize>,
}

impl Spent {
    fn new(is_to_mark: bool) -> Self {
        let (by_words, clauses, depth, nested, hides, names) = Default::default();
        let patterns = Cell::new(MAX_PATTERN_EFFORT);
        let (is_elsewhere, names_all) = (false, true);
        Self { is_to_mark, by_words, patterns, clauses, depth, nested, hides, is_elsewhere, names_all, names }
    }
}

impl Building<'_> {
    /// Those the query is run on.
    fn splits(&self) -> &Arc<Together> {
        &self.splits
    }

    /// Makes clauses whose nested objects are not shown, whatever these say.
    fn hidden<T>(&self, build: impl FnOnce() -> Result<T>) -> Result<T> {
        let before = self.spent.hides.replace(true);
        let built = build();
        self.spent.hides.set(before);
        built
    }
}

/// Fields every document has in Elasticsearch and that are not kept in a
/// form that can be searched here.
pub(crate) const NOT_SEARCHED: &[&str] = &["_tier"];

/// The documents as they were sent, which are only there to be read.
pub(crate) const SOURCE: &str = "_source";

/// Clauses Elasticsearch has and this does not, yet.
const NOT_YET: &[&str] =
    &["has_child", "has_parent", "parent_id", "percolate", "rule", "semantic", "text_expansion"];

/// For telling what a clause that is misspelt may have meant.
const CLAUSES: &[&str] = &[
    "bitmap_terms",
    "bool",
    "boosting",
    "combined_fields",
    "constant_score",
    "dense_vector",
    "dis_max",
    "distance_feature",
    "exists",
    "field_masking_span",
    "function_score",
    "fuzzy",
    "geo_bounding_box",
    "geo_distance",
    "geo_grid",
    "geo_polygon",
    "geo_shape",
    "ids",
    "intervals",
    "knn",
    "match",
    "match_all",
    "match_bool_prefix",
    "match_none",
    "match_phrase",
    "match_phrase_prefix",
    "more_like_this",
    "multi_match",
    "nested",
    "prefix",
    "query_string",
    "range",
    "rank_feature",
    "regexp",
    "script",
    "script_score",
    "shape",
    "simple_query_string",
    "span_containing",
    "span_first",
    "span_multi",
    "span_near",
    "span_not",
    "span_or",
    "span_term",
    "span_within",
    "sparse_vector",
    "term",
    "terms",
    "terms_set",
    "weighted_tokens",
    "wildcard",
    "wrapper",
];

impl<'a> Building<'a> {
    fn new(index: &'a QueryBuilder, occasion: &'a Occasion, spent: &'a Spent) -> Self {
        let (named, shown) = Default::default();
        let place = Place { level: index.level(), ..Place::default() };
        Self {
            index,
            root: index,
            place,
            reaches_out: false,
            is_exact: false,
            now: occasion.now,
            occasion,
            splits: index.among(occasion),
            spent,
            named,
            shown,
        }
    }

    /// The same for clauses about something else.
    fn at(&self, index: &'a QueryBuilder, place: Place) -> Self {
        let own = Self::new(index, self.occasion, self.spent);
        Self { root: self.root, is_exact: self.is_exact, place, ..own }
    }

    fn done(self, query: Box<dyn Query>) -> Built {
        let (named, shown) = (self.named.into_inner(), self.shown.into_inner());
        Built { query, named, shown, nested: Vec::new() }
    }
}

impl Building<'_> {
    fn clause(&self, dsl: &Value) -> Result<Box<dyn Query>> {
        let Value::Object(object) = dsl else {
            return Err(unreadable("[_na] query malformed, must start with start_object"));
        };
        let mut entries = object.iter();
        let (kind, body) = match (entries.next(), entries.next()) {
            (Some(only), None) => only,
            (None, _) => return Err(illegal("query malformed, empty clause found")),
            (Some((first, _)), _) => {
                return Err(unreadable(format!(
                    "[{first}] malformed query, expected [END_OBJECT] but found [FIELD_NAME]"
                )));
            }
        };
        if self.reaches_out
            && let Some(query) = self.further_out(kind, body)?
        {
            return Ok(query);
        }
        if let Some(level) = self.level_of(body) {
            let inside = self.at(level, Place { level: level.level(), ..Place::default() });
            let inner = inside.deeper(|| inside.clause_of(kind, body))?.into();
            return Ok(Box::new(Bare { inner, level: level.level() }));
        }
        let made = match self.deeper(|| self.clause_of(kind, body)) {
            // No document has a value in a field that is not mapped.
            Err(Error::Problem(problem)) if problem.kind == UNMAPPED => Box::new(EmptyQuery),
            Err(_) if self.spent.is_elsewhere => Box::new(EmptyQuery),
            made => made?,
        };
        // It may be about what these objects are in. That is no reason to
        // mark nothing in them.
        let is_beside = self.spent.is_to_mark && self.index.level().is_some() && !self.spent.hides.get();
        Ok(if is_beside && made.is::<EmptyQuery>() { Box::new(AllQuery) } else { made })
    }

    /// The clauses with a name in `dsl` that something here may match although
    /// they are about nested objects at the levels of `scopes`.
    fn named_elsewhere(&self, dsl: &Value, scopes: Vec<usize>) -> Vec<(String, Box<dyn Query>)> {
        let spent = Spent { is_elsewhere: true, ..Spent::new(false) };
        let own = Building::new(self.index, self.occasion, &spent);
        let place = Place { scopes, ..self.place.clone() };
        let building = Building { root: self.root, place, ..own };
        if building.clause(dsl).is_err() {
            return Vec::new();
        }
        let named = building.named.into_inner().into_iter();
        named.filter(|(_, query)| !query.is::<EmptyQuery>()).collect()
    }

    /// The nested objects that have the field a clause is on, if it is only
    /// looked at and does not say that it is about them.
    fn level_of(&self, body: &Value) -> Option<&QueryBuilder> {
        let named = body.as_object().filter(|_| self.spent.is_to_mark && !self.index.inside.is_empty())?;
        let has = |builder: &QueryBuilder, name: &str| builder.mapper().mapped(name).is_some();
        let unknown = named.keys().filter(|name| !has(self.index, name));
        unknown
            .map(|name| (self.index.holding(name), name))
            .find(|(level, name)| has(level, name))
            .map(|(l, _)| l)
    }

    /// Accounts for a clause and for being inside of it while it is made.
    fn deeper<T>(&self, make: impl FnOnce() -> Result<T>) -> Result<T> {
        self.count(1)?;
        let depth = &self.spent.depth;
        if depth.get() >= MAX_DEPTH {
            return Err(illegal(format!(
                "The nested depth of the query exceeds the maximum nested depth for bool queries set in \
                 [indices.query.bool.max_nested_depth]: [{MAX_DEPTH}]"
            )));
        }
        depth.set(depth.get() + 1);
        let made = make();
        depth.set(depth.get() - 1);
        made
    }

    /// Accounts for so many more clauses.
    fn count(&self, more: usize) -> Result<()> {
        let clauses = &self.spent.clauses;
        clauses.set(clauses.get() + more);
        if clauses.get() > MAX_CLAUSES { Err(too_many_clauses()) } else { Ok(()) }
    }

    fn clause_of(&self, kind: &str, body: &Value) -> Result<Box<dyn Query>> {
        match kind {
            "match_all" => self.match_all(body),
            "match_none" => self.match_none(body),
            "match" => self.match_clause(body),
            "match_bool_prefix" => self.match_bool_prefix(body),
            "match_phrase" => self.match_phrase(body),
            "match_phrase_prefix" => self.match_phrase_prefix(body),
            "multi_match" => self.multi_match(body),
            "combined_fields" => self.combined_fields(body),
            "dis_max" => self.dis_max(body),
            "constant_score" => self.constant_score(body),
            "boosting" => self.boosting(body),
            "function_score" => self.function_score(body),
            "bool" => self.bool_clause(body),
            "term" => self.term_clause(body),
            "terms" => self.terms(body),
            "terms_set" => self.terms_set(body),
            "bitmap_terms" => self.bitmap_terms(body),
            "wrapper" => self.wrapper(body),
            "ids" => self.ids(body),
            "range" => self.range(body),
            "exists" => self.exists_clause(body),
            "nested" => self.nested(body),
            "more_like_this" => self.more_like_this(body),
            "prefix" => self.prefix(body),
            "wildcard" => self.wildcard(body),
            "regexp" => self.regexp(body),
            "fuzzy" => self.fuzzy(body),
            "script" => self.script(body),
            "script_score" => self.script_score(body),
            "intervals" => self.intervals(body),
            "geo_bounding_box" => self.geo_bounding_box(body),
            "geo_distance" => self.geo_distance(body),
            "geo_grid" => self.geo_grid(body),
            "geo_polygon" => self.geo_polygon(body),
            "geo_shape" => self.shape_clause("geo_shape", Plane::Earth, body),
            "shape" => self.shape_clause("shape", Plane::Flat, body),
            "knn" => self.knn(body),
            "dense_vector" => self.dense_vector(body),
            "sparse_vector" => self.sparse_vector(body),
            "weighted_tokens" => self.weighted_tokens(body),
            "rank_feature" => self.rank_feature(body),
            "distance_feature" => self.distance_feature(body),
            "query_string" => self.query_string(body),
            "simple_query_string" => self.simple_query_string(body),
            span if spans::SPANS.contains(&span) => self.span_clause(span, body),
            other if NOT_YET.contains(&other) => Err(not_yet(format!("query [{other}]"))),
            other => Err(unknown_clause(other)),
        }
    }

    /// Notes, for those who want to know, that a clause is on field `name`,
    /// and which words it finds if the query does not tell.
    fn on(
        &self,
        name: &str,
        words: impl FnOnce() -> Option<Wanted>,
        query: Box<dyn Query>,
    ) -> Box<dyn Query> {
        if !self.spent.is_to_mark {
            return query;
        }
        let whole = self.index.mapper.whole_name(name);
        let own = self.index.mapper.mapped(name).map_or(&*whole, |field| &field.name);
        Named::boxed(own, words(), query)
    }

    /// Applies what every clause may have: a boost and a name.
    fn finish(&self, options: &Options<'_>, query: Box<dyn Query>) -> Result<Box<dyn Query>> {
        let query = boosted(query, options.boost()?);
        self.named_as(&options.name()?, query)
    }

    fn named_as(&self, name: &Option<String>, query: Box<dyn Query>) -> Result<Box<dyn Query>> {
        if let Some(name) = name {
            self.spent.names.set(self.spent.names.get() + 1);
            self.named.borrow_mut().push((name.clone(), query.box_clone()));
        }
        Ok(query)
    }

    /// The analyzer an option names.
    fn named_analyzer(&self, options: &Options<'_>) -> Result<Option<Analyzer>> {
        let Some(name) = options.text("analyzer")? else { return Ok(None) };
        let found = self.index.mapper.analyzer(&name);
        found.map(Some).map_err(|_| unfit(format!("[{}] analyzer [{name}] not found", options.clause)))
    }
}

/// Whether a query is about where words stand.
pub(crate) fn is_positional(query: &dyn Query) -> bool {
    query.is::<PositionalQuery<phrases::Phrase>>()
        || query.is::<PositionalQuery<intervals::Intervals>>()
        || query.is::<PositionalQuery<spans::Spans>>()
        || query.is::<PositionalQuery<Shingles>>()
        || query.is::<shingles::ShingledWord>()
}

/// What a query on where words stand asks for, as Lucene writes it.
pub(crate) fn positions_text(query: &dyn Query, schema: &Schema) -> Option<String> {
    fn text<S: Shape>(query: &dyn Query, schema: &Schema) -> Option<String> {
        query.downcast_ref::<PositionalQuery<S>>().map(|query| query.shape().text(schema))
    }
    text::<phrases::Phrase>(query, schema)
        .or_else(|| text::<intervals::Intervals>(query, schema))
        .or_else(|| text::<spans::Spans>(query, schema))
        .or_else(|| text::<Shingles>(query, schema))
}

/// The words of a query as an analyzer gives them, unless its synonyms make
/// too many of them.
fn pieces_by(analyzer: &Analyzer, text: &str) -> Result<Vec<Piece>> {
    analyzer.analyze_query(text, MAX_CLAUSES).ok_or_else(too_many_clauses)
}

fn too_many_clauses() -> Error {
    unfit(format!(
        "failed to create query: Query contains too many nested clauses; maxClauseCount is set to {MAX_CLAUSES}"
    ))
}

fn unknown_clause(name: &str) -> Error {
    let mut near: Vec<(usize, &str)> = CLAUSES
        .iter()
        .filter(|_| name.len() < 100)
        .map(|known| (crate::fuzzy::edit_distance(name, known), *known))
        .filter(|(edits, known)| edits * 2 < known.len().max(name.len()))
        .collect();
    near.sort_unstable();
    let near: Vec<&str> = near.into_iter().map(|(_, known)| known).collect();
    let meant = match &near[..] {
        [] => String::new(),
        [only] => format!(" did you mean [{only}]?"),
        several => format!(" did you mean any of [{}]?", several.join(", ")),
    };
    let cause = Problem::bad("named_object_not_found_exception", format!("unknown field [{name}]"));
    Problem::bad("parsing_exception", format!("unknown query [{name}]{meant}")).because(cause).into()
}
