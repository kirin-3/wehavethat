//! Turns text into vectors with EmbeddingGemma 2, on this machine.

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};
use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::context::params::{LlamaContextParams, LlamaPoolingType};
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::token::LlamaToken;

pub const DIMS: usize = 256;

/// The model reads at most this many tokens of a function. That is enough to find the ones
/// worth a closer look, which then compares them in full.
const MAX_TOKENS: usize = 256;
/// Tokens and functions per run of the model.
const BATCH_TOKENS: usize = 1024;
const BATCH_SEQS: usize = 16;

pub struct Embedder {
    // Dropped before the model it borrows from.
    ctx: LlamaContext<'static>,
    model: &'static LlamaModel,
}

impl Embedder {
    pub fn load(path: &Path) -> Result<Self> {
        // Real cores do the work; a second thread on the same core only gets in the way.
        let threads = physical_cores();
        // It can only be started once, also when loading the model fails after it.
        static BACKEND: OnceLock<Option<LlamaBackend>> = OnceLock::new();
        let backend =
            BACKEND.get_or_init(|| LlamaBackend::builder().with_void_logging(true).init().ok());
        let backend = backend.as_ref().context("could not start llama.cpp")?;
        let gpu = if cfg!(feature = "vulkan") { 999 } else { 0 };
        let model = LlamaModel::load_from_file(
            backend,
            path,
            &LlamaModelParams::default().with_n_gpu_layers(gpu),
        )
        .with_context(|| format!("could not load the model at {}", path.display()))?;
        // Lives as long as the process, which loads one model once.
        let model: &'static LlamaModel = Box::leak(Box::new(model));
        let params = LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(BATCH_TOKENS as u32))
            .with_n_batch(BATCH_TOKENS as u32)
            .with_n_ubatch(BATCH_TOKENS as u32)
            .with_n_seq_max(BATCH_SEQS as u32)
            .with_kv_unified(true)
            .with_n_threads(threads as i32)
            .with_n_threads_batch(threads as i32)
            .with_pooling_type(LlamaPoolingType::Mean)
            .with_embeddings(true);
        let ctx = model.new_context(backend, params)?;
        Ok(Self { ctx, model })
    }

    /// Embeds as many of the texts as fit in one run of the model, at least one.
    pub fn embed_some(&mut self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let mut seqs: Vec<Vec<LlamaToken>> = vec![];
        let mut total = 0;
        for text in texts.iter().take(BATCH_SEQS) {
            // Far more bytes than MAX_TOKENS can take, so a huge function isn't read in full.
            let mut cut = text.len().min(MAX_TOKENS * 16);
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            let mut tokens = self
                .model
                .vocab()
                .tokenize(&text.as_bytes()[..cut], true, false);
            if tokens.len() > MAX_TOKENS {
                let last = *tokens.last().unwrap();
                tokens.truncate(MAX_TOKENS - 1);
                tokens.push(last);
            }
            if total + tokens.len() > BATCH_TOKENS {
                break;
            }
            total += tokens.len();
            seqs.push(tokens);
        }
        let mut batch = LlamaBatch::new(BATCH_TOKENS, BATCH_SEQS as i32);
        for (i, tokens) in seqs.iter().enumerate() {
            for (pos, token) in tokens.iter().enumerate() {
                batch.add(*token, pos as i32, &[i as i32], true)?;
            }
        }
        self.ctx.clear_kv_cache();
        self.ctx.encode(&mut batch)?;
        (0..seqs.len())
            .map(|i| shorten(self.ctx.embeddings_seq_ith(i as i32)?))
            .collect()
    }
}

/// Keeps the first dimensions, which this model is trained for, and scales to length 1.
fn shorten(full: &[f32]) -> Result<Vec<f32>> {
    ensure!(
        full.len() >= DIMS,
        "the model gives only {} dimensions",
        full.len()
    );
    let head = &full[..DIMS];
    let len = head.iter().map(|x| x * x).sum::<f32>().sqrt();
    ensure!(
        len.is_finite() && len > 0.0,
        "the model gave an unusable vector"
    );
    Ok(head.iter().map(|x| x / len).collect())
}

fn physical_cores() -> usize {
    let logical = std::thread::available_parallelism().map_or(1, |n| n.get());
    let siblings = "/sys/devices/system/cpu/cpu0/topology/thread_siblings_list";
    let per_core = std::fs::read_to_string(siblings).map_or(1, |s| {
        // "0,8" or "0-1"
        s.trim().split([',', '-']).count().max(1)
    });
    (logical / per_core).max(1)
}
