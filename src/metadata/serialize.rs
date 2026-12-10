use super::Metadata24;
use anyhow::Result;
use std::fmt::Write as _;

impl Metadata24 {
    /// Formats the metadata into a list where keys with multiple values
    /// become multiple single-valued key-value pairs. This format is needed for the pypi
    /// uploader and for the METADATA file inside wheels
    pub fn to_vec(&self) -> Vec<(String, String)> {
        let mut fields = vec![
            ("Metadata-Version", self.metadata_version.clone()),
            ("Name", self.name.clone()),
            ("Version", self.version.to_string()),
        ];

        let mut add_vec = |name, values: &[String]| {
            for i in values {
                fields.push((name, i.clone()));
            }
        };

        add_vec("Platform", &self.platform);
        add_vec("Supported-Platform", &self.supported_platform);
        add_vec("Classifier", &self.classifiers);
        add_vec(
            "Requires-Dist",
            &self
                .requires_dist
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<String>>(),
        );
        add_vec("Provides-Dist", &self.provides_dist);
        add_vec("Obsoletes-Dist", &self.obsoletes_dist);
        add_vec("Requires-External", &self.requires_external);
        add_vec("Provides-Extra", &self.provides_extra);

        if let Some(names) = &self.import_names {
            if names.is_empty() {
                // A single empty header declares a distribution with no import names.
                add_vec("Import-Name", &[String::new()]);
            } else {
                add_vec("Import-Name", names);
            }
        }
        add_vec("Import-Namespace", &self.import_namespaces);

        let license_files: Vec<String> = self
            .license_files
            .iter()
            // Use a portable path to ensure the metadata is consistent between Unix and Windows.
            .map(|path| path.display().to_string().replace("\\", "/"))
            .collect();
        add_vec("License-File", &license_files);

        let mut add_option = |name, value: &Option<String>| {
            if let Some(some) = value.clone() {
                fields.push((name, some));
            }
        };

        add_option("Summary", &self.summary);
        add_option("Keywords", &self.keywords);
        add_option("Home-Page", &self.home_page);
        add_option("Download-URL", &self.download_url);
        add_option("Author", &self.author);
        add_option("Author-email", &self.author_email);
        add_option("Maintainer", &self.maintainer);
        add_option("Maintainer-email", &self.maintainer_email);
        // PEP 639
        add_option("License-Expression", &self.license_expression);
        // Deprecated by PEP 639
        add_option("License", &self.license.as_deref().map(fold_header));
        add_option(
            "Requires-Python",
            &self
                .requires_python
                .as_ref()
                .map(|requires_python| requires_python.to_string()),
        );
        add_option("Description-Content-Type", &self.description_content_type);
        // Project-URL is special
        // "A string containing a browsable URL for the project and a label for it, separated by a comma."
        // `Project-URL: Bug Tracker, http://bitbucket.org/tarek/distribute/issues/`
        for (key, value) in self.project_url.iter() {
            fields.push(("Project-URL", format!("{key}, {value}")))
        }

        // Description shall be last, so we can ignore RFC822 and just put the description
        // in the body
        // The borrow checker doesn't like us using add_option here
        if let Some(description) = &self.description {
            fields.push(("Description", description.clone()));
        }

        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect()
    }

    /// Writes the format for the metadata file inside wheels
    pub fn to_file_contents(&self) -> Result<String> {
        let mut fields = self.to_vec();
        let mut out = "".to_string();
        let body = match fields.last() {
            Some((key, description)) if key == "Description" => {
                let desc = description.clone();
                fields.pop().unwrap();
                Some(desc)
            }
            Some((_, _)) => None,
            None => None,
        };

        for (key, value) in fields {
            // Guard against RFC 822 header injection: only `License` is legitimately
            // folded across lines (using `\n\t` continuation indentation). Every other
            // header must remain single-line so raw `\r`/`\n` cannot forge headers or
            // truncate the header block into the Description body.
            if key == "License" {
                writeln!(out, "{key}: {value}")?;
            } else {
                let sanitized = single_line_summary(&value);
                writeln!(out, "{key}: {sanitized}")?;
            }
        }

        if let Some(body) = body {
            writeln!(out, "\n{body}")?;
        }

        Ok(out)
    }
}

/// Join a multi-line description into the single line `Summary` allows.
///
/// A line break inside the `Summary` header ends the header block early, so
/// every field written after it would be read as part of the description.
pub(super) fn single_line_summary(text: &str) -> String {
    text.split(['\r', '\n'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Fold long header field according to RFC 5322 section 2.2.3
/// https://datatracker.ietf.org/doc/html/rfc5322#section-2.2.3
pub(super) fn fold_header(text: &str) -> String {
    // Normalize CRLF and bare CR to LF before wrapping so raw `\r` cannot pass
    // through `textwrap::wrap` (which only splits on `\n`) and forge RFC 822 headers.
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut result = String::with_capacity(normalized.len());

    let options = textwrap::Options::new(78)
        .initial_indent("")
        .subsequent_indent("\t");
    for (i, line) in textwrap::wrap(&normalized, options).iter().enumerate() {
        if i > 0 {
            result.push('\n');
        }
        let line = line.trim_end();
        if line.is_empty() {
            result.push('\t');
        } else {
            result.push_str(line);
        }
    }

    result
}
