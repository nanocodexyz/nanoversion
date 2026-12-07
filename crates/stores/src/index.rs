use nanoversion_core::{Hash, Namespace, StoreError};

pub const INDEX_SLOTS_FIRST: usize = 1 << 16;
pub const LENGTH_INLINE_MAX: u64 = 0xFFFF;
pub const SEGMENT_OFFSET_BITS: u32 = 32;
pub const SEGMENTS_MAX: u64 = 0xFFFF;
const EMPTY: u64 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Location {
    pub segment: u16,
    pub offset: u64,
    pub length_hint: u64,
}

impl Location {
    pub fn pack(self) -> u64 {
        assert!(self.offset < 1 << SEGMENT_OFFSET_BITS);
        (u64::from(self.segment) << 48) | (self.offset << 16) | self.length_hint.min(LENGTH_INLINE_MAX)
    }

    pub fn unpack(packed: u64) -> Location {
        Location {
            segment: (packed >> 48) as u16,
            offset: (packed >> 16) & ((1 << SEGMENT_OFFSET_BITS) - 1),
            length_hint: packed & LENGTH_INLINE_MAX,
        }
    }
}

pub fn namespace_code(namespace: Namespace) -> (u8, u8) {
    match namespace {
        Namespace::Blob => (0, 0),
        Namespace::Changeset => (1, 0),
        Namespace::Tree => (2, 0),
        Namespace::Derived(kind) => (3, kind),
    }
}

pub fn namespace_from_code(code: u8, kind: u8) -> Option<Namespace> {
    match (code, kind) {
        (0, 0) => Some(Namespace::Blob),
        (1, 0) => Some(Namespace::Changeset),
        (2, 0) => Some(Namespace::Tree),
        (3, kind) => Some(Namespace::Derived(kind)),
        _ => None,
    }
}

pub fn tag(namespace: Namespace, key: &Hash) -> u64 {
    let (code, kind) = namespace_code(namespace);
    let prefix = u64::from_le_bytes(key.0[..8].try_into().expect("hash has 8 bytes"));
    let salt = ((u64::from(code) << 8) | u64::from(kind)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    match prefix ^ salt {
        EMPTY => 1,
        value => value,
    }
}

pub struct Index {
    slots: Vec<[u64; 2]>,
    used: u64,
    entries_max: u64,
}

impl Index {
    pub fn new(entries_max: u64) -> Index {
        assert!(entries_max > 0);
        Index {
            slots: vec![[EMPTY, 0]; INDEX_SLOTS_FIRST],
            used: 0,
            entries_max,
        }
    }

    pub fn entries(&self) -> u64 {
        self.used
    }

    pub fn free(&self) -> u64 {
        self.entries_max - self.used
    }

    pub fn bytes(&self) -> u64 {
        (self.slots.len() * 16) as u64
    }

    pub fn find(&self, tag: u64, out: &mut Vec<Location>) {
        assert_ne!(tag, EMPTY);
        let mask = self.slots.len() - 1;
        let mut slot = tag as usize & mask;
        loop {
            let [found, packed] = self.slots[slot];
            if found == EMPTY {
                return;
            }
            if found == tag {
                out.push(Location::unpack(packed));
            }
            slot = (slot + 1) & mask;
        }
    }

    pub fn insert(&mut self, tag: u64, location: Location) -> Result<(), StoreError> {
        assert_ne!(tag, EMPTY);
        if self.used >= self.entries_max {
            return Err(StoreError::Protocol {
                what: format!("log index full at log_index_entries_max {}", self.entries_max),
            });
        }
        if (self.used + 1) * 4 > self.slots.len() as u64 * 3 {
            self.grow();
        }
        place(&mut self.slots, tag, location.pack());
        self.used += 1;
        Ok(())
    }

    fn grow(&mut self) {
        let mut slots = vec![[EMPTY, 0]; self.slots.len() * 2];
        for [found, packed] in self.slots.iter().copied() {
            if found != EMPTY {
                place(&mut slots, found, packed);
            }
        }
        self.slots = slots;
    }
}

fn place(slots: &mut [[u64; 2]], tag: u64, packed: u64) {
    let mask = slots.len() - 1;
    let mut slot = tag as usize & mask;
    while slots[slot][0] != EMPTY {
        slot = (slot + 1) & mask;
    }
    slots[slot] = [tag, packed];
}
