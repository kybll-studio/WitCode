//! Small strict JSON parser/serializer preserving object key order and raw
//! number literals, used by the feedback redaction ports so their output
//! matches JavaScript `JSON.parse` / `JSON.stringify` ordering and number
//! preservation.

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum JsonLite {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonLite>),
    Object(Vec<(String, JsonLite)>),
}

impl JsonLite {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut parser = Parser {
            bytes: text.as_bytes(),
            text,
            index: 0,
        };
        parser.skip_whitespace();
        let value = parser.parse_value(0)?;
        parser.skip_whitespace();
        if parser.index == parser.bytes.len() {
            Some(value)
        } else {
            None
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    pub(crate) fn as_object(&self) -> Option<&Vec<(String, JsonLite)>> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&JsonLite> {
        self.as_object()?
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    pub(crate) fn stringify(&self, preserve_raw_numbers: bool) -> String {
        let mut output = String::new();
        self.write_to(&mut output, preserve_raw_numbers);
        output
    }

    fn write_to(&self, output: &mut String, preserve_raw_numbers: bool) {
        match self {
            Self::Null => output.push_str("null"),
            Self::Bool(true) => output.push_str("true"),
            Self::Bool(false) => output.push_str("false"),
            Self::Number(raw) => {
                if preserve_raw_numbers {
                    output.push_str(raw);
                } else {
                    output.push_str(&canonical_js_number(raw));
                }
            }
            Self::String(text) => write_json_string(output, text),
            Self::Array(items) => {
                output.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        output.push(',');
                    }
                    item.write_to(output, preserve_raw_numbers);
                }
                output.push(']');
            }
            Self::Object(entries) => {
                output.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        output.push(',');
                    }
                    write_json_string(output, key);
                    output.push(':');
                    value.write_to(output, preserve_raw_numbers);
                }
                output.push('}');
            }
        }
    }
}

pub(crate) fn write_json_string(output: &mut String, text: &str) {
    output.push('"');
    for character in text.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\u{08}' => output.push_str("\\b"),
            '\u{0c}' => output.push_str("\\f"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            character if (character as u32) < 0x20 => {
                output.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => output.push(character),
        }
    }
    output.push('"');
}

pub(crate) fn canonical_js_number(raw: &str) -> String {
    let Ok(value) = raw.parse::<f64>() else {
        return "null".to_owned();
    };
    if !value.is_finite() {
        return "null".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        if value.abs() <= 9_007_199_254_740_991.0 {
            return format!("{}", value as i64);
        }
        return format!("{value:.0}");
    }
    format_js_float(value)
}

fn format_js_float(value: f64) -> String {
    let absolute = value.abs();
    if absolute != 0.0 && (absolute < 1e-6 || absolute >= 1e21) {
        let formatted = format!("{value:e}");
        // Rust emits `1e21` / `1.5e-7`; JS emits `1e+21` / `1.5e-7`.
        if let Some((mantissa, exponent)) = formatted.split_once('e') {
            let exponent_value: i32 = exponent.parse().unwrap_or(0);
            let sign = if exponent_value >= 0 { "+" } else { "-" };
            return format!("{mantissa}e{sign}{}", exponent_value.abs());
        }
        return formatted;
    }
    let formatted = format!("{value}");
    formatted
}

struct Parser<'a> {
    bytes: &'a [u8],
    text: &'a str,
    index: usize,
}

impl<'a> Parser<'a> {
    fn skip_whitespace(&mut self) {
        while let Some(byte) = self.bytes.get(self.index) {
            if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                self.index += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Option<JsonLite> {
        if depth > 10_000 {
            return None;
        }
        self.skip_whitespace();
        let byte = *self.bytes.get(self.index)?;
        match byte {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonLite::String),
            b't' => {
                self.expect_keyword("true")?;
                Some(JsonLite::Bool(true))
            }
            b'f' => {
                self.expect_keyword("false")?;
                Some(JsonLite::Bool(false))
            }
            b'n' => {
                self.expect_keyword("null")?;
                Some(JsonLite::Null)
            }
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonLite::Number),
            _ => None,
        }
    }

    fn expect_keyword(&mut self, keyword: &str) -> Option<()> {
        if self.text[self.index..].starts_with(keyword) {
            self.index += keyword.len();
            Some(())
        } else {
            None
        }
    }

    fn parse_object(&mut self, depth: usize) -> Option<JsonLite> {
        self.index += 1;
        self.skip_whitespace();
        let mut entries: Vec<(String, JsonLite)> = Vec::new();
        if self.bytes.get(self.index) == Some(&b'}') {
            self.index += 1;
            return Some(JsonLite::Object(entries));
        }
        loop {
            self.skip_whitespace();
            if self.bytes.get(self.index) != Some(&b'"') {
                return None;
            }
            let key = self.parse_string()?;
            self.skip_whitespace();
            if self.bytes.get(self.index) != Some(&b':') {
                return None;
            }
            self.index += 1;
            let value = self.parse_value(depth)?;
            if let Some(existing) = entries.iter_mut().find(|(name, _)| name == &key) {
                existing.1 = value;
            } else {
                entries.push((key, value));
            }
            self.skip_whitespace();
            match self.bytes.get(self.index) {
                Some(b',') => {
                    self.index += 1;
                }
                Some(b'}') => {
                    self.index += 1;
                    break;
                }
                _ => return None,
            }
        }
        Some(JsonLite::Object(entries))
    }

    fn parse_array(&mut self, depth: usize) -> Option<JsonLite> {
        self.index += 1;
        self.skip_whitespace();
        let mut items = Vec::new();
        if self.bytes.get(self.index) == Some(&b']') {
            self.index += 1;
            return Some(JsonLite::Array(items));
        }
        loop {
            let value = self.parse_value(depth)?;
            items.push(value);
            self.skip_whitespace();
            match self.bytes.get(self.index) {
                Some(b',') => {
                    self.index += 1;
                }
                Some(b']') => {
                    self.index += 1;
                    break;
                }
                _ => return None,
            }
        }
        Some(JsonLite::Array(items))
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.bytes.get(self.index) != Some(&b'"') {
            return None;
        }
        self.index += 1;
        let mut output = String::new();
        while self.index < self.bytes.len() {
            let byte = self.bytes[self.index];
            if byte == b'"' {
                self.index += 1;
                return Some(output);
            }
            if byte == b'\\' {
                self.index += 1;
                let escape = *self.bytes.get(self.index)?;
                self.index += 1;
                match escape {
                    b'"' => output.push('"'),
                    b'\\' => output.push('\\'),
                    b'/' => output.push('/'),
                    b'b' => output.push('\u{08}'),
                    b'f' => output.push('\u{0c}'),
                    b'n' => output.push('\n'),
                    b'r' => output.push('\r'),
                    b't' => output.push('\t'),
                    b'u' => {
                        let first = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&first) {
                            if self.bytes.get(self.index) == Some(&b'\\')
                                && self.bytes.get(self.index + 1) == Some(&b'u')
                            {
                                self.index += 2;
                                let second = self.parse_hex4()?;
                                if (0xDC00..=0xDFFF).contains(&second) {
                                    let combined = 0x10000
                                        + ((u32::from(first) - 0xD800) << 10)
                                        + (u32::from(second) - 0xDC00);
                                    output.push(char::from_u32(combined).unwrap_or('\u{FFFD}'));
                                } else {
                                    output.push('\u{FFFD}');
                                    output.push(
                                        char::from_u32(u32::from(second)).unwrap_or('\u{FFFD}'),
                                    );
                                }
                            } else {
                                output.push('\u{FFFD}');
                            }
                        } else if (0xDC00..=0xDFFF).contains(&first) {
                            output.push('\u{FFFD}');
                        } else {
                            output.push(char::from_u32(u32::from(first)).unwrap_or('\u{FFFD}'));
                        }
                    }
                    _ => return None,
                }
                continue;
            }
            if byte < 0x20 {
                return None;
            }
            if byte < 0x80 {
                output.push(byte as char);
                self.index += 1;
            } else {
                let rest = &self.text[self.index..];
                let character = rest.chars().next()?;
                output.push(character);
                self.index += character.len_utf8();
            }
        }
        None
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let slice = self.text.get(self.index..self.index + 4)?;
        let value = u16::from_str_radix(slice, 16).ok()?;
        self.index += 4;
        Some(value)
    }

    fn parse_number(&mut self) -> Option<String> {
        let start = self.index;
        if self.bytes.get(self.index) == Some(&b'-') {
            self.index += 1;
        }
        match self.bytes.get(self.index)? {
            b'0' => {
                self.index += 1;
            }
            b'1'..=b'9' => {
                while matches!(self.bytes.get(self.index), Some(b'0'..=b'9')) {
                    self.index += 1;
                }
            }
            _ => return None,
        }
        if self.bytes.get(self.index) == Some(&b'.') {
            self.index += 1;
            let fraction_start = self.index;
            while matches!(self.bytes.get(self.index), Some(b'0'..=b'9')) {
                self.index += 1;
            }
            if self.index == fraction_start {
                return None;
            }
        }
        if matches!(self.bytes.get(self.index), Some(b'e' | b'E')) {
            self.index += 1;
            if matches!(self.bytes.get(self.index), Some(b'+' | b'-')) {
                self.index += 1;
            }
            let exponent_start = self.index;
            while matches!(self.bytes.get(self.index), Some(b'0'..=b'9')) {
                self.index += 1;
            }
            if self.index == exponent_start {
                return None;
            }
        }
        Some(self.text[start..self.index].to_owned())
    }
}
