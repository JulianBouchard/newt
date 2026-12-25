//! Loads the images an event names, when its turn starts.

use std::time::Duration;

use futures_util::future::join_all;
use newt_core::image::{Image, MAX_IMAGE_BYTES};
use newt_core::message::{Message, Part, Role};

use crate::sessions::PendingEvent;

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub(crate) struct Images {
    http: reqwest::Client,
}

impl Images {
    pub(crate) fn new() -> Self {
        Self {
            http: reqwest::Client::new(),
        }
    }

    /// An event as the model reads it: its images, then its text. For one
    /// that does not load, the model reads why.
    pub(crate) async fn message(&self, event: &PendingEvent) -> Message {
        let mut parts = join_all(event.images.iter().map(|url| self.part(url))).await;
        parts.push(Part::text(&event.text));
        Message {
            role: Role::User,
            parts,
        }
    }

    async fn part(&self, url: &str) -> Part {
        let mut loaded = self.load(url).await;
        if let Err(Failed::Unanswered(_)) = loaded {
            loaded = self.load(url).await;
        }
        match loaded {
            Ok(image) => Part::Image(image),
            Err(failed) => {
                tracing::warn!(%failed, "an event's image did not load");
                Part::text(format!("[an image that did not load: {failed}]"))
            }
        }
    }

    async fn load(&self, url: &str) -> Result<Image, Failed> {
        let request = self.http.get(url).timeout(TIMEOUT);
        let mut response = request.send().await.map_err(Failed::unanswered)?;
        if response.status().is_server_error() {
            return Err(Failed::Unanswered(response.status().to_string()));
        }
        if !response.status().is_success() {
            return Err(Failed::Refused(response.status()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(Failed::unanswered)? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX_IMAGE_BYTES {
                break;
            }
        }
        Ok(Image::new(&bytes)?)
    }
}

#[derive(Debug, thiserror::Error)]
enum Failed {
    /// Worth a second try.
    #[error("its server gave no answer ({0})")]
    Unanswered(String),
    #[error("its server answered {0}")]
    Refused(reqwest::StatusCode),
    #[error(transparent)]
    Unusable(#[from] newt_core::image::ImageError),
}

impl Failed {
    /// Without the URL, which may carry a signature.
    fn unanswered(error: reqwest::Error) -> Self {
        Self::Unanswered(error.without_url().to_string())
    }
}
