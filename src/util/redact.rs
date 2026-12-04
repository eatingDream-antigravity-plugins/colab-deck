use serde_json::Value;

/// Remove literal secrets and common credential formats before exposing diagnostics.
pub fn redact_secrets(input: &str, secrets: &[String]) -> String {
    if !input.contains('\n') && !line_may_need_redaction(input, secrets) {
        return input.to_owned();
    }
    let mut redactor = DiagnosticRedactor::new(secrets);
    input
        .split_inclusive('\n')
        .map(|line| redactor.line(line))
        .collect()
}

fn redact_string_in_place(s: &mut String, secrets: &[String]) {
    if !s.contains('\n') && !line_may_need_redaction(s, secrets) {
        return;
    }
    let mut redactor = DiagnosticRedactor::new(secrets);
    if !s.contains('\n') {
        if let Some(clean) = redactor.line_if_changed(s) {
            *s = clean;
        }
    } else {
        *s = s
            .split_inclusive('\n')
            .map(|line| redactor.line(line))
            .collect();
    }
}

#[inline]
fn scan_triggers(bytes: &[u8]) -> (bool, bool, bool, bool) {
    let (mut assign, mut dash, mut b_ch, mut tok) = (false, false, false, false);
    for &b in bytes {
        match b {
            b':' | b'=' => assign = true,
            b'-' => dash = true,
            b'b' | b'B' => b_ch = true,
            b'_' | b'.' | b'/' => tok = true,
            _ => {}
        }
    }
    (assign, dash, b_ch, tok)
}

#[inline]
fn contains_literal_secret(text: &str, secrets: &[String]) -> bool {
    secrets.iter().flat_map(|s| s.lines()).any(|secret| {
        let trimmed = secret.trim();
        !trimmed.is_empty() && text.contains(secret)
    })
}

#[inline]
fn line_may_need_redaction(text: &str, secrets: &[String]) -> bool {
    let (assign, dash, b_ch, tok) = scan_triggers(text.as_bytes());
    if assign || (dash && text.len() >= 16) || (b_ch && text.len() >= 7) || tok {
        return true;
    }
    contains_literal_secret(text, secrets)
}

pub(crate) fn value_contains_literal(value: &Value, needles: &[String]) -> bool {
    if needles.is_empty() {
        return false;
    }
    match value {
        Value::String(s) => contains_literal_secret(s, needles),
        Value::Array(arr) => arr.iter().any(|v| value_contains_literal(v, needles)),
        Value::Object(map) => map.iter().any(|(k, v)| {
            contains_literal_secret(k, needles) || value_contains_literal(v, needles)
        }),
        _ => false,
    }
}

// Separate diagnostic keywords in the binary string table as well as at runtime.
const CREDENTIAL_FIELDS: &str = "access_token refresh_token id_token oauth_token \
    runtime_proxy_token client_secret private_key api_key hf_token x-colab-runtime-proxy-token \
    x-goog-colab-token proxy_token token authorization credentials adc_credentials \
    oauth_credentials cookie set-cookie ";
const TOKEN_PREFIXES: &str = "hf_ ya29. 1// ";

enum SecretSpan {
    Pem(String),
    Value,
    Quoted {
        quote: char,
        escaped: bool,
    },
    Container {
        depth: usize,
        quote: Option<char>,
        escaped: bool,
    },
}

pub(crate) struct DiagnosticRedactor<'a> {
    secrets: &'a [String],
    span: Option<SecretSpan>,
}

impl<'a> DiagnosticRedactor<'a> {
    pub(crate) fn new(secrets: &'a [String]) -> Self {
        Self {
            secrets,
            span: None,
        }
    }

    pub(crate) fn line(&mut self, input: &str) -> String {
        self.line_if_changed(input)
            .unwrap_or_else(|| input.to_owned())
    }

    fn line_if_changed(&mut self, input: &str) -> Option<String> {
        let line = input;
        let (has_assign, has_dash, has_b, has_tok) = scan_triggers(line.as_bytes());
        let may_pattern = self.span.is_some()
            || has_assign
            || (has_dash && line.len() >= 16)
            || (has_b && line.len() >= 7)
            || has_tok;
        if !may_pattern {
            if !contains_literal_secret(line, self.secrets) {
                return None;
            }
            let mut clean = line.to_owned();
            for secret in self.secrets.iter().flat_map(|secret| secret.lines()) {
                if !secret.trim().is_empty() && clean.contains(secret) {
                    clean = clean.replace(secret, "***");
                }
            }
            return Some(clean);
        }
        let lower = line.to_ascii_lowercase();
        let mut cursor = 0;
        let mut clean = String::new();
        let mut modified = false;
        while cursor < line.len() {
            let rest = &line[cursor..];
            match self.span.take() {
                Some(SecretSpan::Pem(end)) => {
                    modified = true;
                    if let Some(i) = lower[cursor..].find(&end) {
                        cursor += i + end.len();
                    } else {
                        self.span = Some(SecretSpan::Pem(end));
                        break;
                    }
                }
                Some(SecretSpan::Value) => {
                    modified = true;
                    let value = rest.trim_start_matches([' ', '\t', '\r', '\n']);
                    let start = line.len() - value.len();
                    clean.push_str(&line[cursor..start]);
                    cursor = start;
                    if value.is_empty() {
                        self.span = Some(SecretSpan::Value);
                    } else if let Some((header_len, end)) = pem_header(&lower[start..]) {
                        clean.push_str("***");
                        cursor += header_len;
                        self.span = Some(SecretSpan::Pem(end));
                    } else if let Some(quote @ ('"' | '\'')) = value.chars().next() {
                        clean.push(quote);
                        clean.push_str("***");
                        cursor += 1;
                        self.span = Some(SecretSpan::Quoted {
                            quote,
                            escaped: false,
                        });
                    } else if value.starts_with(['{', '[']) {
                        clean.push_str("***");
                        self.span = Some(SecretSpan::Container {
                            depth: 0,
                            quote: None,
                            escaped: false,
                        });
                    } else if let Some(scheme) = ["bearer", "basic"].into_iter().find(|scheme| {
                        lower[start..].strip_prefix(scheme).is_some_and(|tail| {
                            tail.starts_with(char::is_whitespace) || tail.is_empty()
                        })
                    }) {
                        clean.push_str(&line[start..start + scheme.len()]);
                        cursor += scheme.len();
                        self.span = Some(SecretSpan::Value);
                    } else {
                        clean.push_str("***");
                        let bytes = value.find(secret_delimiter).unwrap_or(value.len());
                        cursor += if bytes == 0 {
                            value.chars().next().unwrap().len_utf8()
                        } else {
                            bytes
                        };
                    }
                }
                Some(SecretSpan::Quoted { quote, mut escaped }) => {
                    modified = true;
                    if let Some(end) = rest.char_indices().find_map(|(index, ch)| {
                        if ch == quote && !escaped {
                            return Some(index);
                        }
                        escaped = ch == '\\' && !escaped;
                        None
                    }) {
                        clean.push(quote);
                        cursor += end + 1;
                    } else {
                        self.span = Some(SecretSpan::Quoted { quote, escaped });
                        break;
                    }
                }
                Some(SecretSpan::Container {
                    mut depth,
                    mut quote,
                    mut escaped,
                }) => {
                    modified = true;
                    let end = rest.char_indices().find_map(|(index, ch)| {
                        if let Some(delimiter) = quote {
                            if ch == delimiter && !escaped {
                                quote = None;
                            }
                            escaped = ch == '\\' && !escaped;
                        } else {
                            match ch {
                                '\'' | '"' => quote = Some(ch),
                                '[' | '{' => depth += 1,
                                ']' | '}' if depth <= 1 => return Some(index),
                                ']' | '}' => depth -= 1,
                                _ => {}
                            }
                        }
                        None
                    });
                    if let Some(end) = end {
                        cursor += end + 1;
                    } else {
                        self.span = Some(SecretSpan::Container {
                            depth,
                            quote,
                            escaped,
                        });
                        break;
                    }
                }
                None => {
                    let mut next = None;
                    let mut select = |start, end, span| {
                        if next.as_ref().is_none_or(|(first, _, _)| start < *first) {
                            next = Some((start, end, span));
                        }
                    };
                    if has_dash && line.len() - cursor >= 16 {
                        for (offset, _) in lower[cursor..].match_indices("-----begin ") {
                            let start = cursor + offset;
                            if let Some((len, footer)) = pem_header(&lower[start..]) {
                                select(start, start + len, Some(SecretSpan::Pem(footer)));
                                break;
                            }
                        }
                    }
                    if has_b && line.len() - cursor >= 7 {
                        for (offset, _) in lower[cursor..].match_indices("bearer") {
                            let index = cursor + offset;
                            let start = index + "bearer".len();
                            if !lower[..index].ends_with(char::is_alphanumeric)
                                && lower[start..].starts_with(char::is_whitespace)
                            {
                                select(start, start, Some(SecretSpan::Value));
                                break;
                            }
                        }
                    }
                    if has_tok {
                        for marker in TOKEN_PREFIXES.split_ascii_whitespace() {
                            for (offset, _) in lower[cursor..].match_indices(marker) {
                                let start = cursor + offset;
                                let len = line[start..]
                                    .find(secret_delimiter)
                                    .unwrap_or(line.len() - start);
                                if marker != "hf_"
                                    || line[start + 3..]
                                        .bytes()
                                        .take_while(u8::is_ascii_alphanumeric)
                                        .count()
                                        >= 12
                                {
                                    select(start, start + len, None);
                                    break;
                                }
                            }
                        }
                    }
                    if has_assign {
                        for field in CREDENTIAL_FIELDS.split_ascii_whitespace() {
                            for (offset, _) in lower[cursor..].match_indices(field) {
                                let start = cursor + offset;
                                if lower[..start]
                                    .ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                                {
                                    continue;
                                }
                                let after = &line[start + field.len()..];
                                let Some(value) = after
                                    .trim_start_matches(['"', '\'', ' ', '\t', '\\'])
                                    .strip_prefix([':', '='])
                                else {
                                    continue;
                                };
                                let position = line.len() - value.len();
                                select(position, position, Some(SecretSpan::Value));
                                break;
                            }
                        }
                    }
                    let Some((start, end, span)) = next else {
                        if modified {
                            clean.push_str(rest);
                        }
                        break;
                    };
                    if !modified {
                        clean.reserve(line.len());
                        modified = true;
                    }
                    clean.push_str(&line[cursor..start]);
                    if span.is_none() || matches!(span, Some(SecretSpan::Pem(_))) {
                        clean.push_str("***");
                    }
                    self.span = span;
                    cursor = end;
                }
            }
        }
        if !modified {
            if !contains_literal_secret(line, self.secrets) {
                return None;
            }
            clean = line.to_owned();
        }
        for secret in self.secrets.iter().flat_map(|secret| secret.lines()) {
            if !secret.trim().is_empty() && clean.contains(secret) {
                clean = clean.replace(secret, "***");
            }
        }
        Some(clean)
    }
}

fn secret_delimiter(c: char) -> bool {
    c.is_whitespace() || "\"'&,;<>])}\\\\\u{60}".contains(c)
}

fn pem_header(input: &str) -> Option<(usize, String)> {
    let prefix = "-----begin ";
    let rest = input.strip_prefix(prefix)?;
    let (label, _) = rest.split_once("-----")?;
    (!label.is_empty()
        && label
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b" -".contains(&c)))
    .then(|| {
        (
            prefix.len() + label.len() + 5,
            format!("-----end {label}-----"),
        )
    })
}

fn is_sensitive_json_key(key: &str) -> bool {
    let mut buf = [0u8; 32];
    if key.len() <= buf.len() {
        for (i, b) in key.bytes().enumerate() {
            buf[i] = if b == b'-' {
                b'_'
            } else {
                b.to_ascii_lowercase()
            };
        }
        let field = &buf[..key.len()];
        return matches!(
            field,
            b"token"
                | b"authorization"
                | b"cookie"
                | b"set_cookie"
                | b"client_secret"
                | b"private_key"
                | b"api_key"
                | b"credentials"
                | b"adc_credentials"
                | b"oauth_credentials"
        ) || field.ends_with(b"_token");
    }
    let field = key.to_ascii_lowercase().replace('-', "_");
    field.ends_with("_token")
}

pub fn redact_json(value: &mut Value, secrets: &[String]) {
    match value {
        Value::String(s) => redact_string_in_place(s, secrets),
        Value::Array(arr) => {
            let mut redactor = DiagnosticRedactor::new(secrets);
            for value in arr {
                if let Value::String(line) = value {
                    if !line.contains('\n') {
                        if let Some(clean) = redactor.line_if_changed(line) {
                            *line = clean;
                        }
                    } else {
                        *line = line
                            .split_inclusive('\n')
                            .map(|line| redactor.line(line))
                            .collect();
                    }
                } else {
                    redactor = DiagnosticRedactor::new(secrets);
                    redact_json(value, secrets);
                }
            }
        }
        Value::Object(map) => {
            let mut key_changed = false;
            for (key, val) in map.iter_mut() {
                if is_sensitive_json_key(key) {
                    *val = Value::String("***".into());
                } else {
                    redact_json(val, secrets);
                }
                if !key_changed && line_may_need_redaction(key, secrets) {
                    let mut r = DiagnosticRedactor::new(secrets);
                    if r.line_if_changed(key).is_some() {
                        key_changed = true;
                    }
                }
            }
            if key_changed {
                for (key, val) in std::mem::take(map) {
                    map.insert(redact_secrets(&key, secrets), val);
                }
            }
        }
        _ => {}
    }
}
