//! Turns text into vectors, so search can find the same meaning in other words.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use tokenizers::{EncodeOptions, Tokenizer};
use tract_onnx::prelude::*;

use super::hybrid_search::{DIMENSIONS, Embedding};
use crate::models::{ModelStore, SEARCH};

#[derive(Debug, thiserror::Error)]
pub enum EmbedError {
    #[error("the search model could not be used: {0}")]
    Model(String),
    #[error("the search model stopped unexpectedly")]
    TaskFailed,
}

/// The model was trained with these labels and is much less accurate without them.
#[derive(Debug, Clone, Copy)]
pub enum TextKind {
    Query,
    Passage,
}

/// The model reads no further than this.
const MAX_TOKENS: usize = 512;

/// Loads the model when it is first needed and keeps it.
pub struct Embedder {
    store: ModelStore,
    loaded: Arc<Mutex<Option<Loaded>>>,
}

struct Loaded {
    tokenizer: Tokenizer,
    model: Arc<TypedRunnableModel>,
}

impl Embedder {
    pub fn new(store: ModelStore) -> Self {
        Self {
            store,
            loaded: Arc::default(),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.store.files(&SEARCH).is_some()
    }

    /// `None` until the user has downloaded the model.
    pub async fn embed(
        &self,
        kind: TextKind,
        text: &str,
    ) -> Result<Option<Box<Embedding>>, EmbedError> {
        let Some(files) = self.store.files(&SEARCH) else {
            return Ok(None);
        };
        let label = match kind {
            TextKind::Query => "query",
            TextKind::Passage => "passage",
        };
        let text = format!("{label}: {text}");
        let loaded = Arc::clone(&self.loaded);
        tokio::task::spawn_blocking(move || {
            let mut loaded = loaded.lock().unwrap_or_else(PoisonError::into_inner);
            let model = match loaded.take() {
                Some(model) => model,
                None => Loaded::open(&files)?,
            };
            loaded.insert(model).embed(&text)
        })
        .await
        .map_err(|_| EmbedError::TaskFailed)?
        .map(Some)
        .map_err(|error| EmbedError::Model(error.to_string()))
    }
}

type AnyError = Box<dyn std::error::Error + Send + Sync>;

impl Loaded {
    fn open(files: &[PathBuf]) -> Result<Self, AnyError> {
        let [model, tokenizer] = files else {
            return Err("a file is missing".into());
        };
        Ok(Self {
            tokenizer: tokenizers::from_file(tokenizer)?,
            model: open_model(model)?,
        })
    }

    fn embed(&self, text: &str) -> Result<Box<Embedding>, AnyError> {
        let encodings = self
            .tokenizer
            .encode(text, &EncodeOptions::default())
            .wait()?;
        let ids = encodings.first().ok_or("no tokens")?.ids();
        let mut ids: Vec<i64> = ids.iter().map(|&id| i64::from(id)).collect();
        if let Some(&end) = ids.last().filter(|_| ids.len() > MAX_TOKENS) {
            ids.truncate(MAX_TOKENS - 1);
            ids.push(end);
        }
        let shape = [1, ids.len()];
        let count = ids.len();
        let output = self.model.run(tvec!(
            Tensor::from_shape(&shape, &ids)?.into(),
            Tensor::from_shape(&shape, &vec![1_i64; count])?.into(),
            Tensor::from_shape(&shape, &vec![0_i64; count])?.into(),
        ))?;
        let output = output.first().ok_or("no output")?;
        let tokens = output.to_plain_array_view::<f32>()?;
        let tokens = tokens.as_slice().ok_or("unexpected output")?;

        // The average of all tokens, scaled to length 1.
        let mut vector = Box::new([0.0; DIMENSIONS]);
        for token in tokens.as_chunks::<DIMENSIONS>().0 {
            for (sum, value) in vector.iter_mut().zip(token) {
                *sum += value;
            }
        }
        let length = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
        if !(length.is_normal()) {
            return Err("the result is not a usable vector".into());
        }
        vector.iter_mut().for_each(|v| *v /= length);
        Ok(vector)
    }
}

fn open_model(path: &Path) -> Result<Arc<TypedRunnableModel>, AnyError> {
    Ok(tract_onnx::onnx()
        .model_for_path(path)?
        .into_optimized()?
        .into_runnable()?)
}
