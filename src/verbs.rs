//! Pipeline verbs that operate on structured values:
//!   where select sort first last count sum avg min max get to from
//!
//! `where` expressions: columns, literals, comparison operators
//!   ==  !=  >  >=  <  <=  =~ (contains)  !~ (does not contain)
//! or their word forms (eq ne gt ge lt le has), combined with and / or / not
//! and parentheses. Because `>` and `<` are redirections in a shell, either
//! quote the expression ('cpu > 50') or use the word forms (cpu gt 50).
//! Literals: 50, 3.5, 500M (size), 2h (duration), true/false/null, "text".

use std::cmp::Ordering;

use crate::shell::Shell;
use crate::value::{
    as_f64, compare, display, from_json, text_table, to_csv, to_json, to_table, type_name, Table,
    Value,
};

pub type FilterFn = fn(&mut Shell, &[String], Value) -> Result<Value, i32>;

/// Verbs that always take structured input. (`sort` is handled by the
/// executor: structured when fed a value, the external `sort` otherwise.)
pub fn lookup_filter(name: &str) -> Option<FilterFn> {
    let f: FilterFn = match name {
        "where" => v_where,
        "select" => v_select,
        "first" => v_first,
        "last" => v_last,
        "count" => v_count,
        "sum" => v_sum,
        "avg" => v_avg,
        "min" => v_min,
        "max" => v_max,
        "get" => v_get,
        "to" => v_to,
        "from" => v_from,
        _ => return None,
    };
    Some(f)
}

fn fail<T>(verb: &str, msg: &str) -> Result<T, i32> {
    eprintln!("nyxsh: {}: {}", verb, msg);
    Err(2)
}

// ------------------------------------------------------ expression language

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    LParen,
    RParen,
    Word(String),
    Quoted(String),
}

fn tokenize(src: &str) -> Result<Vec<Tok>, String> {
    let cs: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < cs.len() {
        let c = cs[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '(' {
            out.push(Tok::LParen);
            i += 1;
        } else if c == ')' {
            out.push(Tok::RParen);
            i += 1;
        } else if c == '"' || c == '\'' {
            let q = c;
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < cs.len() {
                if cs[i] == '\\' && i + 1 < cs.len() {
                    s.push(cs[i + 1]);
                    i += 2;
                    continue;
                }
                if cs[i] == q {
                    closed = true;
                    i += 1;
                    break;
                }
                s.push(cs[i]);
                i += 1;
            }
            if !closed {
                return Err("unterminated quote in expression".to_string());
            }
            out.push(Tok::Quoted(s));
        } else {
            let mut s = String::new();
            while i < cs.len() && !cs[i].is_whitespace() && cs[i] != '(' && cs[i] != ')' {
                s.push(cs[i]);
                i += 1;
            }
            out.push(Tok::Word(s));
        }
    }
    Ok(out)
}

/// Rebuilds one expression string from shell arguments. A single argument is
/// the expression itself; with several, arguments that contain spaces were
/// quoted by the user and become string literals.
fn join_expr(args: &[String]) -> String {
    if args.len() == 1 {
        return args[0].clone();
    }
    args.iter()
        .map(|a| {
            if a.chars().any(|c| c.is_whitespace() || c == '(' || c == ')') {
                format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    Has,
    NotHas,
}

fn word_op(w: &str) -> Option<Op> {
    Some(match w {
        "==" | "eq" => Op::Eq,
        "!=" | "ne" => Op::Ne,
        ">" | "gt" => Op::Gt,
        ">=" | "ge" => Op::Ge,
        "<" | "lt" => Op::Lt,
        "<=" | "le" => Op::Le,
        "=~" | "has" | "contains" => Op::Has,
        "!~" => Op::NotHas,
        _ => return None,
    })
}

fn is_keyword(w: &str) -> bool {
    matches!(w, "and" | "or" | "not") || word_op(w).is_some()
}

#[derive(Debug, Clone)]
enum Operand {
    Col(usize),
    /// A literal; the flag is true for a bare word that is not a number,
    /// boolean or null (a probable typo for a column name).
    Lit(Value, bool),
}

#[derive(Debug, Clone)]
enum Expr {
    Or(Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Cmp(Operand, Op, Operand),
    Truthy(Operand),
}

/// Parses `500M`, `2h`, `3.5`, `42`.
fn parse_number(w: &str) -> Option<Value> {
    let split = w
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .unwrap_or(w.len());
    let (num, suffix) = w.split_at(split);
    if num.is_empty() || num == "-" || num == "." {
        return None;
    }
    if suffix.is_empty() {
        if num.contains('.') {
            return num.parse::<f64>().ok().map(Value::Float);
        }
        return num.parse::<i64>().ok().map(Value::Int);
    }
    let n: f64 = num.parse().ok()?;
    let k = 1024.0f64;
    match suffix {
        "K" | "KB" | "KiB" => Some(Value::Size((n * k) as u64)),
        "M" | "MB" | "MiB" => Some(Value::Size((n * k * k) as u64)),
        "G" | "GB" | "GiB" => Some(Value::Size((n * k * k * k) as u64)),
        "T" | "TB" | "TiB" => Some(Value::Size((n * k * k * k * k) as u64)),
        "s" => Some(Value::Duration(n)),
        "m" => Some(Value::Duration(n * 60.0)),
        "h" => Some(Value::Duration(n * 3600.0)),
        "d" => Some(Value::Duration(n * 86400.0)),
        _ => None,
    }
}

fn parse_literal(w: &str) -> (Value, bool) {
    match w {
        "true" => (Value::Bool(true), false),
        "false" => (Value::Bool(false), false),
        "null" => (Value::Null, false),
        _ => match parse_number(w) {
            Some(v) => (v, false),
            None => (Value::Str(w.to_string()), true),
        },
    }
}

struct Parser<'a> {
    toks: &'a [Tok],
    pos: usize,
    cols: &'a [crate::value::Column],
}

impl<'a> Parser<'a> {
    fn peek_word(&self) -> Option<&str> {
        match self.toks.get(self.pos) {
            Some(Tok::Word(w)) => Some(w.as_str()),
            _ => None,
        }
    }

    fn col_list(&self) -> String {
        self.cols
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn unknown(&self, o: &Operand) -> String {
        match o {
            Operand::Lit(v, _) => format!(
                "unknown column '{}' (columns: {})",
                display(v),
                self.col_list()
            ),
            Operand::Col(_) => "internal error".to_string(),
        }
    }

    fn or(&mut self) -> Result<Expr, String> {
        let mut l = self.and()?;
        while self.peek_word() == Some("or") {
            self.pos += 1;
            let r = self.and()?;
            l = Expr::Or(Box::new(l), Box::new(r));
        }
        Ok(l)
    }

    fn and(&mut self) -> Result<Expr, String> {
        let mut l = self.not()?;
        while self.peek_word() == Some("and") {
            self.pos += 1;
            let r = self.not()?;
            l = Expr::And(Box::new(l), Box::new(r));
        }
        Ok(l)
    }

    fn not(&mut self) -> Result<Expr, String> {
        if self.peek_word() == Some("not") {
            self.pos += 1;
            let e = self.not()?;
            return Ok(Expr::Not(Box::new(e)));
        }
        self.cmp()
    }

    fn cmp(&mut self) -> Result<Expr, String> {
        if let Some(Tok::LParen) = self.toks.get(self.pos) {
            self.pos += 1;
            let e = self.or()?;
            match self.toks.get(self.pos) {
                Some(Tok::RParen) => {
                    self.pos += 1;
                }
                _ => return Err("missing ')'".to_string()),
            }
            return Ok(e);
        }
        let left = self.operand()?;
        let op = match self.peek_word() {
            Some(w) => word_op(w),
            None => None,
        };
        match op {
            Some(op) => {
                self.pos += 1;
                let right = self.operand()?;
                if let (Operand::Lit(_, true), Operand::Lit(_, _)) = (&left, &right) {
                    return Err(self.unknown(&left));
                }
                Ok(Expr::Cmp(left, op, right))
            }
            None => {
                if let Operand::Lit(_, true) = &left {
                    return Err(self.unknown(&left));
                }
                Ok(Expr::Truthy(left))
            }
        }
    }

    fn operand(&mut self) -> Result<Operand, String> {
        match self.toks.get(self.pos).cloned() {
            Some(Tok::Quoted(s)) => {
                self.pos += 1;
                Ok(Operand::Lit(Value::Str(s), false))
            }
            Some(Tok::Word(w)) => {
                if is_keyword(&w) {
                    return Err(format!("unexpected '{}'", w));
                }
                self.pos += 1;
                if let Some(i) = self.cols.iter().position(|c| c.name == w) {
                    return Ok(Operand::Col(i));
                }
                let (v, bare) = parse_literal(&w);
                Ok(Operand::Lit(v, bare))
            }
            Some(_) => Err("unexpected parenthesis".to_string()),
            None => Err("expression ended early".to_string()),
        }
    }
}

fn parse_expr(toks: &[Tok], cols: &[crate::value::Column]) -> Result<Expr, String> {
    let mut p = Parser { toks, pos: 0, cols };
    let e = p.or()?;
    if p.pos < toks.len() {
        return Err(match &toks[p.pos] {
            Tok::Word(w) => format!("unexpected '{}'", w),
            Tok::Quoted(s) => format!("unexpected \"{}\"", s),
            Tok::LParen => "unexpected '('".to_string(),
            Tok::RParen => "unexpected ')'".to_string(),
        });
    }
    Ok(e)
}

fn str_num(v: &Value) -> Option<f64> {
    if let Value::Str(s) = v {
        s.trim().parse::<f64>().ok()
    } else {
        None
    }
}

fn loose_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    let na = as_f64(a);
    let nb = as_f64(b);
    if na.is_some() || nb.is_some() {
        let x = na.or_else(|| str_num(a))?;
        let y = nb.or_else(|| str_num(b))?;
        return x.partial_cmp(&y);
    }
    match (a, b) {
        (Value::Null, Value::Null) => Some(Ordering::Equal),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        _ => Some(display(a).cmp(&display(b))),
    }
}

fn apply(op: Op, a: &Value, b: &Value) -> bool {
    match op {
        Op::Has => display(a).contains(&display(b)),
        Op::NotHas => !display(a).contains(&display(b)),
        _ => {
            let ord = loose_cmp(a, b);
            match op {
                Op::Eq => ord == Some(Ordering::Equal),
                Op::Ne => ord != Some(Ordering::Equal),
                Op::Gt => ord == Some(Ordering::Greater),
                Op::Ge => matches!(ord, Some(Ordering::Greater) | Some(Ordering::Equal)),
                Op::Lt => ord == Some(Ordering::Less),
                Op::Le => matches!(ord, Some(Ordering::Less) | Some(Ordering::Equal)),
                _ => false,
            }
        }
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Int(i) => *i != 0,
        Value::Float(f) => *f != 0.0,
        Value::Str(s) => !s.is_empty(),
        Value::Size(s) => *s != 0,
        Value::Duration(d) => *d != 0.0,
        Value::List(l) => !l.is_empty(),
        Value::Record(r) => !r.is_empty(),
        Value::Table(t) => !t.rows.is_empty(),
    }
}

fn operand_value(o: &Operand, row: &[Value]) -> Value {
    match o {
        Operand::Col(i) => row.get(*i).cloned().unwrap_or(Value::Null),
        Operand::Lit(v, _) => v.clone(),
    }
}

fn eval(e: &Expr, row: &[Value]) -> bool {
    match e {
        Expr::Or(a, b) => eval(a, row) || eval(b, row),
        Expr::And(a, b) => eval(a, row) && eval(b, row),
        Expr::Not(a) => !eval(a, row),
        Expr::Truthy(o) => truthy(&operand_value(o, row)),
        Expr::Cmp(a, op, b) => apply(*op, &operand_value(a, row), &operand_value(b, row)),
    }
}

// ------------------------------------------------------------------ verbs

pub fn v_where(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    if args.is_empty() {
        return fail(
            "where",
            "usage: where EXPR   (e.g. where cpu gt 50 and user eq root)",
        );
    }
    let mut t = to_table(input);
    let src = join_expr(args);
    let toks = match tokenize(&src) {
        Ok(t) => t,
        Err(e) => return fail("where", &e),
    };
    let expr = match parse_expr(&toks, &t.cols) {
        Ok(e) => e,
        Err(e) => return fail("where", &e),
    };
    t.rows.retain(|r| eval(&expr, r));
    t.notes.clear();
    Ok(Value::Table(t))
}

fn v_select(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    if args.is_empty() {
        return fail("select", "usage: select COLUMN...");
    }
    let t = to_table(input);
    let mut idx: Vec<usize> = Vec::new();
    for a in args {
        match t.col_index(a) {
            Some(i) => idx.push(i),
            None => {
                return fail(
                    "select",
                    &format!("no such column '{}' (columns: {})", a, t.col_names()),
                )
            }
        }
    }
    let cols: Vec<crate::value::Column> = idx.iter().map(|&i| t.cols[i].clone()).collect();
    let rows: Vec<Vec<Value>> = t
        .rows
        .iter()
        .map(|r| idx.iter().map(|&i| r[i].clone()).collect())
        .collect();
    Ok(Value::Table(Table {
        cols,
        rows,
        notes: Vec::new(),
    }))
}

/// Structured `sort`. The executor only calls this when the input is a value.
pub fn v_sort(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    let mut rev = false;
    let mut col: Option<String> = None;
    for a in args {
        match a.as_str() {
            "-r" | "--reverse" => rev = true,
            other => {
                if col.is_some() {
                    return fail("sort", "usage: sort [-r] [COLUMN]");
                }
                col = Some(other.to_string());
            }
        }
    }
    if let Value::List(mut items) = input {
        if rev {
            items.sort_by(|a, b| compare(b, a));
        } else {
            items.sort_by(compare);
        }
        return Ok(Value::List(items));
    }
    let mut t = to_table(input);
    if t.cols.is_empty() {
        return Ok(Value::Table(t));
    }
    let idx = match &col {
        Some(c) => match t.col_index(c) {
            Some(i) => i,
            None => {
                return fail(
                    "sort",
                    &format!("no such column '{}' (columns: {})", c, t.col_names()),
                )
            }
        },
        None => 0,
    };
    if rev {
        t.rows.sort_by(|a, b| compare(&b[idx], &a[idx]));
    } else {
        t.rows.sort_by(|a, b| compare(&a[idx], &b[idx]));
    }
    t.notes.clear();
    Ok(Value::Table(t))
}

fn parse_count(verb: &str, args: &[String]) -> Result<usize, i32> {
    match args.first() {
        None => Ok(1),
        Some(a) => match a.parse::<usize>() {
            Ok(n) => Ok(n),
            Err(_) => fail(verb, &format!("'{}' is not a number", a)),
        },
    }
}

fn v_first(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    let n = parse_count("first", args)?;
    match input {
        Value::List(mut items) => {
            items.truncate(n);
            Ok(Value::List(items))
        }
        other => {
            let mut t = to_table(other);
            t.rows.truncate(n);
            t.notes.clear();
            Ok(Value::Table(t))
        }
    }
}

fn v_last(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    let n = parse_count("last", args)?;
    match input {
        Value::List(mut items) => {
            let start = items.len().saturating_sub(n);
            items.drain(..start);
            Ok(Value::List(items))
        }
        other => {
            let mut t = to_table(other);
            let start = t.rows.len().saturating_sub(n);
            t.rows.drain(..start);
            t.notes.clear();
            Ok(Value::Table(t))
        }
    }
}

fn v_count(_sh: &mut Shell, _args: &[String], input: Value) -> Result<Value, i32> {
    let n = match &input {
        Value::Table(t) => t.rows.len(),
        Value::List(l) => l.len(),
        Value::Record(r) => r.len(),
        Value::Null => 0,
        _ => 1,
    };
    Ok(Value::Int(n as i64))
}

#[derive(Clone, Copy, PartialEq)]
enum NumKind {
    Int,
    Float,
    Size,
    Dur,
}

fn make_num(kind: NumKind, x: f64) -> Value {
    match kind {
        NumKind::Int => Value::Int(x.round() as i64),
        NumKind::Float => Value::Float(x),
        NumKind::Size => Value::Size(x.max(0.0) as u64),
        NumKind::Dur => Value::Duration(x),
    }
}

fn agg(verb: &str, args: &[String], input: Value) -> Result<Value, i32> {
    let t = to_table(input);
    let col: String = match args.first() {
        Some(c) => c.clone(),
        None => {
            if t.cols.len() == 1 {
                t.cols[0].name.clone()
            } else {
                return fail(
                    verb,
                    &format!("which column? (columns: {})", t.col_names()),
                );
            }
        }
    };
    let idx = match t.col_index(&col) {
        Some(i) => i,
        None => {
            return fail(
                verb,
                &format!("no such column '{}' (columns: {})", col, t.col_names()),
            )
        }
    };
    let mut nums: Vec<f64> = Vec::new();
    let mut kind: Option<NumKind> = None;
    for r in &t.rows {
        let v = &r[idx];
        if matches!(v, Value::Null) {
            continue;
        }
        match as_f64(v) {
            Some(x) => {
                nums.push(x);
                if kind.is_none() {
                    kind = Some(match v {
                        Value::Int(_) => NumKind::Int,
                        Value::Size(_) => NumKind::Size,
                        Value::Duration(_) => NumKind::Dur,
                        _ => NumKind::Float,
                    });
                }
            }
            None => return fail(verb, &format!("column '{}' is not numeric", col)),
        }
    }
    let kind = kind.unwrap_or(NumKind::Int);
    if nums.is_empty() {
        return Ok(if verb == "sum" { Value::Int(0) } else { Value::Null });
    }
    let total: f64 = nums.iter().sum();
    Ok(match verb {
        "sum" => make_num(kind, total),
        "avg" => {
            let avg = total / nums.len() as f64;
            make_num(if kind == NumKind::Int { NumKind::Float } else { kind }, avg)
        }
        "min" => make_num(kind, nums.iter().cloned().fold(f64::INFINITY, f64::min)),
        _ => make_num(kind, nums.iter().cloned().fold(f64::NEG_INFINITY, f64::max)),
    })
}

fn v_sum(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    agg("sum", args, input)
}

fn v_avg(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    agg("avg", args, input)
}

fn v_min(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    agg("min", args, input)
}

fn v_max(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    agg("max", args, input)
}

fn get_path(v: &Value, segs: &[&str]) -> Result<Value, String> {
    if segs.is_empty() {
        return Ok(v.clone());
    }
    let head = segs[0];
    let rest = &segs[1..];
    match v {
        Value::Record(f) => {
            for (k, x) in f {
                if k == head {
                    return get_path(x, rest);
                }
            }
            Err(format!("no field '{}'", head))
        }
        Value::Table(t) => {
            if let Ok(n) = head.parse::<usize>() {
                match t.rows.get(n) {
                    Some(r) => {
                        let rec = Value::Record(
                            t.cols
                                .iter()
                                .zip(r.iter())
                                .map(|(c, x)| (c.name.clone(), x.clone()))
                                .collect(),
                        );
                        get_path(&rec, rest)
                    }
                    None => Err(format!("row {} is out of range", n)),
                }
            } else {
                match t.col_index(head) {
                    Some(i) => {
                        let col = Value::List(t.rows.iter().map(|r| r[i].clone()).collect());
                        get_path(&col, rest)
                    }
                    None => Err(format!(
                        "no such column '{}' (columns: {})",
                        head,
                        t.col_names()
                    )),
                }
            }
        }
        Value::List(items) => {
            if let Ok(n) = head.parse::<usize>() {
                match items.get(n) {
                    Some(x) => get_path(x, rest),
                    None => Err(format!("index {} is out of range", n)),
                }
            } else {
                let mut out = Vec::new();
                for it in items {
                    out.push(get_path(it, segs)?);
                }
                Ok(Value::List(out))
            }
        }
        other => Err(format!("cannot get '{}' from a {}", head, type_name(other))),
    }
}

fn v_get(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    let path = match args.first() {
        Some(p) => p.as_str(),
        None => return fail("get", "usage: get COLUMN[.field...]"),
    };
    let segs: Vec<&str> = path.split('.').collect();
    match get_path(&input, &segs) {
        Ok(v) => Ok(v),
        Err(e) => fail("get", &e),
    }
}

fn v_to(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    match args.first().map(|s| s.as_str()) {
        Some("json") => {
            let compact = args.iter().any(|a| a == "-c" || a == "--compact");
            Ok(Value::Str(to_json(&input, !compact)))
        }
        Some("csv") => Ok(Value::Str(to_csv(&input))),
        _ => fail("to", "usage: to json [-c] | to csv"),
    }
}

/// The text of a value, for `from`.
fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.clone()),
        Value::Table(t) if t.cols.len() == 1 && t.cols[0].name == "line" => Some(
            t.rows
                .iter()
                .map(|r| display(&r[0]))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

fn v_from(_sh: &mut Shell, args: &[String], input: Value) -> Result<Value, i32> {
    match args.first().map(|s| s.as_str()) {
        Some("json") => {
            let text = match text_of(&input) {
                Some(t) => t,
                None => return fail("from", "json needs text input"),
            };
            match from_json(&text) {
                Ok(v) => Ok(v),
                Err(e) => fail("from", &format!("invalid JSON: {}", e)),
            }
        }
        Some("lines") => match text_of(&input) {
            Some(t) => Ok(text_table(&t)),
            None => fail("from", "lines needs text input"),
        },
        _ => fail("from", "usage: from json"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Column;

    fn servers() -> Value {
        let mut t = Table::new(vec![
            Column::plain("host"),
            Column::plain("cpu"),
            Column::plain("mem"),
            Column::plain("env"),
            Column::plain("up"),
        ]);
        let rows: Vec<(&str, f64, i64, &str, bool)> = vec![
            ("web1", 12.5, 40, "prod", true),
            ("web2", 71.0, 85, "prod", true),
            ("db1", 55.2, 91, "prod", false),
            ("dev1", 3.1, 10, "dev", true),
        ];
        for (h, c, m, e, u) in rows {
            t.rows.push(vec![
                Value::Str(h.to_string()),
                Value::Float(c),
                Value::Int(m),
                Value::Str(e.to_string()),
                Value::Bool(u),
            ]);
        }
        Value::Table(t)
    }

    fn sh() -> Shell {
        Shell::new()
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn count_where(a: &[&str]) -> i64 {
        let out = v_where(&mut sh(), &args(a), servers()).unwrap();
        match v_count(&mut sh(), &[], out).unwrap() {
            Value::Int(n) => n,
            _ => panic!("count did not return an int"),
        }
    }

    #[test]
    fn where_with_word_and_symbol_operators() {
        assert_eq!(count_where(&["cpu", "gt", "50"]), 2);
        assert_eq!(count_where(&["cpu > 50"]), 2);
        assert_eq!(count_where(&["cpu >= 55.2"]), 2);
        assert_eq!(count_where(&["host", "==", "web1"]), 1);
        assert_eq!(count_where(&["host", "!=", "web1"]), 3);
        assert_eq!(count_where(&["host", "=~", "web"]), 2);
        assert_eq!(count_where(&["host !~ web"]), 2);
    }

    #[test]
    fn where_boolean_logic() {
        assert_eq!(count_where(&["env eq prod and up eq true"]), 2);
        assert_eq!(count_where(&["env == dev or cpu > 70"]), 2);
        assert_eq!(count_where(&["not up"]), 1);
        assert_eq!(count_where(&["(cpu > 50 or env == dev) and up == true"]), 2);
        assert_eq!(count_where(&["up"]), 3);
    }

    #[test]
    fn where_units() {
        let mut t = Table::new(vec![Column::plain("rss")]);
        t.rows.push(vec![Value::Size(2 * 1024 * 1024)]);
        t.rows.push(vec![Value::Size(10 * 1024)]);
        let out = v_where(&mut sh(), &args(&["rss gt 1M"]), Value::Table(t)).unwrap();
        match out {
            Value::Table(t) => assert_eq!(t.rows.len(), 1),
            _ => panic!(),
        }
    }

    #[test]
    fn where_errors() {
        assert!(v_where(&mut sh(), &args(&["nosuch eq 1"]), servers()).is_err());
        assert!(v_where(&mut sh(), &args(&["cpu >"]), servers()).is_err());
        assert!(v_where(&mut sh(), &args(&["(cpu > 1"]), servers()).is_err());
        assert!(v_where(&mut sh(), &[], servers()).is_err());
    }

    #[test]
    fn quoted_string_with_spaces() {
        let mut t = Table::new(vec![Column::plain("name")]);
        t.rows.push(vec![Value::Str("John Doe".to_string())]);
        t.rows.push(vec![Value::Str("Amy".to_string())]);
        let a = args(&["name", "eq", "John Doe"]);
        match v_where(&mut sh(), &a, Value::Table(t.clone())).unwrap() {
            Value::Table(r) => assert_eq!(r.rows.len(), 1),
            _ => panic!(),
        }
        let b = args(&["name == \"John Doe\""]);
        match v_where(&mut sh(), &b, Value::Table(t)).unwrap() {
            Value::Table(r) => assert_eq!(r.rows.len(), 1),
            _ => panic!(),
        }
    }

    #[test]
    fn select_sort_first_last() {
        let s = v_select(&mut sh(), &args(&["host", "cpu"]), servers()).unwrap();
        let s = v_sort(&mut sh(), &args(&["cpu"]), s).unwrap();
        let f = v_first(&mut sh(), &args(&["1"]), s.clone()).unwrap();
        assert_eq!(
            v_get(&mut sh(), &args(&["host"]), f).unwrap(),
            Value::List(vec![Value::Str("dev1".to_string())])
        );
        let l = v_last(&mut sh(), &args(&["1"]), s).unwrap();
        assert_eq!(
            v_get(&mut sh(), &args(&["host"]), l).unwrap(),
            Value::List(vec![Value::Str("web2".to_string())])
        );
        assert!(v_select(&mut sh(), &args(&["nope"]), servers()).is_err());
    }

    #[test]
    fn sort_reverse_and_lists() {
        let r = v_sort(&mut sh(), &args(&["-r", "mem"]), servers()).unwrap();
        let first = v_first(&mut sh(), &args(&["1"]), r).unwrap();
        assert_eq!(
            v_get(&mut sh(), &args(&["host"]), first).unwrap(),
            Value::List(vec![Value::Str("db1".to_string())])
        );
        let l = Value::List(vec![Value::Int(3), Value::Int(1), Value::Int(2)]);
        assert_eq!(
            v_sort(&mut sh(), &[], l).unwrap(),
            Value::List(vec![Value::Int(1), Value::Int(2), Value::Int(3)])
        );
    }

    #[test]
    fn aggregates() {
        assert_eq!(v_sum(&mut sh(), &args(&["mem"]), servers()).unwrap(), Value::Int(226));
        assert_eq!(v_avg(&mut sh(), &args(&["mem"]), servers()).unwrap(), Value::Float(56.5));
        assert_eq!(v_max(&mut sh(), &args(&["cpu"]), servers()).unwrap(), Value::Float(71.0));
        assert_eq!(v_min(&mut sh(), &args(&["cpu"]), servers()).unwrap(), Value::Float(3.1));
        assert!(v_sum(&mut sh(), &args(&["host"]), servers()).is_err());
        assert!(v_sum(&mut sh(), &[], servers()).is_err());
    }

    #[test]
    fn get_paths() {
        let rec = from_json("{\"a\":{\"b\":5},\"l\":[1,2,3]}").unwrap();
        assert_eq!(v_get(&mut sh(), &args(&["a.b"]), rec.clone()).unwrap(), Value::Int(5));
        assert_eq!(v_get(&mut sh(), &args(&["l.1"]), rec.clone()).unwrap(), Value::Int(2));
        assert!(v_get(&mut sh(), &args(&["a.zzz"]), rec).is_err());
    }

    #[test]
    fn to_and_from() {
        let j = v_to(&mut sh(), &args(&["json", "-c"]), servers()).unwrap();
        let back = v_from(&mut sh(), &args(&["json"]), j).unwrap();
        assert_eq!(v_count(&mut sh(), &[], back).unwrap(), Value::Int(4));
        assert!(v_to(&mut sh(), &[], servers()).is_err());
        assert!(v_from(&mut sh(), &args(&["json"]), text_table("nope")).is_err());
    }

    #[test]
    fn text_input_can_be_filtered() {
        let t = text_table("apple\nbanana\ncherry");
        let w = v_where(&mut sh(), &args(&["line =~ an"]), t).unwrap();
        assert_eq!(v_count(&mut sh(), &[], w).unwrap(), Value::Int(1));
    }

    #[test]
    fn number_literals() {
        assert_eq!(parse_number("42"), Some(Value::Int(42)));
        assert_eq!(parse_number("3.5"), Some(Value::Float(3.5)));
        assert_eq!(parse_number("1K"), Some(Value::Size(1024)));
        assert_eq!(parse_number("2h"), Some(Value::Duration(7200.0)));
        assert_eq!(parse_number("abc"), None);
        assert_eq!(parse_number("-"), None);
    }
}
