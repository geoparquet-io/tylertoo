//! Attribute (row) filtering — `--filter` / `--where` (#315).
//!
//! A small SQL-WHERE-style predicate over the input's property columns,
//! evaluated during the pass-1 scan so it composes with `--bbox` and feeds
//! the same downstream pipeline: a row the predicate does not accept simply
//! never produces an `AssignFeature`, exactly like a bbox miss.
//!
//! # Grammar (hand-rolled recursive descent — no new dependencies)
//!
//! ```text
//! expr      := or_expr
//! or_expr   := and_expr ( OR and_expr )*
//! and_expr  := unary ( AND unary )*
//! unary     := NOT unary | '(' expr ')' | predicate
//! predicate := column cmp_op literal
//!            | column [NOT] IN '(' literal ( ',' literal )* ')'
//!            | column IS [NOT] NULL
//!            | column [NOT] ( LIKE | ILIKE ) 'pattern'
//! cmp_op    := '=' | '==' | '!=' | '<>' | '<' | '<=' | '>' | '>='
//! column    := bare identifier | "double-quoted identifier"
//! literal   := number | 'single-quoted string' | TRUE | FALSE
//! ```
//!
//! Keywords are case-insensitive. The column must be on the left-hand side
//! of a comparison. String literals escape an embedded quote by doubling it
//! (`'it''s'`). `= NULL` is rejected with a hint to use `IS NULL`.
//!
//! `LIKE` and `ILIKE` require a string column. In patterns, `%` matches any
//! run of characters, including none, and `_` matches exactly one character.
//! A backslash escapes the next character: `'50\%'` matches the literal
//! `50%`. A trailing backslash is literal. There is no `ESCAPE` clause.
//! `LIKE` is case-sensitive; `ILIKE` uses Unicode simple case folding:
//! `'são%'` matches `'SÃO PAULO'`, but `ß` does not match `SS`.
//! A NULL value yields UNKNOWN, so both `LIKE` and `NOT LIKE` drop the row;
//! the same holds for `ILIKE` and `NOT ILIKE`.
//! A case-sensitive `LIKE` with a literal prefix, such as `'São%'`, prunes
//! row groups using min/max statistics, like `=`. `ILIKE`, `NOT LIKE`, and
//! `NOT ILIKE` prune only all-null row groups.
//!
//! # Null semantics (SQL three-valued logic)
//!
//! Comparisons and `IN` over a NULL value yield UNKNOWN, `AND`/`OR`/`NOT`
//! combine with Kleene logic, and a row is kept only when the whole
//! expression evaluates to TRUE — so `confidence > 0.8` drops null-confidence
//! rows, and `NOT (confidence > 0.8)` drops them too (UNKNOWN, not TRUE).
//! `IS NULL` / `IS NOT NULL` are the explicit null tests and always yield
//! TRUE/FALSE.
//!
//! # Row-group statistics pushdown
//!
//! [`BoundFilter::select_row_groups`] prunes input row groups whose parquet
//! column chunk statistics (min/max/null-count) prove the predicate cannot
//! match any row — footer-only, no data pages read, which on remote input
//! means the pruned byte ranges are never fetched. The test is conservative:
//! missing or non-prunable statistics (and every `NOT (...)` subtree) keep
//! the row group, and the exact per-row evaluation in pass 1 guarantees
//! identical output either way. Statistics min/max are valid bounds even
//! when writers truncate them, so bound-based pruning stays correct.
//!
//! Numeric comparisons are performed in `f64` (through the ranking path's
//! `extract_numeric_values`); Int64 statistics outside the exact-`f64`
//! range (|v| >= 2^53) are widened before pruning so rounding can never prune
//! a matching row group. A NaN — nodata in most float columns, and a value no
//! comparison can answer — evaluates to UNKNOWN like a null rather than to
//! TRUE/FALSE, and NaN column statistics are treated as no statistics at all
//! (#428): they bound nothing, and taking them as bounds would prune row
//! groups holding matching rows.

use std::collections::HashMap;

use std::sync::Arc;

use arrow_arith::boolean::{and_kleene, not, or_kleene};
use arrow_array::cast::AsArray;
use arrow_array::types::Float64Type;
use arrow_array::{
    Array, ArrayRef, BooleanArray, Float64Array, LargeStringArray, RecordBatch, Scalar,
    StringArray, StringViewArray,
};
use arrow_buffer::{BooleanBuffer, NullBuffer, ScalarBuffer};
use arrow_ord::cmp;
use arrow_schema::{DataType, Schema, TimeUnit};
use tylertoo_io::Statistics;
use tylertoo_io::{ParquetMetaData, RowGroupMetaData};

/// Errors from parsing or binding a `--filter` expression.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FilterError {
    /// The expression source failed to parse.
    #[error("invalid --filter expression: {0}")]
    Parse(String),
    /// The expression references a column absent from the input schema.
    #[error("--filter references unknown column {name:?} (input columns: {available})")]
    #[non_exhaustive]
    UnknownColumn {
        /// The unresolved column name.
        name: String,
        /// Comma-joined available column names, for the error message.
        available: String,
    },
    /// The referenced column has a type the filter cannot evaluate.
    #[error(
        "--filter column {name:?} has unsupported type {data_type} \
         (supported: numeric, string, boolean, timestamp)"
    )]
    #[non_exhaustive]
    UnsupportedColumnType {
        /// The column name.
        name: String,
        /// The Arrow data type found.
        data_type: String,
    },
    /// A literal's type does not match the column's type.
    #[error("--filter: cannot compare {kind} column {name:?} to {literal}")]
    #[non_exhaustive]
    TypeMismatch {
        /// The column name.
        name: String,
        /// The column kind ("numeric" / "string" / "boolean").
        kind: &'static str,
        /// Description of the offending literal.
        literal: String,
    },
    /// An ordering comparison (`<`, `<=`, `>`, `>=`) on a boolean column.
    #[error("--filter: ordering comparison on boolean column {name:?} is not supported")]
    #[non_exhaustive]
    BooleanOrdering {
        /// The column name.
        name: String,
    },
    /// A string literal compared against a timestamp column failed to parse
    /// as a datetime.
    #[error(
        "--filter: cannot parse {literal:?} as a datetime for timestamp column {name:?} \
         (accepted: '2025-01-01', '2025-01-01 12:30:00', RFC 3339): {msg}"
    )]
    #[non_exhaustive]
    TimestampLiteral {
        /// The column name.
        name: String,
        /// The offending literal source text.
        literal: String,
        /// The underlying parse error.
        msg: String,
    },
}

/// A comparison operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    /// `=` / `==`
    Eq,
    /// `!=` / `<>`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
}

/// A literal value in a filter expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    /// A numeric literal (all numerics are `f64`).
    Number(f64),
    /// A single-quoted string literal.
    String(String),
    /// `TRUE` / `FALSE`.
    Bool(bool),
    /// A datetime literal as epoch nanoseconds (UTC). Never produced by the
    /// parser: binding coerces a string literal compared against a timestamp
    /// column into this form (`'2025-01-01'`, `'2025-01-01 12:30:00'`,
    /// RFC 3339 with offset, ...). Timezone-less literals are read as UTC.
    Timestamp(i64),
}

impl Literal {
    fn describe(&self) -> String {
        match self {
            Literal::Number(v) => format!("number {v}"),
            Literal::String(s) => format!("string {s:?}"),
            Literal::Bool(b) => format!("boolean {b}"),
            Literal::Timestamp(ns) => format!("timestamp {ns}ns"),
        }
    }
}

/// A parsed (unbound) filter expression AST.
#[derive(Debug, Clone, PartialEq)]
pub enum FilterExpr {
    /// `column op literal`
    Compare {
        /// Left-hand column name.
        column: String,
        /// Comparison operator.
        op: CmpOp,
        /// Right-hand literal.
        value: Literal,
    },
    /// `column [NOT] IN (l1, l2, ...)`
    In {
        /// Column name.
        column: String,
        /// The literal list (non-empty).
        values: Vec<Literal>,
        /// `NOT IN` when true.
        negated: bool,
    },
    /// `column IS [NOT] NULL`
    IsNull {
        /// Column name.
        column: String,
        /// `IS NOT NULL` when true.
        negated: bool,
    },
    /// `column [NOT] LIKE|ILIKE 'pattern'`
    Like {
        /// Column name.
        column: String,
        /// The pattern, `%` and `_` wildcards, `\\` escape.
        pattern: String,
        /// `NOT LIKE` / `NOT ILIKE` when true.
        negated: bool,
        /// `ILIKE` when true.
        case_insensitive: bool,
    },
    /// `NOT expr`
    Not(Box<FilterExpr>),
    /// `a AND b`
    And(Box<FilterExpr>, Box<FilterExpr>),
    /// `a OR b`
    Or(Box<FilterExpr>, Box<FilterExpr>),
}

impl FilterExpr {
    /// Every column name the expression references, in first-seen order,
    /// deduplicated. Names as written (before any reserved-column rename).
    pub fn column_names(&self) -> Vec<String> {
        fn walk(e: &FilterExpr, out: &mut Vec<String>) {
            let mut push = |c: &String| {
                if !out.contains(c) {
                    out.push(c.clone());
                }
            };
            match e {
                FilterExpr::Compare { column, .. }
                | FilterExpr::In { column, .. }
                | FilterExpr::IsNull { column, .. }
                | FilterExpr::Like { column, .. } => push(column),
                FilterExpr::Not(inner) => walk(inner, out),
                FilterExpr::And(a, b) | FilterExpr::Or(a, b) => {
                    walk(a, out);
                    walk(b, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(self, &mut out);
        out
    }
}

/// Parse a filter expression source string into a [`FilterExpr`].
///
/// # Errors
///
/// Returns a [`FilterError`] if `src` does not tokenize or parse, including an
/// expression nested too deeply.
pub fn parse_filter(src: &str) -> Result<FilterExpr, FilterError> {
    let tokens = tokenize(src)?;
    let mut p = Parser {
        tokens,
        pos: 0,
        depth: 0,
    };
    let expr = p.parse_or()?;
    if p.pos != p.tokens.len() {
        return Err(FilterError::Parse(format!(
            "unexpected trailing input at {:?}",
            p.peek_desc()
        )));
    }
    Ok(expr)
}

// ---------------------------------------------------------------------------
// Tokenizer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Number(f64),
    Str(String),
    LParen,
    RParen,
    Comma,
    Op(CmpOp),
    And,
    Or,
    Not,
    In,
    Is,
    Like,
    ILike,
    Null,
    True,
    False,
}

fn tokenize(src: &str) -> Result<Vec<Token>, FilterError> {
    let mut out = Vec::new();
    let b = src.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i] as char;
        match c {
            ' ' | '\t' | '\r' | '\n' => i += 1,
            '(' => {
                out.push(Token::LParen);
                i += 1;
            }
            ')' => {
                out.push(Token::RParen);
                i += 1;
            }
            ',' => {
                out.push(Token::Comma);
                i += 1;
            }
            '=' => {
                i += if b.get(i + 1) == Some(&b'=') { 2 } else { 1 };
                out.push(Token::Op(CmpOp::Eq));
            }
            '!' => {
                if b.get(i + 1) == Some(&b'=') {
                    out.push(Token::Op(CmpOp::Ne));
                    i += 2;
                } else {
                    return Err(FilterError::Parse(
                        "'!' must be followed by '=' (use NOT for negation)".into(),
                    ));
                }
            }
            '<' => match b.get(i + 1) {
                Some(&b'=') => {
                    out.push(Token::Op(CmpOp::Le));
                    i += 2;
                }
                Some(&b'>') => {
                    out.push(Token::Op(CmpOp::Ne));
                    i += 2;
                }
                _ => {
                    out.push(Token::Op(CmpOp::Lt));
                    i += 1;
                }
            },
            '>' => {
                if b.get(i + 1) == Some(&b'=') {
                    out.push(Token::Op(CmpOp::Ge));
                    i += 2;
                } else {
                    out.push(Token::Op(CmpOp::Gt));
                    i += 1;
                }
            }
            '\'' => {
                // Single-quoted string; '' escapes an embedded quote.
                let mut s = String::new();
                i += 1;
                loop {
                    match b.get(i) {
                        None => {
                            return Err(FilterError::Parse("unterminated string literal".into()))
                        }
                        Some(&b'\'') => {
                            if b.get(i + 1) == Some(&b'\'') {
                                s.push('\'');
                                i += 2;
                            } else {
                                i += 1;
                                break;
                            }
                        }
                        Some(_) => {
                            // Advance by whole UTF-8 chars.
                            let ch = src[i..].chars().next().expect("in-bounds char");
                            s.push(ch);
                            i += ch.len_utf8();
                        }
                    }
                }
                out.push(Token::Str(s));
            }
            '"' => {
                // Double-quoted identifier; "" escapes an embedded quote.
                let mut s = String::new();
                i += 1;
                loop {
                    match b.get(i) {
                        None => {
                            return Err(FilterError::Parse("unterminated quoted identifier".into()))
                        }
                        Some(&b'"') => {
                            if b.get(i + 1) == Some(&b'"') {
                                s.push('"');
                                i += 2;
                            } else {
                                i += 1;
                                break;
                            }
                        }
                        Some(_) => {
                            let ch = src[i..].chars().next().expect("in-bounds char");
                            s.push(ch);
                            i += ch.len_utf8();
                        }
                    }
                }
                out.push(Token::Ident(s));
            }
            '-' | '+' | '0'..='9' | '.' => {
                let start = i;
                i += 1; // sign or first digit
                while i < b.len() && matches!(b[i] as char, '0'..='9' | '.' | 'e' | 'E') {
                    // Exponent sign: 1e-3
                    if matches!(b[i] as char, 'e' | 'E')
                        && matches!(b.get(i + 1), Some(&b'-' | &b'+'))
                    {
                        i += 1;
                    }
                    i += 1;
                }
                let text = &src[start..i];
                let v: f64 = text
                    .parse()
                    .map_err(|_| FilterError::Parse(format!("invalid number literal {text:?}")))?;
                out.push(Token::Number(v));
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = i;
                while i < b.len() && ((b[i] as char).is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                let word = &src[start..i];
                out.push(match word.to_ascii_uppercase().as_str() {
                    "AND" => Token::And,
                    "OR" => Token::Or,
                    "NOT" => Token::Not,
                    "IN" => Token::In,
                    "IS" => Token::Is,
                    "LIKE" => Token::Like,
                    "ILIKE" => Token::ILike,
                    "NULL" => Token::Null,
                    "TRUE" => Token::True,
                    "FALSE" => Token::False,
                    _ => Token::Ident(word.to_string()),
                });
            }
            other => {
                return Err(FilterError::Parse(format!(
                    "unexpected character {other:?}"
                )))
            }
        }
    }
    if out.is_empty() {
        return Err(FilterError::Parse("empty expression".into()));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

/// Deepest expression tree `parse_filter` builds: every `(`, `NOT`, `AND`
/// and `OR` counts one level.
///
/// The parser is recursive descent, and the tree it builds is walked
/// recursively by `Drop`, `column_names` and `eval_expr`, one stack frame per
/// level; the source is user input. The `filter_expr` fuzz target (#424)
/// overflowed the stack with a few hundred thousand `(`, and review found
/// the same with `a = 1 OR a = 1 OR ...`, since a chain becomes a left-deep
/// tree one level per operator. Hand-written filters stay a handful deep
/// either way; 100 leaves that a long way behind while keeping the stack
/// bounded on every platform's default thread size.
const MAX_NESTING_DEPTH: usize = 100;

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    /// Depth of the tree under construction, checked against
    /// [`MAX_NESTING_DEPTH`].
    depth: usize,
}

impl Parser {
    /// Enter one nesting level, or fail once past [`MAX_NESTING_DEPTH`].
    fn descend(&mut self) -> Result<(), FilterError> {
        if self.depth >= MAX_NESTING_DEPTH {
            return Err(FilterError::Parse(format!(
                "expression nests deeper than {MAX_NESTING_DEPTH} levels of '(' / NOT / AND / OR"
            )));
        }
        self.depth += 1;
        Ok(())
    }

    fn ascend(&mut self) {
        self.depth -= 1;
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_desc(&self) -> String {
        match self.peek() {
            Some(t) => format!("{t:?}"),
            None => "end of input".to_string(),
        }
    }

    fn eat(&mut self, t: &Token) -> bool {
        if self.peek() == Some(t) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, t: Token, what: &str) -> Result<(), FilterError> {
        if self.eat(&t) {
            Ok(())
        } else {
            Err(FilterError::Parse(format!(
                "expected {what}, found {}",
                self.peek_desc()
            )))
        }
    }

    fn parse_or(&mut self) -> Result<FilterExpr, FilterError> {
        self.parse_chain(Token::Or, Self::parse_and, FilterExpr::Or)
    }

    fn parse_and(&mut self) -> Result<FilterExpr, FilterError> {
        self.parse_chain(Token::And, Self::parse_unary, FilterExpr::And)
    }

    fn parse_chain(
        &mut self,
        operator: Token,
        next: fn(&mut Self) -> Result<FilterExpr, FilterError>,
        combine: fn(Box<FilterExpr>, Box<FilterExpr>) -> FilterExpr,
    ) -> Result<FilterExpr, FilterError> {
        let mut left = next(self)?;
        // Each operator spends one level of the left-deep tree's nesting
        // budget. Return those levels only after the complete chain.
        let mut levels = 0;
        while self.eat(&operator) {
            self.descend()?;
            levels += 1;
            left = combine(Box::new(left), Box::new(next(self)?));
        }
        self.depth -= levels;
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<FilterExpr, FilterError> {
        if self.eat(&Token::Not) {
            self.descend()?;
            let inner = self.parse_unary()?;
            self.ascend();
            return Ok(FilterExpr::Not(Box::new(inner)));
        }
        if self.eat(&Token::LParen) {
            self.descend()?;
            let e = self.parse_or()?;
            self.ascend();
            self.expect(Token::RParen, "')'")?;
            return Ok(e);
        }
        self.parse_predicate()
    }

    fn parse_predicate(&mut self) -> Result<FilterExpr, FilterError> {
        let column = match self.peek().cloned() {
            Some(Token::Ident(name)) => {
                self.pos += 1;
                name
            }
            _ => {
                return Err(FilterError::Parse(format!(
                    "expected a column name, found {}",
                    self.peek_desc()
                )))
            }
        };
        match self.peek().cloned() {
            Some(Token::Op(op)) => {
                self.pos += 1;
                let value = self.parse_literal()?;
                Ok(FilterExpr::Compare { column, op, value })
            }
            Some(Token::In) => {
                self.pos += 1;
                self.parse_in_list(column, false)
            }
            Some(Token::Like | Token::ILike) => self.parse_like(column, false),
            Some(Token::Not) => {
                self.pos += 1;
                if matches!(self.peek(), Some(Token::Like | Token::ILike)) {
                    return self.parse_like(column, true);
                }
                self.expect(Token::In, "IN, LIKE or ILIKE after NOT")?;
                self.parse_in_list(column, true)
            }
            Some(Token::Is) => {
                self.pos += 1;
                let negated = self.eat(&Token::Not);
                self.expect(Token::Null, "NULL after IS")?;
                Ok(FilterExpr::IsNull { column, negated })
            }
            _ => Err(FilterError::Parse(format!(
                "expected a comparison operator, IN, IS, LIKE or ILIKE after column \
                 {column:?}, found {}",
                self.peek_desc()
            ))),
        }
    }

    fn parse_in_list(&mut self, column: String, negated: bool) -> Result<FilterExpr, FilterError> {
        self.expect(Token::LParen, "'(' after IN")?;
        let mut values = vec![self.parse_literal()?];
        while self.eat(&Token::Comma) {
            values.push(self.parse_literal()?);
        }
        self.expect(Token::RParen, "')' closing the IN list")?;
        Ok(FilterExpr::In {
            column,
            values,
            negated,
        })
    }

    /// `LIKE|ILIKE 'pattern'`, the keyword at the cursor.
    fn parse_like(&mut self, column: String, negated: bool) -> Result<FilterExpr, FilterError> {
        let case_insensitive = self.peek() == Some(&Token::ILike);
        self.pos += 1;
        let Some(Token::Str(pattern)) = self.peek().cloned() else {
            return Err(FilterError::Parse(format!(
                "expected a 'string' pattern after LIKE / ILIKE, found {}",
                self.peek_desc()
            )));
        };
        self.pos += 1;
        Ok(FilterExpr::Like {
            column,
            pattern,
            negated,
            case_insensitive,
        })
    }

    fn parse_literal(&mut self) -> Result<Literal, FilterError> {
        match self.peek().cloned() {
            Some(Token::Number(v)) => {
                self.pos += 1;
                Ok(Literal::Number(v))
            }
            Some(Token::Str(s)) => {
                self.pos += 1;
                Ok(Literal::String(s))
            }
            Some(Token::True) => {
                self.pos += 1;
                Ok(Literal::Bool(true))
            }
            Some(Token::False) => {
                self.pos += 1;
                Ok(Literal::Bool(false))
            }
            Some(Token::Null) => Err(FilterError::Parse(
                "NULL is not a comparable value; use IS NULL / IS NOT NULL".into(),
            )),
            _ => Err(FilterError::Parse(format!(
                "expected a literal (number, 'string', TRUE, FALSE), found {}",
                self.peek_desc()
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// Binding
// ---------------------------------------------------------------------------

/// The evaluation type class of a filter column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColKind {
    Num,
    Str,
    Bool,
    /// Timestamp column of the given Arrow unit. Timezone metadata is
    /// irrelevant to filtering: Arrow timestamps store an epoch instant, and
    /// datetime literals are read as UTC.
    Ts(TimeUnit),
}

impl ColKind {
    fn name(self) -> &'static str {
        match self {
            ColKind::Num => "numeric",
            ColKind::Str => "string",
            ColKind::Bool => "boolean",
            ColKind::Ts(_) => "timestamp",
        }
    }
}

fn column_kind(dt: &DataType) -> Option<ColKind> {
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64
        | DataType::Float32
        | DataType::Float64 => Some(ColKind::Num),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => Some(ColKind::Str),
        DataType::Boolean => Some(ColKind::Bool),
        DataType::Timestamp(unit, _) => Some(ColKind::Ts(*unit)),
        DataType::Dictionary(_, inner) => match inner.as_ref() {
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => Some(ColKind::Str),
            _ => None,
        },
        _ => None,
    }
}

/// Nanoseconds per unit tick, for widening a unit value into epoch nanos.
/// Comparisons happen in `i128` so the widening can never overflow.
fn ts_factor(unit: TimeUnit) -> i128 {
    match unit {
        TimeUnit::Second => 1_000_000_000,
        TimeUnit::Millisecond => 1_000_000,
        TimeUnit::Microsecond => 1_000,
        TimeUnit::Nanosecond => 1,
    }
}

/// One bound column reference: index into the (possibly reserved-renamed)
/// input schema for evaluation, plus the ORIGINAL parquet column name for
/// statistics pushdown (the file's footer always carries pre-rename names).
#[derive(Debug, Clone)]
struct BoundCol {
    idx: usize,
    parquet_name: String,
    kind: ColKind,
}

#[derive(Debug, Clone)]
enum BoundExpr {
    Compare {
        col: BoundCol,
        op: CmpOp,
        value: Literal,
    },
    In {
        col: BoundCol,
        values: Vec<Literal>,
        negated: bool,
    },
    IsNull {
        col: BoundCol,
        negated: bool,
    },
    Like {
        col: BoundCol,
        pattern: String,
        negated: bool,
        case_insensitive: bool,
    },
    Not(Box<BoundExpr>),
    And(Box<BoundExpr>, Box<BoundExpr>),
    Or(Box<BoundExpr>, Box<BoundExpr>),
}

/// A filter expression bound to an input schema.
///
/// Column names are resolved to indices and literal types checked against
/// column types. Ready for per-batch
/// evaluation ([`Self::eval_mask`]) and row-group statistics pushdown
/// ([`Self::select_row_groups`]).
#[derive(Debug, Clone)]
pub struct BoundFilter {
    expr: BoundExpr,
    /// Referenced schema column indices, sorted + deduplicated.
    columns: Vec<usize>,
}

impl BoundFilter {
    /// Bind `expr` against `schema`. `renames` is the reserved-column rename
    /// list from `resolve_reserved_column_collisions` (#288), as `(old, new)`
    /// pairs: a filter column matching an OLD (input-file) name resolves to
    /// the renamed schema column, while pushdown keeps addressing the parquet
    /// footer by the old name.
    ///
    /// # Errors
    ///
    /// Returns a [`FilterError`] if `expr` names a column `schema` does not
    /// have or one of an unsupported type, compares a column with a literal of
    /// an incompatible type, or orders a boolean column.
    pub fn bind(
        expr: &FilterExpr,
        schema: &Schema,
        renames: &[(String, String)],
    ) -> Result<Self, FilterError> {
        let mut columns = Vec::new();
        let bound = bind_expr(expr, schema, renames, &mut columns)?;
        columns.sort_unstable();
        columns.dedup();
        Ok(BoundFilter {
            expr: bound,
            columns,
        })
    }

    /// Schema column indices the filter reads (for pass-1 projection).
    pub fn columns(&self) -> &[usize] {
        &self.columns
    }

    /// Evaluate the filter over `batch`, producing one tri-state result per
    /// row (`Some(true)` keep / `Some(false)` drop / `None` unknown — dropped
    /// at the top level per SQL semantics). `proj` maps a schema column index
    /// to the batch's column index (identity when the batch carries the full
    /// schema; the pass-1 projection mapping otherwise).
    pub fn eval_mask(
        &self,
        batch: &RecordBatch,
        proj: &dyn Fn(usize) -> usize,
    ) -> Vec<Option<bool>> {
        eval_expr(&self.expr, batch, proj).iter().collect()
    }

    /// Row groups of `metadata` the filter could match, by column chunk
    /// statistics — the pruning complement is proven row-group-free of
    /// matches. Conservative: missing statistics keep the row group.
    pub fn select_row_groups(&self, metadata: &ParquetMetaData) -> Vec<usize> {
        // Map top-level primitive parquet column name → leaf chunk index.
        let mut chunk_idx: HashMap<&str, usize> = HashMap::new();
        for (i, col) in metadata
            .file_metadata()
            .schema_descr()
            .columns()
            .iter()
            .enumerate()
        {
            let parts = col.path().parts();
            if parts.len() == 1 {
                chunk_idx.insert(parts[0].as_str(), i);
            }
        }
        (0..metadata.num_row_groups())
            .filter(|&i| rg_can_match(&self.expr, metadata.row_group(i), &chunk_idx))
            .collect()
    }
}

/// The schema index a filter column name binds to: an exact match first,
/// then a unique case-insensitive fallback. `None` when nothing matches or
/// the fallback is ambiguous. Shared with the property selection's knob
/// check (#401) so the two can never disagree on which column `--filter`
/// reads.
pub(crate) fn resolve_column(schema: &Schema, name: &str) -> Option<usize> {
    // Of an overview read as data, never a column its format added (#840).
    let data = || {
        let fields = schema.fields().iter().enumerate();
        fields.filter(|(_, f)| !super::levels::is_own_column(f))
    };
    let exact = data().find(|(_, f)| f.name() == name).map(|(i, _)| i);
    exact.or_else(|| {
        let mut found = None;
        for (i, f) in data() {
            if f.name().eq_ignore_ascii_case(name) {
                if found.is_some() {
                    return None; // ambiguous
                }
                found = Some(i);
            }
        }
        found
    })
}

/// The columns [`resolve_column`] finds, for a message.
pub(crate) fn data_column_names(schema: &Schema) -> String {
    (schema.fields().iter())
        .filter(|f| !super::levels::is_own_column(f))
        .map(|f| crate::resolved_schema::data_name(schema, f.name()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn bind_expr(
    expr: &FilterExpr,
    schema: &Schema,
    renames: &[(String, String)],
    columns: &mut Vec<usize>,
) -> Result<BoundExpr, FilterError> {
    use crate::resolved_schema::{data_name, file_name};
    let bind_col = |name: &str, columns: &mut Vec<usize>| -> Result<BoundCol, FilterError> {
        // The name the file has for it, if an earlier convert moved it (#840).
        let moved = file_name(schema, name);
        let name = moved.as_deref().unwrap_or(name);
        // A filter naming a reserved-renamed input column (#288) follows the
        // rename for schema resolution; pushdown keeps the file-side name.
        let (schema_name, parquet_name) = match super::convert::rename_of(renames, name) {
            Some((old, new)) => (new.clone(), old.clone()),
            None => (name.to_string(), name.to_string()),
        };
        let Some(idx) = resolve_column(schema, &schema_name) else {
            let available = data_column_names(schema);
            return Err(FilterError::UnknownColumn {
                name: name.to_string(),
                available,
            });
        };
        let dt = schema.field(idx).data_type();
        let Some(kind) = column_kind(dt) else {
            return Err(FilterError::UnsupportedColumnType {
                name: data_name(schema, name),
                data_type: format!("{dt}"),
            });
        };
        columns.push(idx);
        Ok(BoundCol {
            idx,
            parquet_name,
            kind,
        })
    };

    // Type-check a literal against its column, coercing datetime strings
    // compared to timestamp columns into `Literal::Timestamp` epoch nanos
    // (so a malformed date errors here, at bind time, not per batch).
    let coerce_literal = |col: &BoundCol, lit: &Literal| -> Result<Literal, FilterError> {
        match (col.kind, lit) {
            (ColKind::Num, Literal::Number(_))
            | (ColKind::Str, Literal::String(_))
            | (ColKind::Bool, Literal::Bool(_)) => Ok(lit.clone()),
            (ColKind::Ts(_), Literal::String(s)) => {
                match arrow_cast::parse::string_to_timestamp_nanos(s) {
                    Ok(ns) => Ok(Literal::Timestamp(ns)),
                    Err(e) => Err(FilterError::TimestampLiteral {
                        name: data_name(schema, &col.parquet_name),
                        literal: s.clone(),
                        msg: e.to_string(),
                    }),
                }
            }
            _ => Err(FilterError::TypeMismatch {
                name: data_name(schema, &col.parquet_name),
                kind: col.kind.name(),
                literal: lit.describe(),
            }),
        }
    };

    match expr {
        FilterExpr::Compare { column, op, value } => {
            let col = bind_col(column, columns)?;
            let value = coerce_literal(&col, value)?;
            if col.kind == ColKind::Bool && !matches!(op, CmpOp::Eq | CmpOp::Ne) {
                return Err(FilterError::BooleanOrdering {
                    name: data_name(schema, &col.parquet_name),
                });
            }
            Ok(BoundExpr::Compare {
                col,
                op: *op,
                value,
            })
        }
        FilterExpr::In {
            column,
            values,
            negated,
        } => {
            let col = bind_col(column, columns)?;
            let values = values
                .iter()
                .map(|v| coerce_literal(&col, v))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(BoundExpr::In {
                col,
                values,
                negated: *negated,
            })
        }
        FilterExpr::IsNull { column, negated } => {
            let col = bind_col(column, columns)?;
            Ok(BoundExpr::IsNull {
                col,
                negated: *negated,
            })
        }
        FilterExpr::Like {
            column,
            pattern,
            negated,
            case_insensitive,
        } => {
            let col = bind_col(column, columns)?;
            let lit = Literal::String(pattern.clone());
            if col.kind != ColKind::Str {
                return Err(FilterError::TypeMismatch {
                    name: data_name(schema, &col.parquet_name),
                    kind: col.kind.name(),
                    literal: lit.describe(),
                });
            }
            // arrow-string compiles the pattern per batch; compile it once
            // here so a bad one fails at bind time, not as all-UNKNOWN rows.
            let probe = StringArray::from(Vec::<&str>::new());
            like_kernel(
                *negated,
                *case_insensitive,
                &probe,
                &StringArray::new_scalar(pattern),
            )
            .map_err(|e| FilterError::Parse(format!("LIKE pattern {pattern:?}: {e}")))?;
            Ok(BoundExpr::Like {
                col,
                pattern: pattern.clone(),
                negated: *negated,
                case_insensitive: *case_insensitive,
            })
        }
        FilterExpr::Not(inner) => Ok(BoundExpr::Not(Box::new(bind_expr(
            inner, schema, renames, columns,
        )?))),
        FilterExpr::And(a, b) => Ok(BoundExpr::And(
            Box::new(bind_expr(a, schema, renames, columns)?),
            Box::new(bind_expr(b, schema, renames, columns)?),
        )),
        FilterExpr::Or(a, b) => Ok(BoundExpr::Or(
            Box::new(bind_expr(a, schema, renames, columns)?),
            Box::new(bind_expr(b, schema, renames, columns)?),
        )),
    }
}

// ---------------------------------------------------------------------------
// Evaluation (per-batch, three-valued)
// ---------------------------------------------------------------------------
//
// Comparisons run on arrow-ord's kernels and the Kleene connectives on
// arrow-arith's, so a batch is evaluated column-at-a-time. Two shims keep
// the SQL reading the kernels' total order would change: a numeric column
// is read as `extract_numeric_values` reads it (NaN → null, UNKNOWN per #428),
// and signed zeros are folded to +0.0 on both sides (`-0.0 = 0` holds, as
// in IEEE and every SQL engine, where arrow-ord orders -0.0 below 0.0).

/// The kernel result, or all-UNKNOWN if the kernel rejects the operand
/// types (unreachable after bind-time type checking).
fn kernel(
    op: CmpOp,
    lhs: &dyn arrow_array::Datum,
    rhs: &dyn arrow_array::Datum,
    len: usize,
) -> BooleanArray {
    let result = match op {
        CmpOp::Eq => cmp::eq(lhs, rhs),
        CmpOp::Ne => cmp::neq(lhs, rhs),
        CmpOp::Lt => cmp::lt(lhs, rhs),
        CmpOp::Le => cmp::lt_eq(lhs, rhs),
        CmpOp::Gt => cmp::gt(lhs, rhs),
        CmpOp::Ge => cmp::gt_eq(lhs, rhs),
    };
    result.unwrap_or_else(|_| BooleanArray::new_null(len))
}

/// A numeric column as f64 for comparison, read as `extract_numeric_values`
/// reads it (each value `as f64`; NaN is null, UNKNOWN per #428), with
/// -0.0 folded to +0.0. Cast and masked column-at-a-time.
fn num_operand(col: &dyn Array) -> Float64Array {
    let Ok(cast) = arrow_cast::cast(col, &DataType::Float64) else {
        // Bind-time type checking admits only castable numeric columns.
        return Float64Array::new_null(col.len());
    };
    let a = cast.as_primitive::<Float64Type>();
    if !matches!(col.data_type(), DataType::Float32 | DataType::Float64) {
        // An integer never casts to NaN or -0.0.
        return a.clone();
    }
    let values: ScalarBuffer<f64> = a.values().iter().map(|v| v + 0.0).collect();
    let not_nan = NullBuffer::new(BooleanBuffer::collect_bool(a.len(), |i| {
        !a.value(i).is_nan()
    }));
    Float64Array::new(values, NullBuffer::union(a.nulls(), Some(&not_nan)))
}

fn num_scalar(lit: f64) -> Scalar<Float64Array> {
    Float64Array::new_scalar(lit + 0.0)
}

/// A string literal typed to match `col` (or its dictionary's values), so
/// the kernel compares Utf8 / `LargeUtf8` / `Utf8View` / dictionary columns
/// in place. `None` for a non-string column.
fn str_scalar(col: &dyn Array, lit: &str) -> Option<Scalar<ArrayRef>> {
    let value_type = match col.data_type() {
        DataType::Dictionary(_, values) => values.as_ref(),
        other => other,
    };
    let array: ArrayRef = match value_type {
        DataType::Utf8 => Arc::new(StringArray::from(vec![lit])),
        DataType::LargeUtf8 => Arc::new(LargeStringArray::from(vec![lit])),
        DataType::Utf8View => Arc::new(StringViewArray::from(vec![lit])),
        _ => return None,
    };
    Some(Scalar::new(array))
}

/// Per-row raw `i64` values of a timestamp column (any unit), `None` for
/// nulls or a non-timestamp array (unreachable after bind-time checking).
fn ts_values(col: &dyn Array) -> Vec<Option<i64>> {
    use arrow_array::types::{
        TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType,
        TimestampSecondType,
    };
    let n = col.len();
    fn read<T: arrow_array::ArrowPrimitiveType<Native = i64>>(
        col: &dyn Array,
        n: usize,
    ) -> Vec<Option<i64>> {
        let a = col.as_primitive::<T>();
        (0..n)
            .map(|i| (!a.is_null(i)).then(|| a.value(i)))
            .collect()
    }
    match col.data_type() {
        DataType::Timestamp(TimeUnit::Second, _) => read::<TimestampSecondType>(col, n),
        DataType::Timestamp(TimeUnit::Millisecond, _) => read::<TimestampMillisecondType>(col, n),
        DataType::Timestamp(TimeUnit::Microsecond, _) => read::<TimestampMicrosecondType>(col, n),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => read::<TimestampNanosecondType>(col, n),
        _ => vec![None; n],
    }
}

/// Timestamps compare in `i128` epoch nanoseconds, so a literal is never
/// rounded into the column's unit.
fn ts_cmp(col: &dyn Array, unit: TimeUnit, pred: impl Fn(i128) -> bool) -> BooleanArray {
    let f = ts_factor(unit);
    ts_values(col)
        .into_iter()
        .map(|v| v.map(|v| pred(i128::from(v) * f)))
        .collect()
}

fn like_kernel(
    negated: bool,
    case_insensitive: bool,
    lhs: &dyn arrow_array::Datum,
    rhs: &dyn arrow_array::Datum,
) -> Result<BooleanArray, arrow_schema::ArrowError> {
    use arrow_string::like::{ilike, like, nilike, nlike};
    match (negated, case_insensitive) {
        (false, false) => like(lhs, rhs),
        (false, true) => ilike(lhs, rhs),
        (true, false) => nlike(lhs, rhs),
        (true, true) => nilike(lhs, rhs),
    }
}

fn ord_holds(ord: std::cmp::Ordering, op: CmpOp) -> bool {
    use std::cmp::Ordering::{Equal, Greater, Less};
    match op {
        CmpOp::Eq => ord == Equal,
        CmpOp::Ne => ord != Equal,
        CmpOp::Lt => ord == Less,
        CmpOp::Le => ord != Greater,
        CmpOp::Gt => ord == Greater,
        CmpOp::Ge => ord != Less,
    }
}

/// OR of `eq(lhs, lit)` over `lits`, starting from FALSE on every present
/// row (and UNKNOWN on every null one) so an empty list is FALSE, as
/// `x IN ()` would be.
fn any_eq<S: arrow_array::Datum>(lhs: &dyn Array, lits: impl Iterator<Item = S>) -> BooleanArray {
    let len = lhs.len();
    let start = BooleanArray::new(BooleanBuffer::new_unset(len), lhs.logical_nulls());
    lits.fold(start, |acc, lit| {
        let hit = kernel(CmpOp::Eq, &lhs, &lit, len);
        or_kleene(&acc, &hit).expect("equal lengths")
    })
}

fn eval_expr(expr: &BoundExpr, batch: &RecordBatch, proj: &dyn Fn(usize) -> usize) -> BooleanArray {
    let rows = batch.num_rows();
    match expr {
        BoundExpr::Compare { col, op, value } => {
            let arr = batch.column(proj(col.idx));
            match (col.kind, value) {
                (ColKind::Num, Literal::Number(lit)) => {
                    kernel(*op, &num_operand(arr.as_ref()), &num_scalar(*lit), rows)
                }
                (ColKind::Str, Literal::String(lit)) => match str_scalar(arr.as_ref(), lit) {
                    Some(lit) => kernel(*op, arr, &lit, rows),
                    None => BooleanArray::new_null(rows),
                },
                (ColKind::Bool, Literal::Bool(lit)) => {
                    kernel(*op, arr, &BooleanArray::new_scalar(*lit), rows)
                }
                (ColKind::Ts(unit), Literal::Timestamp(lit)) => {
                    let lit = i128::from(*lit);
                    ts_cmp(arr.as_ref(), unit, |v| ord_holds(v.cmp(&lit), *op))
                }
                // Bind-time type checking makes this unreachable.
                _ => BooleanArray::new_null(rows),
            }
        }
        BoundExpr::In {
            col,
            values,
            negated,
        } => {
            let arr = batch.column(proj(col.idx));
            let member = match col.kind {
                ColKind::Num => {
                    let lhs = num_operand(arr.as_ref());
                    any_eq(
                        &lhs,
                        values.iter().filter_map(|l| match l {
                            Literal::Number(v) => Some(num_scalar(*v)),
                            _ => None,
                        }),
                    )
                }
                ColKind::Str => {
                    let lits: Option<Vec<_>> = values
                        .iter()
                        .filter_map(|l| match l {
                            Literal::String(s) => Some(str_scalar(arr.as_ref(), s)),
                            _ => None,
                        })
                        .collect();
                    match lits {
                        Some(lits) => any_eq(arr.as_ref(), lits.into_iter()),
                        None => BooleanArray::new_null(rows),
                    }
                }
                ColKind::Bool => any_eq(
                    arr.as_ref(),
                    values.iter().filter_map(|l| match l {
                        Literal::Bool(b) => Some(BooleanArray::new_scalar(*b)),
                        _ => None,
                    }),
                ),
                ColKind::Ts(unit) => {
                    let lits: Vec<i128> = values
                        .iter()
                        .filter_map(|l| match l {
                            Literal::Timestamp(ns) => Some(i128::from(*ns)),
                            _ => None,
                        })
                        .collect();
                    ts_cmp(arr.as_ref(), unit, |v| lits.contains(&v))
                }
            };
            if *negated {
                not(&member).expect("NOT of a boolean array")
            } else {
                member
            }
        }
        // Reads the array's own validity: a NaN is a present value, and so
        // is a dictionary key pointing at a null value (comparisons still
        // see that one as UNKNOWN).
        BoundExpr::IsNull { col, negated } => {
            let arr = batch.column(proj(col.idx));
            let present = arr
                .nulls()
                .map_or_else(|| BooleanBuffer::new_set(rows), |n| n.inner().clone());
            BooleanArray::new(if *negated { present } else { !&present }, None)
        }
        BoundExpr::Like {
            col,
            pattern,
            negated,
            case_insensitive,
        } => {
            let arr = batch.column(proj(col.idx));
            str_scalar(arr.as_ref(), pattern)
                .and_then(|lit| like_kernel(*negated, *case_insensitive, arr, &lit).ok())
                .unwrap_or_else(|| BooleanArray::new_null(rows))
        }
        // Kleene: NOT UNKNOWN = UNKNOWN.
        BoundExpr::Not(inner) => {
            not(&eval_expr(inner, batch, proj)).expect("NOT of a boolean array")
        }
        BoundExpr::And(a, b) => and_kleene(&eval_expr(a, batch, proj), &eval_expr(b, batch, proj))
            .expect("both sides cover the batch"),
        BoundExpr::Or(a, b) => or_kleene(&eval_expr(a, batch, proj), &eval_expr(b, batch, proj))
            .expect("both sides cover the batch"),
    }
}

// ---------------------------------------------------------------------------
// Row-group statistics pushdown
// ---------------------------------------------------------------------------

/// Widen an `i64` statistic to a conservative `f64` bound: outside the exact
/// range (|v| >= 2^53) rounding-to-nearest could tighten the interval, so the
/// bound is pushed outward by 2 ulp-equivalents before pruning.
fn widen_i64(v: i64, is_min: bool) -> f64 {
    const EXACT: u64 = 1 << 53;
    let f = v as f64;
    if v.unsigned_abs() < EXACT {
        f
    } else if is_min {
        f - 2.0 * f.abs() * f64::EPSILON
    } else {
        f + 2.0 * f.abs() * f64::EPSILON
    }
}

/// `(min, max)` of a numeric column chunk as `f64` bounds, when available.
///
/// A NaN bound reads as *no* bound (#428): every comparison against it is
/// false, so [`range_can_match`] would answer "cannot match" and prune a
/// row group whose other rows do match. arrow-rs leaves NaN out of the
/// statistics it writes, but a file written elsewhere can carry one.
fn num_bounds(stats: &Statistics) -> Option<(f64, f64)> {
    let finite = |(min, max): (f64, f64)| (!min.is_nan() && !max.is_nan()).then_some((min, max));
    let bounds = match stats {
        Statistics::Int32(s) => Some((*s.min_opt()? as f64, *s.max_opt()? as f64)),
        Statistics::Int64(s) => Some((
            widen_i64(*s.min_opt()?, true),
            widen_i64(*s.max_opt()?, false),
        )),
        Statistics::Float(s) => Some((*s.min_opt()? as f64, *s.max_opt()? as f64)),
        Statistics::Double(s) => Some((*s.min_opt()?, *s.max_opt()?)),
        _ => None,
    };
    bounds.and_then(finite)
}

/// `(min, max)` of a string column chunk, when available and valid UTF-8.
/// Writer truncation keeps these valid bounds (a truncated max is adjusted
/// upward), so bound-based pruning stays conservative.
fn str_bounds(stats: &Statistics) -> Option<(&str, &str)> {
    match stats {
        Statistics::ByteArray(s) => Some((
            std::str::from_utf8(s.min_opt()?.data()).ok()?,
            std::str::from_utf8(s.max_opt()?.data()).ok()?,
        )),
        _ => None,
    }
}

fn bool_bounds(stats: &Statistics) -> Option<(bool, bool)> {
    match stats {
        Statistics::Boolean(s) => Some((*s.min_opt()?, *s.max_opt()?)),
        _ => None,
    }
}

/// Could `min <= v <= max` hold for some v satisfying `v op lit`?
fn range_can_match<T: PartialOrd>(min: T, max: T, op: CmpOp, lit: T) -> bool {
    match op {
        CmpOp::Eq => min <= lit && lit <= max,
        CmpOp::Ne => !(min == max && min == lit),
        CmpOp::Lt => min < lit,
        CmpOp::Le => min <= lit,
        CmpOp::Gt => max > lit,
        CmpOp::Ge => max >= lit,
    }
}

/// The literal text a LIKE pattern's matches all start with: everything
/// before the first unescaped `%` or `_`, unescaped the way arrow-string
/// reads it (`\\x` is `x`; a trailing `\\` is itself).
fn like_prefix(pattern: &str) -> String {
    let mut out = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '%' | '_' => break,
            '\\' => out.push(chars.next().unwrap_or('\\')),
            c => out.push(c),
        }
    }
    out
}

/// Could some string in `[min, max]` start with `prefix`? The strings with
/// a prefix are one contiguous byte-order run beginning at `prefix`, so no
/// upper-bound string (and no multibyte successor) is needed: a `min` above
/// `prefix` that does not start with it sorts above the whole run.
fn prefix_can_match(min: &str, max: &str, prefix: &str) -> bool {
    max >= prefix && (min <= prefix || min.starts_with(prefix))
}

/// Whether the row group could contain a row matching `expr`, judged by
/// column chunk statistics alone. `true` = must read; `false` = provably no
/// match (prune). Conservative in every uncertain case.
fn rg_can_match(expr: &BoundExpr, rg: &RowGroupMetaData, chunk_idx: &HashMap<&str, usize>) -> bool {
    // Statistics for a bound column's chunk, if locatable.
    let stats_for = |col: &BoundCol| -> Option<&Statistics> {
        let i = *chunk_idx.get(col.parquet_name.as_str())?;
        rg.column(i).statistics()
    };
    // A comparison / IN only matches non-null values: an all-null chunk can
    // never satisfy one.
    let all_null = |col: &BoundCol| -> bool {
        stats_for(col)
            .and_then(|s| s.null_count_opt())
            .is_some_and(|nc| nc == rg.num_rows() as u64)
    };
    let value_can_match = |col: &BoundCol, op: CmpOp, lit: &Literal| -> bool {
        let Some(stats) = stats_for(col) else {
            return true;
        };
        match lit {
            Literal::Number(l) => match num_bounds(stats) {
                Some((min, max)) => range_can_match(min, max, op, *l),
                None => true,
            },
            Literal::String(l) => match str_bounds(stats) {
                Some((min, max)) => range_can_match(min, max, op, l.as_str()),
                None => true,
            },
            Literal::Bool(l) => match bool_bounds(stats) {
                Some((min, max)) => range_can_match(&min, &max, op, l),
                None => true,
            },
            // Timestamp stats are physical Int64 in the column's own unit
            // (INT96 legacy chunks expose no stats and stay conservative);
            // widen both sides to i128 epoch nanos for an exact comparison.
            Literal::Timestamp(l) => match (col.kind, stats) {
                (ColKind::Ts(unit), Statistics::Int64(s)) => match (s.min_opt(), s.max_opt()) {
                    (Some(min), Some(max)) => {
                        let f = ts_factor(unit);
                        range_can_match(&(*min as i128 * f), &(*max as i128 * f), op, &(*l as i128))
                    }
                    _ => true,
                },
                _ => true,
            },
        }
    };

    match expr {
        BoundExpr::Compare { col, op, value } => !all_null(col) && value_can_match(col, *op, value),
        // Only a case-sensitive LIKE has a byte-order prefix range; ILIKE and
        // NOT LIKE prune just the all-null chunk.
        BoundExpr::Like {
            col,
            pattern,
            negated,
            case_insensitive,
        } => {
            if all_null(col) {
                return false;
            }
            if *negated || *case_insensitive {
                return true;
            }
            match stats_for(col).and_then(str_bounds) {
                Some((min, max)) => prefix_can_match(min, max, &like_prefix(pattern)),
                None => true,
            }
        }
        BoundExpr::In {
            col,
            values,
            negated,
        } => {
            if all_null(col) {
                return false;
            }
            if *negated {
                // NOT IN can only be pruned when the chunk is constant AND
                // that constant is in the list.
                !values.iter().all(|v| {
                    // v constant-excludes the chunk iff Ne can't match.
                    !value_can_match(col, CmpOp::Ne, v)
                })
            } else {
                values.iter().any(|v| value_can_match(col, CmpOp::Eq, v))
            }
        }
        BoundExpr::IsNull { col, negated } => {
            let Some(stats) = stats_for(col) else {
                return true;
            };
            let Some(nc) = stats.null_count_opt() else {
                return true;
            };
            if *negated {
                // IS NOT NULL: prune only an all-null chunk.
                nc < rg.num_rows() as u64
            } else {
                // IS NULL: prune a null-free chunk.
                nc > 0
            }
        }
        // `NOT (subtree)` cannot be inverted from a can-match bound
        // conservatively — keep the row group; per-row eval decides.
        BoundExpr::Not(_) => true,
        BoundExpr::And(a, b) => rg_can_match(a, rg, chunk_idx) && rg_can_match(b, rg, chunk_idx),
        BoundExpr::Or(a, b) => rg_can_match(a, rg, chunk_idx) || rg_can_match(b, rg, chunk_idx),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[test]
    fn tuning_page_filter_examples_parse() {
        let page = include_str!("../../../../docs/reference/tuning.md");
        let block = page
            .split_once("<!-- check:filter -->")
            .expect("missing checked filter examples")
            .1;
        let block = block
            .split_once("```")
            .unwrap()
            .1
            .split_once('\n')
            .unwrap()
            .1
            .split_once("```")
            .unwrap()
            .0;
        assert!(!block.trim().is_empty());
        for expression in block.lines().filter(|line| !line.trim().is_empty()) {
            super::parse_filter(expression).unwrap_or_else(|e| panic!("{expression}: {e}"));
        }
    }
    use super::*;
    use arrow_array::{
        ArrayRef, BooleanArray, Float64Array, Int64Array, StringArray, TimestampMicrosecondArray,
        TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray,
    };
    use arrow_schema::{Field, TimeUnit};
    use std::sync::Arc;

    // ---- non-finite statistics (#428) ------------------------------------

    /// A NaN min/max makes every `range_can_match` comparison false, so
    /// the row group is PRUNED — the rows that do match the predicate are lost
    /// without a word. Statistics that cannot bound anything must read as
    /// absent, which is the branch that keeps the row group.
    #[test]
    fn nan_numeric_statistics_never_prune() {
        use tylertoo_io::Statistics;

        let nan = Statistics::double(Some(f64::NAN), Some(f64::NAN), None, Some(0), false);
        assert_eq!(
            num_bounds(&nan),
            None,
            "unusable (NaN) statistics must read as absent, never as a bound"
        );

        // A half-NaN interval is just as unusable.
        let half = Statistics::double(Some(f64::NAN), Some(10.0), None, Some(0), false);
        assert_eq!(num_bounds(&half), None);

        // Control: ±inf IS a bound, and a finite interval is unaffected.
        assert_eq!(
            num_bounds(&Statistics::double(
                Some(f64::NEG_INFINITY),
                Some(10.0),
                None,
                Some(0),
                false
            )),
            Some((f64::NEG_INFINITY, 10.0))
        );
        assert_eq!(
            num_bounds(&Statistics::double(
                Some(-1.0),
                Some(10.0),
                None,
                Some(0),
                false
            )),
            Some((-1.0, 10.0))
        );
    }

    // ---- parser ----------------------------------------------------------

    #[test]
    fn parses_simple_comparison() {
        let e = parse_filter("confidence > 0.8").unwrap();
        assert_eq!(
            e,
            FilterExpr::Compare {
                column: "confidence".into(),
                op: CmpOp::Gt,
                value: Literal::Number(0.8),
            }
        );
    }

    #[test]
    fn parses_all_comparison_operators() {
        for (src, op) in [
            ("x = 1", CmpOp::Eq),
            ("x == 1", CmpOp::Eq),
            ("x != 1", CmpOp::Ne),
            ("x <> 1", CmpOp::Ne),
            ("x < 1", CmpOp::Lt),
            ("x <= 1", CmpOp::Le),
            ("x > 1", CmpOp::Gt),
            ("x >= 1", CmpOp::Ge),
        ] {
            let e = parse_filter(src).unwrap();
            assert_eq!(
                e,
                FilterExpr::Compare {
                    column: "x".into(),
                    op,
                    value: Literal::Number(1.0),
                },
                "source {src:?}"
            );
        }
    }

    #[test]
    fn parses_string_and_bool_and_negative_literals() {
        assert_eq!(
            parse_filter("name = 'it''s'").unwrap(),
            FilterExpr::Compare {
                column: "name".into(),
                op: CmpOp::Eq,
                value: Literal::String("it's".into()),
            }
        );
        assert_eq!(
            parse_filter("active = true").unwrap(),
            FilterExpr::Compare {
                column: "active".into(),
                op: CmpOp::Eq,
                value: Literal::Bool(true),
            }
        );
        assert_eq!(
            parse_filter("t <= -2.5e3").unwrap(),
            FilterExpr::Compare {
                column: "t".into(),
                op: CmpOp::Le,
                value: Literal::Number(-2500.0),
            }
        );
    }

    #[test]
    fn parses_in_not_in_is_null() {
        assert_eq!(
            parse_filter("crop IN ('soy', 'corn')").unwrap(),
            FilterExpr::In {
                column: "crop".into(),
                values: vec![
                    Literal::String("soy".into()),
                    Literal::String("corn".into())
                ],
                negated: false,
            }
        );
        assert_eq!(
            parse_filter("id not in (1, 2, 3)").unwrap(),
            FilterExpr::In {
                column: "id".into(),
                values: vec![
                    Literal::Number(1.0),
                    Literal::Number(2.0),
                    Literal::Number(3.0)
                ],
                negated: true,
            }
        );
        assert_eq!(
            parse_filter("note IS NULL").unwrap(),
            FilterExpr::IsNull {
                column: "note".into(),
                negated: false,
            }
        );
        assert_eq!(
            parse_filter("note is not null").unwrap(),
            FilterExpr::IsNull {
                column: "note".into(),
                negated: true,
            }
        );
    }

    #[test]
    fn precedence_or_below_and_below_not() {
        // a = 1 OR b = 2 AND NOT c = 3  ==  a=1 OR (b=2 AND (NOT c=3))
        let e = parse_filter("a = 1 OR b = 2 AND NOT c = 3").unwrap();
        let FilterExpr::Or(left, right) = e else {
            panic!("top must be OR, got {e:?}");
        };
        assert!(matches!(*left, FilterExpr::Compare { .. }));
        let FilterExpr::And(al, ar) = *right else {
            panic!("right of OR must be AND");
        };
        assert!(matches!(*al, FilterExpr::Compare { .. }));
        assert!(matches!(*ar, FilterExpr::Not(_)));
    }

    /// Found by the `filter_expr` fuzz target (#424): the parser recursed
    /// once per `(` and once per `NOT`, so a 200k-deep expression overflowed
    /// the stack instead of coming back as a parse error. Nesting is now
    /// capped at [`MAX_NESTING_DEPTH`]; anything a person would write stays
    /// far below it.
    #[test]
    fn deep_nesting_is_a_parse_error_not_a_stack_overflow() {
        let deep_parens = format!("{}a = 1{}", "(".repeat(200_000), ")".repeat(200_000));
        let err = parse_filter(&deep_parens).unwrap_err();
        assert!(
            matches!(&err, FilterError::Parse(m) if m.contains("nest")),
            "expected a nesting error, got {err}"
        );

        let deep_not = format!("{}a = 1", "NOT ".repeat(200_000));
        let err = parse_filter(&deep_not).unwrap_err();
        assert!(
            matches!(&err, FilterError::Parse(m) if m.contains("nest")),
            "expected a nesting error, got {err}"
        );

        // The cap is well above anything hand-written: exactly at the limit
        // still parses, one past it does not.
        let at_limit = format!(
            "{}a = 1{}",
            "(".repeat(MAX_NESTING_DEPTH),
            ")".repeat(MAX_NESTING_DEPTH)
        );
        assert!(parse_filter(&at_limit).is_ok());
        let past_limit = format!(
            "{}a = 1{}",
            "(".repeat(MAX_NESTING_DEPTH + 1),
            ")".repeat(MAX_NESTING_DEPTH + 1)
        );
        assert!(parse_filter(&past_limit).is_err());
    }

    /// Review follow-up to the cap above (#424): `a OR a OR ...` builds a
    /// left-deep `Or(Box(Or(...)))` chain one level per operator, and
    /// `Drop`, `column_names` and `eval_expr` each recurse once per level, so
    /// 300k operators overflowed the stack even though nothing nested in
    /// `(` / `NOT`. Every `AND` / `OR` now counts toward the same
    /// [`MAX_NESTING_DEPTH`], which bounds the tree's depth outright.
    #[test]
    fn long_operator_chains_are_a_parse_error_not_a_stack_overflow() {
        for op in ["OR", "AND"] {
            let chain = vec!["a = 1"; 300_000].join(&format!(" {op} "));
            let err = parse_filter(&chain).unwrap_err();
            assert!(
                matches!(&err, FilterError::Parse(m) if m.contains("nest")),
                "{op}: expected a nesting error, got {err}"
            );

            // Chains up to the cap still parse and walk: N operators is N
            // levels, so MAX_NESTING_DEPTH operators is the deepest allowed.
            let at_limit = vec!["a = 1"; MAX_NESTING_DEPTH + 1].join(&format!(" {op} "));
            let expr = parse_filter(&at_limit).unwrap_or_else(|e| panic!("{op} at limit: {e}"));
            assert_eq!(expr.column_names(), vec!["a".to_string()]);
            let past_limit = vec!["a = 1"; MAX_NESTING_DEPTH + 2].join(&format!(" {op} "));
            assert!(parse_filter(&past_limit).is_err(), "{op} past limit");
        }

        // Mixed chains and parentheses share the one budget: the depth of the
        // built tree, not any one construct, is what is bounded.
        let mixed = format!(
            "{}{}{}",
            "(".repeat(MAX_NESTING_DEPTH / 2),
            vec!["a = 1"; MAX_NESTING_DEPTH / 2 + 2].join(" OR "),
            ")".repeat(MAX_NESTING_DEPTH / 2)
        );
        assert!(parse_filter(&mixed).is_err(), "mixed past limit");
    }

    #[test]
    fn parses_parentheses_and_quoted_identifiers() {
        let e = parse_filter("(a = 1 OR b = 2) AND \"weird col\" >= 7").unwrap();
        let FilterExpr::And(l, r) = e else {
            panic!("top must be AND");
        };
        assert!(matches!(*l, FilterExpr::Or(_, _)));
        assert_eq!(
            *r,
            FilterExpr::Compare {
                column: "weird col".into(),
                op: CmpOp::Ge,
                value: Literal::Number(7.0),
            }
        );
    }

    #[test]
    fn parse_errors() {
        for bad in [
            "",
            "confidence >",
            "confidence > > 1",
            "x = NULL",
            "IN (1)",
            "x IN ()",
            "x IN (1",
            "(a = 1",
            "a = 'unterminated",
            "a = 1 extra",
            "a ! 1",
        ] {
            assert!(
                matches!(parse_filter(bad), Err(FilterError::Parse(_))),
                "expected parse error for {bad:?}"
            );
        }
    }

    #[test]
    fn null_literal_comparison_hints_is_null() {
        let err = parse_filter("x = NULL").unwrap_err();
        assert!(err.to_string().contains("IS NULL"), "got: {err}");
    }

    // ---- bind + eval -----------------------------------------------------

    fn test_batch() -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![
            Field::new("confidence", DataType::Float64, true),
            Field::new("crop", DataType::Utf8, true),
            Field::new("id", DataType::Int64, false),
            Field::new("active", DataType::Boolean, true),
        ]));
        let confidence: ArrayRef = Arc::new(Float64Array::from(vec![
            Some(0.9),
            Some(0.5),
            None,
            Some(0.85),
        ]));
        let crop: ArrayRef = Arc::new(StringArray::from(vec![
            Some("soy"),
            Some("corn"),
            Some("soy"),
            None,
        ]));
        let id: ArrayRef = Arc::new(Int64Array::from(vec![0, 1, 2, 3]));
        let active: ArrayRef = Arc::new(BooleanArray::from(vec![
            Some(true),
            Some(false),
            None,
            Some(true),
        ]));
        RecordBatch::try_new(schema, vec![confidence, crop, id, active]).unwrap()
    }

    fn eval(src: &str) -> Vec<Option<bool>> {
        let batch = test_batch();
        let expr = parse_filter(src).unwrap();
        let bound = BoundFilter::bind(&expr, &batch.schema(), &[]).unwrap();
        bound.eval_mask(&batch, &|i| i)
    }

    #[test]
    fn eval_numeric_comparison_with_nulls() {
        // Row 2 has null confidence → UNKNOWN, dropped at the top level.
        assert_eq!(
            eval("confidence > 0.8"),
            vec![Some(true), Some(false), None, Some(true)]
        );
    }

    #[test]
    fn eval_three_valued_not_and_or() {
        // NOT propagates UNKNOWN (row 2 stays None, is not resurrected).
        assert_eq!(
            eval("NOT confidence > 0.8"),
            vec![Some(false), Some(true), None, Some(false)]
        );
        // UNKNOWN AND FALSE = FALSE; UNKNOWN AND TRUE = UNKNOWN.
        assert_eq!(
            eval("confidence > 0.8 AND crop = 'soy'"),
            vec![Some(true), Some(false), None, None]
        );
        // UNKNOWN OR TRUE = TRUE.
        assert_eq!(
            eval("confidence > 0.8 OR crop = 'soy'"),
            vec![Some(true), Some(false), Some(true), Some(true)]
        );
    }

    #[test]
    fn eval_in_and_is_null() {
        assert_eq!(
            eval("crop IN ('soy', 'wheat')"),
            vec![Some(true), Some(false), Some(true), None]
        );
        assert_eq!(
            eval("crop NOT IN ('soy')"),
            vec![Some(false), Some(true), Some(false), None]
        );
        assert_eq!(
            eval("confidence IS NULL"),
            vec![Some(false), Some(false), Some(true), Some(false)]
        );
        assert_eq!(
            eval("crop IS NOT NULL"),
            vec![Some(true), Some(true), Some(true), Some(false)]
        );
        assert_eq!(
            eval("id IN (1, 3)"),
            vec![Some(false), Some(true), Some(false), Some(true)]
        );
    }

    /// #428, row-level evaluation: a NaN in a float column is UNKNOWN, the
    /// same tri-state a null gets, because no comparison against it has an
    /// answer. Pinned here because one of these is a deliberate BEHAVIOR
    /// CHANGE: `!=` (and `NOT IN`) used to return TRUE for a NaN row —
    /// `NaN != 5` is true under IEEE-754 — so such rows were kept. They are
    /// now dropped, like null rows, which is the SQL reading of "unknown".
    ///
    /// The `IS NULL` pair is the awkward corner and is pinned on purpose: a
    /// NaN is a present value, so `IS NULL` does NOT match it and
    /// `IS NOT NULL` does. Together with the rule above, no predicate selects
    /// NaN rows, documented in `docs/reference/tuning.md#expression-syntax`.
    #[test]
    fn eval_nan_is_unknown_not_a_comparable_value() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "confidence",
            DataType::Float64,
            true,
        )]));
        let confidence: ArrayRef = Arc::new(Float64Array::from(vec![
            Some(1.0),
            Some(f64::NAN),
            Some(9.0),
            None,
        ]));
        let batch = RecordBatch::try_new(schema, vec![confidence]).unwrap();
        let eval = |src: &str| {
            let expr = parse_filter(src).unwrap();
            BoundFilter::bind(&expr, &batch.schema(), &[])
                .unwrap()
                .eval_mask(&batch, &|i| i)
        };

        // Ordinary comparison: the NaN row is UNKNOWN, exactly like the null.
        assert_eq!(
            eval("confidence > 0.8"),
            vec![Some(true), None, Some(true), None]
        );
        // NOT does not resurrect it (Kleene: NOT UNKNOWN = UNKNOWN).
        assert_eq!(
            eval("NOT (confidence > 0.8)"),
            vec![Some(false), None, Some(false), None]
        );
        // The behavior change: `NaN != 5` is TRUE in IEEE-754 but UNKNOWN
        // here, so the NaN row is dropped rather than kept.
        assert_eq!(
            eval("confidence != 5"),
            vec![Some(true), None, Some(true), None]
        );
        assert_eq!(
            eval("confidence = 1.0"),
            vec![Some(true), None, Some(false), None]
        );
        // IN / NOT IN read the column the same way.
        assert_eq!(
            eval("confidence IN (1.0, 9.0)"),
            vec![Some(true), None, Some(true), None]
        );
        assert_eq!(
            eval("confidence NOT IN (5)"),
            vec![Some(true), None, Some(true), None]
        );
        // But the null tests see a NaN as the present value it is.
        assert_eq!(
            eval("confidence IS NULL"),
            vec![Some(false), Some(false), Some(false), Some(true)],
            "a NaN is a present value: IS NULL must NOT match it"
        );
        assert_eq!(
            eval("confidence IS NOT NULL"),
            vec![Some(true), Some(true), Some(true), Some(false)],
            "...and IS NOT NULL does"
        );
    }

    /// Corners the row-level evaluator must keep: signed zeros compare equal
    /// (IEEE, not a total order), infinities are ordered values, a
    /// dictionary's null *value* is UNKNOWN to comparisons but not NULL to
    /// `IS NULL` (which reads the key's validity), every string encoding
    /// compares byte-wise.
    #[test]
    fn eval_signed_zero_infinity_dictionary_and_string_encodings() {
        use arrow_array::{
            DictionaryArray, Int32Array, LargeStringArray, StringArray, StringViewArray,
        };
        let schema = Arc::new(Schema::new(vec![
            Field::new("x", DataType::Float64, true),
            Field::new(
                "d",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true,
            ),
            Field::new("l", DataType::LargeUtf8, true),
            Field::new("v", DataType::Utf8View, true),
            Field::new("b", DataType::Boolean, true),
        ]));
        let x: ArrayRef = Arc::new(Float64Array::from(vec![
            Some(-0.0),
            Some(0.0),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
            Some(f64::NAN),
            None,
        ]));
        let d: ArrayRef = Arc::new(DictionaryArray::new(
            Int32Array::from(vec![Some(0), Some(1), Some(2), None, Some(0), Some(2)]),
            Arc::new(StringArray::from(vec![Some("a"), None, Some("b")])),
        ));
        let strings = [Some("a"), Some("b"), Some("é"), None, Some(""), Some("B")];
        let l: ArrayRef = Arc::new(LargeStringArray::from(strings.to_vec()));
        let v: ArrayRef = Arc::new(StringViewArray::from(strings.to_vec()));
        let b: ArrayRef = Arc::new(BooleanArray::from(vec![
            Some(true),
            Some(false),
            None,
            Some(true),
            Some(false),
            None,
        ]));
        let batch = RecordBatch::try_new(schema, vec![x, d, l, v, b]).unwrap();
        let eval = |src: &str| {
            let expr = parse_filter(src).unwrap();
            BoundFilter::bind(&expr, &batch.schema(), &[])
                .unwrap()
                .eval_mask(&batch, &|i| i)
        };
        let (t, f, u) = (Some(true), Some(false), None);

        assert_eq!(eval("x = 0"), vec![t, t, f, f, u, u]);
        assert_eq!(eval("x = -0.0"), vec![t, t, f, f, u, u]);
        assert_eq!(eval("x < 0"), vec![f, f, f, t, u, u]);
        assert_eq!(eval("x >= 0"), vec![t, t, t, f, u, u]);
        assert_eq!(eval("x > 1e308"), vec![f, f, t, f, u, u]);
        assert_eq!(eval("x IN (0, 1)"), vec![t, t, f, f, u, u]);
        assert_eq!(eval("x NOT IN (-0.0)"), vec![f, f, t, t, u, u]);

        assert_eq!(eval("d = 'a'"), vec![t, u, f, u, t, f]);
        assert_eq!(eval("d >= 'b'"), vec![f, u, t, u, f, t]);
        assert_eq!(eval("d IN ('a', 'b')"), vec![t, u, t, u, t, t]);
        assert_eq!(eval("d NOT IN ('a')"), vec![f, u, t, u, f, t]);
        assert_eq!(eval("d IS NULL"), vec![f, f, f, t, f, f]);

        for col in ["l", "v"] {
            assert_eq!(eval(&format!("{col} = 'b'")), vec![f, t, f, u, f, f]);
            // Byte order: 'B' < 'a' < 'b' < 'é'; '' is smallest.
            assert_eq!(eval(&format!("{col} > 'a'")), vec![f, t, t, u, f, f]);
            assert_eq!(eval(&format!("{col} < 'a'")), vec![f, f, f, u, t, t]);
            assert_eq!(eval(&format!("{col} IN ('', 'é')")), vec![f, f, t, u, t, f]);
        }

        assert_eq!(eval("b != false"), vec![t, f, u, t, f, u]);
        assert_eq!(eval("b IN (false)"), vec![f, t, u, f, t, u]);
    }

    /// `num_operand` casts column-at-a-time; it must read every numeric type
    /// exactly as `extract_numeric_values` (the pass-1 reader) does, apart
    /// from folding -0.0 to +0.0.
    #[test]
    fn num_operand_reads_columns_like_extract_numeric_values() {
        use super::super::convert::extract_numeric_values;
        use arrow_array::{
            Float32Array, Int16Array, Int32Array, Int64Array, Int8Array, UInt16Array, UInt32Array,
            UInt64Array, UInt8Array,
        };
        let columns: Vec<ArrayRef> = vec![
            Arc::new(Int8Array::from(vec![
                Some(i8::MIN),
                None,
                Some(0),
                Some(i8::MAX),
            ])),
            Arc::new(Int16Array::from(vec![
                Some(i16::MIN),
                None,
                Some(-1),
                Some(i16::MAX),
            ])),
            Arc::new(Int32Array::from(vec![
                Some(i32::MIN),
                None,
                Some(7),
                Some(i32::MAX),
            ])),
            Arc::new(Int64Array::from(vec![
                Some(i64::MIN),
                None,
                Some((1 << 53) + 1),
                Some(i64::MAX),
            ])),
            Arc::new(UInt8Array::from(vec![Some(0), None, Some(u8::MAX)])),
            Arc::new(UInt16Array::from(vec![Some(0), None, Some(u16::MAX)])),
            Arc::new(UInt32Array::from(vec![Some(0), None, Some(u32::MAX)])),
            Arc::new(UInt64Array::from(vec![Some(0), None, Some(u64::MAX)])),
            Arc::new(Float32Array::from(vec![
                Some(-0.0),
                Some(f32::NAN),
                None,
                Some(f32::INFINITY),
                Some(f32::MIN_POSITIVE),
                Some(0.1),
            ])),
            Arc::new(Float64Array::from(vec![
                Some(-0.0),
                Some(f64::NAN),
                None,
                Some(f64::NEG_INFINITY),
                Some(f64::MAX),
                Some(0.1),
            ])),
        ];
        for col in &columns {
            let want: Vec<Option<f64>> = extract_numeric_values(col.as_ref())
                .into_iter()
                .map(|v| v.map(|v| v + 0.0))
                .collect();
            let got: Vec<Option<f64>> = num_operand(col.as_ref()).iter().collect();
            let bits =
                |v: &[Option<f64>]| v.iter().map(|x| x.map(f64::to_bits)).collect::<Vec<_>>();
            assert_eq!(bits(&got), bits(&want), "{:?}", col.data_type());
        }
    }

    #[test]
    fn eval_bool_and_string_ordering() {
        assert_eq!(
            eval("active = true"),
            vec![Some(true), Some(false), None, Some(true)]
        );
        // Lexicographic string ordering.
        assert_eq!(
            eval("crop >= 'soy'"),
            vec![Some(true), Some(false), Some(true), None]
        );
    }

    #[test]
    fn bind_errors() {
        let batch = test_batch();
        let schema = batch.schema();
        let unknown = parse_filter("nope = 1").unwrap();
        assert!(matches!(
            BoundFilter::bind(&unknown, &schema, &[]),
            Err(FilterError::UnknownColumn { .. })
        ));
        let mismatch = parse_filter("crop > 3").unwrap();
        assert!(matches!(
            BoundFilter::bind(&mismatch, &schema, &[]),
            Err(FilterError::TypeMismatch { .. })
        ));
        let bool_ord = parse_filter("active > false").unwrap();
        assert!(matches!(
            BoundFilter::bind(&bool_ord, &schema, &[]),
            Err(FilterError::BooleanOrdering { .. })
        ));
    }

    #[test]
    fn bind_follows_reserved_renames() {
        // Input column `level` renamed to `level_` (#288): the filter's
        // `level` resolves to the renamed schema column, pushdown keeps the
        // parquet-side name `level`.
        let schema = Schema::new(vec![
            Field::new("level_", DataType::Int64, true),
            Field::new("geometry", DataType::Binary, true),
        ]);
        let expr = parse_filter("level >= 2").unwrap();
        let bound = BoundFilter::bind(
            &expr,
            &schema,
            &[("level".to_string(), "level_".to_string())],
        )
        .unwrap();
        assert_eq!(bound.columns(), &[0]);
        let BoundExpr::Compare { col, .. } = &bound.expr else {
            panic!("compare expected");
        };
        assert_eq!(col.parquet_name, "level");
        assert_eq!(col.idx, 0);
    }

    #[test]
    fn bind_case_insensitive_fallback() {
        let batch = test_batch();
        let expr = parse_filter("CONFIDENCE > 0.8").unwrap();
        let bound = BoundFilter::bind(&expr, &batch.schema(), &[]).unwrap();
        assert_eq!(bound.columns(), &[0]);
    }

    // ---- pushdown --------------------------------------------------------

    /// Write a parquet file with one row group per (confidence, crop) pair
    /// and return its metadata.
    #[cfg(test)]
    fn stats_file(
        rows: &[(Option<f64>, Option<&str>)],
    ) -> (tempfile::NamedTempFile, ParquetMetaData) {
        use tylertoo_io::test_support::ArrowWriter;
        use tylertoo_io::test_support::WriterProperties;

        let schema = Arc::new(Schema::new(vec![
            Field::new("confidence", DataType::Float64, true),
            Field::new("crop", DataType::Utf8, true),
        ]));
        let file = tempfile::NamedTempFile::new().unwrap();
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(1))
            .build();
        let mut writer =
            ArrowWriter::try_new(file.reopen().unwrap(), schema.clone(), Some(props)).unwrap();
        let conf: ArrayRef = Arc::new(Float64Array::from(
            rows.iter().map(|(c, _)| *c).collect::<Vec<_>>(),
        ));
        let crop: ArrayRef = Arc::new(StringArray::from(
            rows.iter().map(|(_, s)| *s).collect::<Vec<_>>(),
        ));
        let batch = RecordBatch::try_new(schema, vec![conf, crop]).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let f = std::fs::File::open(file.path()).unwrap();
        let meta = tylertoo_io::read_parquet_metadata(&f)
            .unwrap()
            .as_ref()
            .clone();
        (file, meta)
    }

    fn selected(src: &str, meta: &ParquetMetaData) -> Vec<usize> {
        let schema = Schema::new(vec![
            Field::new("confidence", DataType::Float64, true),
            Field::new("crop", DataType::Utf8, true),
        ]);
        let expr = parse_filter(src).unwrap();
        let bound = BoundFilter::bind(&expr, &schema, &[]).unwrap();
        bound.select_row_groups(meta)
    }

    #[test]
    fn pushdown_prunes_by_numeric_min_max() {
        // 4 single-row row groups: confidence 0.1, 0.5, 0.9, null.
        let (_f, meta) = stats_file(&[
            (Some(0.1), Some("soy")),
            (Some(0.5), Some("corn")),
            (Some(0.9), Some("soy")),
            (None, Some("rice")),
        ]);
        assert_eq!(meta.num_row_groups(), 4);
        // > 0.8: only RG2 can match (RG3 is all-null → pruned).
        assert_eq!(selected("confidence > 0.8", &meta), vec![2]);
        // <= 0.5: RG0, RG1.
        assert_eq!(selected("confidence <= 0.5", &meta), vec![0, 1]);
        // = 0.5: RG1 only.
        assert_eq!(selected("confidence = 0.5", &meta), vec![1]);
        // IS NULL: RG3 only (others null-free).
        assert_eq!(selected("confidence IS NULL", &meta), vec![3]);
        // IS NOT NULL: all but the all-null RG3.
        assert_eq!(selected("confidence IS NOT NULL", &meta), vec![0, 1, 2]);
    }

    #[test]
    fn pushdown_prunes_strings_and_composes_and_or() {
        let (_f, meta) = stats_file(&[
            (Some(0.1), Some("soy")),
            (Some(0.5), Some("corn")),
            (Some(0.9), Some("soy")),
            (None, Some("rice")),
        ]);
        assert_eq!(selected("crop = 'soy'", &meta), vec![0, 2]);
        assert_eq!(selected("crop IN ('corn', 'rice')", &meta), vec![1, 3]);
        // AND intersects; OR unions.
        assert_eq!(
            selected("crop = 'soy' AND confidence > 0.8", &meta),
            vec![2]
        );
        assert_eq!(
            selected("crop = 'corn' OR confidence > 0.8", &meta),
            vec![1, 2]
        );
        // != prunes only a constant chunk equal to the literal (all
        // single-row chunks here are constant).
        assert_eq!(selected("crop != 'soy'", &meta), vec![1, 3]);
        // NOT (...) is conservative: keeps everything.
        assert_eq!(selected("NOT (crop = 'soy')", &meta), vec![0, 1, 2, 3]);
    }

    // ---- LIKE / ILIKE (#826) ---------------------------------------------

    #[test]
    fn parses_like_ilike_and_negations() {
        let like = |src: &str| parse_filter(src).unwrap();
        assert_eq!(
            like("crop LIKE 's%'"),
            FilterExpr::Like {
                column: "crop".into(),
                pattern: "s%".into(),
                negated: false,
                case_insensitive: false,
            }
        );
        assert_eq!(
            like("crop not ilike 'S_Y'"),
            FilterExpr::Like {
                column: "crop".into(),
                pattern: "S_Y".into(),
                negated: true,
                case_insensitive: true,
            }
        );
        assert!(matches!(
            like("crop NOT LIKE 'x'"),
            FilterExpr::Like {
                negated: true,
                case_insensitive: false,
                ..
            }
        ));
        assert!(matches!(
            like("crop ILIKE 'x'"),
            FilterExpr::Like {
                negated: false,
                case_insensitive: true,
                ..
            }
        ));
        // The pattern must be a string literal.
        assert!(parse_filter("crop LIKE 3").is_err());
        assert!(parse_filter("crop LIKE").is_err());
        assert!(parse_filter("crop NOT 's'").is_err());
        // The fuzz seeds (fuzz/corpus/filter_expr/seed-*like.txt) parse.
        for seed in ["seed-like.txt", "seed-not-like.txt"] {
            let path = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fuzz/corpus/filter_expr/"
            );
            let src = std::fs::read_to_string(format!("{path}{seed}")).unwrap();
            parse_filter(&src).unwrap_or_else(|e| panic!("{seed}: {e}"));
        }
    }

    #[test]
    fn eval_like_ilike_three_valued() {
        // crop: soy, corn, soy, NULL
        assert_eq!(
            eval("crop LIKE 's%'"),
            vec![Some(true), Some(false), Some(true), None]
        );
        assert_eq!(
            eval("crop LIKE 'S%'"),
            vec![Some(false), Some(false), Some(false), None]
        );
        assert_eq!(
            eval("crop NOT LIKE 's%'"),
            vec![Some(false), Some(true), Some(false), None]
        );
        assert_eq!(
            eval("crop ILIKE 'S_Y'"),
            vec![Some(true), Some(false), Some(true), None]
        );
        assert_eq!(
            eval("crop NOT ILIKE 'SOY'"),
            vec![Some(false), Some(true), Some(false), None]
        );
        assert_eq!(
            eval("crop LIKE '%o%'"),
            vec![Some(true), Some(true), Some(true), None]
        );
        assert_eq!(
            eval("NOT (crop LIKE 'c%')"),
            vec![Some(true), Some(false), Some(true), None]
        );
    }

    fn eval_strings(values: Vec<Option<&str>>, src: &str) -> Vec<Option<bool>> {
        let schema = Arc::new(Schema::new(vec![Field::new("name", DataType::Utf8, true)]));
        let col: ArrayRef = Arc::new(StringArray::from(values));
        let batch = RecordBatch::try_new(schema, vec![col]).unwrap();
        let bound = BoundFilter::bind(&parse_filter(src).unwrap(), &batch.schema(), &[]).unwrap();
        bound.eval_mask(&batch, &|i| i)
    }

    #[test]
    fn eval_ilike_folds_unicode_case_and_like_escapes_wildcards() {
        let names = vec![Some("São Paulo"), Some("SÃO JOSÉ"), Some("Sao Carlos")];
        assert_eq!(
            eval_strings(names.clone(), "name ILIKE 'são%'"),
            vec![Some(true), Some(true), Some(false)]
        );
        assert_eq!(
            eval_strings(names, "name LIKE 'São%'"),
            vec![Some(true), Some(false), Some(false)]
        );
        // Backslash escapes a wildcard.
        assert_eq!(
            eval_strings(
                vec![Some("50%"), Some("500"), Some("5_0")],
                r"name LIKE '50\%'"
            ),
            vec![Some(true), Some(false), Some(false)]
        );
        assert_eq!(
            eval_strings(vec![Some("5_0"), Some("500")], r"name LIKE '5\_0'"),
            vec![Some(true), Some(false)]
        );
    }

    #[test]
    fn eval_like_on_dictionary_and_view_columns() {
        use arrow_array::types::Int32Type;
        use arrow_array::DictionaryArray;
        let dict: DictionaryArray<Int32Type> = vec![Some("soy"), None, Some("corn"), Some("soy")]
            .into_iter()
            .collect();
        let view = StringViewArray::from(vec![Some("soy"), None, Some("corn"), Some("soy")]);
        for col in [Arc::new(dict) as ArrayRef, Arc::new(view) as ArrayRef] {
            let schema = Arc::new(Schema::new(vec![Field::new(
                "crop",
                col.data_type().clone(),
                true,
            )]));
            let batch = RecordBatch::try_new(schema, vec![col]).unwrap();
            let bound = BoundFilter::bind(
                &parse_filter("crop LIKE 's%'").unwrap(),
                &batch.schema(),
                &[],
            )
            .unwrap();
            assert_eq!(
                bound.eval_mask(&batch, &|i| i),
                vec![Some(true), None, Some(false), Some(true)]
            );
        }
    }

    #[test]
    fn bind_like_needs_a_string_column() {
        let batch = test_batch();
        let expr = parse_filter("id LIKE '1%'").unwrap();
        assert!(matches!(
            BoundFilter::bind(&expr, &batch.schema(), &[]),
            Err(FilterError::TypeMismatch { .. })
        ));
    }

    #[test]
    fn like_prefix_stops_at_the_first_wildcard_and_unescapes() {
        assert_eq!(like_prefix("São%"), "São");
        assert_eq!(like_prefix("ab_c%"), "ab");
        assert_eq!(like_prefix("%x"), "");
        assert_eq!(like_prefix(r"50\%x%"), "50%x");
        assert_eq!(like_prefix("exact"), "exact");
        // A trailing backslash is a literal backslash, as arrow-string reads it.
        assert_eq!(like_prefix("a\\"), "a\\");
    }

    #[test]
    fn prefix_range_check_is_byte_order_correct() {
        // Some value in [min, max] starts with the prefix.
        assert!(prefix_can_match("Sa", "T", "São"));
        assert!(prefix_can_match("São Paulo", "São Paulo", "São"));
        assert!(prefix_can_match("A", "São", "São"));
        assert!(prefix_can_match("São\u{10FFFF}", "T", "São"));
        assert!(prefix_can_match("x", "y", ""));
        // Every value sorts below, or above, all strings with the prefix.
        assert!(!prefix_can_match("A", "Sb", "São"));
        assert!(!prefix_can_match("Sãp", "T", "São"));
        assert!(!prefix_can_match("Sé", "T", "São"));
    }

    #[test]
    fn pushdown_prunes_like_with_a_literal_prefix() {
        let (_f, meta) = stats_file(&[
            (Some(0.1), Some("Salvador")),
            (Some(0.2), Some("São Paulo")),
            (Some(0.3), Some("Sé")),
            (Some(0.4), None),
        ]);
        assert_eq!(selected("crop LIKE 'São%'", &meta), vec![1]);
        assert_eq!(selected("crop LIKE 'S_o%'", &meta), vec![0, 1, 2]);
        assert_eq!(selected("crop LIKE '%o'", &meta), vec![0, 1, 2]);
        // Only the all-null chunk is provably out for the rest.
        assert_eq!(selected("crop ILIKE 'são%'", &meta), vec![0, 1, 2]);
        assert_eq!(selected("crop NOT LIKE 'São%'", &meta), vec![0, 1, 2]);
    }

    // ---- timestamps ------------------------------------------------------

    /// Epoch microseconds for 2024-01-01T00:00:00Z / 2025-01-01T00:00:00Z.
    const T2024_US: i64 = 1_704_067_200_000_000;
    const T2025_US: i64 = 1_735_689_600_000_000;

    fn ts_batch(unit: TimeUnit, tz: Option<&str>) -> RecordBatch {
        let dt = DataType::Timestamp(unit, tz.map(|s| s.into()));
        let schema = Arc::new(Schema::new(vec![
            Field::new("time", dt.clone(), true),
            Field::new("label", DataType::Utf8, true),
        ]));
        let div = match unit {
            TimeUnit::Second => 1_000_000,
            TimeUnit::Millisecond => 1_000,
            TimeUnit::Microsecond => 1,
            TimeUnit::Nanosecond => 1, // multiplied below instead
        };
        let mul = if unit == TimeUnit::Nanosecond {
            1_000
        } else {
            1
        };
        let vals: Vec<Option<i64>> = vec![
            Some(T2024_US / div * mul),
            Some(T2025_US / div * mul),
            None,
            Some(T2025_US / div * mul),
        ];
        let time: ArrayRef = match unit {
            TimeUnit::Second => Arc::new(TimestampSecondArray::from(vals).with_data_type(dt)),
            TimeUnit::Millisecond => {
                Arc::new(TimestampMillisecondArray::from(vals).with_data_type(dt))
            }
            TimeUnit::Microsecond => {
                Arc::new(TimestampMicrosecondArray::from(vals).with_data_type(dt))
            }
            TimeUnit::Nanosecond => {
                Arc::new(TimestampNanosecondArray::from(vals).with_data_type(dt))
            }
        };
        let label: ArrayRef = Arc::new(StringArray::from(vec![
            Some("field"),
            Some("field"),
            Some("other"),
            Some("other"),
        ]));
        RecordBatch::try_new(schema, vec![time, label]).unwrap()
    }

    fn eval_ts(src: &str, unit: TimeUnit, tz: Option<&str>) -> Vec<Option<bool>> {
        let batch = ts_batch(unit, tz);
        let expr = parse_filter(src).unwrap();
        let bound = BoundFilter::bind(&expr, &batch.schema(), &[]).unwrap();
        bound.eval_mask(&batch, &|i| i)
    }

    #[test]
    fn eval_timestamp_comparisons_all_units() {
        for unit in [
            TimeUnit::Second,
            TimeUnit::Millisecond,
            TimeUnit::Microsecond,
            TimeUnit::Nanosecond,
        ] {
            assert_eq!(
                eval_ts("time >= '2025-01-01'", unit, None),
                vec![Some(false), Some(true), None, Some(true)],
                "unit {unit:?}"
            );
            assert_eq!(
                eval_ts("time < '2025-01-01 00:00:00'", unit, None),
                vec![Some(true), Some(false), None, Some(false)],
                "unit {unit:?}"
            );
            assert_eq!(
                eval_ts("time = '2024-01-01T00:00:00Z'", unit, None),
                vec![Some(true), Some(false), None, Some(false)],
                "unit {unit:?}"
            );
        }
    }

    #[test]
    fn eval_timestamp_tz_column_and_composition() {
        // A tz-annotated column stores the same UTC epoch; literals are UTC.
        assert_eq!(
            eval_ts(
                "time >= '2025-01-01' AND label = 'field'",
                TimeUnit::Microsecond,
                Some("UTC"),
            ),
            // Row 2: UNKNOWN (null time) AND FALSE (label mismatch) = FALSE.
            vec![Some(false), Some(true), Some(false), Some(false)]
        );
        assert_eq!(
            eval_ts(
                "time IN ('2024-01-01', '2026-01-01')",
                TimeUnit::Microsecond,
                None,
            ),
            vec![Some(true), Some(false), None, Some(false)]
        );
        assert_eq!(
            eval_ts("time IS NULL", TimeUnit::Microsecond, None),
            vec![Some(false), Some(false), Some(true), Some(false)]
        );
    }

    #[test]
    fn bind_timestamp_errors() {
        let batch = ts_batch(TimeUnit::Microsecond, None);
        let schema = batch.schema();
        // A numeric literal against a timestamp column is a type mismatch.
        let num = parse_filter("time > 5").unwrap();
        assert!(matches!(
            BoundFilter::bind(&num, &schema, &[]),
            Err(FilterError::TypeMismatch { .. })
        ));
        // An unparseable datetime string errors at bind time, not eval time.
        let bad = parse_filter("time > 'not-a-date'").unwrap();
        assert!(BoundFilter::bind(&bad, &schema, &[]).is_err());
    }

    /// Parquet file with a Timestamp(micros) column, one row group per value.
    #[cfg(test)]
    fn ts_stats_file(rows: &[Option<i64>]) -> (tempfile::NamedTempFile, ParquetMetaData) {
        use tylertoo_io::test_support::ArrowWriter;
        use tylertoo_io::test_support::WriterProperties;

        let dt = DataType::Timestamp(TimeUnit::Microsecond, None);
        let schema = Arc::new(Schema::new(vec![Field::new("time", dt.clone(), true)]));
        let file = tempfile::NamedTempFile::new().unwrap();
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(1))
            .build();
        let mut writer =
            ArrowWriter::try_new(file.reopen().unwrap(), schema.clone(), Some(props)).unwrap();
        let time: ArrayRef =
            Arc::new(TimestampMicrosecondArray::from(rows.to_vec()).with_data_type(dt));
        let batch = RecordBatch::try_new(schema, vec![time]).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let f = std::fs::File::open(file.path()).unwrap();
        let meta = tylertoo_io::read_parquet_metadata(&f)
            .unwrap()
            .as_ref()
            .clone();
        (file, meta)
    }

    #[test]
    fn pushdown_prunes_by_timestamp_min_max() {
        let (_f, meta) = ts_stats_file(&[Some(T2024_US), Some(T2025_US), None]);
        assert_eq!(meta.num_row_groups(), 3);
        let schema = Schema::new(vec![Field::new(
            "time",
            DataType::Timestamp(TimeUnit::Microsecond, None),
            true,
        )]);
        let sel = |src: &str| {
            let expr = parse_filter(src).unwrap();
            let bound = BoundFilter::bind(&expr, &schema, &[]).unwrap();
            bound.select_row_groups(&meta)
        };
        // >= 2025: the 2024 row group and the all-null one are pruned.
        assert_eq!(sel("time >= '2025-01-01'"), vec![1]);
        assert_eq!(sel("time < '2025-01-01'"), vec![0]);
        assert_eq!(sel("time IS NULL"), vec![2]);
    }

    #[test]
    fn widen_i64_is_conservative_beyond_2p53() {
        let big = (1i64 << 53) + 1;
        assert!(widen_i64(big, true) < big as f64);
        assert!(widen_i64(big, false) > big as f64);
        assert_eq!(widen_i64(42, true), 42.0);
        assert_eq!(widen_i64(-42, false), -42.0);
    }

    /// #894: a footer statistic of `i64::MIN` overflowed `abs()` (the nightly
    /// `parquet_footer` crash).
    #[test]
    fn widen_i64_takes_i64_min() {
        assert!(widen_i64(i64::MIN, true) < i64::MIN as f64);
        assert!(widen_i64(i64::MIN, false) > i64::MIN as f64);
    }
}
