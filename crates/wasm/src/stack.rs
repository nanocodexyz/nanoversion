use nanoversion_core::{Change, Hash, Touched};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub const STACK_CHANGESETS_MAX: usize = 4096;
pub const STACK_REFS_MAX: usize = 256;
pub const STACK_WALK_CHANGESETS_MAX: usize = 1024;

#[derive(Debug, Clone)]
pub struct Moved {
    pub name: String,
    pub before: Option<Hash>,
    pub after: Option<Hash>,
    pub landed: Vec<(Option<Hash>, Hash, Touched)>,
}

#[derive(Default)]
struct Stack {
    first: u64,
    entries: VecDeque<(Hash, Touched)>,
    positions: BTreeMap<Hash, u64>,
}

impl Stack {
    fn starting_at(head: Hash) -> Stack {
        let mut stack = Stack::default();
        stack.push(head, Touched::default());
        stack
    }

    fn last(&self) -> Option<Hash> {
        self.entries.back().map(|(id, _)| *id)
    }

    fn push(&mut self, id: Hash, touched: Touched) {
        assert!(!self.positions.contains_key(&id), "a changeset is stacked once");
        if self.entries.len() >= STACK_CHANGESETS_MAX {
            let (dropped, _) = self.entries.pop_front().expect("a full stack holds entries");
            self.positions.remove(&dropped);
            self.first += 1;
        }
        self.positions.insert(id, self.first + self.entries.len() as u64);
        self.entries.push_back((id, touched));
        assert!(self.entries.len() <= STACK_CHANGESETS_MAX);
        assert_eq!(self.entries.len(), self.positions.len());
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

    pub fn unchanged_since(&self, name: &str, head: &Hash, base: &Hash, proposed: &[Change], skips_overlap: bool) -> bool {
        let Some(stack) = self.refs.get(name) else {
            return false;
        };
        if stack.last() != Some(*head) || base == head {
            return false;
        }
        let Some(position) = stack.positions.get(base) else {
            return false;
        };
        let start = usize::try_from(position - stack.first).expect("stack position fits usize") + 1;
        if stack.entries.len() - start > STACK_WALK_CHANGESETS_MAX {
            return false;
        }
        stack
            .entries
            .range(start..)
            .all(|(_, touched)| skips_overlap || !touched.overlaps(proposed))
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
        let mut next: BTreeMap<Option<Hash>, (Hash, Touched)> = BTreeMap::new();
        let mut seen: BTreeSet<Hash> = BTreeSet::new();
        for (previous, changeset, touched) in moved.landed {
            if stack.positions.contains_key(&changeset) || !seen.insert(changeset) {
                continue;
            }
            next.insert(previous, (changeset, touched));
        }
        while let Some((changeset, touched)) = next.remove(&stack.last()) {
            stack.push(changeset, touched);
        }
        if stack.last() != Some(after) {
            *stack = Stack::starting_at(after);
        }
    }

    pub fn clear(&mut self) {
        self.refs.clear();
    }
}
