//! Loads the images an event names, when its turn starts.

use std::time::{Duration, Instant};

use futures_util::future::join_all;
use newt_core::image::{Image, MAX_IMAGE_BYTES, MAX_TURN_IMAGE_BYTES, TURN_FULL, left_out};
use newt_core::message::{Message, Part, Role};

use super::public_net::{self, NotPublic};
use crate::sessions::PendingEvent;

const TIMEOUT: Duration = Duration::from_secs(15);

/// How long a turn's images may take to load altogether.
const TURN_TIMEOUT: Duration = Duration::from_mins(1);

/// Images loaded at the same time.
const AT_ONCE: usize = 8;

#[derive(Debug, Clone)]
pub(crate) struct Images {
    http: reqwest::Client,
    private: bool,
}

impl Images {
    /// With `private`, a URL may lead to an address inside newt's network.
    pub(crate) fn new(private: bool) -> Self {
        Self {
            http: if private {
                reqwest::Client::new()
            } else {
                public_net::client()
            },
            private,
        }
    }

    /// Events as the model reads them: each one's images, then its text
    /// unless that is blank. For
    /// an image that does not load, the model reads why.
    pub(crate) async fn messages(&self, events: &[PendingEvent]) -> Vec<Message> {
        let urls: Vec<&String> = events.iter().flat_map(|event| &event.images).collect();
        let started = Instant::now();
        let mut held = 0;
        let mut loaded = Vec::with_capacity(urls.len());
        for urls in urls.chunks(AT_ONCE) {
            let why = if held > MAX_TURN_IMAGE_BYTES {
                TURN_FULL
            } else if started.elapsed() > TURN_TIMEOUT {
                "the ones before it took too long to load"
            } else {
                let parts = join_all(urls.iter().map(|url| self.part(url))).await;
                held += parts.iter().map(image_bytes).sum::<usize>();
                loaded.extend(parts);
                continue;
            };
            loaded.extend(urls.iter().map(|_| Part::text(left_out(why))));
        }
        let mut loaded = loaded.into_iter();
        events
            .iter()
            .map(|event| Message {
                role: Role::User,
                parts: loaded
                    .by_ref()
                    .take(event.images.len())
                    .chain((!event.text.trim().is_empty()).then(|| Part::text(&event.text)))
                    .collect(),
            })
            .collect()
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
        let url: reqwest::Url = url.parse().map_err(|_| Failed::NoUrl)?;
        if !self.private && !public_net::names_public(&url) {
            return Err(NotPublic.into());
        }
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

fn image_bytes(part: &Part) -> usize {
    match part {
        Part::Image(image) => image.base64().len(),
        _ => 0,
    }
}

#[derive(Debug, thiserror::Error)]
enum Failed {
    /// Worth a second try.
    #[error("its server gave no answer ({0})")]
    Unanswered(String),
    #[error("its URL is not valid")]
    NoUrl,
    #[error(transparent)]
    NotPublic(#[from] NotPublic),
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
