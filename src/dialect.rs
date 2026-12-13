//! The SQL dialect castql parses: sqlparser's DuckDB dialect, plus DuckDB
//! syntax that sqlparser does not handle (yet):
//!
//! - `x ** y` and `x ^ y`: power (sqlparser reads `^` as XOR), binding
//!   tighter than `*`
//! - `s ^@ prefix`: `starts_with(s, prefix)`
//! - `s [NOT] GLOB pattern`: `glob(s, pattern)`
//! - `@x`: `abs(x)`
//! - `#n`: the n-th column of the select list
//! - unary `-` and `+` bind tighter than `^` (`-2 ^ 2` is 4)
//! - `E'...'` strings with backslash escapes
//! - `* ILIKE 'pattern'` and `* RENAME (a AS b)`
//! - list comprehensions `[expr FOR x[, i] IN list [IF cond]]`:
//!   `list_transform(list_filter(list, lambda x: cond), lambda x: expr)`
//!
//! It reports itself as `DuckDbDialect`, so that sqlparser's own
//! DuckDB-specific parsing (`dialect_of!(self is DuckDbDialect)`) applies.

use sqlparser::ast::{
    BinaryOperator, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentList,
    FunctionArguments, Ident, ObjectName, UnaryOperator,
};
use sqlparser::dialect::{Dialect, DuckDbDialect, Precedence};
use sqlparser::keywords::Keyword;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::Token;
use std::any::TypeId;

#[derive(Debug, Default, Clone, Copy)]
pub struct CastqlDialect;

/// `^` and `**`: above `*` and `/` (40), below `::` (50).
const POWER_PREC: u8 = 45;

/// A call of a function, as the parser would produce for `name(args)`.
/// `json_group_array(x)` → `to_json(list(x))`, `json_group_object(k, v)`
/// → `__json_group_object(list(k), list(to_json(v)))` (FILTER and ORDER BY
/// stay with each `list`).
pub fn rewrite_json_aggs(q: &mut sqlparser::ast::Query) {
    let _ = sqlparser::ast::visit_expressions_mut(q, |e| {
        if let Expr::Function(f) = e {
            let name = f.name.to_string().to_ascii_lowercase();
            if f.over.is_none() && (name == "json_group_array" || name == "json_group_object") {
                let mut l = f.clone();
                l.name = ObjectName::from(vec![Ident::new("list")]);
                if name == "json_group_array" {
                    *e = call("to_json", vec![Expr::Function(l)]);
                } else if let FunctionArguments::List(args) = &f.args {
                    if args.args.len() == 2 {
                        let (mut k, mut v) = (l.clone(), l);
                        if let (FunctionArguments::List(ka), FunctionArguments::List(va)) =
                            (&mut k.args, &mut v.args)
                        {
                            ka.args.truncate(1);
                            va.args.remove(0);
                            if let FunctionArg::Unnamed(FunctionArgExpr::Expr(x)) = &mut va.args[0]
                            {
                                *x = call("to_json", vec![x.clone()]);
                            }
                        }
                        *e = call(
                            "__json_group_object",
                            vec![Expr::Function(k), Expr::Function(v)],
                        );
                    }
                }
            }
        }
        std::ops::ControlFlow::<()>::Continue(())
    });
}

pub fn call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function(Function {
        name: ObjectName::from(vec![Ident::new(name)]),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: args
                .into_iter()
                .map(|a| FunctionArg::Unnamed(FunctionArgExpr::Expr(a)))
                .collect(),
            clauses: vec![],
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: vec![],
    })
}

/// Whether the `[` at the parser's position opens a list comprehension:
/// `FOR` directly inside it, before its `]`.
fn is_comprehension(p: &Parser) -> bool {
    let mut depth = 0usize;
    for k in 1.. {
        match &p.peek_nth_token_ref(k).token {
            Token::EOF => return false,
            Token::LBracket | Token::LParen | Token::LBrace => depth += 1,
            Token::RBracket | Token::RParen | Token::RBrace => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            t if depth == 0 && is_word(t, Keyword::FOR) => return true,
            _ => {}
        }
    }
    false
}

fn lambda(params: &[Ident], body: Expr) -> Expr {
    use sqlparser::ast::{
        LambdaFunction, LambdaFunctionParameter, LambdaSyntax, OneOrManyWithParens,
    };
    let ps: Vec<LambdaFunctionParameter> = params
        .iter()
        .map(|n| LambdaFunctionParameter {
            name: n.clone(),
            data_type: None,
        })
        .collect();
    Expr::Lambda(LambdaFunction {
        params: if ps.len() == 1 {
            OneOrManyWithParens::One(ps.into_iter().next().unwrap())
        } else {
            OneOrManyWithParens::Many(ps)
        },
        body: Box::new(body),
        syntax: LambdaSyntax::LambdaKeyword,
    })
}

/// `[expr FOR x[, i] IN list [IF cond]]`
fn parse_comprehension(p: &mut Parser) -> Result<Expr, ParserError> {
    p.expect_token(&Token::LBracket)?;
    let e = p.parse_expr()?;
    p.expect_keyword(Keyword::FOR)?;
    let mut params = vec![p.parse_identifier()?];
    if p.consume_token(&Token::Comma) {
        params.push(p.parse_identifier()?);
    }
    p.expect_keyword(Keyword::IN)?;
    let list = p.parse_expr()?;
    let cond = if p.parse_keyword(Keyword::IF) {
        Some(p.parse_expr()?)
    } else {
        None
    };
    p.expect_token(&Token::RBracket)?;
    Ok(match cond {
        None => call("list_transform", vec![list, lambda(&params, e)]),
        Some(c) if params.len() == 1 => call(
            "list_transform",
            vec![
                call("list_filter", vec![list, lambda(&params, c)]),
                lambda(&params, e),
            ],
        ),
        // The index counts the unfiltered elements:
        // flatten([CASE WHEN c THEN [e] ELSE [] END FOR x, i IN list]).
        Some(c) => {
            use sqlparser::ast::{Array, CaseWhen};
            let arr = |elem: Vec<Expr>| Expr::Array(Array { elem, named: false });
            let case = Expr::Case {
                case_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
                end_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
                operand: None,
                conditions: vec![CaseWhen {
                    condition: c,
                    result: arr(vec![e]),
                }],
                else_result: Some(Box::new(arr(vec![]))),
            };
            call(
                "flatten",
                vec![call("list_transform", vec![list, lambda(&params, case)])],
            )
        }
    })
}

fn is_word(t: &Token, k: Keyword) -> bool {
    matches!(t, Token::Word(w) if w.keyword == k)
}

impl CastqlDialect {
    fn is_power(&self, p: &Parser) -> bool {
        match &p.peek_token_ref().token {
            Token::Caret => true,
            Token::Mul => matches!(p.peek_nth_token_ref(1).token, Token::Mul),
            _ => false,
        }
    }
}

impl Dialect for CastqlDialect {
    fn dialect(&self) -> TypeId {
        TypeId::of::<DuckDbDialect>()
    }

    fn get_next_precedence(&self, p: &Parser) -> Option<Result<u8, ParserError>> {
        let t = &p.peek_token_ref().token;
        if self.is_power(p) {
            return Some(Ok(POWER_PREC));
        }
        match t {
            // JSON `->` / `->>`: left to right, as tight as `||`.
            Token::Arrow | Token::LongArrow => Some(Ok(self.prec_value(Precedence::MulDivModOp))),
            Token::CaretAt => Some(Ok(self.prec_value(Precedence::Eq))),
            _ if is_word(t, Keyword::GLOB) => Some(Ok(self.prec_value(Precedence::Like))),
            _ => None,
        }
    }

    fn parse_infix(
        &self,
        p: &mut Parser,
        expr: &Expr,
        _precedence: u8,
    ) -> Option<Result<Expr, ParserError>> {
        if self.is_power(p) {
            if p.next_token().token == Token::Mul {
                p.next_token();
            }
            return Some(p.parse_subexpr(POWER_PREC).map(|r| Expr::BinaryOp {
                left: Box::new(expr.clone()),
                op: BinaryOperator::PGExp,
                right: Box::new(r),
            }));
        }
        let t = p.peek_token_ref().token.clone();
        if t == Token::CaretAt {
            p.next_token();
            let prec = self.prec_value(Precedence::Eq);
            return Some(
                p.parse_subexpr(prec)
                    .map(|r| call("starts_with", vec![expr.clone(), r])),
            );
        }
        let not_glob =
            is_word(&t, Keyword::NOT) && is_word(&p.peek_nth_token_ref(1).token, Keyword::GLOB);
        if is_word(&t, Keyword::GLOB) || not_glob {
            p.next_token();
            if not_glob {
                p.next_token();
            }
            let prec = self.prec_value(Precedence::Like);
            return Some(p.parse_subexpr(prec).map(|r| {
                let g = call("glob", vec![expr.clone(), r]);
                if not_glob {
                    Expr::UnaryOp {
                        op: UnaryOperator::Not,
                        expr: Box::new(g),
                    }
                } else {
                    g
                }
            }));
        }
        None
    }

    fn parse_prefix(&self, p: &mut Parser) -> Option<Result<Expr, ParserError>> {
        if p.peek_token_ref().token == Token::LBracket && is_comprehension(p) {
            return Some(parse_comprehension(p));
        }
        // `j -> 'a'` is JSON, not a lambda: lambdas are `lambda x: …`
        // (an arrow lambda is an error, reported by the binder).
        if let Token::Word(w) = &p.peek_token_ref().token {
            if w.keyword == Keyword::NoKeyword || w.quote_style.is_some() {
                if p.peek_nth_token_ref(1).token == Token::Arrow {
                    let w = w.clone();
                    p.next_token();
                    return Some(Ok(Expr::Identifier(
                        w.into_ident(p.get_current_token().span),
                    )));
                }
            }
        }
        match &p.peek_token_ref().token {
            Token::Minus | Token::Plus => {
                let op = if p.next_token().token == Token::Minus {
                    UnaryOperator::Minus
                } else {
                    UnaryOperator::Plus
                };
                Some(p.parse_subexpr(POWER_PREC).map(|x| Expr::UnaryOp {
                    op,
                    expr: Box::new(x),
                }))
            }
            Token::EscapedStringLiteral(s) => {
                let v = sqlparser::ast::Value::EscapedStringLiteral(s.clone());
                p.next_token();
                Some(Ok(Expr::Value(v.into())))
            }
            Token::AtSign => {
                p.next_token();
                let prec = self.prec_value(Precedence::MulDivModOp);
                Some(p.parse_subexpr(prec).map(|x| call("abs", vec![x])))
            }
            Token::Sharp => {
                if let Token::Number(n, _) = &p.peek_nth_token_ref(1).token {
                    let name = format!("#{n}");
                    p.next_token();
                    p.next_token();
                    return Some(Ok(Expr::Identifier(Ident::new(name))));
                }
                None
            }
            _ => None,
        }
    }

    fn supports_string_escape_constant(&self) -> bool {
        true
    }

    fn supports_select_wildcard_ilike(&self) -> bool {
        true
    }

    fn supports_select_wildcard_rename(&self) -> bool {
        true
    }

    /// `first_value(x IGNORE NULLS)`
    fn supports_window_function_null_treatment_arg(&self) -> bool {
        true
    }

    // Everything below mirrors sqlparser's DuckDbDialect.

    fn supports_cte_materialization(&self) -> bool {
        true
    }

    fn supports_string_literal_column_alias(&self, explicit: bool) -> bool {
        explicit
    }

    fn supports_string_literal_table_alias(&self, explicit: bool) -> bool {
        explicit
    }

    fn supports_trailing_commas(&self) -> bool {
        true
    }

    fn is_identifier_start(&self, ch: char) -> bool {
        ch.is_alphabetic() || ch == '_'
    }

    fn is_identifier_part(&self, ch: char) -> bool {
        ch.is_alphabetic() || ch.is_ascii_digit() || ch == '$' || ch == '_'
    }

    fn identifier_quote_style(&self, _identifier: &str) -> Option<char> {
        Some('"')
    }

    fn supports_filter_during_aggregation(&self) -> bool {
        true
    }

    fn supports_group_by_expr(&self) -> bool {
        true
    }

    fn supports_bitwise_shift_operators(&self) -> bool {
        true
    }

    fn supports_tilde_like_match_operator(&self) -> bool {
        true
    }

    fn supports_aggregate_order_by_with_empty_args(&self) -> bool {
        true
    }

    fn supports_comparison_in_between_low_bound(&self) -> bool {
        true
    }

    fn supports_named_fn_args_with_eq_operator(&self) -> bool {
        true
    }

    fn supports_named_fn_args_with_assignment_operator(&self) -> bool {
        true
    }

    fn supports_dictionary_syntax(&self) -> bool {
        true
    }

    fn support_map_literal_syntax(&self) -> bool {
        true
    }

    fn supports_lambda_functions(&self) -> bool {
        true
    }

    fn allow_extract_single_quotes(&self) -> bool {
        true
    }

    fn supports_array_typedef_with_brackets(&self) -> bool {
        true
    }

    fn supports_from_first_select(&self) -> bool {
        true
    }

    fn supports_order_by_all(&self) -> bool {
        true
    }

    fn supports_select_wildcard_exclude(&self) -> bool {
        true
    }

    fn supports_notnull_operator(&self) -> bool {
        true
    }

    fn supports_select_wildcard_replace(&self) -> bool {
        true
    }

    fn supports_comma_separated_trim(&self) -> bool {
        true
    }

    fn supports_numeric_literal_underscores(&self) -> bool {
        true
    }

    fn supports_nested_comments(&self) -> bool {
        true
    }
}

/// The window frame's `EXCLUDE` clause, which sqlparser does not parse:
/// `OVER (... EXCLUDE CURRENT ROW | GROUP | TIES | NO OTHERS)` becomes a
/// marker base-window name, `OVER (__castql_x_<kind> ...)` (or, if the spec
/// names a base window `w`, `__castql_x_<kind>__w`), which the binder reads
/// back (`frame_exclude`).
pub fn rewrite_frame_exclude(sql: &str) -> String {
    use sqlparser::tokenizer::Tokenizer;
    if !sql.to_ascii_lowercase().contains("exclude") {
        return sql.to_string();
    }
    let Ok(toks) = Tokenizer::new(&CastqlDialect, sql).tokenize_with_location() else {
        return sql.to_string();
    };
    // Byte offset of a (line, column) location (columns count chars).
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(sql.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let offset = |l: &sqlparser::tokenizer::Location| -> usize {
        let Some(&start) = line_starts.get((l.line as usize).wrapping_sub(1)) else {
            return sql.len();
        };
        sql[start..]
            .char_indices()
            .nth((l.column as usize).saturating_sub(1))
            .map_or(sql.len(), |(i, _)| start + i)
    };
    let sig: Vec<usize> = (0..toks.len())
        .filter(|&i| !matches!(toks[i].token, Token::Whitespace(_)))
        .collect();
    let word = |i: usize| match &toks[i].token {
        Token::Word(w) => Some(w),
        _ => None,
    };
    let kw = |i: usize, k: Keyword| word(i).is_some_and(|w| w.keyword == k);
    // (byte range to delete, insertion point or word to rename, kind)
    let mut edits: Vec<(usize, usize, String)> = vec![];
    // For each open parenthesis: the significant-token index of an
    // `OVER (`'s parenthesis.
    let mut stack: Vec<Option<usize>> = vec![];
    let mut n = 0;
    while n < sig.len() {
        let i = sig[n];
        match &toks[i].token {
            // `OVER (` and a named window's `AS (`.
            Token::LParen => stack.push(
                (n > 0 && (kw(sig[n - 1], Keyword::OVER) || kw(sig[n - 1], Keyword::AS)))
                    .then_some(n),
            ),
            Token::RParen => {
                stack.pop();
            }
            Token::Word(w) if w.keyword == Keyword::EXCLUDE => {
                if let Some(Some(lp)) = stack.last().copied() {
                    let at = |k: usize| sig.get(n + k).copied();
                    let (kind, len) = if at(1).is_some_and(|t| kw(t, Keyword::CURRENT))
                        && at(2).is_some_and(|t| kw(t, Keyword::ROW))
                    {
                        ("current_row", 3)
                    } else if at(1).is_some_and(|t| kw(t, Keyword::GROUP)) {
                        ("group", 2)
                    } else if at(1).is_some_and(|t| {
                        word(t).is_some_and(|w| w.value.eq_ignore_ascii_case("ties"))
                    }) {
                        ("ties", 2)
                    } else if at(1).is_some_and(|t| kw(t, Keyword::NO))
                        && at(2).is_some_and(|t| {
                            word(t).is_some_and(|w| w.value.eq_ignore_ascii_case("others"))
                        })
                    {
                        ("no_others", 3)
                    } else {
                        n += 1;
                        continue;
                    };
                    let from = offset(&toks[i].span.start);
                    let last = sig[n + len - 1];
                    let to = toks
                        .get(last + 1)
                        .map_or(sql.len(), |t| offset(&t.span.start));
                    edits.push((from, to, String::new()));
                    // The marker, as or before the spec's first word.
                    let first = sig.get(lp + 1).copied();
                    match first.and_then(|f| word(f).map(|w| (f, w))) {
                        Some((f, w))
                            if !matches!(
                                w.keyword,
                                Keyword::PARTITION
                                    | Keyword::ORDER
                                    | Keyword::ROWS
                                    | Keyword::RANGE
                                    | Keyword::GROUPS
                            ) =>
                        {
                            let s = offset(&toks[f].span.start);
                            let e = toks.get(f + 1).map_or(sql.len(), |t| offset(&t.span.start));
                            edits.push((s, e, format!("__castql_x_{kind}__{} ", w.value)));
                        }
                        _ => {
                            let p = offset(&toks[sig[lp]].span.start) + 1;
                            edits.push((p, p, format!("__castql_x_{kind} ")));
                        }
                    }
                    n += len;
                    continue;
                }
            }
            _ => {}
        }
        n += 1;
    }
    edits.sort_by_key(|e| std::cmp::Reverse((e.0, e.1)));
    let mut out = sql.to_string();
    for (from, to, text) in edits {
        out.replace_range(from..to, &text);
    }
    out
}

/// The EXCLUDE kind and base window name encoded by `rewrite_frame_exclude`.
pub fn frame_exclude(name: &str) -> Option<(&str, Option<&str>)> {
    let rest = name.strip_prefix("__castql_x_")?;
    for kind in ["current_row", "group", "ties", "no_others"] {
        if let Some(r) = rest.strip_prefix(kind) {
            return Some((kind, r.strip_prefix("__")));
        }
    }
    None
}
