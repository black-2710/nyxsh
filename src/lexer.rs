//! Tokeniser: turns one line of text into tokens.
//!
//! Words keep their quoting information so the expander can later decide what
//! to split, glob or expand. Supported: '...' "..." \x escapes, $VAR, ${VAR},
//! $?, $$, $(cmd), # comments, and the operators | || && & ; < > >> 2> 2>> 2>&1 &>

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    /// Literal text. `quoted` literals are never globbed or tilde-expanded.
    Lit { s: String, quoted: bool },
    /// `$NAME`, `${NAME}`, `$?`, `$$`, `$1` ...
    Var { name: String, quoted: bool },
    /// `$(command)`
    Sub { cmd: String, quoted: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Word {
    pub parts: Vec<Part>,
    /// True if any quote character was used (so `""` still yields an empty argument).
    pub has_quotes: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirOp {
    In,
    Out,
    Append,
    ErrOut,
    ErrAppend,
    ErrToOut,
    BothOut,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Word(Word),
    Pipe,
    And,
    Or,
    Semi,
    Amp,
    Redir(RedirOp),
}

struct WordBuilder {
    parts: Vec<Part>,
    lit: String,
    lit_quoted: bool,
    has_quotes: bool,
    active: bool,
}

impl WordBuilder {
    fn new() -> Self {
        WordBuilder {
            parts: Vec::new(),
            lit: String::new(),
            lit_quoted: false,
            has_quotes: false,
            active: false,
        }
    }

    fn flush_lit(&mut self) {
        if !self.lit.is_empty() {
            let s = std::mem::take(&mut self.lit);
            self.parts.push(Part::Lit {
                s,
                quoted: self.lit_quoted,
            });
        }
    }

    fn push_char(&mut self, c: char, quoted: bool) {
        if !self.lit.is_empty() && self.lit_quoted != quoted {
            self.flush_lit();
        }
        self.lit_quoted = quoted;
        self.lit.push(c);
        self.active = true;
    }

    fn push_part(&mut self, p: Part) {
        self.flush_lit();
        self.parts.push(p);
        self.active = true;
    }

    fn mark_quote(&mut self) {
        self.has_quotes = true;
        self.active = true;
    }

    fn take(&mut self) -> Option<Word> {
        if !self.active {
            return None;
        }
        self.flush_lit();
        let w = Word {
            parts: std::mem::take(&mut self.parts),
            has_quotes: self.has_quotes,
        };
        self.has_quotes = false;
        self.active = false;
        Some(w)
    }
}

fn flush(wb: &mut WordBuilder, toks: &mut Vec<Token>) {
    if let Some(w) = wb.take() {
        toks.push(Token::Word(w));
    }
}

/// Handles a `$` at index `i`; returns the index after the consumed text.
fn lex_dollar(
    chars: &[char],
    i: usize,
    quoted: bool,
    wb: &mut WordBuilder,
) -> Result<usize, String> {
    let n = chars.len();
    let next = if i + 1 < n { Some(chars[i + 1]) } else { None };
    match next {
        Some('?') => {
            wb.push_part(Part::Var {
                name: "?".to_string(),
                quoted,
            });
            Ok(i + 2)
        }
        Some('$') => {
            wb.push_part(Part::Var {
                name: "$".to_string(),
                quoted,
            });
            Ok(i + 2)
        }
        Some('{') => {
            let mut j = i + 2;
            while j < n && chars[j] != '}' {
                j += 1;
            }
            if j >= n {
                return Err("unterminated ${...}".to_string());
            }
            let name: String = chars[i + 2..j].iter().collect();
            if name.is_empty() {
                return Err("bad substitution: empty ${}".to_string());
            }
            wb.push_part(Part::Var { name, quoted });
            Ok(j + 1)
        }
        Some('(') => {
            let mut depth = 1;
            let mut j = i + 2;
            while j < n && depth > 0 {
                match chars[j] {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth != 0 {
                return Err("unterminated $(...)".to_string());
            }
            let cmd: String = chars[i + 2..j - 1].iter().collect();
            wb.push_part(Part::Sub { cmd, quoted });
            Ok(j)
        }
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => {
            let mut j = i + 1;
            if c.is_ascii_digit() {
                j += 1; // positional parameter: a single digit
            } else {
                while j < n && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
            }
            let name: String = chars[i + 1..j].iter().collect();
            wb.push_part(Part::Var { name, quoted });
            Ok(j)
        }
        _ => {
            wb.push_char('$', quoted);
            Ok(i + 1)
        }
    }
}

pub fn lex(input: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut toks: Vec<Token> = Vec::new();
    let mut wb = WordBuilder::new();

    while i < n {
        let c = chars[i];
        match c {
            ' ' | '\t' | '\r' => {
                flush(&mut wb, &mut toks);
                i += 1;
            }
            '\n' => {
                flush(&mut wb, &mut toks);
                toks.push(Token::Semi);
                i += 1;
            }
            '#' if !wb.active => {
                while i < n && chars[i] != '\n' {
                    i += 1;
                }
            }
            '\\' => {
                if i + 1 < n {
                    if chars[i + 1] == '\n' {
                        i += 2;
                    } else {
                        wb.push_char(chars[i + 1], true);
                        i += 2;
                    }
                } else {
                    i += 1;
                }
            }
            '\'' => {
                wb.mark_quote();
                i += 1;
                let mut closed = false;
                while i < n {
                    if chars[i] == '\'' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    wb.push_char(chars[i], true);
                    i += 1;
                }
                if !closed {
                    return Err("unterminated single quote".to_string());
                }
            }
            '"' => {
                wb.mark_quote();
                i += 1;
                let mut closed = false;
                while i < n {
                    let ch = chars[i];
                    if ch == '"' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    if ch == '\\' && i + 1 < n && matches!(chars[i + 1], '$' | '`' | '"' | '\\') {
                        wb.push_char(chars[i + 1], true);
                        i += 2;
                        continue;
                    }
                    if ch == '\\' && i + 1 < n && chars[i + 1] == '\n' {
                        i += 2;
                        continue;
                    }
                    if ch == '$' {
                        i = lex_dollar(&chars, i, true, &mut wb)?;
                        continue;
                    }
                    wb.push_char(ch, true);
                    i += 1;
                }
                if !closed {
                    return Err("unterminated double quote".to_string());
                }
            }
            '$' => {
                i = lex_dollar(&chars, i, false, &mut wb)?;
            }
            '|' => {
                flush(&mut wb, &mut toks);
                if i + 1 < n && chars[i + 1] == '|' {
                    toks.push(Token::Or);
                    i += 2;
                } else {
                    toks.push(Token::Pipe);
                    i += 1;
                }
            }
            '&' => {
                flush(&mut wb, &mut toks);
                if i + 1 < n && chars[i + 1] == '&' {
                    toks.push(Token::And);
                    i += 2;
                } else if i + 1 < n && chars[i + 1] == '>' {
                    toks.push(Token::Redir(RedirOp::BothOut));
                    i += 2;
                } else {
                    toks.push(Token::Amp);
                    i += 1;
                }
            }
            ';' => {
                flush(&mut wb, &mut toks);
                toks.push(Token::Semi);
                i += 1;
            }
            '<' => {
                flush(&mut wb, &mut toks);
                toks.push(Token::Redir(RedirOp::In));
                i += 1;
            }
            '>' => {
                flush(&mut wb, &mut toks);
                if i + 1 < n && chars[i + 1] == '>' {
                    toks.push(Token::Redir(RedirOp::Append));
                    i += 2;
                } else {
                    toks.push(Token::Redir(RedirOp::Out));
                    i += 1;
                }
            }
            '2' if !wb.active && i + 1 < n && chars[i + 1] == '>' => {
                if i + 2 < n && chars[i + 2] == '>' {
                    toks.push(Token::Redir(RedirOp::ErrAppend));
                    i += 3;
                } else if i + 3 < n && chars[i + 2] == '&' && chars[i + 3] == '1' {
                    toks.push(Token::Redir(RedirOp::ErrToOut));
                    i += 4;
                } else {
                    toks.push(Token::Redir(RedirOp::ErrOut));
                    i += 2;
                }
            }
            _ => {
                wb.push_char(c, false);
                i += 1;
            }
        }
    }
    flush(&mut wb, &mut toks);
    Ok(toks)
}

pub fn is_valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// If the word is a single unquoted literal, return its text.
pub fn plain_literal(w: &Word) -> Option<String> {
    if w.parts.len() == 1 {
        if let Part::Lit { s, quoted: false } = &w.parts[0] {
            return Some(s.clone());
        }
    }
    None
}

/// Splits `NAME=value` words into (name, value-word).
pub fn split_assignment(w: &Word) -> Option<(String, Word)> {
    if let Some(Part::Lit { s, quoted: false }) = w.parts.first() {
        if let Some(eq) = s.find('=') {
            let name = &s[..eq];
            if is_valid_name(name) {
                let mut parts = Vec::new();
                let rest = &s[eq + 1..];
                if !rest.is_empty() {
                    parts.push(Part::Lit {
                        s: rest.to_string(),
                        quoted: false,
                    });
                }
                parts.extend(w.parts[1..].iter().cloned());
                return Some((
                    name.to_string(),
                    Word {
                        parts,
                        has_quotes: w.has_quotes,
                    },
                ));
            }
        }
    }
    None
}

/// Replaces aliases at command position (single level, no recursion).
pub fn expand_aliases(
    tokens: Vec<Token>,
    aliases: &BTreeMap<String, String>,
) -> Result<Vec<Token>, String> {
    if aliases.is_empty() {
        return Ok(tokens);
    }
    let mut out: Vec<Token> = Vec::with_capacity(tokens.len());
    let mut cmd_pos = true;
    for t in tokens {
        let mut replacement: Option<Vec<Token>> = None;
        let mut next_cmd_pos = cmd_pos;
        match &t {
            Token::Word(w) => {
                if cmd_pos && split_assignment(w).is_none() {
                    if let Some(name) = plain_literal(w) {
                        if let Some(val) = aliases.get(&name) {
                            replacement = Some(lex(val)?);
                        }
                    }
                    next_cmd_pos = false;
                }
            }
            Token::Pipe | Token::And | Token::Or | Token::Semi | Token::Amp => {
                next_cmd_pos = true;
            }
            Token::Redir(_) => {}
        }
        match replacement {
            Some(r) => out.extend(r),
            None => out.push(t),
        }
        cmd_pos = next_cmd_pos;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_pipeline() {
        let t = lex("echo hi | grep h").unwrap();
        assert_eq!(t.len(), 5);
        assert!(matches!(t[2], Token::Pipe));
    }

    #[test]
    fn quotes_group_words() {
        let t = lex("echo 'a b' \"c d\"").unwrap();
        assert_eq!(t.len(), 3);
    }

    #[test]
    fn redirections() {
        let t = lex("ls > out 2>&1").unwrap();
        assert!(t.contains(&Token::Redir(RedirOp::Out)));
        assert!(t.contains(&Token::Redir(RedirOp::ErrToOut)));
    }

    #[test]
    fn unterminated_quote_is_error() {
        assert!(lex("echo 'x").is_err());
        assert!(lex("echo \"x").is_err());
    }

    #[test]
    fn comments_are_skipped() {
        assert_eq!(lex("echo hi # comment").unwrap().len(), 2);
    }

    #[test]
    fn detects_assignment() {
        let t = lex("FOO=bar").unwrap();
        match &t[0] {
            Token::Word(w) => assert!(split_assignment(w).is_some()),
            _ => panic!("expected word"),
        }
    }

    #[test]
    fn command_substitution_is_one_part() {
        let t = lex("echo $(whoami)").unwrap();
        match &t[1] {
            Token::Word(w) => assert!(matches!(w.parts[0], Part::Sub { .. })),
            _ => panic!("expected word"),
        }
    }

    #[test]
    fn alias_expansion_at_command_position() {
        let mut a = BTreeMap::new();
        a.insert("ll".to_string(), "ls -la".to_string());
        let t = expand_aliases(lex("ll /tmp").unwrap(), &a).unwrap();
        assert_eq!(t.len(), 3);
    }
}
