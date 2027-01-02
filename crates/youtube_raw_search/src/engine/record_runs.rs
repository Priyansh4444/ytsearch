//! Sorts more records than fit in memory.
//!
//! Records arrive line by line. What fills the memory is sorted by key and
//! moved to a run, a file of its own. Afterwards the runs are read side by side,
//! as many keys at a time as fit in memory, and sorted together.

use super::blood_index::{RECORD_BYTES, Room, sort};
use crate::{
    Error, Result,
    cache_io::{ColdReader, ColdWriter},
    format::widen,
};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

/// Records held in memory: 48 MB, and as much again to sort them.
pub(super) const HELD_RECORDS: usize = 4 * 1024 * 1024;

struct Run {
    path: PathBuf,
    /// The bytes of the records in each group of keys.
    groups: Vec<usize>,
}

pub(super) struct RecordRuns<'a> {
    directory: &'a Path,
    name: &'static str,
    /// Keys are read back in groups of this many. Their records are in memory
    /// together even if they are more than `held`.
    group_keys: u32,
    groups: u32,
    records: Vec<u8>,
    used: u64,
    spare: Vec<u8>,
    runs: Vec<Run>,
    held: usize,
}

impl<'a> RecordRuns<'a> {
    /// Takes records with keys below `group_keys * groups`, and keeps runs in
    /// `directory`, which must exist, in files that start with `name`.
    pub(super) fn new(
        directory: &'a Path,
        name: &'static str,
        group_keys: u32,
        groups: u32,
        held_records: usize,
    ) -> Self {
        let held = held_records.saturating_mul(RECORD_BYTES);
        Self {
            directory,
            name,
            group_keys,
            groups,
            records: vec![0; held],
            used: 0,
            spare: Vec::new(),
            runs: Vec::new(),
            held,
        }
    }

    /// Room for this many more records.
    pub(super) fn room(&mut self, records: usize) -> Result<Room<'_>> {
        let more = records.saturating_mul(RECORD_BYTES);
        if self.records.len().saturating_sub(self.used()) < more {
            self.write_run()?;
            grow(&mut self.records, more);
        }
        Ok((&mut self.records, &mut self.used))
    }

    fn used(&self) -> usize {
        usize::try_from(self.used).unwrap_or(usize::MAX)
    }

    fn write_run(&mut self) -> Result<()> {
        let used = self.used();
        let records = self.records.get_mut(..used).unwrap_or_default();
        if records.is_empty() {
            return Ok(());
        }
        grow(&mut self.spare, used);
        sort(records, &mut self.spare)?;

        let mut groups = Vec::with_capacity(widen(self.groups));
        let mut rest = records.as_chunks::<RECORD_BYTES>().0;
        for group in 1..=u64::from(self.groups) {
            // Past the largest key of all after the last group.
            let end = group.saturating_mul(self.group_keys.into());
            let count = rest.partition_point(|record| u64::from(key_of(record)) < end);
            groups.push(count.saturating_mul(RECORD_BYTES));
            rest = rest.get(count..).unwrap_or_default();
        }
        if !rest.is_empty() {
            return Err(Error::Corrupt("a record has no group".to_string()));
        }

        let file = format!("{}-{}.bin", self.name, self.runs.len());
        let path = self.directory.join(file);
        let mut output = ColdWriter::create(&path)?;
        output.write_all(records)?;
        output.finish()?;
        self.runs.push(Run { path, groups });
        self.used = 0;
        Ok(())
    }

    /// Hands over all records sorted by key, in batches that never split a key,
    /// with the number of keys a batch can have and a buffer to write to.
    pub(super) fn for_each_batch(
        mut self,
        mut visit: impl FnMut(&mut [u8], usize, &mut Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        self.write_run()?;
        let mut inputs = Vec::with_capacity(self.runs.len());
        for run in &self.runs {
            inputs.push(ColdReader::open(&run.path)?);
            // The space is free again as soon as the run is read.
            fs::remove_file(&run.path)?;
        }
        let group_bytes = |group: usize| {
            let runs = self.runs.iter().filter_map(|run| run.groups.get(group));
            runs.fold(0_usize, |total, bytes| total.saturating_add(*bytes))
        };
        let groups = widen(self.groups);
        let mut group = 0;
        while group < groups {
            // As many groups as fit, and always one.
            let first = group;
            let mut total = 0_usize;
            while group < groups {
                let with_next = total.saturating_add(group_bytes(group));
                if group > first && with_next > self.held {
                    break;
                }
                total = with_next;
                group = group.saturating_add(1);
            }
            grow(&mut self.records, total);
            let records = self.records.get_mut(..total).unwrap_or_default();
            // Lines ascend from one run to the next, and sorting keeps that.
            let mut rest = &mut *records;
            for (run, input) in self.runs.iter().zip(&mut inputs) {
                let bytes = run.groups.get(first..group).unwrap_or_default();
                let (part, after) = rest
                    .split_at_mut_checked(bytes.iter().sum())
                    .ok_or_else(|| Error::Corrupt("runs are longer than their sum".to_string()))?;
                input.read_exact(part)?;
                rest = after;
            }
            grow(&mut self.spare, total);
            sort(records, &mut self.spare)?;
            let keys = group.saturating_sub(first);
            let keys = keys.saturating_mul(widen(self.group_keys));
            visit(records, keys.min(total / RECORD_BYTES), &mut self.spare)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) const fn run_count(&self) -> usize {
        self.runs.len()
    }
}

const fn key_of(record: &[u8; RECORD_BYTES]) -> u32 {
    let [a, b, c, d, ..] = *record;
    u32::from_le_bytes([a, b, c, d])
}

/// Makes a buffer at least this long. What it held is lost.
pub(super) fn grow(buffer: &mut Vec<u8>, length: usize) {
    if buffer.len() < length {
        *buffer = Vec::new();
        *buffer = vec![0; length];
    }
}
