//! Lightweight frontmatter (YAML subset) and TOML parsers.
//!
//! Upstream uses the `yaml` and `smol-toml` npm packages. These focused parsers
//! cover the structures consumed by the sync services (markdown frontmatter
//! metadata and Codex-style `mcp_servers` TOML tables) without adding new
//! third-party crates to the workspace.

use serde_json::{Map, Number, Value as Json};

// ── Markdown frontmatter ─────────────────────────────────────────────────────

/// Extracts YAML frontmatter matching upstream `/^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/`.
pub fn extract_skill_frontmatter(content: &str) -> Option<String> {
    // Split preserving enough to emulate the regex: opening line must be `---`
    // followed by CRLF or LF; closing line must be exactly `---` on its own line
    // and the captured body must contain at least one line break before `---`.
    let mut lines: Vec<&str> = Vec::new();
    let mut rest = content;
    loop {
        match rest.find('\n') {
            Some(index) => {
                let line = &rest[..index];
                lines.push(line.strip_suffix('\r').unwrap_or(line));
                rest = &rest[index + 1..];
            }
            None => {
                lines.push(rest);
                break;
            }
        }
    }
    if lines.first().copied() != Some("---") || lines.len() < 3 {
        return None;
    }
    for index in 2..lines.len() {
        if lines[index] == "---" {
            return Some(lines[1..index].join("\n"));
        }
    }
    None
}

fn strip_inline_comment(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if (ch == '"' || ch == '\'') && (index == 0 || chars[index - 1] != '\\') {
            if quote == Some(ch) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(ch);
            }
        }
        if quote.is_none() && ch == '#' && index > 0 && chars[index - 1].is_whitespace() {
            return chars[..index]
                .iter()
                .collect::<String>()
                .trim_end()
                .to_owned();
        }
        index += 1;
    }
    value.to_owned()
}

fn unquote_yaml_scalar(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        if let Ok(decoded) = serde_json::from_str::<String>(trimmed) {
            return decoded;
        }
        return trimmed[1..trimmed.len() - 1].to_owned();
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        return trimmed[1..trimmed.len() - 1].replace("''", "'");
    }
    trimmed.to_owned()
}

fn parse_yaml_scalar(raw: &str) -> Json {
    let value = strip_inline_comment(raw.trim());
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Json::Null;
    }
    if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
    {
        return Json::String(unquote_yaml_scalar(trimmed));
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "null" | "~" => return Json::Null,
        "true" => return Json::Bool(true),
        "false" => return Json::Bool(false),
        _ => {}
    }
    if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
        let inner = &trimmed[1..trimmed.len() - 1];
        let items = split_flow_items(inner)
            .into_iter()
            .map(|item| parse_yaml_scalar(&item))
            .collect();
        return Json::Array(items);
    }
    if let Ok(integer) = trimmed.parse::<i64>() {
        if !trimmed.starts_with('0') || trimmed == "0" || trimmed.starts_with("-0") {
            return Json::Number(Number::from(integer));
        }
    }
    if let Ok(float) = trimmed.parse::<f64>() {
        if trimmed.contains('.') || trimmed.contains('e') || trimmed.contains('E') {
            if let Some(number) = Number::from_f64(float) {
                return Json::Number(number);
            }
        }
    }
    Json::String(unquote_yaml_scalar(trimmed))
}

fn split_flow_items(inner: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut depth = 0usize;
    for ch in inner.chars() {
        if let Some(active) = quote {
            current.push(ch);
            if ch == active {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            '[' | '{' => {
                depth += 1;
                current.push(ch);
            }
            ']' | '}' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if depth == 0 => {
                if !current.trim().is_empty() {
                    items.push(current.trim().to_owned());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        items.push(current.trim().to_owned());
    }
    items
}

struct FrontmatterLine<'a> {
    indent: usize,
    content: &'a str,
    raw: &'a str,
}

fn indent_width(line: &str) -> usize {
    line.chars().take_while(|ch| *ch == ' ').count()
}

fn parse_yaml_mapping(lines: &[FrontmatterLine<'_>], start: usize) -> (Json, usize) {
    let mut map = Map::new();
    let mut index = start;
    let base_indent = lines.get(start).map(|line| line.indent).unwrap_or(0);
    while index < lines.len() {
        let line = &lines[index];
        if line.raw.trim().is_empty() || line.content.trim_start().starts_with('#') {
            index += 1;
            continue;
        }
        if line.indent < base_indent {
            break;
        }
        if line.indent > base_indent {
            index += 1;
            continue;
        }
        let trimmed = line.content.trim_start();
        if trimmed.starts_with("- ") || trimmed == "-" {
            break;
        }
        let Some((key_raw, value_raw)) = split_yaml_key_value(trimmed) else {
            index += 1;
            continue;
        };
        let key = unquote_yaml_scalar(key_raw.trim());
        if key.is_empty() {
            index += 1;
            continue;
        }
        let value_trimmed = value_raw.trim();
        index += 1;
        if value_trimmed.is_empty() {
            // Collect nested mapping/list lines.
            let mut lookahead = index;
            while lookahead < lines.len()
                && (lines[lookahead].raw.trim().is_empty() || lines[lookahead].indent > base_indent)
            {
                lookahead += 1;
            }
            let first_nested = lines[index..lookahead]
                .iter()
                .find(|line| !line.raw.trim().is_empty());
            match first_nested {
                Some(nested) if nested.content.trim_start().starts_with("- ") => {
                    let mut list = Vec::new();
                    let mut cursor = index;
                    while cursor < lookahead {
                        let entry = &lines[cursor];
                        let entry_trimmed = entry.content.trim_start();
                        if let Some(item) = entry_trimmed.strip_prefix("- ") {
                            list.push(parse_yaml_scalar(item));
                        } else if entry_trimmed == "-" {
                            list.push(Json::Null);
                        }
                        cursor += 1;
                    }
                    map.insert(key, Json::Array(list));
                    index = lookahead;
                }
                Some(_) => {
                    let (nested_value, next_index) = parse_yaml_mapping(lines, index);
                    map.insert(key, nested_value);
                    index = next_index;
                }
                None => {
                    map.insert(key, Json::Null);
                    index = lookahead;
                }
            }
            continue;
        }
        if let Some(scalar) = parse_block_scalar(value_trimmed, lines, &mut index, base_indent) {
            map.insert(key, Json::String(scalar));
            continue;
        }
        map.insert(key, parse_yaml_scalar(value_trimmed));
    }
    (Json::Object(map), index)
}

fn split_yaml_key_value(trimmed: &str) -> Option<(&str, &str)> {
    let mut quote: Option<char> = None;
    let mut bracket = 0usize;
    for (index, ch) in trimmed.char_indices() {
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' | '{' => bracket += 1,
            ']' | '}' => bracket = bracket.saturating_sub(1),
            ':' if bracket == 0 => {
                return Some((&trimmed[..index], &trimmed[index + 1..]));
            }
            _ => {}
        }
    }
    None
}

fn parse_block_scalar(
    indicator: &str,
    lines: &[FrontmatterLine<'_>],
    index: &mut usize,
    parent_indent: usize,
) -> Option<String> {
    let first = indicator.chars().next()?;
    if first != '|' && first != '>' {
        return None;
    }
    let header = indicator.trim();
    if !header
        .chars()
        .all(|ch| matches!(ch, '|' | '>' | '-' | '+' | '0'..='9'))
    {
        return None;
    }
    let chomp = if header.contains('-') {
        '-'
    } else if header.contains('+') {
        '+'
    } else {
        ' '
    };
    let mut collected: Vec<String> = Vec::new();
    let mut cursor = *index;
    let mut content_indent: Option<usize> = None;
    while cursor < lines.len() {
        let line = &lines[cursor];
        if line.raw.trim().is_empty() {
            collected.push(String::new());
            cursor += 1;
            continue;
        }
        if line.indent <= parent_indent {
            break;
        }
        let indent = *content_indent.get_or_insert(line.indent);
        let stripped = if line.raw.len() >= indent.min(line.indent) {
            // `indent_width` counts spaces; drop that many leading spaces.
            let mut skip = 0usize;
            for (byte_index, ch) in line.raw.char_indices() {
                if skip >= indent || ch != ' ' {
                    let _ = byte_index;
                    break;
                }
                skip += 1;
            }
            &line.raw[skip.min(line.raw.len())..]
        } else {
            line.raw
        };
        collected.push(stripped.to_owned());
        cursor += 1;
    }
    *index = cursor;
    // Remove trailing empty lines, remembering their count for keep chomping.
    let mut trailing_newlines = 0usize;
    while collected.last().is_some_and(|line| line.is_empty()) {
        collected.pop();
        trailing_newlines += 1;
    }
    let body = if first == '|' {
        collected.join("\n")
    } else {
        let mut out = String::new();
        let mut previous_blank = false;
        for (position, line) in collected.iter().enumerate() {
            if line.is_empty() {
                out.push('\n');
                previous_blank = true;
                continue;
            }
            if position > 0 && !previous_blank {
                out.push(' ');
            }
            out.push_str(line);
            previous_blank = false;
        }
        out
    };
    let suffix = match chomp {
        '-' => String::new(),
        '+' => {
            let mut s = body;
            s.push('\n');
            for _ in 0..trailing_newlines {
                s.push('\n');
            }
            s
        }
        _ => {
            if body.is_empty() {
                String::new()
            } else {
                format!("{body}\n")
            }
        }
    };
    Some(suffix)
}

/// Parses a YAML frontmatter mapping subset into a JSON object.
pub fn parse_yaml_object(text: &str) -> Result<Map<String, Json>, String> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let raw_lines: Vec<&str> = normalized.split('\n').collect();
    let mut lines = Vec::with_capacity(raw_lines.len());
    for raw in raw_lines {
        let indent = indent_width(raw);
        lines.push(FrontmatterLine {
            indent,
            content: raw,
            raw,
        });
    }
    // Validate top-level lines are mapping entries or indented continuations.
    let mut first = 0usize;
    while first < lines.len()
        && (lines[first].raw.trim().is_empty() || lines[first].raw.trim_start().starts_with('#'))
    {
        first += 1;
    }
    if first >= lines.len() {
        return Ok(Map::new());
    }
    if lines[first].indent != 0 {
        return Err("invalid yaml: unexpected indentation".to_owned());
    }
    let (value, _) = parse_yaml_mapping(&lines, first);
    match value {
        Json::Object(map) => Ok(map),
        _ => Ok(Map::new()),
    }
}

/// Strips matching YAML scalar quotes and trims (upstream `stripYamlScalarQuotes`).
pub fn strip_yaml_scalar_quotes(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed[1..trimmed.len() - 1].trim().to_owned();
    }
    trimmed.to_owned()
}

// ── TOML subset parser ───────────────────────────────────────────────────────

struct TomlParser<'a> {
    source: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> TomlParser<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_char(&self) -> Option<char> {
        self.source[self.pos..].chars().next()
    }

    fn advance_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws_inline(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_comment(&mut self) {
        if self.peek() == Some(b'#') {
            while let Some(byte) = self.peek() {
                if byte == b'\n' {
                    break;
                }
                self.pos += 1;
            }
        }
    }

    fn skip_ws_and_newlines(&mut self) {
        loop {
            self.skip_ws_inline();
            self.skip_comment();
            match self.peek() {
                Some(b'\n') | Some(b'\r') => self.pos += 1,
                _ => break,
            }
        }
    }

    fn consume_line_rest(&mut self) -> Result<(), String> {
        self.skip_ws_inline();
        self.skip_comment();
        match self.peek() {
            None => Ok(()),
            Some(b'\n') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'\r') => {
                self.pos += 1;
                if self.peek() == Some(b'\n') {
                    self.pos += 1;
                }
                Ok(())
            }
            Some(other) => Err(format!(
                "unexpected character '{}' after TOML expression",
                other as char
            )),
        }
    }

    fn parse_document(&mut self) -> Result<Map<String, Json>, String> {
        let mut root: Map<String, Json> = Map::new();
        let mut current_path: Vec<String> = Vec::new();
        loop {
            self.skip_ws_and_newlines();
            let Some(byte) = self.peek() else {
                break;
            };
            if byte == b'[' {
                self.pos += 1;
                let array_table = self.peek() == Some(b'[');
                if array_table {
                    self.pos += 1;
                }
                self.skip_ws_inline();
                let path = self.parse_key_path()?;
                self.skip_ws_inline();
                if self.peek() != Some(b']') {
                    return Err("expected ']' in TOML table header".to_owned());
                }
                self.pos += 1;
                if array_table {
                    if self.peek() != Some(b']') {
                        return Err("expected ']]' in TOML array table header".to_owned());
                    }
                    self.pos += 1;
                }
                self.consume_line_rest()?;
                if path.is_empty() {
                    return Err("empty TOML table path".to_owned());
                }
                if array_table {
                    let parent_path = &path[..path.len() - 1];
                    let parent = navigate_table(&mut root, parent_path)?;
                    let last = path.last().cloned().unwrap_or_default();
                    let entry = parent
                        .entry(last)
                        .or_insert_with(|| Json::Array(Vec::new()));
                    match entry {
                        Json::Array(items) => items.push(Json::Object(Map::new())),
                        _ => return Err("TOML array table conflicts with existing key".to_owned()),
                    }
                    current_path = path;
                } else {
                    navigate_table(&mut root, &path)?;
                    current_path = path;
                }
                continue;
            }
            let key_path = self.parse_key_path()?;
            self.skip_ws_inline();
            if self.peek() != Some(b'=') {
                return Err("expected '=' in TOML key/value pair".to_owned());
            }
            self.pos += 1;
            self.skip_ws_inline();
            let value = self.parse_value(0)?;
            self.consume_line_rest()?;
            let table = navigate_table(&mut root, &current_path)?;
            assign_dotted(table, &key_path, value)?;
        }
        Ok(root)
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>, String> {
        let mut path = Vec::new();
        loop {
            self.skip_ws_inline();
            let segment = match self.peek() {
                Some(b'"') => self.parse_basic_string(false)?,
                Some(b'\'') => self.parse_literal_string(false)?,
                Some(_) => {
                    let start = self.pos;
                    while let Some(ch) = self.peek_char() {
                        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                            self.pos += ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                    if self.pos == start {
                        return Err("invalid TOML key".to_owned());
                    }
                    self.source[start..self.pos].to_owned()
                }
                None => return Err("unexpected end of TOML document".to_owned()),
            };
            if segment.is_empty() {
                return Err("empty TOML key".to_owned());
            }
            path.push(segment);
            self.skip_ws_inline();
            if self.peek() == Some(b'.') {
                self.pos += 1;
                continue;
            }
            break;
        }
        Ok(path)
    }

    fn parse_value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > 64 {
            return Err("TOML value nesting too deep".to_owned());
        }
        self.skip_ws_inline();
        match self.peek() {
            Some(b'"') => {
                if self.source[self.pos..].starts_with("\"\"\"") {
                    Ok(Json::String(self.parse_basic_string(true)?))
                } else {
                    Ok(Json::String(self.parse_basic_string(false)?))
                }
            }
            Some(b'\'') => {
                if self.source[self.pos..].starts_with("'''") {
                    Ok(Json::String(self.parse_literal_string(true)?))
                } else {
                    Ok(Json::String(self.parse_literal_string(false)?))
                }
            }
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'{') => self.parse_inline_table(depth + 1),
            Some(_) => self.parse_bare_value(),
            None => Err("unexpected end of TOML value".to_owned()),
        }
    }

    fn parse_basic_string(&mut self, multiline: bool) -> Result<String, String> {
        if multiline {
            self.pos += 3;
            if self.peek() == Some(b'\r') {
                self.pos += 1;
            }
            if self.peek() == Some(b'\n') {
                self.pos += 1;
            }
        } else {
            self.pos += 1;
        }
        let mut out = String::new();
        loop {
            let Some(ch) = self.advance_char() else {
                return Err("unterminated TOML string".to_owned());
            };
            if ch == '"' {
                if multiline {
                    if self.peek() == Some(b'"') && self.bytes.get(self.pos + 1) == Some(&b'"') {
                        self.pos += 2;
                        return Ok(out);
                    }
                    out.push('"');
                    continue;
                }
                return Ok(out);
            }
            if ch == '\\' {
                let Some(escape) = self.advance_char() else {
                    return Err("unterminated TOML escape".to_owned());
                };
                match escape {
                    'b' => out.push('\u{0008}'),
                    't' => out.push('\t'),
                    'n' => out.push('\n'),
                    'f' => out.push('\u{000C}'),
                    'r' => out.push('\r'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'u' => {
                        let code = self.read_hex_escape(4)?;
                        out.push(
                            char::from_u32(code)
                                .ok_or_else(|| "invalid unicode escape".to_owned())?,
                        );
                    }
                    'U' => {
                        let code = self.read_hex_escape(8)?;
                        out.push(
                            char::from_u32(code)
                                .ok_or_else(|| "invalid unicode escape".to_owned())?,
                        );
                    }
                    '\n' | '\r' if multiline => {
                        // Line-ending backslash: trim following whitespace/newlines.
                        if escape == '\r' && self.peek() == Some(b'\n') {
                            self.pos += 1;
                        }
                        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                            self.pos += 1;
                        }
                    }
                    other => return Err(format!("invalid TOML escape: \\{other}")),
                }
                continue;
            }
            if !multiline && (ch == '\n' || ch == '\r') {
                return Err("newline in single-line TOML string".to_owned());
            }
            out.push(ch);
        }
    }

    fn parse_literal_string(&mut self, multiline: bool) -> Result<String, String> {
        if multiline {
            self.pos += 3;
            if self.peek() == Some(b'\r') {
                self.pos += 1;
            }
            if self.peek() == Some(b'\n') {
                self.pos += 1;
            }
        } else {
            self.pos += 1;
        }
        let mut out = String::new();
        loop {
            let Some(ch) = self.advance_char() else {
                return Err("unterminated TOML literal string".to_owned());
            };
            if ch == '\'' {
                if multiline {
                    if self.peek() == Some(b'\'') && self.bytes.get(self.pos + 1) == Some(&b'\'') {
                        self.pos += 2;
                        return Ok(out);
                    }
                    out.push('\'');
                    continue;
                }
                return Ok(out);
            }
            if !multiline && (ch == '\n' || ch == '\r') {
                return Err("newline in single-line TOML literal string".to_owned());
            }
            out.push(ch);
        }
    }

    fn read_hex_escape(&mut self, digits: usize) -> Result<u32, String> {
        if self.pos + digits > self.bytes.len() {
            return Err("truncated unicode escape".to_owned());
        }
        let text = &self.source[self.pos..self.pos + digits];
        self.pos += digits;
        u32::from_str_radix(text, 16).map_err(|_| "invalid unicode escape".to_owned())
    }

    fn parse_array(&mut self, depth: usize) -> Result<Json, String> {
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_newlines();
            if self.peek() == Some(b']') {
                self.pos += 1;
                break;
            }
            if self.peek().is_none() {
                return Err("unterminated TOML array".to_owned());
            }
            let value = self.parse_value(depth)?;
            items.push(value);
            self.skip_ws_and_newlines();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err("expected ',' or ']' in TOML array".to_owned()),
            }
        }
        Ok(Json::Array(items))
    }

    fn parse_inline_table(&mut self, depth: usize) -> Result<Json, String> {
        self.pos += 1;
        let mut table = Map::new();
        loop {
            self.skip_ws_inline();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                break;
            }
            if self.peek().is_none() {
                return Err("unterminated TOML inline table".to_owned());
            }
            let key_path = self.parse_key_path()?;
            self.skip_ws_inline();
            if self.peek() != Some(b'=') {
                return Err("expected '=' in TOML inline table".to_owned());
            }
            self.pos += 1;
            self.skip_ws_inline();
            let value = self.parse_value(depth)?;
            assign_dotted(&mut table, &key_path, value)?;
            self.skip_ws_inline();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err("expected ',' or '}' in TOML inline table".to_owned()),
            }
        }
        Ok(Json::Object(table))
    }

    fn parse_bare_value(&mut self) -> Result<Json, String> {
        let start = self.pos;
        while let Some(byte) = self.peek() {
            if matches!(byte, b',' | b']' | b'}' | b'#' | b'\n' | b'\r') {
                break;
            }
            self.pos += 1;
        }
        let raw = self.source[start..self.pos].trim();
        if raw.is_empty() {
            return Err("empty TOML value".to_owned());
        }
        match raw {
            "true" => return Ok(Json::Bool(true)),
            "false" => return Ok(Json::Bool(false)),
            "inf" | "+inf" => {
                return Ok(Json::Number(
                    Number::from_f64(f64::INFINITY).unwrap_or_else(|| Number::from(0)),
                ))
            }
            "-inf" => {
                return Ok(Json::Number(
                    Number::from_f64(f64::NEG_INFINITY).unwrap_or_else(|| Number::from(0)),
                ))
            }
            "nan" | "+nan" | "-nan" => return Ok(Json::Null),
            _ => {}
        }
        let cleaned = raw.replace('_', "");
        if let Some(hex) = cleaned
            .strip_prefix("0x")
            .or_else(|| cleaned.strip_prefix("0X"))
        {
            if let Ok(value) = i64::from_str_radix(hex, 16) {
                return Ok(Json::Number(Number::from(value)));
            }
        }
        if let Some(oct) = cleaned
            .strip_prefix("0o")
            .or_else(|| cleaned.strip_prefix("0O"))
        {
            if let Ok(value) = i64::from_str_radix(oct, 8) {
                return Ok(Json::Number(Number::from(value)));
            }
        }
        if let Some(bin) = cleaned
            .strip_prefix("0b")
            .or_else(|| cleaned.strip_prefix("0B"))
        {
            if let Ok(value) = i64::from_str_radix(bin, 2) {
                return Ok(Json::Number(Number::from(value)));
            }
        }
        if let Ok(integer) = cleaned.parse::<i64>() {
            return Ok(Json::Number(Number::from(integer)));
        }
        let normalized = cleaned.to_ascii_lowercase();
        if normalized == "inf" || normalized == "+inf" {
            return Ok(Json::String(cleaned));
        }
        if let Ok(float) = cleaned.parse::<f64>() {
            if let Some(number) = Number::from_f64(float) {
                return Ok(Json::Number(number));
            }
        }
        Ok(Json::String(raw.to_owned()))
    }
}

fn navigate_table<'a>(
    root: &'a mut Map<String, Json>,
    path: &[String],
) -> Result<&'a mut Map<String, Json>, String> {
    let mut current = root;
    for segment in path {
        let entry = current
            .entry(segment.clone())
            .or_insert_with(|| Json::Object(Map::new()));
        match entry {
            Json::Object(map) => current = map,
            Json::Array(items) => {
                if let Some(Json::Object(map)) = items.last_mut() {
                    current = map;
                } else {
                    return Err("TOML table path conflicts with existing value".to_owned());
                }
            }
            _ => return Err("TOML table path conflicts with existing value".to_owned()),
        }
    }
    Ok(current)
}

fn assign_dotted(
    table: &mut Map<String, Json>,
    key_path: &[String],
    value: Json,
) -> Result<(), String> {
    if key_path.is_empty() {
        return Err("empty TOML key".to_owned());
    }
    if key_path.len() == 1 {
        table.insert(key_path[0].clone(), value);
        return Ok(());
    }
    let mut current = table;
    for segment in &key_path[..key_path.len() - 1] {
        let entry = current
            .entry(segment.clone())
            .or_insert_with(|| Json::Object(Map::new()));
        match entry {
            Json::Object(map) => current = map,
            _ => return Err("TOML dotted key conflicts with existing value".to_owned()),
        }
    }
    current.insert(key_path[key_path.len() - 1].clone(), value);
    Ok(())
}

/// Parses a TOML document into a JSON object.
pub fn parse_toml_object(source: &str) -> Result<Map<String, Json>, String> {
    TomlParser::new(source).parse_document()
}
