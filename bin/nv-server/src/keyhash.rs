use std::hash::{BuildHasher, Hasher, RandomState};

const HASH_KEY_BYTES: usize = 32;
const FOLD_MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;
const MIX_MULTIPLIER: u64 = 0xff51_afd7_ed55_8ccd;

#[derive(Clone, Copy)]
pub struct HashKeyed {
    seed: u64,
}

impl Default for HashKeyed {
    fn default() -> HashKeyed {
        HashKeyed {
            seed: RandomState::new().hash_one(FOLD_MULTIPLIER),
        }
    }
}

impl BuildHasher for HashKeyed {
    type Hasher = HashKeyedHasher;

    fn build_hasher(&self) -> HashKeyedHasher {
        HashKeyedHasher { state: self.seed }
    }
}

pub struct HashKeyedHasher {
    state: u64,
}

impl HashKeyedHasher {
    fn mix(&mut self, value: u64) {
        self.state = (self.state ^ value).wrapping_mul(MIX_MULTIPLIER);
    }
}

impl Hasher for HashKeyedHasher {
    fn finish(&self) -> u64 {
        self.state
    }

    fn write(&mut self, bytes: &[u8]) {
        assert_eq!(bytes.len(), HASH_KEY_BYTES, "hash-keyed maps hash only content hashes");
        let (prefix, _) = bytes.split_first_chunk::<8>().expect("a content hash holds eight bytes");
        let full = u128::from(self.state ^ u64::from_le_bytes(*prefix)) * u128::from(FOLD_MULTIPLIER);
        self.state = (full as u64) ^ ((full >> 64) as u64);
    }

    fn write_u8(&mut self, value: u8) {
        self.mix(u64::from(value));
    }

    fn write_u32(&mut self, value: u32) {
        self.mix(u64::from(value));
    }

    fn write_u64(&mut self, value: u64) {
        self.mix(value);
    }

    fn write_usize(&mut self, value: usize) {
        self.mix(value as u64);
    }

    fn write_isize(&mut self, value: isize) {
        self.mix(value as u64);
    }
}
