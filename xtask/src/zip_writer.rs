//! Minimal, 100% pure-Rust ZIP injector.
//!
//! [`inject_stored_files`] appends uncompressed (`ZIP_STORED`, method 0)
//! entries to an existing archive - typically the APK produced by
//! `aapt2 link` - while preserving every original entry byte for byte. The
//! central directory and the end-of-central-directory record are rebuilt with
//! correct offsets, sizes and CRC-32 checksums, so no external `zip` binary or
//! crate is needed.
//!
//! The input is expected to be an *unsigned* archive: any APK signing block
//! that sits between the central directory and the end record is not carried
//! over (the archive is re-signed afterwards anyway).

use spotifast_crypto::crc32::crc32_ieee;
use std::fmt;
use std::ops::Range;

const LOCAL_FILE_SIG: u32 = 0x0403_4b50;
const CENTRAL_DIR_SIG: u32 = 0x0201_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_EOCD_LOCATOR_SIG: u32 = 0x0706_4b50;

const EOCD_LEN: usize = 22;
const LOCAL_HEADER_LEN: usize = 30;
const CENTRAL_HEADER_LEN: usize = 46;

const METHOD_STORED: u16 = 0;
const VERSION_NEEDED: u16 = 20;
/// `version made by`: host 3 (Unix), spec 2.0.
const VERSION_MADE_BY: u16 = (3 << 8) | 20;
/// Unix mode `0100644` (regular file, `rw-r--r--`) in the high 16 bits.
const EXTERNAL_ATTR: u32 = 0x81a4_0000;
const FLAG_UTF8: u16 = 0x0800;
/// Fixed DOS timestamp (2024-01-01 00:00:00) keeps archives reproducible.
const DOS_TIME: u16 = 0;
const DOS_DATE: u16 = ((2024 - 1980) << 9) | (1 << 5) | 1;

/// Errors produced while parsing or rewriting a ZIP archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZipError {
    /// The input is shorter than an empty end-of-central-directory record.
    TooShort,
    /// No valid end-of-central-directory record was found.
    NoEndOfCentralDirectory,
    /// ZIP64 archives are not supported by this minimal writer.
    UnsupportedZip64,
    /// Multi-disk (split) archives are not supported.
    MultiDisk,
    /// A structure was truncated or an offset pointed past the input.
    Truncated(String),
    /// The central directory is malformed or inconsistent.
    BadCentralDirectory(String),
    /// A size or offset does not fit the classic ZIP fields.
    SizeOverflow,
    /// More than 65535 entries would be required.
    TooManyEntries,
    /// An entry name was empty.
    EmptyEntryName,
}

impl fmt::Display for ZipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort => write!(f, "input is too short to be a ZIP archive"),
            Self::NoEndOfCentralDirectory => {
                write!(f, "no end-of-central-directory record found")
            }
            Self::UnsupportedZip64 => write!(f, "ZIP64 archives are not supported"),
            Self::MultiDisk => write!(f, "multi-disk ZIP archives are not supported"),
            Self::Truncated(what) => write!(f, "truncated ZIP structure: {what}"),
            Self::BadCentralDirectory(what) => write!(f, "invalid central directory: {what}"),
            Self::SizeOverflow => write!(f, "archive exceeds classic ZIP size limits"),
            Self::TooManyEntries => write!(f, "more than 65535 ZIP entries"),
            Self::EmptyEntryName => write!(f, "ZIP entry name must not be empty"),
        }
    }
}

impl std::error::Error for ZipError {}

fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    let bytes = data.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

struct EndRecord {
    /// Offset of the end-of-central-directory record itself.
    position: usize,
    entry_count: u16,
    central_offset: u32,
    central_size: u32,
    comment: Vec<u8>,
}

fn find_end_record(data: &[u8]) -> Result<EndRecord, ZipError> {
    if data.len() < EOCD_LEN {
        return Err(ZipError::TooShort);
    }
    let last = data.len() - EOCD_LEN;
    let first = last.saturating_sub(u16::MAX as usize);
    for position in (first..=last).rev() {
        if u32_at(data, position) != Some(EOCD_SIG) {
            continue;
        }
        let Some(comment_len) = u16_at(data, position + 20) else {
            continue;
        };
        // Reject signature look-alikes inside entry data or comments.
        if position + EOCD_LEN + comment_len as usize != data.len() {
            continue;
        }
        let truncated = || ZipError::Truncated("end of central directory".into());
        if u16_at(data, position + 4) != Some(0) || u16_at(data, position + 6) != Some(0) {
            return Err(ZipError::MultiDisk);
        }
        let entries_on_disk = u16_at(data, position + 8).ok_or_else(truncated)?;
        let entry_count = u16_at(data, position + 10).ok_or_else(truncated)?;
        let central_size = u32_at(data, position + 12).ok_or_else(truncated)?;
        let central_offset = u32_at(data, position + 16).ok_or_else(truncated)?;
        if entry_count == u16::MAX || central_size == u32::MAX || central_offset == u32::MAX {
            return Err(ZipError::UnsupportedZip64);
        }
        if entries_on_disk != entry_count {
            return Err(ZipError::MultiDisk);
        }
        if position >= 20 && u32_at(data, position - 20) == Some(ZIP64_EOCD_LOCATOR_SIG) {
            return Err(ZipError::UnsupportedZip64);
        }
        let comment = data[position + EOCD_LEN..].to_vec();
        return Ok(EndRecord {
            position,
            entry_count,
            central_offset,
            central_size,
            comment,
        });
    }
    Err(ZipError::NoEndOfCentralDirectory)
}

struct CentralEntry {
    name: String,
    /// Byte range of the raw central directory record.
    raw: Range<usize>,
}

fn read_central_directory(data: &[u8], record: &EndRecord) -> Result<Vec<CentralEntry>, ZipError> {
    let start = record.central_offset as usize;
    let end = start
        .checked_add(record.central_size as usize)
        .ok_or(ZipError::SizeOverflow)?;
    if end > record.position {
        return Err(ZipError::BadCentralDirectory(
            "central directory overlaps the end record".into(),
        ));
    }

    let mut entries = Vec::with_capacity(record.entry_count as usize);
    let mut position = start;
    while position < end {
        if u32_at(data, position) != Some(CENTRAL_DIR_SIG) {
            return Err(ZipError::BadCentralDirectory(format!(
                "missing central directory signature at offset {position}"
            )));
        }
        let truncated = || ZipError::Truncated("central directory entry".into());
        let name_len = u16_at(data, position + 28).ok_or_else(truncated)? as usize;
        let extra_len = u16_at(data, position + 30).ok_or_else(truncated)? as usize;
        let comment_len = u16_at(data, position + 32).ok_or_else(truncated)? as usize;
        let local_header_offset = u32_at(data, position + 42).ok_or_else(truncated)?;

        let entry_len = CENTRAL_HEADER_LEN + name_len + extra_len + comment_len;
        let raw_end = position
            .checked_add(entry_len)
            .ok_or(ZipError::SizeOverflow)?;
        if raw_end > end {
            return Err(ZipError::BadCentralDirectory(
                "entry extends past the central directory".into(),
            ));
        }
        let name_bytes = data
            .get(position + CENTRAL_HEADER_LEN..position + CENTRAL_HEADER_LEN + name_len)
            .ok_or_else(truncated)?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        if u32_at(data, local_header_offset as usize) != Some(LOCAL_FILE_SIG) {
            return Err(ZipError::BadCentralDirectory(format!(
                "entry `{name}` points to a missing local header at offset {local_header_offset}"
            )));
        }
        entries.push(CentralEntry {
            name,
            raw: position..raw_end,
        });
        position = raw_end;
    }

    if entries.len() != record.entry_count as usize {
        return Err(ZipError::BadCentralDirectory(format!(
            "end record claims {} entries but {} were found",
            record.entry_count,
            entries.len()
        )));
    }
    Ok(entries)
}

/// Lists the entry names of an archive (used for build summaries and tests).
pub fn list_entries(archive: &[u8]) -> Result<Vec<String>, ZipError> {
    let record = find_end_record(archive)?;
    let entries = read_central_directory(archive, &record)?;
    Ok(entries.into_iter().map(|entry| entry.name).collect())
}

/// Appends each `(name, contents)` as an uncompressed (`ZIP_STORED`) entry to
/// `archive`, preserving all existing entries and the archive comment.
pub fn inject_stored_files(archive: &[u8], files: &[(&str, &[u8])]) -> Result<Vec<u8>, ZipError> {
    let record = find_end_record(archive)?;
    let entries = read_central_directory(archive, &record)?;
    let total_entries = entries
        .len()
        .checked_add(files.len())
        .ok_or(ZipError::TooManyEntries)?;
    if total_entries > u16::MAX as usize {
        return Err(ZipError::TooManyEntries);
    }

    let central_start = record.central_offset as usize;
    let extra_capacity: usize = files
        .iter()
        .map(|(name, contents)| name.len() + contents.len() + LOCAL_HEADER_LEN + CENTRAL_HEADER_LEN)
        .sum();
    let mut out = Vec::with_capacity(archive.len() + extra_capacity);
    // Everything before the central directory: existing local headers + data.
    out.extend_from_slice(&archive[..central_start]);

    let mut appended_central = Vec::with_capacity(extra_capacity);
    for (name, contents) in files {
        append_stored_entry(&mut out, &mut appended_central, name, contents)?;
    }

    let mut central = Vec::with_capacity(record.central_size as usize + appended_central.len());
    for entry in &entries {
        central.extend_from_slice(&archive[entry.raw.clone()]);
    }
    central.extend_from_slice(&appended_central);

    let central_offset = out.len();
    out.extend_from_slice(&central);

    // End of central directory record, with the original comment preserved.
    out.extend_from_slice(&EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // this disk
    out.extend_from_slice(&0u16.to_le_bytes()); // disk with central directory
    out.extend_from_slice(&(total_entries as u16).to_le_bytes());
    out.extend_from_slice(&(total_entries as u16).to_le_bytes());
    out.extend_from_slice(
        &u32::try_from(central.len())
            .map_err(|_| ZipError::SizeOverflow)?
            .to_le_bytes(),
    );
    out.extend_from_slice(
        &u32::try_from(central_offset)
            .map_err(|_| ZipError::SizeOverflow)?
            .to_le_bytes(),
    );
    out.extend_from_slice(
        &u16::try_from(record.comment.len())
            .map_err(|_| ZipError::SizeOverflow)?
            .to_le_bytes(),
    );
    out.extend_from_slice(&record.comment);
    Ok(out)
}

fn append_stored_entry(
    out: &mut Vec<u8>,
    central: &mut Vec<u8>,
    name: &str,
    contents: &[u8],
) -> Result<(), ZipError> {
    if name.is_empty() {
        return Err(ZipError::EmptyEntryName);
    }
    let name_bytes = name.as_bytes();
    let name_len = u16::try_from(name_bytes.len()).map_err(|_| ZipError::SizeOverflow)?;
    let size = u32::try_from(contents.len()).map_err(|_| ZipError::SizeOverflow)?;
    let local_offset = u32::try_from(out.len()).map_err(|_| ZipError::SizeOverflow)?;
    let crc = crc32_ieee(contents);
    let flags = if name.is_ascii() { 0 } else { FLAG_UTF8 };

    // Local file header + payload.
    out.extend_from_slice(&LOCAL_FILE_SIG.to_le_bytes());
    out.extend_from_slice(&VERSION_NEEDED.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&METHOD_STORED.to_le_bytes());
    out.extend_from_slice(&DOS_TIME.to_le_bytes());
    out.extend_from_slice(&DOS_DATE.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes()); // compressed size
    out.extend_from_slice(&size.to_le_bytes()); // uncompressed size
    out.extend_from_slice(&name_len.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // extra field length
    out.extend_from_slice(name_bytes);
    out.extend_from_slice(contents);

    // Matching central directory record.
    central.extend_from_slice(&CENTRAL_DIR_SIG.to_le_bytes());
    central.extend_from_slice(&VERSION_MADE_BY.to_le_bytes());
    central.extend_from_slice(&VERSION_NEEDED.to_le_bytes());
    central.extend_from_slice(&flags.to_le_bytes());
    central.extend_from_slice(&METHOD_STORED.to_le_bytes());
    central.extend_from_slice(&DOS_TIME.to_le_bytes());
    central.extend_from_slice(&DOS_DATE.to_le_bytes());
    central.extend_from_slice(&crc.to_le_bytes());
    central.extend_from_slice(&size.to_le_bytes());
    central.extend_from_slice(&size.to_le_bytes());
    central.extend_from_slice(&name_len.to_le_bytes());
    central.extend_from_slice(&0u16.to_le_bytes()); // extra field length
    central.extend_from_slice(&0u16.to_le_bytes()); // comment length
    central.extend_from_slice(&0u16.to_le_bytes()); // disk number start
    central.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
    central.extend_from_slice(&EXTERNAL_ATTR.to_le_bytes());
    central.extend_from_slice(&local_offset.to_le_bytes());
    central.extend_from_slice(name_bytes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_archive() -> Vec<u8> {
        empty_archive_with_comment(b"")
    }

    fn empty_archive_with_comment(comment: &[u8]) -> Vec<u8> {
        let mut archive = Vec::new();
        archive.extend_from_slice(&EOCD_SIG.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u32.to_le_bytes());
        archive.extend_from_slice(&0u32.to_le_bytes());
        archive.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        archive.extend_from_slice(comment);
        archive
    }

    struct ParsedEntry {
        name: String,
        data: Vec<u8>,
        central_method: u16,
        local_method: u16,
        crc: u32,
    }

    /// Independently walks the central directory and the local headers of an
    /// archive, asserting they agree with each other.
    fn parse_archive(archive: &[u8]) -> Vec<ParsedEntry> {
        let record = find_end_record(archive).expect("valid end record");
        let entries = read_central_directory(archive, &record).expect("valid central directory");
        entries
            .into_iter()
            .map(|entry| {
                let offset = u32_at(archive, entry.raw.start + 42).unwrap() as usize;
                assert_eq!(u32_at(archive, offset), Some(LOCAL_FILE_SIG));
                let local_method = u16_at(archive, offset + 8).unwrap();
                let crc = u32_at(archive, offset + 14).unwrap();
                let compressed = u32_at(archive, offset + 18).unwrap() as usize;
                let uncompressed = u32_at(archive, offset + 22).unwrap() as usize;
                assert_eq!(compressed, uncompressed, "stored entry must not compress");
                let name_len = u16_at(archive, offset + 26).unwrap() as usize;
                let extra_len = u16_at(archive, offset + 28).unwrap() as usize;
                let data_start = offset + LOCAL_HEADER_LEN + name_len + extra_len;
                let data = archive[data_start..data_start + uncompressed].to_vec();
                assert_eq!(
                    &archive[offset + LOCAL_HEADER_LEN..offset + LOCAL_HEADER_LEN + name_len],
                    entry.name.as_bytes(),
                    "local and central names must agree"
                );
                ParsedEntry {
                    name: entry.name,
                    data,
                    central_method: u16_at(archive, entry.raw.start + 10).unwrap(),
                    local_method,
                    crc,
                }
            })
            .collect()
    }

    #[test]
    fn crc32_matches_the_known_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn injects_a_stored_entry_into_an_empty_archive() {
        let payload = b"\x7fELF pretend shared object";
        let archive = inject_stored_files(
            &empty_archive(),
            &[("lib/arm64-v8a/libspotifast.so", payload)],
        )
        .expect("injection succeeds");
        let entries = parse_archive(&archive);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "lib/arm64-v8a/libspotifast.so");
        assert_eq!(entries[0].data, &payload[..]);
        assert_eq!(entries[0].central_method, METHOD_STORED);
        assert_eq!(entries[0].local_method, METHOD_STORED);
        assert_eq!(entries[0].crc, crc32_ieee(payload));
        assert_eq!(
            list_entries(&archive).unwrap(),
            ["lib/arm64-v8a/libspotifast.so"]
        );
    }

    #[test]
    fn preserves_existing_entries_and_appends_new_ones() {
        let first =
            inject_stored_files(&empty_archive(), &[("classes.dex", b"dex bytes")]).unwrap();
        let second = inject_stored_files(
            &first,
            &[
                ("lib/arm64-v8a/libspotifast.so", b"arm64"),
                ("lib/x86_64/libspotifast.so", b"x86_64"),
            ],
        )
        .unwrap();
        let entries = parse_archive(&second);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "classes.dex",
                "lib/arm64-v8a/libspotifast.so",
                "lib/x86_64/libspotifast.so"
            ]
        );
        assert_eq!(entries[0].data, &b"dex bytes"[..]);
        assert_eq!(entries[1].data, &b"arm64"[..]);
        assert_eq!(entries[2].data, &b"x86_64"[..]);
        for entry in &entries {
            assert_eq!(entry.central_method, METHOD_STORED);
            assert_eq!(entry.crc, crc32_ieee(&entry.data));
        }
    }

    #[test]
    fn preserves_the_archive_comment() {
        let archive = empty_archive_with_comment(b"spotifast");
        let injected = inject_stored_files(&archive, &[("a.txt", b"a")]).unwrap();
        let record = find_end_record(&injected).unwrap();
        assert_eq!(record.comment, b"spotifast");
    }

    #[test]
    fn rejects_non_zip_input() {
        assert_eq!(
            inject_stored_files(&[], &[("a", b"b")]),
            Err(ZipError::TooShort)
        );
        assert_eq!(
            inject_stored_files(b"definitely not a zip archive", &[("a", b"b")]),
            Err(ZipError::NoEndOfCentralDirectory)
        );
    }

    #[test]
    fn rejects_zip64() {
        let mut archive = empty_archive();
        let eocd = archive.len() - EOCD_LEN;
        archive[eocd + 10..eocd + 12].copy_from_slice(&u16::MAX.to_le_bytes());
        assert_eq!(
            inject_stored_files(&archive, &[("a", b"b")]),
            Err(ZipError::UnsupportedZip64)
        );
    }

    #[test]
    fn rejects_empty_entry_names() {
        assert_eq!(
            inject_stored_files(&empty_archive(), &[("", b"b")]),
            Err(ZipError::EmptyEntryName)
        );
    }
}
