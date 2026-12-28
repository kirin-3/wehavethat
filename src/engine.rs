//! The model and the stored vectors together: give it functions, get vectors.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use crate::embed::Embedder;
use crate::parse::{Func, Hash};
use crate::store::{Store, Vector};

const MODEL_FILE: &str = "embeddinggemma-2-Q8_0.gguf";
const MODEL_URL: &str = "https://huggingface.co/ggml-org/embeddinggemma-2-GGUF/resolve/6ea3e3a309d12a4779cfda98b8c19800d2d5da71/embeddinggemma-2-Q8_0.gguf";
const MODEL_SHA256: &str = "2188ac1deca4b77dffefd603c2776a9d76d9d74ec01841392982ebb840b09135";

pub type Vectors = HashMap<Hash, Vector>;

pub struct Engine {
    model: Option<Embedder>,
    store: Store,
}

impl Engine {
    pub fn open() -> Result<Self> {
        let dir = data_dir()?;
        fs::create_dir_all(&dir)?;
        Ok(Self {
            model: None,
            store: Store::open(&dir.join("vectors.db"))?,
        })
    }

    pub fn load_model(&mut self) -> Result<()> {
        if self.model.is_none() {
            self.model = Some(Embedder::load(&model_path()?)?);
        }
        Ok(())
    }

    /// The vectors that are stored already.
    pub fn stored<'a>(&mut self, funcs: impl Iterator<Item = &'a Arc<Func>>) -> Result<Vectors> {
        let keys: Vec<_> = funcs.map(|f| f.key).collect();
        self.store.get(&keys)
    }

    /// Embeds the first few functions, stores their vectors and returns how many it did.
    pub fn embed_some(&mut self, funcs: &[Arc<Func>], vectors: &mut Vectors) -> Result<usize> {
        self.load_model()?;
        let texts: Vec<&str> = funcs.iter().map(|f| f.code.as_str()).collect();
        let done = self.model.as_mut().unwrap().embed_some(&texts)?;
        let done: Vec<_> = funcs
            .iter()
            .map(|f| f.key)
            .zip(done.into_iter().map(Vector::from))
            .collect();
        self.store.put(&done)?;
        let count = done.len();
        vectors.extend(done);
        Ok(count)
    }

    /// Makes sure that `vectors` has all of these functions. `progress` is told how many
    /// are done and how many there are to do.
    pub fn embed_all(
        &mut self,
        funcs: impl Iterator<Item = Arc<Func>>,
        vectors: &mut Vectors,
        mut progress: impl FnMut(usize, usize),
    ) -> Result<()> {
        let mut todo = missing(funcs, vectors);
        let found = self.stored(todo.iter())?;
        todo.retain(|f| !found.contains_key(&f.key));
        vectors.extend(found);
        let mut done = 0;
        while done < todo.len() {
            progress(done, todo.len());
            done += self.embed_some(&todo[done..], vectors)?;
        }
        if done > 0 {
            progress(done, done);
        }
        Ok(())
    }

    pub fn drop_unused(&self) -> Result<()> {
        self.store.drop_unused()
    }
}

/// The functions without a vector, each once. Similar lengths end up next to each other,
/// which the model is quicker with.
pub fn missing(funcs: impl Iterator<Item = Arc<Func>>, vectors: &Vectors) -> Vec<Arc<Func>> {
    let mut todo: Vec<_> = funcs.filter(|f| !vectors.contains_key(&f.key)).collect();
    todo.sort_by_key(|f| (f.code.len(), f.key));
    todo.dedup_by_key(|f| f.key);
    todo
}

/// Where the model and the vectors are kept.
pub fn data_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir).join("wehavethat"));
    }
    let home = std::env::home_dir().context("could not find your home folder")?;
    Ok(home.join(".local/share/wehavethat"))
}

pub fn model_path() -> Result<PathBuf> {
    Ok(data_dir()?.join(MODEL_FILE))
}

/// Downloads the model unless it is there already.
pub fn fetch_model() -> Result<()> {
    let path = model_path()?;
    if path.exists() {
        return Ok(());
    }
    fs::create_dir_all(data_dir()?)?;
    let part = path.with_extension("part");
    // Two downloads into the same file would ruin it.
    let guard = fs::File::create(path.with_extension("lock"))?;
    guard.lock()?;
    if path.exists() {
        return Ok(());
    }
    eprintln!("Downloading the model, EmbeddingGemma 2 (310 MB), once.");
    let status = Command::new("curl")
        .args(["-fL", "--retry", "3", "-C", "-", "--progress-bar", "-o"])
        .arg(&part)
        .arg(MODEL_URL)
        .status()
        .context("could not run curl")?;
    ensure!(
        status.success(),
        "the download failed; run this again to carry on with it"
    );
    if sha256(&part)? != MODEL_SHA256 {
        fs::remove_file(&part)?;
        bail!("the downloaded model is damaged; run this again to get a new copy");
    }
    fs::rename(&part, &path)?;
    Ok(())
}

fn sha256(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}
