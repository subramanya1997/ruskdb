//! A script as the interpreter runs it: names are slots, methods are
//! functions, and arithmetic knows its types where the source does.

use std::sync::Arc;

use crate::api::{Constant, Method};
use crate::ast::{BinOp, CmpOp, UnaryOp};
use crate::context::Global;
use crate::ops::Num;
use crate::types::{Base, ClassId, Ty};
use crate::value::Value;

/// A constant that needs no memory.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Prim {
    Bool(bool),
    Byte(i8),
    Short(i16),
    Char(u16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
}

impl Prim {
    #[inline]
    pub fn value(self) -> Value {
        match self {
            Prim::Bool(v) => Value::Bool(v),
            Prim::Byte(v) => Value::Byte(v),
            Prim::Short(v) => Value::Short(v),
            Prim::Char(v) => Value::Char(v),
            Prim::Int(v) => Value::Int(v),
            Prim::Long(v) => Value::Long(v),
            Prim::Float(v) => Value::Float(v),
            Prim::Double(v) => Value::Double(v),
        }
    }

    pub fn of(value: &Value) -> Option<Prim> {
        Some(match value {
            Value::Bool(v) => Prim::Bool(*v),
            Value::Byte(v) => Prim::Byte(*v),
            Value::Short(v) => Prim::Short(*v),
            Value::Char(v) => Prim::Char(*v),
            Value::Int(v) => Prim::Int(*v),
            Value::Long(v) => Prim::Long(*v),
            Value::Float(v) => Prim::Float(*v),
            Value::Double(v) => Prim::Double(*v),
            _ => return None,
        })
    }
}

#[derive(Debug)]
pub(crate) struct Node {
    pub op: Op,
    /// The place an error in this node is reported at.
    pub line: u32,
}

pub(crate) type Two = Box<(Node, Node)>;

#[derive(Debug)]
pub(crate) enum Op {
    Null,
    Prim(Prim),
    /// A string constant of the program.
    Str(u32),
    Local(u32),
    /// Assigns, and is the assigned value.
    Set(u32, Box<Node>),
    /// Runs all, and is the last.
    Seq(Box<[Node]>),
    /// A variable the context provides.
    Global(Global),
    SetGlobal(Global, Box<Node>),
    /// `params.name`, looked up when the environment was made.
    Param(u32),
    /// `params._source` of the current document.
    Source,

    Math(BinOp, Num, Two),
    MathDef(BinOp, Two),
    /// `a op= b` on `def`.
    Compound(BinOp, Two),
    Negate(Num, Box<Node>),
    BitNot(Num, Box<Node>),
    UnaryDef(UnaryOp, Box<Node>),
    Not(Box<Node>),
    And(Two),
    Or(Two),
    /// Two numbers, both already of this type.
    Compare(CmpOp, Num, Two),
    CompareDef(CmpOp, Two),
    /// `equals` of two references, or its opposite.
    Equals(bool, Two),
    /// The same object, or its opposite.
    Same(bool, Two),
    Cond(Box<(Node, Node, Node)>),
    Elvis(Two),
    /// `a?.b`: `a` goes to a slot, and the rest runs unless it is null.
    IfPresent(u32, Two),
    Concat(Box<[Node]>),
    Find(Two),
    Match(Two),

    /// Between numeric types.
    Convert(Base, Box<Node>),
    /// From `def`, `true` if the source spells the cast out.
    Cast(Ty, bool, Box<Node>),
    /// A reference that has to be of a class.
    Check(Ty, Box<Node>),
    CharToString(Box<Node>),
    StringToChar(Box<Node>),
    InstanceOf(Ty, Box<Node>),

    List(Box<[Node]>),
    Map(Box<[(Node, Node)]>),
    /// An array with these sizes; `Ty` is the type of its elements.
    NewArray(Ty, Box<[Node]>),
    ArrayOf(Ty, Box<[Node]>),
    ArrayLength(Box<Node>),
    Ready(u32),

    /// A method found at compile time. The receiver is the first argument.
    Call(&'static Method, Box<[Node]>),
    /// A function whose first arguments are looked at once and for all.
    Bound {
        method: &'static Method,
        fixed: Box<[Node]>,
        made_at: u32,
        args: Box<[Node]>,
        site: u32,
    },
    /// `new` for exceptions, which remember where they were made.
    Exception(ClassId, Box<[Node]>),
    /// `Integer.MAX_VALUE` and the like.
    Constant(&'static Constant),
    F1(fn(f64) -> f64, Box<Node>),
    F2(fn(f64, f64) -> f64, Two),
    /// A method found by the class of the first argument at run time.
    CallDef {
        name: Arc<str>,
        args: Box<[Node]>,
        site: u32,
    },
    GetDef {
        name: Arc<str>,
        on: Box<Node>,
        site: u32,
    },
    SetDef {
        name: Arc<str>,
        parts: Two,
        site: u32,
    },
    /// An element of an array or list, counted from the end if negative.
    Index(Two),
    SetIndex(Box<(Node, Node, Node)>),
    /// `def[index]`. The type is the static one of the index.
    IndexDef(Ty, Two),
    SetIndexDef(Ty, Box<(Node, Node, Node)>),

    /// A function of the script.
    Function(u32, Box<[Node]>),
    /// A lambda with the slots it captures.
    Lambda {
        function: u32,
        captured: Box<[u32]>,
        interface: Option<ClassId>,
    },
    /// `Type::method`, or `Type::new`.
    MethodRef {
        class: ClassId,
        name: Arc<str>,
        interface: Option<ClassId>,
    },
    /// `value::method`, looked up by the class of the value.
    BoundRef {
        name: Arc<str>,
        on: Box<Node>,
        interface: Option<ClassId>,
    },
    /// `new int[]`, as in `int[]::new`.
    ArrayRef(Ty, Option<ClassId>),

    /// `doc['name']` and what is most often asked of it.
    Doc(u32),
    DocValue(u32),
    DocSize(u32),
    DocEmpty(u32),
    Score,
}

#[derive(Debug)]
pub(crate) enum St {
    Expr(Node),
    /// A declaration without a value starts from the zero of its type.
    Declare(u32, Option<Node>, Ty),
    If(Node, Block, Option<Block>),
    Loop {
        init: Option<Box<St>>,
        cond: Option<Node>,
        after: Option<Node>,
        body: Block,
        body_first: bool,
        line: u32,
    },
    ForEach {
        slot: u32,
        over: Node,
        cast: Ty,
        body: Block,
        line: u32,
    },
    Return(Option<Node>),
    Throw(Node),
    Break,
    Continue,
    Try(Block, Box<[(ClassId, u32, Block)]>),
}

#[derive(Debug)]
pub(crate) struct Block {
    pub statements: Box<[St]>,
    /// Steps charged for each run, by the size of the expressions.
    pub cost: u32,
}

#[derive(Debug)]
pub(crate) struct Function {
    pub params: Box<[Ty]>,
    pub returns: Ty,
    pub slots: u32,
    pub body: Block,
    /// Levels of nested evaluation it takes, not counting calls.
    pub depth: u32,
}

/// The parts of a compiled script that all threads share.
#[derive(Debug)]
pub(crate) struct Program {
    pub context: crate::context::Context,
    /// What an expression computes, in place of all below but its names.
    pub formula: Option<crate::expression::Formula>,
    pub main: Function,
    pub functions: Vec<Function>,
    pub strings: Vec<Box<str>>,
    /// Regular expressions and the like.
    pub ready: Vec<crate::ready::Ready>,
    /// Fields named by constants, which are looked up once, and where the
    /// source first names them.
    pub fields: Vec<(Box<str>, u32)>,
    /// Parameters named by constants, if that is all the script reads of them.
    pub params: Vec<Box<str>>,
    /// Places where a method is looked up at run time.
    pub sites: u32,
    /// Where statements begin.
    pub statements: Vec<u32>,
    pub uses: Uses,
    /// Whether `_source` has to be put into `params` before a run.
    pub puts_source: bool,
    /// Whether `params` needs the other ways to the document as well.
    pub puts_lookups: bool,
}

/// What a script asks the host for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Uses {
    pub score: bool,
    pub doc: bool,
    pub source: bool,
    pub term_stats: bool,
}
