use crate::derived::DERIVE_CHANGESETS_MAX;
use crate::hash::Hash;
use crate::model::{Change, Changeset, Kind, Path};
use crate::repo::{Entry, EntryKind, Refusal, Repo, Tree};
use crate::store::{ObjectStore, RefStore};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileState {
    pub kind: Kind,
    pub blob: Hash,
    pub bytes: u64,
}

enum Node {
    File(FileState),
    Directory(BTreeMap<String, Node>),
}

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn files_from_scratch(&self, changeset: &Hash) -> Result<BTreeMap<Path, FileState>, Refusal> {
        let mut chain: Vec<Changeset> = Vec::new();
        let mut current = Some(*changeset);
        while let Some(at) = current {
            if chain.len() as u64 >= DERIVE_CHANGESETS_MAX {
                return Err(Refusal::Full {
                    bound: "DERIVE_CHANGESETS_MAX",
                    value: chain.len() as u64,
                });
            }
            let loaded = self.changeset(&at)?;
            current = loaded.first_parent();
            chain.push(loaded);
        }
        let mut files: BTreeMap<Path, FileState> = BTreeMap::new();
        for loaded in chain.iter().rev() {
            for change in &loaded.changes {
                match change {
                    Change::Put { path, kind, blob, bytes } => {
                        files.insert(
                            path.clone(),
                            FileState {
                                kind: *kind,
                                blob: *blob,
                                bytes: *bytes,
                            },
                        );
                    }
                    Change::Delete { path } => {
                        files.remove(path);
                    }
                }
            }
        }
        Ok(files)
    }

    pub fn root_tree_from_scratch(&self, changeset: &Hash) -> Result<Hash, Refusal> {
        let files = self.files_from_scratch(changeset)?;
        Ok(tree_of_files(&files).hash())
    }
}

pub fn tree_of_files(files: &BTreeMap<Path, FileState>) -> Tree {
    let mut root: BTreeMap<String, Node> = BTreeMap::new();
    for (path, state) in files {
        let parts: Vec<&str> = path.components().collect();
        let mut directory = &mut root;
        for part in &parts[..parts.len() - 1] {
            let node = directory
                .entry(part.to_string())
                .or_insert_with(|| Node::Directory(BTreeMap::new()));
            directory = match node {
                Node::Directory(children) => children,
                Node::File(_) => panic!("file and directory at one path: {}", path.as_str()),
            };
        }
        directory.insert(parts[parts.len() - 1].to_string(), Node::File(*state));
    }
    tree_of_nodes(&root)
}

fn tree_of_nodes(nodes: &BTreeMap<String, Node>) -> Tree {
    let entries = nodes
        .iter()
        .map(|(name, node)| match node {
            Node::File(state) => Entry {
                name: crate::name::Name::new(name),
                kind: EntryKind::File(state.kind),
                hash: state.blob,
                bytes: state.bytes,
            },
            Node::Directory(children) => {
                let tree = tree_of_nodes(children);
                Entry {
                    name: crate::name::Name::new(name),
                    kind: EntryKind::Directory,
                    hash: tree.hash(),
                    bytes: tree.bytes_total(),
                }
            }
        })
        .collect();
    Tree { entries }
}
