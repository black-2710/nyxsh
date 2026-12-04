//! Structured values: what admin commands return and what `where`, `sort`,
//! `select`, ... operate on.
//!
//! A pipeline stage can hand a `Value` to the next stage directly. When the
//! next stage is an external program (or a redirect), the value is rendered
//! to plain text with `render(value, false)`, so `procs | head -3` still works.
//! When external text flows into a structured verb it becomes a one-column
//! table named `line`, so `ls | where line =~ src | count` works too.

use std::cmp::Ordering;

use crate::sysutil::{format_duration, human_size, truncate};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Style {
    Plain,
    /// Numeric column coloured by thresholds (and optionally drawn as a bar).
    Heat { warn: f64, crit: f64, bar: bool },
    /// Text column coloured by well-known words (up, down, local only, ...).
    Status,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub style: Style,
}

impl Column {
    pub fn plain(name: &str) -> Column {
        Column {
            name: name.to_string(),
            style: Style::Plain,
        }
    }

    pub fn heat(name: &str, warn: f64, crit: f64, bar: bool) -> Column {
        Column {
            name: name.to_string(),
            style: Style::Heat { warn, crit, bar },
        }
    }

    pub fn status(name: &str) -> Column {
        Column {
            name: name.to_string(),
            style: Style::Status,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    pub cols: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    /// Footer lines shown only when printed to a terminal ("! 2 zombies").
    pub notes: Vec<String>,
}

impl Table {
    pub fn new(cols: Vec<Column>) -> Table {
        Table {
            cols,
            rows: Vec::new(),
            notes: Vec::new(),
        }
    }

    pub fn col_index(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|c| c.name == name)
    }

    pub fn col_names(&self) -> String {
        self.cols
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    /// A number of bytes (displayed as 1.5G, compared as a number).
    Size(u64),
    /// Seconds (displayed as 3d 4h 12m).
    Duration(f64),
    List(Vec<Value>),
    /// Ordered fields.
    Record(Vec<(String, Value)>),
    Table(Table),
}

// ------------------------------------------------------------ conversions

pub fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        Value::Size(s) => Some(*s as f64),
        Value::Duration(d) => Some(*d),
        _ => None,
    }
}

fn fmt_float(f: f64) -> String {
    if !f.is_finite() {
        return "NaN".to_string();
    }
    if f.fract() == 0.0 && f.abs() < 1e15 {
        return format!("{:.0}", f);
    }
    let s = format!("{:.2}", f);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Human-readable text of a value (used in tables and by `=~`).
pub fn display(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => fmt_float(*f),
        Value::Str(s) => s.clone(),
        Value::Size(s) => human_size(*s),
        Value::Duration(d) => format_duration(*d as u64),
        Value::List(items) => items.iter().map(display).collect::<Vec<_>>().join(", "),
        Value::Record(f) => f
            .iter()
            .map(|(k, x)| format!("{}: {}", k, display(x)))
            .collect::<Vec<_>>()
            .join(", "),
        Value::Table(t) => format!("table ({} rows)", t.rows.len()),
    }
}

/// Machine-readable text (CSV): sizes in bytes, durations in seconds.
pub fn raw(v: &Value) -> String {
    match v {
        Value::Size(s) => s.to_string(),
        Value::Duration(d) => format!("{}", d),
        Value::Float(f) => format!("{}", f),
        other => display(other),
    }
}

pub fn compare(a: &Value, b: &Value) -> Ordering {
    if let (Some(x), Some(y)) = (as_f64(a), as_f64(b)) {
        return x.partial_cmp(&y).unwrap_or(Ordering::Equal);
    }
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        _ => display(a).cmp(&display(b)),
    }
}

/// External text -> one-column table named `line`.
pub fn text_table(text: &str) -> Value {
    let mut t = Table::new(vec![Column::plain("line")]);
    for l in text.lines() {
        t.rows.push(vec![Value::Str(l.to_string())]);
    }
    Value::Table(t)
}

fn records_to_table(items: Vec<Value>) -> Table {
    let mut names: Vec<String> = Vec::new();
    for it in &items {
        if let Value::Record(f) = it {
            for (k, _) in f {
                if !names.contains(k) {
                    names.push(k.clone());
                }
            }
        }
    }
    let cols: Vec<Column> = names.iter().map(|n| Column::plain(n)).collect();
    let mut t = Table::new(cols);
    for it in items {
        if let Value::Record(f) = it {
            let row: Vec<Value> = names
                .iter()
                .map(|n| {
                    f.iter()
                        .find(|(k, _)| k == n)
                        .map(|(_, v)| v.clone())
                        .unwrap_or(Value::Null)
                })
                .collect();
            t.rows.push(row);
        }
    }
    t
}

/// Any value as a table (records become one row, scalars one `value` cell).
pub fn to_table(v: Value) -> Table {
    match v {
        Value::Table(t) => t,
        Value::Record(f) => {
            let cols: Vec<Column> = f.iter().map(|(k, _)| Column::plain(k)).collect();
            let row: Vec<Value> = f.into_iter().map(|(_, x)| x).collect();
            Table {
                cols,
                rows: vec![row],
                notes: Vec::new(),
            }
        }
        Value::List(items) => {
            if !items.is_empty() && items.iter().all(|i| matches!(i, Value::Record(_))) {
                records_to_table(items)
            } else {
                let mut t = Table::new(vec![Column::plain("value")]);
                for i in items {
                    t.rows.push(vec![i]);
                }
                t
            }
        }
        other => {
            let mut t = Table::new(vec![Column::plain("value")]);
            t.rows.push(vec![other]);
            t
        }
    }
}

pub fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Int(_) => "int",
        Value::Float(_) => "float",
        Value::Str(_) => "string",
        Value::Size(_) => "size",
        Value::Duration(_) => "duration",
        Value::List(_) => "list",
        Value::Record(_) => "record",
        Value::Table(_) => "table",
    }
}

// ------------------------------------------------------------- rendering

pub fn paint(color: bool, code: &str, s: &str) -> String {
    if color && code != "0" {
        format!("\x1b[{}m{}\x1b[0m", code, s)
    } else {
        s.to_string()
    }
}

pub fn bar(pct: f64, width: usize) -> String {
    let pct = pct.max(0.0).min(100.0);
    let filled = (((pct / 100.0) * width as f64).round() as usize).min(width);
    let code = if pct >= 90.0 {
        "1;31"
    } else if pct >= 75.0 {
        "1;33"
    } else {
        "1;32"
    };
    format!(
        "{}{}",
        paint(true, code, &"█".repeat(filled)),
        paint(true, "90", &"░".repeat(width - filled))
    )
}

/// Column heading: `pid` -> PID, `listening_on` -> "Listening on".
pub fn label(name: &str) -> String {
    const ACRONYMS: &[&str] = &[
        "pid", "ppid", "uid", "gid", "cpu", "mem", "rss", "os", "ip", "tty", "id", "rx", "tx",
    ];
    if ACRONYMS.contains(&name) {
        return name.to_uppercase();
    }
    if name == "iuse" {
        return "IUse".to_string();
    }
    let s = name.replace('_', " ");
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn column_label(c: &Column) -> String {
    let mut l = label(&c.name);
    if matches!(c.style, Style::Heat { .. }) {
        l.push('%');
    }
    l
}

fn cell_text(v: &Value, style: &Style) -> String {
    match (style, as_f64(v)) {
        (Style::Heat { .. }, Some(x)) => format!("{:.1}", x),
        _ => display(v),
    }
}

fn colorize(style: &Style, v: &Value, text: &str, color: bool) -> String {
    if !color {
        return text.to_string();
    }
    match style {
        Style::Plain => text.to_string(),
        Style::Heat { warn, crit, .. } => match as_f64(v) {
            Some(x) if x >= *crit => paint(true, "1;31", text),
            Some(x) if x >= *warn => paint(true, "1;33", text),
            _ => text.to_string(),
        },
        Style::Status => match display(v).as_str() {
            "up" | "local only" | "set" | "ok" => paint(true, "1;32", text),
            "down" | "NO PASSWORD" | "Z" | "crit" => paint(true, "1;31", text),
            "all interfaces" | "warn" => paint(true, "1;33", text),
            "unknown" => paint(true, "90", text),
            _ => text.to_string(),
        },
    }
}

fn render_table(t: &Table, color: bool) -> String {
    // Text that came from an external program: print the lines as they were.
    if t.cols.len() == 1 && t.cols[0].name == "line" {
        let mut s = String::new();
        for r in &t.rows {
            s.push_str(&display(&r[0]));
            s.push('\n');
        }
        return s;
    }
    let ncol = t.cols.len();
    let labels: Vec<String> = t.cols.iter().map(column_label).collect();
    let mut cells: Vec<Vec<String>> = Vec::new();
    for row in &t.rows {
        let mut line: Vec<String> = Vec::new();
        for (j, v) in row.iter().enumerate() {
            let mut s = cell_text(v, &t.cols[j].style);
            if color {
                s = truncate(&s, 80);
            }
            line.push(s);
        }
        cells.push(line);
    }
    let right: Vec<bool> = (0..ncol)
        .map(|j| {
            t.rows
                .iter()
                .find_map(|r| match &r[j] {
                    Value::Null => None,
                    v => Some(as_f64(v).is_some()),
                })
                .unwrap_or(false)
        })
        .collect();
    let bars: Vec<bool> = t
        .cols
        .iter()
        .map(|c| color && matches!(c.style, Style::Heat { bar: true, .. }))
        .collect();
    let widths: Vec<usize> = (0..ncol)
        .map(|j| {
            let mut w = labels[j].chars().count();
            for r in &cells {
                w = w.max(r[j].chars().count());
            }
            w
        })
        .collect();

    let mut out = String::new();

    // header
    for j in 0..ncol {
        if j > 0 {
            out.push_str("  ");
        }
        let text = &labels[j];
        let pad = widths[j].saturating_sub(text.chars().count());
        let last = j == ncol - 1;
        let cell = if right[j] {
            format!("{}{}", " ".repeat(pad), text)
        } else if last && !bars[j] {
            text.clone()
        } else {
            format!("{}{}", text, " ".repeat(pad))
        };
        out.push_str(&paint(color, "1;37", &cell));
        if bars[j] {
            out.push_str(&" ".repeat(21));
        }
    }
    out.push('\n');

    if t.rows.is_empty() {
        if color {
            out.push_str(&paint(true, "90", "(no rows)"));
            out.push('\n');
        }
        return out;
    }

    for (i, row) in cells.iter().enumerate() {
        for j in 0..ncol {
            if j > 0 {
                out.push_str("  ");
            }
            let text = &row[j];
            let pad = widths[j].saturating_sub(text.chars().count());
            let last = j == ncol - 1;
            let cell = if right[j] {
                format!("{}{}", " ".repeat(pad), text)
            } else if last && !bars[j] {
                text.clone()
            } else {
                format!("{}{}", text, " ".repeat(pad))
            };
            out.push_str(&colorize(&t.cols[j].style, &t.rows[i][j], &cell, color));
            if bars[j] {
                out.push(' ');
                out.push_str(&bar(as_f64(&t.rows[i][j]).unwrap_or(0.0), 20));
            }
        }
        out.push('\n');
    }
    if color {
        for n in &t.notes {
            let code = if n.starts_with('!') { "1;31" } else { "90" };
            out.push_str(&paint(true, code, n));
            out.push('\n');
        }
    }
    out
}

fn field<'a>(f: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
    for (k, v) in f {
        if k == key {
            return Some(v);
        }
    }
    None
}

/// A record shaped {used, total, percent} is shown as "1.2G / 7.8G (15%)".
fn usage_text(v: &Value, color: bool) -> Option<String> {
    if let Value::Record(f) = v {
        let used = field(f, "used").and_then(as_f64)?;
        let total = field(f, "total").and_then(as_f64)?;
        let pct = field(f, "percent").and_then(as_f64)?;
        if total <= 0.0 {
            return Some("none".to_string());
        }
        let mut s = format!(
            "{} / {} ({:.0}%)",
            human_size(used as u64),
            human_size(total as u64),
            pct
        );
        if color {
            s.push(' ');
            s.push_str(&bar(pct, 20));
        }
        return Some(s);
    }
    None
}

fn render_record(f: &[(String, Value)], color: bool) -> String {
    let labels: Vec<String> = f.iter().map(|(k, _)| label(k)).collect();
    let w = labels.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    let mut out = String::new();
    for ((_, v), lab) in f.iter().zip(labels.iter()) {
        let padded = format!("{:<w$}", lab, w = w);
        let text = usage_text(v, color).unwrap_or_else(|| display(v));
        out.push_str(&paint(color, "1;36", &padded));
        out.push_str("  ");
        out.push_str(&text);
        out.push('\n');
    }
    out
}

/// Renders a value for output. `color == false` is the plain form used for
/// pipes and files and never contains escape sequences.
pub fn render(v: &Value, color: bool) -> String {
    match v {
        Value::Null => String::new(),
        Value::Table(t) => render_table(t, color),
        Value::Record(f) => render_record(f, color),
        Value::List(items) => {
            let mut s = String::new();
            for it in items {
                s.push_str(&display(it));
                s.push('\n');
            }
            s
        }
        Value::Str(s) => {
            let mut o = s.clone();
            if !o.ends_with('\n') {
                o.push('\n');
            }
            o
        }
        other => format!("{}\n", display(other)),
    }
}

// ------------------------------------------------------------------ JSON

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn json_number(f: f64) -> String {
    if f.is_finite() {
        format!("{}", f)
    } else {
        "null".to_string()
    }
}

fn json_value(v: &Value, pretty: bool, level: usize) -> String {
    let nl = |lvl: usize| {
        if pretty {
            format!("\n{}", "  ".repeat(lvl))
        } else {
            String::new()
        }
    };
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => json_number(*f),
        Value::Size(s) => s.to_string(),
        Value::Duration(d) => json_number(*d),
        Value::Str(s) => json_str(s),
        Value::List(items) => {
            if items.is_empty() {
                return "[]".to_string();
            }
            let parts: Vec<String> = items
                .iter()
                .map(|x| format!("{}{}", nl(level + 1), json_value(x, pretty, level + 1)))
                .collect();
            format!("[{}{}]", parts.join(","), nl(level))
        }
        Value::Record(f) => {
            if f.is_empty() {
                return "{}".to_string();
            }
            let sep = if pretty { ": " } else { ":" };
            let parts: Vec<String> = f
                .iter()
                .map(|(k, x)| {
                    format!(
                        "{}{}{}{}",
                        nl(level + 1),
                        json_str(k),
                        sep,
                        json_value(x, pretty, level + 1)
                    )
                })
                .collect();
            format!("{{{}{}}}", parts.join(","), nl(level))
        }
        Value::Table(t) => {
            let records: Vec<Value> = t
                .rows
                .iter()
                .map(|r| {
                    Value::Record(
                        t.cols
                            .iter()
                            .zip(r.iter())
                            .map(|(c, x)| (c.name.clone(), x.clone()))
                            .collect(),
                    )
                })
                .collect();
            json_value(&Value::List(records), pretty, level)
        }
    }
}

pub fn to_json(v: &Value, pretty: bool) -> String {
    json_value(v, pretty, 0)
}

struct JsonParser {
    c: Vec<char>,
    i: usize,
}

impl JsonParser {
    fn ws(&mut self) {
        while self.i < self.c.len() && self.c[self.i].is_whitespace() {
            self.i += 1;
        }
    }

    fn value(&mut self) -> Result<Value, String> {
        self.ws();
        if self.i >= self.c.len() {
            return Err("unexpected end of JSON".to_string());
        }
        match self.c[self.i] {
            '{' => self.object(),
            '[' => self.array(),
            '"' => Ok(Value::Str(self.string()?)),
            't' => self.lit("true", Value::Bool(true)),
            'f' => self.lit("false", Value::Bool(false)),
            'n' => self.lit("null", Value::Null),
            c if c == '-' || c.is_ascii_digit() => self.number(),
            c => Err(format!("unexpected '{}' at position {}", c, self.i)),
        }
    }

    fn lit(&mut self, word: &str, v: Value) -> Result<Value, String> {
        let w: Vec<char> = word.chars().collect();
        if self.c[self.i..].starts_with(&w) {
            self.i += w.len();
            Ok(v)
        } else {
            Err(format!("invalid literal at position {}", self.i))
        }
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.i;
        while self.i < self.c.len() && "+-0123456789.eE".contains(self.c[self.i]) {
            self.i += 1;
        }
        let s: String = self.c[start..self.i].iter().collect();
        if s.contains('.') || s.contains('e') || s.contains('E') {
            s.parse::<f64>()
                .map(Value::Float)
                .map_err(|_| format!("bad number '{}'", s))
        } else {
            match s.parse::<i64>() {
                Ok(n) => Ok(Value::Int(n)),
                Err(_) => s
                    .parse::<f64>()
                    .map(Value::Float)
                    .map_err(|_| format!("bad number '{}'", s)),
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        if self.i + 4 > self.c.len() {
            return Err("truncated \\u escape".to_string());
        }
        let s: String = self.c[self.i..self.i + 4].iter().collect();
        self.i += 4;
        u32::from_str_radix(&s, 16).map_err(|_| format!("bad \\u escape '{}'", s))
    }

    fn string(&mut self) -> Result<String, String> {
        self.i += 1; // opening quote
        let mut out = String::new();
        loop {
            if self.i >= self.c.len() {
                return Err("unterminated string".to_string());
            }
            let ch = self.c[self.i];
            self.i += 1;
            match ch {
                '"' => return Ok(out),
                '\\' => {
                    if self.i >= self.c.len() {
                        return Err("unterminated escape".to_string());
                    }
                    let e = self.c[self.i];
                    self.i += 1;
                    match e {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{8}'),
                        'f' => out.push('\u{c}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp)
                                && self.i + 1 < self.c.len()
                                && self.c[self.i] == '\\'
                                && self.c[self.i + 1] == 'u'
                            {
                                self.i += 2;
                                let low = self.hex4()?;
                                if (0xDC00..0xE000).contains(&low) {
                                    cp = 0x10000 + ((cp - 0xD800) << 10) + (low - 0xDC00);
                                }
                            }
                            out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                        }
                        other => return Err(format!("bad escape '\\{}'", other)),
                    }
                }
                c => out.push(c),
            }
        }
    }

    fn array(&mut self) -> Result<Value, String> {
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.i < self.c.len() && self.c[self.i] == ']' {
            self.i += 1;
            return Ok(Value::List(items));
        }
        loop {
            items.push(self.value()?);
            self.ws();
            if self.i >= self.c.len() {
                return Err("unterminated array".to_string());
            }
            match self.c[self.i] {
                ',' => self.i += 1,
                ']' => {
                    self.i += 1;
                    return Ok(Value::List(items));
                }
                c => return Err(format!("expected ',' or ']' but found '{}'", c)),
            }
        }
    }

    fn object(&mut self) -> Result<Value, String> {
        self.i += 1;
        let mut fields: Vec<(String, Value)> = Vec::new();
        self.ws();
        if self.i < self.c.len() && self.c[self.i] == '}' {
            self.i += 1;
            return Ok(Value::Record(fields));
        }
        loop {
            self.ws();
            if self.i >= self.c.len() || self.c[self.i] != '"' {
                return Err("expected a string key in object".to_string());
            }
            let key = self.string()?;
            self.ws();
            if self.i >= self.c.len() || self.c[self.i] != ':' {
                return Err("expected ':' after object key".to_string());
            }
            self.i += 1;
            let val = self.value()?;
            fields.push((key, val));
            self.ws();
            if self.i >= self.c.len() {
                return Err("unterminated object".to_string());
            }
            match self.c[self.i] {
                ',' => self.i += 1,
                '}' => {
                    self.i += 1;
                    return Ok(Value::Record(fields));
                }
                c => return Err(format!("expected ',' or '}}' but found '{}'", c)),
            }
        }
    }
}

/// Parses JSON. An array of objects becomes a table.
pub fn from_json(text: &str) -> Result<Value, String> {
    let mut p = JsonParser {
        c: text.chars().collect(),
        i: 0,
    };
    let v = p.value()?;
    p.ws();
    if p.i < p.c.len() {
        return Err(format!("unexpected trailing data at position {}", p.i));
    }
    Ok(match v {
        Value::List(items)
            if !items.is_empty() && items.iter().all(|i| matches!(i, Value::Record(_))) =>
        {
            Value::Table(records_to_table(items))
        }
        other => other,
    })
}

// ------------------------------------------------------------------- CSV

fn csv_cell(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

pub fn to_csv(v: &Value) -> String {
    let t = to_table(v.clone());
    let mut out = String::new();
    let header: Vec<String> = t.cols.iter().map(|c| csv_cell(&c.name)).collect();
    out.push_str(&header.join(","));
    out.push('\n');
    for r in &t.rows {
        let cells: Vec<String> = r.iter().map(|x| csv_cell(&raw(x))).collect();
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Table {
        let mut t = Table::new(vec![
            Column::plain("host"),
            Column::plain("cpu"),
            Column::plain("up"),
        ]);
        t.rows.push(vec![
            Value::Str("web1".into()),
            Value::Float(12.5),
            Value::Bool(true),
        ]);
        t.rows.push(vec![
            Value::Str("db1".into()),
            Value::Float(55.0),
            Value::Bool(false),
        ]);
        t
    }

    #[test]
    fn labels() {
        assert_eq!(label("pid"), "PID");
        assert_eq!(label("filesystem"), "Filesystem");
        assert_eq!(label("listening_on"), "Listening on");
        assert_eq!(label("iuse"), "IUse");
    }

    #[test]
    fn plain_table_has_no_escapes_and_aligns_numbers() {
        let s = render(&Value::Table(sample()), false);
        assert!(!s.contains('\x1b'));
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("Host"));
        assert!(lines[1].starts_with("web1"));
    }

    #[test]
    fn text_table_renders_as_raw_lines() {
        let v = text_table("a\nb\n");
        assert_eq!(render(&v, false), "a\nb\n");
    }

    #[test]
    fn record_renders_key_value_lines() {
        let v = Value::Record(vec![
            ("host".to_string(), Value::Str("box".to_string())),
            ("memory".to_string(), Value::Size(2048)),
        ]);
        let s = render(&v, false);
        assert!(s.starts_with("Host"));
        assert!(s.contains("2.0K"));
    }

    #[test]
    fn json_roundtrip_table() {
        let v = Value::Table(sample());
        let text = to_json(&v, false);
        assert_eq!(
            text,
            "[{\"host\":\"web1\",\"cpu\":12.5,\"up\":true},{\"host\":\"db1\",\"cpu\":55,\"up\":false}]"
        );
        let back = from_json(&text).unwrap();
        match back {
            Value::Table(t) => {
                assert_eq!(t.rows.len(), 2);
                assert_eq!(t.cols[0].name, "host");
            }
            _ => panic!("expected a table"),
        }
    }

    #[test]
    fn json_strings_escape_and_unescape() {
        let v = from_json("\"a\\tb\\u0041\\n\"").unwrap();
        assert_eq!(v, Value::Str("a\tbA\n".to_string()));
        assert_eq!(to_json(&v, false), "\"a\\tbA\\n\"");
    }

    #[test]
    fn json_errors() {
        assert!(from_json("nope").is_err());
        assert!(from_json("[1,2").is_err());
        assert!(from_json("{\"a\":1} extra").is_err());
    }

    #[test]
    fn json_pretty_is_indented() {
        let v = from_json("{\"a\":[1,2]}").unwrap();
        let p = to_json(&v, true);
        assert!(p.contains("\n  \"a\": ["));
    }

    #[test]
    fn csv_quotes_when_needed() {
        let mut t = Table::new(vec![Column::plain("a"), Column::plain("b")]);
        t.rows
            .push(vec![Value::Str("x,y".into()), Value::Str("q\"r".into())]);
        assert_eq!(to_csv(&Value::Table(t)), "a,b\n\"x,y\",\"q\"\"r\"\n");
    }

    #[test]
    fn comparison_is_numeric_for_numbers() {
        assert_eq!(compare(&Value::Int(9), &Value::Float(10.0)), Ordering::Less);
        assert_eq!(compare(&Value::Size(2048), &Value::Int(1024)), Ordering::Greater);
        assert_eq!(
            compare(&Value::Str("a".into()), &Value::Str("b".into())),
            Ordering::Less
        );
    }

    #[test]
    fn float_display_is_trimmed() {
        assert_eq!(display(&Value::Float(71.0)), "71");
        assert_eq!(display(&Value::Float(0.5)), "0.5");
        assert_eq!(display(&Value::Float(35.45)), "35.45");
    }
}
