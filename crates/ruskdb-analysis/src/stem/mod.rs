//! Stemmers: they cut words down to a stem, so that the forms of a word meet.
//!
//! The Snowball ones come from a crate. The others are not in Snowball; the
//! files here give the same stems as Apache Lucene's (Apache-2.0), many of
//! which go back to Jacques Savoy's light stemmers (BSD).

mod asian;
mod germanic;
mod greek;
mod romance;
mod rslp;
mod slavic;
mod snowball;
mod uralic;

use std::collections::HashSet;

use ruskdb_common::Result;

use self::snowball::Snowball;
use crate::options::Options;
use crate::{Token, bad, english};

pub(crate) struct Stemmer {
    algorithm: Algorithm,
    /// Words to leave as they are.
    exclusions: HashSet<String>,
}

enum Algorithm {
    Snowball(Snowball),
    English(fn(&str) -> Option<String>),
    Possessive,
    Rules(fn(&mut Vec<char>)),
}

/// Longer than Lucene lets a word of an index be. Some algorithms would take
/// minutes over a word of megabytes.
const LONGEST: usize = 32_766;

impl Stemmer {
    /// The stemmer of a filter of this kind, or none if the kind is not a
    /// stemmer's.
    pub(crate) fn build(kind: &str, options: &Options) -> Result<Option<Self>> {
        use Algorithm::{English, Rules};
        let unknown = |language: &str| bad(format!("Invalid stemmer class specified: {language}"));
        let snowball = |language: &str| {
            Snowball::named(language).map(Algorithm::Snowball).ok_or_else(|| unknown(language))
        };
        let algorithm = match kind {
            "stemmer" => {
                let language = options.text("language").or_else(|| options.text("name"));
                let language = language.unwrap_or_else(|| "porter".into());
                if matches!(language.to_lowercase().as_str(), "dutch_kp" | "dutchkp" | "kp" | "lovins") {
                    return Err(bad(format!(
                        "stemmer [{language}] is not supported: in Elasticsearch it no longer returns any words"
                    )));
                }
                by_language(&language).ok_or_else(|| unknown(&language))?
            }
            "snowball" => {
                let language = options.text("language").unwrap_or_else(|| "English".into());
                snowball(&language)?
            }
            "porter_stem" => English(english::porter),
            "kstem" => English(english::kstem),
            "arabic_stem" => Rules(asian::arabic),
            "brazilian_stem" => Rules(romance::brazilian),
            "czech_stem" => Rules(slavic::czech),
            "dutch_stem" => snowball("Dutch")?,
            "french_stem" => snowball("French")?,
            "german_stem" => Rules(germanic::german),
            "persian_stem" => Rules(asian::persian),
            "russian_stem" => snowball("Russian")?,
            _ => return Ok(None),
        };
        let exclusions = options.list("stem_exclusion").unwrap_or_default().into_iter().collect();
        Ok(Some(Self { algorithm, exclusions }))
    }

    /// The one that takes `'s` off a word does so with keywords too.
    pub(crate) fn heeds_keywords(&self) -> bool {
        !matches!(self.algorithm, Algorithm::Possessive)
    }

    pub(crate) fn apply(&self, tokens: &mut [Token]) {
        let mut word = Vec::new();
        for token in tokens {
            if (token.keyword && self.heeds_keywords()) || self.exclusions.contains(&token.text) {
                continue;
            }
            if token.text.len() > LONGEST {
                continue;
            }
            match &self.algorithm {
                Algorithm::Snowball(stemmer) => {
                    token.text = stemmer.stem(&token.text);
                }
                Algorithm::English(stem) => {
                    if let Some(stem) = stem(&token.text) {
                        token.text = stem;
                    }
                }
                Algorithm::Possessive => {
                    if let Some(word) = english::possessive(&token.text) {
                        token.text = word;
                    }
                }
                Algorithm::Rules(stem) => {
                    word.clear();
                    word.extend(token.text.chars());
                    stem(&mut word);
                    token.text.clear();
                    token.text.extend(&word);
                }
            }
        }
    }
}

/// The names the `stemmer` filter knows, in any case. Some have a second
/// spelling without the underscore.
fn by_language(language: &str) -> Option<Algorithm> {
    use Algorithm::{English, Rules};
    Some(match language.to_lowercase().as_str() {
        "arabic" => Rules(asian::arabic),
        "bengali" => Rules(asian::bengali),
        "brazilian" => Rules(romance::brazilian),
        "bulgarian" => Rules(slavic::bulgarian),
        "czech" => Rules(slavic::czech),
        "english" | "porter" => English(english::porter),
        "porter2" => English(english::porter2),
        "kstem" | "light_english" | "lightenglish" => English(english::kstem),
        "minimal_english" | "minimalenglish" => English(english::minimal),
        "possessive_english" | "possessiveenglish" => Algorithm::Possessive,
        "light_finnish" | "lightfinnish" => Rules(uralic::finnish),
        "light_french" | "lightfrench" => Rules(romance::french_light),
        "minimal_french" | "minimalfrench" => Rules(romance::french_minimal),
        "galician" => Rules(rslp::galician),
        "minimal_galician" => Rules(rslp::galician_plural),
        "light_german" | "lightgerman" => Rules(germanic::german_light),
        "minimal_german" | "minimalgerman" => Rules(germanic::german_minimal),
        "greek" => Rules(greek::stem),
        "hindi" => Rules(asian::hindi),
        "light_hungarian" | "lighthungarian" => Rules(uralic::hungarian),
        "indonesian" => Rules(asian::indonesian),
        "light_italian" | "lightitalian" => Rules(romance::italian_light),
        "latvian" => Rules(slavic::latvian),
        "light_norwegian" | "lightnorwegian" => Rules(germanic::norwegian_light),
        "minimal_norwegian" | "minimalnorwegian" => Rules(germanic::norwegian_minimal),
        "light_nynorsk" | "lightnynorsk" => Rules(germanic::nynorsk_light),
        "minimal_nynorsk" | "minimalnynorsk" => Rules(germanic::nynorsk_minimal),
        "persian" => Rules(asian::persian),
        "light_portuguese" | "lightportuguese" => Rules(romance::portuguese_light),
        "minimal_portuguese" | "minimalportuguese" => Rules(rslp::portuguese_plural),
        "portuguese_rslp" => Rules(rslp::portuguese),
        "light_russian" | "lightrussian" => Rules(slavic::russian_light),
        "sorani" => Rules(asian::sorani),
        "light_spanish" | "lightspanish" => Rules(romance::spanish_light),
        "spanish_plural" => Rules(romance::spanish_plural),
        "light_swedish" | "lightswedish" => Rules(germanic::swedish_light),
        other => Algorithm::Snowball(Snowball::named(other)?),
    })
}

/// In a word of more than so many characters, any of these endings becomes
/// that one.
type Cut = (usize, &'static [&'static str], &'static str);

/// Applies the first of `cuts` that fits. False if none does.
fn cut(word: &mut Vec<char>, cuts: &[Cut]) -> bool {
    for (longer_than, endings, new) in cuts {
        if word.len() <= *longer_than {
            continue;
        }
        if let Some(ending) = endings.iter().find(|ending| ends(word, ending)) {
            word.truncate(word.len() - ending.chars().count());
            word.extend(new.chars());
            return true;
        }
    }
    false
}

fn ends(word: &[char], ending: &str) -> bool {
    let mut word = word.iter().rev();
    ending.chars().rev().all(|c| word.next() == Some(&c))
}

fn ends_in_any(word: &[char], endings: &[&str]) -> bool {
    endings.iter().any(|ending| ends(word, ending))
}

fn is_any(word: &[char], words: &[&str]) -> bool {
    words.iter().any(|w| w.chars().eq(word.iter().copied()))
}

/// The character `n` places from the end; 1 is the last.
fn back(word: &[char], n: usize) -> char {
    word.len().checked_sub(n).map_or('\0', |at| word[at])
}

/// Puts the letters of the first string in place of the accented ones that
/// stand with them.
fn replace(word: &mut [char], letters: &[(char, &str)]) {
    for c in word {
        if let Some((plain, _)) = letters.iter().find(|(_, accented)| accented.contains(*c)) {
            *c = *plain;
        }
    }
}
