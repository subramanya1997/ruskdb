//! Queries written as text: `query_string` and `simple_query_string`.
//!
//! Each syntax has a parser of its own. Both ask [`Asked`] for what the
//! words, phrases and patterns they come across are in the fields that are
//! searched, and put these together as [`Made`].

mod full;
mod lexer;
mod simple;

use ruskdb_analysis::{Analyzer, Piece};
use ruskdb_common::{Error, FieldType, Problem, Result};
use serde_json::{Map, Value};
use tantivy::query::{AllQuery, EmptyQuery, Occur, Query};

use super::automaton::DEFAULT_STATES;
use super::compound::{combined, with_beside};
use super::constant::{ConstantQuery, everything_scored};
use super::full_text::Matching;
use super::guarded::union;
use super::options::{
    Fuzziness, Minimum, Options, conjunction, failed_to_create, illegal, is_not_yet, not_yet, scalar_text,
    token, unfit, unreadable,
};
use super::pattern::{Rewrite, boosted};
use super::regexp::Flags;
use super::telling::BestOf;
use super::term_level::{Near, outside_of_operators, reach_options};
use super::{Building, MAX_DEPTH, NOT_SEARCHED, dates};

/// Clauses a text comes to, while more may be added and it is not known how
/// many of them are needed.
enum Made {
    One(Box<dyn Query>),
    Several {
        clauses: Vec<(Occur, Made)>,
        /// What only adds to the score.
        beside: Vec<Box<dyn Query>>,
        boost: f32,
        depth: usize,
    },
}

impl Made {
    fn nothing() -> Self {
        Self::One(Box::new(EmptyQuery))
    }

    fn several(clauses: Vec<(Occur, Made)>) -> Result<Self> {
        let inside = clauses.iter().map(|(_, made)| made.depth()).max();
        let depth = 1 + inside.unwrap_or(0);
        if depth > MAX_DEPTH {
            return Err(illegal(format!("a query string can be nested at most {MAX_DEPTH} levels deep")));
        }
        Ok(Self::Several { clauses, beside: Vec::new(), boost: 1.0, depth })
    }

    /// Another clause for what has several.
    fn and(self, occur: Occur, made: Made) -> Result<Self> {
        match self {
            Self::Several { mut clauses, beside, boost, depth } if made.depth() < depth => {
                clauses.push((occur, made));
                Ok(Self::Several { clauses, beside, boost, depth })
            }
            Self::Several { mut clauses, beside, boost, .. } => {
                clauses.push((occur, made));
                Ok(Self::several(clauses)?.with_beside(beside).boosted(boost))
            }
            one => Self::several(vec![(occur, one), (occur, made)]),
        }
    }

    fn depth(&self) -> usize {
        match self {
            Self::One(_) => 0,
            Self::Several { depth, .. } => *depth,
        }
    }

    fn with_beside(self, more: Vec<Box<dyn Query>>) -> Self {
        match self {
            Self::Several { clauses, boost, depth, .. } => {
                Self::Several { clauses, beside: more, boost, depth }
            }
            one => one,
        }
    }

    fn scored(self) -> Self {
        match self {
            Self::One(query) => Self::One(everything_scored(query)),
            several => several,
        }
    }

    fn boosted(self, by: f32) -> Self {
        match self {
            Self::One(query) => Self::One(boosted(query, by)),
            Self::Several { clauses, beside, boost, depth } => {
                Self::Several { clauses, beside, boost: boost * by, depth }
            }
        }
    }

    /// Notes of each clause that it is on field `name`.
    fn on(self, building: &Building<'_>, name: &str) -> Self {
        self.each(&|query| building.on(name, || None, query))
    }

    /// The same with each of its queries changed.
    fn each(self, change: &impl Fn(Box<dyn Query>) -> Box<dyn Query>) -> Self {
        match self {
            Self::One(query) => Self::One(change(query)),
            Self::Several { clauses, beside, boost, depth } => Self::Several {
                clauses: clauses.into_iter().map(|(occur, made)| (occur, made.each(change))).collect(),
                beside: beside.into_iter().map(change).collect(),
                boost,
                depth,
            },
        }
    }

    /// The query for it, of whose own clauses so many are needed.
    fn query(self, minimum: Option<&Minimum>) -> Box<dyn Query> {
        let (clauses, beside, boost) = match self {
            Self::One(query) => return query,
            Self::Several { clauses, beside, boost, .. } => (clauses, beside, boost),
        };
        let optional = clauses.iter().filter(|(occur, _)| *occur == Occur::Should).count();
        let required = minimum.map_or(0, |minimum| minimum.required(optional));
        let clauses = clauses.into_iter().map(|(occur, made)| (occur, made.query(None)));
        boosted(with_beside(combined(clauses.collect(), required), beside), boost)
    }
}

/// What a text searched in several fields does with the scores of each.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    BestFields,
    MostFields,
    CrossFields,
    Phrase,
    PhrasePrefix,
    BoolPrefix,
}

impl Kind {
    fn parse(name: Option<&str>) -> Result<Self> {
        Ok(match name.map(str::to_ascii_lowercase).as_deref() {
            None | Some("best_fields") => Self::BestFields,
            Some("most_fields") => Self::MostFields,
            Some("cross_fields") => Self::CrossFields,
            Some("phrase") => Self::Phrase,
            Some("phrase_prefix") => Self::PhrasePrefix,
            Some("bool_prefix") => Self::BoolPrefix,
            Some(_) => {
                let why = format!(
                    "failed to parse [multi_match] query type [{}]. unknown type.",
                    name.unwrap_or_default()
                );
                return Err(Problem::bad("parse_exception", why).into());
            }
        })
    }

    fn tie_breaker(self) -> f32 {
        if matches!(self, Self::MostFields | Self::BoolPrefix) { 1.0 } else { 0.0 }
    }
}

/// How the parts of a text are looked for.
struct Asked<'a> {
    building: &'a Building<'a>,
    clause: &'a str,
    /// Where parts that name no field are looked for.
    fields: Vec<(String, f32)>,
    /// The one field that is searched unless the text says otherwise.
    default_field: Option<String>,
    everywhere: bool,
    matching: Matching<'a>,
    kind: Kind,
    /// The share of the scores of all but the best field that counts.
    tie_breaker: f32,
    phrase_tie_breaker: f32,
    quote_analyzer: Option<Analyzer>,
    quote_suffix: Option<String>,
    analyzed_wildcards: bool,
    leading_wildcard: bool,
    slop: i32,
    /// For a word with `~` and nothing after it.
    fuzziness: Fuzziness,
    near: Near,
    rewrite: Rewrite,
    states: u32,
    time_zone: Option<String>,
}

/// One end of a range, and whether it belongs to it.
type Bound = Option<(String, bool)>;

impl Asked<'_> {
    /// The fields a part of the text is for.
    fn fields_of(&self, field: Option<&str>) -> Result<Vec<(String, f32)>> {
        match field {
            None => Ok(self.fields.clone()),
            Some("*") if self.everywhere => Ok(self.fields.clone()),
            Some(name) => self.building.fields_called(name),
        }
    }

    /// Looks for a part in all of `fields`. It is left out if it has no
    /// words in any of them.
    fn in_each(
        &self,
        fields: Vec<(String, f32)>,
        tie_breaker: f32,
        make: impl Fn(&Building<'_>, &str) -> Result<Option<Made>>,
    ) -> Result<Option<Made>> {
        self.building.count(fields.len().max(1))?;
        if fields.is_empty() {
            return Ok(Some(Made::nothing()));
        }
        let alone = fields.len() == 1;
        let mut each = Vec::with_capacity(fields.len());
        for (name, boost) in fields {
            let elsewhere = self.building.reaching(&name);
            let there = elsewhere.as_ref().unwrap_or(self.building);
            let made = match make(there, &name) {
                // What only is not known here is no reason to find nothing in
                // the one field asked for.
                Err(Error::Problem(why)) if self.matching.lenient && !(alone && is_not_yet(&why)) => {
                    Some(Made::nothing())
                }
                Ok(Some(Made::One(query))) => Some(Made::One(there.of_documents(&name, query))),
                made => made?,
            };
            let made = made.map(|made| made.scored().on(there, &name).boosted(boost));
            each.extend(made.map(|made| match elsewhere {
                Some(_) => made.each(&|query| self.building.joined_in(query, there.index.level())),
                None => made,
            }));
        }
        if each.len() < 2 {
            return Ok(each.pop());
        }
        let mut each: Vec<Box<dyn Query>> = each.into_iter().map(|made| made.query(None)).collect();
        each.retain(|query| !query.is::<EmptyQuery>());
        Ok(Some(Made::One(match each.len() {
            0 | 1 => union(each),
            _ => BestOf::boxed(each, tie_breaker),
        })))
    }

    fn exists(there: &Building<'_>, name: &str) -> Result<Option<Made>> {
        let query = everything_scored(there.exists(name)?);
        // The word this looks for is the name of the field, not one in it.
        Ok(Some(Made::One(there.on("_field_names", || None, query))))
    }

    /// What has a field, wherever that is.
    fn having(&self, name: &str) -> Result<Option<Made>> {
        let elsewhere = self.building.reaching(name);
        let there = elsewhere.as_ref().unwrap_or(self.building);
        let made = Self::exists(there, name)?;
        Ok(made.map(|made| made.each(&|query| self.building.joined_in(query, there.index.level()))))
    }

    /// Nothing, if there were no words to look for.
    fn some(query: Box<dyn Query>) -> Option<Made> {
        (!query.is::<AllQuery>()).then_some(Made::One(query))
    }

    /// Words, analyzed for each field.
    fn text(&self, field: Option<&str>, text: &str) -> Result<Option<Made>> {
        if field == Some(EXISTS) {
            return self.having(text);
        }
        if let Some(name) = field.or(self.default_field.as_deref())
            && let Some((lower, upper)) = compared(text)
        {
            return self.range(Some(name), lower, upper);
        }
        let fields = self.fields_of(field)?;
        if self.kind == Kind::CrossFields && fields.len() > 1 {
            let value = Value::from(text);
            // Fields in which there is nothing left of it do not count.
            let matching = Matching { all_if_empty: false, ..self.matching.clone() };
            let query = self.building.across(&fields, &value, &matching, self.tie_breaker)?;
            return Ok(query.map(Made::One));
        }
        if let ([(name, _)], Some(_)) = (&fields[..], &self.time_zone)
            && matches!(self.building.home(name).mapper.field(name), Some((_, FieldType::Date)))
        {
            let whole = || Some((text.to_string(), true));
            return self.range(field, whole(), whole());
        }
        let value = Value::from(text);
        self.in_each(fields, self.tie_breaker, |there, name| {
            let matching = &self.matching;
            let slop = || slop(self.slop);
            Ok(Self::some(match self.kind {
                Kind::Phrase => {
                    there.phrase_field(name, &value, slop()?, matching.analyzer.as_ref(), true)?
                }
                Kind::PhrasePrefix => {
                    let most = crate::fuzzy::MAX_EXPANSIONS as u32;
                    let analyzer = matching.analyzer.as_ref();
                    there.phrase_prefix_field(name, &value, slop()?, most, analyzer, true)?
                }
                _ => return self.words(there, name, &value),
            }))
        })
    }

    /// Each word of a text as a clause.
    fn words(&self, there: &Building<'_>, name: &str, value: &Value) -> Result<Option<Made>> {
        let field_type = there.index.type_of(name)?;
        if field_type != FieldType::Text {
            return Ok(Self::some(there.match_words(name, value, &self.matching)?));
        }
        let field = there.index.field(name)?.0;
        let found = there.words_of(name, field, value, &self.matching)?;
        self.building.count(found.each.len())?;
        let mut each = found.each;
        if each.len() < 2 {
            return Ok(each.pop().map(Made::One));
        }
        let clauses = each.into_iter().map(|query| (self.usual(), Made::One(query))).collect();
        Ok(Some(Made::several(clauses)?.with_beside(found.beside)))
    }

    /// What words next to each other are to a query.
    fn usual(&self) -> Occur {
        if self.matching.conjunction { Occur::Must } else { Occur::Should }
    }

    /// Words next to each other.
    fn phrase(&self, field: Option<&str>, text: &str, loose: i32) -> Result<Option<Made>> {
        if field == Some(EXISTS) {
            return self.having(text);
        }
        let mut fields = self.fields_of(field)?;
        if let Some(suffix) = &self.quote_suffix {
            for (name, _) in &mut fields {
                let quoted = format!("{name}{suffix}");
                if self.building.home(&quoted).mapper.field(&quoted).is_some() {
                    *name = quoted;
                }
            }
        }
        let value = Value::from(text);
        let analyzer = self.quote_analyzer.as_ref().or(self.matching.analyzer.as_ref());
        self.in_each(fields, self.phrase_tie_breaker, |there, name| {
            Ok(Self::some(there.phrase_field(name, &value, slop(loose)?, analyzer, true)?))
        })
    }

    /// Words a few letters away from one.
    fn near(&self, field: Option<&str>, text: &str, fuzziness: Fuzziness) -> Result<Option<Made>> {
        self.in_each(self.fields_of(field)?, self.tie_breaker, |there, name| {
            let near = Near { fuzziness, ..self.near };
            let folded = self.folded(there, name, text)?;
            Ok(Some(Made::One(there.near_word(name, &folded, &near)?)))
        })
    }

    /// A part of a word as it is indexed.
    fn folded(&self, there: &Building<'_>, name: &str, text: &str) -> Result<String> {
        match (&self.matching.analyzer, there.index.type_of(name)?) {
            (Some(analyzer), FieldType::Text) => Ok(analyzer.fold(text)),
            _ => there.as_indexed(name, text.to_string()),
        }
    }

    /// Words that begin with a text.
    fn beginning(&self, field: Option<&str>, text: &str) -> Result<Option<Made>> {
        self.in_each(self.fields_of(field)?, self.tie_breaker, |there, name| {
            let starting = |text: String| there.starting_with(name, &text, false, self.rewrite);
            let is_text = there.index.type_of(name)? == FieldType::Text;
            if !self.analyzed_wildcards || !is_text {
                return Ok(Some(Made::One(starting(self.folded(there, name, text)?)?)));
            }
            // All words but the last are whole.
            let pieces = there.pieces_of(name, text, self.matching.analyzer.as_ref())?;
            let mut places: Vec<(usize, Vec<String>)> = Vec::new();
            for piece in pieces {
                let (position, words) = match piece {
                    Piece::Word { position, text } => (position, vec![text]),
                    Piece::Any { position, alternatives, .. } => {
                        let mut single = alternatives.into_iter().filter(|way| way.len() == 1);
                        (position, single.by_ref().flatten().map(|(_, word)| word).collect())
                    }
                };
                match places.last_mut() {
                    Some((at, known)) if *at == position => known.extend(words),
                    _ => places.push((position, words)),
                }
            }
            let last = places.len().saturating_sub(1);
            self.building.count(places.iter().map(|(_, words)| words.len()).sum())?;
            let mut each = Vec::with_capacity(places.len());
            for (n, (_, words)) in places.into_iter().enumerate() {
                let find = |word: String| match n == last {
                    true => starting(word),
                    false => there.exact(name, &Value::from(word)),
                };
                let any = words.into_iter().map(find).collect::<Result<Vec<_>>>()?;
                each.push((self.usual(), Made::One(union(any))));
            }
            Ok(Some(match each.len() {
                0 => Made::nothing(),
                1 => each.remove(0).1,
                _ => Made::several(each)?,
            }))
        })
    }

    /// Words like a text with `*` and `?` in it, or any at all.
    fn pattern(&self, field: Option<&str>, pattern: &str) -> Result<Option<Made>> {
        if pattern == "*" {
            if field == Some("*") || (field.is_none() && self.everywhere) {
                return Ok(Some(Made::One(ConstantQuery::boxed(Box::new(AllQuery), 1.0))));
            }
            let mut fields = self.fields_of(field)?;
            let one = field.or(self.default_field.as_deref()).filter(|name| !name.contains('*'));
            if let (true, Some(name)) = (fields.is_empty() && !self.building.index.is_old(), one) {
                // An object is no field, but there may be something in it.
                fields.push((name.to_owned(), 1.0));
            }
            return self.in_each(fields, 0.0, Self::exists);
        }
        self.in_each(self.fields_of(field)?, self.tie_breaker, |there, name| {
            let folded = match &self.matching.analyzer {
                Some(analyzer) if there.index.type_of(name)? == FieldType::Text => {
                    outside_of_operators(pattern, |part| Ok(analyzer.fold(&part)))?
                }
                _ => outside_of_operators(pattern, |part| there.as_indexed(name, part))?,
            };
            Ok(Some(Made::One(there.shaped_like(name, &folded, false, self.rewrite)?)))
        })
    }

    /// Words that a regular expression describes.
    fn expression(&self, field: Option<&str>, pattern: &str) -> Result<Option<Made>> {
        let (length, most) = (pattern.chars().count(), self.building.index.settings.max_regex_length);
        if length > most {
            return Err(failed_to_create(format!(
                "The length of regex [{length}] used in the [{}] has exceeded the allowed maximum of [{most}]. \
                 This maximum can be set by changing the [index.max_regex_length] index level setting.",
                self.clause
            )));
        }
        self.in_each(self.fields_of(field)?, self.tie_breaker, |there, name| {
            let query = there.regular(name, pattern, Flags::ALL, false, self.states, self.rewrite)?;
            Ok(Some(Made::One(query)))
        })
    }

    fn range(&self, field: Option<&str>, lower: Bound, upper: Bound) -> Result<Option<Made>> {
        self.in_each(self.fields_of(field)?, self.tie_breaker, |there, name| {
            let folds = match there.index.type_of(name)? {
                FieldType::Text => true,
                kind => kind == FieldType::Keyword && self.matching.analyzer.is_some(),
            };
            let mut map = Map::new();
            let ends = [(&lower, ["gt", "gte"]), (&upper, ["lt", "lte"])];
            for (bound, keys) in ends {
                if let Some((text, inclusive)) = bound {
                    let text = match (&self.matching.analyzer, folds) {
                        (_, false) => text.clone(),
                        (Some(analyzer), _) => analyzer.fold(text),
                        (None, _) => self.folded(there, name, text)?,
                    };
                    map.insert(keys[usize::from(*inclusive)].to_string(), text.into());
                }
            }
            if let Some(zone) = &self.time_zone {
                map.insert("time_zone".to_string(), zone.as_str().into());
            }
            Ok(Some(Made::One(there.range_of(name, &Options::of("range", &map))?)))
        })
    }
}

/// The name of the field that stands for having a field.
const EXISTS: &str = "_exists_";

fn slop(slop: i32) -> Result<u32> {
    u32::try_from(slop).map_err(|_| failed_to_create(format!("Slop must be >= 0, got {slop}")))
}

/// What `>5` or `<=5` ask for.
fn compared(text: &str) -> Option<(Bound, Bound)> {
    let (sign, rest) = (text.chars().next()?, text.get(1..).filter(|rest| !rest.is_empty())?);
    if !matches!(sign, '<' | '>') {
        return None;
    }
    let (rest, inclusive) = match rest.strip_prefix('=') {
        Some(rest) if !rest.is_empty() => (rest, true),
        _ => (rest, false),
    };
    let bound = Some((rest.to_string(), inclusive));
    Some(if sign == '>' { (bound, None) } else { (None, bound) })
}

/// Whether one of these names of fields stands for all.
fn is_everything(names: &[Value]) -> bool {
    names.iter().any(|name| name.as_str().is_some_and(|name| name.split('^').next() == Some("*")))
}

impl Building<'_> {
    /// The fields a name with or without `*` in it stands for.
    fn fields_called(&self, name: &str) -> Result<Vec<(String, f32)>> {
        if name.contains('*') {
            return self.asked_fields(Some(&Value::from(name)));
        }
        if NOT_SEARCHED.contains(&name) {
            self.index.field(name)?;
        }
        let is_known = match self.reaches_out {
            true => self.home_of(name).is_some_and(|index| index.is_known(name)),
            false => self.index.is_known(name),
        };
        Ok(is_known.then(|| (name.to_string(), 1.0)).into_iter().collect())
    }

    /// The fields a clause searches where its text does not say, and whether
    /// these are all there are.
    fn searched(&self, options: &Options<'_>, one: Option<&str>) -> Result<(Vec<(String, f32)>, bool)> {
        match (options.get("fields"), one) {
            (Some(names @ Value::Array(each)), _) if !each.is_empty() => {
                Ok((self.asked_fields(Some(names))?, is_everything(each)))
            }
            (Some(names), _) if !names.is_array() => {
                Err(unreadable(format!("[{}] query does not support [fields]", options.clause)))
            }
            (_, Some(name)) => Ok((self.fields_called(name)?, name == "*")),
            _ => self.default_fields(),
        }
    }

    /// The same where the clause does not say either.
    pub(super) fn default_fields(&self) -> Result<(Vec<(String, f32)>, bool)> {
        let names = self.index.settings.default_fields.iter().map(|name| name.as_str().into());
        let names: Vec<Value> = names.collect();
        let everywhere = is_everything(&names);
        Ok((self.asked_fields(Some(&Value::Array(names)))?, everywhere))
    }

    /// What both clauses have, taken from the options they share.
    fn asked<'a>(&'a self, options: &Options<'a>, one: Option<&str>) -> Result<Asked<'a>> {
        let (fields, everywhere) = self.searched(options, one)?;
        let lenient = match options.has("lenient") {
            true => options.flag("lenient", false)?,
            false => everywhere || self.index.settings.lenient,
        };
        let (same, expansions, swaps) = reach_options(options)?;
        // Has to be a known one, and is not heeded by Elasticsearch either.
        Rewrite::parse(options.text("fuzzy_rewrite")?)?;
        Ok(Asked {
            building: self,
            clause: options.clause,
            fields,
            default_field: None,
            everywhere,
            matching: Matching {
                lenient,
                synonyms_as_phrases: options.flag("auto_generate_synonyms_phrase_query", true)?,
                ..Matching::plain(conjunction(options, "default_operator")?, self.named_analyzer(options)?)
            },
            kind: Kind::BestFields,
            tie_breaker: 1.0,
            phrase_tie_breaker: 0.0,
            quote_analyzer: None,
            quote_suffix: options.text("quote_field_suffix")?,
            analyzed_wildcards: options.flag("analyze_wildcard", false)?,
            leading_wildcard: true,
            slop: 0,
            fuzziness: Fuzziness::AUTO,
            near: Near { fuzziness: Fuzziness::AUTO, same, expansions, swaps, rewrite: None },
            rewrite: Rewrite::Constant,
            states: DEFAULT_STATES,
            time_zone: None,
        })
    }

    pub(super) fn query_string(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("query_string", body)?;
        options.only(&[
            "query",
            "fields",
            "default_field",
            "default_operator",
            "analyzer",
            "quote_analyzer",
            "allow_leading_wildcard",
            "analyze_wildcard",
            "auto_generate_synonyms_phrase_query",
            "enable_position_increments",
            "escape",
            "fuzziness",
            "fuzzy_max_expansions",
            "fuzzy_prefix_length",
            "fuzzy_rewrite",
            "fuzzy_transpositions",
            "lenient",
            "max_determinized_states",
            "minimum_should_match",
            "phrase_slop",
            "quote_field_suffix",
            "rewrite",
            "tie_breaker",
            "time_zone",
            "type",
        ])?;
        let given = options.iter().find(|(key, _)| *key == "query");
        let text = match given.map(|(_, value)| value) {
            None => return Err(unreadable("[query_string] must be provided with a [query]")),
            Some(Value::Null) => {
                return Err(unreadable("[query_string] unknown token [VALUE_NULL] after [query]"));
            }
            Some(Value::Array(_) | Value::Object(_)) => {
                return Err(unreadable("[query_string] query does not support [query]"));
            }
            Some(text) => scalar_text(text)?,
        };
        if self.index.is_old() && is_plain(&options) {
            return self.older_query_string(&options, &text);
        }
        if !options.flag("enable_position_increments", true)? {
            return Err(not_yet("[query_string] with [enable_position_increments] off"));
        }
        dates::zone(&options)?;
        let one = options.text("default_field")?;
        if one.is_some() && matches!(options.get("fields"), Some(Value::Array(names)) if !names.is_empty()) {
            let why = "Validation Failed: 1: [query_string] cannot use [fields] parameter in conjunction with \
                       [default_field];";
            return Err(failed_to_create(why));
        }
        let quoted = match options.text("quote_analyzer")? {
            None => None,
            Some(name) => Some(
                self.index
                    .mapper
                    .analyzer(&name)
                    .map_err(|_| unfit(format!("[query_string] quote_analyzer [{name}] not found")))?,
            ),
        };
        let kind = Kind::parse(options.text("type")?.as_deref())?;
        let tie_breaker = options.float("tie_breaker")?.unwrap_or(kind.tie_breaker());
        let mut asked = self.asked(&options, one.as_deref())?;
        asked.matching.prefix_last = kind == Kind::BoolPrefix;
        asked = Asked {
            kind,
            tie_breaker,
            phrase_tie_breaker: tie_breaker,
            default_field: one.filter(|name| !name.contains('*')),
            quote_analyzer: quoted,
            leading_wildcard: options.flag("allow_leading_wildcard", true)?,
            slop: options.whole("phrase_slop")?.unwrap_or(0),
            fuzziness: match options.get("fuzziness") {
                None => Fuzziness::AUTO,
                some => Fuzziness::parse(some)?,
            },
            rewrite: Rewrite::parse(options.text("rewrite")?)?.unwrap_or(Rewrite::Constant),
            states: options
                .whole("max_determinized_states")?
                .map_or(DEFAULT_STATES, |most| most.max(0) as u32),
            time_zone: options.text("time_zone")?,
            ..asked
        };
        let minimum = Minimum::parse(options.get("minimum_should_match"))?;
        if text.trim().is_empty() {
            return self.finish(&options, Box::new(EmptyQuery));
        }
        let text = if options.flag("escape", false)? { full::escaped(&text) } else { text };
        let made = full::parse(&text, &asked)?.unwrap_or_else(Made::nothing);
        self.finish(&options, made.query(minimum.as_ref()))
    }

    pub(super) fn simple_query_string(&self, body: &Value) -> Result<Box<dyn Query>> {
        const CLAUSE: &str = "simple_query_string";
        let options = Options::body(CLAUSE, body)?;
        let known = [
            "query",
            "fields",
            "default_operator",
            "flags",
            "analyzer",
            "analyze_wildcard",
            "auto_generate_synonyms_phrase_query",
            "fuzzy_max_expansions",
            "fuzzy_prefix_length",
            "fuzzy_transpositions",
            "lenient",
            "minimum_should_match",
            "quote_field_suffix",
            "boost",
            "_name",
        ];
        for (key, value) in options.iter() {
            let is_list = matches!(value, Value::Array(_));
            if !known.contains(&key.as_str()) || (is_list != (key == "fields") && !value.is_null()) {
                return Err(unreadable(format!("[{CLAUSE}] unsupported field [{key}]")));
            }
            if key == "query" && value.is_null() {
                return Err(unreadable(format!("[{CLAUSE}] unknown token [{}] after [{key}]", token(value))));
            }
        }
        let text = options.text("query")?;
        let text = text.ok_or_else(|| unreadable("[simple_query_string] query text missing"))?;
        if self.index.is_old() && is_plain(&options) {
            return self.older_query_string(&options, &text);
        }
        let signs = simple::Signs::parse(options.get("flags"))?;
        let minimum = Minimum::parse(options.get("minimum_should_match"))?;
        let asked = self.asked(&options, None)?;
        if text.trim() == "*" {
            return self.finish(&options, Box::new(AllQuery));
        }
        let query = match simple::parse(&text, signs, &asked)? {
            None => Box::new(EmptyQuery),
            // A minimum is for the clauses of the text, not for those of
            // one field.
            Some(made @ Made::Several { boost, .. }) if boost != 1.0 => made.query(None),
            Some(made) => made.query(minimum.as_ref()),
        };
        self.finish(&options, query)
    }
}

/// Whether a clause says nothing that was refused when older indexes were
/// written. What these answer to the rest stays what it was.
fn is_plain(options: &Options<'_>) -> bool {
    let known = ["query", "default_field", "fields", "default_operator", "boost", "_name"];
    // Neither does one that says what is the case anyway.
    let says_nothing = |value: &Value| matches!(value, Value::Null | Value::Bool(false));
    options.iter().all(|(key, value)| known.contains(&key.as_str()) || says_nothing(value))
}
