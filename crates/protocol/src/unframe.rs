use crate::source::verify;
use nanoversion_core::dictionary::{Dictionary, DictionaryId};
use nanoversion_core::frame::{Header, decode, parse};
use nanoversion_core::framed::{DERIVED_DICTIONARY, DICTIONARIES_MAX};
use nanoversion_core::{Canary, Hash, Namespace, StoreError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

pub trait FrameSource: Send + Sync {
    fn frames(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError>;
}

pub struct Unframer {
    dictionaries: RwLock<BTreeMap<DictionaryId, Arc<Dictionary>>>,
    bytes_max: u64,
}

fn corrupt(namespace: Namespace, key: &Hash) -> impl Fn(nanoversion_core::codec::DecodeError) -> StoreError + '_ {
    move |_| StoreError::Corrupt { namespace, key: *key }
}

pub fn wire_header(namespace: Namespace, key: &Hash, frame: &[u8]) -> Result<Header, StoreError> {
    let header = parse(frame).map_err(corrupt(namespace, key))?;
    if header.base.is_some() {
        return Err(StoreError::Corrupt { namespace, key: *key });
    }
    Ok(header)
}

impl Unframer {
    pub fn new(bytes_max: u64) -> Unframer {
        Unframer {
            dictionaries: RwLock::new(BTreeMap::new()),
            bytes_max,
        }
    }

    fn known(&self, id: &DictionaryId) -> Option<Arc<Dictionary>> {
        self.dictionaries.read().expect("dictionaries lock").get(id).cloned()
    }

    fn learn(&self, source: &dyn FrameSource, ids: &BTreeSet<DictionaryId>) -> Result<(), StoreError> {
        let missing: Vec<(Namespace, Hash)> = ids
            .iter()
            .filter(|id| self.known(id).is_none())
            .map(|id| (Namespace::Derived(DERIVED_DICTIONARY), Dictionary::key(id)))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let frames = source.frames(&missing)?;
        for ((namespace, key), frame) in missing.iter().zip(frames) {
            let frame = frame.ok_or(StoreError::Corrupt {
                namespace: *namespace,
                key: *key,
            })?;
            let header = wire_header(*namespace, key, &frame)?;
            let bytes = decode(&frame, &header, None, None, self.bytes_max, Canary::None).map_err(corrupt(*namespace, key))?;
            verify(*namespace, key, &bytes)?;
            let dictionary = Dictionary::decode(&bytes).map_err(corrupt(*namespace, key))?;
            let mut dictionaries = self.dictionaries.write().expect("dictionaries lock");
            if dictionaries.len() >= DICTIONARIES_MAX {
                return Err(StoreError::Protocol {
                    what: format!("DICTIONARIES_MAX {DICTIONARIES_MAX} reached"),
                });
            }
            dictionaries.insert(dictionary.id(), Arc::new(dictionary));
        }
        Ok(())
    }

    pub fn decode(&self, source: &dyn FrameSource, namespace: Namespace, key: &Hash, frame: &[u8]) -> Result<Vec<u8>, StoreError> {
        let header = wire_header(namespace, key, frame)?;
        let dictionary = match &header.dictionary {
            Some(id) => {
                self.learn(source, &BTreeSet::from([*id]))?;
                Some(self.known(id).ok_or(StoreError::Corrupt { namespace, key: *key })?)
            }
            None => None,
        };
        let bytes = decode(frame, &header, dictionary.as_deref(), None, self.bytes_max, Canary::None).map_err(corrupt(namespace, key))?;
        verify(namespace, key, &bytes)?;
        Ok(bytes)
    }

    pub fn decode_many(
        &self,
        source: &dyn FrameSource,
        wants: &[(Namespace, Hash)],
        frames: Vec<Option<Vec<u8>>>,
    ) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        assert_eq!(wants.len(), frames.len(), "one frame per want");
        let mut ids = BTreeSet::new();
        for ((namespace, key), frame) in wants.iter().zip(&frames) {
            if let Some(frame) = frame
                && let Some(id) = wire_header(*namespace, key, frame)?.dictionary
            {
                ids.insert(id);
            }
        }
        self.learn(source, &ids)?;
        wants
            .iter()
            .zip(frames)
            .map(|((namespace, key), frame)| match frame {
                Some(frame) => self.decode(source, *namespace, key, &frame).map(Some),
                None => Ok(None),
            })
            .collect()
    }
}
