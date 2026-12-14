//! The v1 provider vault format shared by the owner CLI and Gongbu.
//! A fixed plaintext header authenticates both AEAD records. No values or
//! reference names appear in metadata, parse errors, Debug or Display.
use argon2::{Algorithm, Argon2, Block, Params, Version};
use chacha20poly1305::{AeadInPlace, KeyInit, XChaCha20Poly1305};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

pub const FILE_NAME: &str = "provider-keys.v1";
pub const SECRET_LIMIT: usize = 4096;
const MAX_FILE: usize = 1024 * 1024;
mod enclave;

// Both v1 headers contain a fixed prefix, creation time (BE seconds),
// migration flag, wrap parameters, wrap nonce and payload nonce. The
// passphrase parameters are a 16-byte salt. Touch ID uses the uncompressed
// ephemeral P-256 public key. Both AEAD records authenticate the full header.
const PREFIX: &[u8] = b"hubu-vault/v1\0passphrase\0argon2id-v19:m=65536,t=3,p=1\0";
const TOUCH_PREFIX: &[u8] =
    b"hubu-vault/v1\0touch-id\0p256-x963:hkdf-sha256:biometry-current-set\0";
const BLOB_NAME: &str = "provider-keys.v1.enclave";
const PEER_LEN: usize = 65;
const NONCE_LEN: usize = 24;
const WRAPPED_KEY: usize = 32 + 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnlockMethod {
    TouchId,
    Passphrase,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TouchIdPurpose {
    StackStart,
    ProviderKey,
}

impl UnlockMethod {
    fn prefix(self) -> &'static [u8] {
        match self {
            Self::Passphrase => PREFIX,
            Self::TouchId => TOUCH_PREFIX,
        }
    }

    fn header_len(self) -> usize {
        let params_len = match self {
            Self::Passphrase => 16,
            Self::TouchId => PEER_LEN,
        };
        self.prefix().len() + 9 + params_len + 2 * NONCE_LEN
    }
}

struct Header {
    method: UnlockMethod,
    bytes: Vec<u8>,
}

impl Header {
    fn read(file: &mut File) -> io::Result<Self> {
        let mut prefix = [0; PREFIX.len()];
        file.read_exact(&mut prefix)?;
        let method = if prefix == PREFIX {
            UnlockMethod::Passphrase
        } else if TOUCH_PREFIX.starts_with(&prefix) {
            UnlockMethod::TouchId
        } else {
            return Err(invalid());
        };
        let mut bytes = vec![0; method.header_len()];
        bytes[..prefix.len()].copy_from_slice(&prefix);
        file.read_exact(&mut bytes[prefix.len()..])?;
        if !bytes.starts_with(method.prefix())
            || bytes[method.prefix().len() + 8] > 1
            || file.metadata()?.len() < (bytes.len() + WRAPPED_KEY + 16) as u64
        {
            return Err(invalid());
        }
        Ok(Self { method, bytes })
    }

    fn new(method: UnlockMethod, created: Option<u64>, imported: bool) -> io::Result<Self> {
        let mut bytes = Vec::with_capacity(method.header_len());
        bytes.extend_from_slice(method.prefix());
        let created = created.unwrap_or(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| invalid())?
                .as_secs(),
        );
        bytes.extend_from_slice(&created.to_be_bytes());
        bytes.push(u8::from(imported));
        let start = bytes.len();
        bytes.resize(method.header_len(), 0);
        getrandom::fill(&mut bytes[start..]).map_err(|_| invalid())?;
        Ok(Self { method, bytes })
    }

    fn created(&self) -> u64 {
        let start = self.method.prefix().len();
        u64::from_be_bytes(self.bytes[start..start + 8].try_into().unwrap())
    }

    fn imported(&self) -> bool {
        self.bytes[self.method.prefix().len() + 8] == 1
    }

    fn params_range(&self) -> std::ops::Range<usize> {
        self.method.prefix().len() + 9..self.bytes.len() - 2 * NONCE_LEN
    }

    fn params(&self) -> &[u8] {
        &self.bytes[self.params_range()]
    }

    fn wrap_nonce(&self) -> &[u8] {
        &self.bytes[self.bytes.len() - 2 * NONCE_LEN..self.bytes.len() - NONCE_LEN]
    }

    fn payload_nonce(&self) -> &[u8] {
        &self.bytes[self.bytes.len() - NONCE_LEN..]
    }
}

// Keep only public material after authentication. Each save generates
// a fresh sender key while the stable blob allows atomic vault updates.
struct TouchIdWrap {
    blob: Vec<u8>,
    peer: enclave::Peer,
    recipient: enclave::Peer,
}

pub type Reference = (String, String);
pub type Bytes = Zeroizing<Vec<u8>>;
type Key = Zeroizing<[u8; 32]>;

#[derive(Default)]
pub struct Vault {
    entries: BTreeMap<Reference, Bytes>,
    created: Option<u64>,
    imported: bool,
    touch_id: Option<TouchIdWrap>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "vault_locked: invalid vault or unlock failed",
    )
}

fn derive(passphrase: &[u8], salt: &[u8]) -> io::Result<Key> {
    if passphrase.is_empty() || passphrase.len() > SECRET_LIMIT {
        return Err(invalid());
    }
    let params = Params::new(65536, 3, 1, Some(32)).map_err(|_| invalid())?;
    let mut memory = Zeroizing::new(vec![Block::default(); params.block_count()]);
    let mut key = Key::default();
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into_with_memory(passphrase, salt, &mut *key, &mut *memory)
        .map_err(|_| invalid())?;
    Ok(key)
}

fn cipher(key: &[u8]) -> io::Result<XChaCha20Poly1305> {
    XChaCha20Poly1305::new_from_slice(key).map_err(|_| invalid())
}

fn valid_entry((service, account): &Reference, key: &[u8]) -> bool {
    [service, account]
        .into_iter()
        .all(|part| !part.trim().is_empty() && part.len() <= 255 && !part.contains('\0'))
        && !key.is_empty()
        && key.len() <= SECRET_LIMIT
        && !key.iter().any(u8::is_ascii_control)
}

impl Vault {
    pub fn insert(&mut self, reference: Reference, key: Bytes) -> io::Result<()> {
        if !valid_entry(&reference, &key) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid provider reference or key",
            ));
        }
        self.entries.insert(reference, key);
        Ok(())
    }

    pub fn contains(&self, reference: &Reference) -> bool {
        self.entries.contains_key(reference)
    }

    pub fn mark_imported(&mut self) {
        self.imported = true;
    }

    pub fn into_entries(self) -> impl Iterator<Item = (Reference, Bytes)> {
        self.entries.into_iter()
    }

    /// Verify Touch ID before asking the owner for keys or reading Keychain.
    pub fn new_touch_id() -> io::Result<Self> {
        Self::provision(enclave::create, enclave::agree)
    }

    fn provision(
        create: impl FnOnce() -> io::Result<(Vec<u8>, enclave::Peer)>,
        agree: impl FnOnce(&[u8], &enclave::Peer, TouchIdPurpose) -> io::Result<(enclave::Peer, Key)>,
    ) -> io::Result<Self> {
        let (blob, peer) = create()?;
        let (recipient, _) = agree(&blob, &peer, TouchIdPurpose::ProviderKey)?;
        Ok(Self {
            touch_id: Some(TouchIdWrap {
                blob,
                peer,
                recipient,
            }),
            ..Self::default()
        })
    }

    pub fn open(dir: &Path, passphrase: &[u8]) -> io::Result<Self> {
        let (file, header) = read_vault(dir, UnlockMethod::Passphrase)?;
        let key = derive(passphrase, header.params())?;
        Self::decrypt(file, &header, &key)
    }

    pub fn open_touch_id(dir: &Path, purpose: TouchIdPurpose) -> io::Result<Self> {
        Self::unlock(dir, purpose, enclave::agree)
    }

    fn unlock(
        dir: &Path,
        purpose: TouchIdPurpose,
        agree: impl FnOnce(&[u8], &enclave::Peer, TouchIdPurpose) -> io::Result<(enclave::Peer, Key)>,
    ) -> io::Result<Self> {
        let (file, header) = read_vault(dir, UnlockMethod::TouchId)?;
        let blob = read_blob(dir)?;
        let peer = header.params().try_into().map_err(|_| invalid())?;
        let (recipient, key) = agree(&blob, &peer, purpose)?;
        let mut vault = Self::decrypt(file, &header, &key)?;
        vault.touch_id = Some(TouchIdWrap {
            blob,
            peer,
            recipient,
        });
        Ok(vault)
    }

    fn decrypt(mut file: File, header: &Header, key: &Key) -> io::Result<Self> {
        let mut wrapped = Bytes::new(vec![0; WRAPPED_KEY]);
        file.read_exact(&mut wrapped)?;
        let mut payload = Bytes::default();
        file.take(MAX_FILE as u64 + 1).read_to_end(&mut payload)?;
        if payload.len() > MAX_FILE - header.bytes.len() - WRAPPED_KEY {
            return Err(invalid());
        }
        cipher(&**key)?
            .decrypt_in_place(header.wrap_nonce().into(), &header.bytes, &mut *wrapped)
            .map_err(|_| invalid())?;
        cipher(&wrapped)?
            .decrypt_in_place(header.payload_nonce().into(), &header.bytes, &mut *payload)
            .map_err(|_| invalid())?;
        let mut vault = Self {
            created: Some(header.created()),
            imported: header.imported(),
            ..Self::default()
        };
        // Each entry has three u16-prefixed fields. Parse borrowed slices to
        // avoid intermediate plaintext allocations or value-bearing errors.
        let mut rest = payload.as_slice();
        while !rest.is_empty() {
            let service = std::str::from_utf8(field(&mut rest)?).map_err(|_| invalid())?;
            let account = std::str::from_utf8(field(&mut rest)?).map_err(|_| invalid())?;
            let reference = (service.to_owned(), account.to_owned());
            let secret = field(&mut rest)?;
            if !valid_entry(&reference, secret) || vault.entries.contains_key(&reference) {
                return Err(invalid());
            }
            vault.entries.insert(reference, Bytes::new(secret.to_vec()));
        }
        Ok(vault)
    }

    pub fn save(&self, dir: &Path, passphrase: &[u8]) -> io::Result<()> {
        if self.touch_id.is_some() {
            return Err(invalid());
        }
        self.check_destination(dir, UnlockMethod::Passphrase)?;
        let header = Header::new(UnlockMethod::Passphrase, self.created, self.imported)?;
        let key = derive(passphrase, header.params())?;
        self.encrypt(dir, &header, &key)
    }

    pub fn save_touch_id(&self, dir: &Path) -> io::Result<()> {
        self.save_wrapped(dir, enclave::wrap)
    }

    fn save_wrapped(
        &self,
        dir: &Path,
        encapsulate: impl FnOnce(&[u8], &enclave::Peer) -> io::Result<(enclave::Peer, Key)>,
    ) -> io::Result<()> {
        let wrap = self.touch_id.as_ref().ok_or_else(invalid)?;
        self.check_destination(dir, UnlockMethod::TouchId)?;
        let mut header = Header::new(UnlockMethod::TouchId, self.created, self.imported)?;
        let params = header.params_range();
        let (peer, key) = encapsulate(&wrap.blob, &wrap.recipient)?;
        header.bytes[params].copy_from_slice(&peer);
        self.encrypt(dir, &header, &key)
    }

    fn check_destination(&self, dir: &Path, method: UnlockMethod) -> io::Result<()> {
        check_directory(dir)?;
        if self.created.is_some() {
            let (_, original) = read_vault(dir, method)?;
            if let Some(wrap) = &self.touch_id {
                if original.params() != wrap.peer || read_blob(dir)? != wrap.blob {
                    return Err(invalid());
                }
            }
        } else if dir.join(FILE_NAME).try_exists()? || dir.join(BLOB_NAME).try_exists()? {
            return Err(invalid());
        }
        Ok(())
    }

    fn encrypt(&self, dir: &Path, header: &Header, key: &Key) -> io::Result<()> {
        // Reserve room for the tags before any sensitive bytes are appended.
        let mut wrapped = Bytes::new(Vec::with_capacity(WRAPPED_KEY));
        wrapped.resize(32, 0);
        getrandom::fill(&mut wrapped).map_err(|_| invalid())?;
        let mut payload = Bytes::new(Vec::with_capacity(MAX_FILE));
        for ((service, account), secret) in &self.entries {
            for field in [service.as_bytes(), account.as_bytes(), secret.as_slice()] {
                if header.bytes.len() + WRAPPED_KEY + payload.len() + 2 + field.len() + 16
                    > MAX_FILE
                {
                    return Err(invalid());
                }
                payload.extend_from_slice(&(field.len() as u16).to_be_bytes());
                payload.extend_from_slice(field);
            }
        }
        cipher(&wrapped)?
            .encrypt_in_place(header.payload_nonce().into(), &header.bytes, &mut *payload)
            .map_err(|_| invalid())?;
        cipher(&**key)?
            .encrypt_in_place(header.wrap_nonce().into(), &header.bytes, &mut *wrapped)
            .map_err(|_| invalid())?;
        let mut file = private_tempfile(dir)?;
        file.write_all(&header.bytes)?;
        file.write_all(&wrapped)?;
        file.write_all(&payload)?;
        file.as_file().sync_all()?;
        let destination = dir.join(FILE_NAME);
        if self.created.is_some() {
            file.persist(destination)?;
        } else {
            let blob_path = dir.join(BLOB_NAME);
            if let Some(wrap) = &self.touch_id {
                let mut blob = private_tempfile(dir)?;
                blob.write_all(&wrap.blob)?;
                blob.as_file().sync_all()?;
                blob.persist_noclobber(&blob_path)?;
            }
            if let Err(error) = file.persist_noclobber(destination) {
                if self.touch_id.is_some() {
                    let _ = fs::remove_file(blob_path);
                }
                return Err(error.into());
            }
        }
        File::open(dir)?.sync_all()
    }
}

fn private_tempfile(dir: &Path) -> io::Result<tempfile::NamedTempFile> {
    let file = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn field<'a>(rest: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let (len, data) = rest.split_first_chunk::<2>().ok_or_else(invalid)?;
    let (value, tail) = data
        .split_at_checked(u16::from_be_bytes(*len) as usize)
        .ok_or_else(invalid)?;
    *rest = tail;
    Ok(value)
}

fn check_directory(dir: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(dir)?;
    if !metadata.is_dir() {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid takes no arguments and has no preconditions.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
            return Err(invalid());
        }
    }
    Ok(())
}

fn checked_file(dir: &Path, name: &str, max: usize) -> io::Result<File> {
    check_directory(dir)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(dir.join(name))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || !(1..=max as u64).contains(&metadata.len()) {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid takes no arguments and has no preconditions.
        if metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o777 != 0o600
            || metadata.nlink() != 1
        {
            return Err(invalid());
        }
    }
    Ok(file)
}

fn read_blob(dir: &Path) -> io::Result<Vec<u8>> {
    let mut blob = Vec::new();
    checked_file(dir, BLOB_NAME, enclave::BLOB_LIMIT)?
        .take(enclave::BLOB_LIMIT as u64 + 1)
        .read_to_end(&mut blob)?;
    if !(1..=enclave::BLOB_LIMIT).contains(&blob.len()) {
        return Err(invalid());
    }
    Ok(blob)
}

fn read_vault(dir: &Path, expected: UnlockMethod) -> io::Result<(File, Header)> {
    let mut file = checked_file(dir, FILE_NAME, MAX_FILE)?;
    let header = Header::read(&mut file)?;
    if header.method != expected {
        return Err(invalid());
    }
    Ok((file, header))
}

fn inspect(dir: &Path) -> io::Result<Header> {
    let header = Header::read(&mut checked_file(dir, FILE_NAME, MAX_FILE)?)?;
    if header.method == UnlockMethod::TouchId {
        checked_file(dir, BLOB_NAME, enclave::BLOB_LIMIT)?;
    }
    Ok(header)
}

/// Inspect public metadata only. This is advisory until the vault authenticates.
pub fn unlock_method(dir: &Path) -> io::Result<UnlockMethod> {
    Ok(inspect(dir)?.method)
}

/// Inspect public metadata only. This is advisory until the vault authenticates.
pub fn was_imported(dir: &Path) -> io::Result<bool> {
    Ok(inspect(dir)?.imported())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use zeroize::ZeroizeOnDrop;

    const SALT: usize = PREFIX.len() + 8 + 1;
    const HEADER: usize = SALT + 16 + 24 + 24;

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn passphrase_round_trip_rotation_and_canary_secrecy() {
        fn zeroized<T: ZeroizeOnDrop>() {}
        zeroized::<Key>();
        zeroized::<Bytes>();
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        let passphrase = b"test passphrase";
        let reference = ("fixture-service".into(), "fixture-account".into());
        let mut vault = Vault::default();
        vault
            .insert(reference.clone(), Bytes::new(b"key-canary".to_vec()))
            .unwrap();
        vault
            .insert(
                ("fixture".into(), "other".into()),
                Bytes::new(b"another-canary".to_vec()),
            )
            .unwrap();
        vault.mark_imported();
        vault.save(dir.path(), passphrase).unwrap();
        assert!(was_imported(dir.path()).unwrap());
        assert_eq!(unlock_method(dir.path()).unwrap(), UnlockMethod::Passphrase);
        assert!(
            Vault::unlock(dir.path(), TouchIdPurpose::ProviderKey, |_, _, _| panic!(
                "wrong mode reached agreement"
            ))
            .is_err()
        );
        assert!(Vault::provision(fixture_key, fixture_agree)
            .unwrap()
            .save_touch_id(dir.path())
            .is_err());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let first = fs::read(&path).unwrap();
        for canary in [
            passphrase.as_slice(),
            b"key-canary",
            b"another-canary",
            b"fixture-service",
            b"fixture-account",
        ] {
            assert!(!first.windows(canary.len()).any(|w| w == canary));
        }
        let mut opened = Vault::open(dir.path(), passphrase).unwrap();
        assert!(opened.save_touch_id(dir.path()).is_err());
        assert_eq!(opened.entries[&reference].as_slice(), b"key-canary");
        opened
            .insert(reference.clone(), Bytes::new(b"replacement".to_vec()))
            .unwrap();
        opened.save(dir.path(), passphrase).unwrap();
        let second = fs::read(&path).unwrap();
        assert_eq!(&first[..SALT], &second[..SALT]);
        assert_ne!(&first[SALT..HEADER], &second[SALT..HEADER]);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        let reopened = Vault::open(dir.path(), passphrase).unwrap();
        assert_eq!(reopened.entries.len(), 2);
        assert_eq!(reopened.entries[&reference].as_slice(), b"replacement");
        assert!(opened.save(dir.path(), b"").is_err());
        assert_eq!(fs::read(&path).unwrap(), second);
    }

    #[test]
    fn passphrase_header_wrap_and_payload_are_authenticated() {
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        Vault::default().save(dir.path(), b"fixture").unwrap();
        let bytes = fs::read(&path).unwrap();
        let error = Vault::open(dir.path(), b"wrong-secret").err().unwrap();
        assert!(!error.to_string().contains("wrong-secret"));
        for offset in [0, SALT - 1, HEADER, HEADER + WRAPPED_KEY] {
            let mut forged = bytes.clone();
            forged[offset] ^= 1;
            fs::write(&path, forged).unwrap();
            assert!(Vault::open(dir.path(), b"fixture").is_err());
        }
        fs::write(&path, &bytes[..HEADER]).unwrap();
        assert!(was_imported(dir.path()).is_err());
    }

    #[test]
    fn refuse_unsafe_metadata_and_invalid_values() {
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        symlink("/dev/null", &path).unwrap();
        assert!(was_imported(dir.path()).is_err());
        let mut vault = Vault::default();
        for key in [vec![], vec![1], vec![b'x'; SECRET_LIMIT + 1]] {
            assert!(vault
                .insert(("service".into(), "account".into()), Bytes::new(key))
                .is_err());
        }
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(vault.save(dir.path(), b"passphrase").is_err());
    }

    // The fixture replaces only key agreement. The production format,
    // authenticated records, I/O and update path are used unchanged.
    fn fixture_key() -> io::Result<(Vec<u8>, enclave::Peer)> {
        Ok((b"opaque".to_vec(), [4; PEER_LEN]))
    }

    fn fixture_agree(
        blob: &[u8],
        peer: &enclave::Peer,
        _: TouchIdPurpose,
    ) -> io::Result<(enclave::Peer, Key)> {
        if blob != b"opaque" {
            return Err(invalid());
        }
        Ok(([8; PEER_LEN], Key::new([peer[1]; 32])))
    }

    fn encapsulate(
        sender: u8,
    ) -> impl FnOnce(&[u8], &enclave::Peer) -> io::Result<(enclave::Peer, Key)> {
        move |blob, recipient| {
            assert_eq!(blob, b"opaque");
            assert_eq!(recipient, &[8; PEER_LEN]);
            let mut peer = [4; PEER_LEN];
            peer[1] = sender;
            Ok((peer, Key::new([sender; 32])))
        }
    }

    #[test]
    fn touch_id_verifies_before_writing_and_reuses_one_unlock_for_update() {
        let dir = private_dir();
        let dir = dir.path();
        let path = dir.join(FILE_NAME);
        let blob = dir.join(BLOB_NAME);
        assert!(Vault::default().save_touch_id(dir).is_err());
        assert!(Vault::provision(fixture_key, |_, _, purpose| {
            assert_eq!(purpose, TouchIdPurpose::ProviderKey);
            Err(invalid())
        })
        .is_err());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
        let mut vault = Vault::provision(fixture_key, fixture_agree).unwrap();
        let reference = ("service-canary".into(), "account-canary".into());
        vault
            .insert(reference.clone(), Bytes::new(b"key-canary".to_vec()))
            .unwrap();
        assert!(vault.save(dir, b"downgrade").is_err());
        vault.save_wrapped(dir, encapsulate(7)).unwrap();
        assert_eq!(unlock_method(dir).unwrap(), UnlockMethod::TouchId);
        assert!(!was_imported(dir).unwrap());
        assert!(Vault::open(dir, b"downgrade").is_err());
        assert!(Vault::default().save(dir, b"downgrade").is_err());
        let first = fs::read(&path).unwrap();
        for file in [&path, &blob] {
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let bytes = fs::read(file).unwrap();
            for canary in [
                b"key-canary".as_slice(),
                b"service-canary",
                b"account-canary",
                &[7; 32],
            ] {
                assert!(!bytes.windows(canary.len()).any(|w| w == canary));
            }
        }
        let mut opened = Vault::unlock(dir, TouchIdPurpose::ProviderKey, fixture_agree).unwrap();
        assert_eq!(opened.entries[&reference].as_slice(), b"key-canary");
        opened
            .insert(reference.clone(), Bytes::new(b"replacement".to_vec()))
            .unwrap();
        opened.mark_imported();
        opened.save_wrapped(dir, encapsulate(9)).unwrap();
        assert!(was_imported(dir).unwrap());
        assert_eq!(fs::read(&blob).unwrap(), b"opaque");
        let second = fs::read(&path).unwrap();
        let header = UnlockMethod::TouchId.header_len();
        assert_eq!(
            first[..TOUCH_PREFIX.len() + 8],
            second[..TOUCH_PREFIX.len() + 8]
        );
        assert_ne!(
            first[header - 48 - PEER_LEN..header - 48],
            second[header - 48 - PEER_LEN..header - 48]
        );
        assert!(
            Vault::unlock(dir, TouchIdPurpose::StackStart, |_, _, _| Ok((
                [8; PEER_LEN],
                Key::new([7; 32])
            )))
            .is_err()
        );
        assert_ne!(first[header - 48..header], second[header - 48..header]);
        assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
        let startup = Vault::unlock(dir, TouchIdPurpose::StackStart, |b, p, purpose| {
            assert_eq!(purpose, TouchIdPurpose::StackStart);
            fixture_agree(b, p, purpose)
        })
        .unwrap();
        assert_eq!(startup.entries[&reference].as_slice(), b"replacement");
    }

    #[test]
    fn touch_id_denial_and_tampering_fail_closed() {
        let dir = private_dir();
        let dir = dir.path();
        let path = dir.join(FILE_NAME);
        let blob = dir.join(BLOB_NAME);
        Vault::provision(fixture_key, fixture_agree)
            .unwrap()
            .save_wrapped(dir, encapsulate(7))
            .unwrap();
        let purpose = TouchIdPurpose::StackStart;
        assert!(Vault::unlock(dir, purpose, |_, _, _| Err(invalid())).is_err());
        assert!(
            Vault::unlock(dir, purpose, |_, _, _| Ok(([8; PEER_LEN], Key::default()))).is_err()
        );
        #[cfg(not(target_os = "macos"))]
        assert!(Vault::open_touch_id(dir, purpose).is_err());

        let header = UnlockMethod::TouchId.header_len();
        let bytes = fs::read(&path).unwrap();
        for i in [
            0,
            TOUCH_PREFIX.len() - 1,
            TOUCH_PREFIX.len() + 8,
            TOUCH_PREFIX.len() + 9,
            header - 48,
            header - 24,
            header,
            header + WRAPPED_KEY,
        ] {
            let mut forged = bytes.clone();
            forged[i] ^= 1;
            fs::write(&path, forged).unwrap();
            assert!(Vault::unlock(dir, purpose, fixture_agree).is_err());
        }
        fs::write(&path, &bytes).unwrap();
        let opened = Vault::unlock(dir, purpose, fixture_agree).unwrap();
        fs::write(&blob, b"substituted").unwrap();
        assert!(Vault::unlock(dir, purpose, fixture_agree).is_err());
        assert!(opened.save_touch_id(dir).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::set_permissions(&blob, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(unlock_method(dir).is_err());
        fs::remove_file(&blob).unwrap();
        assert!(was_imported(dir).is_err());
        symlink(&path, &blob).unwrap();
        assert!(Vault::unlock(dir, purpose, |_, _, _| panic!(
            "unsafe blob reached agreement"
        ))
        .is_err());
    }
}
