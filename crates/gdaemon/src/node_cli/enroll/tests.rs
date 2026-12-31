use super::{api_key_format, verified_body};
use serde_json::json;
use uuid::Uuid;

#[test]
fn enroll_refuses_unverified_reply() {
    let key_id = Uuid::new_v4();
    let machine = Uuid::new_v4();
    let key = api_key_format::generate();
    let body = json!({
        "key_id": key_id, "user_id": Uuid::new_v4(), "machine_id": machine,
        "key": key, "hint": api_key_format::hint(&key),
    });
    assert!(verified_body(&body, machine, None).is_ok());
    let Err(stale) = verified_body(&body, machine, Some(key_id)) else {
        panic!("accepted the prior key id");
    };
    assert!(stale.to_string().contains(&key_id.to_string()));
    for (field, wrong) in [
        ("key", json!("invalid")),
        ("user_id", json!("invalid")),
        ("machine_id", json!(Uuid::new_v4())),
        ("hint", json!("bad")),
    ] {
        let mut changed = body.clone();
        changed[field] = wrong;
        let Err(error) = verified_body(&changed, machine, None) else {
            panic!("accepted an invalid {field}");
        };
        assert!(error.to_string().contains(&key_id.to_string()), "{field}");
    }
}

#[tokio::test]
async fn enrollment_reply_limit_counts_chunks() {
    use std::convert::Infallible;
    use std::num::NonZeroU64;

    use futures_util::stream;
    use http_body_util::StreamBody;
    use hyper::Response;
    use hyper::body::{Bytes, Frame};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let service = service_fn(|_| async {
            let chunks = [b"1234".as_slice(), b"5678", b"9"]
                .map(|chunk| Ok::<_, Infallible>(Frame::data(Bytes::from_static(chunk))));
            Ok::<_, Infallible>(Response::new(StreamBody::new(stream::iter(chunks))))
        });
        http1::Builder::new()
            .keep_alive(false)
            .serve_connection(TokioIo::new(socket), service)
            .await
            .unwrap();
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(url)
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["transfer-encoding"], "chunked");
    let error = super::read_reply(response, NonZeroU64::new(8).unwrap())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("enrollment reply exceeded"));
    server.await.unwrap();
}

#[test]
fn enrollment_certificate_must_match_the_approved_leaf() {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    use tokio_rustls::rustls::client::danger::ServerCertVerifier;
    use tokio_rustls::rustls::pki_types::{ServerName, UnixTime};

    let mut params = CertificateParams::new(vec!["hub.example.test".to_owned()]).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let approved_key = KeyPair::generate().unwrap();
    let approved = params.self_signed(&approved_key).unwrap();
    let other = CertificateParams::new(vec!["hub.example.test".to_owned()])
        .unwrap()
        .signed_by(&KeyPair::generate().unwrap(), &approved, &approved_key)
        .unwrap();
    let verifier = super::tls::ApprovedLeaf::new(approved.der().clone()).unwrap();
    let host = ServerName::try_from("hub.example.test").unwrap();
    let now = UnixTime::now();
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.add(approved.der().clone()).unwrap();
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let verifier_without_leaf_check =
        tokio_rustls::rustls::client::WebPkiServerVerifier::builder_with_provider(
            roots.into(),
            provider.into(),
        )
        .build()
        .unwrap();
    assert!(
        verifier_without_leaf_check
            .verify_server_cert(other.der(), &[], &host, &[], now)
            .is_ok()
    );
    assert!(
        verifier
            .verify_server_cert(other.der(), &[], &host, &[], now)
            .is_err()
    );
}

#[tokio::test]
async fn enrollment_revocation_only_targets_the_minted_key() {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use http_body_util::{BodyExt, Empty};
    use hyper::body::{Bytes, Incoming};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    for status in [StatusCode::NO_CONTENT, StatusCode::FORBIDDEN] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub =
            reqwest::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let minted = Uuid::new_v4();
        let requests = Arc::new(AtomicUsize::new(0));
        let observed = requests.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let service = service_fn(move |request: Request<Incoming>| {
                let observed = observed.clone();
                async move {
                    let mut response = Response::builder();
                    match observed.fetch_add(1, Ordering::Relaxed) {
                        0 => {
                            assert_eq!(request.method(), "POST");
                            assert_eq!(request.uri().path(), "/api/auth/login");
                            request.into_body().collect().await.unwrap();
                            response =
                                response.header("set-cookie", "gobby_session=fixture; Path=/");
                        }
                        1 => {
                            assert_eq!(request.method(), "DELETE");
                            assert_eq!(request.uri().path(), format!("/api/auth/keys/{minted}"));
                            assert_eq!(request.headers()["cookie"], "gobby_session=fixture");
                            response = response.status(status);
                        }
                        count => panic!("unexpected request {count}"),
                    }
                    Ok::<_, Infallible>(response.body(Empty::<Bytes>::new()).unwrap())
                }
            });
            http1::Builder::new()
                .serve_connection(TokioIo::new(socket), service)
                .await
                .unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let result = super::revoke(&client, &hub, "node@example.test", "fixture", minted).await;
        drop(client);
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        if status.is_success() {
            result.unwrap();
        } else {
            assert!(result.unwrap_err().to_string().contains("HTTP 403"));
        }
        server.await.unwrap();
    }
}
