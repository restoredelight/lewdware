//! The pack file format, and the metadata row in its embedded SQLite index.
//!
//! A pack is a 64-byte [`Header`], then media and indexes, each index followed straight away
//! by a [`TRAILER_SIZE`]-byte trailer. The header at offset 0 names the current index and is the
//! only commit point: anything it doesn't reference is garbage. See `design/pack-storage.md`.
//!
//! ```text
//! header | media ... | index 1 | trailer | media ... | index n | trailer
//!    \______________________________________________/
//! ```
//!
//! Readers go through [`read_index`], which checks the header's checksum and the index against
//! its trailer. Writers open with [`open_for_writing`], which also repairs a torn header from the
//! trailer at the end of the file, and commit with [`write_index`] then [`write_header`].

use std::{
    error, fmt,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};

use rusqlite::{Connection, params, types::Type};
use serde::{Deserialize, Serialize};

use crate::slug::Slug;

pub const MAGIC: &[u8; 6] = b"LWPACK";
pub const VERSION: u8 = 3;
pub const HEADER_SIZE: usize = 64;
pub const TRAILER_MAGIC: &[u8; 8] = b"LWINDEX\0";
pub const TRAILER_SIZE: usize = 48;

/// The 64 bytes at offset 0. Little-endian throughout:
///
/// | Bytes | Field |
/// | --- | --- |
/// | 0–5 | magic `LWPACK` |
/// | 6 | version |
/// | 7 | reserved, zero |
/// | 8–15 | `seq` |
/// | 16–23 | `index_offset` |
/// | 24–31 | `index_length` |
/// | 32–47 | reserved, zero (a UUID before packs had names) |
/// | 48–51 | CRC-32 of bytes 0–47 |
/// | 52–63 | reserved, zero |
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// +1 per commit, starting at 1. 0 means nothing has been committed yet (a pack the editor
    /// has created but never saved). A rewrite carries it on rather than resetting it, so it
    /// answers "has this pack changed since?" across rewrites too.
    pub seq: u64,
    pub index_offset: u64,
    pub index_length: u64,
}

/// The bytes straight after each index. It lets a writer find and check the newest index
/// without the header, which is how a torn header write gets repaired:
///
/// | Bytes | Field |
/// | --- | --- |
/// | 0–7 | magic `LWINDEX\0` |
/// | 8–15 | `seq` the index was written for |
/// | 16–23 | `index_length`: the index starts that many bytes before the trailer |
/// | 24–39 | reserved, zero (a UUID before packs had names) |
/// | 40–43 | CRC-32 of the index |
/// | 44–47 | CRC-32 of bytes 0–43 |
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trailer {
    pub seq: u64,
    pub index_length: u64,
    pub index_crc: u32,
}

pub fn crc32(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

/// The `pack_metadata` row. See `design/identity.md`.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
pub struct Metadata {
    /// The pack's identity: what players' settings and saved progress follow. Set at the first
    /// save and never derived again. `None` for a pack that hasn't been saved yet, or was last
    /// saved before packs had names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Slug>,
    /// What config, the tray and the editor show.
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_mode: Option<RecommendedMode>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum RecommendedMode {
    Sandbox,
    Experience,
    Pack { id: u64 },
}

impl Metadata {
    pub fn read(connection: &Connection) -> rusqlite::Result<Self> {
        connection.query_row(
            "SELECT name, title, creator, description, version,
                    recommended_mode_kind, recommended_mode_id
             FROM pack_metadata WHERE singleton = 1",
            [],
            |row| {
                let kind: Option<String> = row.get("recommended_mode_kind")?;
                let id: Option<u64> = row.get("recommended_mode_id")?;
                let recommended_mode = match (kind.as_deref(), id) {
                    (None, None) => None,
                    (Some("sandbox"), None) => Some(RecommendedMode::Sandbox),
                    (Some("experience"), None) => Some(RecommendedMode::Experience),
                    (Some("pack"), Some(id)) => Some(RecommendedMode::Pack { id }),
                    _ => {
                        return Err(rusqlite::Error::FromSqlConversionFailure(
                            4,
                            Type::Text,
                            Box::new(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid recommended mode in pack_metadata",
                            )),
                        ));
                    }
                };
                let name: Option<String> = row.get("name")?;
                let name = name
                    .map(|name| {
                        Slug::try_from(name).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                0,
                                Type::Text,
                                Box::new(error),
                            )
                        })
                    })
                    .transpose()?;
                Ok(Self {
                    name,
                    title: row.get("title")?,
                    creator: row.get("creator")?,
                    description: row.get("description")?,
                    version: row.get("version")?,
                    recommended_mode,
                })
            },
        )
    }

    pub fn insert(&self, connection: &Connection) -> rusqlite::Result<()> {
        let (kind, id) = self.recommended_mode_parts();
        connection.execute(
            "INSERT INTO pack_metadata
             (singleton, name, title, creator, description, version,
              recommended_mode_kind, recommended_mode_id)
             VALUES (1, ?, ?, ?, ?, ?, ?, ?)",
            params![
                self.name.as_ref().map(Slug::as_str),
                self.title,
                self.creator,
                self.description,
                self.version,
                kind,
                id
            ],
        )?;
        Ok(())
    }

    pub fn update(&self, connection: &Connection) -> rusqlite::Result<()> {
        let (kind, id) = self.recommended_mode_parts();
        connection.execute(
            "UPDATE pack_metadata SET name = ?, title = ?, creator = ?, description = ?,
             version = ?, recommended_mode_kind = ?, recommended_mode_id = ?
             WHERE singleton = 1",
            params![
                self.name.as_ref().map(Slug::as_str),
                self.title,
                self.creator,
                self.description,
                self.version,
                kind,
                id
            ],
        )?;
        Ok(())
    }

    fn recommended_mode_parts(&self) -> (Option<&'static str>, Option<u64>) {
        match self.recommended_mode {
            None => (None, None),
            Some(RecommendedMode::Sandbox) => (Some("sandbox"), None),
            Some(RecommendedMode::Experience) => (Some("experience"), None),
            Some(RecommendedMode::Pack { id }) => (Some("pack"), Some(id)),
        }
    }
}

#[derive(Debug)]
pub enum ReadError {
    InvalidMagic,
    UnsupportedVersion(u8),
    /// The header's checksum doesn't match. Readers stop here; [`open_for_writing`] repairs it
    /// from the trailer.
    DamagedHeader,
    /// The header is fine but the index it names doesn't match its trailer.
    DamagedIndex,
    /// The header is damaged and the end of the file isn't a trailer for a good index either.
    Unrepairable,
    /// A pack the editor created but never saved, so it has no index yet.
    NeverSaved,
    IoError(io::Error),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::InvalidMagic => write!(f, "Not a Lewdware pack"),
            ReadError::UnsupportedVersion(version) => write!(
                f,
                "Unsupported pack format version {version} (this build reads version {VERSION})"
            ),
            ReadError::DamagedHeader => write!(
                f,
                "The pack's header is damaged. Opening it in the pack editor repairs it"
            ),
            ReadError::DamagedIndex => write!(f, "The pack's index is damaged"),
            ReadError::Unrepairable => {
                write!(f, "The pack's header is damaged and can't be repaired")
            }
            ReadError::NeverSaved => write!(f, "The pack has never been saved"),
            ReadError::IoError(error) => error.fmt(f),
        }
    }
}

impl error::Error for ReadError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            ReadError::IoError(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ReadError {
    fn from(value: io::Error) -> Self {
        ReadError::IoError(value)
    }
}

impl Default for Header {
    fn default() -> Self {
        Self::new()
    }
}

fn u64_at(buf: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(buf[at..at + 8].try_into().unwrap())
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(buf[at..at + 4].try_into().unwrap())
}

impl Header {
    /// A header for a pack with nothing committed yet: `seq` 0 and no index.
    pub fn new() -> Self {
        Self {
            seq: 0,
            index_offset: 0,
            index_length: 0,
        }
    }

    /// The header that commits an index of `index_length` bytes at `index_offset`: the next
    /// `seq`.
    pub fn next(&self, index_offset: u64, index_length: u64) -> Header {
        Header {
            seq: self.seq + 1,
            index_offset,
            index_length,
        }
    }

    pub fn to_buf(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..6].copy_from_slice(MAGIC);
        buf[6] = VERSION;
        buf[8..16].copy_from_slice(&self.seq.to_le_bytes());
        buf[16..24].copy_from_slice(&self.index_offset.to_le_bytes());
        buf[24..32].copy_from_slice(&self.index_length.to_le_bytes());
        let crc = crc32(&buf[0..48]);
        buf[48..52].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    /// Parses and checks a header: magic, version, then checksum.
    pub fn from_buf(buf: [u8; HEADER_SIZE]) -> Result<Self, ReadError> {
        if buf[0..6] != *MAGIC {
            return Err(ReadError::InvalidMagic);
        }
        if buf[6] != VERSION {
            return Err(ReadError::UnsupportedVersion(buf[6]));
        }
        if crc32(&buf[0..48]) != u32_at(&buf, 48) {
            return Err(ReadError::DamagedHeader);
        }
        Ok(Self {
            seq: u64_at(&buf, 8),
            index_offset: u64_at(&buf, 16),
            index_length: u64_at(&buf, 24),
        })
    }

    /// Nothing committed yet: no index to read.
    pub fn is_default(&self) -> bool {
        self.index_offset == 0 && self.index_length == 0
    }

    /// The trailer to write straight after `index`, for this header.
    pub fn trailer(&self, index: &[u8]) -> Trailer {
        debug_assert_eq!(index.len() as u64, self.index_length);
        Trailer {
            seq: self.seq,
            index_length: self.index_length,
            index_crc: crc32(index),
        }
    }

    /// Where this header's index and trailer end. In a file this header committed, everything
    /// from here on was appended after it.
    pub fn index_end(&self) -> u64 {
        self.index_offset + self.index_length + TRAILER_SIZE as u64
    }
}

impl Trailer {
    pub fn to_buf(&self) -> [u8; TRAILER_SIZE] {
        let mut buf = [0u8; TRAILER_SIZE];
        buf[0..8].copy_from_slice(TRAILER_MAGIC);
        buf[8..16].copy_from_slice(&self.seq.to_le_bytes());
        buf[16..24].copy_from_slice(&self.index_length.to_le_bytes());
        buf[40..44].copy_from_slice(&self.index_crc.to_le_bytes());
        let crc = crc32(&buf[0..44]);
        buf[44..48].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    /// `None` unless `buf` is a trailer: right magic, and its own checksum matches.
    pub fn from_buf(buf: &[u8; TRAILER_SIZE]) -> Option<Self> {
        if buf[0..8] != *TRAILER_MAGIC || crc32(&buf[0..44]) != u32_at(buf, 44) {
            return None;
        }
        Some(Self {
            seq: u64_at(buf, 8),
            index_length: u64_at(buf, 16),
            index_crc: u32_at(buf, 40),
        })
    }

    /// Whether this is the trailer `header` wrote for `index`.
    fn matches(&self, header: &Header, index: &[u8]) -> bool {
        self.seq == header.seq
            && self.index_length == header.index_length
            && self.index_crc == crc32(index)
    }
}

/// Splits `block` (the `index_length + TRAILER_SIZE` bytes at `header.index_offset`) into the
/// index, checking it against the trailer that follows it.
pub fn check_index<'a>(header: &Header, block: &'a [u8]) -> Result<&'a [u8], ReadError> {
    if block.len() as u64 != header.index_length + TRAILER_SIZE as u64 {
        return Err(ReadError::DamagedIndex);
    }
    let (index, trailer) = block.split_at(header.index_length as usize);
    match Trailer::from_buf(trailer.try_into().unwrap()) {
        Some(trailer) if trailer.matches(header, index) => Ok(index),
        _ => Err(ReadError::DamagedIndex),
    }
}

/// Reads the index `header` names, checked against its trailer.
fn read_checked_index(
    file: &mut (impl Read + Seek),
    header: &Header,
    file_len: u64,
) -> Result<Vec<u8>, ReadError> {
    if header.is_default() {
        return Err(ReadError::NeverSaved);
    }
    // A header passing its checksum but naming bytes past the end of the file is a damaged
    // pack (or a truncated copy), not an allocation to attempt.
    if header
        .index_offset
        .checked_add(header.index_length)
        .and_then(|end| end.checked_add(TRAILER_SIZE as u64))
        .is_none_or(|end| end > file_len)
    {
        return Err(ReadError::DamagedIndex);
    }
    let mut block = vec![0u8; header.index_length as usize + TRAILER_SIZE];
    file.seek(SeekFrom::Start(header.index_offset))?;
    // The file can get shorter after `file_len` was read: a commit that puts its index before
    // the previous one cuts the file off after it. To a reader of the older header, that's an
    // index that's gone, like one that's been cleared.
    file.read_exact(&mut block)
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => ReadError::DamagedIndex,
            _ => error.into(),
        })?;
    check_index(header, &block)?;
    block.truncate(header.index_length as usize);
    Ok(block)
}

fn read_header(file: &mut (impl Read + Seek)) -> Result<Header, ReadError> {
    let mut buf = [0u8; HEADER_SIZE];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut buf)
        .map_err(|error| match error.kind() {
            // Too short to be a pack at all.
            io::ErrorKind::UnexpectedEof => ReadError::InvalidMagic,
            _ => error.into(),
        })?;
    Header::from_buf(buf)
}

/// For readers (the engine, the config app): the header and the index it names, both checked.
/// A damaged header is an error here, not something to repair: only a writer may do that.
///
/// An index that fails its check is retried once if the header has changed in the meantime: the
/// editor clears the previous index as soon as the next commit is durable, and may write the
/// next index over it or cut it off, so a reader that read the old header just before that sees
/// the old index's bytes go to zeros, change, or go.
pub fn read_index(mut file: impl Read + Seek) -> Result<(Header, Vec<u8>), ReadError> {
    let header = read_header(&mut file)?;
    let file_len = file.seek(SeekFrom::End(0))?;
    match read_checked_index(&mut file, &header, file_len) {
        Ok(index) => Ok((header, index)),
        Err(ReadError::DamagedIndex) => {
            let current = read_header(&mut file)?;
            if current == header {
                return Err(ReadError::DamagedIndex);
            }
            let file_len = file.seek(SeekFrom::End(0))?;
            let index = read_checked_index(&mut file, &current, file_len)?;
            Ok((current, index))
        }
        Err(error) => Err(error),
    }
}

/// What a writer found on opening a pack: a good header, and what became of the index it names.
#[derive(Debug)]
pub struct Opened {
    pub header: Header,
    /// The committed index, checked against its trailer. [`ReadError::NeverSaved`] for a pack
    /// that has no index yet, or [`ReadError::DamagedIndex`]. Kept apart from the header, which
    /// is good either way, because a writer can still use that (the editor recovers a damaged
    /// index from its own working copy).
    pub index: Result<Vec<u8>, ReadError>,
    /// The header was torn and has been rebuilt from the trailer at the end of the file. Garbage
    /// accounting can't be trusted after that, so the next save should rewrite the pack.
    pub repaired: bool,
}

/// For writers, holding the pack's lock: like [`read_index`], except that a header failing its
/// checksum is repaired from the trailer at the end of the file and written back (synced) before
/// this returns, and a damaged index doesn't fail the open (see [`Opened::index`]).
///
/// That's sound because a commit writes the header only after the index and trailer before it
/// are synced, and nothing is appended until the header write has finished. So a torn header
/// means the file ends with the trailer of the index it was committing.
pub fn open_for_writing(file: &mut File) -> Result<Opened, ReadError> {
    let file_len = file.seek(SeekFrom::End(0))?;
    match read_header(file) {
        Ok(header) => {
            let index = match read_checked_index(file, &header, file_len) {
                Err(ReadError::IoError(error)) => return Err(error.into()),
                index => index,
            };
            Ok(Opened {
                header,
                index,
                repaired: false,
            })
        }
        Err(ReadError::DamagedHeader) => {
            let header = recover_header(file, file_len)?.ok_or(ReadError::Unrepairable)?;
            let index =
                read_checked_index(file, &header, file_len).map_err(|_| ReadError::Unrepairable)?;
            write_header(file, &header)?;
            file.sync_data()?;
            Ok(Opened {
                header,
                index: Ok(index),
                repaired: true,
            })
        }
        Err(error) => Err(error),
    }
}

/// The header the trailer at the very end of the file describes, if the file ends with one.
fn recover_header(file: &mut File, file_len: u64) -> Result<Option<Header>, ReadError> {
    let Some(trailer_at) = file_len.checked_sub(TRAILER_SIZE as u64) else {
        return Ok(None);
    };
    let mut buf = [0u8; TRAILER_SIZE];
    file.seek(SeekFrom::Start(trailer_at))?;
    file.read_exact(&mut buf)?;
    let Some(trailer) = Trailer::from_buf(&buf) else {
        return Ok(None);
    };
    let Some(index_offset) = trailer_at
        .checked_sub(trailer.index_length)
        .filter(|offset| *offset >= HEADER_SIZE as u64)
    else {
        return Ok(None);
    };
    Ok(Some(Header {
        seq: trailer.seq,
        index_offset,
        index_length: trailer.index_length,
    }))
}

/// Writes `index` and its trailer at `header.index_offset`. The caller syncs, then commits with
/// [`write_header`].
pub fn write_index(
    file: &mut (impl Write + Seek),
    header: &Header,
    index: &[u8],
) -> io::Result<()> {
    file.seek(SeekFrom::Start(header.index_offset))?;
    file.write_all(index)?;
    file.write_all(&header.trailer(index).to_buf())?;
    Ok(())
}

/// Writes the header at offset 0: the commit point, once what it names is synced.
pub fn write_header(file: &mut (impl Write + Seek), header: &Header) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header.to_buf())
}

/// A complete pack with one commit, in memory: header, `media` from offset [`HEADER_SIZE`], then
/// the index and its trailer. For fixtures and tools that build a pack in one go: media goes
/// first, so its offsets are known before the index recording them is built.
pub fn build_pack(media: &[u8], index: &[u8]) -> Vec<u8> {
    let header = Header {
        seq: 1,
        index_offset: (HEADER_SIZE + media.len()) as u64,
        index_length: index.len() as u64,
    };
    let mut out = Vec::with_capacity(header.index_end() as usize);
    out.extend_from_slice(&header.to_buf());
    out.extend_from_slice(media);
    out.extend_from_slice(index);
    out.extend_from_slice(&header.trailer(index).to_buf());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_header(index_offset: u64, index_length: u64) -> Header {
        Header {
            seq: 3,
            index_offset,
            index_length,
        }
    }

    fn roundtrip_metadata(original: &Metadata) -> Metadata {
        let mut connection = Connection::open_in_memory().unwrap();
        crate::db::migrate(&mut connection).unwrap();
        original.insert(&connection).unwrap();
        Metadata::read(&connection).unwrap()
    }

    fn pack_file(bytes: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file
    }

    fn file_bytes(file: &mut File) -> Vec<u8> {
        let mut bytes = Vec::new();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    }

    const MEDIA: &[u8] = b"some media bytes";
    const INDEX: &[u8] = b"an index, standing in for the sqlite database";

    /// A pack with two commits the way an append save makes them: the first index, more media,
    /// then a second index whose header has replaced the first.
    fn two_commit_pack() -> (Vec<u8>, Header) {
        let mut file = pack_file(&build_pack(MEDIA, INDEX));
        let first = read_index(&mut file).unwrap().0;
        let mut bytes = file_bytes(&mut file);
        bytes.extend_from_slice(b"appended media");
        let second = first.next(bytes.len() as u64, 7);
        bytes.extend_from_slice(b"index 2");
        bytes.extend_from_slice(&second.trailer(b"index 2").to_buf());
        bytes[..HEADER_SIZE].copy_from_slice(&second.to_buf());
        (bytes, second)
    }

    #[test]
    fn header_roundtrip() {
        let original = make_header(64, 512);
        let decoded = Header::from_buf(original.to_buf()).unwrap();
        assert_eq!(original, decoded);
    }

    #[test]
    fn header_layout_matches_the_documented_offsets() {
        let header = Header {
            seq: 0x0102,
            index_offset: 0x0304,
            index_length: 0x0506,
        };
        let buf = header.to_buf();
        assert_eq!(&buf[0..8], b"LWPACK\x03\0");
        assert_eq!(u64_at(&buf, 8), 0x0102);
        assert_eq!(u64_at(&buf, 16), 0x0304);
        assert_eq!(u64_at(&buf, 24), 0x0506);
        assert_eq!(&buf[32..48], &[0; 16]);
        assert_eq!(u32_at(&buf, 48), crc32fast::hash(&buf[0..48]));
        assert_eq!(&buf[52..64], &[0; 12]);
    }

    #[test]
    fn header_new_has_nothing_committed() {
        let header = Header::new();
        assert_eq!(header.seq, 0);
        assert!(header.is_default());
    }

    /// Packs written before names had a UUID in the reserved bytes. They're still covered by the
    /// checksum, so such a header still reads.
    #[test]
    fn a_header_with_the_old_id_bytes_still_reads() {
        let mut buf = make_header(64, 512).to_buf();
        buf[32..48].fill(9);
        let crc = crc32(&buf[0..48]);
        buf[48..52].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(Header::from_buf(buf).unwrap(), make_header(64, 512));
    }

    #[test]
    fn header_is_default_when_all_offsets_zero() {
        let h = make_header(0, 0);
        assert!(h.is_default());
    }

    #[test]
    fn header_is_not_default_when_offsets_set() {
        let h = make_header(64, 0);
        assert!(!h.is_default());
    }

    #[test]
    fn header_next_advances_seq() {
        let first = make_header(64, 10);
        let next = first.next(200, 20);
        assert_eq!(next.seq, first.seq + 1);
        assert_eq!((next.index_offset, next.index_length), (200, 20));
    }

    #[test]
    fn header_invalid_magic_rejected() {
        let mut buf = make_header(0, 0).to_buf();
        buf[0] = b'X';
        assert!(matches!(
            Header::from_buf(buf),
            Err(ReadError::InvalidMagic)
        ));
    }

    #[test]
    fn header_unsupported_version_rejected() {
        let mut buf = make_header(0, 0).to_buf();
        buf[6] = 1;
        assert!(matches!(
            Header::from_buf(buf),
            Err(ReadError::UnsupportedVersion(1))
        ));
    }

    #[test]
    fn header_with_a_bad_checksum_rejected() {
        for byte in [8, 16, 24, 32, 48] {
            let mut buf = make_header(64, 512).to_buf();
            buf[byte] ^= 1;
            assert!(
                matches!(Header::from_buf(buf), Err(ReadError::DamagedHeader)),
                "flipping byte {byte}"
            );
        }
    }

    #[test]
    fn trailer_roundtrip_and_checksum() {
        let trailer = make_header(64, INDEX.len() as u64).trailer(INDEX);
        let buf = trailer.to_buf();
        assert_eq!(&buf[0..8], TRAILER_MAGIC);
        assert_eq!(Trailer::from_buf(&buf), Some(trailer));
        for byte in [0, 8, 16, 24, 40, 44] {
            let mut damaged = buf;
            damaged[byte] ^= 1;
            assert_eq!(Trailer::from_buf(&damaged), None, "flipping byte {byte}");
        }
    }

    #[test]
    fn read_index_roundtrips_a_built_pack() {
        let bytes = build_pack(MEDIA, INDEX);
        let (header, index) = read_index(pack_file(&bytes)).unwrap();
        assert_eq!(header.seq, 1);
        assert_eq!(header.index_offset, (HEADER_SIZE + MEDIA.len()) as u64);
        assert_eq!(index, INDEX);
        assert_eq!(header.index_end(), bytes.len() as u64);
        assert_eq!(&bytes[HEADER_SIZE..HEADER_SIZE + MEDIA.len()], MEDIA);
    }

    #[test]
    fn readers_reject_a_damaged_header_rather_than_repairing_it() {
        let mut bytes = build_pack(MEDIA, INDEX);
        bytes[20] ^= 1;
        let mut file = pack_file(&bytes);
        assert!(matches!(
            read_index(&mut file),
            Err(ReadError::DamagedHeader)
        ));
        assert_eq!(file_bytes(&mut file), bytes, "a reader must not write");
    }

    #[test]
    fn readers_reject_an_index_that_does_not_match_its_trailer() {
        let mut bytes = build_pack(MEDIA, INDEX);
        bytes[HEADER_SIZE + MEDIA.len() + 3] ^= 1;
        assert!(matches!(
            read_index(pack_file(&bytes)),
            Err(ReadError::DamagedIndex)
        ));
    }

    #[test]
    fn readers_reject_a_trailer_from_another_commit() {
        // The second commit's header pointed at the first commit's index (and trailer).
        let (mut bytes, second) = two_commit_pack();
        let first_index_offset = (HEADER_SIZE + MEDIA.len()) as u64;
        let wrong = Header {
            index_offset: first_index_offset,
            index_length: INDEX.len() as u64,
            ..second
        };
        bytes[..HEADER_SIZE].copy_from_slice(&wrong.to_buf());
        assert!(matches!(
            read_index(pack_file(&bytes)),
            Err(ReadError::DamagedIndex)
        ));
    }

    /// A reader that took the first commit's header just before the second committed and the
    /// first index was cleared: it reads zeros where that index was, so it tries the new header.
    #[test]
    fn a_reader_whose_index_was_cleared_under_it_retries_with_the_new_header() {
        struct ChangesAfterHeader {
            before: io::Cursor<Vec<u8>>,
            after: Vec<u8>,
            header_read: bool,
        }
        impl Read for ChangesAfterHeader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let read = self.before.read(buf)?;
                if !self.header_read {
                    // The commit and the clearing land between the header read and the rest.
                    self.header_read = true;
                    let at = self.before.position();
                    self.before = io::Cursor::new(std::mem::take(&mut self.after));
                    self.before.set_position(at);
                }
                Ok(read)
            }
        }
        impl Seek for ChangesAfterHeader {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                self.before.seek(pos)
            }
        }

        let (mut after, second) = two_commit_pack();
        let first_index = HEADER_SIZE + MEDIA.len();
        after[first_index..first_index + INDEX.len() + TRAILER_SIZE].fill(0);
        let mut before = after.clone();
        before.truncate(first_index);
        before.extend_from_slice(&build_pack(MEDIA, INDEX)[first_index..]);
        let first = Header {
            seq: second.seq - 1,
            index_offset: first_index as u64,
            index_length: INDEX.len() as u64,
        };
        before[..HEADER_SIZE].copy_from_slice(&first.to_buf());
        before[first_index + INDEX.len()..first_index + INDEX.len() + TRAILER_SIZE]
            .copy_from_slice(&first.trailer(INDEX).to_buf());

        let reader = ChangesAfterHeader {
            before: io::Cursor::new(before),
            after,
            header_read: false,
        };
        let (header, index) = read_index(reader).unwrap();
        assert_eq!(header, second);
        assert_eq!(index, b"index 2");
    }

    #[test]
    fn readers_reject_a_header_naming_bytes_past_the_end() {
        let mut bytes = build_pack(MEDIA, INDEX);
        let (header, _) = read_index(pack_file(&bytes)).unwrap();
        let header = Header {
            index_length: u64::MAX - 10,
            ..header
        };
        bytes[..HEADER_SIZE].copy_from_slice(&header.to_buf());
        assert!(matches!(
            read_index(pack_file(&bytes)),
            Err(ReadError::DamagedIndex)
        ));
    }

    #[test]
    fn a_never_saved_pack_has_no_index() {
        let bytes = Header::new().to_buf();
        assert!(matches!(
            read_index(pack_file(&bytes)),
            Err(ReadError::NeverSaved)
        ));
        let opened = open_for_writing(&mut pack_file(&bytes)).unwrap();
        assert!(matches!(opened.index, Err(ReadError::NeverSaved)));
        assert!(!opened.repaired);
    }

    #[test]
    fn a_file_too_short_for_a_header_is_not_a_pack() {
        assert!(matches!(
            read_index(pack_file(b"LWPACK")),
            Err(ReadError::InvalidMagic)
        ));
    }

    #[test]
    fn writers_open_a_good_pack_without_touching_it() {
        let (bytes, second) = two_commit_pack();
        let mut file = pack_file(&bytes);
        let opened = open_for_writing(&mut file).unwrap();
        assert_eq!(opened.header, second);
        assert_eq!(opened.index.unwrap(), b"index 2");
        assert!(!opened.repaired);
        assert_eq!(file_bytes(&mut file), bytes);
    }

    #[test]
    fn writers_repair_a_torn_header_from_the_trailer() {
        let (bytes, second) = two_commit_pack();

        // The commit's header write tore: the first half is new, the rest still the old header's.
        let mut torn = bytes.clone();
        let first = Header {
            seq: second.seq - 1,
            index_offset: (HEADER_SIZE + MEDIA.len()) as u64,
            index_length: INDEX.len() as u64,
        };
        torn[32..HEADER_SIZE].copy_from_slice(&first.to_buf()[32..]);
        let mut file = pack_file(&torn);
        assert!(matches!(
            read_index(&mut file),
            Err(ReadError::DamagedHeader)
        ));

        let opened = open_for_writing(&mut file).unwrap();
        assert!(opened.repaired);
        assert_eq!(opened.header, second);
        assert_eq!(opened.index.unwrap(), b"index 2");

        // Written back, so readers see it too.
        assert_eq!(file_bytes(&mut file), bytes);
        assert_eq!(read_index(&mut file).unwrap().0, second);
    }

    #[test]
    fn writers_refuse_a_torn_header_when_the_file_does_not_end_in_a_trailer() {
        let (mut bytes, _) = two_commit_pack();
        bytes[10] ^= 1;
        // Media appended after the commit, so the trailer is no longer at the end.
        let mut appended = bytes.clone();
        appended.extend_from_slice(b"more");
        // The trailer is intact but its index isn't.
        let len = bytes.len();
        let mut bad_index = bytes.clone();
        bad_index[len - TRAILER_SIZE - 1] ^= 1;

        for bytes in [appended, bad_index] {
            let mut file = pack_file(&bytes);
            assert!(matches!(
                open_for_writing(&mut file),
                Err(ReadError::Unrepairable)
            ));
            assert_eq!(
                file_bytes(&mut file),
                bytes,
                "a failed repair must not write"
            );
        }
    }

    #[test]
    fn writers_keep_the_header_when_the_index_is_damaged() {
        let (mut bytes, second) = two_commit_pack();
        let len = bytes.len();
        bytes[len - TRAILER_SIZE - 1] ^= 1;
        let opened = open_for_writing(&mut pack_file(&bytes)).unwrap();
        assert_eq!(opened.header, second);
        assert!(matches!(opened.index, Err(ReadError::DamagedIndex)));
    }

    #[test]
    fn write_index_and_header_commit_a_new_index() {
        let mut file = pack_file(&build_pack(MEDIA, INDEX));
        let opened = open_for_writing(&mut file).unwrap();
        let end = file.seek(SeekFrom::End(0)).unwrap();
        let next = opened.header.next(end, 9);
        write_index(&mut file, &next, b"new index").unwrap();
        write_header(&mut file, &next).unwrap();

        let (header, index) = read_index(&mut file).unwrap();
        assert_eq!(header, next);
        assert_eq!(index, b"new index");
        assert_eq!(header.index_end(), file.seek(SeekFrom::End(0)).unwrap());
    }

    #[test]
    fn metadata_roundtrip() {
        let original = Metadata {
            name: Some(Slug::parse("alice.test-pack").unwrap()),
            title: "Test pack".to_string(),
            creator: Some("Alice".to_string()),
            description: Some("A test pack".to_string()),
            version: Some("1.0.0".to_string()),
            recommended_mode: Some(RecommendedMode::Experience),
        };
        let decoded = roundtrip_metadata(&original);
        assert_eq!(original, decoded);
    }

    #[test]
    fn metadata_roundtrip_recommends_a_pack_embedded_mode() {
        let original = Metadata {
            title: "Test pack".to_string(),
            recommended_mode: Some(RecommendedMode::Pack { id: 7 }),
            ..Default::default()
        };
        let decoded = roundtrip_metadata(&original);
        assert_eq!(original, decoded);
    }

    #[test]
    fn metadata_roundtrip_with_absent_optionals() {
        let original = Metadata {
            title: "minimal".to_string(),
            ..Default::default()
        };
        let decoded = roundtrip_metadata(&original);
        assert_eq!(original, decoded);
        assert!(decoded.creator.is_none());
        assert!(decoded.version.is_none());
    }
}
