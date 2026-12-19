//! Restricted CEL expression compiler/evaluator and JSON Merge Patch
//! application for model option maps.
//!
//! Ported from `@witcode/model-option-map`:
//! * `tokenizer.ts`, `parser.ts`, `evaluator.ts`, `compiler.ts`
//! * `merge-patch.ts`, `option-maps.ts`
//!
//! Supported syntax is deliberately restricted to literals, arrays, objects,
//! the configured variable, unary operators (`!`, `-`, `+`), binary operators
//! (`||`, `&&`, `==`, `!=`, `<`, `<=`, `>`, `>=`, `+`, `-`, `*`, `/`, `%`),
//! and the ternary conditional. Member access, function calls, unknown
//! identifiers, duplicate object keys and non JSON-safe numbers are rejected
//! at compile/evaluation time.

use std::fmt;

use serde_json::{Map, Number, Value};

pub type JsonObject = Map<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelOptionName {
    ReasoningLevel,
    MaxOutputTokens,
}

impl ModelOptionName {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelOptionName::ReasoningLevel => "reasoningLevel",
            ModelOptionName::MaxOutputTokens => "maxOutputTokens",
        }
    }
}

impl fmt::Display for ModelOptionName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestrictedCelError {
    pub message: String,
    pub offset: usize,
}

impl RestrictedCelError {
    pub fn new(message: impl Into<String>, offset: usize) -> Self {
        Self {
            message: message.into(),
            offset,
        }
    }
}

impl fmt::Display for RestrictedCelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at offset {}", self.message, self.offset)
    }
}

impl std::error::Error for RestrictedCelError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOptionMapError(pub String);

impl ModelOptionMapError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ModelOptionMapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ModelOptionMapError {}

impl From<RestrictedCelError> for ModelOptionMapError {
    fn from(error: RestrictedCelError) -> Self {
        ModelOptionMapError(error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Identifier,
    String,
    Number,
    Operator,
    Punctuation,
    Eof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    kind: TokenKind,
    value: String,
    offset: usize,
}

fn tokenize(source: &str) -> Result<Vec<Token>, RestrictedCelError> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut offset = 0usize;
    while offset < chars.len() {
        let ch = chars[offset];
        if ch.is_whitespace() {
            offset += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            let (token, end) = read_string(&chars, offset, ch)?;
            tokens.push(token);
            offset = end;
            continue;
        }
        if ch.is_ascii_digit() {
            let (token, end) = read_number(&chars, offset)?;
            tokens.push(token);
            offset = end;
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let mut end = offset + 1;
            while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
                end += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Identifier,
                value: chars[offset..end].iter().collect(),
                offset,
            });
            offset = end;
            continue;
        }
        if offset + 1 < chars.len() {
            let pair: String = chars[offset..offset + 2].iter().collect();
            if matches!(pair.as_str(), "&&" | "||" | "==" | "!=" | "<=" | ">=") {
                tokens.push(Token {
                    kind: TokenKind::Operator,
                    value: pair,
                    offset,
                });
                offset += 2;
                continue;
            }
        }
        if matches!(ch, '+' | '-' | '*' | '/' | '%' | '!' | '<' | '>') {
            tokens.push(Token {
                kind: TokenKind::Operator,
                value: ch.to_string(),
                offset,
            });
            offset += 1;
            continue;
        }
        if matches!(
            ch,
            '{' | '}' | '[' | ']' | '(' | ')' | ',' | ':' | '?' | '.'
        ) {
            tokens.push(Token {
                kind: TokenKind::Punctuation,
                value: ch.to_string(),
                offset,
            });
            offset += 1;
            continue;
        }
        return Err(RestrictedCelError::new(
            format!("unsupported token {}", json_quote(&ch.to_string())),
            offset,
        ));
    }
    tokens.push(Token {
        kind: TokenKind::Eof,
        value: String::new(),
        offset: chars.len(),
    });
    Ok(tokens)
}

fn json_quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

fn read_number(chars: &[char], offset: usize) -> Result<(Token, usize), RestrictedCelError> {
    let mut cursor = offset;
    if chars[cursor] == '0' {
        cursor += 1;
    } else {
        while cursor < chars.len() && chars[cursor].is_ascii_digit() {
            cursor += 1;
        }
    }
    if cursor + 1 < chars.len() && chars[cursor] == '.' && chars[cursor + 1].is_ascii_digit() {
        cursor += 2;
        while cursor < chars.len() && chars[cursor].is_ascii_digit() {
            cursor += 1;
        }
    }
    if cursor < chars.len() && (chars[cursor] == 'e' || chars[cursor] == 'E') {
        let mut lookahead = cursor + 1;
        if lookahead < chars.len() && (chars[lookahead] == '+' || chars[lookahead] == '-') {
            lookahead += 1;
        }
        if lookahead < chars.len() && chars[lookahead].is_ascii_digit() {
            cursor = lookahead + 1;
            while cursor < chars.len() && chars[cursor].is_ascii_digit() {
                cursor += 1;
            }
        }
    }
    let value: String = chars[offset..cursor].iter().collect();
    if value.is_empty() {
        return Err(RestrictedCelError::new("invalid number literal", offset));
    }
    Ok((
        Token {
            kind: TokenKind::Number,
            value,
            offset,
        },
        cursor,
    ))
}

fn read_string(
    chars: &[char],
    offset: usize,
    quote: char,
) -> Result<(Token, usize), RestrictedCelError> {
    let mut cursor = offset + 1;
    let mut value = String::new();
    while cursor < chars.len() {
        let ch = chars[cursor];
        if ch == quote {
            return Ok((
                Token {
                    kind: TokenKind::String,
                    value,
                    offset,
                },
                cursor + 1,
            ));
        }
        if ch == '\n' || ch == '\r' {
            return Err(RestrictedCelError::new(
                "unterminated string literal",
                offset,
            ));
        }
        if ch != '\\' {
            value.push(ch);
            cursor += 1;
            continue;
        }
        let escape_offset = cursor;
        cursor += 1;
        if cursor >= chars.len() {
            return Err(RestrictedCelError::new(
                "unterminated string escape",
                escape_offset,
            ));
        }
        let escaped = chars[cursor];
        match escaped {
            '\'' => {
                value.push('\'');
                cursor += 1;
            }
            '"' => {
                value.push('"');
                cursor += 1;
            }
            '\\' => {
                value.push('\\');
                cursor += 1;
            }
            'b' => {
                value.push('\u{0008}');
                cursor += 1;
            }
            'f' => {
                value.push('\u{000C}');
                cursor += 1;
            }
            'n' => {
                value.push('\n');
                cursor += 1;
            }
            'r' => {
                value.push('\r');
                cursor += 1;
            }
            't' => {
                value.push('\t');
                cursor += 1;
            }
            'u' => {
                if cursor + 5 > chars.len() {
                    return Err(RestrictedCelError::new(
                        "invalid unicode escape",
                        escape_offset,
                    ));
                }
                let digits: String = chars[cursor + 1..cursor + 5].iter().collect();
                if !digits.chars().all(|c| c.is_ascii_hexdigit()) || digits.len() != 4 {
                    return Err(RestrictedCelError::new(
                        "invalid unicode escape",
                        escape_offset,
                    ));
                }
                let code = u32::from_str_radix(&digits, 16).map_err(|_| {
                    RestrictedCelError::new("invalid unicode escape", escape_offset)
                })?;
                let decoded = char::from_u32(code).ok_or_else(|| {
                    RestrictedCelError::new("invalid unicode escape", escape_offset)
                })?;
                value.push(decoded);
                cursor += 5;
            }
            other => {
                return Err(RestrictedCelError::new(
                    format!("unsupported string escape \\{other}"),
                    escape_offset,
                ));
            }
        }
    }
    Err(RestrictedCelError::new(
        "unterminated string literal",
        offset,
    ))
}

#[derive(Debug, Clone)]
enum Expr {
    Literal(Value, usize),
    Input(usize),
    Array(Vec<Expr>, usize),
    Object(Vec<(String, Expr, usize)>, usize),
    Unary {
        operator: String,
        operand: Box<Expr>,
        offset: usize,
    },
    Binary {
        operator: String,
        left: Box<Expr>,
        right: Box<Expr>,
        offset: usize,
    },
    Conditional {
        condition: Box<Expr>,
        when_true: Box<Expr>,
        when_false: Box<Expr>,
        offset: usize,
    },
}

impl Expr {
    fn offset(&self) -> usize {
        match self {
            Expr::Literal(_, offset)
            | Expr::Input(offset)
            | Expr::Array(_, offset)
            | Expr::Object(_, offset)
            | Expr::Unary { offset, .. }
            | Expr::Binary { offset, .. }
            | Expr::Conditional { offset, .. } => *offset,
        }
    }
}

struct Parser<'a> {
    tokens: &'a [Token],
    index: usize,
    variable_name: ModelOptionName,
}

impl<'a> Parser<'a> {
    fn new(tokens: &'a [Token], variable_name: ModelOptionName) -> Self {
        Self {
            tokens,
            index: 0,
            variable_name,
        }
    }

    fn current(&self) -> &Token {
        self.tokens
            .get(self.index)
            .unwrap_or_else(|| self.tokens.last().expect("tokens always end with eof"))
    }

    fn advance(&mut self) -> Token {
        let token = self.current().clone();
        if token.kind != TokenKind::Eof {
            self.index += 1;
        }
        token
    }

    fn consume(&mut self, value: &str) -> bool {
        if self.current().value == value {
            self.index += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, value: &str) -> Result<Token, RestrictedCelError> {
        let token = self.current().clone();
        if token.value != value {
            return Err(RestrictedCelError::new(
                format!("expected {}", json_quote(value)),
                token.offset,
            ));
        }
        self.index += 1;
        Ok(token)
    }

    fn parse(&mut self) -> Result<Expr, RestrictedCelError> {
        let expression = self.parse_conditional()?;
        let trailing = self.current().clone();
        if trailing.kind != TokenKind::Eof {
            if trailing.value == "." {
                return Err(RestrictedCelError::new(
                    "member access is not supported",
                    trailing.offset,
                ));
            }
            if trailing.value == "(" {
                return Err(RestrictedCelError::new(
                    "function calls are not supported",
                    trailing.offset,
                ));
            }
            return Err(RestrictedCelError::new(
                format!("unexpected token {}", json_quote(&trailing.value)),
                trailing.offset,
            ));
        }
        Ok(expression)
    }

    fn parse_conditional(&mut self) -> Result<Expr, RestrictedCelError> {
        let condition = self.parse_logical_or()?;
        if !self.consume("?") {
            return Ok(condition);
        }
        let when_true = self.parse_conditional()?;
        self.expect(":")?;
        let when_false = self.parse_conditional()?;
        let offset = condition.offset();
        Ok(Expr::Conditional {
            condition: Box::new(condition),
            when_true: Box::new(when_true),
            when_false: Box::new(when_false),
            offset,
        })
    }

    fn parse_logical_or(&mut self) -> Result<Expr, RestrictedCelError> {
        self.parse_binary(|parser| parser.parse_logical_and(), &["||"])
    }

    fn parse_logical_and(&mut self) -> Result<Expr, RestrictedCelError> {
        self.parse_binary(|parser| parser.parse_equality(), &["&&"])
    }

    fn parse_equality(&mut self) -> Result<Expr, RestrictedCelError> {
        self.parse_binary(|parser| parser.parse_relational(), &["==", "!="])
    }

    fn parse_relational(&mut self) -> Result<Expr, RestrictedCelError> {
        self.parse_binary(|parser| parser.parse_additive(), &["<", "<=", ">", ">="])
    }

    fn parse_additive(&mut self) -> Result<Expr, RestrictedCelError> {
        self.parse_binary(|parser| parser.parse_multiplicative(), &["+", "-"])
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, RestrictedCelError> {
        self.parse_binary(|parser| parser.parse_unary(), &["*", "/", "%"])
    }

    fn parse_binary<F>(
        &mut self,
        parse_operand: F,
        operators: &[&str],
    ) -> Result<Expr, RestrictedCelError>
    where
        F: Fn(&mut Self) -> Result<Expr, RestrictedCelError>,
    {
        let mut expression = parse_operand(self)?;
        while self.current().kind == TokenKind::Operator
            && operators
                .iter()
                .any(|operator| *operator == self.current().value)
        {
            let operator = self.advance();
            let right = parse_operand(self)?;
            expression = Expr::Binary {
                operator: operator.value.clone(),
                left: Box::new(expression),
                right: Box::new(right),
                offset: operator.offset,
            };
        }
        Ok(expression)
    }

    fn parse_unary(&mut self) -> Result<Expr, RestrictedCelError> {
        let token = self.current().clone();
        if token.kind == TokenKind::Operator && matches!(token.value.as_str(), "!" | "-" | "+") {
            self.advance();
            let operand = self.parse_unary()?;
            return Ok(Expr::Unary {
                operator: token.value,
                operand: Box::new(operand),
                offset: token.offset,
            });
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<Expr, RestrictedCelError> {
        let token = self.advance();
        match token.kind {
            TokenKind::Number => {
                let value = token
                    .value
                    .parse::<f64>()
                    .map_err(|_| RestrictedCelError::new("invalid number literal", token.offset))?;
                let literal = json_safe_number(value, token.offset)?;
                Ok(Expr::Literal(literal, token.offset))
            }
            TokenKind::String => Ok(Expr::Literal(Value::String(token.value), token.offset)),
            TokenKind::Identifier => {
                if self.current().value == "(" {
                    return Err(RestrictedCelError::new(
                        "function calls are not supported",
                        self.current().offset,
                    ));
                }
                if token.value == self.variable_name.as_str() {
                    return Ok(Expr::Input(token.offset));
                }
                match token.value.as_str() {
                    "true" => Ok(Expr::Literal(Value::Bool(true), token.offset)),
                    "false" => Ok(Expr::Literal(Value::Bool(false), token.offset)),
                    "null" => Ok(Expr::Literal(Value::Null, token.offset)),
                    other => Err(RestrictedCelError::new(
                        format!("unknown identifier {}", json_quote(other)),
                        token.offset,
                    )),
                }
            }
            _ if token.value == "(" => {
                let expression = self.parse_conditional()?;
                self.expect(")")?;
                Ok(expression)
            }
            _ if token.value == "[" => self.parse_array(token.offset),
            _ if token.value == "{" => self.parse_object(token.offset),
            _ => Err(RestrictedCelError::new(
                format!("unexpected token {}", json_quote(&token.value)),
                token.offset,
            )),
        }
    }

    fn parse_array(&mut self, offset: usize) -> Result<Expr, RestrictedCelError> {
        let mut elements = Vec::new();
        if !self.consume("]") {
            loop {
                elements.push(self.parse_conditional()?);
                if !self.consume(",") {
                    break;
                }
            }
            self.expect("]")?;
        }
        Ok(Expr::Array(elements, offset))
    }

    fn parse_object(&mut self, offset: usize) -> Result<Expr, RestrictedCelError> {
        let mut entries = Vec::new();
        let mut keys = std::collections::HashSet::new();
        if !self.consume("}") {
            loop {
                let key = self.advance();
                if key.kind != TokenKind::String {
                    return Err(RestrictedCelError::new(
                        "object keys must be string literals",
                        key.offset,
                    ));
                }
                if !keys.insert(key.value.clone()) {
                    return Err(RestrictedCelError::new(
                        format!("duplicate object key {}", json_quote(&key.value)),
                        key.offset,
                    ));
                }
                self.expect(":")?;
                let value = self.parse_conditional()?;
                entries.push((key.value, value, key.offset));
                if !self.consume(",") {
                    break;
                }
            }
            self.expect("}")?;
        }
        Ok(Expr::Object(entries, offset))
    }
}

fn json_safe_number(value: f64, offset: usize) -> Result<Value, RestrictedCelError> {
    if !value.is_finite() {
        return Err(RestrictedCelError::new(
            "numeric result is not JSON-safe",
            offset,
        ));
    }
    if value.fract() == 0.0 {
        const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
        if value.abs() > MAX_SAFE_INTEGER {
            return Err(RestrictedCelError::new(
                "numeric result is not JSON-safe",
                offset,
            ));
        }
        if value >= 0.0 {
            return Ok(Value::Number(Number::from(value as u64)));
        }
        return Ok(Value::Number(Number::from(value as i64)));
    }
    Ok(Value::Number(Number::from_f64(value).ok_or_else(|| {
        RestrictedCelError::new("numeric result is not JSON-safe", offset)
    })?))
}

fn assert_restricted_cel_value(input: &Value, offset: usize) -> Result<(), RestrictedCelError> {
    match input {
        Value::String(_) => Ok(()),
        Value::Number(number) => {
            let value = number.as_f64().ok_or_else(|| {
                RestrictedCelError::new("numeric result is not JSON-safe", offset)
            })?;
            json_safe_number(value, offset).map(|_| ())
        }
        _ => Err(RestrictedCelError::new(
            "input value must be a string or number",
            offset,
        )),
    }
}

fn evaluate(expression: &Expr, input: &Value) -> Result<Value, RestrictedCelError> {
    match expression {
        Expr::Literal(value, _) => Ok(value.clone()),
        Expr::Input(_) => Ok(input.clone()),
        Expr::Array(elements, _) => {
            let mut result = Vec::with_capacity(elements.len());
            for element in elements {
                result.push(evaluate(element, input)?);
            }
            Ok(Value::Array(result))
        }
        Expr::Object(entries, _) => {
            let mut result = Map::new();
            for (key, value, _) in entries {
                result.insert(key.clone(), evaluate(value, input)?);
            }
            Ok(Value::Object(result))
        }
        Expr::Unary {
            operator,
            operand,
            offset,
        } => {
            let value = evaluate(operand, input)?;
            match operator.as_str() {
                "!" => Ok(Value::Bool(!require_boolean(&value, expression.offset())?)),
                "-" | "+" => {
                    let number = require_number(&value, *offset)?;
                    let result = if operator == "-" { -number } else { number };
                    json_safe_number(result, *offset)
                }
                other => Err(RestrictedCelError::new(
                    format!("unsupported operator {other}"),
                    *offset,
                )),
            }
        }
        Expr::Binary {
            operator,
            left,
            right,
            offset,
        } => {
            let left_value = evaluate(left, input)?;
            if operator == "&&" {
                return Ok(Value::Bool(
                    if require_boolean(&left_value, left.offset())? {
                        require_boolean(&evaluate(right, input)?, right.offset())?
                    } else {
                        false
                    },
                ));
            }
            if operator == "||" {
                return Ok(Value::Bool(
                    if require_boolean(&left_value, left.offset())? {
                        true
                    } else {
                        require_boolean(&evaluate(right, input)?, right.offset())?
                    },
                ));
            }
            let right_value = evaluate(right, input)?;
            match operator.as_str() {
                "==" => Ok(Value::Bool(json_equals(&left_value, &right_value))),
                "!=" => Ok(Value::Bool(!json_equals(&left_value, &right_value))),
                "+" => {
                    if let (Value::String(left_text), Value::String(right_text)) =
                        (&left_value, &right_value)
                    {
                        return Ok(Value::String(format!("{left_text}{right_text}")));
                    }
                    let left_number = require_number(&left_value, left.offset())?;
                    let right_number = require_number(&right_value, right.offset())?;
                    json_safe_number(left_number + right_number, *offset)
                }
                "-" | "*" | "/" | "%" => {
                    let left_number = require_number(&left_value, left.offset())?;
                    let right_number = require_number(&right_value, right.offset())?;
                    let result = match operator.as_str() {
                        "-" => left_number - right_number,
                        "*" => left_number * right_number,
                        "/" => left_number / right_number,
                        "%" => left_number % right_number,
                        _ => unreachable!(),
                    };
                    json_safe_number(result, *offset)
                }
                "<" | "<=" | ">" | ">=" => Ok(Value::Bool(compare(
                    &left_value,
                    &right_value,
                    operator,
                    *offset,
                )?)),
                other => Err(RestrictedCelError::new(
                    format!("unsupported operator {other}"),
                    *offset,
                )),
            }
        }
        Expr::Conditional {
            condition,
            when_true,
            when_false,
            ..
        } => {
            let condition_value = evaluate(condition, input)?;
            if require_boolean(&condition_value, condition.offset())? {
                evaluate(when_true, input)
            } else {
                evaluate(when_false, input)
            }
        }
    }
}

fn require_boolean(value: &Value, offset: usize) -> Result<bool, RestrictedCelError> {
    match value {
        Value::Bool(value) => Ok(*value),
        _ => Err(RestrictedCelError::new("boolean operand required", offset)),
    }
}

fn require_number(value: &Value, offset: usize) -> Result<f64, RestrictedCelError> {
    match value {
        Value::Number(number) => number
            .as_f64()
            .ok_or_else(|| RestrictedCelError::new("numeric operand required", offset)),
        _ => Err(RestrictedCelError::new("numeric operand required", offset)),
    }
}

fn compare(
    left: &Value,
    right: &Value,
    operator: &str,
    offset: usize,
) -> Result<bool, RestrictedCelError> {
    let ordering = match (left, right) {
        (Value::Number(left), Value::Number(right)) => left
            .as_f64()
            .partial_cmp(&right.as_f64())
            .unwrap_or(std::cmp::Ordering::Equal),
        (Value::String(left), Value::String(right)) => {
            left.encode_utf16().cmp(right.encode_utf16())
        }
        _ => {
            return Err(RestrictedCelError::new(
                "comparison operands must have the same numeric or string type",
                offset,
            ));
        }
    };
    Ok(match operator {
        "<" => ordering.is_lt(),
        "<=" => ordering.is_le(),
        ">" => ordering.is_gt(),
        ">=" => ordering.is_ge(),
        _ => false,
    })
}

fn json_equals(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(left), Value::Bool(right)) => left == right,
        (Value::String(left), Value::String(right)) => left == right,
        (Value::Number(left), Value::Number(right)) => match (left.as_f64(), right.as_f64()) {
            (Some(left), Some(right)) => left == right,
            _ => left == right,
        },
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right.iter())
                    .all(|(left, right)| json_equals(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right
                        .get(key)
                        .map(|other| json_equals(value, other))
                        .unwrap_or(false)
                })
        }
        _ => false,
    }
}

fn assert_object_result(expression: &Expr) -> Result<(), RestrictedCelError> {
    match expression {
        Expr::Object(_, _) => Ok(()),
        Expr::Conditional {
            when_true,
            when_false,
            ..
        } => {
            assert_object_result(when_true)?;
            assert_object_result(when_false)
        }
        other => Err(RestrictedCelError::new(
            "model option map must return a JSON object",
            other.offset(),
        )),
    }
}

/// Compiled restricted CEL expression.
#[derive(Debug, Clone)]
pub struct RestrictedCelProgram {
    pub source: String,
    expression: Expr,
}

impl RestrictedCelProgram {
    pub fn evaluate(&self, input: &Value) -> Result<Value, RestrictedCelError> {
        assert_restricted_cel_value(input, self.expression.offset())?;
        evaluate(&self.expression, input)
    }
}

/// Compile a restricted CEL program (any JSON value result).
pub fn compile_restricted_cel(
    source: &str,
    variable_name: ModelOptionName,
) -> Result<RestrictedCelProgram, RestrictedCelError> {
    let normalized = source.trim();
    if normalized.is_empty() {
        return Err(RestrictedCelError::new("expression must not be empty", 0));
    }
    let tokens = tokenize(normalized)?;
    let mut parser = Parser::new(&tokens, variable_name);
    let expression = parser.parse()?;
    Ok(RestrictedCelProgram {
        source: normalized.to_string(),
        expression,
    })
}

/// Evaluate a restricted CEL expression directly.
pub fn evaluate_restricted_cel(
    source: &str,
    variable_name: ModelOptionName,
    input: &Value,
) -> Result<Value, RestrictedCelError> {
    compile_restricted_cel(source, variable_name)?.evaluate(input)
}

/// Compiled model option map program: always returns a JSON object.
#[derive(Debug, Clone)]
pub struct ModelOptionMapProgram {
    pub source: String,
    expression: Expr,
}

impl ModelOptionMapProgram {
    pub fn evaluate(&self, input: &Value) -> Result<JsonObject, RestrictedCelError> {
        assert_restricted_cel_value(input, self.expression.offset())?;
        let result = evaluate(&self.expression, input)?;
        match result {
            Value::Object(map) => Ok(map),
            _ => Err(RestrictedCelError::new(
                "model option map must return a JSON object",
                self.expression.offset(),
            )),
        }
    }
}

/// Compile a model option map; the expression must statically produce a JSON
/// object (directly or through conditional branches).
pub fn compile_model_option_map(
    source: &str,
    variable_name: ModelOptionName,
) -> Result<ModelOptionMapProgram, RestrictedCelError> {
    let normalized = source.trim();
    if normalized.is_empty() {
        return Err(RestrictedCelError::new("expression must not be empty", 0));
    }
    let tokens = tokenize(normalized)?;
    let mut parser = Parser::new(&tokens, variable_name);
    let expression = parser.parse()?;
    assert_object_result(&expression)?;
    Ok(ModelOptionMapProgram {
        source: normalized.to_string(),
        expression,
    })
}

/// One named patch produced by an option map.
#[derive(Debug, Clone, PartialEq)]
pub struct NamedJsonMergePatch {
    pub option: String,
    pub patch: JsonObject,
}

fn clone_json(value: &Value) -> Value {
    value.clone()
}

fn collect_written_paths(patch: &JsonObject, prefix: &[String], paths: &mut Vec<Vec<String>>) {
    for (key, value) in patch {
        let mut path = prefix.to_vec();
        path.push(key.clone());
        match value {
            Value::Object(child) if !child.is_empty() => {
                collect_written_paths(child, &path, paths);
            }
            _ => paths.push(path),
        }
    }
}

fn paths_overlap(left: &[String], right: &[String]) -> bool {
    let shared = left.len().min(right.len());
    (0..shared).all(|index| left[index] == right[index])
}

fn format_path(path: &[String]) -> String {
    if path.is_empty() {
        "$".to_string()
    } else {
        format!("$.{}", path.join("."))
    }
}

fn merge_object(target: &JsonObject, patch: &JsonObject) -> JsonObject {
    let mut result = target.clone();
    for (key, patch_value) in patch {
        match patch_value {
            Value::Null => {
                result.remove(key);
            }
            Value::Object(patch_child) => {
                let target_child = match result.get(key) {
                    Some(Value::Object(existing)) => existing.clone(),
                    _ => JsonObject::new(),
                };
                result.insert(
                    key.clone(),
                    Value::Object(merge_object(&target_child, patch_child)),
                );
            }
            other => {
                result.insert(key.clone(), clone_json(other));
            }
        }
    }
    result
}

/// Apply ordered option-map patches to a request body.
///
/// Each patch follows JSON Merge Patch semantics (RFC 7396): `null` deletes a
/// key, objects recurse, other values replace. Two patches (or two written
/// paths of the same patch) whose paths overlap are rejected before any
/// mutation, mirroring upstream path conflict checks.
pub fn apply_ordered_json_merge_patches(
    body: &JsonObject,
    patches: &[NamedJsonMergePatch],
) -> Result<JsonObject, ModelOptionMapError> {
    let mut owned_paths: Vec<(String, Vec<String>)> = Vec::new();
    let mut result = body.clone();
    for named_patch in patches {
        let mut paths = Vec::new();
        collect_written_paths(&named_patch.patch, &[], &mut paths);
        for path in &paths {
            if let Some((owner, _)) = owned_paths
                .iter()
                .find(|(_, owned)| paths_overlap(owned, path))
            {
                return Err(ModelOptionMapError(format!(
                    "Model option maps write conflicting JSON path {}: {} and {}",
                    format_path(path),
                    owner,
                    named_patch.option
                )));
            }
            owned_paths.push((named_patch.option.clone(), path.clone()));
        }
        result = merge_object(&result, &named_patch.patch);
    }
    Ok(result)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOptionMapSpecs {
    pub reasoning_level_map: String,
    pub max_output_tokens_map: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOptionValues {
    pub reasoning_level: String,
    pub max_output_tokens: u64,
}

/// Both option maps compiled once per model.
#[derive(Debug, Clone)]
pub struct CompiledModelOptionMaps {
    reasoning_level: ModelOptionMapProgram,
    max_output_tokens: ModelOptionMapProgram,
}

impl CompiledModelOptionMaps {
    /// Compile maps from raw option-map sources.
    pub fn compile(
        reasoning_level_map: &str,
        max_output_tokens_map: &str,
    ) -> Result<Self, RestrictedCelError> {
        Ok(Self {
            reasoning_level: compile_model_option_map(
                reasoning_level_map,
                ModelOptionName::ReasoningLevel,
            )?,
            max_output_tokens: compile_model_option_map(
                max_output_tokens_map,
                ModelOptionName::MaxOutputTokens,
            )?,
        })
    }

    /// Apply both option maps to `body` in the fixed order
    /// `reasoningLevel`, then `maxOutputTokens`.
    pub fn apply(
        &self,
        body: &JsonObject,
        values: &ModelOptionValues,
    ) -> Result<JsonObject, ModelOptionMapError> {
        let reasoning_patch = self
            .reasoning_level
            .evaluate(&Value::String(values.reasoning_level.clone()))?;
        let max_tokens_patch = self
            .max_output_tokens
            .evaluate(&Value::Number(Number::from(values.max_output_tokens)))?;
        let patches = vec![
            NamedJsonMergePatch {
                option: "reasoningLevel".to_string(),
                patch: reasoning_patch,
            },
            NamedJsonMergePatch {
                option: "maxOutputTokens".to_string(),
                patch: max_tokens_patch,
            },
        ];
        apply_ordered_json_merge_patches(body, &patches)
    }

    /// Evaluate just the reasoning-level patch (used to decide protocol
    /// replay options such as OpenAI Responses `include`).
    pub fn reasoning_level_patch(
        &self,
        reasoning_level: &str,
    ) -> Result<JsonObject, RestrictedCelError> {
        self.reasoning_level
            .evaluate(&Value::String(reasoning_level.to_string()))
    }
}

/// Compile both option maps from raw spec strings.
pub fn compile_model_option_maps(
    specs: &ModelOptionMapSpecs,
) -> Result<CompiledModelOptionMaps, RestrictedCelError> {
    CompiledModelOptionMaps::compile(&specs.reasoning_level_map, &specs.max_output_tokens_map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn eval(source: &str, variable: ModelOptionName, input: Value) -> Value {
        evaluate_restricted_cel(source, variable, &input).unwrap()
    }

    #[test]
    fn evaluates_builtin_like_maps() {
        let source = r#"reasoningLevel == "disabled" ? {"thinking":{"type":"disabled"}} : {"thinking":{"type":"adaptive"},"output_config":{"effort": reasoningLevel == "enabled" ? "high" : reasoningLevel}}"#;
        assert_eq!(
            eval(source, ModelOptionName::ReasoningLevel, json!("disabled")),
            json!({"thinking":{"type":"disabled"}})
        );
        assert_eq!(
            eval(source, ModelOptionName::ReasoningLevel, json!("enabled")),
            json!({"thinking":{"type":"adaptive"},"output_config":{"effort":"high"}})
        );
        assert_eq!(
            eval(source, ModelOptionName::ReasoningLevel, json!("medium")),
            json!({"thinking":{"type":"adaptive"},"output_config":{"effort":"medium"}})
        );
    }

    #[test]
    fn evaluates_logical_comparison_and_arithmetic_operators() {
        assert_eq!(
            eval(
                r#"reasoningLevel != "disabled" && reasoningLevel != "none""#,
                ModelOptionName::ReasoningLevel,
                json!("low")
            ),
            json!(true)
        );
        assert_eq!(
            eval(
                r#"reasoningLevel == "disabled" || reasoningLevel == "none" ? 1 : 2"#,
                ModelOptionName::ReasoningLevel,
                json!("none")
            ),
            json!(1)
        );
        assert_eq!(
            eval(
                r#"{"n": maxOutputTokens + 1, "m": maxOutputTokens * 2 - 3, "s": "x" + "y"}"#,
                ModelOptionName::MaxOutputTokens,
                json!(10)
            ),
            json!({"n":11,"m":17,"s":"xy"})
        );
        assert_eq!(
            eval(
                r#"[1, 2 == 2, !(3 < 2), 5 % 2, 7 / 2]"#,
                ModelOptionName::MaxOutputTokens,
                json!(1)
            ),
            json!([1, true, true, 1, 3.5])
        );
    }

    #[test]
    fn rejects_unsupported_cel() {
        for source in [
            "reasoningLevel.toUpperCase()",
            "foo == 1",
            "foo()",
            "{\"a\":1,\"a\":2}",
            "reasoningLevel == \"x\" ? {} : 1",
            "\"unterminated",
            "",
        ] {
            assert!(
                compile_model_option_map(source, ModelOptionName::ReasoningLevel).is_err(),
                "expected error for {source}"
            );
        }
        assert!(compile_restricted_cel("1 +", ModelOptionName::MaxOutputTokens).is_err());
        assert!(
            evaluate_restricted_cel("1 + true", ModelOptionName::MaxOutputTokens, &json!(1))
                .is_err()
        );
        assert!(evaluate_restricted_cel(
            "reasoningLevel",
            ModelOptionName::ReasoningLevel,
            &json!(true)
        )
        .is_err());
    }

    #[test]
    fn numeric_results_reject_non_json_safe_values() {
        assert!(evaluate_restricted_cel(
            "9007199254740992",
            ModelOptionName::MaxOutputTokens,
            &json!(1)
        )
        .is_err());
        assert!(
            evaluate_restricted_cel("1 / 0", ModelOptionName::MaxOutputTokens, &json!(1)).is_err()
        );
        assert_eq!(
            evaluate_restricted_cel("1.5", ModelOptionName::MaxOutputTokens, &json!(1)).unwrap(),
            json!(1.5)
        );
    }

    #[test]
    fn applies_ordered_merge_patches_and_detects_conflicts() {
        let body = json!({
            "model": "m",
            "thinking": {"budget_tokens": 100},
            "remove": true
        });
        let body = body.as_object().unwrap().clone();
        let patches = vec![
            NamedJsonMergePatch {
                option: "reasoningLevel".into(),
                patch: json!({"thinking": {"type": "enabled"}, "remove": null})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
            NamedJsonMergePatch {
                option: "maxOutputTokens".into(),
                patch: json!({"max_tokens": 4096}).as_object().unwrap().clone(),
            },
        ];
        let merged = apply_ordered_json_merge_patches(&body, &patches).unwrap();
        assert_eq!(
            Value::Object(merged),
            json!({
                "model": "m",
                "thinking": {"budget_tokens": 100, "type": "enabled"},
                "max_tokens": 4096
            })
        );

        let conflicting = vec![
            NamedJsonMergePatch {
                option: "reasoningLevel".into(),
                patch: json!({"thinking": "enabled"}).as_object().unwrap().clone(),
            },
            NamedJsonMergePatch {
                option: "maxOutputTokens".into(),
                patch: json!({"thinking": {"type": "disabled"}})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        ];
        let error = apply_ordered_json_merge_patches(&body, &conflicting).unwrap_err();
        assert!(error
            .0
            .contains("conflicting JSON path $.thinking.type: reasoningLevel and maxOutputTokens"));
    }

    #[test]
    fn compiled_maps_apply_to_request_body() {
        let maps = CompiledModelOptionMaps::compile(
            r#"{"thinking":{"type": reasoningLevel == "disabled" ? "disabled" : "adaptive"}}"#,
            r#"{"max_tokens": maxOutputTokens}"#,
        )
        .unwrap();
        let body = json!({"model": "m", "max_tokens": 1})
            .as_object()
            .unwrap()
            .clone();
        let merged = maps
            .apply(
                &body,
                &ModelOptionValues {
                    reasoning_level: "high".into(),
                    max_output_tokens: 4096,
                },
            )
            .unwrap();
        assert_eq!(
            Value::Object(merged),
            json!({"model":"m","max_tokens":4096,"thinking":{"type":"adaptive"}})
        );
    }

    #[test]
    fn single_quoted_strings_and_escapes_work() {
        assert_eq!(
            eval(
                r#"{'a': 'it\'s', "b": "line\nbreak", "c": "A"}"#,
                ModelOptionName::ReasoningLevel,
                json!("x")
            ),
            json!({"a":"it's","b":"line\nbreak","c":"A"})
        );
    }
}
