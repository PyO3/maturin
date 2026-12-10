/// A minimal YAML writer that tracks indentation level.
///
/// Each `line()` call prepends `level * 2` spaces. Use `indent()`/`dedent()`
/// to manage nesting. This removes hardcoded indentation from the YAML
/// generation code.
pub(super) struct Yaml<'a> {
    out: &'a mut String,
    level: usize,
}

impl<'a> Yaml<'a> {
    pub(super) fn new(out: &'a mut String, level: usize) -> Self {
        Self { out, level }
    }

    /// Write a single line at the current indentation level.
    pub(super) fn line(&mut self, s: impl AsRef<str>) -> &mut Self {
        self.out.push_str(&"  ".repeat(self.level));
        self.out.push_str(s.as_ref());
        self.out.push('\n');
        self
    }

    /// Write a `key: value` mapping entry at the current indentation level,
    /// using a YAML literal block scalar for multiline strings and quoting
    /// values that would otherwise be parsed ambiguously by YAML.
    pub(super) fn field(&mut self, key: &str, value: &str) -> &mut Self {
        self.write_key_value("", key, value)
    }

    /// Write a `- key: value` sequence-mapping entry at the current indentation level.
    pub(super) fn list_field(&mut self, key: &str, value: &str) -> &mut Self {
        self.write_key_value("- ", key, value)
    }

    fn write_key_value(&mut self, prefix: &str, key: &str, value: &str) -> &mut Self {
        let has_unsafe_block_chars = value
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            || has_bare_cr(value);
        if value.contains('\n') && !has_unsafe_block_chars {
            let normalized = value.replace("\r\n", "\n");
            let chomp = if normalized.ends_with("\n\n") {
                "+"
            } else if normalized.ends_with('\n') {
                ""
            } else {
                "-"
            };
            let extra = if prefix.is_empty() { 1 } else { 2 };
            let body = if chomp == "+" {
                normalized.as_str()
            } else {
                normalized.strip_suffix('\n').unwrap_or(&normalized)
            };
            let first_non_empty_indented = body
                .split('\n')
                .find(|line| !line.is_empty())
                .is_some_and(|line| line.starts_with(' '));
            let indent_indicator = if first_non_empty_indented {
                (extra * 2).to_string()
            } else {
                String::new()
            };
            self.line(format!("{prefix}{key}: |{indent_indicator}{chomp}"));
            self.indent_by(extra);
            for line in body.split('\n') {
                if line.is_empty() {
                    self.out.push('\n');
                } else {
                    self.line(line);
                }
            }
            self.dedent_by(extra);
        } else if value.contains('\n') || needs_yaml_quoting(value) {
            let quoted = quote_yaml_scalar(value);
            self.line(format!("{prefix}{key}: {quoted}"));
        } else {
            self.line(format!("{prefix}{key}: {value}"));
        }
        self
    }

    pub(super) fn indent_by(&mut self, n: usize) -> &mut Self {
        self.level += n;
        self
    }

    pub(super) fn indent(&mut self) -> &mut Self {
        self.indent_by(1)
    }

    pub(super) fn dedent_by(&mut self, n: usize) -> &mut Self {
        debug_assert!(self.level >= n);
        self.level -= n;
        self
    }

    pub(super) fn dedent(&mut self) -> &mut Self {
        self.dedent_by(1)
    }
}

fn has_bare_cr(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'\r' && bytes.get(i + 1) != Some(&b'\n'))
}

fn is_yaml_non_string_scalar(value: &str) -> bool {
    // YAML 1.2 Core Schema null, boolean, document markers, and numeric scalars
    if matches!(
        value,
        "~" | "null"
            | "Null"
            | "NULL"
            | "true"
            | "True"
            | "TRUE"
            | "false"
            | "False"
            | "FALSE"
            | "---"
            | "..."
            | ".inf"
            | ".Inf"
            | ".INF"
            | "+.inf"
            | "+.Inf"
            | "+.INF"
            | "-.inf"
            | "-.Inf"
            | "-.INF"
            | ".nan"
            | ".NaN"
            | ".NAN"
    ) {
        return true;
    }
    if value.parse::<i64>().is_ok() || value.parse::<f64>().is_ok() {
        return true;
    }
    let unsigned = value.strip_prefix(['+', '-']).unwrap_or(value);
    if let Some(hex) = unsigned.strip_prefix("0x") {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some(oct) = unsigned.strip_prefix("0o") {
        return !oct.is_empty() && oct.bytes().all(|b| matches!(b, b'0'..=b'7'));
    }
    false
}

fn needs_yaml_quoting(value: &str) -> bool {
    if value.is_empty()
        || value.starts_with(char::is_whitespace)
        || value.ends_with(char::is_whitespace)
        || value.contains(": ")
        || value.ends_with(':')
        || value.contains(" #")
        || value.chars().any(|c| c.is_control())
        || is_yaml_non_string_scalar(value)
    {
        return true;
    }
    matches!(
        value.as_bytes()[0],
        b'#' | b'&'
            | b'*'
            | b'!'
            | b'|'
            | b'>'
            | b'\''
            | b'"'
            | b'%'
            | b'@'
            | b'`'
            | b'?'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b','
    ) || value == "-"
        || value.starts_with("- ")
}

fn quote_yaml_scalar(value: &str) -> String {
    if value.chars().any(|c| c.is_control()) {
        // Use JSON double-quoted string (valid YAML 1.2) when control chars are present.
        serde_json::to_string(value).unwrap_or_else(|_| format!("'{}'", value.replace('\'', "''")))
    } else {
        format!("'{}'", value.replace('\'', "''"))
    }
}
