use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use flate2::read::GzDecoder;
use hf_tokenizers::Tokenizer;
use reqwest::Method;
use tokio::sync::OnceCell;

use crate::{AppState, catalog, storage};

#[derive(Clone, Copy)]
pub(super) enum Model {
    Claude,
    Llama3,
    CommandR,
    CommandA,
    Qwen2,
    Nemo,
    Deepseek,
}

impl Model {
    const ALL: [Self; 7] = [
        Self::Claude,
        Self::Llama3,
        Self::CommandR,
        Self::CommandA,
        Self::Qwen2,
        Self::Nemo,
        Self::Deepseek,
    ];

    pub(super) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|model| model.name() == name)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Llama3 => "llama3",
            Self::CommandR => "command-r",
            Self::CommandA => "command-a",
            Self::Qwen2 => "qwen2",
            Self::Nemo => "nemo",
            Self::Deepseek => "deepseek",
        }
    }
}

#[derive(Default)]
pub(super) struct Models([OnceCell<Arc<Tokenizer>>; Model::ALL.len()]);

impl Models {
    pub(super) async fn load(&self, app: &AppState, model: Model) -> Option<&Tokenizer> {
        self.0[model as usize]
            .get_or_try_init(|| async {
                if matches!(model, Model::Claude | Model::Llama3) {
                    return bundled(app, model);
                }
                match cached_path(app, model).await {
                    Ok(path) => from_file(path),
                    Err(error) => {
                        eprintln!(
                            "Could not load {} tokenizer, using llama3: {error}",
                            model.name()
                        );
                        self.0[Model::Llama3 as usize]
                            .get_or_try_init(|| async { bundled(app, Model::Llama3) })
                            .await
                            .cloned()
                    }
                }
            })
            .await
            .inspect_err(|error| eprintln!("Failed to load {} tokenizer: {error}", model.name()))
            .ok()
            .map(Arc::as_ref)
    }
}

fn bundled(app: &AppState, model: Model) -> io::Result<Arc<Tokenizer>> {
    from_file(
        app.root
            .join("src/tokenizers")
            .join(format!("{}.json", model.name())),
    )
}

fn from_file(path: PathBuf) -> io::Result<Arc<Tokenizer>> {
    tokio::task::block_in_place(|| {
        Tokenizer::from_file(path)
            .map(Arc::new)
            .map_err(io::Error::other)
    })
}

async fn cached_path(app: &AppState, model: Model) -> io::Result<PathBuf> {
    let dir = app.data_root.join("_cache");
    let name = model.name();
    let path = dir.join(format!("{name}.json"));
    if tokio::fs::try_exists(&path).await? {
        return Ok(path);
    }
    let compressed = dir.join(format!("{name}.json.gz"));
    if tokio::fs::try_exists(&compressed).await? {
        tokio::task::block_in_place(|| {
            inflate_to(&path, std::fs::File::open(&compressed)?)?;
            std::fs::remove_file(&compressed)
        })?;
        return Ok(path);
    }
    if !catalog::config_bool(&app.config, "enableDownloadableTokenizers", true) {
        return Err(io::Error::other(
            "Downloading tokenizers is disabled, the model is not cached",
        ));
    }
    let url =
        format!("https://github.com/SillyTavern/SillyTavern-Tokenizers/raw/main/{name}.json.gz");
    let reply = app
        .model_http
        .fetch(Method::GET, &url, Default::default(), None)
        .await
        .map_err(io::Error::other)?
        .error_for_status()
        .map_err(io::Error::other)?;
    let bytes = reply.bytes().await.map_err(io::Error::other)?;
    tokio::task::block_in_place(|| inflate_to(&path, bytes.as_ref()))?;
    Ok(path)
}

fn inflate_to(path: &Path, source: impl io::Read) -> io::Result<()> {
    storage::atomic_write(path, |writer| {
        io::copy(&mut GzDecoder::new(source), writer)?;
        Ok(())
    })
}
