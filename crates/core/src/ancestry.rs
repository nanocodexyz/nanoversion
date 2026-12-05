use crate::derived::Ancestry;
use crate::hash::Hash;
use crate::repo::{Refusal, Repo};
use crate::store::{ObjectStore, RefStore};
use std::collections::{BTreeMap, BTreeSet};

pub const ANCESTRY_VISITS_MAX: u64 = 1 << 20;

const FROM_A: u8 = 1;
const FROM_B: u8 = 2;

struct Visits {
    count: u64,
}

impl Visits {
    fn step(&mut self) -> Result<(), Refusal> {
        self.count += 1;
        if self.count > ANCESTRY_VISITS_MAX {
            return Err(Refusal::Full {
                bound: "ANCESTRY_VISITS_MAX",
                value: self.count,
            });
        }
        Ok(())
    }
}

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn is_ancestor(&self, ancestor: &Hash, descendant: &Hash) -> Result<bool, Refusal> {
        let mut known: BTreeMap<Hash, Ancestry> = BTreeMap::new();
        let target = self.ancestry_known(ancestor, &mut known)?.generation;
        let mut stack: Vec<Hash> = vec![*descendant];
        let mut seen: BTreeSet<Hash> = BTreeSet::new();
        let mut visits = Visits { count: 0 };
        while let Some(node) = stack.pop() {
            if node == *ancestor {
                return Ok(true);
            }
            if !seen.insert(node) {
                continue;
            }
            visits.step()?;
            let record = self.ancestry_known(&node, &mut known)?;
            if record.generation <= target {
                continue;
            }
            stack.extend(record.parents.iter().skip(1));
            let lifted = self.lift(&node, &record, target, &mut known, &mut visits)?;
            if lifted != node {
                stack.push(lifted);
            }
        }
        Ok(false)
    }

    fn lift(
        &self,
        node: &Hash,
        record: &Ancestry,
        target: u64,
        known: &mut BTreeMap<Hash, Ancestry>,
        visits: &mut Visits,
    ) -> Result<Hash, Refusal> {
        let merges_below = record.merges - u64::from(record.is_merge());
        let mut current = *node;
        let mut current_record = record.clone();
        for level in (0..current_record.skips.len()).rev() {
            let Some(&jump) = current_record.skips.get(level) else {
                continue;
            };
            visits.step()?;
            let jump_record = self.ancestry_known(&jump, known)?;
            if jump_record.generation >= target && jump_record.merges == merges_below {
                current = jump;
                current_record = jump_record;
            }
        }
        Ok(current)
    }

    pub fn merge_base(&self, a: &Hash, b: &Hash) -> Result<Option<Hash>, Refusal> {
        let mut known: BTreeMap<Hash, Ancestry> = BTreeMap::new();
        let record_a = self.ancestry_known(a, &mut known)?;
        let record_b = self.ancestry_known(b, &mut known)?;
        if a == b {
            return Ok(Some(*a));
        }
        let mut visits = Visits { count: 0 };
        let meet = self.first_parent_meet(*a, record_a.clone(), *b, record_b.clone(), &mut known, &mut visits)?;
        match meet {
            Some(meet) if meet == *a || meet == *b => return Ok(Some(meet)),
            Some(meet) => {
                let merges = self.ancestry_known(&meet, &mut known)?.merges;
                if record_a.merges == merges && record_b.merges == merges {
                    return Ok(Some(meet));
                }
            }
            None => {
                if record_a.merges == 0 && record_b.merges == 0 {
                    return Ok(None);
                }
            }
        }
        self.paint(a, b, &mut known, &mut visits)
    }

    fn first_parent_meet(
        &self,
        a: Hash,
        record_a: Ancestry,
        b: Hash,
        record_b: Ancestry,
        known: &mut BTreeMap<Hash, Ancestry>,
        visits: &mut Visits,
    ) -> Result<Option<Hash>, Refusal> {
        let (mut x, mut record_x, mut y, mut record_y) = (a, record_a, b, record_b);
        while record_x.depth != record_y.depth {
            if record_x.depth < record_y.depth {
                std::mem::swap(&mut x, &mut y);
                std::mem::swap(&mut record_x, &mut record_y);
            }
            let distance = record_x.depth - record_y.depth;
            let level = (63 - distance.leading_zeros() as usize).min(record_x.skips.len() - 1);
            visits.step()?;
            x = record_x.skips[level];
            record_x = self.ancestry_known(&x, known)?;
        }
        if x == y {
            return Ok(Some(x));
        }
        for level in (0..record_x.skips.len().min(record_y.skips.len())).rev() {
            let (Some(&jump_x), Some(&jump_y)) = (record_x.skips.get(level), record_y.skips.get(level)) else {
                continue;
            };
            if jump_x != jump_y {
                visits.step()?;
                x = jump_x;
                y = jump_y;
                record_x = self.ancestry_known(&x, known)?;
                record_y = self.ancestry_known(&y, known)?;
            }
        }
        match (record_x.first_parent(), record_y.first_parent()) {
            (Some(parent_x), Some(parent_y)) if parent_x == parent_y => Ok(Some(parent_x)),
            _ => Ok(None),
        }
    }

    fn paint(&self, a: &Hash, b: &Hash, known: &mut BTreeMap<Hash, Ancestry>, visits: &mut Visits) -> Result<Option<Hash>, Refusal> {
        let mut queue: BTreeSet<(u64, Hash)> = BTreeSet::new();
        let mut flags: BTreeMap<Hash, u8> = BTreeMap::new();
        let mut pending = [0u64; 2];
        for (node, flag) in [(*a, FROM_A), (*b, FROM_B)] {
            let generation = self.ancestry_known(&node, known)?.generation;
            enqueue(&mut queue, &mut flags, &mut pending, node, generation, flag);
        }
        while pending[0] > 0 && pending[1] > 0 {
            let Some((_, node)) = queue.pop_last() else {
                break;
            };
            visits.step()?;
            let flag = flags[&node];
            for (index, bit) in [FROM_A, FROM_B].into_iter().enumerate() {
                if flag & bit != 0 {
                    pending[index] -= 1;
                }
            }
            if flag == FROM_A | FROM_B {
                return Ok(Some(node));
            }
            let parents = self.ancestry_known(&node, known)?.parents;
            for parent in parents {
                let generation = self.ancestry_known(&parent, known)?.generation;
                enqueue(&mut queue, &mut flags, &mut pending, parent, generation, flag);
            }
        }
        Ok(None)
    }
}

fn enqueue(
    queue: &mut BTreeSet<(u64, Hash)>,
    flags: &mut BTreeMap<Hash, u8>,
    pending: &mut [u64; 2],
    node: Hash,
    generation: u64,
    flag: u8,
) {
    let old = flags.get(&node).copied().unwrap_or(0);
    let new = old | flag;
    if new == old {
        return;
    }
    if old != 0 && !queue.contains(&(generation, node)) {
        return;
    }
    flags.insert(node, new);
    queue.insert((generation, node));
    for (index, bit) in [FROM_A, FROM_B].into_iter().enumerate() {
        if new & bit != 0 && old & bit == 0 {
            pending[index] += 1;
        }
    }
}
