//! French, Italian, Portuguese and Spanish.

use super::{Cut, back, cut, ends, is_any, replace};
use crate::unicode::is_letter;

/// Drops the last character if it is one of these.
fn drop_last(word: &mut Vec<char>, characters: &str) -> bool {
    let fits = word.last().is_some_and(|c| characters.contains(*c));
    if fits {
        word.pop();
    }
    fits
}

pub(super) fn french_light(word: &mut Vec<char>) {
    if word.len() > 5 && ends(word, "aux") && back(word, 4) != 'e' {
        // chevaux -> cheval
        word.pop();
        *word.last_mut().expect("longer") = 'l';
    } else if word.len() > 5 {
        drop_last(word, "x");
    }
    for plural in ["x", "s"] {
        if word.len() > 3 {
            drop_last(word, plural);
        }
    }
    french_ending(word);
    if word.len() > 4 {
        replace(word, &[('a', "àáâ"), ('o', "ô"), ('e', "èéê"), ('u', "ùû"), ('i', "î"), ('c', "ç")]);
        undouble(word);
    }
    if word.len() > 4 && ends(word, "ie") {
        word.truncate(word.len() - 2);
    }
    if word.len() > 4 {
        drop_last(word, "r");
        drop_last(word, "e");
        drop_last(word, "e");
        drop_double(word);
    }
}

fn french_ending(word: &mut Vec<char>) {
    // An adverb: what is left may be the feminine of an adjective.
    if cut(word, &[(9, &["issement"], "ir"), (8, &["issant"], "ir")]) {
        return;
    }
    if cut(word, &[(6, &["ement"], "e")]) {
        cut(word, &[(3, &["ive"], "if")]);
        return;
    }
    if cut(
        word,
        &[
            (11, &["ficatrice"], "fier"),
            (10, &["ficateur"], "fier"),
            (9, &["catrice"], "quer"),
            (8, &["cateur"], "quer"),
            (8, &["atrice"], "er"),
            (7, &["ateur"], "er"),
        ],
    ) {
        return;
    }
    cut(word, &[(6, &["trice"], "teur")]);
    if cut(
        word,
        &[
            (5, &["ième"], ""),
            (7, &["teuse"], "ter"),
            (6, &["teur"], "ter"),
            (5, &["euse"], "eu"),
            (8, &["ère"], "er"),
            (7, &["ive"], "if"),
            (4, &["folle"], "fou"),
            (4, &["molle"], "mou"),
            (9, &["nnelle", "nnel"], "n"),
        ],
    ) {
        return;
    }
    cut(word, &[(4, &["ète"], "et")]);
    cut(word, &[(8, &["ique"], "")]);
    if cut(word, &[(8, &["esse"], "e"), (7, &["inage"], "in")]) {
        return;
    }
    if cut(word, &[(9, &["isation"], "")]) {
        cut(word, &[(5, &["ual"], "uel")]);
        return;
    }
    cut(word, &[(9, &["isateur"], ""), (8, &["ation", "ition"], "")]);
}

/// Keeps one of several equal letters in a row.
fn undouble(word: &mut Vec<char>) {
    word.dedup_by(|a, b| a == b && is_letter(*a));
}

/// Drops the last letter if it is the same as the one before.
fn drop_double(word: &mut Vec<char>) {
    if back(word, 1) == back(word, 2) && is_letter(back(word, 1)) {
        word.pop();
    }
}

pub(super) fn french_minimal(word: &mut Vec<char>) {
    if word.len() < 6 {
        return;
    }
    if drop_last(word, "x") {
        if ends(word, "au") {
            *word.last_mut().expect("longer") = 'l';
        }
        return;
    }
    for ending in ["s", "r", "e", "é"] {
        drop_last(word, ending);
    }
    drop_double(word);
}

const VOWELS: &[(char, &str)] = &[('a', "àáâä"), ('o', "òóôö"), ('e', "èéêë"), ('u', "ùúûü"), ('i', "ìíîï")];

pub(super) fn italian_light(word: &mut Vec<char>) {
    if word.len() < 6 {
        return;
    }
    replace(word, VOWELS);
    cut(word, &[(5, &["ie", "he", "hi", "ii", "ia", "io"], ""), (5, &["e", "i", "a", "o"], "")]);
}

pub(super) fn portuguese_light(word: &mut Vec<char>) {
    if word.len() < 4 {
        return;
    }
    cut(
        word,
        &[
            (4, &["les"], "l"),
            (4, &["res"], "r"),
            (4, &["ses"], "s"),
            (4, &["zes"], "z"),
            (3, &["ns"], "m"),
            (4, &["eis", "éis"], "el"),
            (4, &["ais"], "al"),
            (4, &["óis"], "ol"),
            (4, &["is"], "il"),
            (3, &["ões", "ães"], "ão"),
            (6, &["mente"], ""),
            (3, &["s"], ""),
        ],
    );
    if word.len() > 3 {
        portuguese_feminine(word);
    }
    if word.len() > 4 {
        drop_last(word, "eao");
    }
    replace(word, VOWELS);
    replace(word, &[('a', "ã"), ('o', "õ"), ('c', "ç")]);
}

/// Makes a feminine ending masculine.
fn portuguese_feminine(word: &mut Vec<char>) {
    cut(
        word,
        &[
            (7, &["inha"], "inho"),
            (7, &["iaca"], "iaco"),
            (7, &["eira"], "eiro"),
            (6, &["osa"], "oso"),
            (6, &["ica"], "ico"),
            (6, &["ida"], "ido"),
            (6, &["ada"], "ado"),
            (6, &["iva"], "ivo"),
            (6, &["ama"], "amo"),
            (6, &["ona"], "ão"),
            (6, &["ora"], "or"),
            (6, &["esa"], "ês"),
            (6, &["na"], "no"),
        ],
    );
}

pub(super) fn spanish_light(word: &mut Vec<char>) {
    if word.len() < 5 {
        return;
    }
    replace(word, VOWELS);
    cut(word, &[(4, &["eses"], "es"), (4, &["ces"], "z"), (4, &["os", "as", "es", "o", "a", "e"], "")]);
}

pub(super) fn spanish_plural(word: &mut Vec<char>) {
    if word.len() < 4 {
        return;
    }
    replace(word, VOWELS);
    if is_any(word, INVARIANT) {
        return;
    }
    if is_any(word, SPECIAL) {
        word.truncate(word.len() - 2);
        return;
    }
    if !ends(word, "s") {
        return;
    }
    let vowel = |c: char| "aeiou".contains(c);
    let (second, third, fourth) = (back(word, 2), back(word, 3), back(word, 4));
    // By which letters stand before `es`, the plural added two letters.
    let two = second == 'e'
        && (vowel(fourth) && "rdlnx".contains(third)
            || "yus".contains(third)
            || "ulrtn".contains(fourth) && third == 'i');
    if !vowel(second) || fourth == 'q' || fourth == 'g' && third == 'u' && "ie".contains(second) {
        word.pop();
    } else if two {
        word.truncate(word.len() - 2);
    } else if second == 'i' && (vowel(third) || third == 'd') {
        // jerseis -> jersey
        word.truncate(word.len() - 2);
        word.push('y');
    } else if ends(word, "ces") {
        word.truncate(word.len() - 3);
        word.push('z');
    } else {
        word.pop();
    }
}

/// Plurals that lose two letters against the rules below.
const SPECIAL: &[&str] = &[
    "yoes",
    "noes",
    "sies",
    "clubes",
    "faralaes",
    "albalaes",
    "itemes",
    "albumes",
    "sandwiches",
    "relojes",
    "bojes",
    "contrarreloj",
    "carcajes",
];

/// Words that are the same in the plural.
const INVARIANT: &[&str] = &[
    "abrebotellas",
    "abrecartas",
    "abrelatas",
    "afueras",
    "albatros",
    "albricias",
    "aledaños",
    "alexis",
    "alicates",
    "analisis",
    "andurriales",
    "antitesis",
    "añicos",
    "apendicitis",
    "apocalipsis",
    "arcoiris",
    "aries",
    "bilis",
    "boletus",
    "boris",
    "brindis",
    "cactus",
    "canutas",
    "caries",
    "cascanueces",
    "cascarrabias",
    "ciempies",
    "cifosis",
    "cortaplumas",
    "corpus",
    "cosmos",
    "cosquillas",
    "creces",
    "crisis",
    "cuatrocientas",
    "cuatrocientos",
    "cuelgacapas",
    "cuentacuentos",
    "cuentapasos",
    "cumpleaños",
    "doscientas",
    "doscientos",
    "dosis",
    "enseres",
    "entonces",
    "esponsales",
    "estatus",
    "exequias",
    "fauces",
    "forceps",
    "fotosintesis",
    "gafas",
    "gafotas",
    "gargaras",
    "gris",
    "honorarios",
    "ictus",
    "jueves",
    "lapsus",
    "lavacoches",
    "lavaplatos",
    "limpiabotas",
    "lunes",
    "maitines",
    "martes",
    "mondadientes",
    "novecientas",
    "novecientos",
    "nupcias",
    "ochocientas",
    "ochocientos",
    "pais",
    "paris",
    "parabrisas",
    "paracaidas",
    "parachoques",
    "paraguas",
    "pararrayos",
    "pisapapeles",
    "piscis",
    "portaaviones",
    "portamaletas",
    "portamantas",
    "quinientas",
    "quinientos",
    "quitamanchas",
    "recogepelotas",
    "rictus",
    "rompeolas",
    "sacacorchos",
    "sacapuntas",
    "saltamontes",
    "salvavidas",
    "seis",
    "seiscientas",
    "seiscientos",
    "setecientas",
    "setecientos",
    "sintesis",
    "tenis",
    "tifus",
    "trabalenguas",
    "vacaciones",
    "venus",
    "versus",
    "viacrucis",
    "virus",
    "viveres",
    "volandas",
];

/// The older Portuguese stemmer, for the Brazilian spelling. It decides by
/// the word as it was at first, and cuts the word as it is.
pub(super) fn brazilian(word: &mut Vec<char>) {
    let original = word.clone();
    *word = word.iter().collect::<String>().to_lowercase().chars().collect();
    replace(
        word,
        &[('a', "áâã"), ('e', "éê"), ('i', "í"), ('o', "óôõ"), ('u', "úü"), ('c', "ç"), ('n', "ñ")],
    );
    if word.len() >= 2 && "\"'-,;.?!".contains(word[0]) {
        word.remove(0);
    }
    if word.len() >= 2 {
        drop_last(word, "-,;.?!'\"");
    }
    if !(3..30).contains(&word.iter().map(|c| c.len_utf16()).sum::<usize>()) {
        *word = original;
        return;
    }
    if !word.iter().all(|c| is_letter(*c)) {
        return;
    }
    let first = after_syllable(word);
    let second = after_syllable(&first);
    let verb = verb_part(word);
    if brazilian_noun(word, &first, &second, &verb) || brazilian_verb(word, &verb) {
        if ends(&verb, "ci") {
            drop_ending(word, "i");
        }
    } else if let Some(ending) = ["os", "a", "i", "o"].iter().find(|ending| ends(&verb, ending)) {
        drop_ending(word, ending);
    }
    if ends(&verb, "e") {
        drop_ending(word, "e");
        for (ending, last) in [("gue", "u"), ("cie", "i")] {
            if ends(&verb, ending) {
                drop_ending(word, last);
            }
        }
    }
}

fn drop_ending(word: &mut Vec<char>, ending: &str) {
    if ends(word, ending) {
        word.truncate(word.len() - ending.len());
    }
}

fn plain_vowel(c: &char) -> bool {
    "aeiou".contains(*c)
}

/// What follows the first consonant after a vowel, unless that is the last
/// letter.
fn after_syllable(word: &[char]) -> Vec<char> {
    let last = word.len().saturating_sub(1);
    let vowel = word[..last].iter().position(plain_vowel);
    let consonant = vowel.and_then(|v| word[v..last].iter().position(|c| !plain_vowel(c)).map(|c| v + c));
    consonant.map(|c| word[c + 1..].to_vec()).unwrap_or_default()
}

/// The part of the word that verb endings are looked for in.
fn verb_part(word: &[char]) -> Vec<char> {
    let last = word.len() - 1;
    let found = if !plain_vowel(&word[1]) {
        word[2..last.max(2)].iter().position(plain_vowel)
    } else if plain_vowel(&word[0]) {
        word[2..last.max(2)].iter().position(|c| !plain_vowel(c))
    } else {
        None
    };
    match found {
        Some(at) => word[at + 3..].to_vec(),
        None if last > 2 => word[3..].to_vec(),
        None => Vec::new(),
    }
}

fn brazilian_noun(word: &mut Vec<char>, first: &[char], second: &[char], verb: &[char]) -> bool {
    const ENDINGS: &[Cut] = &[
        (0, &["uciones"], "u"),
        (0, &["imentos", "amentos", "adores", "adoras"], ""),
        (0, &["logias"], "logias"),
        (0, &["encias"], "ente"),
        (0, &["amente"], ""),
        (0, &["idades", "acoes", "imento", "amento", "adora", "ismos", "istas"], ""),
        (0, &["logia"], "log"),
        (0, &["ucion"], "u"),
        (0, &["encia"], "ente"),
        (0, &["mente", "idade", "acao", "ezas", "icos", "icas", "ismo", "avel", "ivel", "ista"], ""),
        (0, &["osos", "osas", "ador", "ivas", "ivos"], ""),
        (0, &["iras"], "ir"),
        (0, &["eza", "ico", "ica", "oso", "osa", "iva", "ivo"], ""),
        (0, &["ira"], "ir"),
    ];
    for (_, endings, new) in ENDINGS {
        for ending in *endings {
            let part = match *ending {
                "amente" => first,
                "iras" | "ira" if back(word, ending.len() + 1) != 'e' => continue,
                "iras" | "ira" => verb,
                _ => second,
            };
            if ends(word, ending) && ends(part, ending) {
                word.truncate(word.len() - ending.len());
                word.extend(new.chars());
                return true;
            }
        }
    }
    false
}

fn brazilian_verb(word: &mut Vec<char>, verb: &[char]) -> bool {
    let Some(ending) = VERB_ENDINGS.iter().find(|ending| ends(verb, ending)) else { return false };
    // Lucene looks for `ira` but cuts `ava`, which cannot be there.
    if *ending != "ira" {
        drop_ending(word, ending);
    }
    true
}

const VERB_ENDINGS: &[&str] = &[
    "issemos", "essemos", "assemos", "ariamos", "eriamos", "iriamos", "iremos", "eremos", "aremos", "avamos",
    "iramos", "eramos", "aramos", "asseis", "esseis", "isseis", "arieis", "erieis", "irieis", "irmos",
    "iamos", "armos", "ermos", "areis", "ereis", "ireis", "asses", "esses", "isses", "astes", "assem",
    "essem", "issem", "ardes", "erdes", "irdes", "ariam", "eriam", "iriam", "arias", "erias", "irias",
    "estes", "istes", "aveis", "aria", "eria", "iria", "asse", "esse", "isse", "aste", "este", "iste",
    "arei", "erei", "irei", "aram", "eram", "iram", "avam", "arem", "erem", "irem", "ando", "endo", "indo",
    "arao", "erao", "irao", "adas", "idas", "aras", "eras", "iras", "avas", "ares", "eres", "ires", "ados",
    "idos", "amos", "emos", "imos", "ieis", "ada", "ida", "ara", "era", "ira", "iam", "ado", "ido", "ias",
    "ais", "eis", "ear", "ia", "ei", "am", "em", "ar", "er", "ir", "as", "es", "is", "eu", "iu", "ou",
];
