use sha2::{Digest, Sha256};
use std::io;
use std::path::Path;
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
    let raw = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(val) => val,
        Err(std::env::VarError::NotPresent) => return None,
        Err(std::env::VarError::NotUnicode(_)) => {
            crate::ui::warning!("⚠️  Warning: ignoring non-UTF-8 SOURCE_DATE_EPOCH");
            return None;
        }
    };
    match raw.trim().parse::<i64>() {
        Ok(v) => Some(v),
        Err(err) => {
            crate::ui::warning!("⚠️  Warning: ignoring invalid SOURCE_DATE_EPOCH={raw:?}: {err}");
            None
        }
    }
}

/// Returns a DateTime representing the value of the `SOURCE_DATE_EPOCH` environment variable.
/// Note that the earliest timestamp a zip file can represent is 1980-01-01.
pub(crate) fn zip_mtime() -> DateTime {
    let Some(epoch) = source_date_epoch() else {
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
