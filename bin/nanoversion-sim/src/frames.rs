use crate::sim::{Checked, Invariant, Sim};
use nanoversion_core::frame::{Encoding, decode, encode, parse};
use nanoversion_core::segment::{encode_record, scan};
use nanoversion_core::{Hash, Namespace, ObjectStore};

pub const FUZZ_FRAMES_PER_STEP: usize = 2;
pub const SEGMENT_RECORDS_MAX: usize = 8;

impl Sim {
    pub fn check_frames(&mut self, fresh: &[(Namespace, Hash)]) -> Checked<()> {
        let mut frames: Vec<(Namespace, Hash, Vec<u8>)> = Vec::with_capacity(fresh.len());
        for (namespace, key) in fresh {
            let frame = self
                .repo
                .store
                .memory
                .inner
                .get(*namespace, key)
                .expect("memory get")
                .expect("logged object exists");
            let header = parse(&frame).map_err(|error| self.violation(Invariant::Frame, format!("{key:?} frame header: {error:?}")))?;
            if let Some(base) = header.base
                && (base.depth == 0 || base.depth > self.framed.delta_depth_max)
            {
                return Err(self.violation(
                    Invariant::Frame,
                    format!(
                        "{key:?} is a delta at depth {} over {:?}, depth max {}",
                        base.depth, base.key, self.framed.delta_depth_max
                    ),
                ));
            }
            frames.push((*namespace, *key, frame));
        }
        for _ in 0..FUZZ_FRAMES_PER_STEP.min(frames.len()) {
            let (namespace, key, _) = frames[self.prng.index(frames.len())].clone();
            self.check_codec(namespace, &key)?;
        }
        self.check_segment(&frames)
    }

    fn check_codec(&mut self, namespace: Namespace, key: &Hash) -> Checked<()> {
        let bytes = self
            .repo
            .store
            .memory
            .get(namespace, key)
            .expect("memory get")
            .expect("logged object exists");
        let dictionary = self.repo.store.memory.current_dictionary().filter(|_| self.prng.chance(700));
        let encoding = Encoding {
            dictionary: dictionary.as_deref(),
            base: None,
            chain_steps: self.prng.between(1, 32) as usize,
            canary: self.config.canary,
        };
        let frame = encode(&bytes, &encoding);
        let header = parse(&frame).map_err(|error| self.violation(Invariant::Frame, format!("own frame header: {error:?}")))?;
        let used = header.dictionary.and(dictionary.as_deref());
        let decoded = decode(&frame, &header, used, None, bytes.len() as u64, self.config.canary);
        if decoded.as_ref() != Ok(&bytes) {
            return Err(self.violation(
                Invariant::Frame,
                format!("{key:?} does not round-trip its frame: {:?}", decoded.err()),
            ));
        }
        if !bytes.is_empty() && decode(&frame, &header, used, None, bytes.len() as u64 - 1, self.config.canary).is_ok() {
            return Err(self.violation(Invariant::Frame, format!("{key:?} decoded past its bytes max")));
        }
        let mut mutated = frame.clone();
        let at = self.prng.index(mutated.len());
        mutated[at] ^= 1 << self.prng.below(8);
        if let Ok(header) = parse(&mutated)
            && header.dictionary == used.map(|dictionary| dictionary.id())
            && header.base.is_none()
            && let Ok(output) = decode(&mutated, &header, used, None, bytes.len() as u64, self.config.canary)
            && output.len() > bytes.len()
        {
            return Err(self.violation(Invariant::Frame, format!("mutated frame of {key:?} decoded past its bytes max")));
        }
        Ok(())
    }

    fn check_segment(&mut self, frames: &[(Namespace, Hash, Vec<u8>)]) -> Checked<()> {
        let records: Vec<&(Namespace, Hash, Vec<u8>)> = frames.iter().take(SEGMENT_RECORDS_MAX).collect();
        if records.is_empty() {
            return Ok(());
        }
        let mut segment = Vec::new();
        for (namespace, key, frame) in &records {
            segment.extend(encode_record(*namespace, key, frame));
        }
        if self.prng.chance(500) {
            let at = self.prng.index(segment.len());
            segment[at] ^= 1 << self.prng.below(8);
        } else {
            segment.truncate(self.prng.index(segment.len() + 1));
        }
        let scanned = scan(&segment, self.framed.object_bytes_max, self.config.canary);
        for (index, record) in scanned.records.iter().enumerate() {
            let (namespace, key, frame) = records[index];
            let start = record.payload_offset as usize;
            let payload = &segment[start..start + record.payload_bytes as usize];
            if record.namespace != *namespace || record.key != *key || payload != &frame[..] {
                return Err(self.violation(Invariant::Frame, format!("segment record {index} for {key:?} came back altered")));
            }
        }
        Ok(())
    }
}
