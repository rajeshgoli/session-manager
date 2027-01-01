//! Observation only. The enrolled P-256 key still authorizes the request.
//! The last component of the signed ticket nonce is SHA-256(SPKI), encoded
//! as unpadded base64url. This binds the proposed ML-DSA key to that ticket
//! without changing the V1 transcript or requiring an enrollment migration.
//! Never use a ticket-supplied key as an independent credential.
use super::*;
use aws_lc_rs::signature::{UnparsedPublicKey, ML_DSA_65};

const MAX_BODY_BYTES: usize = 12 * 1024;
const SPKI_BYTES: usize = 1974;
const SIGNATURE_BYTES: usize = 3309;

#[derive(Deserialize)]
struct TicketBody {
    ml_dsa_65: Option<Proof>,
}

#[derive(Deserialize)]
struct Proof {
    public_key: String,
    signature: String,
}

#[derive(Clone, Default)]
pub(super) enum Observation {
    #[default]
    Missing,
    Invalid,
    Verified(Arc<[u8]>),
}

impl std::fmt::Debug for Observation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.status())
    }
}

impl Observation {
    pub(super) fn status(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Invalid => "invalid",
            Self::Verified(_) => "verified",
        }
    }

    pub(super) fn socket(&self, signature: Option<&str>, message: &str) -> &'static str {
        match (self, signature) {
            (_, None) => "missing",
            (Self::Verified(key), Some(value)) if verifies(key, value, message) => "verified",
            _ => "invalid",
        }
    }
}

// Only read an extension on the upgraded path. Existing clients send a bare
// random nonce. A missing, slow or malformed body must never gate admission.
pub(super) async fn read(headers: &HeaderMap, body: Body) -> Option<Bytes> {
    if !header_text(headers, "x-sm-device-nonce")?.contains('.') {
        return None;
    }
    Some(
        match timeout(Duration::from_secs(2), to_bytes(body, MAX_BODY_BYTES)).await {
            Ok(Ok(body)) => body,
            _ => Bytes::new(),
        },
    )
}

// Call only after the enrolled device's signature on this exact message passes.
pub(super) fn ticket(body: Option<Bytes>, nonce: &str, message: &str) -> Observation {
    let Some(body) = body else {
        return Observation::Missing;
    };
    let Ok(body) = serde_json::from_slice::<TicketBody>(&body) else {
        return Observation::Invalid;
    };
    let Some(proof) = body.ml_dsa_65 else {
        return Observation::Missing;
    };
    let Ok(key) = STANDARD.decode(&proof.public_key) else {
        return Observation::Invalid;
    };
    if key.len() != SPKI_BYTES
        || !nonce.rsplit_once('.').is_some_and(|(random, hash)| {
            !random.is_empty() && hash == URL_SAFE_NO_PAD.encode(Sha256::digest(&key))
        })
        || !verifies(&key, &proof.signature, message)
    {
        return Observation::Invalid;
    }
    Observation::Verified(key.into())
}

pub(super) fn socket_signature(text: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Extension {
        ml_dsa_65_signature: Option<String>,
    }
    if text.len() <= MAX_BODY_BYTES {
        if let Ok(frame) = serde_json::from_str::<Extension>(text) {
            return frame.ml_dsa_65_signature;
        }
    }
    // Distinguish malformed input (an invalid, empty signature) from absence.
    Some(String::new())
}

fn verifies(key: &[u8], signature: &str, message: &str) -> bool {
    if signature.len() != SIGNATURE_BYTES.div_ceil(3) * 4 {
        return false;
    }
    let Ok(bytes) = STANDARD.decode(signature) else {
        return false;
    };
    bytes.len() == SIGNATURE_BYTES
        && UnparsedPublicKey::new(&ML_DSA_65, key)
            .verify(message.as_bytes(), &bytes)
            .is_ok()
}
