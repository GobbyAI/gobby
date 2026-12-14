//! Structural depth preflight over lexer tokens, run before the recursive parser.
//!
//! The count is conservative and is not CPython's stack position. Every operator adds one link
//! to the current chain. A call or subscript trailer adds one link when it closes. A bracket,
//! replacement field or interpolated string starts a nested chain one level deeper. Commas,
//! semicolons and logical newlines end a chain, so a wide flat program stays shallow.

use ruff_python_ast::token::TokenKind;
use ruff_python_parser::{Mode, lexer};

use super::PythonSourceError;

/// CPython's PEG recursion budget on non-WASI builds (Parser/parser.c:8-16, v3.14.3).
pub(super) const MAX_DEPTH: u32 = 6000;

// CPython lexer limits (Parser/lexer/state.h:5-7,41, v3.14.3) with their original comparisons.
// Measured on 3.14.3: 200 open brackets pass, and replacement-field braces count among them.
// 99 indentation levels pass. 149 nested interpolated strings pass. Three replacement fields
// nested through one string's format specs pass.
const MAX_LEVEL: u32 = 200;
const MAX_INDENT: u32 = 100;
const MAX_FSTRING_LEVEL: u32 = 150;
const MAX_EXPR_NESTING: u32 = 3;

/// The structural limit a source passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepthLimit {
    /// Nested expression structure above the native bound of 6000.
    Structure,
    /// More than 200 open brackets.
    Brackets,
    /// 100 or more indentation levels.
    Indentation,
    /// 150 or more nested f-strings or t-strings.
    InterpolatedStrings,
    /// More than three replacement fields nested through format specs.
    FormatSpec,
}

pub(super) fn preflight(source: &str, mode: Mode) -> Result<(), PythonSourceError> {
    let mut state = Preflight::default();
    let mut lexer = lexer::lex(source, mode);
    loop {
        let token = lexer.next_token();
        if token == TokenKind::EndOfFile {
            return Ok(());
        }
        state
            .token(token)
            .map_err(|limit| PythonSourceError::Depth { limit })?;
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Root,
    Bracket { trailer: bool },
    Interpolated,
    Field { nesting: u32, spec: bool },
}

#[derive(Clone, Copy)]
struct Frame {
    kind: Kind,
    base: u32,
    chain: u32,
}

struct Preflight {
    // Bounded by the bracket and interpolated-string limits, both checked before a push.
    frames: Vec<Frame>,
    brackets: u32,
    indent: u32,
    interpolated: u32,
    after_atom: bool,
}

impl Default for Preflight {
    fn default() -> Self {
        Self {
            frames: vec![Frame {
                kind: Kind::Root,
                base: 0,
                chain: 0,
            }],
            brackets: 0,
            indent: 0,
            interpolated: 0,
            after_atom: false,
        }
    }
}

impl Preflight {
    fn token(&mut self, token: TokenKind) -> Result<(), DepthLimit> {
        let after_atom = self.after_atom;
        self.after_atom = ends_atom(token);
        match token {
            TokenKind::Lpar | TokenKind::Lsqb => self.open_bracket(Kind::Bracket {
                trailer: after_atom,
            }),
            TokenKind::Lbrace => {
                let kind = match self.top().kind {
                    Kind::Interpolated => Kind::Field {
                        nesting: 1,
                        spec: false,
                    },
                    Kind::Field {
                        nesting,
                        spec: true,
                    } => {
                        if nesting >= MAX_EXPR_NESTING {
                            return Err(DepthLimit::FormatSpec);
                        }
                        Kind::Field {
                            nesting: nesting + 1,
                            spec: false,
                        }
                    }
                    Kind::Root | Kind::Bracket { .. } | Kind::Field { spec: false, .. } => {
                        Kind::Bracket { trailer: false }
                    }
                };
                self.open_bracket(kind)
            }
            TokenKind::FStringStart | TokenKind::TStringStart => {
                if self.interpolated + 1 >= MAX_FSTRING_LEVEL {
                    return Err(DepthLimit::InterpolatedStrings);
                }
                self.interpolated += 1;
                self.open(Kind::Interpolated)
            }
            TokenKind::Rpar
            | TokenKind::Rsqb
            | TokenKind::Rbrace
            | TokenKind::FStringEnd
            | TokenKind::TStringEnd => self.close(),
            TokenKind::Colon => {
                if let Kind::Field { spec, .. } = &mut self.top_mut().kind {
                    *spec = true;
                }
                Ok(())
            }
            TokenKind::Comma | TokenKind::Semi | TokenKind::Newline => {
                self.top_mut().chain = 0;
                Ok(())
            }
            TokenKind::Indent => {
                if self.indent + 1 >= MAX_INDENT {
                    return Err(DepthLimit::Indentation);
                }
                self.indent += 1;
                self.frames[0].base += 1;
                self.check()
            }
            TokenKind::Dedent => {
                self.indent = self.indent.saturating_sub(1);
                self.frames[0].base = self.frames[0].base.saturating_sub(1);
                Ok(())
            }
            TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Vbar
            | TokenKind::Amper
            | TokenKind::Less
            | TokenKind::Greater
            | TokenKind::Equal
            | TokenKind::Dot
            | TokenKind::Percent
            | TokenKind::EqEqual
            | TokenKind::NotEqual
            | TokenKind::LessEqual
            | TokenKind::GreaterEqual
            | TokenKind::Tilde
            | TokenKind::CircumFlex
            | TokenKind::LeftShift
            | TokenKind::RightShift
            | TokenKind::DoubleStar
            | TokenKind::DoubleStarEqual
            | TokenKind::PlusEqual
            | TokenKind::MinusEqual
            | TokenKind::StarEqual
            | TokenKind::SlashEqual
            | TokenKind::PercentEqual
            | TokenKind::AmperEqual
            | TokenKind::VbarEqual
            | TokenKind::CircumflexEqual
            | TokenKind::LeftShiftEqual
            | TokenKind::RightShiftEqual
            | TokenKind::DoubleSlash
            | TokenKind::DoubleSlashEqual
            | TokenKind::ColonEqual
            | TokenKind::At
            | TokenKind::AtEqual
            | TokenKind::Rarrow
            | TokenKind::And
            | TokenKind::Or
            | TokenKind::Not
            | TokenKind::In
            | TokenKind::Is
            | TokenKind::If
            | TokenKind::Else
            | TokenKind::Lambda
            | TokenKind::Await
            | TokenKind::Yield => {
                let frame = self.top_mut();
                frame.chain += 1;
                self.check()
            }
            TokenKind::Identifier
            | TokenKind::Int
            | TokenKind::Float
            | TokenKind::Complex
            | TokenKind::String
            | TokenKind::FStringMiddle
            | TokenKind::TStringMiddle
            | TokenKind::IpyEscapeCommand
            | TokenKind::Comment
            | TokenKind::NonLogicalNewline
            | TokenKind::EndOfFile
            | TokenKind::Question
            | TokenKind::Exclamation
            | TokenKind::Ellipsis
            | TokenKind::As
            | TokenKind::Assert
            | TokenKind::Async
            | TokenKind::Break
            | TokenKind::Class
            | TokenKind::Continue
            | TokenKind::Def
            | TokenKind::Del
            | TokenKind::Elif
            | TokenKind::Except
            | TokenKind::False
            | TokenKind::Finally
            | TokenKind::For
            | TokenKind::From
            | TokenKind::Global
            | TokenKind::Import
            | TokenKind::None
            | TokenKind::Nonlocal
            | TokenKind::Pass
            | TokenKind::Raise
            | TokenKind::Return
            | TokenKind::True
            | TokenKind::Try
            | TokenKind::While
            | TokenKind::With
            | TokenKind::Case
            | TokenKind::Lazy
            | TokenKind::Match
            | TokenKind::Type
            | TokenKind::Unknown => Ok(()),
        }
    }

    fn top(&self) -> &Frame {
        let last = self.frames.len() - 1;
        &self.frames[last]
    }

    fn top_mut(&mut self) -> &mut Frame {
        let last = self.frames.len() - 1;
        &mut self.frames[last]
    }

    fn open_bracket(&mut self, kind: Kind) -> Result<(), DepthLimit> {
        if self.brackets >= MAX_LEVEL {
            return Err(DepthLimit::Brackets);
        }
        self.brackets += 1;
        self.open(kind)
    }

    fn open(&mut self, kind: Kind) -> Result<(), DepthLimit> {
        let parent = self.top();
        let base = parent.base + parent.chain + 1;
        if base > MAX_DEPTH {
            return Err(DepthLimit::Structure);
        }
        self.frames.push(Frame {
            kind,
            base,
            chain: 0,
        });
        Ok(())
    }

    // A closer without an opener comes from invalid source, which the parser refuses.
    fn close(&mut self) -> Result<(), DepthLimit> {
        if self.frames.len() == 1 {
            return Ok(());
        }
        let closed = self.frames.pop().map(|frame| frame.kind);
        match closed {
            Some(Kind::Bracket { trailer: true }) => {
                self.brackets = self.brackets.saturating_sub(1);
                self.top_mut().chain += 1;
                self.check()
            }
            Some(Kind::Bracket { trailer: false } | Kind::Field { .. }) => {
                self.brackets = self.brackets.saturating_sub(1);
                Ok(())
            }
            Some(Kind::Interpolated) => {
                self.interpolated = self.interpolated.saturating_sub(1);
                Ok(())
            }
            Some(Kind::Root) | None => Ok(()),
        }
    }

    fn check(&self) -> Result<(), DepthLimit> {
        let frame = self.top();
        if frame.base + frame.chain > MAX_DEPTH {
            return Err(DepthLimit::Structure);
        }
        Ok(())
    }
}

// Soft keywords also name things (`match(x)` is a call), so they count as atoms.
fn ends_atom(token: TokenKind) -> bool {
    matches!(
        token,
        TokenKind::Identifier
            | TokenKind::Int
            | TokenKind::Float
            | TokenKind::Complex
            | TokenKind::String
            | TokenKind::FStringEnd
            | TokenKind::TStringEnd
            | TokenKind::Rpar
            | TokenKind::Rsqb
            | TokenKind::Rbrace
            | TokenKind::True
            | TokenKind::False
            | TokenKind::None
            | TokenKind::Ellipsis
            | TokenKind::Case
            | TokenKind::Lazy
            | TokenKind::Match
            | TokenKind::Type
    )
}
