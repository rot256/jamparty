//! Whole static PDFs on the peer HTTP link. A GET can name a base. A
//! 200 carries the full PDF and its target hash. A 226 carries a patch
//! and both hashes. Only the reconstructed 200 reaches the browser.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
};

use blake3::Hash;
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::{
    Method, Request, Response, StatusCode,
    header::{self, HeaderMap, HeaderValue},
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task,
};

use crate::{
    adapters::http::{AppBody, full_body},
    core::request::is_pdf_path,
    protocol::pdf::{MAX_BYTES, Snapshot},
};

pub(crate) const BASE: &str = "jamparty-pdf-base";
pub(crate) const TARGET: &str = "jamparty-pdf-target";
const MAX_SNAPSHOTS: usize = 8;
const MAX_TRANSFERS: usize = 4;

pub(crate) fn is_get<B>(request: &Request<B>) -> bool {
    request.method() == Method::GET
        && is_pdf_path(request.uri().path())
        && !request.headers().contains_key(header::RANGE)
        && !request.headers().contains_key(header::UPGRADE)
        && !request.headers().contains_key(header::TRANSFER_ENCODING)
        && request
            .headers()
            .get(header::CONTENT_LENGTH)
            .is_none_or(|v| v == "0")
}

fn length(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

pub(crate) fn is_pdf_body<B>(response: &Response<B>) -> bool {
    let headers = response.headers();
    matches!(response.status(), StatusCode::OK | StatusCode::IM_USED)
        && headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/pdf")
        && !headers.contains_key(header::CONTENT_RANGE)
        && !headers.contains_key(header::CONTENT_ENCODING)
        && length(headers).is_some_and(|size| size <= MAX_BYTES)
}

pub(crate) fn hash_header(hash: Hash) -> HeaderValue {
    HeaderValue::from_bytes(hash.to_hex().as_bytes()).expect("hex is a valid HTTP header")
}

pub(crate) fn hash(headers: &HeaderMap, name: &str) -> Option<Hash> {
    let mut values = headers.get_all(name).iter();
    let digest = Hash::from_hex(values.next()?.as_bytes()).ok()?;
    values.next().is_none().then_some(digest)
}

/// Per share or joiner. Several readers can still be on the previous
/// revision after another reader has already downloaded its successor.
pub(crate) struct Cache {
    recent: Mutex<VecDeque<(String, Snapshot)>>,
    slots: Arc<Semaphore>,
}

impl Cache {
    pub(crate) fn new() -> Self {
        Self {
            recent: Mutex::default(),
            slots: Arc::new(Semaphore::new(MAX_TRANSFERS)),
        }
    }

    pub(crate) fn find(&self, path: &str, hash: Option<Hash>) -> Option<Snapshot> {
        self.recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(key, pdf)| key == path && hash.is_none_or(|h| h == pdf.hash()))
            .map(|(_, pdf)| pdf.clone())
    }

    fn remember(&self, path: &str, pdf: Snapshot) {
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        recent.retain(|(key, old)| key != path || old.hash() != pdf.hash());
        recent.push_front((path.to_owned(), pdf));
        let mut bytes = 0;
        let keep = recent
            .iter()
            .take(MAX_SNAPSHOTS)
            .take_while(|(_, pdf)| {
                bytes += pdf.bytes().len();
                bytes <= MAX_BYTES
            })
            .count();
        recent.truncate(keep);
    }

    /// Read the authorized file response exactly once. A hit can supply
    /// the prefix, never the file being served.
    pub(crate) async fn send(
        &self,
        path: &str,
        requested: Option<Hash>,
        response: Response<AppBody>,
    ) -> Option<Response<AppBody>> {
        let slot = Arc::clone(&self.slots).acquire_owned().await.ok()?;
        let (mut parts, body) = response.into_parts();
        let bytes = read(body, length(&parts.headers)?).await?;
        let base = requested.and_then(|h| self.find(path, Some(h)));
        let (target, patch, slot) = task::spawn_blocking(move || {
            let target = Snapshot::new(bytes);
            let patch = base.and_then(|base| Some((base.hash(), base.patch_to(&target)?)));
            (target, patch, slot)
        })
        .await
        .ok()?;
        parts.headers.insert(TARGET, hash_header(target.hash()));
        let body = if let Some((hash, patch)) = patch {
            tracing::debug!(
                target_bytes = target.bytes().len(),
                patch_bytes = patch.len(),
                "sending PDF delta"
            );
            parts.status = StatusCode::IM_USED;
            parts.headers.insert(BASE, hash_header(hash));
            parts
                .headers
                .insert(header::CONTENT_LENGTH, patch.len().into());
            patch
        } else {
            target.bytes().clone()
        };
        self.remember(path, target);
        Some(Response::from_parts(parts, held_body(body, slot)))
    }

    /// Nothing enters the cache or the browser until both checks pass.
    pub(crate) async fn receive(
        &self,
        path: &str,
        offered: Option<Hash>,
        response: Response<AppBody>,
    ) -> Option<Response<AppBody>> {
        if !is_pdf_body(&response) {
            // Redirects, errors, conditional responses and files over the
            // viewer limit pass through. Never pass through a malformed patch.
            let headers = response.headers();
            let oversized = response.status() == StatusCode::OK
                && length(headers).is_some_and(|size| size > MAX_BYTES);
            let ordinary = (!response.status().is_success() || oversized)
                && !headers.contains_key(BASE)
                && !headers.contains_key(TARGET);
            return ordinary.then_some(response);
        }
        let (mut parts, body) = response.into_parts();
        let expected = hash(&parts.headers, TARGET)?;
        let slot = Arc::clone(&self.slots).acquire_owned().await.ok()?;
        let base = match parts.status {
            StatusCode::IM_USED => {
                let base = hash(&parts.headers, BASE)?;
                if base != offered? {
                    return None;
                }
                Some(self.find(path, Some(base))?)
            }
            StatusCode::OK if !parts.headers.contains_key(BASE) => None,
            _ => return None,
        };
        let bytes = read(body, length(&parts.headers)?).await?;
        let (target, slot) = task::spawn_blocking(move || {
            let bytes = match base {
                Some(base) => base.apply(&bytes)?,
                None => bytes,
            };
            let target = Snapshot::new(bytes);
            (target.hash() == expected).then_some((target, slot))
        })
        .await
        .ok()??;
        parts.status = StatusCode::OK;
        parts.headers.remove(BASE);
        parts.headers.remove(TARGET);
        parts
            .headers
            .insert(header::CONTENT_LENGTH, target.bytes().len().into());
        let body = held_body(target.bytes().clone(), slot);
        self.remember(path, target);
        Some(Response::from_parts(parts, body))
    }
}

async fn read(mut body: AppBody, length: usize) -> Option<Bytes> {
    if length > MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(length);
    while let Some(frame) = body.frame().await {
        let data = frame.ok()?.into_data().ok()?;
        if data.len() > length - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&data);
    }
    (bytes.len() == length).then(|| Bytes::from(bytes))
}

/// Slow readers still count towards the bound on buffered transfers.
/// The cache retains the underlying bytes without holding a permit.
fn held_body(bytes: Bytes, slot: OwnedSemaphorePermit) -> AppBody {
    struct Held {
        bytes: Bytes,
        _slot: OwnedSemaphorePermit,
    }
    impl AsRef<[u8]> for Held {
        fn as_ref(&self) -> &[u8] {
            &self.bytes
        }
    }
    full_body(Bytes::from_owner(Held { bytes, _slot: slot }))
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use hyper::{Response, StatusCode, header};

    use crate::{
        adapters::{
            http::full_body,
            pdf::{Cache, MAX_SNAPSHOTS, MAX_TRANSFERS, read},
        },
        protocol::pdf::{MAX_BYTES, Snapshot},
    };

    #[test]
    fn history_is_bounded_by_count_and_bytes_and_reuses_identical_revisions() {
        let cache = Cache::new();
        let small = Snapshot::new(Bytes::from_static(b"content"));
        for i in 0..=MAX_SNAPSHOTS {
            let path = format!("/{i}.pdf");
            cache.remember(&path, small.clone());
            cache.remember(&path, small.clone());
        }
        assert!(cache.find("/0.pdf", None).is_none());
        assert!(cache.find("/1.pdf", None).is_some());

        let large = Snapshot::new(Bytes::from(vec![0; MAX_BYTES / MAX_SNAPSHOTS + 1]));
        for i in 0..MAX_SNAPSHOTS {
            cache.remember(&format!("/{i}.pdf"), large.clone());
        }
        assert!(cache.find("/0.pdf", None).is_none());
        assert!(cache.find("/1.pdf", Some(large.hash())).is_some());
    }

    #[tokio::test]
    async fn whole_bodies_have_an_exact_limit_and_slow_readers_keep_their_slot() {
        let body = || full_body(Bytes::from_static(b"pdf"));
        for length in [2, 4, MAX_BYTES + 1] {
            assert!(read(body(), length).await.is_none());
        }
        let cache = Cache::new();
        let response = Response::builder()
            .header(header::CONTENT_LENGTH, 3)
            .body(body())
            .unwrap();
        let response = cache.send("/a.pdf", None, response).await.unwrap();
        assert_eq!(cache.slots.available_permits(), MAX_TRANSFERS - 1);
        drop(response);
        assert_eq!(cache.slots.available_permits(), MAX_TRANSFERS);
        assert!(cache.find("/a.pdf", None).is_some());
    }

    #[tokio::test]
    async fn only_ordinary_large_downloads_can_bypass_the_viewer_limit() {
        let cache = Cache::new();
        for status in [StatusCode::OK, StatusCode::IM_USED] {
            let response = Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, "application/pdf")
                .header(header::CONTENT_LENGTH, MAX_BYTES + 1)
                .body(full_body(Bytes::new()))
                .unwrap();
            let received = cache.receive("/a.pdf", None, response).await;
            assert_eq!(received.is_some(), status == StatusCode::OK);
        }
    }
}
