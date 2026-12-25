//! Reads the tokens of a Painless source into statements and expressions.

use crate::ast::*;
use crate::error::{CompileError, Compiled};
use crate::lexer::{KEYWORDS, Tok, Token, lex};
use crate::types::{ILLEGAL_ARGUMENT, STACK_OVERFLOW};

/// Levels that anything may be nested. The compiler walks trees recursively,
/// on a thread whose stack is sized for this.
pub(crate) const MAX_NESTING: u32 = 1_000;

pub(crate) fn parse(source: &str) -> Compiled<Source> {
    let mut parser =
        Parser { source, tokens: lex(source)?, at: 0, undecided: 0, level: 0, deepest: 0, tallest: 0 };
    let mut functions = Vec::new();
    while parser.at_function() {
        functions.push(parser.function()?);
    }
    let body = parser.statements(true)?;
    Ok(Source { functions, body, names_source: source.contains("_source") })
}

struct Parser<'a> {
    source: &'a str,
    tokens: Vec<Token>,
    at: usize,
    /// How many choices are open whose outcome only a later token tells.
    /// Elasticsearch then has no single token it could name as missing.
    undecided: u32,
    /// How deep the parser is in its own recursion, and the most it has been.
    level: u32,
    deepest: u32,
    /// Height of the tallest expression built since this was last reset.
    /// Chains such as `a + b + c` grow tall without any recursion here.
    tallest: u32,
}

/// An expression with the height of its tree.
struct Built {
    expr: Expr,
    height: u32,
}

const PRIMITIVES: &[&str] = &["boolean", "byte", "short", "char", "int", "long", "float", "double"];

/// How tightly an operator binds; higher binds tighter.
fn precedence(op: &str) -> u8 {
    match op {
        "*" | "/" | "%" => 13,
        "+" | "-" => 12,
        "=~" | "==~" => 11,
        "<<" | ">>" | ">>>" => 10,
        "<" | "<=" | ">" | ">=" => 9,
        "instanceof" => 8,
        "==" | "!=" | "===" | "!==" => 7,
        "&" => 6,
        "^" => 5,
        "|" => 4,
        "&&" => 3,
        "||" => 2,
        "?:" => 1,
        _ => 0,
    }
}

impl<'a> Parser<'a> {
    // Tokens.

    fn kind(&self, ahead: usize) -> &Tok {
        &self.tokens[(self.at + ahead).min(self.tokens.len() - 1)].kind
    }

    fn pos(&self) -> u32 {
        self.tokens[self.at].start
    }

    fn text(&self, ahead: usize) -> &'a str {
        let token = &self.tokens[(self.at + ahead).min(self.tokens.len() - 1)];
        &self.source[token.start as usize..token.end as usize]
    }

    fn is(&self, punct: &str) -> bool {
        self.is_at(0, punct)
    }

    fn is_at(&self, ahead: usize, punct: &str) -> bool {
        matches!(self.kind(ahead), Tok::Punct(p) if *p == punct)
    }

    fn is_word(&self, word: &str) -> bool {
        *self.kind(0) == Tok::Word && self.text(0) == word
    }

    fn is_name(&self, ahead: usize) -> bool {
        *self.kind(ahead) == Tok::Word
            && !KEYWORDS.contains(&self.text(ahead))
            && !PRIMITIVES.contains(&self.text(ahead))
            && self.text(ahead) != "def"
    }

    fn advance(&mut self) {
        self.at = (self.at + 1).min(self.tokens.len() - 1);
    }

    fn take(&mut self, punct: &str) -> bool {
        let found = self.is(punct);
        if found {
            self.advance();
        }
        found
    }

    fn take_word(&mut self, word: &str) -> bool {
        let found = self.is_word(word);
        if found {
            self.advance();
        }
        found
    }

    fn expect(&mut self, punct: &'static str) -> Compiled<()> {
        if self.take(punct) { Ok(()) } else { self.unexpected(&format!("'{punct}'")) }
    }

    /// The error for a token that does not fit. `expected` is empty if
    /// several things could stand in its place.
    fn unexpected<T>(&self, expected: &str) -> Compiled<T> {
        let ends = *self.kind(0) == Tok::Eof;
        let (message, inner) = if self.undecided == 0 && !expected.is_empty() {
            let token = if ends { "<EOF>" } else { self.text(0) };
            (format!("unexpected token ['{token}'] was expecting one of [{expected}]."), None)
        } else if ends {
            ("unexpected end of script.".to_string(), Some("no_viable_alt_exception"))
        } else {
            (
                format!("invalid sequence of tokens near ['{}'].", self.text(0)),
                Some("no_viable_alt_exception"),
            )
        };
        Err(Box::new(CompileError {
            class: ILLEGAL_ARGUMENT,
            message: Some(message),
            pos: Some(self.pos()),
            inner,
            inner_message: None,
        }))
    }

    /// The same for a token further on.
    fn stray<T>(&mut self, ahead: usize) -> Compiled<T> {
        self.at = (self.at + ahead).min(self.tokens.len() - 1);
        self.unexpected("")
    }

    /// Reads something while it is still open what it is.
    fn open<T>(&mut self, read: impl FnOnce(&mut Self) -> Compiled<T>) -> Compiled<T> {
        self.undecided += 1;
        let result = read(self);
        self.undecided -= 1;
        result
    }

    fn name(&mut self) -> Compiled<String> {
        if !self.is_name(0) {
            return self.unexpected("ID");
        }
        let name = self.text(0).to_string();
        self.advance();
        Ok(name)
    }

    // Nesting.

    fn too_deep<T>(&self) -> Compiled<T> {
        let pos = Some(self.pos());
        Err(Box::new(CompileError {
            class: STACK_OVERFLOW,
            message: None,
            pos,
            inner: None,
            inner_message: None,
        }))
    }

    fn nested<T>(&mut self, read: impl FnOnce(&mut Self) -> Compiled<T>) -> Compiled<T> {
        if self.level >= MAX_NESTING {
            return self.too_deep();
        }
        self.level += 1;
        self.deepest = self.deepest.max(self.level);
        let result = read(self);
        self.level -= 1;
        result
    }

    fn build(&mut self, kind: ExprKind, pos: u32, below: u32) -> Compiled<Built> {
        let height = below + 1;
        if height > MAX_NESTING {
            return self.too_deep();
        }
        self.tallest = self.tallest.max(height);
        Ok(Built { expr: Expr { kind, pos }, height })
    }

    // Types.

    /// Tokens a type at `ahead` takes up: a name, dotted names, brackets.
    fn type_len(&self, ahead: usize) -> Option<usize> {
        let mut len = 1;
        if *self.kind(ahead) != Tok::Word || KEYWORDS.contains(&self.text(ahead)) {
            return None;
        }
        while self.is_at(ahead + len, ".") && *self.kind(ahead + len + 1) == Tok::Member {
            len += 2;
        }
        while self.is_at(ahead + len, "[") && self.is_at(ahead + len + 1, "]") {
            len += 2;
        }
        Some(len)
    }

    /// Whether the type at `ahead` can be nothing but a type.
    fn is_plain_type(&self, ahead: usize, len: usize) -> bool {
        let word = self.text(ahead);
        PRIMITIVES.contains(&word) || word == "def" || self.is_at(ahead + len - 1, "]")
    }

    fn type_name(&mut self) -> Compiled<TypeName> {
        let Some(len) = self.type_len(0) else { return self.unexpected("") };
        let pos = self.pos();
        let mut name = String::new();
        let mut dims = 0u8;
        for _ in 0..len {
            match self.kind(0) {
                Tok::Word | Tok::Member => name.push_str(self.text(0)),
                Tok::Punct(".") => name.push('.'),
                Tok::Punct("[") => match dims.checked_add(1) {
                    Some(more) => dims = more,
                    None => return self.unexpected("ID"),
                },
                _ => {}
            }
            self.advance();
        }
        Ok(TypeName { name, dims, pos })
    }

    // Functions and statements.

    fn at_function(&self) -> bool {
        matches!(self.type_len(0), Some(len) if self.is_name(len) && self.is_at(len + 1, "("))
    }

    /// Where the bracket that opens at `ahead` closes.
    fn closing(&self, ahead: usize) -> Option<usize> {
        let mut depth = 0usize;
        for i in ahead..self.tokens.len() - self.at {
            match self.kind(i) {
                Tok::Punct("(" | "[" | "{") => depth += 1,
                Tok::Punct(")" | "]" | "}") => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn function(&mut self) -> Compiled<Function> {
        let pos = self.pos();
        let returns = self.type_name()?;
        let name = self.name()?;
        self.expect("(")?;
        let mut params = Vec::new();
        while !self.is(")") {
            if !params.is_empty() {
                self.expect(",")?;
            }
            params.push((self.type_name()?, self.name()?));
        }
        self.expect(")")?;
        let body = self.block()?;
        Ok(Function { name, returns, params, body, pos })
    }

    fn block(&mut self) -> Compiled<Vec<Stmt>> {
        self.expect("{")?;
        let body = self.nested(|p| p.statements(false))?;
        self.expect("}")?;
        Ok(body)
    }

    /// Statements up to the end of the script or block. The last one may go
    /// without its semicolon.
    fn statements(&mut self, whole: bool) -> Compiled<Vec<Stmt>> {
        let mut list = Vec::new();
        loop {
            if !whole {
                match self.kind(0) {
                    Tok::Punct("}") => return Ok(list),
                    Tok::Eof => return self.unexpected(""),
                    _ => {}
                }
                let stmt =
                    if self.starts_block() { self.statement()? } else { self.open(Self::simple_in_block)? };
                list.push(stmt);
                continue;
            }
            if *self.kind(0) == Tok::Eof {
                return Ok(list);
            }
            if !self.starts_statement() {
                return self.unexpected(if list.is_empty() { "" } else { "<EOF>" });
            }
            if let (true, Some(at)) =
                (list.is_empty(), self.stray_token(|p, at| p.is_at(at, "(") || *p.kind(at) == Tok::Eof))
            {
                return self.stray(at);
            }
            let stmt = self.statement()?;
            list.push(stmt);
        }
    }

    /// A statement without a block of its own, up to its semicolon. The last
    /// one in a block may go without.
    fn simple_in_block(&mut self) -> Compiled<Stmt> {
        let stmt = self.plain_statement()?;
        if !self.take(";") && !self.is("}") {
            return self.unexpected("");
        }
        Ok(stmt)
    }

    /// Whether the next statement ends with a block, or like one.
    fn starts_block(&self) -> bool {
        *self.kind(0) == Tok::Word && matches!(self.text(0), "if" | "while" | "for" | "try" | "do")
    }

    fn starts_statement(&self) -> bool {
        self.starts_block()
            || self.starts_expression()
            || self.type_len(0).is_some()
            || (*self.kind(0) == Tok::Word
                && matches!(self.text(0), "return" | "throw" | "break" | "continue"))
    }

    fn starts_expression(&self) -> bool {
        match self.kind(0) {
            Tok::Word => self.is_name(0) || matches!(self.text(0), "new" | "true" | "false" | "null"),
            Tok::Punct(p) => matches!(*p, "(" | "[" | "!" | "~" | "+" | "-" | "++" | "--" | "$"),
            Tok::Eof | Tok::Member => false,
            _ => true,
        }
    }

    /// At the start of what may be a declaration, an expression or something
    /// `else`: the first token that fits none of them, if there is one.
    fn stray_token(&self, other: impl Fn(&Self, usize) -> bool) -> Option<usize> {
        let len = self.type_len(0)?;
        if self.is_name(len) {
            let next = len + 1;
            let fits = matches!(self.kind(next), Tok::Punct("=" | "," | ";")) || other(self, next);
            return (!fits).then_some(next);
        }
        if self.is_plain_type(0, len) {
            return Some(if self.is_at(len, "[") { len + 1 } else { len });
        }
        let fits = match self.kind(len) {
            Tok::Word => self.text(len) == "instanceof",
            Tok::Punct(p) => !matches!(*p, "{" | "}" | ")" | "]" | ":" | "," | "->" | "::" | "!" | "~" | "$"),
            Tok::Eof => other(self, len),
            _ => false,
        };
        (!fits).then_some(len)
    }

    /// A statement up to its end. Only at the end of the script the
    /// semicolon may be missing.
    fn statement(&mut self) -> Compiled<Stmt> {
        if !self.starts_block() {
            let stmt = self.plain_statement()?;
            return self.end_statement().map(|()| stmt);
        }
        self.nested(|p| {
            let pos = p.pos();
            let kind = match p.text(0) {
                "if" => p.if_statement()?,
                "while" => p.while_statement()?,
                "for" => p.for_statement()?,
                "try" => p.try_statement()?,
                _ => p.do_statement()?,
            };
            Ok(Stmt { kind, pos })
        })
    }

    fn end_statement(&mut self) -> Compiled<()> {
        if self.take(";") || *self.kind(0) == Tok::Eof { Ok(()) } else { self.unexpected("{<EOF>, ';'}") }
    }

    fn plain_statement(&mut self) -> Compiled<Stmt> {
        self.nested(|p| {
            let pos = p.pos();
            let word = if *p.kind(0) == Tok::Word { p.text(0) } else { "" };
            if matches!(word, "return" | "throw" | "break" | "continue") {
                p.advance();
            }
            let kind = match word {
                "return" => StmtKind::Return(p.expression_if_any()?),
                "throw" => StmtKind::Throw(p.expression()?),
                "break" => StmtKind::Break,
                "continue" => StmtKind::Continue,
                _ => p.simple()?,
            };
            Ok(Stmt { kind, pos })
        })
    }

    fn expression_if_any(&mut self) -> Compiled<Option<Expr>> {
        if self.starts_expression() { self.expression().map(Some) } else { Ok(None) }
    }

    /// A declaration or an expression, as also allowed in the head of a `for`.
    fn simple(&mut self) -> Compiled<StmtKind> {
        if !matches!(self.type_len(0), Some(len) if self.is_name(len) || self.is_plain_type(0, len)) {
            return Ok(StmtKind::Expr(self.expression()?));
        }
        let ty = self.type_name()?;
        if self.take("[") {
            return self.unexpected("']'");
        }
        let mut vars = Vec::new();
        loop {
            let pos = self.pos();
            let name = self.name()?;
            let value = if self.take("=") { Some(self.expression()?) } else { None };
            vars.push(Declared { name, value, pos });
            if !self.take(",") {
                return Ok(StmtKind::Declare { ty, vars });
            }
        }
    }

    /// The body of a loop or condition: a block or a single statement.
    fn trailer(&mut self) -> Compiled<Vec<Stmt>> {
        if self.is("{") {
            return self.block();
        }
        Ok(vec![self.statement()?])
    }

    fn loop_body(&mut self) -> Compiled<Option<Vec<Stmt>>> {
        if self.take(";") { Ok(None) } else { self.trailer().map(Some) }
    }

    fn condition(&mut self) -> Compiled<Expr> {
        self.expect("(")?;
        let cond = self.expression()?;
        self.expect(")")?;
        Ok(cond)
    }

    fn if_statement(&mut self) -> Compiled<StmtKind> {
        self.advance();
        let cond = self.condition()?;
        let then = self.trailer()?;
        let other = if self.take_word("else") { Some(self.trailer()?) } else { None };
        Ok(StmtKind::If { cond, then, other })
    }

    fn while_statement(&mut self) -> Compiled<StmtKind> {
        self.advance();
        let cond = self.condition()?;
        Ok(StmtKind::While { cond, body: self.loop_body()?, body_first: false })
    }

    fn do_statement(&mut self) -> Compiled<StmtKind> {
        self.advance();
        let body = Some(self.block()?);
        if !self.take_word("while") {
            return self.unexpected("'while'");
        }
        let cond = self.condition()?;
        self.end_statement()?;
        Ok(StmtKind::While { cond, body, body_first: true })
    }

    fn for_statement(&mut self) -> Compiled<StmtKind> {
        self.advance();
        if !self.take("(") {
            return self.unexpected("");
        }
        if self.is_name(0) && *self.kind(1) == Tok::Word && self.text(1) == "in" {
            let ty = TypeName { name: "def".into(), dims: 0, pos: self.pos() };
            let name = self.name()?;
            self.advance();
            return self.for_each(ty, name);
        }
        if matches!(self.type_len(0), Some(len) if self.is_name(len) && self.is_at(len + 1, ":")) {
            let ty = self.type_name()?;
            let name = self.name()?;
            self.advance();
            return self.for_each(ty, name);
        }
        if let Some(at) = self.stray_token(|_, _| false) {
            return self.stray(at);
        }
        let pos = self.pos();
        let init = if self.is(";") { None } else { Some(Box::new(Stmt { kind: self.simple()?, pos })) };
        self.expect(";")?;
        let cond = self.expression_if_any()?;
        self.expect(";")?;
        let after = self.expression_if_any()?;
        self.expect(")")?;
        Ok(StmtKind::For { init, cond, after, body: self.loop_body()? })
    }

    fn for_each(&mut self, ty: TypeName, name: String) -> Compiled<StmtKind> {
        let over = self.expression()?;
        self.expect(")")?;
        Ok(StmtKind::ForEach { ty, name, over, body: self.trailer()? })
    }

    fn try_statement(&mut self) -> Compiled<StmtKind> {
        self.advance();
        let body = self.block()?;
        let mut catches = Vec::new();
        while self.is_word("catch") {
            let pos = self.pos();
            self.advance();
            self.expect("(")?;
            let class = self.type_name()?;
            let name = self.name()?;
            self.expect(")")?;
            catches.push(Catch { class, name, body: self.block()?, pos });
        }
        if catches.is_empty() {
            return self.unexpected("'catch'");
        }
        Ok(StmtKind::Try { body, catches })
    }

    // Expressions.

    fn expression(&mut self) -> Compiled<Expr> {
        Ok(self.assignment()?.expr)
    }

    fn assignment(&mut self) -> Compiled<Built> {
        self.nested(|p| {
            let pos = p.pos();
            let left = p.open(|p| p.binary(1))?;
            if p.take("?") {
                let then = p.assignment()?;
                p.expect(":")?;
                let other = p.assignment()?;
                let below = left.height.max(then.height).max(other.height);
                let kind = ExprKind::Cond(Box::new(left.expr), Box::new(then.expr), Box::new(other.expr));
                return p.build(kind, pos, below);
            }
            let op = match p.kind(0) {
                Tok::Punct("=") => None,
                Tok::Punct("+=") => Some(BinOp::Add),
                Tok::Punct("-=") => Some(BinOp::Sub),
                Tok::Punct("*=") => Some(BinOp::Mul),
                Tok::Punct("/=") => Some(BinOp::Div),
                Tok::Punct("%=") => Some(BinOp::Rem),
                Tok::Punct("&=") => Some(BinOp::And),
                Tok::Punct("^=") => Some(BinOp::Xor),
                Tok::Punct("|=") => Some(BinOp::Or),
                Tok::Punct("<<=") => Some(BinOp::Shl),
                Tok::Punct(">>=") => Some(BinOp::Shr),
                Tok::Punct(">>>=") => Some(BinOp::UShr),
                _ => return Ok(left),
            };
            p.advance();
            let right = p.assignment()?;
            let below = left.height.max(right.height);
            p.build(ExprKind::Assign(op, Box::new(left.expr), Box::new(right.expr)), pos, below)
        })
    }

    fn operator(&self) -> &'static str {
        match self.kind(0) {
            Tok::Punct(p) => p,
            Tok::Word if self.text(0) == "instanceof" => "instanceof",
            _ => "",
        }
    }

    fn binary(&mut self, least: u8) -> Compiled<Built> {
        let pos = self.pos();
        let mut left = self.unary()?;
        loop {
            let op = self.operator();
            let binds = precedence(op);
            if binds < least || binds == 0 {
                return Ok(left);
            }
            self.advance();
            if op == "instanceof" {
                let ty = self.type_name()?;
                left = self.build(ExprKind::InstanceOf(Box::new(left.expr), ty), pos, left.height)?;
                continue;
            }
            if op == "&&" || op == "||" {
                left = self.logic(left, op == "&&", binds, pos)?;
                continue;
            }
            // Only `?:` groups to the right.
            let right = if op == "?:" { self.nested(|p| p.binary(binds))? } else { self.binary(binds + 1)? };
            let below = left.height.max(right.height);
            let (a, b) = (Box::new(left.expr), Box::new(right.expr));
            let kind = match op {
                "*" => ExprKind::Binary(BinOp::Mul, a, b),
                "/" => ExprKind::Binary(BinOp::Div, a, b),
                "%" => ExprKind::Binary(BinOp::Rem, a, b),
                "+" => ExprKind::Binary(BinOp::Add, a, b),
                "-" => ExprKind::Binary(BinOp::Sub, a, b),
                "<<" => ExprKind::Binary(BinOp::Shl, a, b),
                ">>" => ExprKind::Binary(BinOp::Shr, a, b),
                ">>>" => ExprKind::Binary(BinOp::UShr, a, b),
                "&" => ExprKind::Binary(BinOp::And, a, b),
                "^" => ExprKind::Binary(BinOp::Xor, a, b),
                "|" => ExprKind::Binary(BinOp::Or, a, b),
                "=~" => ExprKind::Binary(BinOp::Find, a, b),
                "==~" => ExprKind::Binary(BinOp::Match, a, b),
                "<" => ExprKind::Compare(CmpOp::Lt, a, b),
                "<=" => ExprKind::Compare(CmpOp::Le, a, b),
                ">" => ExprKind::Compare(CmpOp::Gt, a, b),
                ">=" => ExprKind::Compare(CmpOp::Ge, a, b),
                "==" => ExprKind::Compare(CmpOp::Eq, a, b),
                "!=" => ExprKind::Compare(CmpOp::Ne, a, b),
                "===" => ExprKind::Compare(CmpOp::Same, a, b),
                "!==" => ExprKind::Compare(CmpOp::NotSame, a, b),
                _ => ExprKind::Elvis(a, b),
            };
            left = self.build(kind, pos, below)?;
        }
    }

    /// `a && b && c ...`, as a balanced tree: generated scripts may join
    /// hundreds of conditions, and how they are grouped makes no difference.
    fn logic(&mut self, first: Built, and: bool, binds: u8, pos: u32) -> Compiled<Built> {
        let op = if and { "&&" } else { "||" };
        let mut terms = vec![(first, pos)];
        loop {
            let pos = self.pos();
            terms.push((self.binary(binds + 1)?, pos));
            if !self.take(op) {
                break;
            }
        }
        while terms.len() > 1 {
            let mut joined = Vec::with_capacity(terms.len().div_ceil(2));
            let mut rest = terms.into_iter();
            while let Some((a, pos)) = rest.next() {
                match rest.next() {
                    Some((b, _)) => {
                        let below = a.height.max(b.height);
                        let kind = ExprKind::Logic(and, Box::new(a.expr), Box::new(b.expr));
                        joined.push((self.build(kind, pos, below)?, pos));
                    }
                    None => joined.push((a, pos)),
                }
            }
            terms = joined;
        }
        match terms.pop() {
            Some((only, _)) => Ok(only),
            None => self.unexpected(""),
        }
    }

    fn unary(&mut self) -> Compiled<Built> {
        let pos = self.pos();
        let op = match self.kind(0) {
            Tok::Punct("++" | "--") => {
                let by = if self.is("++") { 1 } else { -1 };
                self.advance();
                let target = self.nested(Self::postfix)?;
                let kind = ExprKind::Step { target: Box::new(target.expr), by, old: false };
                return self.build(kind, pos, target.height);
            }
            Tok::Punct("+") => UnaryOp::Plus,
            Tok::Punct("-") => UnaryOp::Minus,
            Tok::Punct("!") => UnaryOp::Not,
            Tok::Punct("~") => UnaryOp::BitNot,
            Tok::Punct("(") if self.at_cast() => {
                self.advance();
                let ty = self.type_name()?;
                self.expect(")")?;
                let value = self.nested(Self::unary)?;
                return self.build(ExprKind::Cast(ty, Box::new(value.expr)), pos, value.height);
            }
            _ => return self.postfix(),
        };
        self.advance();
        // The smallest numbers can only be written with their sign.
        if op == UnaryOp::Minus && matches!(self.kind(0), Tok::Int { .. } | Tok::Decimal) {
            let mut value = self.nested(Self::postfix)?;
            if let ExprKind::Int { negative, .. } | ExprKind::Decimal { negative, .. } = &mut value.expr.kind
            {
                *negative = true;
                return Ok(value);
            }
            return self.build(ExprKind::Unary(op, Box::new(value.expr)), pos, value.height);
        }
        let value = self.nested(Self::unary)?;
        self.build(ExprKind::Unary(op, Box::new(value.expr)), pos, value.height)
    }

    /// Whether `(` begins a cast. A name in parentheses may also be a value;
    /// then it is a cast only if a value follows that could not go on with it.
    fn at_cast(&self) -> bool {
        let Some(len) = self.type_len(1) else { return false };
        if !self.is_at(len + 1, ")") {
            return false;
        }
        let word = self.text(1);
        if PRIMITIVES.contains(&word) || word == "def" || self.is_at(len, "]") {
            return true;
        }
        let next = len + 2;
        match self.kind(next) {
            Tok::Word => self.text(next) != "instanceof" && self.text(next) != "in",
            Tok::Int { .. } | Tok::Decimal | Tok::Str(_) | Tok::Regex { .. } => true,
            Tok::Punct("(" | "!" | "~" | "$") => true,
            // `(a)[0]` is an element of a, `(List)[1, 2]` a list.
            Tok::Punct("[") => match self.closing(next) {
                Some(end) if end == next + 1 => true,
                Some(end) => self.has_separator(next + 1, end),
                None => false,
            },
            _ => false,
        }
    }

    /// Whether there is a comma or colon between two places, not counting
    /// those inside further brackets.
    fn has_separator(&self, from: usize, to: usize) -> bool {
        let mut i = from;
        while i < to {
            match self.kind(i) {
                Tok::Punct("," | ":") => return true,
                Tok::Punct("(" | "[" | "{") => i = self.closing(i).unwrap_or(to),
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn postfix(&mut self) -> Compiled<Built> {
        let start = self.pos();
        let mut value = self.primary()?;
        loop {
            let pos = self.pos();
            match self.kind(0) {
                Tok::Punct(dot @ ("." | "?.")) => {
                    let safe = *dot == "?.";
                    self.advance();
                    if *self.kind(0) != Tok::Member {
                        return self.unexpected("");
                    }
                    let name = self.text(0).to_string();
                    self.advance();
                    let on = Box::new(value.expr);
                    if self.is("(") {
                        let (args, height) = self.arguments()?;
                        let kind = ExprKind::Method { on, name, args, safe };
                        value = self.build(kind, pos, height.max(value.height))?;
                    } else {
                        value = self.build(ExprKind::Field { on, name, safe }, pos, value.height)?;
                    }
                }
                Tok::Punct("[") => {
                    self.advance();
                    let index = self.assignment()?;
                    self.expect("]")?;
                    let below = value.height.max(index.height);
                    value =
                        self.build(ExprKind::Index(Box::new(value.expr), Box::new(index.expr)), pos, below)?;
                }
                Tok::Punct("++" | "--") => {
                    let by = if self.is("++") { 1 } else { -1 };
                    self.advance();
                    let kind = ExprKind::Step { target: Box::new(value.expr), by, old: true };
                    return self.build(kind, start, value.height);
                }
                _ => return Ok(value),
            }
        }
    }

    fn primary(&mut self) -> Compiled<Built> {
        let pos = self.pos();
        let kind = match self.kind(0).clone() {
            Tok::Punct("(") => {
                self.advance();
                if let Some(len) = self.type_len(0).filter(|len| self.is_plain_type(0, *len)) {
                    return self.stray(if self.is_at(len, "[") { len + 1 } else { len });
                }
                let inner = self.assignment()?;
                self.expect(")")?;
                return Ok(inner);
            }
            Tok::Punct("[") => return self.collection(),
            Tok::Punct("$") => {
                self.advance();
                if !self.is("(") {
                    return self.unexpected("'('");
                }
                let (args, height) = self.arguments()?;
                return self.build(ExprKind::Call("$".into(), args), pos, height);
            }
            Tok::Int { radix } => {
                let text = self.text(0).trim_end_matches(['l', 'L']);
                let long = text.len() < self.text(0).len();
                let digits = if radix == 16 { &text[2..] } else { text }.to_string();
                ExprKind::Int { digits, radix, long, negative: false }
            }
            Tok::Decimal => ExprKind::Decimal { digits: self.text(0).to_string(), negative: false },
            Tok::Str(text) => ExprKind::Str(text),
            Tok::Regex { pattern, flags } => ExprKind::Regex { pattern, flags },
            Tok::Word => match self.text(0) {
                "true" => ExprKind::Bool(true),
                "false" => ExprKind::Bool(false),
                "null" => ExprKind::Null,
                "new" => return self.new_value(),
                word if self.is_name(0) => {
                    self.advance();
                    if self.is("(") {
                        let (args, height) = self.arguments()?;
                        return self.build(ExprKind::Call(word.into(), args), pos, height);
                    }
                    return self.build(ExprKind::Name(word.into()), pos, 0);
                }
                _ => return self.unexpected(""),
            },
            _ => return self.unexpected(""),
        };
        self.advance();
        self.build(kind, pos, 0)
    }

    /// `[1, 2]`, `[]`, `['a': 1]` or `[:]`.
    fn collection(&mut self) -> Compiled<Built> {
        let pos = self.pos();
        self.advance();
        if self.take("]") {
            return self.build(ExprKind::List(Vec::new()), pos, 0);
        }
        if self.take(":") {
            self.expect("]")?;
            return self.build(ExprKind::Map(Vec::new()), pos, 0);
        }
        let first = self.assignment()?;
        let mut below = first.height;
        if !self.is(":") {
            let mut items = vec![first.expr];
            while self.take(",") {
                let item = self.assignment()?;
                below = below.max(item.height);
                items.push(item.expr);
            }
            self.expect("]")?;
            return self.build(ExprKind::List(items), pos, below);
        }
        self.advance();
        let value = self.assignment()?;
        below = below.max(value.height);
        let mut entries = vec![(first.expr, value.expr)];
        while self.take(",") {
            let key = self.assignment()?;
            self.expect(":")?;
            let value = self.assignment()?;
            below = below.max(key.height).max(value.height);
            entries.push((key.expr, value.expr));
        }
        self.expect("]")?;
        self.build(ExprKind::Map(entries), pos, below)
    }

    fn new_value(&mut self) -> Compiled<Built> {
        let pos = self.pos();
        self.advance();
        let mut ty = self.type_name()?;
        if ty.dims > 0 {
            if ty.dims > 1 {
                self.at -= 2 * (ty.dims as usize - 1);
                return self.unexpected("");
            }
            self.expect("{")?;
            let mut items = Vec::new();
            let mut below = 0;
            while !self.is("}") {
                if !items.is_empty() {
                    self.expect(",")?;
                }
                let item = self.assignment()?;
                below = below.max(item.height);
                items.push(item.expr);
            }
            self.expect("}")?;
            return self.build(ExprKind::ArrayOf(ty, items), pos, below);
        }
        if self.is("(") {
            let (args, height) = self.arguments()?;
            return self.build(ExprKind::New(ty, args), pos, height);
        }
        let mut sizes = Vec::new();
        let mut below = 0;
        while self.is("[") {
            if ty.dims == u8::MAX {
                return self.too_deep();
            }
            self.advance();
            let size = self.assignment()?;
            self.expect("]")?;
            below = below.max(size.height);
            sizes.push(size.expr);
            ty.dims += 1;
        }
        if sizes.is_empty() {
            return self.unexpected("'(', '['");
        }
        self.build(ExprKind::NewArray(ty, sizes), pos, below)
    }

    fn arguments(&mut self) -> Compiled<(Vec<Expr>, u32)> {
        self.expect("(")?;
        let mut args = Vec::new();
        let mut height = 0;
        while !self.is(")") {
            if !args.is_empty() {
                self.expect(",")?;
            }
            let arg = self.argument()?;
            height = height.max(arg.height);
            args.push(arg.expr);
        }
        self.advance();
        Ok((args, height))
    }

    fn argument(&mut self) -> Compiled<Built> {
        if self.at_lambda() {
            return self.nested(Self::lambda);
        }
        let pos = self.pos();
        let this = self.is_word("this");
        if this && !self.is_at(1, "::") {
            return self.stray(1);
        }
        if let Some(len) = if this { Some(1) } else { self.type_len(0) }
            && self.is_at(len, "::")
        {
            let on = match this {
                true => {
                    self.advance();
                    TypeName { name: "this".into(), dims: 0, pos }
                }
                false => self.type_name()?,
            };
            self.advance();
            let name = if self.take_word("new") { "new".to_string() } else { self.name()? };
            return self.build(ExprKind::FuncRef { on, name }, pos, 0);
        }
        self.assignment()
    }

    /// Whether an argument can only be a function. One that lacks its arrow
    /// is one, too.
    fn at_lambda(&self) -> bool {
        let typed = |at: usize| matches!(self.type_len(at), Some(len) if self.is_name(at + len));
        if !self.is("(") {
            return typed(0) || (self.is_name(0) && self.is_at(1, "->"));
        }
        let closes = |at: usize| self.is_at(at, ")") && self.is_at(at + 1, "->");
        self.is_at(1, ")") || typed(1) || (self.is_name(1) && (self.is_at(2, ",") || closes(2)))
    }

    fn lambda_param(&mut self) -> Compiled<(Option<TypeName>, String)> {
        let typed = matches!(self.type_len(0), Some(len) if self.is_name(len) || self.is_plain_type(0, len));
        let ty = if typed { Some(self.type_name()?) } else { None };
        Ok((ty, self.name()?))
    }

    fn lambda(&mut self) -> Compiled<Built> {
        let pos = self.pos();
        let mut params = Vec::new();
        if self.take("(") {
            while !self.is(")") {
                if !params.is_empty() {
                    self.expect(",")?;
                }
                params.push(self.lambda_param()?);
            }
            self.advance();
        } else {
            params.push(self.lambda_param()?);
        }
        self.expect("->")?;
        // Its height is that of everything inside, statements included.
        let (tallest, deepest) =
            (std::mem::take(&mut self.tallest), std::mem::replace(&mut self.deepest, self.level));
        let expression = !self.is("{");
        let body = if expression {
            let at = self.pos();
            let value = self.expression()?;
            vec![Stmt { kind: StmtKind::Expr(value), pos: at }]
        } else {
            self.block()?
        };
        let height = self.tallest + (self.deepest - self.level);
        self.tallest = self.tallest.max(tallest);
        self.deepest = self.deepest.max(deepest);
        self.build(ExprKind::Lambda { params, body, expression }, pos, height)
    }
}
