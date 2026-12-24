use crate::{Error, Result};
use memmap2::{Mmap, MmapOptions};
use std::{fs::File, path::Path, sync::Arc};

pub const LEXICON_MAGIC: &[u8; 8] = b"RAWLEX01";
pub const POSTINGS_MAGIC: &[u8; 8] = b"RAWPOS02";
pub const POSITIONS_MAGIC: &[u8; 8] = b"RAWLOC02";
pub const FULL_POSITIONS_MAGIC: &[u8; 8] = b"RAWFUL01";
pub const POSITION_SPOOL_MAGIC: &[u8; 8] = b"RAWSPL01";
pub const DOCUMENTS_MAGIC: &[u8; 8] = b"RAWDOC02";
pub const METADATA_MAGIC: &[u8; 8] = b"RAWMET03";
pub const FUZZY_MAGIC: &[u8; 8] = b"RAWFUZ01";
pub const HEADER_BYTES: usize = 16;

const PREFETCH_PAGE_BYTES: usize = 4096;

pub struct MappedFile {
    bytes: Arc<Mmap>,
}

fn map_read_only(file: &File) -> std::io::Result<Arc<Mmap>> {
    // SAFETY: published index files are immutable. Replacement publishes a
    // different inode, and every typed read below performs bounds checks.
    unsafe { MmapOptions::new().map(file) }.map(Arc::new)
}

// Publication hard-links unchanged files. Mapping each link separately counts
// the same pages twice in process RSS while both generations serve searches.
// A live mapping pins its inode even after unlink. Weak handles let the last
// reader release the mapping without waiting for another publication.
#[cfg(unix)]
fn map_immutable(file: &File, metadata: &std::fs::Metadata) -> std::io::Result<Arc<Mmap>> {
    use std::{
        collections::BTreeMap,
        os::unix::fs::MetadataExt,
        sync::{Mutex, Weak},
    };

    type FileIdentity = (u64, u64, u64);
    static LIVE: Mutex<BTreeMap<FileIdentity, Weak<Mmap>>> = Mutex::new(BTreeMap::new());

    let key = (metadata.dev(), metadata.ino(), metadata.len());
    let mut live = LIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    live.retain(|_, mapping| mapping.strong_count() > 0);
    if let Some(mapping) = live.get(&key).and_then(Weak::upgrade) {
        return Ok(mapping);
    }
    let mapping = map_read_only(file)?;
    live.insert(key, Arc::downgrade(&mapping));
    drop(live);
    Ok(mapping)
}

impl MappedFile {
    pub fn open(path: &Path, magic: &[u8; 8]) -> Result<Self> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        let length = usize::try_from(metadata.len())
            .map_err(|_| Error::Corrupt(format!("{} is too large to map", path.display())))?;
        if length < HEADER_BYTES {
            return Err(Error::Corrupt(format!(
                "{} is shorter than its header",
                path.display()
            )));
        }
        #[cfg(unix)]
        let bytes = map_immutable(&file, &metadata)?;
        #[cfg(not(unix))]
        let bytes = map_read_only(&file)?;
        if bytes.get(..8) != Some(magic.as_slice()) {
            return Err(Error::Corrupt(format!(
                "{} has the wrong magic",
                path.display()
            )));
        }
        Ok(Self { bytes })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Reads the mapping into the page cache ahead of first use by touching
    /// one byte per page; sequential faults use the kernel's mmap readahead.
    /// `MADV_WILLNEED` is not enough: on the production kernel it returned at
    /// once and left a newly published generation cold.
    pub fn prefetch(&self) {
        for page in self.bytes.chunks(PREFETCH_PAGE_BYTES) {
            std::hint::black_box(page[0]);
        }
    }

    /// Marks the mapping as randomly accessed so a fault reads only the
    /// touched pages instead of the kernel's read-around window.
    pub fn advise_random(&self) {
        let _ = self.bytes.advise(memmap2::Advice::Random);
    }
}

/// An index into a file, from the 32 bits it is stored in.
#[inline]
pub fn widen(number: u32) -> usize {
    usize::try_from(number).unwrap_or(usize::MAX)
}

pub fn read_u16(bytes: &[u8], offset: usize) -> Result<u16> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| Error::Corrupt("u16 offset overflows".to_string()))?;
    let value = bytes
        .get(offset..end)
        .ok_or_else(|| Error::Corrupt("u16 extends beyond file".to_string()))?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

pub fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| Error::Corrupt("u32 offset overflows".to_string()))?;
    let value = bytes
        .get(offset..end)
        .ok_or_else(|| Error::Corrupt("u32 extends beyond file".to_string()))?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

pub fn read_u64(bytes: &[u8], offset: usize) -> Result<u64> {
    let end = offset
        .checked_add(8)
        .ok_or_else(|| Error::Corrupt("u64 offset overflows".to_string()))?;
    let value = bytes
        .get(offset..end)
        .ok_or_else(|| Error::Corrupt("u64 extends beyond file".to_string()))?;
    Ok(u64::from_le_bytes([
        value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
    ]))
}

pub fn write_header(output: &mut Vec<u8>, magic: &[u8; 8], count: u32) {
    output.extend_from_slice(magic);
    output.extend_from_slice(&count.to_le_bytes());
    output.extend_from_slice(&1_u32.to_le_bytes());
}

pub fn write_varint(mut value: u32, output: &mut Vec<u8>) {
    while value >= 0x80 {
        output.push((value as u8) | 0x80);
        value >>= 7;
    }
    output.push(value as u8);
}

#[inline(always)]
pub fn read_varint(bytes: &[u8], cursor: &mut usize, end: usize) -> Result<u32> {
    let available = bytes
        .get(*cursor..end)
        .ok_or_else(|| Error::Corrupt("postings range extends beyond file".to_string()))?;
    let first = *available
        .first()
        .ok_or_else(|| Error::Corrupt("invalid postings varint".to_string()))?;
    if first < 0x80 {
        *cursor += 1;
        return Ok(u32::from(first));
    }

    let second = *available
        .get(1)
        .ok_or_else(|| Error::Corrupt("invalid postings varint".to_string()))?;
    let mut value = u32::from(first & 0x7f) | (u32::from(second & 0x7f) << 7);
    if second < 0x80 {
        *cursor += 2;
        return Ok(value);
    }

    let third = *available
        .get(2)
        .ok_or_else(|| Error::Corrupt("invalid postings varint".to_string()))?;
    value |= u32::from(third & 0x7f) << 14;
    if third < 0x80 {
        *cursor += 3;
        return Ok(value);
    }

    let fourth = *available
        .get(3)
        .ok_or_else(|| Error::Corrupt("invalid postings varint".to_string()))?;
    value |= u32::from(fourth & 0x7f) << 21;
    if fourth < 0x80 {
        *cursor += 4;
        return Ok(value);
    }

    let fifth = *available
        .get(4)
        .ok_or_else(|| Error::Corrupt("invalid postings varint".to_string()))?;
    if fifth > 0x0f {
        return Err(Error::Corrupt("postings varint overflows u32".to_string()));
    }
    *cursor += 5;
    Ok(value | (u32::from(fifth) << 28))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn hard_linked_generations_share_one_mapping_and_validate_each_open()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let active = dir.path().join("active");
        let incoming = dir.path().join("incoming");
        std::fs::write(&active, b"RAWPOS02original")?;
        let current = MappedFile::open(&active, POSTINGS_MAGIC)?;
        std::fs::hard_link(&active, &incoming)?;

        let next = MappedFile::open(&incoming, POSTINGS_MAGIC)?;
        if !Arc::ptr_eq(&current.bytes, &next.bytes) {
            return Err("hard-linked index mapped twice".into());
        }
        if !matches!(
            MappedFile::open(&incoming, LEXICON_MAGIC),
            Err(Error::Corrupt(_))
        ) {
            return Err("reused mapping did not validate its magic".into());
        }

        let weak = Arc::downgrade(&current.bytes);
        drop(current);
        std::fs::remove_file(&active)?;
        if next.bytes() != b"RAWPOS02original" {
            return Err("removing the old generation invalidated the new one".into());
        }
        drop(next);
        if weak.upgrade().is_some() {
            return Err("mapping outlived the last reader".into());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn same_length_replacement_keeps_existing_readers_on_the_previous_inode()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let active = dir.path().join("active");
        let incoming = dir.path().join("incoming");
        std::fs::write(&active, b"RAWPOS02original")?;
        let current = MappedFile::open(&active, POSTINGS_MAGIC)?;

        std::fs::write(&incoming, b"RAWPOS02modified")?;
        std::fs::rename(&incoming, &active)?;
        let next = MappedFile::open(&active, POSTINGS_MAGIC)?;
        if current.bytes() != b"RAWPOS02original" || next.bytes() != b"RAWPOS02modified" {
            return Err("readers did not retain independent generations".into());
        }
        Ok(())
    }

    #[test]
    fn varints_round_trip_boundaries() {
        for expected in [0, 1, 127, 128, 16_384, u32::MAX] {
            let mut encoded = Vec::new();
            write_varint(expected, &mut encoded);
            let mut cursor = 0;
            assert_eq!(
                read_varint(&encoded, &mut cursor, encoded.len()).expect("decode"),
                expected
            );
            assert_eq!(cursor, encoded.len());
        }
    }

    #[test]
    fn malformed_varints_and_overflowing_offsets_are_rejected() {
        for encoded in [
            vec![0x80],
            vec![0x80, 0x80, 0x80, 0x80, 0x10],
            vec![0x80, 0x80, 0x80, 0x80, 0x80, 0x00],
        ] {
            let mut cursor = 0;
            assert!(read_varint(&encoded, &mut cursor, encoded.len()).is_err());
        }
        assert!(read_u16(&[0; 8], usize::MAX).is_err());
        assert!(read_u32(&[0; 8], usize::MAX).is_err());
        assert!(read_u64(&[0; 8], usize::MAX).is_err());
    }
}
