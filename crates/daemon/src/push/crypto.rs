//! What the push services ask for: payloads that only the browser can read (RFC 8291, in
//! the coding of RFC 8188) and requests signed with the daemon's own key (RFC 8292).

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD as BASE64};
use ring::{
    aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    agreement::{ECDH_P256, EphemeralPrivateKey, UnparsedPublicKey, agree_ephemeral},
    error::Unspecified,
    hkdf::{HKDF_SHA256, KeyType, Salt},
    rand::{SecureRandom, SystemRandom},
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use serde_json::json;

/// The whole payload is one record, and push services take no more than this.
const RECORD: u32 = 4096;
/// They accept at most 24 hours.
const VALID_SECS: u64 = 12 * 60 * 60;

struct Length(usize);

impl KeyType for Length {
    fn len(&self) -> usize {
        self.0
    }
}

fn derive<const N: usize>(salt: &[u8], secret: &[u8], info: &[u8]) -> Result<[u8; N], Unspecified> {
    let mut key = [0; N];
    Salt::new(HKDF_SHA256, salt)
        .extract(secret)
        .expand(&[info], Length(N))?
        .fill(&mut key)?;
    Ok(key)
}

/// Fails if `browser` is not a public key.
pub fn encrypt(browser: &[u8], auth: &[u8], text: &[u8]) -> Result<Vec<u8>, Unspecified> {
    let random = SystemRandom::new();
    let private = EphemeralPrivateKey::generate(&ECDH_P256, &random)?;
    let public = private.compute_public_key()?;
    let mut salt = [0; 16];
    random.fill(&mut salt)?;
    agree_ephemeral(
        private,
        &UnparsedPublicKey::new(&ECDH_P256, browser),
        |shared| seal(shared, browser, auth, public.as_ref(), &salt, text),
    )?
}

fn seal(
    shared: &[u8],
    browser: &[u8],
    auth: &[u8],
    public: &[u8],
    salt: &[u8; 16],
    text: &[u8],
) -> Result<Vec<u8>, Unspecified> {
    let (key, nonce) = keys(shared, browser, auth, public, salt)?;
    // The delimiter of the last record.
    let mut record = [text, &[2]].concat();
    key.seal_in_place_append_tag(nonce, Aad::empty(), &mut record)?;
    let mut body = salt.to_vec();
    body.extend(RECORD.to_be_bytes());
    body.push(public.len() as u8);
    body.extend(public);
    body.extend(record);
    if body.len() > RECORD as usize {
        return Err(Unspecified);
    }
    Ok(body)
}

fn keys(
    shared: &[u8],
    browser: &[u8],
    auth: &[u8],
    public: &[u8],
    salt: &[u8],
) -> Result<(LessSafeKey, Nonce), Unspecified> {
    let info = [b"WebPush: info\0", browser, public].concat();
    let secret: [u8; 32] = derive(auth, shared, &info)?;
    let key: [u8; 16] = derive(salt, &secret, b"Content-Encoding: aes128gcm\0")?;
    let nonce = derive(salt, &secret, b"Content-Encoding: nonce\0")?;
    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key)?);
    Ok((key, Nonce::assume_unique_for_key(nonce)))
}

/// The key that push services know this daemon by.
pub struct VapidKey(EcdsaKeyPair);

impl VapidKey {
    /// A new key in its stored form.
    pub fn generate() -> Result<Vec<u8>, Unspecified> {
        let key =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())?;
        Ok(key.as_ref().to_vec())
    }

    pub fn parse(stored: &[u8]) -> Option<Self> {
        let algorithm = &ECDSA_P256_SHA256_FIXED_SIGNING;
        EcdsaKeyPair::from_pkcs8(algorithm, stored, &SystemRandom::new())
            .ok()
            .map(Self)
    }

    pub fn public(&self) -> String {
        BASE64.encode(self.0.public_key())
    }

    /// The `Authorization` header for a push service. `contact` says who is sending.
    pub fn authorize(
        &self,
        service: &str,
        contact: Option<&str>,
        now_secs: u64,
    ) -> Result<String, Unspecified> {
        let mut claims = json!({"aud": service, "exp": now_secs + VALID_SECS});
        if let Some(contact) = contact {
            claims["sub"] = contact.into();
        }
        let header = BASE64.encode(r#"{"typ":"JWT","alg":"ES256"}"#);
        let token = format!("{header}.{}", BASE64.encode(claims.to_string()));
        let signature = self.0.sign(&SystemRandom::new(), token.as_bytes())?;
        let signature = BASE64.encode(signature);
        Ok(format!("vapid t={token}.{signature}, k={}", self.public()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(text: &str) -> Vec<u8> {
        BASE64.decode(text).unwrap()
    }

    /// Appendix A of RFC 8291.
    #[test]
    fn the_example_of_the_rfc() {
        let body = seal(
            &bytes("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs"),
            &bytes(
                "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            ),
            &bytes("BTBZMqHH6r4Tts7J_aSIgg"),
            &bytes(
                "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
            ),
            &bytes("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap(),
            b"When I grow up, I want to be a watermelon",
        );
        assert_eq!(
            BASE64.encode(body.unwrap()),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLoc\
             InmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLV\
             WGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn strange_keys_and_long_texts_fail() {
        let private = EphemeralPrivateKey::generate(&ECDH_P256, &SystemRandom::new()).unwrap();
        let public = private.compute_public_key().unwrap();
        assert!(encrypt(public.as_ref(), &[0; 16], &[b'x'; 3993]).is_ok());
        assert!(encrypt(public.as_ref(), &[0; 16], &[b'x'; 3994]).is_err());
        assert!(encrypt(&[4; 65], &[0; 16], b"x").is_err());
        assert!(encrypt(b"", &[0; 16], b"x").is_err());
    }
}
