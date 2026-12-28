//! Held, verified cache for the local speech model.

use std::io::{self, ErrorKind};

use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use gobby_core::files_home::held_folder::HeldFolder;

use crate::stt::artifact::{
    PinnedArtifact, open_cache_child, open_model_cache, open_owned_cache_artifact,
};
use crate::stt::artifact_client::ArtifactClients;
use crate::stt::artifact_resolver::{body_chunks, resolve_sized_artifact, verify_sized_artifact};

use super::LocalSpeechPaths;

impl LocalSpeechPaths {
    pub(super) async fn prepare_model(&self, download: bool) -> io::Result<bool> {
        let path = self.model_dir.clone();
        let folders = tokio::task::spawn_blocking(move || {
            let root = open_model_cache(&path, "tts", download)?;
            let tokenizer = match open_cache_child(
                &root,
                "speech_tokenizer",
                HeldFolder::private_folder,
                download,
            ) {
                Ok(folder) => Some(folder),
                Err(error) if !download && error.kind() == ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            Ok::<_, io::Error>((root, tokenizer))
        })
        .await?;
        let (root, tokenizer) = match folders {
            Ok(folders) => folders,
            Err(error) if !download && error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };

        let mut missing = Vec::new();
        for (pin, size) in self.pins {
            let (folder, leaf) = match pin.filename.strip_prefix("speech_tokenizer/") {
                Some(leaf) => (tokenizer.as_ref(), leaf),
                None => (Some(&root), pin.filename),
            };
            let Some(folder) = folder else {
                missing.push(None);
                continue;
            };
            match open_owned_cache_artifact(folder, leaf) {
                Ok(file) => drop(verify_sized_artifact(file, pin, *size).await?),
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    missing.push(Some((folder, leaf, pin, *size)));
                }
                Err(error) => return Err(error),
            }
        }
        if missing.is_empty() {
            return Ok(true);
        }
        if !download {
            return Ok(false);
        }

        let clients = ArtifactClients::new()?;
        for entry in missing {
            let (folder, leaf, pin, size) = entry.ok_or(ErrorKind::NotFound)?;
            resolve_sized_artifact(folder, leaf, pin, size, async || {
                self.model_body(&clients, pin).await
            })
            .await?;
        }
        Ok(true)
    }

    async fn model_body(
        &self,
        clients: &ArtifactClients,
        pin: &PinnedArtifact,
    ) -> io::Result<BoxStream<'static, io::Result<Bytes>>> {
        #[cfg(all(test, unix))]
        if let Some(source) = &self.test_download {
            return source.body(clients, pin).await;
        }
        Ok(body_chunks(clients.fetch_speech(pin).await?).boxed())
    }
}
