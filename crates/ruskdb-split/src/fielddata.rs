//! Texts whose mapping asks for their words to be read document by document.
//! They have no column. The name that stands for one says which words count.

use ruskdb_common::FieldMapping;

use crate::flattened::KEY_END;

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
    pub(crate) fn of(mapping: &FieldMapping) -> Option<Self> {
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

    /// What stands for the column of a field.
    pub(crate) fn column(&self, field: &str) -> String {
        let Self { least, most, min_documents } = self;
        format!("{field}{KEY_END}{KEY_END}{least},{most},{min_documents}")
    }

    /// Reads what [`column_and_key`](crate::column_and_key) gives as the key
    /// if the name stands for such a column. No key of an object is like that.
    pub fn of_key(key: &str) -> Option<Self> {
        let mut parts = key.strip_prefix(KEY_END)?.split(',');
        let least = parts.next()?.parse().ok()?;
        let most = parts.next()?.parse().ok()?;
        Some(Self { least, most, min_documents: parts.next()?.parse().ok()? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_says_which_words_count() {
        let some = Frequencies { least: 0.25, most: 7.0, min_documents: -1 };
        for frequencies in [Frequencies::default(), some] {
            let name = frequencies.column("a.b");
            let (field, key) = crate::column_and_key(&name);
            assert_eq!((field, Frequencies::of_key(key.unwrap())), ("a.b", Some(frequencies)));
        }
        assert_eq!(Frequencies::of_key("a,b"), None);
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
