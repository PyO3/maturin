use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::io::{self, BufWriter, Read, Write as _};
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::{Result, bail};
use flate2::Compression;
use flate2::write::GzEncoder;
use fs_err as fs;
use fs_err::File;
use normpath::PathExt as _;

use crate::Metadata24;
use crate::archive_source::ArchiveSource;

use super::ModuleWriterInternal;
use super::default_permission;

/// A deterministic, arbitrary, non-zero timestamp that use used as `mtime`
/// of headers when writing sdists.
///
/// This value, copied from the tar crate, corresponds to _Jul 23, 2006_,
/// which is the date of the first commit for what would become Rust.
///
/// This value is used instead of unix epoch 0 because some tools do not handle
/// the 0 value properly (See rust-lang/cargo#9512).
const SDIST_DETERMINISTIC_TIMESTAMP: u64 = 1153704088;

type TarBuilder = tar::Builder<GzEncoder<BufWriter<tempfile::NamedTempFile>>>;

/// Creates a .tar.gz archive containing the source distribution
pub struct SDistWriter {
    tar: Option<TarBuilder>,
    path: PathBuf,
    mtime: u64,
    pax_header_index: u64,
    directories: BTreeSet<PathBuf>,
}

impl super::private::Sealed for SDistWriter {}

impl ModuleWriterInternal for SDistWriter {
    fn add_entry(&mut self, target: impl AsRef<Path>, source: ArchiveSource) -> Result<()> {
        let target = target.as_ref();
        if self.directories.contains(target) {
            bail!(
                "sdist path `{}` is required as a directory",
                target.display()
            );
        }

        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(default_permission(source.executable()));
        set_sdist_header_metadata(&mut header, self.mtime);

        match source {
            ArchiveSource::Generated(source) => {
                let len = source.data.len() as u64;
                self.append_reader(&mut header, target, len, source.data.as_slice())
            }
            ArchiveSource::File(source) => {
                let mut file =
                    File::options()
                        .read(true)
                        .open(&source.path)
                        .with_context(|| {
                            format!("Failed to open file {:?} for reading", source.path)
                        })?;
                let len = file
                    .metadata()
                    .with_context(|| format!("Failed to read metadata for file {:?}", source.path))?
                    .len();
                self.append_reader(&mut header, target, len, &mut file)
            }
        }
    }
}

impl SDistWriter {
    const TEMP_PREFIX: &str = ".maturin-sdist-";
    const TEMP_SUFFIX: &str = ".tmp";

    pub(crate) fn temp_file_glob() -> String {
        format!("{}*{}", Self::TEMP_PREFIX, Self::TEMP_SUFFIX)
    }

    /// Create a source distribution .tar.gz which can be subsequently expanded
    pub fn new(
        out_dir: impl AsRef<Path>,
        metadata24: &Metadata24,
        mtime_override: Option<u64>,
    ) -> Result<Self, io::Error> {
        let out_dir = out_dir.as_ref();
        fs::create_dir_all(out_dir)?;
        let out_dir_norm = out_dir.normalize()?.into_path_buf();
        let path = out_dir_norm.join(format!(
            "{}-{}.tar.gz",
            metadata24.get_distribution_escaped(),
            metadata24.get_version_escaped()
        ));

        Ok(Self {
            tar: None,
            path,
            mtime: mtime_override.unwrap_or(SDIST_DETERMINISTIC_TIMESTAMP),
            pax_header_index: 0,
            directories: BTreeSet::new(),
        })
    }

    // Wait until VirtualWriter starts writing entries. Otherwise `cargo package --list`
    // can pick up the temporary file and the archive can end up reading itself.
    fn tar(&mut self) -> io::Result<&mut TarBuilder> {
        match &mut self.tar {
            Some(tar) => Ok(tar),
            slot @ None => Ok(slot.insert(Self::create_tar(&self.path)?)),
        }
    }

    fn create_tar(path: &Path) -> io::Result<TarBuilder> {
        // Stream into a temporary file in the same directory and persist atomically in
        // `finish()` so an error never leaves a truncated/corrupt archive behind.
        // Request `0o666` on Unix so `open(2)` applies the process umask (matching
        // `File::create`, typically yielding `0o644`) instead of `NamedTempFile`'s `0o600`.
        let mut temp_builder = tempfile::Builder::new();
        temp_builder
            .prefix(Self::TEMP_PREFIX)
            .suffix(Self::TEMP_SUFFIX);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            temp_builder.permissions(std::fs::Permissions::from_mode(0o666));
        }
        let temp_file = temp_builder.tempfile_in(path.parent().unwrap())?;
        let enc = GzEncoder::new(BufWriter::new(temp_file), Compression::default());
        let mut tar = tar::Builder::new(enc);
        tar.mode(tar::HeaderMode::Deterministic);

        Ok(tar)
    }

    /// Record a directory needed to resolve an archived config reference,
    /// including when no packaged file would otherwise create it.
    pub(crate) fn add_directory(&mut self, target: &Path) -> Result<()> {
        portable_path(target)?;
        self.directories.insert(target.to_path_buf());
        Ok(())
    }

    pub(crate) fn directories(&self) -> impl Iterator<Item = &Path> {
        self.directories.iter().map(PathBuf::as_path)
    }

    fn append_reader<R: Read>(
        &mut self,
        header: &mut tar::Header,
        target: &Path,
        len: u64,
        reader: R,
    ) -> Result<()> {
        let archive_path = portable_path(target)?;
        header.set_size(len);
        if set_ustar_path_or_needs_pax(header, &archive_path)? {
            self.append_pax_path(&archive_path)?;
            header.set_path(format!("PaxHeaders/{}", self.pax_header_index))?;
            self.pax_header_index += 1;
        }
        header.set_cksum();
        self.tar()?.append(header, reader).with_context(|| {
            format!("Failed to add {len} bytes to sdist as {}", target.display())
        })?;
        Ok(())
    }

    fn append_pax_path(&mut self, archive_path: &str) -> Result<(), io::Error> {
        let data = pax_record("path", archive_path.as_bytes())?;

        let mut header = tar::Header::new_ustar();
        header.set_path("././@PaxHeader")?;
        header.set_entry_type(tar::EntryType::XHeader);
        header.set_mode(0o644);
        set_sdist_header_metadata(&mut header, self.mtime);
        header.set_size(data.len() as u64);
        header.set_cksum();

        self.tar()?.append(&header, data.as_slice())
    }

    /// Tar files do not have a central directory of entries, so the entire file needs to be walked
    /// to find a specific entry. Most tools are interested in the package metadata, so place that
    /// at the beginning of the tar for convenience
    pub(super) fn file_ordering<'a>(
        &self,
        pkg_info_path: &'a Path,
    ) -> impl FnMut(&PathBuf, &PathBuf) -> Ordering + use<'a> {
        move |p1, p2| {
            let p1_is_info = p1 == pkg_info_path;
            let p2_is_info = p2 == pkg_info_path;

            match (p1_is_info, p2_is_info) {
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                _ => p1.cmp(p2),
            }
        }
    }

    /// Finished the .tar.gz archive
    pub fn finish(mut self) -> Result<PathBuf, io::Error> {
        for directory in std::mem::take(&mut self.directories) {
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0o755);
            set_sdist_header_metadata(&mut header, self.mtime);
            self.append_reader(&mut header, &directory, 0, io::empty())
                .map_err(io::Error::other)?;
        }
        let tar = match self.tar {
            Some(tar) => tar,
            None => Self::create_tar(&self.path)?,
        };
        let gz = tar.into_inner()?;
        let mut buf_writer = gz.finish()?;
        buf_writer.flush()?;
        let temp_file = buf_writer
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        temp_file.persist(&self.path).map_err(|err| err.error)?;
        Ok(self.path)
    }
}

fn set_sdist_header_metadata(header: &mut tar::Header, mtime: u64) {
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(mtime);
}

/// Avoid the extra size for the path in the pax extended header if not required.
///
/// This matches CPython:
/// <https://github.com/python/cpython/blob/8ab7b43a14bed4780febbd7586a41cfe459aa6d5/Lib/tarfile.py#L1069-L1125>
fn set_ustar_path_or_needs_pax(
    header: &mut tar::Header,
    archive_path: &str,
) -> Result<bool, io::Error> {
    // ustar only allows ASCII, but would accept arbitrary bytes without the check.
    if !archive_path.is_ascii() {
        return Ok(true);
    }

    let mut probe = tar::Header::new_ustar();
    if probe.set_path(archive_path).is_err() {
        return Ok(true);
    }

    header.set_path(archive_path)?;
    Ok(false)
}

/// Convert the path to a UTF-8 string with forward slashes and no NUL bytes.
pub(super) fn portable_path(path: &Path) -> Result<String> {
    let components = path
        .components()
        .filter_map(|component| match component {
            Component::CurDir => None,
            component => Some(component),
        })
        .map(|component| {
            let Component::Normal(component) = component else {
                bail!("sdist archive paths must be relative and must not contain `..`");
            };

            let component = component.to_str().with_context(|| {
                format!("sdist archive path `{}` is not valid UTF-8", path.display())
            })?;
            if component.contains('\0') {
                bail!(
                    "sdist archive path `{}` contains a NUL byte",
                    path.display()
                );
            }
            Ok(component)
        })
        .collect::<Result<Vec<_>>>()?;

    if components.is_empty() {
        bail!("sdist archive paths must not be empty");
    }

    Ok(components.join("/"))
}

/// Format in the pax header `LEN KEY=VALUE\n` format.
fn pax_record(key: &str, value: &[u8]) -> Result<Vec<u8>, io::Error> {
    // POSIX pax records are `LEN KEY=VALUE\n`, and `LEN` includes its own
    // decimal digits. Start with a one-digit length and grow at powers of ten.
    let mut digits_len = 1;
    let mut max_len = 10;
    let key_value_len = " ".len() + key.len() + "=".len() + value.len() + "\n".len();
    while digits_len + key_value_len >= max_len {
        // We require space for an additional digit in the length field, which increases the total
        // possible length ten-fold.
        digits_len += 1;
        max_len *= 10;
    }

    let len = digits_len + key_value_len;
    let mut data = Vec::with_capacity(len);
    write!(&mut data, "{len} {key}=")?;
    data.extend_from_slice(value);
    data.push(b'\n');
    Ok(data)
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::path::Path;

    use expect_test::expect;
    use flate2::read::GzDecoder;
    use fs_err as fs;
    use pep440_rs::Version;
    use tempfile::TempDir;

    use crate::Metadata24;
    use crate::archive_source::ArchiveSource;
    use crate::archive_source::GeneratedSourceData;

    use super::ModuleWriterInternal;
    use super::SDistWriter;

    #[test]
    fn sdist_uses_pax_header_for_extended_path() -> anyhow::Result<()> {
        let temp_dir = TempDir::new()?;
        let metadata = Metadata24::new("test-pkg".to_string(), Version::new([1, 0]));
        let mut writer = SDistWriter::new(temp_dir.path(), &metadata, None)?;

        let long_path = format!("data/{}.txt", "a".repeat(101));
        writer.add_entry(
            &long_path,
            ArchiveSource::Generated(GeneratedSourceData {
                data: b"test\n".to_vec(),
                path: None,
                executable: false,
            }),
        )?;
        let sdist = writer.finish()?;

        let [pax_header, pax_data, file_header] = raw_tar_blocks(&sdist)?;
        expect![[r#"
            block 0 bytes 0..157:
            @PaxHeader\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00
            \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00
            \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00
            \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00
            \x00\x00\x00\x000000644\x000000000\x000000
            000\x0000000000170\x0010461020
            230\x000007762\x00x"#]].assert_eq(&pax_header);
        expect![[r#"
            block 1 bytes 0..128:
            120 path=data/aaaaaaaaaa
            aaaaaaaaaaaaaaaaaaaaaaaa
            aaaaaaaaaaaaaaaaaaaaaaaa
            aaaaaaaaaaaaaaaaaaaaaaaa
            aaaaaaaaaaaaaaaaaaa.txt\n
            \x00\x00\x00\x00\x00\x00\x00\x00"#]]
        .assert_eq(&pax_data);
        expect![[r#"
            block 2 bytes 0..157:
            PaxHeaders/0\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00
            \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00
            \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00
            \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00
            \x00\x00\x00\x000000644\x000000000\x000000
            000\x0000000000005\x0010461020
            230\x000010071\x000"#]].assert_eq(&file_header);

        Ok(())
    }

    fn raw_tar_blocks(sdist_path: &Path) -> anyhow::Result<[String; 3]> {
        let tar_gz = fs::File::open(sdist_path)?;
        let mut decoder = GzDecoder::new(tar_gz);
        let mut archive = Vec::new();
        decoder.read_to_end(&mut archive)?;

        Ok([
            raw_tar_block_slice(&archive, 0, 0..157)?,
            raw_tar_block_slice(&archive, 1, 0..128)?,
            raw_tar_block_slice(&archive, 2, 0..157)?,
        ])
    }

    fn raw_tar_block_slice(
        archive: &[u8],
        block: usize,
        range: std::ops::Range<usize>,
    ) -> anyhow::Result<String> {
        let start_in_block = range.start;
        let end_in_block = range.end;
        let start = block * 512 + start_in_block;
        let end = block * 512 + end_in_block;
        let Some(bytes) = archive.get(start..end) else {
            anyhow::bail!("missing tar block {block} bytes {start_in_block}..{end_in_block}");
        };

        let mut output = format!("block {block} bytes {start_in_block}..{end_in_block}:");
        for chunk in bytes.chunks(24) {
            output.push('\n');
            output.push_str(&chunk.escape_ascii().to_string());
        }
        Ok(output)
    }

    #[cfg(unix)]
    #[test]
    fn sdist_writer_respects_process_umask() -> anyhow::Result<()> {
        use crate::module_writer::ModuleWriter as _;
        use std::os::unix::fs::PermissionsExt as _;

        let out_dir = TempDir::new()?;
        let reference = out_dir.path().join("reference.txt");
        fs::File::create(&reference)?;
        let expected_mode = fs::metadata(&reference)?.permissions().mode() & 0o777;

        let metadata = Metadata24::new("pkg".to_string(), Version::new([0, 1, 0]));
        let mut writer = SDistWriter::new(out_dir.path(), &metadata, None)?;
        writer.add_bytes(
            "pkg-0.1.0/PKG-INFO",
            None,
            b"Metadata-Version: 2.4\n",
            false,
        )?;
        let sdist = writer.finish()?;
        let sdist_mode = fs::metadata(&sdist)?.permissions().mode() & 0o777;

        assert_eq!(sdist_mode, expected_mode);
        Ok(())
    }

    #[test]
    fn sdist_writer_applies_default_and_source_date_epoch_mtimes() -> anyhow::Result<()> {
        use crate::module_writer::ModuleWriter as _;
        use tar::Archive;

        let out_dir = TempDir::new()?;
        let metadata = Metadata24::new("pkg".to_string(), Version::new([0, 1, 0]));

        for (mtime_override, expected_mtime) in
            [(None, super::SDIST_DETERMINISTIC_TIMESTAMP), (Some(1), 1)]
        {
            let case_dir = out_dir.path().join(format!("case_{expected_mtime}"));
            let mut writer = SDistWriter::new(&case_dir, &metadata, mtime_override)?;
            writer.add_directory(Path::new("pkg-0.1.0/empty_dir"))?;
            writer.add_bytes(
                "pkg-0.1.0/PKG-INFO",
                None,
                b"Metadata-Version: 2.4\n",
                false,
            )?;
            let sdist = writer.finish()?;

            let mut archive = Archive::new(GzDecoder::new(fs::File::open(&sdist)?));
            let mut count = 0;
            for entry in archive.entries()? {
                let entry = entry?;
                assert_eq!(entry.header().mtime()?, expected_mtime);
                count += 1;
            }
            assert_eq!(count, 2);
        }

        Ok(())
    }
}
