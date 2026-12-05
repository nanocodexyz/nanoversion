use crate::hash::Hash;
use crate::repo::{Canary, LandOutcome, Refusal, Repo};
use crate::store::{ObjectStore, RefStore};

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn land(&self, ref_name: &str, changeset: &Hash) -> Result<LandOutcome, Refusal> {
        let loaded = self.changeset(changeset)?;
        let mut attempts: u32 = 0;
        while attempts < self.config.land_attempts_max {
            attempts += 1;
            let head = self.store.get_ref(ref_name)?;
            let (candidate, rebased) = match head {
                None => (*changeset, false),
                Some(head) if head == *changeset => {
                    return Ok(LandOutcome::Landed {
                        changeset: head,
                        previous: Some(head),
                        rebased: false,
                        attempts,
                    });
                }
                Some(head) if loaded.first_parent() == Some(head) => (*changeset, false),
                Some(head) => (self.rebase(changeset, &head)?, true),
            };
            if self.store.compare_and_swap(ref_name, head, candidate)? {
                return Ok(LandOutcome::Landed {
                    changeset: candidate,
                    previous: head,
                    rebased,
                    attempts,
                });
            }
            if self.config.canary == Canary::LandSkipsCas {
                let moved = self.store.get_ref(ref_name)?;
                if self.store.compare_and_swap(ref_name, moved, candidate)? {
                    return Ok(LandOutcome::Landed {
                        changeset: candidate,
                        previous: moved,
                        rebased,
                        attempts,
                    });
                }
            }
        }
        Err(Refusal::Contended { attempts })
    }
}
