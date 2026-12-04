//! Parser: tokens -> list of and-or chains of pipelines of simple commands.
//!
//! list     := andor ((';' | '&') andor)* [';' | '&']
//! andor    := pipeline (('&&' | '||') pipeline)*
//! pipeline := ['!'] command ('|' command)*
//! command  := (word | redirection)+

use crate::lexer::{self, RedirOp, Token, Word};

#[derive(Debug, Clone)]
pub struct Redir {
    pub op: RedirOp,
    pub target: Option<Word>,
}

#[derive(Debug, Clone)]
pub struct SimpleCommand {
    pub words: Vec<Word>,
    pub redirs: Vec<Redir>,
}

#[derive(Debug, Clone)]
pub struct Pipeline {
    pub cmds: Vec<SimpleCommand>,
    pub negate: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connector {
    And,
    Or,
}

#[derive(Debug, Clone)]
pub struct AndOr {
    pub first: Pipeline,
    pub rest: Vec<(Connector, Pipeline)>,
    pub background: bool,
}

pub type List = Vec<AndOr>;

struct Parser {
    toks: Vec<Token>,
    pos: usize,
}

fn describe(t: &Token) -> String {
    match t {
        Token::Word(_) => "word".to_string(),
        Token::Pipe => "`|'".to_string(),
        Token::And => "`&&'".to_string(),
        Token::Or => "`||'".to_string(),
        Token::Semi => "`;'".to_string(),
        Token::Amp => "`&'".to_string(),
        Token::Redir(_) => "redirection".to_string(),
    }
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.toks.get(self.pos)
    }

    fn eof(&self) -> bool {
        self.pos >= self.toks.len()
    }

    fn skip_semis(&mut self) {
        while let Some(Token::Semi) = self.peek() {
            self.pos += 1;
        }
    }

    fn parse_command(&mut self) -> Result<SimpleCommand, String> {
        let mut words = Vec::new();
        let mut redirs = Vec::new();
        loop {
            match self.peek().cloned() {
                Some(Token::Word(w)) => {
                    words.push(w);
                    self.pos += 1;
                }
                Some(Token::Redir(op)) => {
                    self.pos += 1;
                    if op == RedirOp::ErrToOut {
                        redirs.push(Redir { op, target: None });
                    } else {
                        match self.peek().cloned() {
                            Some(Token::Word(w)) => {
                                self.pos += 1;
                                redirs.push(Redir {
                                    op,
                                    target: Some(w),
                                });
                            }
                            _ => {
                                return Err(
                                    "syntax error: expected a file name after redirection"
                                        .to_string(),
                                )
                            }
                        }
                    }
                }
                _ => break,
            }
        }
        if words.is_empty() && redirs.is_empty() {
            return Err(match self.peek() {
                Some(t) => format!("syntax error near unexpected token {}", describe(t)),
                None => "syntax error: unexpected end of input".to_string(),
            });
        }
        Ok(SimpleCommand { words, redirs })
    }

    fn parse_pipeline(&mut self) -> Result<Pipeline, String> {
        let mut negate = false;
        if let Some(Token::Word(w)) = self.peek() {
            if lexer::plain_literal(w).as_deref() == Some("!") {
                negate = true;
            }
        }
        if negate {
            self.pos += 1;
        }
        let mut cmds = vec![self.parse_command()?];
        while let Some(Token::Pipe) = self.peek() {
            self.pos += 1;
            cmds.push(self.parse_command()?);
        }
        Ok(Pipeline { cmds, negate })
    }

    fn parse_andor(&mut self) -> Result<AndOr, String> {
        let first = self.parse_pipeline()?;
        let mut rest = Vec::new();
        loop {
            let conn = match self.peek() {
                Some(Token::And) => Connector::And,
                Some(Token::Or) => Connector::Or,
                _ => break,
            };
            self.pos += 1;
            rest.push((conn, self.parse_pipeline()?));
        }
        Ok(AndOr {
            first,
            rest,
            background: false,
        })
    }
}

pub fn parse(tokens: Vec<Token>) -> Result<List, String> {
    let mut p = Parser {
        toks: tokens,
        pos: 0,
    };
    let mut list = Vec::new();
    loop {
        p.skip_semis();
        if p.eof() {
            break;
        }
        let mut ao = p.parse_andor()?;
        match p.peek().cloned() {
            Some(Token::Amp) => {
                ao.background = true;
                p.pos += 1;
            }
            Some(Token::Semi) => {
                p.pos += 1;
            }
            None => {}
            Some(t) => {
                return Err(format!(
                    "syntax error near unexpected token {}",
                    describe(&t)
                ))
            }
        }
        list.push(ao);
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::lex;

    fn p(s: &str) -> Result<List, String> {
        parse(lex(s).unwrap())
    }

    #[test]
    fn pipeline_with_redirect() {
        let l = p("cat f | sort > out").unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].first.cmds.len(), 2);
        assert_eq!(l[0].first.cmds[1].redirs.len(), 1);
    }

    #[test]
    fn and_or_chain() {
        let l = p("a && b || c").unwrap();
        assert_eq!(l[0].rest.len(), 2);
        assert_eq!(l[0].rest[0].0, Connector::And);
        assert_eq!(l[0].rest[1].0, Connector::Or);
    }

    #[test]
    fn semicolons_and_background() {
        let l = p("a; b &").unwrap();
        assert_eq!(l.len(), 2);
        assert!(!l[0].background);
        assert!(l[1].background);
    }

    #[test]
    fn negation() {
        let l = p("! false").unwrap();
        assert!(l[0].first.negate);
    }

    #[test]
    fn dangling_operators_are_errors() {
        assert!(p("a |").is_err());
        assert!(p("&& a").is_err());
        assert!(p("a >").is_err());
    }
}
