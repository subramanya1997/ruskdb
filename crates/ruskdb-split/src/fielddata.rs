//! Texts whose mapping asks for their words to be read document by document.
//! They have no column. The name that stands for one says what the words are and
//! which of them count.

use ruskdb_analysis::{Analyzer, Expansion};
use ruskdb_common::FieldMapping;

use crate::flattened::KEY_END;

/// The most words in a row that are put together.
const LONGEST_ROW: usize = 32;

/// What there is to know of the words of a text to read them document by
/// document.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Fielddata {
    pub frequencies: Frequencies,
    /// What has to be made of the words in the index first, which are not those
    /// that the analyzer gives.
    pub expansion: Option<Expansion>,
}

impl Fielddata {
    /// `None` unless the mapping of a text asks for it. An error tells why the
    /// words cannot be had from the index, which has them from `analyzer` and
    /// leaves `gap` places between values. One that `is_older` may lack some.
    pub(crate) fn of(
        mapping: &FieldMapping,
        analyzer: Option<&Analyzer>,
        gap: usize,
        is_older: bool,
    ) -> Option<Result<Self, &'static str>> {
        let frequencies = Frequencies::of(mapping)?;
        let expansion = analyzer.and_then(Analyzer::expansion);
        let has_places = !matches!(mapping.text("index_options"), Some("docs" | "freqs"));
        let why = match (analyzer, expansion) {
            (Some(analyzer), _) if analyzer.adds_synonyms() => {
                "its analyzer adds synonyms, which the index does not have"
            }
            // Nothing is next to the only word of a value.
            (Some(analyzer), Some(Expansion::Shingle { unigrams: true, .. })) if analyzer.single_word() => {
                return Some(Ok(Self { frequencies, expansion: None }));
            }
            (Some(analyzer), Some(Expansion::Shingle { max, .. })) => match () {
                () if !has_places || analyzer.single_position() => {
                    "its analyzer makes shingles, and the index does not have the places of its words"
                }
                () if is_older || !analyzer.keeps_rows() => {
                    "its analyzer makes shingles, and the index does not tell which of its words are next to \
                     each other: others may have been dropped or added"
                }
                () if gap == 0 => "its analyzer makes shingles, and there is no gap between its values",
                () if max > LONGEST_ROW => "its analyzer makes shingles of more than 32 words",
                () => return Some(Ok(Self { frequencies, expansion })),
            },
            _ => return Some(Ok(Self { frequencies, expansion })),
        };
        Some(Err(why))
    }

    /// What stands for the column of a field.
    pub(crate) fn column(&self, field: &str) -> String {
        let Frequencies { least, most, min_documents } = self.frequencies;
        let made = match self.expansion {
            None => String::new(),
            Some(Expansion::Prefix { min, max }) => format!(",beginnings,{min},{max}"),
            Some(Expansion::Shingle { min, max, unigrams: false }) => format!(",rows,{min},{max}"),
            Some(Expansion::Shingle { min, max, unigrams: true }) => format!(",words,{min},{max}"),
        };
        format!("{field}{KEY_END}{KEY_END}{least},{most},{min_documents}{made}")
    }

    /// Reads what [`column_and_key`](crate::column_and_key) gives as the key
    /// if the name stands for such a column. No key of an object is like that.
    pub fn of_key(key: &str) -> Option<Self> {
        let mut parts = key.strip_prefix(KEY_END)?.split(',');
        let (least, most) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
        let frequencies = Frequencies { least, most, min_documents: parts.next()?.parse().ok()? };
        let Some(made) = parts.next() else { return Some(Self { frequencies, expansion: None }) };
        let (min, max) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
        let expansion = Some(match made {
            "beginnings" => Expansion::Prefix { min, max },
            _ => Expansion::Shingle { min, max, unigrams: made == "words" },
        });
        Some(Self { frequencies, expansion })
    }
}

/// Which words of a segment are left out, by how many of its documents they
/// are in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frequencies {
    /// Up to 1 these are shares of the documents that have the field.
    least: f64,
    most: f64,
    /// All words count in a segment where fewer documents have the field.
    min_documents: i64,
}

impl Default for Frequencies {
    fn default() -> Self {
        Self { least: 0.0, most: f64::from(i32::MAX), min_documents: 0 }
    }
}

impl Frequencies {
    /// `None` unless the mapping of a text asks for it.
    fn of(mapping: &FieldMapping) -> Option<Self> {
        if !mapping.flag("fielddata", false) {
            return None;
        }
        let filter = mapping.options.get("fielddata_frequency_filter");
        let number = |name: &str| filter?.get(name)?.as_f64();
        let all = Self::default();
        Some(Self {
            least: number("min").unwrap_or(all.least),
            most: number("max").unwrap_or(all.most),
            min_documents: number("min_segment_size").map_or(all.min_documents, |n| n as i64),
        })
    }

    /// Whether every word counts wherever it is.
    pub fn takes_all(&self) -> bool {
        self.least <= 0.0 && self.most >= f64::from(i32::MAX)
    }

    /// How many documents a word has to be in at least and at most, if so many
    /// have the field.
    pub fn within(&self, documents: u32) -> (u32, u32) {
        if i64::from(documents) < self.min_documents {
            return (0, u32::MAX);
        }
        let count =
            |limit: f64| if limit > 1.0 { limit as u32 } else { (limit * f64::from(documents)) as u32 };
        (count(self.least), count(self.most))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_says_what_the_words_are_and_which_count() {
        let some = Frequencies { least: 0.25, most: 7.0, min_documents: -1 };
        let made = [
            None,
            Some(Expansion::Prefix { min: 1, max: 20 }),
            Some(Expansion::Shingle { min: 2, max: 3, unigrams: true }),
            Some(Expansion::Shingle { min: 2, max: 2, unigrams: false }),
        ];
        for (frequencies, expansion) in
            [Frequencies::default(), some].into_iter().flat_map(|f| made.map(|expansion| (f, expansion)))
        {
            let fielddata = Fielddata { frequencies, expansion };
            let name = fielddata.column("a.b");
            let (field, key) = crate::column_and_key(&name);
            assert_eq!((field, Fielddata::of_key(key.unwrap())), ("a.b", Some(fielddata)));
        }
        assert_eq!(Fielddata::of_key("a,b"), None);
    }

    #[test]
    fn limits_are_shares_or_counts() {
        let of = |least, most, min_documents| Frequencies { least, most, min_documents };
        assert_eq!(of(0.5, 1.0, 0).within(5), (2, 5));
        assert_eq!(of(2.0, 100.0, 0).within(5), (2, 100));
        assert_eq!(of(2.0, 100.0, 6).within(5), (0, u32::MAX));
        assert_eq!(of(-1.0, 1.5, 0).within(5), (0, 1));
        assert!(Frequencies::default().takes_all() && !of(0.0, 9.0, 0).takes_all());
    }
}
