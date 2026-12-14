use super::{io, Key, TouchIdPurpose, PEER_LEN};

pub(super) const BLOB_LIMIT: usize = 16 * 1024;
pub(super) type Peer = [u8; PEER_LEN];

fn locked() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "vault_locked: Touch ID unlock failed or Secure Enclave unavailable",
    )
}

#[cfg(not(target_os = "macos"))]
pub(super) fn create() -> io::Result<(Vec<u8>, Peer)> {
    Err(locked())
}

#[cfg(not(target_os = "macos"))]
pub(super) fn agree(_: &[u8], _: &Peer, _: TouchIdPurpose) -> io::Result<(Peer, Key)> {
    Err(locked())
}

#[cfg(not(target_os = "macos"))]
pub(super) fn wrap(_: &[u8], _: &Peer) -> io::Result<(Peer, Key)> {
    Err(locked())
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn hubu_enclave_create(blob: *mut u8, capacity: usize, peer: *mut u8) -> usize;
    fn hubu_enclave_agree(
        blob: *const u8,
        length: usize,
        peer: *const u8,
        purpose: i32,
        recipient: *mut u8,
        output: *mut u8,
    ) -> i32;
    fn hubu_enclave_wrap(
        blob: *const u8,
        length: usize,
        recipient: *const u8,
        peer: *mut u8,
        output: *mut u8,
    ) -> i32;
}

#[cfg(target_os = "macos")]
pub(super) fn create() -> io::Result<(Vec<u8>, Peer)> {
    let mut blob = vec![0; BLOB_LIMIT];
    let mut peer = [0; PEER_LEN];
    // SAFETY: Enclave.swift writes at most capacity and 65 bytes respectively,
    // and does not retain either pointer.
    let len = unsafe { hubu_enclave_create(blob.as_mut_ptr(), blob.len(), peer.as_mut_ptr()) };
    if !(1..=blob.len()).contains(&len) {
        return Err(locked());
    }
    blob.truncate(len);
    Ok((blob, peer))
}

#[cfg(target_os = "macos")]
pub(super) fn agree(blob: &[u8], peer: &Peer, purpose: TouchIdPurpose) -> io::Result<(Peer, Key)> {
    let purpose = match purpose {
        TouchIdPurpose::StackStart => 1,
        TouchIdPurpose::ProviderKey => 2,
    };
    let mut recipient = [0; PEER_LEN];
    let mut key = Key::default();
    // SAFETY: Enclave.swift borrows inputs only for this call. Public key
    // buffers are 65 bytes and the HKDF output buffer is 32 bytes.
    let status = unsafe {
        hubu_enclave_agree(
            blob.as_ptr(),
            blob.len(),
            peer.as_ptr(),
            purpose,
            recipient.as_mut_ptr(),
            key.as_mut_ptr(),
        )
    };
    if status != 1 {
        return Err(locked());
    }
    Ok((recipient, key))
}

#[cfg(target_os = "macos")]
pub(super) fn wrap(blob: &[u8], recipient: &Peer) -> io::Result<(Peer, Key)> {
    let mut peer = [0; PEER_LEN];
    let mut key = Key::default();
    // SAFETY: Same borrowed buffers as agree, with the public keys reversed.
    let status = unsafe {
        hubu_enclave_wrap(
            blob.as_ptr(),
            blob.len(),
            recipient.as_ptr(),
            peer.as_mut_ptr(),
            key.as_mut_ptr(),
        )
    };
    if status != 1 {
        return Err(locked());
    }
    Ok((peer, key))
}

#[cfg(all(target_os = "macos", test))]
#[test]
fn synthetic_enclave_refuses_silent_agreement_and_rotates_senders() {
    // Neither operation permits UI. CI Macs may lack an enrolled enclave.
    if let Ok((blob, peer)) = create() {
        let mut recipient = [0; PEER_LEN];
        let mut key = Key::default();
        // SAFETY: Same buffers as agree. Purpose zero only runs the silent preflight.
        let status = unsafe {
            hubu_enclave_agree(
                blob.as_ptr(),
                blob.len(),
                peer.as_ptr(),
                0,
                recipient.as_mut_ptr(),
                key.as_mut_ptr(),
            )
        };
        assert_eq!(status, 2);
        assert!(key.iter().all(|byte| *byte == 0));

        // Use the synthetic challenge public key as an independent recipient.
        // Encapsulation needs no private operation and never prompts.
        let (sender, first) = wrap(&blob, &peer).unwrap();
        let (other, second) = wrap(&blob, &peer).unwrap();
        assert_ne!(sender, other);
        assert!(first != second);
        assert!(wrap(&blob, &[0; PEER_LEN]).is_err());
    }
}
