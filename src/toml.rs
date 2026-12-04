//! A deliberately small TOML-subset reader (no external crate).
//!
//! Supported: `# comments`, `[table]` headers, `key = value` where value is a
//! "string", true/false, an integer, or an array of strings (which may span
//! several lines). That is all nyxsh's policy file needs. Keys come back as
//! flat names: `[edit]` + `protected` -> "edit.protected".

#[derive(Debug, Clone, PartialEq)]
pub enum TomlValue {
    Str(String),
    Bool(bool),
    Int(i64),
    List(Vec<String>),
}

/// Removes a trailing `# comment`, ignoring `#` inside strings.
fn strip_comment(line: &str) -> String {
    let mut out = String::new();
    let mut in_str = false;
    let mut esc = false;
    for c in line.chars() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if c == '#' {
            break;
        } else {
            out.push(c);
        }
    }
    out
}

fn brackets_balanced(s: &str) -> bool {
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for c in s.chars() {
        if in_str {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
        } else if c == '[' {
            depth += 1;
        } else if c == ']' {
            depth -= 1;
        }
    }
    depth <= 0
}

/// Parses a "quoted string" at the start of `s`; returns it and the rest.
fn parse_string(s: &str) -> Result<(String, &str), String> {
    let mut chars = s.char_indices();
    match chars.next() {
        Some((_, '"')) => {}
        _ => return Err("expected a quoted string".to_string()),
    }
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Ok((out, &s[i + 1..])),
            '\\' => match chars.next() {
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                Some((_, '"')) => out.push('"'),
                Some((_, '\\')) => out.push('\\'),
                Some((_, o)) => return Err(format!("unsupported escape \\{}", o)),
                None => return Err("unterminated string".to_string()),
            },
            other => out.push(other),
        }
    }
    Err("unterminated string".to_string())
}

fn parse_value(raw: &str) -> Result<TomlValue, String> {
    let raw = raw.trim();
    if raw.starts_with('"') {
        let (s, rest) = parse_string(raw)?;
        if !rest.trim().is_empty() {
            return Err("unexpected text after the string".to_string());
        }
        return Ok(TomlValue::Str(s));
    }
    if raw == "true" {
        return Ok(TomlValue::Bool(true));
    }
    if raw == "false" {
        return Ok(TomlValue::Bool(false));
    }
    if raw.starts_with('[') {
        if !raw.ends_with(']') {
            return Err("unterminated array".to_string());
        }
        let mut inner = raw[1..raw.len() - 1].trim();
        let mut items: Vec<String> = Vec::new();
        while !inner.is_empty() {
            let (s, rest) = parse_string(inner)?;
            items.push(s);
            let rest = rest.trim_start();
            if rest.is_empty() {
                break;
            }
            match rest.strip_prefix(',') {
                Some(r) => inner = r.trim_start(),
                None => return Err("expected ',' between array items".to_string()),
            }
        }
        return Ok(TomlValue::List(items));
    }
    raw.parse::<i64>()
        .map(TomlValue::Int)
        .map_err(|_| format!("cannot understand the value '{}'", raw))
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// Parses the text into ordered (flat key, value) pairs.
pub fn parse(text: &str) -> Result<Vec<(String, TomlValue)>, String> {
    let mut out: Vec<(String, TomlValue)> = Vec::new();
    let mut section = String::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let lineno = i + 1;
        let line = strip_comment(lines[i]).trim().to_string();
        i += 1;
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && !line.contains('=') {
            if line.starts_with("[[") || !line.ends_with(']') {
                return Err(format!("line {}: unsupported or malformed table header", lineno));
            }
            let name = line[1..line.len() - 1].trim().to_string();
            if !valid_name(&name) {
                return Err(format!("line {}: bad table name '{}'", lineno, name));
            }
            section = name;
            continue;
        }
        let (k, v) = match line.split_once('=') {
            Some((k, v)) => (k.trim().to_string(), v.trim().to_string()),
            None => return Err(format!("line {}: expected key = value", lineno)),
        };
        if !valid_name(&k) {
            return Err(format!("line {}: bad key '{}'", lineno, k));
        }
        let mut value = v;
        while value.starts_with('[') && !brackets_balanced(&value) {
            if i >= lines.len() {
                return Err(format!("line {}: unterminated array", lineno));
            }
            value.push(' ');
            value.push_str(strip_comment(lines[i]).trim());
            i += 1;
        }
        let tv = parse_value(&value).map_err(|e| format!("line {}: {}", lineno, e))?;
        let full = if section.is_empty() {
            k
        } else {
            format!("{}.{}", section, k)
        };
        out.push((full, tv));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(pairs: &'a [(String, TomlValue)], k: &str) -> Option<&'a TomlValue> {
        pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v)
    }

    #[test]
    fn parses_tables_strings_bools_ints_and_arrays() {
        let text = "# policy\nenvironment = \"prod\"  # trailing comment\n\n[edit]\nprotected = [\"/etc/shadow\", \"/boot\"]\nrequire_validator = true\nlimit = 42\n";
        let p = parse(text).unwrap();
        assert_eq!(get(&p, "environment"), Some(&TomlValue::Str("prod".to_string())));
        assert_eq!(
            get(&p, "edit.protected"),
            Some(&TomlValue::List(vec!["/etc/shadow".to_string(), "/boot".to_string()]))
        );
        assert_eq!(get(&p, "edit.require_validator"), Some(&TomlValue::Bool(true)));
        assert_eq!(get(&p, "edit.limit"), Some(&TomlValue::Int(42)));
    }

    #[test]
    fn arrays_can_span_lines_and_have_trailing_commas() {
        let text = "[safety]\nprotected = [\n  \"/srv/data\",   # keep\n  \"/srv/db\",\n]\n";
        let p = parse(text).unwrap();
        assert_eq!(
            get(&p, "safety.protected"),
            Some(&TomlValue::List(vec!["/srv/data".to_string(), "/srv/db".to_string()]))
        );
    }

    #[test]
    fn hash_inside_a_string_is_not_a_comment() {
        let p = parse("name = \"a#b\"\n").unwrap();
        assert_eq!(get(&p, "name"), Some(&TomlValue::Str("a#b".to_string())));
    }

    #[test]
    fn string_escapes() {
        let p = parse("s = \"a\\\"b\\\\c\\n\"\n").unwrap();
        assert_eq!(get(&p, "s"), Some(&TomlValue::Str("a\"b\\c\n".to_string())));
    }

    #[test]
    fn empty_array_and_empty_file() {
        assert_eq!(get(&parse("x = []\n").unwrap(), "x"), Some(&TomlValue::List(vec![])));
        assert!(parse("").unwrap().is_empty());
        assert!(parse("# only a comment\n").unwrap().is_empty());
    }

    #[test]
    fn errors_name_the_line() {
        let e = parse("ok = 1\nbroken line\n").unwrap_err();
        assert!(e.contains("line 2"), "{}", e);
        assert!(parse("x = \"open\n").is_err());
        assert!(parse("x = [\"a\" \"b\"]\n").is_err());
        assert!(parse("[[array.table]]\n").is_err());
        assert!(parse("x = nonsense\n").is_err());
        assert!(parse("bad key = 1\n").is_err());
        assert!(parse("x = [\"a\"\n").is_err());
    }
}
