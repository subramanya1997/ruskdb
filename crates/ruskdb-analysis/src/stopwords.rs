//! The stop words of each language, from Lucene. See
//! `data/stopwords/LICENSE.txt`.

const ENGLISH: &str = "a an and are as at be but by for if in into is it no not of on or such that the their \
                       then there these they this to was will with";

/// The words of a language, by its English name.
pub(crate) fn of(language: &str) -> Option<Vec<String>> {
    macro_rules! list {
        ($name:literal) => {
            include_str!(concat!("../data/stopwords/", $name, ".txt"))
        };
    }
    let text = match language {
        "english" => return Some(ENGLISH.split(' ').map(str::to_owned).collect()),
        "arabic" => list!("arabic"),
        "armenian" => list!("armenian"),
        "basque" => list!("basque"),
        "bengali" => list!("bengali"),
        "brazilian" => list!("brazilian"),
        "bulgarian" => list!("bulgarian"),
        "catalan" => list!("catalan"),
        "cjk" => list!("cjk"),
        "czech" => list!("czech"),
        "danish" => list!("danish"),
        "dutch" => list!("dutch"),
        "estonian" => list!("estonian"),
        "finnish" => list!("finnish"),
        "french" => list!("french"),
        "galician" => list!("galician"),
        "german" => list!("german"),
        "greek" => list!("greek"),
        "hindi" => list!("hindi"),
        "hungarian" => list!("hungarian"),
        "indonesian" => list!("indonesian"),
        "irish" => list!("irish"),
        "italian" => list!("italian"),
        "latvian" => list!("latvian"),
        "lithuanian" => list!("lithuanian"),
        "norwegian" => list!("norwegian"),
        "persian" => list!("persian"),
        "portuguese" => list!("portuguese"),
        "romanian" => list!("romanian"),
        "russian" => list!("russian"),
        "serbian" => list!("serbian"),
        "sorani" => list!("sorani"),
        "spanish" => list!("spanish"),
        "swedish" => list!("swedish"),
        "thai" => list!("thai"),
        "turkish" => list!("turkish"),
        _ => return None,
    };
    Some(text.lines().filter(|line| !line.starts_with('#')).map(str::to_owned).collect())
}
