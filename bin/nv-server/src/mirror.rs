use nanoversion_core::{FramedConfig, FramedStore, Hash, MirrorConfig, Namespace, ObjectStore, RefStore, Repo, StoreError, mirror};
use nanoversion_stores::AnyStore;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub enum Layer {
    Framed(Box<FramedStore<AnyStore>>),
    Raw(Box<AnyStore>),
}

impl Layer {
    fn objects(&self) -> &dyn ObjectStore {
        match self {
            Layer::Framed(store) => store.as_ref(),
            Layer::Raw(store) => store.as_ref(),
        }
    }

    fn refs(&self) -> &AnyStore {
        match self {
            Layer::Framed(store) => &store.inner,
            Layer::Raw(store) => store.as_ref(),
        }
    }
}

impl ObjectStore for Layer {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.objects().put(namespace, key, bytes)
    }
    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        self.objects().put_many(objects)
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.objects().get(namespace, key)
    }
    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        self.objects().put_delta(namespace, key, bytes, base)
    }
    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.objects().get_frame(namespace, key)
    }
}

impl RefStore for Layer {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.refs().get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.refs().compare_and_swap(name, expected, new)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.refs().list_refs(prefix)
    }
}

fn open(flags: &BTreeMap<String, String>, url_flag: &str, format_flag: &str, framed: FramedConfig) -> Result<Layer, String> {
    let url = super::required(flags, url_flag)?;
    let store = nanoversion_stores::open(url, &super::credentials(), nanoversion_stores::Config::default())
        .map_err(|error| format!("open --{url_flag}: {error:?}"))?;
    match flags.get(format_flag).map(String::as_str) {
        None | Some("framed") => Ok(Layer::Framed(Box::new(
            FramedStore::open(store, framed).map_err(|error| format!("open framed --{url_flag}: {error:?}"))?,
        ))),
        Some("raw") => Ok(Layer::Raw(Box::new(store))),
        Some(other) => Err(format!("--{format_flag} {other:?} is not framed or raw")),
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let flags = super::parse_flags(args)?;
    let mut framed = FramedConfig::standard();
    framed.compress = super::switch(&flags, "compress", true)?;
    framed.chain_steps = super::number(&flags, "chain-steps", framed.chain_steps as u64)? as usize;
    framed.delta_depth_max = u8::try_from(super::number(&flags, "delta-depth-max", u64::from(framed.delta_depth_max))?)
        .map_err(|_| "--delta-depth-max is at most 255".to_string())?;
    if !framed.compress {
        framed.train_sample_bytes = 0;
    }
    if framed.chain_steps == 0 {
        return Err("--chain-steps must be at least 1".to_string());
    }
    let source = Repo::new(
        open(&flags, "from", "from-format", FramedConfig::standard())?,
        nanoversion_core::Config::standard(),
    );
    let destination = Repo::new(open(&flags, "to", "to-format", framed)?, nanoversion_core::Config::standard());
    let config = MirrorConfig {
        derive: super::switch(&flags, "derive", true)?,
        changesets_max: super::number(&flags, "changesets-max", MirrorConfig::standard().changesets_max)?,
        ..MirrorConfig::standard()
    };
    let every_seconds = super::number(&flags, "every", 0)?;
    loop {
        let started = Instant::now();
        let report = mirror(&source, &destination, &config).map_err(|refusal| format!("mirror: {refusal:?}"))?;
        let seconds = started.elapsed().as_secs_f64();
        eprintln!(
            "nv-server mirror: {} changesets, {} blobs ({} as deltas, {} raw bytes), {} of {} refs moved in {seconds:.2} s ({:.0} changesets/s)",
            report.changesets,
            report.blobs,
            report.blob_deltas,
            report.blob_bytes,
            report.refs_moved,
            report.refs,
            report.changesets as f64 / seconds.max(1e-9)
        );
        if every_seconds == 0 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(every_seconds).saturating_sub(started.elapsed()));
    }
}
