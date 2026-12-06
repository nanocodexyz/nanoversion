use crate::cache::TreeCache;
use crate::hash::Hash;
use crate::model::{Change, Changeset, ChangesetLimits, PARENTS_MAX};
use crate::store::{Namespace, ObjectStore, RefStore, StoreError};
use crate::tree::Flavor;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct Config {
    pub author_bytes_max: u64,
    pub message_bytes_max: u64,
    pub changes_max: u64,
    pub blob_bytes_max: u64,
    pub tree_entries_max: u64,
    pub land_attempts_max: u32,
    pub land_batch_max: u64,
    pub land_log_heads_max: u64,
    pub land_walk_changesets_max: u64,
    pub land_overlay_objects_max: u64,
    pub land_tree_cache_entries_max: u64,
    pub merge_lines_max: u64,
    pub history_entries_max: u64,
    pub canary: Canary,
}

impl Config {
    pub fn standard() -> Config {
        Config {
            author_bytes_max: 256,
            message_bytes_max: 64 * 1024,
            changes_max: 10_000,
            blob_bytes_max: 64 * 1024 * 1024,
            tree_entries_max: 65_536,
            land_attempts_max: 16,
            land_batch_max: 512,
            land_log_heads_max: 1024,
            land_walk_changesets_max: 256,
            land_overlay_objects_max: 1 << 16,
            land_tree_cache_entries_max: 1 << 16,
            merge_lines_max: 200_000,
            history_entries_max: 10_000,
            canary: Canary::None,
        }
    }

    pub fn changeset_limits(&self) -> ChangesetLimits {
        ChangesetLimits {
            author_bytes_max: self.author_bytes_max,
            message_bytes_max: self.message_bytes_max,
            changes_max: self.changes_max,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Canary {
    None,
    TreeSkipsDelete,
    CommitSkipsBlobCheck,
    RebaseDropsTheirs,
    LandSkipsCas,
    BlameOffByOne,
    SkipListWrongJump,
    GenerationIgnoresSecondParent,
    LandReplaysHistory,
    DiffIgnoresKind,
    TreeKeepsEmptyDirectory,
    LazyTreeSkipsChange,
    LzDistanceOffByOne,
    FrameSkipsBytesMax,
    SegmentSkipsChecksum,
    DeltaDepthUnbounded,
    CombinerDropsCandidate,
    CombinerSkipsRebase,
    CombinerMisreportsPrevious,
    CombinerReplaysStack,
    StepAnswersOnMiss,
    TokenSkipsMac,
    TokenIgnoresExpiry,
    TokenIgnoresScope,
    MirrorFollowsFirstParentOnly,
    GenerationSkipsFreshen,
    EdgeStackSkipsOverlap,
    PackSkipsBlob,
    WriteBehindSkipsDrain,
    ForwardMisroutes,
}

impl Canary {
    pub const PLANTED: [Canary; 29] = [
        Canary::TreeSkipsDelete,
        Canary::CommitSkipsBlobCheck,
        Canary::RebaseDropsTheirs,
        Canary::LandSkipsCas,
        Canary::BlameOffByOne,
        Canary::SkipListWrongJump,
        Canary::GenerationIgnoresSecondParent,
        Canary::LandReplaysHistory,
        Canary::DiffIgnoresKind,
        Canary::TreeKeepsEmptyDirectory,
        Canary::LazyTreeSkipsChange,
        Canary::LzDistanceOffByOne,
        Canary::FrameSkipsBytesMax,
        Canary::SegmentSkipsChecksum,
        Canary::DeltaDepthUnbounded,
        Canary::CombinerDropsCandidate,
        Canary::CombinerSkipsRebase,
        Canary::CombinerMisreportsPrevious,
        Canary::CombinerReplaysStack,
        Canary::StepAnswersOnMiss,
        Canary::TokenSkipsMac,
        Canary::TokenIgnoresExpiry,
        Canary::TokenIgnoresScope,
        Canary::MirrorFollowsFirstParentOnly,
        Canary::GenerationSkipsFreshen,
        Canary::EdgeStackSkipsOverlap,
        Canary::PackSkipsBlob,
        Canary::WriteBehindSkipsDrain,
        Canary::ForwardMisroutes,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Canary::None => "none",
            Canary::TreeSkipsDelete => "tree-skips-delete",
            Canary::CommitSkipsBlobCheck => "commit-skips-blob-check",
            Canary::RebaseDropsTheirs => "rebase-drops-theirs",
            Canary::LandSkipsCas => "land-skips-cas",
            Canary::BlameOffByOne => "blame-off-by-one",
            Canary::SkipListWrongJump => "skip-list-wrong-jump",
            Canary::GenerationIgnoresSecondParent => "generation-ignores-second-parent",
            Canary::LandReplaysHistory => "land-replays-history",
            Canary::DiffIgnoresKind => "diff-ignores-kind",
            Canary::TreeKeepsEmptyDirectory => "tree-keeps-empty-directory",
            Canary::LazyTreeSkipsChange => "lazy-tree-skips-change",
            Canary::LzDistanceOffByOne => "lz-distance-off-by-one",
            Canary::FrameSkipsBytesMax => "frame-skips-bytes-max",
            Canary::SegmentSkipsChecksum => "segment-skips-checksum",
            Canary::DeltaDepthUnbounded => "delta-depth-unbounded",
            Canary::CombinerDropsCandidate => "combiner-drops-candidate",
            Canary::CombinerSkipsRebase => "combiner-skips-rebase",
            Canary::CombinerMisreportsPrevious => "combiner-misreports-previous",
            Canary::CombinerReplaysStack => "combiner-replays-stack",
            Canary::StepAnswersOnMiss => "step-answers-on-miss",
            Canary::TokenSkipsMac => "token-skips-mac",
            Canary::TokenIgnoresExpiry => "token-ignores-expiry",
            Canary::TokenIgnoresScope => "token-ignores-scope",
            Canary::MirrorFollowsFirstParentOnly => "mirror-follows-first-parent-only",
            Canary::GenerationSkipsFreshen => "generation-skips-freshen",
            Canary::EdgeStackSkipsOverlap => "edge-stack-skips-overlap",
            Canary::PackSkipsBlob => "pack-skips-blob",
            Canary::WriteBehindSkipsDrain => "write-behind-skips-drain",
            Canary::ForwardMisroutes => "forward-misroutes",
        }
    }

    pub fn from_name(name: &str) -> Option<Canary> {
        std::iter::once(Canary::None)
            .chain(Canary::PLANTED)
            .find(|canary| canary.name() == name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntryKind {
    Directory,
    File(crate::model::Kind),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: crate::name::Name,
    pub kind: EntryKind,
    pub hash: Hash,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub paths: Vec<crate::model::Path>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Store(StoreError),
    Missing { what: &'static str, key: Hash },
    Corrupt { what: &'static str, key: Hash },
    Invalid { what: String },
    Full { bound: &'static str, value: u64 },
    Conflict(Conflict),
    Contended { attempts: u32 },
    AlreadyPresent { onto: Hash },
    Unauthenticated { reason: &'static str },
    Forbidden { reason: &'static str },
}

impl From<StoreError> for Refusal {
    fn from(error: StoreError) -> Self {
        Refusal::Store(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandOutcome {
    Landed {
        changeset: Hash,
        previous: Option<Hash>,
        rebased: bool,
        attempts: u32,
    },
}

pub struct Repo<S> {
    pub store: S,
    pub config: Config,
    pub tree_cache: Arc<TreeCache>,
}

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn new(store: S, config: Config) -> Self {
        let tree_cache = Arc::new(TreeCache::new(0));
        Self { store, config, tree_cache }
    }

    pub fn sharing_cache(store: S, config: Config, tree_cache: Arc<TreeCache>) -> Self {
        Self { store, config, tree_cache }
    }

    pub fn put_blob(&self, bytes: &[u8]) -> Result<Hash, Refusal> {
        if bytes.len() as u64 > self.config.blob_bytes_max {
            return Err(Refusal::Full {
                bound: "blob_bytes_max",
                value: bytes.len() as u64,
            });
        }
        let hash = Hash::of(bytes);
        self.store.put(Namespace::Blob, &hash, bytes)?;
        Ok(hash)
    }

    pub fn get_blob(&self, hash: &Hash) -> Result<Vec<u8>, Refusal> {
        let bytes = self
            .store
            .get(Namespace::Blob, hash)?
            .ok_or(Refusal::Missing { what: "blob", key: *hash })?;
        if Hash::of(&bytes) != *hash {
            return Err(Refusal::Corrupt { what: "blob", key: *hash });
        }
        Ok(bytes)
    }

    pub fn changeset(&self, id: &Hash) -> Result<Changeset, Refusal> {
        let bytes = self.store.get(Namespace::Changeset, id)?.ok_or(Refusal::Missing {
            what: "changeset",
            key: *id,
        })?;
        if Hash::of(&bytes) != *id {
            return Err(Refusal::Corrupt {
                what: "changeset",
                key: *id,
            });
        }
        Changeset::decode(&bytes, &self.config.changeset_limits()).map_err(|_| Refusal::Corrupt {
            what: "changeset",
            key: *id,
        })
    }

    pub fn commit(&self, changeset: Changeset) -> Result<Hash, Refusal> {
        self.check_commit(&changeset)?;
        self.store_changeset(&changeset)
    }

    pub fn commit_for_land(&self, changeset: Changeset) -> Result<Hash, Refusal> {
        self.check_limits(&changeset)?;
        for parent in &changeset.parents {
            if self.store.get(Namespace::Changeset, parent)?.is_none() {
                return Err(Refusal::Missing {
                    what: "changeset",
                    key: *parent,
                });
            }
        }
        self.check_blobs(&changeset, |hash| {
            Ok(self.store.get(Namespace::Blob, hash)?.map(|bytes| bytes.len()))
        })?;
        let bytes = changeset.encode();
        let id = Hash::of(&bytes);
        self.store.put(Namespace::Changeset, &id, &bytes)?;
        Ok(id)
    }

    fn check_commit(&self, changeset: &Changeset) -> Result<(), Refusal> {
        self.check_limits(changeset)?;
        for parent in &changeset.parents {
            self.changeset(parent)?;
        }
        self.check_blobs(changeset, |hash| Ok(Some(self.get_blob(hash)?.len())))
    }

    fn check_blobs(&self, changeset: &Changeset, length: impl Fn(&Hash) -> Result<Option<usize>, Refusal>) -> Result<(), Refusal> {
        if self.config.canary != Canary::CommitSkipsBlobCheck {
            for change in &changeset.changes {
                if let Change::Put { blob, bytes, path, .. } = change {
                    let found = length(blob)?.ok_or(Refusal::Missing { what: "blob", key: *blob })?;
                    if found as u64 != *bytes {
                        return Err(Refusal::Invalid {
                            what: format!("put bytes {bytes} but blob holds {found}: {}", path.as_str()),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn check_limits(&self, changeset: &Changeset) -> Result<(), Refusal> {
        let limits = [
            ("author_bytes_max", changeset.author.len() as u64, self.config.author_bytes_max),
            ("message_bytes_max", changeset.message.len() as u64, self.config.message_bytes_max),
            ("changes_max", changeset.changes.len() as u64, self.config.changes_max),
        ];
        for (bound, value, value_max) in limits {
            if value > value_max {
                return Err(Refusal::Full { bound, value });
            }
        }
        if changeset.parents.len() > PARENTS_MAX {
            return Err(Refusal::Invalid {
                what: format!("{} parents", changeset.parents.len()),
            });
        }
        if changeset.parents.len() == 2 && changeset.parents[0] == changeset.parents[1] {
            return Err(Refusal::Invalid {
                what: "duplicate parent".to_string(),
            });
        }
        for pair in changeset.changes.windows(2) {
            if pair[0].path() >= pair[1].path() {
                return Err(Refusal::Invalid {
                    what: format!("changes not sorted and unique: {}", pair[1].path().as_str()),
                });
            }
        }
        Ok(())
    }

    pub(crate) fn store_changeset(&self, changeset: &Changeset) -> Result<Hash, Refusal> {
        let bytes = changeset.encode();
        let id = Hash::of(&bytes);
        let (parent_root, parent_history) = match changeset.first_parent() {
            Some(parent) => (self.root_tree(&parent)?, self.history_tree(&parent)?),
            None => {
                let empty = self.empty_tree()?;
                (empty, empty)
            }
        };
        let root = self.rewrite_root(&parent_root, &changeset.changes, Flavor::Content)?;
        self.store.put(Namespace::Changeset, &id, &bytes)?;
        let history = self.rewrite_root(&parent_history, &changeset.changes, Flavor::History { changeset: id })?;
        self.put_derived_hash(crate::derived::DERIVED_ROOT_TREE, &id, &root)?;
        self.put_derived_hash(crate::derived::DERIVED_HISTORY_TREE, &id, &history)?;
        self.ancestry(&id)?;
        Ok(id)
    }
}
