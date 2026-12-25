//! A parsed script, before any type is known.

#[derive(Debug)]
pub(crate) struct Source {
    pub functions: Vec<Function>,
    pub body: Vec<Stmt>,
    /// Whether `_source` stands anywhere in it.
    pub names_source: bool,
}

#[derive(Debug)]
pub(crate) struct Function {
    pub name: String,
    pub returns: TypeName,
    pub params: Vec<(TypeName, String)>,
    pub body: Vec<Stmt>,
    pub pos: u32,
}

/// A type as written, for example `Map.Entry[]`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TypeName {
    pub name: String,
    pub dims: u8,
    pub pos: u32,
}

#[derive(Debug)]
pub(crate) struct Stmt {
    pub kind: StmtKind,
    pub pos: u32,
}

#[derive(Debug)]
pub(crate) struct Declared {
    pub name: String,
    pub value: Option<Expr>,
    pub pos: u32,
}

#[derive(Debug)]
pub(crate) struct Catch {
    pub class: TypeName,
    pub name: String,
    pub body: Vec<Stmt>,
    pub pos: u32,
}

#[derive(Debug)]
pub(crate) enum StmtKind {
    If {
        cond: Expr,
        then: Vec<Stmt>,
        other: Option<Vec<Stmt>>,
    },
    /// `do` loops run their body first.
    While {
        cond: Expr,
        body: Option<Vec<Stmt>>,
        body_first: bool,
    },
    For {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        after: Option<Expr>,
        body: Option<Vec<Stmt>>,
    },
    ForEach {
        ty: TypeName,
        name: String,
        over: Expr,
        body: Vec<Stmt>,
    },
    Try {
        body: Vec<Stmt>,
        catches: Vec<Catch>,
    },
    Declare {
        ty: TypeName,
        vars: Vec<Declared>,
    },
    Return(Option<Expr>),
    Throw(Expr),
    Expr(Expr),
    Break,
    Continue,
}

#[derive(Debug)]
pub(crate) struct Expr {
    pub kind: ExprKind,
    pub pos: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinOp {
    Mul,
    Div,
    Rem,
    Add,
    Sub,
    Shl,
    Shr,
    UShr,
    And,
    Xor,
    Or,
    /// `=~`, somewhere in the text.
    Find,
    /// `==~`, all of the text.
    Match,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    /// `===`
    Same,
    /// `!==`
    NotSame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnaryOp {
    Plus,
    Minus,
    Not,
    BitNot,
}

#[derive(Debug)]
pub(crate) enum ExprKind {
    Null,
    Bool(bool),
    /// Digits with radix, and whether `l` followed.
    Int {
        digits: String,
        radix: u32,
        long: bool,
        negative: bool,
    },
    Decimal {
        digits: String,
        negative: bool,
    },
    Str(String),
    Regex {
        pattern: String,
        flags: String,
    },
    /// A variable, or the first part of a class name.
    Name(String),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Compare(CmpOp, Box<Expr>, Box<Expr>),
    /// `&&` if true, `||` if false.
    Logic(bool, Box<Expr>, Box<Expr>),
    InstanceOf(Box<Expr>, TypeName),
    Unary(UnaryOp, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    Elvis(Box<Expr>, Box<Expr>),
    /// `a = b`, or `a op= b`.
    Assign(Option<BinOp>, Box<Expr>, Box<Expr>),
    /// `++` and `--`, by how much, and whether the old value is the result.
    Step {
        target: Box<Expr>,
        by: i32,
        old: bool,
    },
    Cast(TypeName, Box<Expr>),
    List(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
    New(TypeName, Vec<Expr>),
    /// `new int[3][]` has one size and two dimensions.
    NewArray(TypeName, Vec<Expr>),
    ArrayOf(TypeName, Vec<Expr>),
    /// A function of the script or the context.
    Call(String, Vec<Expr>),
    Method {
        on: Box<Expr>,
        name: String,
        args: Vec<Expr>,
        safe: bool,
    },
    Field {
        on: Box<Expr>,
        name: String,
        safe: bool,
    },
    Index(Box<Expr>, Box<Expr>),
    Lambda {
        params: Vec<(Option<TypeName>, String)>,
        body: Vec<Stmt>,
        expression: bool,
    },
    /// `Type::name`, `value::name`, `this::name` or `Type::new`.
    FuncRef {
        on: TypeName,
        name: String,
    },
}
