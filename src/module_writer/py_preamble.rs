/// Update `paren_depth` for a line of Python code, ignoring comments (`#...`),
/// and return whether the line ends with an explicit line continuation `\`.
fn scan_continuation_line(line: &[u8], paren_depth: &mut usize) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut code_end = line.len();

    for (idx, &b) in line.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_single {
            if b == b'\\' {
                escaped = true;
            } else if b == b'\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            continue;
        }
        match b {
            b'#' => {
                code_end = idx;
                break;
            }
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'(' => *paren_depth += 1,
            b')' => *paren_depth = paren_depth.saturating_sub(1),
            _ => {}
        }
    }

    let code = &line[..code_end];
    code.iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .is_some_and(|i| code[i] == b'\\')
}

/// Check whether `trimmed` starts with a `from __future__` import statement
/// (allowing arbitrary ASCII spaces/tabs between `from` and `__future__`, and
/// requiring a word boundary after `__future__`).
fn is_future_import_start(trimmed: &[u8]) -> bool {
    let Some(rest) = trimmed.strip_prefix(b"from") else {
        return false;
    };
    let ws_len = rest
        .iter()
        .take_while(|&&b| b == b' ' || b == b'\t')
        .count();
    if ws_len == 0 {
        return false;
    }
    let Some(after_future) = rest[ws_len..].strip_prefix(b"__future__") else {
        return false;
    };
    after_future
        .first()
        .is_some_and(|&b| b == b' ' || b == b'\t' || b == b'\\')
}

/// Scan a Python string literal (single- or triple-quoted, with optional `r`/`u` prefix)
/// starting at `trimmed_start` in `content`, returning the index immediately after the
/// closing quote if valid.
fn scan_docstring_end(content: &[u8], trimmed_start: usize) -> Option<usize> {
    let rest = &content[trimmed_start..];
    let (is_raw, prefix_len) = match rest.first().copied() {
        Some(b'r' | b'R') => (true, 1),
        Some(b'u' | b'U') => (false, 1),
        _ => (false, 0),
    };
    let after_prefix = &rest[prefix_len..];
    let (quote_char, is_triple) = if after_prefix.starts_with(b"\"\"\"") {
        (b'"', true)
    } else if after_prefix.starts_with(b"'''") {
        (b'\'', true)
    } else if after_prefix.starts_with(b"\"") {
        (b'"', false)
    } else if after_prefix.starts_with(b"'") {
        (b'\'', false)
    } else {
        return None;
    };

    let quote_len = if is_triple { 3 } else { 1 };
    let mut i = trimmed_start + prefix_len + quote_len;
    let mut backslashes = 0usize;

    while i < content.len() {
        let b = content[i];
        if !is_triple && (b == b'\n' || b == b'\r') {
            if !is_raw && backslashes % 2 == 1 {
                backslashes = 0;
                if b == b'\r' && content.get(i + 1) == Some(&b'\n') {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            // Unterminated single-line string literal
            return None;
        }
        if b == b'\\' {
            backslashes += 1;
            i += 1;
            continue;
        }
        let escaped = backslashes % 2 == 1;
        backslashes = 0;

        if !escaped {
            if is_triple {
                if i + 3 <= content.len()
                    && content[i] == quote_char
                    && content[i + 1] == quote_char
                    && content[i + 2] == quote_char
                {
                    return Some(i + 3);
                }
            } else if b == quote_char {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

/// Find the byte position in a Python file where injected code should be inserted.
///
/// Returns the byte offset right after the module preamble, which includes:
/// 1. UTF-8 BOM (if present)
/// 2. Shebang line (if present)
/// 3. Encoding declaration (first or second line, per PEP 263)
/// 4. Module docstring (if present)
/// 5. All `from __future__` import statements
///
/// This ensures injected code (e.g., DLL loader patches) doesn't break:
/// - File encoding detection
/// - The module's `__doc__` attribute
/// - Python's requirement that `from __future__` imports precede other statements
///
/// This uses a line-oriented byte heuristic rather than parsing Python syntax.
pub(super) fn find_python_insertion_point(content: &[u8]) -> usize {
    let mut pos = 0;

    // Skip UTF-8 BOM if present
    if content.starts_with(b"\xef\xbb\xbf") {
        pos = 3;
    }

    // Helper to find end of current line (including `\r\n`, `\n`, or standalone `\r`)
    let find_line_end = |start: usize| -> usize {
        let bytes = &content[start..];
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                return start + i + 1;
            }
            if b == b'\r' {
                return if bytes.get(i + 1) == Some(&b'\n') {
                    start + i + 2
                } else {
                    start + i + 1
                };
            }
        }
        content.len()
    };

    // Helper to check if a line is a comment or blank
    let is_comment_or_blank = |line: &[u8]| -> bool {
        let trimmed = line
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map(|i| &line[i..])
            .unwrap_or(&[]);
        trimmed.is_empty() || trimmed.starts_with(b"#")
    };

    // Helper to check for encoding declaration (PEP 263)
    // Must be a comment line containing "coding" followed by ":" or "="
    let is_encoding_line = |line: &[u8]| -> bool {
        let trimmed = line
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map(|i| &line[i..])
            .unwrap_or(&[]);
        if !trimmed.starts_with(b"#") {
            return false;
        }
        let comment = &trimmed[1..];
        // Match PEP 263 pattern: "coding" followed by ":" or "="
        comment
            .windows(7)
            .any(|w| &w[..6] == b"coding" && (w[6] == b':' || w[6] == b'='))
    };

    // Skip shebang (must be first line)
    let pos_after_bom = pos;
    if pos < content.len() {
        let line_end = find_line_end(pos);
        let line = &content[pos..line_end];
        if line.starts_with(b"#!") {
            pos = line_end;
        }
    }

    // Skip encoding declaration if present in the first two physical lines (PEP 263).
    // If we consumed a shebang above, we only need to check the next line.
    // Otherwise check both the first and second lines using a separate cursor so
    // line 2 is actually inspected when line 1 is not an encoding comment.
    let lines_to_check: usize = if pos > pos_after_bom { 1 } else { 2 };
    let mut scan_pos = pos;
    for _ in 0..lines_to_check {
        if scan_pos >= content.len() {
            break;
        }
        let line_end = find_line_end(scan_pos);
        let line = &content[scan_pos..line_end];
        if is_encoding_line(line) {
            pos = line_end;
            break;
        }
        // Per PEP 263, line 2 is only inspected for an encoding cookie if line 1
        // is a comment or blank line; never advance past code or a docstring start.
        if !is_comment_or_blank(line) {
            break;
        }
        scan_pos = line_end;
    }

    // Track minimum insertion point (after BOM/shebang/encoding)
    let mut insertion_point = pos;

    // Skip blank lines and comments before docstring
    while pos < content.len() {
        let line_end = find_line_end(pos);
        let line = &content[pos..line_end];
        if is_comment_or_blank(line) {
            pos = line_end;
            insertion_point = pos;
        } else {
            break;
        }
    }

    // Check for module docstring (single- or triple-quoted string as first statement)
    if pos < content.len() {
        let trimmed_start = content[pos..]
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map(|i| pos + i)
            .unwrap_or(pos);

        if let Some(mut end_idx) = scan_docstring_end(content, trimmed_start) {
            // Support implicitly concatenated string literals in a docstring
            // (e.g. `"Line 1 " "Line 2"` or `"Line 1 " \\\n"Line 2"`).
            loop {
                let mut next = end_idx;
                while next < content.len() && matches!(content[next], b' ' | b'\t') {
                    next += 1;
                }
                if content.get(next) == Some(&b'\\') {
                    if content.get(next + 1) == Some(&b'\r')
                        && content.get(next + 2) == Some(&b'\n')
                    {
                        next += 3;
                    } else if matches!(content.get(next + 1), Some(b'\n' | b'\r')) {
                        next += 2;
                    } else {
                        break;
                    }
                    while next < content.len() && matches!(content[next], b' ' | b'\t') {
                        next += 1;
                    }
                }
                if let Some(next_end) = scan_docstring_end(content, next) {
                    end_idx = next_end;
                } else {
                    break;
                }
            }
            // Only treat it as a standalone docstring statement if the remainder of
            // its closing line is whitespace / comment (not e.g. `"a" + "b"`).
            let line_end = find_line_end(end_idx);
            let trailing = &content[end_idx..line_end];
            if is_comment_or_blank(trailing) {
                pos = line_end;
                insertion_point = pos;
            }
        }
    }

    // Now scan for `from __future__` imports
    let mut in_future_import = false;
    let mut paren_depth: usize = 0;

    while pos < content.len() {
        let line_end = find_line_end(pos);
        let line = &content[pos..line_end];

        if in_future_import {
            let ends_with_backslash = scan_continuation_line(line, &mut paren_depth);
            if paren_depth == 0 && !ends_with_backslash {
                in_future_import = false;
                insertion_point = line_end;
            }
        } else {
            let trimmed_start = line
                .iter()
                .position(|b| !b.is_ascii_whitespace())
                .unwrap_or(line.len());

            if is_future_import_start(&line[trimmed_start..]) {
                paren_depth = 0;
                let ends_with_backslash = scan_continuation_line(line, &mut paren_depth);
                if paren_depth > 0 || ends_with_backslash {
                    in_future_import = true;
                } else {
                    insertion_point = line_end;
                }
            } else if !is_comment_or_blank(line) {
                // Non-future import statement found, stop scanning
                break;
            }
        }

        pos = line_end;
    }

    insertion_point
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_find_python_insertion_point() {
        use super::find_python_insertion_point;

        // No __future__ imports, no preamble
        assert_eq!(find_python_insertion_point(b"import os\n"), 0);

        // With __future__ import
        let content = b"from __future__ import annotations\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 35); // after the newline

        // Multiple __future__ imports
        let content =
            b"from __future__ import annotations\nfrom __future__ import division\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 67);

        // Docstring then __future__ - insertion after __future__, not after docstring
        let content = b"\"\"\"Docstring.\"\"\"\nfrom __future__ import annotations\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 52);

        // Docstring only (no __future__) - insertion after docstring
        let content = b"\"\"\"Module docstring.\"\"\"\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 24);

        // Empty content
        assert_eq!(find_python_insertion_point(b""), 0);

        // Multi-line parenthesized __future__ import
        let content = b"from __future__ import (\n    annotations,\n)\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 44); // after closing paren line

        // Backslash-continued __future__ import
        let content = b"from __future__ import annotations, \\\n    division\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 51); // after continuation line

        // UTF-8 BOM should be skipped
        let content = b"\xef\xbb\xbfimport os\n";
        assert_eq!(find_python_insertion_point(content), 3); // after BOM

        // UTF-8 BOM with __future__
        let content = b"\xef\xbb\xbffrom __future__ import annotations\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 38); // BOM(3) + future line(35)

        // Shebang line
        let content = b"#!/usr/bin/env python\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 22); // after shebang

        // Shebang + encoding
        let content = b"#!/usr/bin/env python\n# -*- coding: utf-8 -*-\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 46); // after encoding line

        // Shebang + encoding + __future__
        let content =
            b"#!/usr/bin/env python\n# -*- coding: utf-8 -*-\nfrom __future__ import annotations\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 81);

        // Encoding only (no shebang)
        let content = b"# coding: utf-8\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 16);

        // Raw docstring
        let content = b"r\"\"\"Raw docstring.\"\"\"\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 22);

        // Single-quoted docstring
        let content = b"'''Single quoted docstring.'''\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 31);

        // Multi-line docstring
        let content = b"\"\"\"Multi-line\ndocstring.\"\"\"\nimport os\n";
        assert_eq!(find_python_insertion_point(content), 28);

        // Windows CRLF docstring must skip past `\r\n`, not insert before `\r\n`
        let content = b"\"\"\"Windows docstring.\"\"\"\r\nimport os\r\n";
        assert_eq!(
            find_python_insertion_point(content),
            "\"\"\"Windows docstring.\"\"\"\r\n".len()
        );

        // PEP 263 encoding comment on line 2 (after a non-shebang comment)
        let content = b"# Copyright\n# -*- coding: utf-8 -*-\nimport os\n";
        assert_eq!(
            find_python_insertion_point(content),
            "# Copyright\n# -*- coding: utf-8 -*-\n".len()
        );

        // Escaped triple quote inside docstring must not terminate prematurely
        let content = b"\"\"\"Contains \\\"\"\" inside.\"\"\"\nimport os\n";
        assert_eq!(
            find_python_insertion_point(content),
            "\"\"\"Contains \\\"\"\" inside.\"\"\"\n".len()
        );

        // Single-quoted module docstring
        let content =
            b"\"Single-line docstring.\"\nfrom __future__ import annotations\nimport os\n";
        assert_eq!(
            find_python_insertion_point(content),
            "\"Single-line docstring.\"\nfrom __future__ import annotations\n".len()
        );

        // PEP 263 line-2 scan must not advance past non-comment line 1 (docstring or code)
        let content = b"\"\"\"\n# encoding: utf-8\n\"\"\"\nfrom ._ext import foo\n";
        assert_eq!(
            find_python_insertion_point(content),
            "\"\"\"\n# encoding: utf-8\n\"\"\"\n".len()
        );
        let content = b"from ._ext import foo\n# encoding: note\n";
        assert_eq!(find_python_insertion_point(content), 0);

        // Single-quoted docstring with backslash line continuation
        let content = b"\"Module \\\ndocstring\"\nfrom __future__ import annotations\nimport os\n";
        assert_eq!(
            find_python_insertion_point(content),
            "\"Module \\\ndocstring\"\nfrom __future__ import annotations\n".len()
        );

        // Implicitly concatenated docstring
        let content = b"\"Line 1 \" \"Line 2\"\nfrom __future__ import annotations\nimport os\n";
        assert_eq!(
            find_python_insertion_point(content),
            "\"Line 1 \" \"Line 2\"\nfrom __future__ import annotations\n".len()
        );

        // CR-only line endings (PEP 278)
        let content = b"from __future__ import annotations\rimport os\r";
        assert_eq!(
            find_python_insertion_point(content),
            "from __future__ import annotations\r".len()
        );
    }
}
