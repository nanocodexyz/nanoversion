use nanoversion_core::{Change, Hash};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};

pub const STACK_CHANGESETS_MAX: usize = 4096;
pub const STACK_REFS_MAX: usize = 256;
pub const STACK_WALK_CHANGESETS_MAX: usize = 1024;
pub const STACK_KEYS_MAX: usize = 65536;
const PATH_KEY_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const PATH_KEY_PRIME: u64 = 0x0000_0100_0000_01b3;

fn path_key_step(state: u64, byte: u8) -> u64 {
    (state ^ u64::from(byte)).wrapping_mul(PATH_KEY_PRIME)
}

#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = path_key_step(self.0, byte);
        }
    }
    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct KeyHashed;

impl BuildHasher for KeyHashed {
    type Hasher = KeyHasher;
    fn build_hasher(&self) -> KeyHasher {
        KeyHasher(0)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Keys {
    files: Vec<u64>,
    directories: Vec<u64>,
}

impl Keys {
    pub fn of(changes: &[Change]) -> Keys {
        let mut keys = Keys::default();
        for change in changes {
            let mut state = PATH_KEY_OFFSET;
            for byte in change.path().as_str().bytes() {
                if byte == b'/' {
                    keys.directories.push(state);
                }
                state = path_key_step(state, byte);
            }
            keys.files.push(state);
        }
        keys
    }
}

#[derive(Debug, Clone)]
pub struct Moved {
    pub name: String,
    pub before: Option<Hash>,
    pub after: Option<Hash>,
    pub landed: Vec<(Option<Hash>, Hash, Keys)>,
}

#[derive(Default)]
struct Stack {
    first: u64,
    entries: VecDeque<Hash>,
    positions: BTreeMap<Hash, u64>,
    files: HashMap<u64, u64, KeyHashed>,
    directories: HashMap<u64, u64, KeyHashed>,
}

impl Stack {
    fn starting_at(head: Hash) -> Stack {
        let mut stack = Stack::default();
        stack.push(head, &Keys::default());
        stack
    }

    fn last(&self) -> Option<Hash> {
        self.entries.back().copied()
    }

    fn push(&mut self, id: Hash, keys: &Keys) {
        assert!(!self.positions.contains_key(&id), "a changeset is stacked once");
        if self.entries.len() >= STACK_CHANGESETS_MAX {
            let dropped = self.entries.pop_front().expect("a full stack holds entries");
            self.positions.remove(&dropped);
            self.first += 1;
        }
        let position = self.first + self.entries.len() as u64;
        self.positions.insert(id, position);
        self.entries.push_back(id);
        for &key in &keys.files {
            self.files.insert(key, position);
        }
        for &key in &keys.directories {
            self.directories.insert(key, position);
        }
        if self.files.len() + self.directories.len() > STACK_KEYS_MAX {
            let first = self.first;
            self.files.retain(|_, at| *at >= first);
            self.directories.retain(|_, at| *at >= first);
        }
        if self.files.len() + self.directories.len() > STACK_KEYS_MAX {
            *self = Stack::starting_at(id);
        }
        assert!(self.entries.len() <= STACK_CHANGESETS_MAX);
        assert!(self.files.len() + self.directories.len() <= STACK_KEYS_MAX);
        assert_eq!(self.entries.len(), self.positions.len());
    }

    fn touched_after<'a>(&self, position: u64, proposed: impl IntoIterator<Item = &'a str>) -> bool {
        let after = |keys: &HashMap<u64, u64, KeyHashed>, key: u64| keys.get(&key).is_some_and(|at| *at > position);
        proposed.into_iter().any(|path| {
            let mut state = PATH_KEY_OFFSET;
            for byte in path.bytes() {
                if byte == b'/' && after(&self.files, state) {
                    return true;
                }
                state = path_key_step(state, byte);
            }
            after(&self.files, state) || after(&self.directories, state)
        })
    }
}

#[derive(Default)]
pub struct Stacks {
    refs: BTreeMap<String, Stack>,
}

impl Stacks {
    pub fn knows(&self, name: &str) -> bool {
        self.refs.contains_key(name)
    }

    pub fn unchanged_since<'a>(
        &self,
        name: &str,
        head: &Hash,
        base: &Hash,
        proposed: impl IntoIterator<Item = &'a str>,
        skips_overlap: bool,
    ) -> bool {
        let Some(stack) = self.refs.get(name) else {
            return false;
        };
        if stack.last() != Some(*head) || base == head {
            return false;
        }
        let Some(&position) = stack.positions.get(base) else {
            return false;
        };
        let start = usize::try_from(position - stack.first).expect("stack position fits usize") + 1;
        if stack.entries.len() - start > STACK_WALK_CHANGESETS_MAX {
            return false;
        }
        skips_overlap || !stack.touched_after(position, proposed)
    }

    pub fn advance(&mut self, moved: Moved) {
        let Some(after) = moved.after else {
            self.refs.remove(&moved.name);
            return;
        };
        if !self.refs.contains_key(&moved.name) && self.refs.len() >= STACK_REFS_MAX {
            self.refs.clear();
        }
        let stack = self.refs.entry(moved.name).or_default();
        if stack.last() != moved.before {
            *stack = match moved.before {
                Some(before) => Stack::starting_at(before),
                None => Stack::default(),
            };
        }
        let mut next: BTreeMap<Option<Hash>, (Hash, Keys)> = BTreeMap::new();
        let mut seen: BTreeSet<Hash> = BTreeSet::new();
        for (previous, changeset, keys) in moved.landed {
            if stack.positions.contains_key(&changeset) || !seen.insert(changeset) {
                continue;
            }
            next.insert(previous, (changeset, keys));
        }
        while let Some((changeset, keys)) = next.remove(&stack.last()) {
            stack.push(changeset, &keys);
        }
        if stack.last() != Some(after) {
            *stack = Stack::starting_at(after);
        }
    }

    pub fn clear(&mut self) {
        self.refs.clear();
    }
}
