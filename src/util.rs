use sha2::{Digest, Sha256};
use std::io;
use std::path::{Component, Path, PathBuf};
use zip::DateTime;

use fs_err as fs;

pub(crate) fn sha256_hex(hash: &[u8]) -> String {
    use std::fmt::Write;

    let mut hex = String::with_capacity(hash.len() * 2);
    for b in hash {
        write!(hex, "{b:02x}").unwrap();
    }
    hex
}

/// Wrapper that implements [`io::Write`] for any [`Digest`] hasher,
/// restoring the `io::copy` pattern removed in digest 0.11.
pub(crate) struct DigestWriter<D>(pub D);

impl<D: Digest> io::Write for DigestWriter<D> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Normalize a Python distribution name per PEP 503 (`re.sub(r"[-_.]+", "-", name).lower()`).
pub(crate) fn normalize_pep503_name(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut prev_sep = false;
    for ch in name.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !prev_sep {
                normalized.push('-');
                prev_sep = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                normalized.push(lc);
            }
            prev_sep = false;
        }
    }
    normalized
}

/// Calculate the sha256 of a file
pub(crate) fn hash_file(path: impl AsRef<Path>) -> Result<String, io::Error> {
    let mut file = fs::File::open(path.as_ref())?;
    let mut w = DigestWriter(Sha256::new());
    io::copy(&mut file, &mut w)?;
    Ok(sha256_hex(w.0.finalize().as_slice()))
}

/// Parse the `SOURCE_DATE_EPOCH` environment variable if set.
///
/// Logs a warning and returns `None` if the variable is non-UTF-8 or not a valid integer.
pub(crate) fn source_date_epoch() -> Option<i64> {
    match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(val) => parse_source_date_epoch(&val),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            crate::ui::warning!("⚠️  Warning: ignoring non-UTF-8 SOURCE_DATE_EPOCH");
            None
        }
    }
}

pub(crate) fn parse_source_date_epoch(raw: &str) -> Option<i64> {
    match raw.trim().parse::<i64>() {
        Ok(v) => Some(v),
        Err(err) => {
            crate::ui::warning!("⚠️  Warning: ignoring invalid SOURCE_DATE_EPOCH={raw:?}: {err}");
            None
        }
    }
}

pub(crate) fn sdist_mtime_from_epoch(epoch: Option<i64>) -> Option<u64> {
    epoch.and_then(|epoch| {
        u64::try_from(epoch).ok().or_else(|| {
            tracing::warn!("SOURCE_DATE_EPOCH={epoch} is negative, ignoring for sdist");
            None
        })
    })
}

/// Returns a DateTime representing the value of the `SOURCE_DATE_EPOCH` environment variable.
/// Note that the earliest timestamp a zip file can represent is 1980-01-01.
pub(crate) fn zip_mtime() -> DateTime {
    zip_mtime_from_epoch(source_date_epoch())
}

pub(crate) fn zip_mtime_from_epoch(epoch: Option<i64>) -> DateTime {
    let Some(epoch) = epoch else {
        return DateTime::default();
    };
    let dt = match time::OffsetDateTime::from_unix_timestamp(epoch) {
        Ok(dt) => dt,
        Err(err) => {
            crate::ui::warning!(
                "⚠️  Warning: ignoring out-of-range SOURCE_DATE_EPOCH={epoch}: {err}"
            );
            return DateTime::default();
        }
    };
    let dt = time::PrimitiveDateTime::new(dt.date(), dt.time());
    match DateTime::try_from(dt) {
        Ok(zip_dt) => zip_dt,
        Err(_) => {
            // Zip format timestamps start at 1980-01-01 00:00:00 (DateTime::default()).
            tracing::debug!(
                "SOURCE_DATE_EPOCH={epoch} is outside ZIP timestamp range; clamping to default"
            );
            DateTime::default()
        }
    }
}

/// Normalize `.` and `..` components lexically without following symlinks.
///
/// Unlike `normpath::PathExt::normalize` (which calls `canonicalize` on Unix),
/// this never touches the filesystem, so symlinked paths keep their logical
/// location under a parent directory (for example, `strip_prefix(python_dir)`).
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut components = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match components.last() {
                Some(Component::Normal(_)) => {
                    components.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {
                    // Clamp `..` at the filesystem root (`/a/../../x` -> `/x`).
                }
                None | Some(Component::ParentDir | Component::CurDir) => {
                    components.push(comp);
                }
            },
            other => components.push(other),
        }
    }
    if components.is_empty() && !path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        components.iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn source_date_epoch_parsing_and_clamping() {
        assert_eq!(parse_source_date_epoch("0"), Some(0));
        assert_eq!(parse_source_date_epoch(" 1700000000 "), Some(1_700_000_000));
        assert_eq!(parse_source_date_epoch("-5"), Some(-5));
        assert_eq!(parse_source_date_epoch("not-a-number"), None);

        assert_eq!(sdist_mtime_from_epoch(None), None);
        assert_eq!(sdist_mtime_from_epoch(Some(0)), Some(0));
        assert_eq!(sdist_mtime_from_epoch(Some(1)), Some(1));
        assert_eq!(sdist_mtime_from_epoch(Some(-5)), None);

        let default_dt: time::PrimitiveDateTime = zip_mtime_from_epoch(None).try_into().unwrap();
        assert_eq!(default_dt, datetime!(1980-01-01 0:00));

        let clamped_zero: time::PrimitiveDateTime =
            zip_mtime_from_epoch(Some(0)).try_into().unwrap();
        assert_eq!(clamped_zero, datetime!(1980-01-01 0:00));

        let valid_zip_dt: time::PrimitiveDateTime =
            zip_mtime_from_epoch(Some(315_532_800)).try_into().unwrap();
        assert_eq!(valid_zip_dt, datetime!(1980-01-01 0:00));

        let later_zip_dt: time::PrimitiveDateTime = zip_mtime_from_epoch(Some(1_700_000_000))
            .try_into()
            .unwrap();
        assert_eq!(later_zip_dt, datetime!(2023-11-14 22:13:20));
    }

    #[test]
    fn normalize_lexical_handles_relative_parent_root_clamping_and_curdir() {
        let cases = [
            ("../../x", "../../x"),
            ("../a/../b", "../b"),
            ("/a/../../x", "/x"),
            ("./a/./b/../c", "a/c"),
            (".", "."),
            ("a/..", "."),
            ("", ""),
        ];
        for (input, expected) in cases {
            assert_eq!(
                normalize_lexical(Path::new(input)),
                Path::new(expected),
                "normalize_lexical({input:?}) should equal {expected:?}"
            );
        }
    }
}
