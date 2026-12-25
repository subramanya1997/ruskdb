//! `html_strip`: takes the markup out of a page.
//!
//! Elements that break the flow of the text (`<p>`, `<td>`, anything not
//! known) become a line break, those within it (`<b>`, `<a>`) nothing, and
//! entities the characters they stand for. Comments, scripts and styles go
//! with all they hold. What only looks like markup, as in `1 < 2`, stays.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

/// Elements within a line of text.
const INLINE: [&str; 31] = [
    "a", "abbr", "acronym", "b", "basefont", "bdo", "big", "cite", "code", "dfn", "em", "font", "i", "img",
    "input", "kbd", "label", "q", "s", "samp", "select", "small", "span", "strike", "strong", "sub", "sup",
    "textarea", "tt", "u", "var",
];

/// The longest tag, in bytes. A tag may hold quoted text of any length, and
/// looking for its end from each `<` of a broken page would take forever.
const MAX_TAG: usize = 1 << 16;

static ENTITIES: LazyLock<HashMap<&str, char>> = LazyLock::new(|| {
    let line = |line: &'static str| {
        let (name, code) = line.split_once(' ')?;
        Some((name, char::from_u32(u32::from_str_radix(code, 16).ok()?)?))
    };
    include_str!("../data/html-entities.txt").lines().filter_map(line).collect()
});

/// What to take out of a page.
pub struct Html {
    /// Elements whose tags stay, in lower case.
    escaped: Vec<String>,
}

/// What to put in place of something.
enum With {
    Nothing,
    Break,
    Char(char),
    /// It stays as it is.
    Itself,
}

impl Html {
    /// The text without any markup.
    pub fn strip(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut from = 0;
        Self::new(Vec::new()).replacements(text, &mut |range, with| {
            out.push_str(&text[from..range.start]);
            out.push_str(with);
            from = range.end;
        });
        out.push_str(&text[from..]);
        out
    }

    pub fn new(escaped: Vec<String>) -> Self {
        Self { escaped: escaped.iter().map(|tag| tag.to_lowercase()).collect() }
    }

    /// Tells which parts of the text have to make way for what.
    pub fn replacements(&self, text: &str, emit: &mut dyn FnMut(Range<usize>, &str)) {
        let bytes = text.as_bytes();
        let mut at = 0;
        // The next `>`, kept as a text may have many `<?` before it.
        let mut close = None;
        while let Some(found) = bytes[at..].iter().position(|b| matches!(b, b'<' | b'&')) {
            let start = at + found;
            let rest = &text[start..];
            let hit = match bytes[start] {
                b'&' => entity(rest).map(|(length, c)| (length, With::Char(c))),
                _ if rest.starts_with("<![CDATA[") => {
                    // Its text is taken as it is, entities and all.
                    emit(start..start + 9, "");
                    let end = rest.find("]]>");
                    end.inspect(|end| emit(start + end..start + end + 3, ""));
                    at = end.map_or(text.len(), |end| start + end + 3);
                    continue;
                }
                _ if rest.starts_with("<!--") => Some((comment(rest, 4), With::Nothing)),
                _ if rest.starts_with("<!") => match rest.find('>') {
                    Some(end) => Some((end + 1, With::Nothing)),
                    None => return,
                },
                _ if rest.starts_with("<?") => {
                    let known = close.filter(|close| *close >= start);
                    let next = known.unwrap_or_else(|| start + rest.find('>').unwrap_or(rest.len()));
                    close = Some(next);
                    let end = Some(next - start)
                        .filter(|end| *end < rest.len())
                        .filter(|end| matches!(rest.as_bytes()[end - 1], b'/' | b'?'));
                    end.filter(|end| *end > 2 || rest.as_bytes()[1] == b'/')
                        .map(|end| (end + 1, With::Nothing))
                }
                _ => match raw_element(rest) {
                    // The tags stay, but not what is between them.
                    Some((name, open, close)) if self.escapes(name) => {
                        let (close, end) = close.unwrap_or((rest.len(), rest.len()));
                        if close > open {
                            emit(start + open..start + close, "");
                        }
                        at = start + end;
                        continue;
                    }
                    Some((.., Some((_, end)))) => Some((end, With::Break)),
                    // Without an end it takes all there is.
                    Some((.., None)) => Some((rest.len(), With::Nothing)),
                    None => self.tag(rest),
                },
            };
            at = match hit {
                None | Some((_, With::Itself)) => start + hit.map_or(1, |(length, _)| length),
                Some((length, with)) => {
                    match with {
                        With::Char(c) => emit(start..start + length, c.encode_utf8(&mut [0; 4])),
                        With::Break => emit(start..start + length, "\n"),
                        _ => emit(start..start + length, ""),
                    }
                    start + length
                }
            };
        }
    }

    fn escapes(&self, name: &str) -> bool {
        self.escaped.iter().any(|tag| *tag == name.to_lowercase())
    }

    /// The tag `text` begins with: its length and what becomes of it.
    fn tag(&self, text: &str) -> Option<(usize, With)> {
        let after = |at: usize| at + spaces(&text[at..]);
        let closing = text[1..].starts_with('/');
        let from = if closing { after(2) } else { after(1) };
        // `<br` needs nothing after it to be one, not even the end of the name.
        let broken = from == 1 && starts_with(&text[1..], "br");
        let name = match name(&text[from..]) {
            _ if broken => &text[1..3],
            0 => return None,
            length => &text[from..from + length],
        };
        let end = from + name.len();
        if end == text.len() && !self.escapes(name) {
            // Cut off in the middle of its name, a tag is gone as well.
            return Some((end, With::Nothing));
        }
        let end = match closing {
            true => Some(after(end)).filter(|end| text[*end..].starts_with('>')).map(|end| end + 1),
            false => tag_end(&text[end..]).map(|length| end + length),
        }?;
        let with = match () {
            _ if self.escapes(name) => With::Itself,
            _ if INLINE.iter().any(|tag| name.eq_ignore_ascii_case(tag)) => With::Nothing,
            _ => With::Break,
        };
        Some((end, with))
    }
}

fn starts_with(text: &str, word: &str) -> bool {
    text.as_bytes().get(..word.len()).is_some_and(|start| start.eq_ignore_ascii_case(word.as_bytes()))
}

fn is_space(b: u8) -> bool {
    matches!(b, b'\t'..=b'\r' | b' ')
}

fn spaces(text: &str) -> usize {
    text.bytes().take_while(|b| is_space(*b)).count()
}

fn begins_name(c: char) -> bool {
    matches!(c, ':' | '_') || c.is_alphabetic()
}

fn continues_name(c: char) -> bool {
    matches!(c, ':' | '_' | '-' | '.') || c.is_alphanumeric()
}

/// Length of the name `text` begins with, or 0.
fn name(text: &str) -> usize {
    match text.starts_with(begins_name) {
        true => text.find(|c| !continues_name(c)).unwrap_or(text.len()),
        false => 0,
    }
}

/// Where the content of an element ends, and where the element does.
type Ends = (usize, usize);

/// A `script` or `style` element: its name, where its content begins, and
/// where the content and the element end, if they do.
fn raw_element(text: &str) -> Option<(&'static str, usize, Option<Ends>)> {
    let name = ["script", "style"].into_iter().find(|name| starts_with(&text[1..], name))?;
    let open = 1 + name.len() + tag_end(&text[1 + name.len()..])?;
    let bytes = text.as_bytes();
    let mut at = open;
    while let Some(found) = bytes[at..].iter().position(|b| *b == b'<') {
        at += found;
        if text[at..].starts_with("<!--") {
            at = script_comment(text, at + 4);
        } else if text[at..].starts_with("</") {
            let from = at + 2 + spaces(&text[at + 2..]);
            let to = from + name.len();
            if starts_with(&text[from..], name) {
                let to = to + spaces(&text[to..]);
                if text[to..].starts_with('>') {
                    return Some((name, open, Some((at, to + 1))));
                }
            }
            at += 1;
        } else {
            at += 1;
        }
    }
    Some((name, open, None))
}

/// Where the comment ends whose content begins at `at`.
fn comment(text: &str, mut at: usize) -> usize {
    let bytes = text.as_bytes();
    while let Some(found) = bytes[at..].iter().position(|b| matches!(b, b'-' | b'<')) {
        at += found;
        match &text[at..] {
            rest if rest.starts_with("-->") => return at + 3,
            rest if rest.starts_with("<!--#") => at = include(text, at + 5),
            _ => at += 1,
        }
    }
    text.len()
}

/// The same in a script or style, where quoted text may hold anything.
fn script_comment(text: &str, mut at: usize) -> usize {
    let bytes = text.as_bytes();
    while at < bytes.len() {
        match bytes[at] {
            b'-' if text[at..].starts_with("-->") => return at + 3,
            b'<' if text[at..].starts_with("<!--#") => at = include(text, at + 5),
            quote @ (b'"' | b'\'') => at = quoted(bytes, at + 1, quote),
            _ => at += 1,
        }
    }
    text.len()
}

/// Where an instruction to the server, such as `<!--#echo var="x" -->`, ends.
fn include(text: &str, mut at: usize) -> usize {
    let bytes = text.as_bytes();
    while at < bytes.len() {
        match bytes[at] {
            b'-' if text[at..].starts_with("-->") => return at + 3,
            quote @ (b'"' | b'\'') => at = quoted(bytes, at + 1, quote),
            _ => at += 1,
        }
    }
    text.len()
}

fn quoted(bytes: &[u8], mut at: usize, quote: u8) -> usize {
    while at < bytes.len() {
        match bytes[at] {
            b if b == quote => return at + 1,
            b'\\' => at += 2,
            _ => at += 1,
        }
    }
    bytes.len()
}

/// The length of a tag after its name: up to the last `>` that can be its
/// end. There may be several, as in `<a title="x>y">`, where the quoted one
/// counts only if nothing closes the quotes.
fn tag_end(text: &str) -> Option<usize> {
    // Each bit is a way to read the text so far.
    const TAG: u32 = 1;
    const SPACE: u32 = 1 << 1;
    const NAME: u32 = 1 << 2;
    const NAME_SPACE: u32 = 1 << 3;
    const EQUALS: u32 = 1 << 4;
    const DOUBLE: u32 = 1 << 5;
    const DOUBLE_ESCAPE: u32 = 1 << 6;
    const SINGLE: u32 = 1 << 7;
    const SINGLE_ESCAPE: u32 = 1 << 8;
    // `<`, `<!`, `<!-`, `<!--` and then an instruction to the server.
    const LESS: u32 = 1 << 9;
    const INCLUDE: u32 = 1 << 13;
    const DASH: u32 = 1 << 14;
    const DASHES: u32 = 1 << 15;
    // Quotes in such an instruction are this far from those in a tag.
    const INNER: u32 = 11;
    const QUOTES: u32 = DOUBLE | DOUBLE_ESCAPE | SINGLE | SINGLE_ESCAPE;

    let quotes = |state: u32, c: char| {
        let (mut next, mut closed) = (0, false);
        for (inside, escape, quote) in [(DOUBLE, DOUBLE_ESCAPE, '"'), (SINGLE, SINGLE_ESCAPE, '\'')] {
            if state & (inside | escape) == 0 {
                continue;
            }
            match c {
                '\\' => next |= inside | escape,
                _ if c != quote => next |= inside,
                // After a backslash a quote may or may not close the text.
                _ => {
                    closed = true;
                    next |= if state & escape != 0 { inside } else { 0 };
                }
            }
        }
        (next, closed)
    };
    let mut state = TAG;
    let mut last = None;
    for (at, c) in text.char_indices() {
        if state == 0 || at > MAX_TAG {
            break;
        }
        let space = c.is_ascii() && is_space(c as u8);
        let mut next = 0;
        if state & TAG != 0 {
            match c {
                '>' => last = Some(at + 1),
                '<' => next |= LESS,
                _ => next |= TAG | if space { SPACE } else { 0 },
            }
        }
        if state & SPACE != 0 && begins_name(c) || state & NAME != 0 && continues_name(c) {
            next |= NAME;
        }
        if state & (NAME | NAME_SPACE) != 0 {
            next |= if space { NAME_SPACE } else { 0 } | if c == '=' { EQUALS } else { 0 };
        }
        if state & EQUALS != 0 {
            next |= match c {
                '"' => DOUBLE,
                '\'' => SINGLE,
                _ if space => EQUALS,
                _ => 0,
            };
        }
        if state & QUOTES != 0 {
            let (inside, closed) = quotes(state & QUOTES, c);
            next |= inside | if closed { TAG } else { 0 };
        }
        for (i, expected) in ['!', '-', '-', '#'].into_iter().enumerate() {
            if state & (LESS << i) != 0 && c == expected {
                next |= LESS << (i + 1);
            }
        }
        if state & (INCLUDE | DASH | DASHES) != 0 {
            next |= match c {
                '"' => DOUBLE << INNER,
                '\'' => SINGLE << INNER,
                '-' => INCLUDE | DASH | if state & (DASH | DASHES) != 0 { DASHES } else { 0 },
                '>' if state & DASHES != 0 => INCLUDE | TAG,
                _ => INCLUDE,
            };
        }
        if state & (QUOTES << INNER) != 0 {
            let (inside, closed) = quotes((state >> INNER) & QUOTES, c);
            next |= inside << INNER | if closed { INCLUDE } else { 0 };
        }
        state = next;
    }
    last
}

/// The character an entity at the start of `text` stands for. The last one
/// of a text needs no semicolon.
fn entity(text: &str) -> Option<(usize, char)> {
    if let Some(digits) = text.strip_prefix("&#") {
        let (length, code) = code(digits)?;
        let mut end = 2 + length;
        let mut c = char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER);
        // A character may be written as two halves.
        if let 0xd800..0xdc00 = code
            && let Some(rest) = text[end..].strip_prefix(";&#")
            && let Some((length, low @ 0xdc00..0xe000)) = self::code(rest)
            && rest[length..].starts_with(';')
        {
            c = char::from_u32(0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00)).unwrap_or(c);
            end += 3 + length;
        }
        return closed(text, end).map(|end| (end, c));
    }
    let length = text[1..].bytes().take_while(u8::is_ascii_alphanumeric).count();
    let end = closed(text, 1 + length)?;
    ENTITIES.get(&text[1..1 + length]).map(|c| (end, *c))
}

fn closed(text: &str, end: usize) -> Option<usize> {
    match text.as_bytes().get(end) {
        Some(b';') => Some(end + 1),
        None => Some(end),
        _ => None,
    }
}

/// The number `text` begins with, in decimal or after an `x` in hexadecimal.
fn code(text: &str) -> Option<(usize, u32)> {
    let hexadecimal = text.starts_with(['x', 'X']);
    let (from, radix, most) = if hexadecimal { (1, 16, 5) } else { (0, 10, 7) };
    let length = text[from..].chars().take_while(|c| c.is_digit(radix)).count();
    let code = u32::from_str_radix(text.get(from..from + length)?, radix).ok()?;
    (length <= most && code <= u32::from(char::MAX)).then_some((from + length, code))
}
