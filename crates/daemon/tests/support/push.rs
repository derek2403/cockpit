//! A push service on this Mac and a browser that reads what it gets, for the tests of
//! notifications. Used by `push.rs` and by the tests of the two hosts.

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD as BASE64};
use ring::{aead, agreement, hkdf, rand::SystemRandom};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::mpsc};

/// What the fake push service has received.
pub type Push = (Uri, HeaderMap, Bytes);

/// Answers with the status that the path names; `/slow` never answers.
pub async fn service() -> (String, mpsc::UnboundedReceiver<Push>) {
    let (sender, pushes) = mpsc::unbounded_channel();
    let answer = |State(sender): State<mpsc::UnboundedSender<Push>>,
                  uri: Uri,
                  headers: HeaderMap,
                  body: Bytes| async move {
        let path = uri.path().to_owned();
        sender.send((uri, headers, body)).unwrap();
        if path == "/slow" {
            std::future::pending::<()>().await;
        }
        let status = path[1..4].parse().unwrap_or(StatusCode::CREATED);
        (status, [("location", "/redirected")]).into_response()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().fallback(answer).with_state(sender);
    tokio::spawn(async { axum::serve(listener, router).await });
    (address, pushes)
}

pub struct Browser {
    private: agreement::EphemeralPrivateKey,
    public: Vec<u8>,
    auth: [u8; 16],
}

impl Browser {
    pub fn new() -> Self {
        let private =
            agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &SystemRandom::new())
                .unwrap();
        let public = private.compute_public_key().unwrap().as_ref().to_vec();
        let auth = *b"sixteen bytes ok";
        Self {
            private,
            public,
            auth,
        }
    }

    pub fn subscription(&self, endpoint: &str) -> Value {
        json!({
            "endpoint": endpoint,
            "expirationTime": null,
            "keys": {"p256dh": BASE64.encode(&self.public), "auth": BASE64.encode(self.auth)},
        })
    }

    /// The way back, as RFC 8291 and RFC 8188 describe it for the receiver.
    pub fn open(self, body: &[u8]) -> Value {
        let (salt, rest) = body.split_at(16);
        assert_eq!(rest[..5], [0, 0, 16, 0, 65]);
        let (sender, record) = rest[5..].split_at(65);
        let derive = |salt: &[u8], secret: &[u8], info: &[u8], length: usize| {
            struct Length(usize);
            impl hkdf::KeyType for Length {
                fn len(&self) -> usize {
                    self.0
                }
            }
            let mut out = vec![0; length];
            hkdf::Salt::new(hkdf::HKDF_SHA256, salt)
                .extract(secret)
                .expand(&[info], Length(length))
                .unwrap()
                .fill(&mut out)
                .unwrap();
            out
        };
        let info = [b"WebPush: info\0", &self.public[..], sender].concat();
        let sender = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, sender);
        let secret = agreement::agree_ephemeral(self.private, &sender, |shared| {
            derive(&self.auth, shared, &info, 32)
        })
        .unwrap();
        let key = derive(salt, &secret, b"Content-Encoding: aes128gcm\0", 16);
        let nonce = derive(salt, &secret, b"Content-Encoding: nonce\0", 12);
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &key).unwrap());
        let nonce = aead::Nonce::try_assume_unique_for_key(&nonce).unwrap();
        let mut record = record.to_vec();
        let text = key
            .open_in_place(nonce, aead::Aad::empty(), &mut record)
            .unwrap();
        assert_eq!(text.last(), Some(&2));
        serde_json::from_slice(&text[..text.len() - 1]).unwrap()
    }
}
