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
        if value.contains('\n') {
            let normalized = value.replace("\r\n", "\n");
            let chomp = if normalized.ends_with('\n') {
                "|"
            } else {
                "|-"
            };
            self.line(format!("{prefix}{key}: {chomp}"));
            let extra = if prefix.is_empty() { 1 } else { 2 };
            self.indent_by(extra);
            let body = normalized.strip_suffix('\n').unwrap_or(&normalized);
            for line in body.split('\n') {
                if line.is_empty() {
                    self.out.push('\n');
                } else {
                    self.line(line);
                }
            }
            self.dedent_by(extra);
        } else if needs_yaml_quoting(value) {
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

fn needs_yaml_quoting(value: &str) -> bool {
    if value.is_empty()
        || value.starts_with(char::is_whitespace)
        || value.ends_with(char::is_whitespace)
        || value.contains(": ")
        || value.ends_with(':')
        || value.contains(" #")
        || value.chars().any(|c| c.is_control())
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
