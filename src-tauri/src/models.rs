//! The speech and search models: where they come from, and whether they are on this computer.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("there is no model with this name")]
    Unknown,
    #[error("the download was stopped")]
    Cancelled,
    #[error("could not download the model: {0}")]
    Network(#[from] reqwest::Error),
    #[error("the downloaded file is not the expected one, so it was deleted")]
    Mismatch,
    #[error("could not save the model: {0}")]
    Io(#[from] std::io::Error),
}

pub struct ModelFile {
    name: &'static str,
    url: &'static str,
    sha256: &'static str,
    bytes: u64,
}

pub struct Model {
    pub id: &'static str,
    pub name: &'static str,
    pub files: &'static [ModelFile],
}

/// Pinned to one revision, so a file cannot change under its checksum.
macro_rules! whisper {
    ($file:literal) => {
        concat!(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/",
            $file
        )
    };
}
macro_rules! e5 {
    ($file:literal) => {
        concat!(
            "https://huggingface.co/Xenova/multilingual-e5-small/resolve/761b726dd34fb83930e26aab4e9ac3899aa1fa78/",
            $file
        )
    };
}

pub const SPEECH_LARGE: Model = Model {
    id: "speech-large",
    name: "Whisper large-v3-turbo",
    files: &[ModelFile {
        name: "ggml-large-v3-turbo-q5_0.bin",
        url: whisper!("ggml-large-v3-turbo-q5_0.bin"),
        sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        bytes: 574_041_195,
    }],
};
pub const SPEECH_SMALL: Model = Model {
    id: "speech-small",
    name: "Whisper small",
    files: &[ModelFile {
        name: "ggml-small-q5_1.bin",
        url: whisper!("ggml-small-q5_1.bin"),
        sha256: "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
        bytes: 190_085_487,
    }],
};
/// Changing this model means rebuilding `fact_vec`.
pub const SEARCH: Model = Model {
    id: "search",
    name: "multilingual-e5-small",
    files: &[
        ModelFile {
            name: "e5-small-model.onnx",
            url: e5!("onnx/model_quantized.onnx"),
            sha256: "f80102d3f2a1229f387d3c81909990d8945513e347b0eab049f7de3c6f98c193",
            bytes: 118_308_185,
        },
        ModelFile {
            name: "e5-small-tokenizer.json",
            url: e5!("tokenizer.json"),
            sha256: "0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39",
            bytes: 17_082_730,
        },
    ],
};
pub const MODELS: [&Model; 3] = [&SPEECH_LARGE, &SPEECH_SMALL, &SEARCH];

pub fn model(id: &str) -> Result<&'static Model, ModelError> {
    MODELS
        .into_iter()
        .find(|model| model.id == id)
        .ok_or(ModelError::Unknown)
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub bytes: u64,
    pub ready: bool,
}

#[derive(Debug, Clone)]
pub struct ModelStore {
    dir: PathBuf,
}

impl ModelStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("models"),
        }
    }

    pub fn list(&self) -> Vec<ModelInfo> {
        MODELS
            .iter()
            .map(|model| ModelInfo {
                id: model.id,
                name: model.name,
                bytes: model.files.iter().map(|file| file.bytes).sum(),
                ready: self.files(model).is_some(),
            })
            .collect()
    }

    /// Where the model's files are, in order, or `None` until all are downloaded.
    pub fn files(&self, model: &Model) -> Option<Vec<PathBuf>> {
        model
            .files
            .iter()
            .map(|file| {
                let path = self.dir.join(file.name);
                // Only verified files get this name. The size catches one damaged since.
                let whole = path.metadata().is_ok_and(|meta| meta.len() == file.bytes);
                whole.then_some(path)
            })
            .collect()
    }

    /// Downloads what is missing. `progress` receives the bytes that are done so far.
    // shortcut: a stopped download starts over. Resume with a Range header if people on
    // slow connections cannot finish the large model.
    pub async fn download(
        &self,
        model: &Model,
        cancel: &CancellationToken,
        progress: impl Fn(u64),
    ) -> Result<(), ModelError> {
        tokio::fs::create_dir_all(&self.dir).await?;
        let mut done = 0;
        for file in model.files {
            let path = self.dir.join(file.name);
            if path.metadata().is_ok_and(|meta| meta.len() == file.bytes) {
                done += file.bytes;
                continue;
            }
            let partial = path.with_extension("part");
            let result = tokio::select! {
                result = fetch(file, &partial, |bytes| progress(done + bytes)) => result,
                () = cancel.cancelled() => Err(ModelError::Cancelled),
            };
            if let Err(error) = result {
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(error);
            }
            tokio::fs::rename(&partial, &path).await?;
            done += file.bytes;
        }
        Ok(())
    }
}

async fn fetch(file: &ModelFile, to: &Path, progress: impl Fn(u64)) -> Result<(), ModelError> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(30))
        .build()?;
    let mut response = client.get(file.url).send().await?.error_for_status()?;
    let mut output = tokio::fs::File::create(to).await?;
    let mut hash = Sha256::new();
    let mut done = 0;
    while let Some(chunk) = response.chunk().await? {
        done += chunk.len() as u64;
        // Stops a wrong or endless reply before it fills the disk.
        if done > file.bytes {
            return Err(ModelError::Mismatch);
        }
        hash.update(&chunk);
        output.write_all(&chunk).await?;
        progress(done);
    }
    output.sync_all().await?;
    let found: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if found == file.sha256 {
        Ok(())
    } else {
        Err(ModelError::Mismatch)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    /// A server on this computer that gives every request the same body.
    fn serve(body: &'static [u8]) -> &'static str {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/model", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 2048]);
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        url.leak()
    }

    const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    fn model_of(url: &'static str, sha256: &'static str, bytes: u64) -> Model {
        let name = "test.bin";
        let file = ModelFile {
            name,
            url,
            sha256,
            bytes,
        };
        Model {
            id: "test",
            name: "Test",
            files: vec![file].leak(),
        }
    }

    async fn download(
        model: &Model,
        cancel: &CancellationToken,
    ) -> (Result<(), ModelError>, usize, u64) {
        let dir = tempfile::tempdir().unwrap();
        let store = ModelStore::new(dir.path());
        let last = AtomicU64::new(0);
        let result = store
            .download(model, cancel, |done| last.store(done, Ordering::Relaxed))
            .await;
        assert_eq!(store.files(model).is_some(), result.is_ok());
        let kept = std::fs::read_dir(dir.path().join("models"))
            .unwrap()
            .count();
        (result, kept, last.into_inner())
    }

    #[tokio::test]
    async fn keeps_only_the_exact_file_that_was_pinned() {
        let cancel = CancellationToken::new();
        let url = serve(b"hello");
        let (result, kept, last) = download(&model_of(url, HELLO, 5), &cancel).await;
        assert!(result.is_ok());
        assert_eq!((kept, last), (1, 5));

        for wrong in [
            model_of(serve(b"jello"), HELLO, 5),
            model_of(serve(b"hello and much more"), HELLO, 5),
        ] {
            let (result, kept, _) = download(&wrong, &cancel).await;
            assert!(matches!(result, Err(ModelError::Mismatch)));
            assert_eq!(kept, 0);
        }
    }

    #[tokio::test]
    async fn a_stopped_download_leaves_nothing_behind() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        // Nothing answers here, so only the cancellation can end the download.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", silent.local_addr().unwrap()).leak();
        let (result, kept, _) = download(&model_of(url, HELLO, 5), &cancel).await;
        assert!(matches!(result, Err(ModelError::Cancelled)));
        assert_eq!(kept, 0);
    }

    #[test]
    fn every_model_is_pinned_to_a_checksum_over_https() {
        for file in MODELS.iter().flat_map(|model| model.files) {
            assert!(file.url.starts_with("https://huggingface.co/"));
            assert_eq!(file.sha256.len(), 64);
        }
    }
}
