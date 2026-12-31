//! Portable envelope AEAD encryption (`XChaCha20-Poly1305`), domain-separated HMAC/SHA-256
//! digests, and `KmsEnvelope` port.
//!
//! Strictly zero SQL, zero filesystem I/O, zero network I/O, zero AWS SDK, and zero product nouns:
//! - Callers supply a compile-time [`SealProfile`] freezing their wire/AAD/KMS domain tags.
//! - Callers define their own [`FieldLabel`] enum for typed field AAD binding, or use
//!   [`context_aad`] for length-prefixed multi-part AAD (e.g. `room_id || epoch || sender`).
//! - Concrete KMS adapters live in the host application's runtime layer and implement
//!   [`KmsEnvelope`], never inside this crate.

use std::sync::Arc;

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use uuid::Uuid;
use zeroize::Zeroizing;

/// Wire version byte prefixed to every sealed payload and bound into AAD.
pub const VERSION: u8 = 1;
/// Discriminator byte prefixed to KMS-wrapped data keys (`2 || kms_ciphertext`).
pub const KMS_WRAPPED: u8 = 2;
/// XChaCha20-Poly1305 nonce length in bytes.
pub const NONCE_LEN: usize = 24;
/// Symmetric data-key and local-wrapping-key length in bytes.
pub const KEY_LEN: usize = 32;

pub type Key = Zeroizing<[u8; KEY_LEN]>;

/// Typed field identifier bound into every sealed value's associated data (AAD).
pub trait FieldLabel: Copy + std::fmt::Display {
    fn label(self) -> &'static str;
}

/// Compile-time frozen wire, AAD, KMS context, and digest domain tags supplied by the host app.
/// Never mutate a live profile's strings without a coordinated data migration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SealProfile {
    pub wrapping_key_var: &'static str,
    pub kms_key_var: &'static str,
    pub kms_purpose: &'static str,
    pub kms_scope_id_key: &'static str,
    pub local_key_aad_purpose: &'static str,
    pub field_aad_purpose: &'static str,
    pub op_event_aad_tag: &'static [u8],
    pub epistemic_digest_domain: &'static [u8],
    pub field_digest_domain: &'static [u8],
    pub scoped_digest_domain: &'static [u8],
}

/// Build an unambiguous, length-prefixed AAD binding `(VERSION, domain_tag, parts...)`.
/// Prevents cross-room, cross-epoch, or cross-sender ciphertext transplant attacks for arbitrary
/// non-UUID identifiers (e.g. `room_id`, `epoch`, `sender_id`, `blob_hash`).
pub fn context_aad(domain_tag: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let extra: usize = parts.iter().map(|p| 4 + p.len()).sum();
    let mut aad = Vec::with_capacity(1 + 4 + domain_tag.len() + extra);
    aad.push(VERSION);
    let tag_len = u32::try_from(domain_tag.len()).unwrap_or(u32::MAX);
    aad.extend_from_slice(&tag_len.to_be_bytes());
    aad.extend_from_slice(domain_tag);
    for part in parts {
        let len = u32::try_from(part.len()).unwrap_or(u32::MAX);
        aad.extend_from_slice(&len.to_be_bytes());
        aad.extend_from_slice(part);
    }
    aad
}

/// Build AAD binding `(VERSION, purpose, 0x00, scope_id, record_id, field_label)`.
pub fn bound_to(purpose: &str, scope_id: Uuid, record: Uuid, field: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(2 + purpose.len() + 32 + field.len());
    aad.push(VERSION);
    aad.extend_from_slice(purpose.as_bytes());
    aad.push(0);
    aad.extend_from_slice(scope_id.as_bytes());
    aad.extend_from_slice(record.as_bytes());
    aad.extend_from_slice(field.as_bytes());
    aad
}

/// Build AAD binding `(VERSION, tag, 0x00, key_epoch, scope_id, operation_id, seq)`.
pub fn op_event_aad(
    tag: &[u8],
    key_epoch: i64,
    scope_id: Uuid,
    operation_id: Uuid,
    seq: i64,
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(1 + tag.len() + 1 + 8 + 16 + 16 + 8);
    aad.push(VERSION);
    aad.extend_from_slice(tag);
    aad.push(0);
    aad.extend_from_slice(&key_epoch.to_be_bytes());
    aad.extend_from_slice(scope_id.as_bytes());
    aad.extend_from_slice(operation_id.as_bytes());
    aad.extend_from_slice(&seq.to_be_bytes());
    aad
}

/// Generate a fresh OS-CSPRNG 32-byte symmetric key wrapped in [`Zeroizing`].
pub fn generate_key() -> Result<Key> {
    let mut key: Key = Zeroizing::new([0_u8; KEY_LEN]);
    getrandom::getrandom(key.as_mut_slice())
        .map_err(|cause| anyhow::anyhow!("the operating system gave no random bytes for a key: {cause}"))?;
    Ok(key)
}

/// Internal deterministic helper for known-answer vectors; production callers always use
/// [`seal_with`] which draws a fresh OS-CSPRNG 24-byte nonce.
fn seal_with_nonce(
    key: &[u8; KEY_LEN],
    aad: &[u8],
    nonce: [u8; NONCE_LEN],
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_slice()).context("build the cipher")?;
    let ciphertext = cipher
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: plaintext, aad })
        .map_err(|_unit_aead_error| anyhow::anyhow!("a value could not be sealed"))?;
    let mut sealed = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
    sealed.push(VERSION);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

/// Seal `plaintext` with a fresh OS-random 24-byte nonce (`VERSION || nonce || ciphertext+tag`).
pub fn seal_with(key: &[u8; KEY_LEN], aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
    let mut nonce = [0_u8; NONCE_LEN];
    getrandom::getrandom(&mut nonce)
        .map_err(|cause| anyhow::anyhow!("the operating system gave no random bytes for a nonce: {cause}"))?;
    seal_with_nonce(key, aad, nonce, plaintext)
}

/// Open a sealed payload (`VERSION || nonce || ciphertext+tag`), failing uniformly on wrong key,
/// transplanted AAD, or tampering.
pub fn open_with(key: &[u8; KEY_LEN], aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>> {
    let unreadable = || anyhow::anyhow!("a sealed value did not open: wrong key, wrong place or damaged");
    let (&version, rest) = sealed.split_first().ok_or_else(unreadable)?;
    if version != VERSION {
        bail!("a sealed value is version {version}, and this reader supports version {VERSION}");
    }
    let (nonce, ciphertext) = rest.split_at_checked(NONCE_LEN).ok_or_else(unreadable)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_slice()).context("build the cipher")?;
    cipher
        .decrypt(XNonce::from_slice(nonce), Payload { msg: ciphertext, aad })
        .map_err(|_unit_aead_error| unreadable())
}

// ── KMS Port & Wrapping Configuration ─────────────────────────────────────────

/// Network adapter port for remote KMS data-key generation and decryption.
/// Implemented strictly in the host application's runtime layer (zero AWS SDK here).
#[async_trait::async_trait]
pub trait KmsEnvelope: Send + Sync {
    async fn generate_data_key_without_plaintext(
        &self,
        key_arn: &str,
        region: &str,
        scope_id: Uuid,
        context: [(&'static str, String); 2],
    ) -> Result<(Option<String>, Vec<u8>)>;

    async fn decrypt_data_key(
        &self,
        key_arn: &str,
        region: &str,
        scope_id: Uuid,
        ciphertext: &[u8],
        context: [(&'static str, String); 2],
    ) -> Result<Zeroizing<Vec<u8>>>;
}

/// Host-provided key wrapping configuration (no ambient `std::env` reads inside `seal`).
#[derive(Default)]
pub struct SealConfig {
    pub wrapping_key: Option<String>,
    pub kms_key: Option<String>,
    pub kms: Option<Arc<dyn KmsEnvelope>>,
}

/// Validated KMS key ARN + parsed region (aliases and bare key IDs are rejected).
pub struct KmsKey {
    arn: String,
    region: String,
}

impl KmsKey {
    pub fn parse(profile: &SealProfile, arn: &str) -> Result<Self> {
        let invalid = || {
            anyhow::anyhow!(
                "{} must be a KMS key ARN (arn:<partition>:kms:<region>:<account>:key/<id>), not an alias or a key ID",
                profile.kms_key_var
            )
        };
        let parts: Vec<&str> = arn.split(':').collect();
        let [scheme, _partition, service, region, account, resource] = parts.as_slice() else {
            return Err(invalid());
        };
        let names_a_key = resource.strip_prefix("key/").is_some_and(|id| !id.is_empty());
        if *scheme != "arn" || *service != "kms" || region.is_empty() || account.is_empty() || !names_a_key {
            return Err(invalid());
        }
        Ok(Self {
            arn: arn.to_owned(),
            region: (*region).to_owned(),
        })
    }

    pub fn arn(&self) -> &str {
        &self.arn
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    /// Opaque KMS encryption context bound to `(purpose, scope_id)`.
    pub fn context(profile: &SealProfile, scope_id: Uuid) -> [(&'static str, String); 2] {
        [
            ("purpose", profile.kms_purpose.to_owned()),
            (profile.kms_scope_id_key, scope_id.to_string()),
        ]
    }
}

pub struct KmsWrapping {
    key: KmsKey,
    envelope: Arc<dyn KmsEnvelope>,
}

/// Active key-wrapping mode (either a 32-byte local key or a remote KMS adapter).
pub enum Wrapping {
    Local(Key),
    Kms(KmsWrapping),
}

/// Decode a 32-byte standard-base64 local wrapping key without echoing secret bytes on error.
pub fn read_local_key(profile: &SealProfile, encoded: String) -> Result<Key> {
    let encoded = Zeroizing::new(encoded);
    let decoded = Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .map_err(|_secret_bearing_decode_error| {
                anyhow::anyhow!("{} is not standard base64", profile.wrapping_key_var)
            })?,
    );
    let key: [u8; KEY_LEN] = decoded
        .as_slice()
        .try_into()
        .with_context(|| format!("{} must be exactly {KEY_LEN} bytes", profile.wrapping_key_var))?;
    tracing::warn!("keys are wrapped by a LOCAL key from the environment: for local/rehearsal use only");
    Ok(Zeroizing::new(key))
}

/// Strict fail-closed wrapping parser: requires exactly one of local key (non-real envs only) or
/// KMS ARN + adapter. Plaintext `(None, None)` always fails closed.
pub fn read_wrapping_strict(
    profile: &SealProfile,
    runs_where_data_is_real: bool,
    config: SealConfig,
) -> Result<Wrapping> {
    match (config.wrapping_key, config.kms_key) {
        (Some(_), Some(_)) => bail!(
            "{} and {} are both set: wrap scope keys one way",
            profile.wrapping_key_var,
            profile.kms_key_var
        ),
        (Some(encoded), None) => {
            if runs_where_data_is_real {
                bail!(
                    "{} is for a local rehearsal only: staging and production wrap keys with {}",
                    profile.wrapping_key_var,
                    profile.kms_key_var
                );
            }
            read_local_key(profile, encoded).map(Wrapping::Local)
        }
        (None, Some(arn)) => {
            let key = KmsKey::parse(profile, &arn)?;
            let envelope = config.kms.context(
                "sealing was configured with a KMS key ARN but no KMS network adapter was provided",
            )?;
            Ok(Wrapping::Kms(KmsWrapping { key, envelope }))
        }
        (None, None) if runs_where_data_is_real => bail!(
            "{} is not set: staging and production keep content encrypted and will not start without it",
            profile.kms_key_var
        ),
        (None, None) => bail!(
            "neither {} nor {} is set: a wrapping key is required in all environments (set {} for local development or {} for KMS)",
            profile.wrapping_key_var,
            profile.kms_key_var,
            profile.wrapping_key_var,
            profile.kms_key_var
        ),
    }
}

/// Generate and wrap a fresh 32-byte per-scope data key under `wrapping`.
pub async fn wrap_new_data_key(
    profile: &SealProfile,
    wrapping: &Wrapping,
    scope_id: Uuid,
) -> Result<Vec<u8>> {
    match wrapping {
        Wrapping::Local(local_key) => wrap_new_data_key_local(profile, local_key, scope_id),
        Wrapping::Kms(kms) => {
            let (key_id, ciphertext) = kms
                .envelope
                .generate_data_key_without_plaintext(
                    &kms.key.arn,
                    &kms.key.region,
                    scope_id,
                    KmsKey::context(profile, scope_id),
                )
                .await?;
            if key_id.as_deref() != Some(kms.key.arn.as_str()) {
                bail!(
                    "KMS made the data key of scope {scope_id} under {:?}, not under {}",
                    key_id,
                    profile.kms_key_var
                );
            }
            let mut stored = Vec::with_capacity(1 + ciphertext.len());
            stored.push(KMS_WRAPPED);
            stored.extend_from_slice(&ciphertext);
            Ok(stored)
        }
    }
}

/// Wrap a fresh 32-byte data key directly under a local wrapping key.
pub fn wrap_new_data_key_local(
    profile: &SealProfile,
    local_wrapping_key: &[u8; KEY_LEN],
    scope_id: Uuid,
) -> Result<Vec<u8>> {
    let data_key = generate_key()?;
    let aad = bound_to(
        profile.local_key_aad_purpose,
        scope_id,
        scope_id,
        "wrapped_content_key",
    );
    seal_with(local_wrapping_key, &aad, data_key.as_slice())
}

/// Open a wrapped per-scope data key directly under a local wrapping key.
pub fn open_data_key_local(
    profile: &'static SealProfile,
    local_wrapping_key: &[u8; KEY_LEN],
    scope_id: Uuid,
    wrapped: &[u8],
) -> Result<DataKey> {
    if wrapped.first() != Some(&VERSION) {
        bail!(
            "scope {scope_id} keeps its key under a KMS key, and this server is set to a local wrapping key"
        );
    }
    let aad = bound_to(
        profile.local_key_aad_purpose,
        scope_id,
        scope_id,
        "wrapped_content_key",
    );
    let opened = Zeroizing::new(open_with(local_wrapping_key, &aad, wrapped).with_context(|| {
        format!("open the data key of scope {scope_id}: is this the wrapping key it was made with?")
    })?);
    Ok(DataKey {
        profile,
        scope_id,
        key: key_from(&opened, scope_id)?,
    })
}

/// Open a wrapped per-scope data key under `wrapping` (local or KMS).
pub async fn open_data_key(
    profile: &'static SealProfile,
    wrapping: &Wrapping,
    scope_id: Uuid,
    wrapped: &[u8],
) -> Result<DataKey> {
    let opened: Key = match (wrapping, wrapped.first()) {
        (Wrapping::Local(local_key), Some(&VERSION)) => {
            return open_data_key_local(profile, local_key, scope_id, wrapped);
        }
        (Wrapping::Kms(kms), Some(&KMS_WRAPPED)) => {
            let ciphertext = wrapped
                .get(1..)
                .context("a KMS-wrapped data key is damaged")?;
            let plaintext = kms
                .envelope
                .decrypt_data_key(
                    &kms.key.arn,
                    &kms.key.region,
                    scope_id,
                    ciphertext,
                    KmsKey::context(profile, scope_id),
                )
                .await?;
            key_from(&plaintext, scope_id)?
        }
        (Wrapping::Local(_), _) => {
            bail!(
                "scope {scope_id} keeps its key under a KMS key, and this server is set to a local wrapping key"
            )
        }
        (Wrapping::Kms(_), _) => {
            bail!(
                "scope {scope_id} keeps its key under a local wrapping key, and this server is set to {}",
                profile.kms_key_var
            )
        }
    };
    Ok(DataKey {
        profile,
        scope_id,
        key: opened,
    })
}

fn key_from(bytes: &[u8], scope_id: Uuid) -> Result<Key> {
    if bytes.len() != KEY_LEN {
        bail!("the data key of scope {scope_id} is not {KEY_LEN} bytes");
    }
    let mut key: Key = Zeroizing::new([0_u8; KEY_LEN]);
    key.copy_from_slice(bytes);
    Ok(key)
}

// ── Scope-Bound Data Key ──────────────────────────────────────────────────────

/// Per-scope 32-byte symmetric data key bound to one `scope_id` and [`SealProfile`].
#[derive(Clone)]
pub struct DataKey {
    profile: &'static SealProfile,
    scope_id: Uuid,
    key: Key,
}

impl DataKey {
    /// Construct directly from raw 32-byte key material (strictly gated to tests / `test-fixtures`).
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn from_raw(profile: &'static SealProfile, scope_id: Uuid, raw: [u8; KEY_LEN]) -> Self {
        Self {
            profile,
            scope_id,
            key: Zeroizing::new(raw),
        }
    }

    pub fn scope_id(&self) -> Uuid {
        self.scope_id
    }

    pub fn seal<F: FieldLabel>(&self, record: Uuid, field: F, plaintext: &[u8]) -> Result<Vec<u8>> {
        seal_with(
            &self.key,
            &bound_to(
                self.profile.field_aad_purpose,
                self.scope_id,
                record,
                field.label(),
            ),
            plaintext,
        )
    }

    pub fn open<F: FieldLabel>(&self, record: Uuid, field: F, sealed: &[u8]) -> Result<Vec<u8>> {
        open_with(
            &self.key,
            &bound_to(
                self.profile.field_aad_purpose,
                self.scope_id,
                record,
                field.label(),
            ),
            sealed,
        )
        .with_context(|| format!("open {field} of {record} in scope {}", self.scope_id))
    }

    pub fn seal_op_event(
        &self,
        key_epoch: i64,
        operation_id: Uuid,
        seq: i64,
        plaintext: &[u8],
    ) -> Result<Vec<u8>> {
        let aad = op_event_aad(
            self.profile.op_event_aad_tag,
            key_epoch,
            self.scope_id,
            operation_id,
            seq,
        );
        seal_with(&self.key, &aad, plaintext)
    }

    pub fn open_op_event(
        &self,
        key_epoch: i64,
        operation_id: Uuid,
        seq: i64,
        sealed: &[u8],
    ) -> Result<Vec<u8>> {
        let aad = op_event_aad(
            self.profile.op_event_aad_tag,
            key_epoch,
            self.scope_id,
            operation_id,
            seq,
        );
        open_with(&self.key, &aad, sealed).with_context(|| {
            format!(
                "open operation_event ({operation_id}, seq={seq}, epoch={key_epoch}) in scope {}",
                self.scope_id
            )
        })
    }

    pub fn seal_text<F: FieldLabel>(&self, record: Uuid, field: F, text: &str) -> Result<Vec<u8>> {
        self.seal(record, field, text.as_bytes())
    }

    pub fn open_text<F: FieldLabel>(
        &self,
        record: Uuid,
        field: F,
        sealed: &[u8],
    ) -> Result<String> {
        String::from_utf8(self.open(record, field, sealed)?)
            .with_context(|| format!("{field} of {record} opened but is not text"))
    }

    pub fn seal_opt_text<F: FieldLabel>(
        &self,
        record: Uuid,
        field: F,
        text: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        text.map(|value| self.seal_text(record, field, value))
            .transpose()
    }

    pub fn open_opt_text<F: FieldLabel>(
        &self,
        record: Uuid,
        field: F,
        sealed: Option<&[u8]>,
    ) -> Result<Option<String>> {
        sealed
            .map(|bytes| self.open_text(record, field, bytes))
            .transpose()
    }

    pub fn seal_json<F: FieldLabel, T: serde::Serialize + ?Sized>(
        &self,
        record: Uuid,
        field: F,
        value: &T,
    ) -> Result<Vec<u8>> {
        let encoded = serde_json::to_vec(value)
            .with_context(|| format!("serialize {field} of {record} in scope {}", self.scope_id))?;
        self.seal(record, field, &encoded)
    }

    pub fn open_json<F: FieldLabel, T: serde::de::DeserializeOwned>(
        &self,
        record: Uuid,
        field: F,
        sealed: &[u8],
    ) -> Result<T> {
        let bytes = self.open(record, field, sealed)?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("deserialize {field} of {record} in scope {}", self.scope_id))
    }

    pub fn seal_opt_json<F: FieldLabel, T: serde::Serialize + ?Sized>(
        &self,
        record: Uuid,
        field: F,
        value: Option<&T>,
    ) -> Result<Option<Vec<u8>>> {
        value
            .map(|val| self.seal_json(record, field, val))
            .transpose()
    }

    pub fn open_opt_json<F: FieldLabel, T: serde::de::DeserializeOwned>(
        &self,
        record: Uuid,
        field: F,
        sealed: Option<&[u8]>,
    ) -> Result<Option<T>> {
        sealed
            .map(|bytes| self.open_json(record, field, bytes))
            .transpose()
    }

    /// Domain-separated HMAC-SHA256 keyed by this scope's 32-byte data key.
    pub fn keyed_digest(&self, domain_tag: &[u8], entity_id: Uuid, value: &str) -> [u8; 32] {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        type HmacSha256 = Hmac<Sha256>;
        let Ok(mut mac) = <HmacSha256 as Mac>::new_from_slice(self.key.as_slice()) else {
            unreachable!("HMAC-SHA256 accepts any key length");
        };
        mac.update(self.profile.epistemic_digest_domain);
        mac.update(self.scope_id.as_bytes());
        mac.update(b"\0");
        mac.update(domain_tag);
        mac.update(b"\0");
        mac.update(entity_id.as_bytes());
        mac.update(b"\0");
        mac.update(value.as_bytes());
        mac.finalize().into_bytes().into()
    }

    /// Domain-separated HMAC-SHA256 for field values keyed by this scope's 32-byte data key.
    pub fn field_hmac_bytes(&self, domain_tag: &str, value: &[u8]) -> [u8; 32] {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        type HmacSha256 = Hmac<Sha256>;
        let Ok(mut mac) = <HmacSha256 as Mac>::new_from_slice(self.key.as_slice()) else {
            unreachable!("HMAC-SHA256 accepts any key length");
        };
        mac.update(self.profile.field_digest_domain);
        mac.update(self.scope_id.as_bytes());
        mac.update(b"\0");
        mac.update(domain_tag.as_bytes());
        mac.update(b"\0");
        mac.update(value);
        mac.finalize().into_bytes().into()
    }

    pub fn field_hmac(&self, domain_tag: &str, value: &str) -> [u8; 32] {
        self.field_hmac_bytes(domain_tag, value.as_bytes())
    }
}

/// Deterministic length-prefixed, domain-separated, scope-bound SHA-256 idempotency digest.
pub fn scoped_idempotency_digest(
    profile: &SealProfile,
    domain_tag: &str,
    scope_ids: &[Uuid],
    raw_bytes: &[u8],
) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let dom = profile.scoped_digest_domain;
    h.update((dom.len() as u64).to_be_bytes());
    h.update(dom);
    let tag = domain_tag.as_bytes();
    h.update((tag.len() as u64).to_be_bytes());
    h.update(tag);
    h.update((scope_ids.len() as u64).to_be_bytes());
    for id in scope_ids {
        h.update(id.as_bytes());
    }
    h.update((raw_bytes.len() as u64).to_be_bytes());
    h.update(raw_bytes);
    h.finalize().into()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug)]
    enum ToyField {
        Title,
        Body,
    }

    impl FieldLabel for ToyField {
        fn label(self) -> &'static str {
            match self {
                ToyField::Title => "toy.title",
                ToyField::Body => "toy.body",
            }
        }
    }

    impl std::fmt::Display for ToyField {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.label())
        }
    }

    const TOY_PROFILE: SealProfile = SealProfile {
        wrapping_key_var: "TOY_LOCAL_WRAPPING_KEY",
        kms_key_var: "TOY_KMS_KEY_ARN",
        kms_purpose: "toy-vault-content",
        kms_scope_id_key: "tenant_id",
        local_key_aad_purpose: "toy/tenant-key",
        field_aad_purpose: "toy/tenant-field",
        op_event_aad_tag: b"toy.op_event.v1",
        epistemic_digest_domain: b"toy/epistemic-digest/v1\0",
        field_digest_domain: b"toy/field-digest/v1\0",
        scoped_digest_domain: b"toy/scoped-digest/v1\0",
    };

    #[test]
    fn toy_caller_round_trip_and_aad_tamper_refusal() {
        let tenant_a = Uuid::from_u128(1);
        let tenant_b = Uuid::from_u128(2);
        let record_a = Uuid::from_u128(10);
        let record_b = Uuid::from_u128(20);
        let local_wrap = [0x11u8; KEY_LEN];

        let wrapped = wrap_new_data_key_local(&TOY_PROFILE, &local_wrap, tenant_a).unwrap();
        let key_a = open_data_key_local(&TOY_PROFILE, &local_wrap, tenant_a, &wrapped).unwrap();
        assert!(open_data_key_local(&TOY_PROFILE, &local_wrap, tenant_b, &wrapped).is_err());

        let ct = key_a.seal_text(record_a, ToyField::Title, "hello world").unwrap();
        assert_eq!(key_a.open_text(record_a, ToyField::Title, &ct).unwrap(), "hello world");
        assert!(key_a.open_text(record_a, ToyField::Body, &ct).is_err());
        assert!(key_a.open_text(record_b, ToyField::Title, &ct).is_err());
        let key_b = DataKey::from_raw(&TOY_PROFILE, tenant_b, [0x22u8; KEY_LEN]);
        assert!(key_b.open_text(record_a, ToyField::Title, &ct).is_err());

        let op_ct = key_a.seal_op_event(3, record_a, 7, b"evt").unwrap();
        assert_eq!(key_a.open_op_event(3, record_a, 7, &op_ct).unwrap(), b"evt");
        assert!(key_a.open_op_event(4, record_a, 7, &op_ct).is_err());
        assert!(key_a.open_op_event(3, record_a, 8, &op_ct).is_err());
    }

    #[test]
    fn context_aad_prevents_boundary_confusion_and_transplants() {
        let key = generate_key().unwrap();
        let aad_a = context_aad(b"tether/room/v1", &[b"room-a", b"epoch-1", b"alice"]);
        let aad_b = context_aad(b"tether/room/v1", &[b"room-a", b"epoch-1", b"bob"]);
        // Boundary ambiguity test: ("ab", "c") != ("a", "bc")
        let aad_split1 = context_aad(b"tether/room/v1", &[b"ab", b"c"]);
        let aad_split2 = context_aad(b"tether/room/v1", &[b"a", b"bc"]);
        assert_ne!(aad_split1, aad_split2);

        let ct = seal_with(&key, &aad_a, b"secret").unwrap();
        assert_eq!(open_with(&key, &aad_a, &ct).unwrap(), b"secret");
        assert!(open_with(&key, &aad_b, &ct).is_err());
    }

    #[test]
    fn known_answer_wire_layout_matches_v1_format_byte_for_byte() {
        let key = [0x42u8; KEY_LEN];
        let nonce = [0x24u8; NONCE_LEN];
        let scope = Uuid::from_u128(0x01020304_0506_0708_090a_0b0c0d0e0f10);
        let record = Uuid::from_u128(0x11121314_1516_1718_191a_1b1c1d1e1f20);
        let aad = bound_to("penstation/space-note", scope, record, "note.text");
        assert_eq!(aad[0], VERSION);
        assert_eq!(&aad[1..22], b"penstation/space-note");
        assert_eq!(aad[22], 0);
        assert_eq!(&aad[23..39], scope.as_bytes());
        assert_eq!(&aad[39..55], record.as_bytes());
        assert_eq!(&aad[55..], b"note.text");

        let sealed = seal_with_nonce(&key, &aad, nonce, b"frozen-v1-payload").unwrap();
        assert_eq!(sealed[0], VERSION);
        assert_eq!(&sealed[1..25], &nonce);
        let expected_hex = "01242424242424242424242424242424242424242424242424c32cb81f0b4a61d093024f5b77e462ab5616da4dc409ad087158ddb3a010519697";
        let actual_hex: String = sealed.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(actual_hex, expected_hex);
        assert_eq!(open_with(&key, &aad, &sealed).unwrap(), b"frozen-v1-payload");

        const OMONO_COMPAT: SealProfile = SealProfile {
            wrapping_key_var: "PENSTATION_NOTE_LOCAL_WRAPPING_KEY",
            kms_key_var: "PENSTATION_NOTE_KMS_KEY_ARN",
            kms_purpose: "penstation-space-content",
            kms_scope_id_key: "space_id",
            local_key_aad_purpose: "penstation/space-note-key",
            field_aad_purpose: "penstation/space-note",
            op_event_aad_tag: b"omono.op_event.v1",
            epistemic_digest_domain: b"omono/epistemic-digest/v1\0",
            field_digest_domain: b"nebari/field-digest/v1\0",
            scoped_digest_domain: b"nebari/scoped-digest/v1\0",
        };
        let dk = DataKey::from_raw(&OMONO_COMPAT, scope, key);
        let mac = dk.field_hmac("question.words", "what happened?");
        let mac_hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            mac_hex,
            "ebc0b51573b32de3b24167de76814a1e7663a30c10e83717cec73df7cd317017"
        );

        let scoped_mac = scoped_idempotency_digest(
            &OMONO_COMPAT,
            "tether.idempotency.v1",
            &[scope, record],
            b"canonical-payload",
        );
        let scoped_hex: String = scoped_mac.iter().map(|b| format!("{b:02x}")).collect();
        // Known-Answer Test pinning length-prefixed `scoped_idempotency_digest` encoding.
        assert_eq!(
            scoped_hex,
            "34b787553853ab0784b7b297c76e38f1c219aa9cb6d01ada195a1d1e456a1a04"
        );
    }

    #[test]
    fn kms_key_arn_rejects_alias_and_parses_region() {
        assert!(KmsKey::parse(&TOY_PROFILE, "alias/my-key").is_err());
        assert!(KmsKey::parse(&TOY_PROFILE, "1234-5678").is_err());
        let parsed = KmsKey::parse(
            &TOY_PROFILE,
            "arn:aws:kms:us-east-1:123456789012:key/abcdef01-2345-6789-abcd-ef0123456789",
        )
        .unwrap();
        assert_eq!(parsed.region(), "us-east-1");
    }
}
