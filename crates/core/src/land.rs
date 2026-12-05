use crate::hash::Hash;
use crate::repo::{Canary, LandOutcome, Refusal, Repo};
use crate::store::{ObjectStore, RefStore, StoreError};

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn land(&self, ref_name: &str, changeset: &Hash) -> Result<LandOutcome, Refusal> {
        let loaded = self.changeset(changeset)?;
        let mut attempts: u32 = 0;
        let mut store_error: Option<StoreError> = None;
        while attempts < self.config.land_attempts_max {
            attempts += 1;
            let head = self.store.get_ref(ref_name)?;
            let landed = |candidate: Hash, previous: Option<Hash>, rebased: bool| LandOutcome::Landed {
                changeset: candidate,
                previous,
                rebased,
                attempts,
            };
            let (candidate, rebased) = match head {
                None => (*changeset, false),
                Some(head) if head == *changeset => return Ok(landed(head, Some(head), false)),
                Some(head) if loaded.first_parent() == Some(head) => (*changeset, false),
                Some(head) => match self.rebase(changeset, &head) {
                    Ok(rebased) => (rebased, true),
                    Err(Refusal::AlreadyPresent { onto }) if self.is_ancestor(changeset, &onto)? => {
                        return Ok(landed(*changeset, Some(onto), false));
                    }
                    Err(refusal) => return Err(refusal),
                },
            };
            if self.config.canary == Canary::LandReplaysHistory {
                self.files_from_scratch(&candidate)?;
            }
            match self.store.compare_and_swap(ref_name, head, candidate) {
                Ok(true) => return Ok(landed(candidate, head, rebased)),
                Ok(false) => store_error = None,
                Err(error) => store_error = Some(error),
            }
            if self.landed_anyway(ref_name, &candidate)? {
                return Ok(landed(candidate, head, rebased));
            }
            if self.config.canary == Canary::LandSkipsCas {
                let moved = self.store.get_ref(ref_name)?;
                if self.store.compare_and_swap(ref_name, moved, candidate)? {
                    return Ok(landed(candidate, moved, rebased));
                }
            }
        }
        match store_error {
            Some(error) => Err(Refusal::Store(error)),
            None => Err(Refusal::Contended { attempts }),
        }
    }

    pub(crate) fn landed_anyway(&self, ref_name: &str, candidate: &Hash) -> Result<bool, Refusal> {
        match self.store.get_ref(ref_name)? {
            None => Ok(false),
            Some(now) if now == *candidate => Ok(true),
            Some(now) => self.is_ancestor(candidate, &now),
        }
    }
}
