//! PDF downloads on the peer link and at the browser's local server.

use std::{convert::Infallible, fs};

use blake3::Hash;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response, StatusCode, body::Incoming, client::conn::http1, header, server,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use iroh::endpoint::Connection;
use tokio::io;

use crate::{
    adapters::{
        endpoint,
        pdf::{BASE, TARGET, hash, hash_header},
    },
    join::Joiner,
    protocol::pdf::Snapshot,
    tests::{
        fake_share::{admitted, fake_share},
        harness::{fixture_dir, join, local, send, share_files, share_proxy, try_joiner, within},
        upstream,
    },
};

async fn collect(response: Response<Incoming>) -> Response<Bytes> {
    let (parts, body) = response.into_parts();
    let bytes = within("PDF body", body.collect()).await.unwrap().to_bytes();
    Response::from_parts(parts, bytes)
}

/// Speak directly on an admitted peer stream to inspect the wire format.
async fn peer(joiner: &Joiner, path: &str, base: Option<Hash>) -> Response<Bytes> {
    let (send, recv) = joiner.connection().unwrap().open_bi().await.unwrap();
    let (mut client, driver) = http1::handshake(TokioIo::new(io::join(recv, send)))
        .await
        .unwrap();
    tokio::spawn(driver);
    let mut request = Request::get(path).header(header::HOST, "jamparty");
    if let Some(base) = base {
        request = request.header(BASE, hash_header(base));
    }
    let request = request.body(Full::<Bytes>::default()).unwrap();
    collect(
        within("peer PDF", client.send_request(request))
            .await
            .unwrap(),
    )
    .await
}

async fn browser(joiner: &Joiner, path: &str) -> Response<Bytes> {
    let request = local(joiner, "GET", path).body(Full::default()).unwrap();
    let response = collect(send(joiner.local_addr(), request).await).await;
    for name in [BASE, TARGET] {
        assert!(!response.headers().contains_key(name));
    }
    response
}

#[tokio::test(flavor = "multi_thread")]
async fn two_readers_update_from_the_same_base_and_only_the_peer_sees_the_patch() {
    let site = fixture_dir();
    let file = site.path().join("guide.PDF");
    let mut original = vec![0; 128 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut original);
    let base = Snapshot::new(Bytes::from(original));
    fs::write(&file, base.bytes()).unwrap();
    let share = share_files(&site).await;
    let alice = join(&share, "alice").await;
    let bob = join(&share, "bob").await;
    let first = peer(&alice, "/guide.PDF", None).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(hash(first.headers(), TARGET), Some(base.hash()));
    assert!(!first.headers().contains_key(BASE));
    assert_eq!(first.body(), base.bytes());
    assert_eq!(browser(&bob, "/guide.PDF").await.body(), base.bytes());

    let edited = Bytes::from([b"new page".as_slice(), base.bytes()].concat());
    fs::write(&file, &edited).unwrap();
    for reader in [&alice, &bob] {
        let update = peer(reader, "/guide.PDF", Some(base.hash())).await;
        assert_eq!(update.status(), StatusCode::IM_USED);
        assert_eq!(hash(update.headers(), BASE), Some(base.hash()));
        assert_eq!(hash(update.headers(), TARGET), Some(blake3::hash(&edited)));
        assert!(update.body().len() < 1024);
        assert_eq!(base.apply(update.body()).unwrap(), edited);
    }
    for _ in 0..2 {
        let pdf = browser(&bob, "/guide.PDF?refresh").await;
        assert_eq!(pdf.status(), StatusCode::OK);
        assert_eq!(pdf.headers()[header::CONTENT_TYPE], "application/pdf");
        assert_eq!(
            pdf.headers()[header::CONTENT_LENGTH],
            edited.len().to_string()
        );
        assert_eq!(pdf.body(), &edited);
    }

    // Neither another path nor a missing file can be served from a hit.
    fs::write(site.path().join("other.pdf"), &edited).unwrap();
    let other = peer(&alice, "/other.pdf", Some(base.hash())).await;
    assert_eq!(other.status(), StatusCode::OK);
    assert_eq!(other.body(), &edited);
    let unknown = peer(&alice, "/guide.PDF", Some(blake3::hash(b"lost"))).await;
    assert_eq!(unknown.status(), StatusCode::OK);
    assert_eq!(unknown.body(), &edited);
    fs::remove_file(file).unwrap();
    assert_eq!(
        browser(&bob, "/guide.PDF").await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pdf_head_and_ranges_keep_their_http_semantics() {
    let site = fixture_dir();
    let bytes = vec![42; 4096];
    fs::write(site.path().join("paper.pdf"), &bytes).unwrap();
    let share = share_files(&site).await;
    let reader = join(&share, "alice").await;
    assert_eq!(browser(&reader, "/paper.pdf").await.body(), &bytes);
    let head = local(&reader, "HEAD", "/paper.pdf")
        .body(Full::default())
        .unwrap();
    let head = collect(send(reader.local_addr(), head).await).await;
    assert_eq!(head.status(), StatusCode::OK);
    assert!(head.body().is_empty());
    assert_eq!(head.headers()[header::CONTENT_LENGTH], "4096");
    let unchanged = local(&reader, "GET", "/paper.pdf")
        .header(
            header::IF_MODIFIED_SINCE,
            &head.headers()[header::LAST_MODIFIED],
        )
        .body(Full::default())
        .unwrap();
    assert_eq!(
        send(reader.local_addr(), unchanged).await.status(),
        StatusCode::NOT_MODIFIED
    );
    let range = local(&reader, "GET", "/paper.pdf")
        .header(header::RANGE, "bytes=6-9")
        .body(Full::default())
        .unwrap();
    let range = collect(send(reader.local_addr(), range).await).await;
    assert_eq!(range.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(range.body().as_ref(), &[42; 4]);
    assert_eq!(range.headers()[header::CONTENT_RANGE], "bytes 6-9/4096");
}

#[tokio::test(flavor = "multi_thread")]
async fn proxied_pdfs_are_ordinary_http_responses() {
    let server = upstream::start().await;
    let share = share_proxy(server.addr).await;
    let reader = join(&share, "alice").await;
    let response = browser(&reader, "/report.pdf").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.body(), "upstream PDF");
}

/// One local fetch, with the exact peer requests it should take.
async fn exchange(
    reader: &Joiner,
    connection: &Connection,
    replies: impl IntoIterator<Item = (Option<Hash>, Response<Bytes>)>,
) -> Response<Bytes> {
    let serve = async {
        for (offered, reply) in replies {
            let (send, recv) = connection.accept_bi().await.unwrap();
            let service = service_fn(|request: Request<Incoming>| {
                assert_eq!(request.uri().path(), "/talk.pdf");
                assert_eq!(
                    request.headers().get(BASE),
                    offered.map(hash_header).as_ref()
                );
                let response = reply.clone().map(Full::new);
                async { Ok::<_, Infallible>(response) }
            });
            server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(io::join(recv, send)), service)
                .await
                .unwrap();
        }
    };
    within("the PDF exchange", async {
        tokio::join!(browser(reader, "/talk.pdf"), serve).0
    })
    .await
}

fn full(pdf: &Snapshot) -> Response<Bytes> {
    Response::builder()
        .header(header::CONTENT_TYPE, "application/pdf")
        .header(TARGET, hash_header(pdf.hash()))
        .body(pdf.bytes().clone())
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn either_hash_mismatch_or_a_broken_frame_fetches_a_verified_full_copy_once() {
    let share = fake_share(vec![admitted(&[])]).await;
    let reader = try_joiner(share.token, share.addrs).await.unwrap();
    let connection = share.first.await.unwrap();
    endpoint::admitted(&connection);
    let old = Snapshot::new(Bytes::from(vec![42; 4096]));
    let new = Snapshot::new(Bytes::from(vec![43; 4097]));
    let first = exchange(&reader, &connection, [(None, full(&old))]).await;
    assert_eq!(first.body(), old.bytes());

    let mut patch = full(&new);
    *patch.status_mut() = StatusCode::IM_USED;
    patch.headers_mut().insert(BASE, hash_header(old.hash()));
    *patch.body_mut() = old.patch_to(&new).unwrap();
    let mut broken = patch.clone();
    *broken.body_mut() = Bytes::from_static(b"broken");
    let mut invalid = vec![broken.clone()];
    for header in [BASE, TARGET] {
        let mut wrong = patch.clone();
        wrong
            .headers_mut()
            .insert(header, hash_header(blake3::hash(b"wrong")));
        invalid.push(wrong);
        let mut missing = patch.clone();
        missing.headers_mut().remove(header);
        invalid.push(missing);
        let mut malformed = patch.clone();
        malformed
            .headers_mut()
            .insert(header, header::HeaderValue::from_static("not-a-hash"));
        invalid.push(malformed);
        let mut duplicate = patch.clone();
        duplicate
            .headers_mut()
            .append(header, hash_header(old.hash()));
        invalid.push(duplicate);
    }

    let offered = Some(old.hash());
    for bad in invalid {
        // The file can change again before the unconditional retry.
        let response = exchange(&reader, &connection, [(offered, bad), (None, full(&old))]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.body(), old.bytes());
    }

    let mut corrupt = full(&new);
    *corrupt.body_mut() = Bytes::from_static(b"bad full copy");
    let mut missing_target = full(&new);
    missing_target.headers_mut().remove(TARGET);
    for bad in [corrupt, missing_target, patch.clone()] {
        let response = exchange(
            &reader,
            &connection,
            [(offered, broken.clone()), (None, bad)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }
    // Neither failed recovery poisoned the cache. A good delta advances it.
    let updated = exchange(&reader, &connection, [(offered, patch)]).await;
    assert_eq!(updated.body(), new.bytes());
    let next = exchange(&reader, &connection, [(Some(new.hash()), full(&old))]).await;
    assert_eq!(next.body(), old.bytes());
}
