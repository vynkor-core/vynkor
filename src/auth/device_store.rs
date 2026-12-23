//! E-01: per-device credentials issued by the host.
//!
//! One row per paired device: a random 32-byte `device_secret` (the frame-MAC
//! input keying material) plus lifecycle metadata. The secret never leaves the
//! host except once, inside the pair payload (QR/link = trusted physical
//! channel). At rest the row is AES-256-GCM ciphertext under a key derived
//! once from jwt_secret — data_dir theft alone reveals nothing, and the raw
//! secret must be recoverable because `derive_session_key` consumes it at
//! every registration.
//!
//! The store is re-read from disk on every check: registrations/upgrades are
//! rare events, and re-reading makes `vyn device revoke` from a separate CLI
//! process take effect on a running kernel with zero IPC.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::auth::grants::{self, Grants, Preset};
use crate::utils::errors::VynkorError;

const STORE_FILE: &str = "devices.json";
/// Removed ids until their last credential expires: `{device_id: expires_at}`.
const REMOVED_FILE: &str = "devices.removed.json";
const HKDF_SALT: &[u8] = b"vynkor-device-store-v1";
const HKDF_INFO: &[u8] = b"aes-256-gcm-key";
const SECRET_AAD: &[u8] = b"vynkor-device-secret";
const NONCE_LEN: usize = 12;
/// 32 bytes hex-encoded — what the pair payload carries.
pub const DEVICE_SECRET_HEX_LEN: usize = 64;

/// Credential lifecycle. `Expired` is computed, not stored: a row past its
/// `expires_at` behaves exactly like a revoked one at every gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceStatus {
    Active,
    Revoked,
    Expired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub device_id: String,
    pub name: String,
    /// unix secs of pairing
    pub created_at: u64,
    /// unix secs when the credential stops working (matches the token TTL)
    pub expires_at: u64,
    pub revoked: bool,
    /// K3: grant strings; `None` (rows written before K3) means `Preset::User`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<Vec<String>>,
    /// AES-256-GCM(nonce(12) || ciphertext||tag) of the hex secret
    secret_enc: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_hash: Option<[u8; 32]>,
}

impl DeviceRecord {
    pub fn status(&self, now_secs: u64) -> DeviceStatus {
        if self.revoked {
            DeviceStatus::Revoked
        } else if now_secs >= self.expires_at {
            DeviceStatus::Expired
        } else {
            DeviceStatus::Active
        }
    }
}

/// Effective grants of a row (legacy rows without the field = `Preset::User`).
pub fn record_grants(row: &DeviceRecord) -> Grants {
    match &row.grants {
        None => Preset::User.grants(),
        Some(raw) => grants::parse_lenient(raw),
    }
}

pub struct DeviceStore {
    path: PathBuf,
    /// HKDF(jwt_master_secret) — the master itself is not retained.
    key: [u8; 32],
    // cd-01: the api now issues too, concurrently — unserialized
    // read-modify-write would drop rows. the file lock also serializes CLI revocation.
    write_lock: Mutex<()>,
}

impl DeviceStore {
    /// Rotation intentionally locks old rows out (re-pair), see RFC E-01 Q3.
    pub fn new(data_dir: &Path, jwt_master_secret: &str) -> Self {
        Self {
            path: data_dir.join(STORE_FILE),
            key: Self::derive_key(jwt_master_secret),
            write_lock: Mutex::new(()),
        }
    }

    fn derive_key(jwt_secret: &str) -> [u8; 32] {
        let hk = Hkdf::<Sha256>::new(Some(HKDF_SALT), jwt_secret.as_bytes());
        let mut okm = [0u8; 32];
        hk.expand(HKDF_INFO, &mut okm)
            .expect("HKDF expand of 32 bytes is always valid");
        okm
    }

    fn seal(&self, secret_hex: &str) -> Result<Vec<u8>, VynkorError> {
        let cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(self.key));
        let mut nonce_bytes = [0u8; NONCE_LEN];
        use rand::Rng;
        rand::rng().fill_bytes(&mut nonce_bytes);
        let ct = cipher
            .encrypt(
                &Nonce::from(nonce_bytes),
                Payload {
                    msg: secret_hex.as_bytes(),
                    aad: SECRET_AAD,
                },
            )
            .map_err(|_| VynkorError::Auth("device store encryption failed".into()))?;
        let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    fn unseal(&self, enc: &[u8]) -> Result<String, VynkorError> {
        if enc.len() <= NONCE_LEN {
            return Err(VynkorError::Auth("corrupt device store entry".into()));
        }
        let (nonce_bytes, ct) = enc.split_at(NONCE_LEN);
        let nonce = Nonce::try_from(nonce_bytes)
            .map_err(|_| VynkorError::Auth("corrupt device store entry".into()))?;
        let cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(self.key));
        let pt = cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ct,
                    aad: SECRET_AAD,
                },
            )
            .map_err(|_| {
                // wrong master secret or tampered row — both mean "cannot trust"
                VynkorError::Auth(
                    "device store decrypt failed — was jwt_secret rotated? re-pair devices \
                     (rm <data_dir>/devices.json)"
                        .into(),
                )
            })?;
        String::from_utf8(pt).map_err(|_| VynkorError::Auth("bad secret encoding".into()))
    }

    fn lock_writes(&self) -> Result<(MutexGuard<'_, ()>, fs::File), VynkorError> {
        let guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.path.with_extension("lock"))?;
        file.lock()?;
        Ok((guard, file))
    }

    fn read_all(&self) -> Result<Vec<DeviceRecord>, VynkorError> {
        let rows = self.read_rows()?;
        // fail loud on the first undecryptable row — silently dropping rows
        // would turn revocation into a no-op for exactly the compromised case
        for row in &rows {
            self.unseal(&row.secret_enc)?;
        }
        Ok(rows)
    }

    /// rows without decrypting secrets: grants and status need no key, so a
    /// rotated jwt_secret or one bad row does not break every request
    fn read_rows(&self) -> Result<Vec<DeviceRecord>, VynkorError> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(VynkorError::Io(e)),
        };
        if raw.trim().is_empty() {
            return Ok(Vec::new());
        }
        serde_json::from_str(&raw).map_err(|e| VynkorError::Internal(e.to_string()))
    }

    /// the record alone (no secret), for per-request grant checks
    pub fn record(&self, device_id: &str) -> Result<Option<DeviceRecord>, VynkorError> {
        Ok(self
            .read_rows()?
            .into_iter()
            .find(|r| r.device_id == device_id))
    }

    fn write_all(&self, rows: &[DeviceRecord]) -> Result<(), VynkorError> {
        let json =
            serde_json::to_string_pretty(rows).map_err(|e| VynkorError::Internal(e.to_string()))?;
        write_private_atomic(&self.path, json.as_bytes())
    }

    /// Issue or rotate the credential for `device_id`. The plaintext secret is
    /// returned exactly once for the pair payload.
    ///
    /// `grants: None` keeps an existing row's grants (re-pair) and gives a new
    /// row `Preset::User`.
    pub fn issue(
        &self,
        device_id: &str,
        name: &str,
        ttl_secs: u64,
        grants: Option<&Grants>,
    ) -> Result<String, VynkorError> {
        self.issue_session(device_id, name, ttl_secs, grants, None)
    }

    pub(super) fn issue_session(
        &self,
        device_id: &str,
        name: &str,
        ttl_secs: u64,
        grants: Option<&Grants>,
        refresh: Option<&str>,
    ) -> Result<String, VynkorError> {
        let refresh_hash = refresh.map(|t| Sha256::digest(t).into());
        let now = now_secs();
        let secret_hex = random_device_secret_hex();
        let _guard = self.lock_writes()?;
        let mut rows = self.read_all()?;
        let enc = self.seal(&secret_hex)?;
        match rows.iter_mut().find(|r| r.device_id == device_id) {
            Some(row) => {
                // re-pair rotates: fresh secret, fresh expiry, un-revoked
                row.name = name.to_string();
                row.created_at = now;
                row.expires_at = now + ttl_secs;
                row.revoked = false;
                row.secret_enc = enc;
                row.refresh_hash = refresh_hash;
                if let Some(g) = grants {
                    row.grants = Some(grants::to_strings(g));
                }
            }
            None => rows.push(DeviceRecord {
                device_id: device_id.to_string(),
                name: name.to_string(),
                created_at: now,
                expires_at: now + ttl_secs,
                revoked: false,
                grants: Some(grants::to_strings(
                    &grants.cloned().unwrap_or_else(|| Preset::User.grants()),
                )),
                secret_enc: enc,
                refresh_hash,
            }),
        }
        self.write_all(&rows)?;
        // the id has a row again, which judges it from here on
        let mut removed = self.read_removed()?;
        if removed.remove(device_id).is_some() {
            self.write_removed(&removed)?;
        }
        Ok(secret_hex)
    }

    pub(super) fn rotate_refresh(
        &self,
        id: &str,
        token: &str,
        next: &str,
        ttl: u64,
    ) -> Result<(), VynkorError> {
        let denied = || VynkorError::PermissionDenied("invalid or expired session".into());
        if token.len() != 64 {
            return Err(denied());
        }
        let _guard = self.lock_writes()?;
        let mut rows = self.read_all()?;
        let now = now_secs();
        let row = rows
            .iter_mut()
            .find(|r| r.device_id == id)
            .ok_or_else(denied)?;
        if row.status(now) != DeviceStatus::Active
            || row.refresh_hash != Some(Sha256::digest(token).into())
            || self.unseal(&row.secret_enc).is_err()
        {
            return Err(denied());
        }
        row.refresh_hash = Some(Sha256::digest(next).into());
        row.expires_at = now + ttl;
        self.write_all(&rows)
    }

    pub fn get(&self, device_id: &str) -> Result<Option<(DeviceRecord, String)>, VynkorError> {
        let rows = self.read_all()?;
        Ok(rows
            .into_iter()
            .find(|r| r.device_id == device_id)
            .map(|row| {
                let secret = self
                    .unseal(&row.secret_enc)
                    .expect("read_all already verified decryptability");
                (row, secret)
            }))
    }

    pub fn list(&self) -> Result<Vec<DeviceRecord>, VynkorError> {
        self.read_all()
    }

    /// Every row whose secret still decrypts, plus how many do not (rotated
    /// `jwt_secret`, tampering). Unlike `list`, one bad row does not hide the
    /// rest; for a screen that must show what it can.
    pub fn list_readable(&self) -> Result<(Vec<DeviceRecord>, usize), VynkorError> {
        let rows = self.read_rows()?;
        let total = rows.len();
        let ok: Vec<DeviceRecord> = rows
            .into_iter()
            .filter(|r| self.unseal(&r.secret_enc).is_ok())
            .collect();
        let bad = total - ok.len();
        Ok((ok, bad))
    }

    pub fn set_revoked(&self, device_id: &str, revoked: bool) -> Result<bool, VynkorError> {
        let _guard = self.lock_writes()?;
        let mut rows = self.read_all()?;
        let mut changed = false;
        for row in rows.iter_mut().filter(|r| r.device_id == device_id) {
            row.revoked = revoked;
            if revoked {
                row.refresh_hash = None;
            }
            changed = true;
        }
        if changed {
            self.write_all(&rows)?;
        }
        Ok(changed)
    }

    /// Effective grants of a device, re-read from disk. `None` = no such device.
    pub fn grants(&self, device_id: &str) -> Result<Option<Grants>, VynkorError> {
        Ok(self.record(device_id)?.map(|r| record_grants(&r)))
    }

    /// Replace a device's grants. `false` = no such device.
    pub fn set_grants(&self, device_id: &str, new: &Grants) -> Result<bool, VynkorError> {
        let _guard = self.lock_writes()?;
        let mut rows = self.read_all()?;
        let mut changed = false;
        for row in rows.iter_mut().filter(|r| r.device_id == device_id) {
            row.grants = Some(grants::to_strings(new));
            changed = true;
        }
        if changed {
            self.write_all(&rows)?;
        }
        Ok(changed)
    }

    pub fn remove(&self, device_id: &str) -> Result<bool, VynkorError> {
        let _guard = self.lock_writes()?;
        let mut rows = self.read_all()?;
        let Some(at) = rows.iter().position(|r| r.device_id == device_id) else {
            return Ok(false);
        };
        let row = rows.remove(at);
        // before the row goes: a crash in between must not leave a JWT that
        // looks like it never belonged to a device
        let mut removed = self.read_removed()?;
        let now = now_secs();
        removed.retain(|_, expires_at| *expires_at > now);
        removed.insert(row.device_id, row.expires_at);
        self.write_removed(&removed)?;
        self.write_all(&rows)?;
        Ok(true)
    }

    /// `device_id` was removed and a JWT minted for it may still be valid.
    /// Without this a removed device's token reads as a plain, non-device one.
    pub fn was_removed(&self, device_id: &str) -> Result<bool, VynkorError> {
        Ok(self
            .read_removed()?
            .get(device_id)
            .is_some_and(|expires_at| *expires_at > now_secs()))
    }

    fn removed_path(&self) -> PathBuf {
        self.path.with_file_name(REMOVED_FILE)
    }

    fn read_removed(&self) -> Result<BTreeMap<String, u64>, VynkorError> {
        match fs::read_to_string(self.removed_path()) {
            Ok(raw) => serde_json::from_str(&raw).map_err(|e| VynkorError::Internal(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(VynkorError::Io(e)),
        }
    }

    fn write_removed(&self, removed: &BTreeMap<String, u64>) -> Result<(), VynkorError> {
        let json =
            serde_json::to_string(removed).map_err(|e| VynkorError::Internal(e.to_string()))?;
        write_private_atomic(&self.removed_path(), json.as_bytes())
    }

    /// The gate used by registration and WS upgrade: `Ok(Some(secret))` only
    /// for an active, unexpired credential. Missing → `Ok(None)`; revoked/
    /// expired → `Err`.
    pub fn active_secret(&self, device_id: &str) -> Result<Option<String>, VynkorError> {
        match self.get(device_id)? {
            None => Ok(None),
            Some((row, secret)) => match row.status(now_secs()) {
                DeviceStatus::Active => Ok(Some(secret)),
                DeviceStatus::Revoked => Err(VynkorError::Auth(format!(
                    "device '{device_id}' is revoked — re-pair to restore access"
                ))),
                DeviceStatus::Expired => Err(VynkorError::Auth(format!(
                    "device '{device_id}' credential expired — re-pair"
                ))),
            },
        }
    }
}

/// temp+rename so a crash mid-write can't shred existing rows; 0600 before
/// the data lands. shared by the device and ticket stores.
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), VynkorError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(VynkorError::Io)?;
    }
    let tmp = path.with_extension("json.tmp");
    {
        let file = fs::File::create(&tmp).map_err(VynkorError::Io)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(VynkorError::Io)?;
        }
        let mut w = file;
        w.write_all(bytes).map_err(VynkorError::Io)?;
        w.flush().map_err(VynkorError::Io)?;
    }
    fs::rename(&tmp, path).map_err(VynkorError::Io)?;
    Ok(())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 32 CSPRNG bytes as 64 lowercase hex chars.
pub fn random_device_secret_hex() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const MASTER: &str = "master-secret-master-secret-master!!";

    fn tmp_store() -> (tempfile::TempDir, DeviceStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceStore::new(dir.path(), MASTER);
        (dir, store)
    }

    /// Rows written by any earlier build must still decrypt: a vector computed
    /// independently (Python `cryptography`, HKDF-SHA256 + AES-256-GCM).
    #[test]
    fn unseal_known_answer_vector() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceStore::new(dir.path(), "kat-master-secret");
        let hex = "000102030405060708090a0b0cfda49a1ae5a6b459b55805391d99588344b6a48d4276a851cc88c84639c54f";
        let enc: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        assert_eq!(store.unseal(&enc).unwrap(), "00ff11ee22dd33cc");
        let resealed = store.seal("00ff11ee22dd33cc").unwrap();
        assert_eq!(store.unseal(&resealed).unwrap(), "00ff11ee22dd33cc");
    }

    #[test]
    fn list_readable_skips_rows_sealed_with_another_secret() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let store = DeviceStore::new(dir.path(), MASTER);
        store.issue("dev-new", "new", 3600, None).unwrap();
        DeviceStore::new(other.path(), "other-master-secret-other-master-secret")
            .issue("dev-old", "old", 3600, None)
            .unwrap();
        // splice the foreign row into the file by hand
        let read = |d: &Path| -> Vec<serde_json::Value> {
            serde_json::from_str(&fs::read_to_string(d.join(STORE_FILE)).unwrap()).unwrap()
        };
        let mut rows = read(dir.path());
        rows.extend(read(other.path()));
        fs::write(
            dir.path().join(STORE_FILE),
            serde_json::to_string(&rows).unwrap(),
        )
        .unwrap();
        assert!(store.list().is_err());
        let (rows, bad) = store.list_readable().unwrap();
        assert_eq!(bad, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].device_id, "dev-new");
    }

    #[test]
    fn issue_and_recover_round_trip() {
        let (_dir, store) = tmp_store();
        let secret = store.issue("dev-1", "phone", 3600, None).unwrap();
        assert_eq!(secret.len(), DEVICE_SECRET_HEX_LEN);

        let (row, recovered) = store.get("dev-1").unwrap().unwrap();
        assert_eq!(recovered, secret);
        assert_eq!(row.status(row.created_at), DeviceStatus::Active);
        assert_eq!(row.expires_at - row.created_at, 3600);
    }

    #[test]
    fn secrets_are_never_plaintext_on_disk() {
        let (_dir, store) = tmp_store();
        let secret = store.issue("dev-1", "phone", 60, None).unwrap();
        let raw = std::fs::read_to_string(store.path.clone()).unwrap();
        assert!(
            !raw.contains(&secret),
            "plaintext device_secret must not land in the store file"
        );
        assert!(!raw.contains(MASTER));
    }

    #[test]
    fn wrong_master_secret_cannot_decrypt() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = DeviceStore::new(dir.path(), MASTER);
            store.issue("dev-1", "phone", 60, None).unwrap();
        }
        let other = DeviceStore::new(dir.path(), "a-different-master-secret-that-is-long!!");
        assert!(other.get("dev-1").is_err());
        // and the gate fails closed
        assert!(other.active_secret("dev-1").is_err());
    }

    #[test]
    fn grants_readable_after_master_secret_rotation() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = DeviceStore::new(dir.path(), MASTER);
            store.issue("dev-1", "phone", 60, None).unwrap();
        }
        let other = DeviceStore::new(dir.path(), "a-different-master-secret-that-is-long!!");
        // secrets stay sealed, but the per-request grant check must not 500
        assert_eq!(other.record("dev-1").unwrap().unwrap().device_id, "dev-1");
        assert!(other.grants("dev-1").unwrap().is_some());
        assert!(other.record("nope").unwrap().is_none());
    }

    #[test]
    fn revoke_blocks_then_unrevoke_restores() {
        let (_dir, store) = tmp_store();
        store.issue("dev-1", "phone", 3600, None).unwrap();
        assert!(store.active_secret("dev-1").unwrap().is_some());

        assert!(store.set_revoked("dev-1", true).unwrap());
        let err = store.active_secret("dev-1").unwrap_err();
        assert!(err.to_string().contains("revoked"));

        assert!(store.set_revoked("dev-1", false).unwrap());
        assert!(store.active_secret("dev-1").unwrap().is_some());
    }

    #[test]
    fn expired_rows_are_rejected_like_revoked_ones() {
        let (_dir, store) = tmp_store();
        // pure lifecycle math first — no wall clock involved
        store.issue("dev-1", "phone", 60, None).unwrap();
        let (row, _) = store.get("dev-1").unwrap().unwrap();
        assert_eq!(row.status(0), DeviceStatus::Active);
        assert_eq!(row.status(u64::MAX), DeviceStatus::Expired);

        // gate-level: wait out a 1-second TTL
        store.issue("dev-2", "phone", 1, None).unwrap();
        std::thread::sleep(Duration::from_millis(1300));
        let err = store.active_secret("dev-2").unwrap_err();
        assert!(err.to_string().contains("expired"));
    }

    #[test]
    fn unknown_device_is_none_not_error() {
        let (_dir, store) = tmp_store();
        assert!(store.active_secret("ghost").unwrap().is_none());
    }

    #[test]
    fn remove_drops_the_row() {
        let (_dir, store) = tmp_store();
        store.issue("dev-1", "phone", 60, None).unwrap();
        assert!(store.remove("dev-1").unwrap());
        assert!(store.get("dev-1").unwrap().is_none());
        assert!(!store.remove("dev-1").unwrap());
    }

    #[test]
    fn reissue_rotates_secret_and_clears_revocation() {
        let (_dir, store) = tmp_store();
        let s1 = store.issue("dev-1", "phone", 60, None).unwrap();
        store.set_revoked("dev-1", true).unwrap();

        let s2 = store.issue("dev-1", "phone-2", 120, None).unwrap();
        assert_ne!(s1, s2, "re-pair must mint a fresh secret");
        let (row, secret) = store.get("dev-1").unwrap().unwrap();
        assert_eq!(secret, s2);
        assert_eq!(row.name, "phone-2");
        assert_eq!(row.status(row.created_at), DeviceStatus::Active);
    }

    #[test]
    fn multiple_rows_coexist() {
        let (_dir, store) = tmp_store();
        store.issue("dev-a", "a", 60, None).unwrap();
        store.issue("dev-b", "b", 60, None).unwrap();
        assert_eq!(store.list().unwrap().len(), 2);
        store.set_revoked("dev-a", true).unwrap();
        assert!(store.active_secret("dev-b").unwrap().is_some());
        assert!(store.active_secret("dev-a").is_err());
    }
}
