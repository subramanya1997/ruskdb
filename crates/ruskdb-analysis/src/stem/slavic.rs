//! Bulgarian, Czech and Russian, and Latvian.

use super::{Cut, back, cut, ends};

pub(super) fn bulgarian(word: &mut Vec<char>) {
    if word.len() < 4 || cut(word, &[(5, &["ища"], "")]) {
        return;
    }
    // The article, then the plural, then what is left of a vowel ending.
    cut(word, &[(6, &["ият"], ""), (5, &["ът", "то", "те", "та", "ия"], ""), (4, &["ят"], "")]);
    bulgarian_plural(word);
    if word.len() > 3 {
        if ends(word, "я") {
            word.pop();
        }
        if "аое".contains(back(word, 1)) {
            word.pop();
        }
    }
    cut(word, &[(4, &["ен"], "н")]);
    if word.len() > 5 && back(word, 2) == 'ъ' {
        word.remove(word.len() - 2);
    }
}

fn bulgarian_plural(word: &mut Vec<char>) {
    if cut(
        word,
        &[
            (6, &["овци"], "о"),
            (6, &["ове"], ""),
            (6, &["еве"], "й"),
            (5, &["ища"], ""),
            (5, &["та"], ""),
            (5, &["ци"], "к"),
            (5, &["зи"], "г"),
        ],
    ) {
        return;
    }
    if word.len() > 5 && back(word, 3) == 'е' && back(word, 1) == 'и' {
        let at = word.len() - 3;
        word[at] = 'я';
        word.pop();
    } else {
        cut(word, &[(4, &["си"], "х"), (4, &["и"], "")]);
    }
}

pub(super) fn czech(word: &mut Vec<char>) {
    cut(word, CZECH_CASES);
    cut(word, &[(5, &["ov", "in", "ův"], "")]);
    // Undoes the changes of the last consonants.
    if cut(word, &[(0, &["čt"], "ck"), (0, &["št"], "sk"), (0, &["c", "č"], "k"), (0, &["z", "ž"], "h")])
    {
        return;
    }
    if word.len() > 1 && back(word, 2) == 'e' {
        word.remove(word.len() - 2);
    } else if word.len() > 2 && back(word, 2) == 'ů' {
        let at = word.len() - 2;
        word[at] = 'o';
    }
}

const CZECH_CASES: &[Cut] = &[
    (7, &["atech"], ""),
    (6, &["ětem", "etem", "atům"], ""),
    (
        5,
        &[
            "ech", "ich", "ích", "ého", "ěmi", "emi", "ému", "ěte", "ete", "ěti", "eti", "ího", "iho", "ími",
            "ímu", "imu", "ách", "ata", "aty", "ých", "ama", "ami", "ové", "ovi", "ými",
        ],
        "",
    ),
    (4, &["em", "es", "ém", "ím", "ům", "at", "ám", "os", "us", "ým", "mi", "ou"], ""),
    (3, &["a", "e", "i", "o", "u", "y", "á", "é", "í", "ý", "ě", "ů"], ""),
];

pub(super) fn russian_light(word: &mut Vec<char>) {
    if !cut(word, RUSSIAN_CASES) {
        cut(word, &[(3, &["а", "е", "и", "й", "о", "у", "ы", "ь", "я"], "")]);
    }
    cut(word, &[(3, &["и", "ь"], ""), (3, &["нн"], "н")]);
}

const RUSSIAN_CASES: &[Cut] = &[
    (6, &["иями", "оями"], ""),
    (
        5,
        &[
            "иям", "иях", "оях", "ями", "оям", "оьв", "ами", "его", "ему", "ери", "ими", "ого", "ому", "ыми",
            "оев",
        ],
        "",
    ),
    (
        4,
        &[
            "ая", "яя", "ях", "юю", "ах", "ею", "их", "ия", "ию", "ьв", "ою", "ую", "ям", "ых", "ея", "ам",
            "ем", "ей", "ём", "ев", "ий", "им", "ое", "ой", "ом", "ов", "ые", "ый", "ым", "ми",
        ],
        "",
    ),
];

/// Endings with the number of vowels a word must have more than, and
/// whether the consonants before them are softened.
const LATVIAN: &[(&str, usize, bool)] = &[
    ("ajiem", 3, false),
    ("ajai", 3, false),
    ("ajam", 2, false),
    ("ajām", 2, false),
    ("ajos", 2, false),
    ("ajās", 2, false),
    ("iem", 2, true),
    ("ajā", 2, false),
    ("ais", 2, false),
    ("ai", 2, false),
    ("ei", 2, false),
    ("ām", 1, false),
    ("am", 1, false),
    ("ēm", 1, false),
    ("īm", 1, false),
    ("im", 1, false),
    ("um", 1, false),
    ("us", 1, true),
    ("as", 1, false),
    ("ās", 1, false),
    ("es", 1, false),
    ("os", 1, true),
    ("ij", 1, false),
    ("īs", 1, false),
    ("ēs", 1, false),
    ("is", 1, false),
    ("ie", 1, false),
    ("u", 1, true),
    ("a", 1, true),
    ("i", 1, true),
    ("e", 1, false),
    ("ā", 1, false),
    ("ē", 1, false),
    ("ī", 1, false),
    ("ū", 1, false),
    ("o", 1, false),
    ("s", 0, false),
    ("š", 0, false),
];

pub(super) fn latvian(word: &mut Vec<char>) {
    let vowels = word.iter().filter(|c| "aeiouāēīū".contains(**c)).count();
    let fits = |(ending, least, _): &&(&str, usize, bool)| {
        vowels > *least && word.len() >= ending.chars().count() + 3 && ends(word, ending)
    };
    let Some((ending, _, softened)) = LATVIAN.iter().find(fits) else { return };
    word.truncate(word.len() - ending.chars().count());
    if !*softened {
        return;
    }
    if ending.starts_with('u') && cut(word, &[(0, &["kš"], "kst"), (0, &["ņņ"], "nn")]) {
        return;
    }
    cut(
        word,
        &[
            (0, &["pj"], "p"),
            (0, &["bj"], "b"),
            (0, &["mj"], "m"),
            (0, &["vj"], "v"),
            (0, &["šņ"], "sn"),
            (0, &["žņ"], "zn"),
            (0, &["šļ"], "sl"),
            (0, &["žļ"], "zl"),
            (0, &["ļņ"], "ln"),
            (0, &["ļļ"], "ll"),
            (0, &["č"], "c"),
            (0, &["ļ"], "l"),
            (0, &["ņ"], "n"),
        ],
    );
}
