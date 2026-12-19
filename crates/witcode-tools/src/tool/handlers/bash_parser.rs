//! Bash command analysis for the permission layer.
//! Ported from `core/src/tool/handlers/bash-command-parser.ts` (unbash AST walk)
//! into a self-contained Rust lexer/parser. Fail-closed: any construct that
//! cannot be statically proven simple (control flow, subshells, heredocs,
//! background jobs, expansions, command substitution, parse errors) marks the
//! analysis unsafe.

use serde::{Deserialize, Serialize};

pub const MAX_BASH_PARSE_LENGTH: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BashCommandOperator {
    And,
    Or,
    Pipe,
    PipeErr,
    Sequence,
}

impl BashCommandOperator {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::And => "&&",
            Self::Or => "||",
            Self::Pipe => "|",
            Self::PipeErr => "|&",
            Self::Sequence => "sequence",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandWord {
    pub value: String,
    pub has_unquoted_glob: bool,
    pub has_dynamic: bool,
    pub had_quotes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashCommandEnvAssignment {
    pub name: Option<String>,
    pub value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashCommandRedirect {
    pub file_descriptor: Option<u32>,
    pub operator: String,
    pub target: String,
}

#[derive(Debug, Clone)]
pub struct BashCommandInvocation {
    pub words: Vec<CommandWord>,
    pub argv: Vec<String>,
    pub command_text: String,
    pub env_assignments: Vec<BashCommandEnvAssignment>,
    pub has_assignment_prefix: bool,
    pub has_dynamic_words: bool,
    pub has_redirects: bool,
    pub name: String,
    pub operator_before: Option<BashCommandOperator>,
    pub redirects: Vec<BashCommandRedirect>,
}

#[derive(Debug, Clone, Default)]
pub struct BashCommandAnalysis {
    pub commands: Vec<BashCommandInvocation>,
    pub has_dynamic_words: bool,
    pub has_parse_errors: bool,
    pub has_redirects: bool,
    pub has_unsupported_syntax: bool,
    pub unsupported_node_types: Vec<String>,
}

pub fn empty_analysis() -> BashCommandAnalysis {
    BashCommandAnalysis::default()
}

pub fn is_bash_command_permission_safe(analysis: &BashCommandAnalysis) -> bool {
    !analysis.has_parse_errors && !analysis.has_unsupported_syntax && !analysis.has_dynamic_words
}

#[derive(Debug, Clone)]
enum SepOp {
    And,
    Or,
    Pipe,
    PipeErr,
    Sequence,
}

impl SepOp {
    fn to_operator(&self) -> BashCommandOperator {
        match self {
            Self::And => BashCommandOperator::And,
            Self::Or => BashCommandOperator::Or,
            Self::Pipe => BashCommandOperator::Pipe,
            Self::PipeErr => BashCommandOperator::PipeErr,
            Self::Sequence => BashCommandOperator::Sequence,
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
enum RawToken {
    Word {
        word: CommandWord,
        start: usize,
        end: usize,
    },
    Redirect {
        redirect: BashCommandRedirect,
        target_dynamic: bool,
        start: usize,
        end: usize,
    },
    Sep {
        op: SepOp,
        start: usize,
        end: usize,
    },
    Unsupported {
        kind: String,
    },
}

struct ParseState {
    has_parse_errors: bool,
    has_dynamic_words: bool,
    has_unsupported_syntax: bool,
    unsupported_node_types: Vec<String>,
}

impl ParseState {
    fn unsupported(&mut self, kind: &str) {
        self.has_unsupported_syntax = true;
        if !self.unsupported_node_types.iter().any(|k| k == kind) {
            self.unsupported_node_types.push(kind.to_string());
        }
    }
}

fn is_word_delimiter(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t' | '\r' | '\n' | '|' | '&' | ';' | '<' | '>' | '(' | ')'
    )
}

pub fn analyze_bash_command(command: &str) -> BashCommandAnalysis {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return empty_analysis();
    }
    if command.chars().count() > MAX_BASH_PARSE_LENGTH {
        let mut analysis = empty_analysis();
        analysis.has_parse_errors = true;
        return analysis;
    }

    let chars: Vec<char> = command.chars().collect();
    let mut state = ParseState {
        has_parse_errors: false,
        has_dynamic_words: false,
        has_unsupported_syntax: false,
        unsupported_node_types: Vec::new(),
    };
    let tokens = lex_tokens(&chars, &mut state);

    // Validate that separators sit between commands, not at boundaries.
    let mut first_non_empty = true;
    let mut last_was_control_sep = false;
    for token in &tokens {
        match token {
            RawToken::Sep { op, .. } => {
                if first_non_empty {
                    if !matches!(op, SepOp::Sequence) {
                        state.has_parse_errors = true;
                    } else {
                        // Leading `;` is a syntax error in shell.
                        state.has_parse_errors = true;
                    }
                }
                if !matches!(op, SepOp::Sequence) || !first_non_empty {
                    last_was_control_sep = !matches!(op, SepOp::Sequence) || last_was_control_sep;
                }
                if matches!(op, SepOp::And | SepOp::Or | SepOp::Pipe | SepOp::PipeErr) {
                    last_was_control_sep = true;
                }
                first_non_empty = false;
            }
            RawToken::Unsupported { .. } => {
                first_non_empty = false;
                last_was_control_sep = false;
            }
            _ => {
                first_non_empty = false;
                last_was_control_sep = false;
            }
        }
    }
    if last_was_control_sep {
        state.has_parse_errors = true;
    }
    if let Some(RawToken::Sep { op, .. }) = tokens.first() {
        if !matches!(op, SepOp::Sequence) {
            state.has_parse_errors = true;
        }
    }
    if let Some(RawToken::Sep { op, .. }) = tokens.last() {
        if matches!(op, SepOp::And | SepOp::Or | SepOp::Pipe | SepOp::PipeErr) {
            state.has_parse_errors = true;
        }
    }

    // Group tokens into commands split by Sep tokens.
    struct PendingCommand {
        words: Vec<CommandWord>,
        redirects: Vec<BashCommandRedirect>,
        start: Option<usize>,
        end: Option<usize>,
    }
    let mut pending = PendingCommand {
        words: Vec::new(),
        redirects: Vec::new(),
        start: None,
        end: None,
    };
    let mut commands: Vec<BashCommandInvocation> = Vec::new();
    let mut next_operator: Option<BashCommandOperator> = None;
    let mut has_redirects_any = false;

    let flush =
        |pending: &mut PendingCommand,
         next_operator: &mut Option<BashCommandOperator>,
         commands: &mut Vec<BashCommandInvocation>,
         has_redirects_any: &mut bool,
         state: &mut ParseState| {
            if pending.words.is_empty() && pending.redirects.is_empty() {
                *next_operator = None;
                return;
            }
            let mut words = std::mem::take(&mut pending.words);
            let redirects = std::mem::take(&mut pending.redirects);
            let start = pending.start.take();
            let end = pending.end.take();
            let mut env_assignments = Vec::new();
            let mut consumed_assignment_count = 0usize;
            for word in &words {
                if let Some((name, value)) = parse_assignment(&word.value) {
                    if word.value.find('=').is_some_and(|idx| idx > 0)
                        && word
                            .value
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                        && word.value.split('=').next().is_some_and(|n| {
                            n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        })
                    {
                        env_assignments.push(BashCommandEnvAssignment {
                            name: Some(name),
                            value: Some(value),
                        });
                        consumed_assignment_count += 1;
                        continue;
                    }
                }
                break;
            }
            let has_assignment_prefix = !env_assignments.is_empty();
            let argv: Vec<String> = words
                .iter()
                .skip(consumed_assignment_count)
                .map(|w| w.value.clone())
                .collect();
            let name = argv.first().cloned().unwrap_or_default();
            let has_dynamic = words.iter().any(|w| w.has_dynamic)
                || redirects
                    .iter()
                    .any(|r| r.target.contains('$') || r.target.contains('`'));
            let has_redirects = !redirects.is_empty();
            if has_redirects {
                *has_redirects_any = true;
            }
            let command_text = match (start, end) {
                (Some(s), Some(e)) if e > s => chars[s..e.min(chars.len())]
                    .iter()
                    .collect::<String>()
                    .trim()
                    .to_string(),
                _ => argv.join(" "),
            };
            // Reserved shell keywords at command position are unsupported (control flow etc.).
            if let Some(first_word) = words.first() {
                if consumed_assignment_count == 0
                    && !first_word.had_quotes
                    && is_reserved_keyword(&first_word.value)
                {
                    state.unsupported(&format!("keyword:{}", first_word.value));
                }
            }
            if words.is_empty() && !redirects.is_empty() {
                // Redirect-only command still executes nothing but redirects (can truncate/create files).
                state.has_parse_errors = true;
            }
            commands.push(BashCommandInvocation {
                words: std::mem::take(&mut words),
                argv,
                command_text,
                env_assignments,
                has_assignment_prefix,
                has_dynamic_words: has_dynamic,
                has_redirects,
                name,
                operator_before: next_operator.take(),
                redirects,
            });
        };

    for token in tokens {
        match token {
            RawToken::Word { word, start, end } => {
                if pending.start.is_none() {
                    pending.start = Some(start);
                }
                pending.end = Some(end);
                pending.words.push(word);
            }
            RawToken::Redirect {
                redirect,
                start,
                end,
                ..
            } => {
                if pending.start.is_none() {
                    pending.start = Some(start);
                }
                pending.end = Some(end);
                pending.redirects.push(redirect);
            }
            RawToken::Sep { op, .. } => {
                flush(
                    &mut pending,
                    &mut next_operator,
                    &mut commands,
                    &mut has_redirects_any,
                    &mut state,
                );
                next_operator = Some(op.to_operator());
            }
            RawToken::Unsupported { .. } => {
                // Keep parsing; unsupported flag already fails closed.
            }
        }
    }
    flush(
        &mut pending,
        &mut next_operator,
        &mut commands,
        &mut has_redirects_any,
        &mut state,
    );

    let has_dynamic_any = state.has_dynamic_words || commands.iter().any(|c| c.has_dynamic_words);
    BashCommandAnalysis {
        commands,
        has_dynamic_words: has_dynamic_any,
        has_parse_errors: state.has_parse_errors,
        has_redirects: has_redirects_any,
        has_unsupported_syntax: state.has_unsupported_syntax,
        unsupported_node_types: state.unsupported_node_types,
    }
}

fn is_reserved_keyword(word: &str) -> bool {
    matches!(
        word,
        "if" | "then"
            | "else"
            | "elif"
            | "fi"
            | "for"
            | "while"
            | "until"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "function"
            | "select"
            | "coproc"
            | "in"
            | "time"
            | "!"
            | "{"
            | "}"
            | "]]"
    )
}

fn parse_assignment(value: &str) -> Option<(String, String)> {
    let idx = value.find('=')?;
    if idx == 0 {
        return None;
    }
    let name = &value[..idx];
    let mut chars = name.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((name.to_string(), value[idx + 1..].to_string()))
}

fn starts_with_at(chars: &[char], index: usize, needle: &str) -> bool {
    let needle_chars: Vec<char> = needle.chars().collect();
    if index + needle_chars.len() > chars.len() {
        return false;
    }
    chars[index..index + needle_chars.len()] == needle_chars[..]
}

fn lex_tokens(chars: &[char], state: &mut ParseState) -> Vec<RawToken> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let n = chars.len();
    let mut at_word_boundary = true;

    while i < n {
        let c = chars[i];
        if c == ' ' || c == '\t' || c == '\r' {
            i += 1;
            at_word_boundary = true;
            continue;
        }
        if c == '\n' {
            tokens.push(RawToken::Sep {
                op: SepOp::Sequence,
                start: i,
                end: i + 1,
            });
            i += 1;
            at_word_boundary = true;
            continue;
        }
        if c == '#' && at_word_boundary {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        // Two-character control operators.
        if starts_with_at(chars, i, "&&") {
            tokens.push(RawToken::Sep {
                op: SepOp::And,
                start: i,
                end: i + 2,
            });
            i += 2;
            at_word_boundary = true;
            continue;
        }
        if starts_with_at(chars, i, "||") {
            tokens.push(RawToken::Sep {
                op: SepOp::Or,
                start: i,
                end: i + 2,
            });
            i += 2;
            at_word_boundary = true;
            continue;
        }
        if starts_with_at(chars, i, "|&") {
            tokens.push(RawToken::Sep {
                op: SepOp::PipeErr,
                start: i,
                end: i + 2,
            });
            i += 2;
            at_word_boundary = true;
            continue;
        }
        if c == '|' {
            tokens.push(RawToken::Sep {
                op: SepOp::Pipe,
                start: i,
                end: i + 1,
            });
            i += 1;
            at_word_boundary = true;
            continue;
        }
        if c == ';' {
            if starts_with_at(chars, i, ";;") {
                state.unsupported("case_terminator");
                tokens.push(RawToken::Unsupported { kind: ";;".into() });
                i += 2;
            } else if starts_with_at(chars, i, ";&") || starts_with_at(chars, i, ";;&") {
                state.unsupported("case_terminator");
                tokens.push(RawToken::Unsupported { kind: ";&".into() });
                i += 2;
            } else {
                tokens.push(RawToken::Sep {
                    op: SepOp::Sequence,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            at_word_boundary = true;
            continue;
        }
        if c == '&' {
            if starts_with_at(chars, i, "&>>") {
                let (next_i, redirect) = parse_redirect(chars, i, None, "&>>", state);
                i = next_i;
                match redirect {
                    Some((redirect, target_dynamic, start, end)) => {
                        tokens.push(RawToken::Redirect {
                            redirect,
                            target_dynamic,
                            start,
                            end,
                        });
                    }
                    None => tokens.push(RawToken::Unsupported {
                        kind: "redirect".into(),
                    }),
                }
                at_word_boundary = true;
                continue;
            }
            if starts_with_at(chars, i, "&>") {
                let (next_i, redirect) = parse_redirect(chars, i, None, "&>", state);
                i = next_i;
                match redirect {
                    Some((redirect, target_dynamic, start, end)) => {
                        tokens.push(RawToken::Redirect {
                            redirect,
                            target_dynamic,
                            start,
                            end,
                        });
                    }
                    None => tokens.push(RawToken::Unsupported {
                        kind: "redirect".into(),
                    }),
                }
                at_word_boundary = true;
                continue;
            }
            state.unsupported("background");
            tokens.push(RawToken::Unsupported { kind: "&".into() });
            i += 1;
            at_word_boundary = true;
            continue;
        }
        if c == '(' || c == ')' {
            state.unsupported("subshell");
            tokens.push(RawToken::Unsupported {
                kind: c.to_string(),
            });
            i += 1;
            at_word_boundary = true;
            continue;
        }

        // Redirection with optional leading file descriptor digits.
        let mut digit_end = i;
        while digit_end < n && chars[digit_end].is_ascii_digit() {
            digit_end += 1;
        }
        let fd_opt = if digit_end > i
            && digit_end < n
            && (chars[digit_end] == '<'
                || chars[digit_end] == '>'
                || (chars[digit_end] == '&' && starts_with_at(chars, digit_end, "&>")))
        {
            let fd_text: String = chars[i..digit_end].iter().collect();
            Some(fd_text.parse::<u32>().unwrap_or(0))
        } else {
            None
        };

        if fd_opt.is_some() || c == '<' || c == '>' {
            let redirect_start = i;
            if let Some(fd) = fd_opt {
                i = digit_end;
                let (op, consumed) = if starts_with_at(chars, i, ">>") {
                    (">>", 2)
                } else if starts_with_at(chars, i, ">|") {
                    (">|", 2)
                } else if starts_with_at(chars, i, ">&") {
                    (">&", 2)
                } else if starts_with_at(chars, i, ">") {
                    (">", 1)
                } else if starts_with_at(chars, i, "<<<") {
                    ("<<<", 3)
                } else if starts_with_at(chars, i, "<<-") {
                    ("<<-", 3)
                } else if starts_with_at(chars, i, "<<") {
                    ("<<", 2)
                } else if starts_with_at(chars, i, "<&") {
                    ("<&", 2)
                } else if starts_with_at(chars, i, "<>") {
                    ("<>", 2)
                } else if starts_with_at(chars, i, "<") {
                    ("<", 1)
                } else if starts_with_at(chars, i, "&>>") {
                    ("&>>", 3)
                } else if starts_with_at(chars, i, "&>") {
                    ("&>", 2)
                } else {
                    state.has_parse_errors = true;
                    i += 1;
                    continue;
                };
                let op_start = i;
                i += consumed;
                if op == "<<" || op == "<<-" {
                    state.unsupported("heredoc");
                }
                let (next_i, redirect) = parse_redirect_after_op(
                    chars,
                    i,
                    Some(fd),
                    op,
                    state,
                    redirect_start,
                    op_start,
                );
                i = next_i;
                match redirect {
                    Some((redirect, target_dynamic, start, end)) => {
                        tokens.push(RawToken::Redirect {
                            redirect,
                            target_dynamic,
                            start,
                            end,
                        });
                    }
                    None => tokens.push(RawToken::Unsupported {
                        kind: "redirect".into(),
                    }),
                }
                at_word_boundary = true;
                continue;
            }
            // No fd prefix: redirect operator.
            let (op, consumed) = if starts_with_at(chars, i, ">>") {
                (">>", 2)
            } else if starts_with_at(chars, i, ">|") {
                (">|", 2)
            } else if starts_with_at(chars, i, ">&") {
                (">&", 2)
            } else if starts_with_at(chars, i, "<<<") {
                ("<<<", 3)
            } else if starts_with_at(chars, i, "<<-") {
                ("<<-", 3)
            } else if starts_with_at(chars, i, "<<") {
                ("<<", 2)
            } else if starts_with_at(chars, i, "<&") {
                ("<&", 2)
            } else if starts_with_at(chars, i, "<>") {
                ("<>", 2)
            } else if starts_with_at(chars, i, ">") {
                (">", 1)
            } else if starts_with_at(chars, i, "<") {
                ("<", 1)
            } else {
                ("", 1)
            };
            if op.is_empty() {
                state.has_parse_errors = true;
                i += 1;
                continue;
            }
            i += consumed;
            if op == "<<" || op == "<<-" {
                state.unsupported("heredoc");
            }
            let (next_i, redirect) =
                parse_redirect_after_op(chars, i, None, op, state, redirect_start, i);
            i = next_i;
            match redirect {
                Some((redirect, target_dynamic, start, end)) => {
                    tokens.push(RawToken::Redirect {
                        redirect,
                        target_dynamic,
                        start,
                        end,
                    });
                }
                None => tokens.push(RawToken::Unsupported {
                    kind: "redirect".into(),
                }),
            }
            at_word_boundary = true;
            continue;
        }

        // Plain word.
        let word_start = i;
        let (word, next_i) = parse_word(chars, i, state);
        if word.has_dynamic {
            state.has_dynamic_words = true;
        }
        tokens.push(RawToken::Word {
            word,
            start: word_start,
            end: next_i,
        });
        i = next_i.max(i + 1);
        at_word_boundary = false;
    }
    tokens
}

fn parse_redirect(
    chars: &[char],
    start: usize,
    fd: Option<u32>,
    op: &str,
    state: &mut ParseState,
) -> (usize, Option<(BashCommandRedirect, bool, usize, usize)>) {
    let op_start = start;
    let after_op = start + op.chars().count();
    parse_redirect_after_op(chars, after_op, fd, op, state, start, op_start)
}

fn parse_redirect_after_op(
    chars: &[char],
    mut i: usize,
    fd: Option<u32>,
    op: &str,
    state: &mut ParseState,
    redirect_start: usize,
    _op_start: usize,
) -> (usize, Option<(BashCommandRedirect, bool, usize, usize)>) {
    let n = chars.len();
    while i < n && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    if i >= n || chars[i] == '\n' {
        state.has_parse_errors = true;
        return (i, None);
    }
    let (word, next_i) = parse_word(chars, i, state);
    if word.value.is_empty() && !word.had_quotes {
        state.has_parse_errors = true;
        return (next_i, None);
    }
    if word.has_dynamic {
        state.has_dynamic_words = true;
    }
    let redirect = BashCommandRedirect {
        file_descriptor: fd,
        operator: op.to_string(),
        target: word.value,
    };
    (
        next_i,
        Some((redirect, word.has_dynamic, redirect_start, next_i)),
    )
}

/// Parse one shell word starting at `start`. Returns the word and the index after it.
fn parse_word(chars: &[char], start: usize, state: &mut ParseState) -> (CommandWord, usize) {
    let n = chars.len();
    let mut i = start;
    let mut value = String::new();
    let mut has_unquoted_glob = false;
    let mut has_dynamic = false;
    let mut had_quotes = false;

    while i < n {
        let c = chars[i];
        if is_word_delimiter(c) {
            break;
        }
        match c {
            '\'' => {
                had_quotes = true;
                i += 1;
                let mut closed = false;
                while i < n {
                    if chars[i] == '\'' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    value.push(chars[i]);
                    i += 1;
                }
                if !closed {
                    state.has_parse_errors = true;
                    break;
                }
            }
            '"' => {
                had_quotes = true;
                i += 1;
                let mut closed = false;
                while i < n {
                    let dc = chars[i];
                    if dc == '"' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    if dc == '\\' {
                        if i + 1 < n {
                            let next = chars[i + 1];
                            if matches!(next, '"' | '\\' | '$' | '`') {
                                value.push(next);
                                i += 2;
                            } else if next == '\n' {
                                i += 2;
                            } else {
                                value.push('\\');
                                i += 1;
                            }
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if dc == '`' {
                        has_dynamic = true;
                        let (consumed, text) = consume_backtick(chars, i, state);
                        value.push_str(&text);
                        i = consumed;
                        continue;
                    }
                    if dc == '$' {
                        let (consumed, text, dynamic) = consume_dollar(chars, i, state);
                        if dynamic {
                            has_dynamic = true;
                        }
                        value.push_str(&text);
                        i = consumed;
                        continue;
                    }
                    value.push(dc);
                    i += 1;
                }
                if !closed {
                    state.has_parse_errors = true;
                    break;
                }
            }
            '\\' => {
                if i + 1 < n {
                    let next = chars[i + 1];
                    if next == '\n' {
                        i += 2;
                        continue;
                    }
                    value.push(next);
                    i += 2;
                } else {
                    state.has_parse_errors = true;
                    i += 1;
                }
            }
            '`' => {
                has_dynamic = true;
                let (consumed, text) = consume_backtick(chars, i, state);
                value.push_str(&text);
                i = consumed;
            }
            '$' => {
                let (consumed, text, dynamic) = consume_dollar(chars, i, state);
                if dynamic {
                    has_dynamic = true;
                }
                value.push_str(&text);
                i = consumed;
            }
            '*' | '?' | '[' => {
                has_unquoted_glob = true;
                value.push(c);
                i += 1;
            }
            _ => {
                value.push(c);
                i += 1;
            }
        }
    }
    (
        CommandWord {
            value,
            has_unquoted_glob,
            has_dynamic,
            had_quotes,
        },
        i,
    )
}

fn consume_backtick(chars: &[char], start: usize, state: &mut ParseState) -> (usize, String) {
    let n = chars.len();
    let mut i = start + 1;
    let mut text = String::new();
    while i < n {
        let c = chars[i];
        if c == '\\' && i + 1 < n {
            text.push(c);
            text.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == '`' {
            i += 1;
            return (i, text);
        }
        text.push(c);
        i += 1;
    }
    state.has_parse_errors = true;
    (i, text)
}

/// Consume `$` expansion starting at `start`. Returns (next index, raw text, dynamic).
fn consume_dollar(chars: &[char], start: usize, state: &mut ParseState) -> (usize, String, bool) {
    let n = chars.len();
    if start + 1 >= n {
        return (start + 1, "$".to_string(), false);
    }
    let next = chars[start + 1];
    if next == '(' {
        state.unsupported("command_substitution");
        let mut i = start + 2;
        let mut depth = 1usize;
        let mut text = String::from("$(");
        while i < n && depth > 0 {
            let c = chars[i];
            if c == '\'' || c == '"' {
                let quote = c;
                text.push(c);
                i += 1;
                while i < n {
                    let qc = chars[i];
                    text.push(qc);
                    if qc == '\\' && quote == '"' && i + 1 < n {
                        text.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    if qc == quote {
                        break;
                    }
                }
                continue;
            }
            if c == '(' {
                depth += 1;
            } else if c == ')' {
                depth -= 1;
            }
            text.push(c);
            i += 1;
        }
        if depth != 0 {
            state.has_parse_errors = true;
        }
        return (i, text, true);
    }
    if next == '{' {
        let mut i = start + 2;
        let mut depth = 1usize;
        let mut text = String::from("${");
        while i < n && depth > 0 {
            let c = chars[i];
            if c == '\\' && i + 1 < n {
                text.push(c);
                text.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '{' {
                depth += 1;
            } else if c == '}' {
                depth -= 1;
            }
            text.push(c);
            i += 1;
        }
        if depth != 0 {
            state.has_parse_errors = true;
        }
        return (i, text, true);
    }
    if next == '\'' || next == '"' {
        state.unsupported("dollar_quote");
        let quote = next;
        let mut i = start + 2;
        let mut text = String::from("$");
        text.push(quote);
        while i < n {
            let c = chars[i];
            if quote == '\'' && c == '\'' {
                text.push(c);
                i += 1;
                break;
            }
            if quote == '"' && c == '"' {
                text.push(c);
                i += 1;
                break;
            }
            if c == '\\' && i + 1 < n {
                text.push(c);
                text.push(chars[i + 1]);
                i += 2;
                continue;
            }
            text.push(c);
            i += 1;
        }
        return (i, text, true);
    }
    if next.is_ascii_alphabetic() || next == '_' {
        let mut i = start + 1;
        while i < n && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
            i += 1;
        }
        let text: String = chars[start..i].iter().collect();
        return (i, text, true);
    }
    if next.is_ascii_digit() || matches!(next, '?' | '@' | '*' | '#' | '$' | '!' | '-' | '_') {
        let text: String = chars[start..start + 2].iter().collect();
        return (start + 2, text, true);
    }
    (start + 1, "$".to_string(), false)
}

/// Split a compound command into top-level command texts.
/// Mirrors `splitTopLevelBashCommands`: unsafe/unparseable input returns the whole command.
pub fn split_top_level_bash_commands(command: &str) -> Vec<String> {
    if command.chars().count() > MAX_BASH_PARSE_LENGTH {
        return vec![command.to_string()];
    }
    let analysis = analyze_bash_command(command);
    if analysis.has_parse_errors || analysis.has_unsupported_syntax {
        return vec![command.to_string()];
    }
    let parts: Vec<String> = analysis
        .commands
        .iter()
        .map(|cmd| cmd.command_text.trim().to_string())
        .filter(|text| !text.is_empty())
        .collect();
    if parts.is_empty() {
        vec![command.to_string()]
    } else {
        parts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_compound_commands_and_operators() {
        let analysis = analyze_bash_command("cd /repo && grep -R foo src | head -20; echo done");
        assert!(!analysis.has_parse_errors);
        assert!(!analysis.has_unsupported_syntax);
        assert_eq!(analysis.commands.len(), 4);
        assert_eq!(analysis.commands[0].argv, vec!["cd", "/repo"]);
        assert_eq!(
            analysis.commands[1].operator_before,
            Some(BashCommandOperator::And)
        );
        assert_eq!(
            analysis.commands[2].operator_before,
            Some(BashCommandOperator::Pipe)
        );
        assert_eq!(
            analysis.commands[3].operator_before,
            Some(BashCommandOperator::Sequence)
        );
        assert_eq!(analysis.commands[1].argv, vec!["grep", "-R", "foo", "src"]);
    }

    #[test]
    fn detects_redirections_and_dynamic_words() {
        let analysis = analyze_bash_command("grep -R -n foo src 2>&1");
        assert!(!analysis.has_parse_errors);
        assert_eq!(analysis.commands.len(), 1);
        let cmd = &analysis.commands[0];
        assert_eq!(cmd.argv, vec!["grep", "-R", "-n", "foo", "src"]);
        assert_eq!(cmd.redirects.len(), 1);
        assert_eq!(cmd.redirects[0].file_descriptor, Some(2));
        assert_eq!(cmd.redirects[0].operator, ">&");
        assert_eq!(cmd.redirects[0].target, "1");
        assert!(analysis.has_redirects);

        for command in [
            "ls $(touch out.txt)",
            "ls `touch out.txt`",
            "echo $HOME",
            "grep foo ${FILE}",
            "echo \"$TOKEN\"",
        ] {
            let info = analyze_bash_command(command);
            assert!(info.has_dynamic_words, "{command}");
            assert!(!is_bash_command_permission_safe(&info), "{command}");
        }
    }

    #[test]
    fn detects_quotes_globs_and_assignments() {
        let analysis = analyze_bash_command("LC_ALL=C grep -R -n foo\\ bar '*.ts' src/*.ts");
        let cmd = &analysis.commands[0];
        assert!(cmd.has_assignment_prefix);
        assert_eq!(cmd.env_assignments[0].name.as_deref(), Some("LC_ALL"));
        assert_eq!(cmd.env_assignments[0].value.as_deref(), Some("C"));
        assert_eq!(cmd.argv[0], "grep");
        assert_eq!(cmd.argv[3], "foo bar");
        // Unquoted glob only on the last word.
        assert!(!cmd.words[0].has_unquoted_glob);
        let glob_word = cmd.words.iter().find(|w| w.value == "src/*.ts").unwrap();
        assert!(glob_word.has_unquoted_glob);
        let quoted_glob = cmd.words.iter().find(|w| w.value == "*.ts").unwrap();
        assert!(!quoted_glob.has_unquoted_glob);
    }

    #[test]
    fn flags_unsupported_syntax_and_parse_errors() {
        for command in [
            "ls &",
            "if true; then echo hi; fi",
            "(ls)",
            "cat <<EOF\nhello\nEOF",
            "echo 'unterminated",
            "ls &&",
            "| ls",
        ] {
            let analysis = analyze_bash_command(command);
            assert!(
                analysis.has_parse_errors || analysis.has_unsupported_syntax,
                "expected unsafe for {command:?}"
            );
        }
    }

    #[test]
    fn escaped_glob_and_comments() {
        let analysis = analyze_bash_command(r"xxd a\*");
        assert!(!analysis.has_parse_errors);
        assert!(!analysis.commands[0].words[1].has_unquoted_glob);
        let analysis = analyze_bash_command("ls # comment && rm x");
        assert!(!analysis.has_parse_errors);
        assert_eq!(analysis.commands.len(), 1);
        assert_eq!(analysis.commands[0].argv, vec!["ls"]);
    }

    #[test]
    fn splits_top_level_commands() {
        assert_eq!(
            split_top_level_bash_commands("git status && echo ok"),
            vec!["git status".to_string(), "echo ok".to_string()]
        );
        // Unsafe / parse-error input returns the whole command.
        assert_eq!(
            split_top_level_bash_commands("ls $(touch x)"),
            vec!["ls $(touch x)".to_string()]
        );
    }
}
