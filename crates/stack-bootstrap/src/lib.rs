//! Wire contract shared by the launcher and its two children. No service code.
//! One frame: magic, recipient, run ID, secret/hash, Ed25519
//! seed/public key, optional Gongbu-only passphrase, then EOF. No serde diagnostics containing secret bytes.
pub mod grant;

use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const VERSION: &[u8] = b"hubu-bootstrap/v1";
const HUBU: u8 = 1;
const GONGBU: u8 = 2;
const GONGBU_PASSPHRASE: u8 = 3;
const PASSPHRASE_LIMIT: usize = 4096;
type Passphrase = Zeroizing<Vec<u8>>;

/// Apply before acquiring any vault or bootstrap material. Lower both limits
/// so a descendant cannot re-enable core dumps.
#[cfg(unix)]
pub fn disable_core_dumps() -> io::Result<()> {
    let limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limits is a valid rlimit for this process.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limits) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn disable_core_dumps() -> io::Result<()> {
    Err(io::Error::other(
        "cannot disable core dumps on this platform",
    ))
}

type Secret = Zeroizing<[u8; 32]>;

pub struct Hubu {
    pub run_id: [u8; 16],
    executor_hash: Secret,
    pub signing_seed: Secret,
}

pub struct Gongbu {
    pub run_id: [u8; 16],
    executor_secret: Secret,
    pub verify_key: [u8; 32],
    pub passphrase: Option<Passphrase>,
}

/// Only one literal loopback socket may receive the executor credential.
/// Parse the raw authority before URL normalization or hostname resolution.
pub fn executor_socket(endpoint: &str) -> Option<std::net::SocketAddr> {
    let origin = endpoint.strip_prefix("http://")?;
    let authority = origin.strip_suffix('/').unwrap_or(origin);
    if authority.contains('%') {
        return None; // No scoped IPv6 addresses or escaped hosts.
    }
    let address = authority
        .parse::<std::net::SocketAddr>()
        .or_else(|_| format!("{authority}:80").parse())
        .ok()?;
    address.ip().is_loopback().then_some(address)
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "bootstrap_invalid: report to the owner and restart the stack together",
    )
}

fn random(bytes: &mut [u8]) -> io::Result<()> {
    getrandom::fill(bytes).map_err(|_| invalid())
}

/// Generate fresh material for exactly one pair of services.
pub fn generate() -> io::Result<(Hubu, Gongbu)> {
    let mut run_id = [0; 16];
    let mut executor_secret = Secret::default();
    let mut signing_seed = Secret::default();
    random(&mut run_id)?;
    random(&mut *executor_secret)?;
    random(&mut *signing_seed)?;
    let signer = Ed25519KeyPair::from_seed_unchecked(&*signing_seed).map_err(|_| invalid())?;
    let verify_key = signer
        .public_key()
        .as_ref()
        .try_into()
        .map_err(|_| invalid())?;
    let executor_hash = Secret::new(Sha256::digest(executor_secret.as_slice()).into());
    Ok((
        Hubu {
            run_id,
            executor_hash,
            signing_seed,
        },
        Gongbu {
            run_id,
            executor_secret,
            verify_key,
            passphrase: None,
        },
    ))
}

impl Hubu {
    /// A lowercase hexadecimal encoding keeps the binary secret out of HTTP parsing.
    pub fn accepts(&self, value: &str) -> bool {
        if value.len() != 64 {
            return false;
        }
        let mut secret = Secret::default();
        for (out, pair) in secret.iter_mut().zip(value.as_bytes().chunks_exact(2)) {
            let digit = |c| match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' => Some(c - b'a' + 10),
                _ => None,
            };
            let (Some(high), Some(low)) = (digit(pair[0]), digit(pair[1])) else {
                return false;
            };
            *out = high << 4 | low;
        }
        bool::from(
            self.executor_hash
                .as_slice()
                .ct_eq(&Sha256::digest(secret.as_slice())),
        )
    }

    pub fn write(&self, writer: impl Write) -> io::Result<()> {
        write_frame(
            writer,
            HUBU,
            &self.run_id,
            &self.executor_hash,
            &self.signing_seed,
        )
    }

    pub fn from_stdin() -> io::Result<Self> {
        let Frame {
            run_id,
            credential: executor_hash,
            key: signing_seed,
            ..
        } = read_frame(pipe()?, HUBU)?;
        Ok(Self {
            run_id,
            executor_hash,
            signing_seed,
        })
    }
}

impl Gongbu {
    pub fn executor_token(&self) -> Zeroizing<String> {
        use std::fmt::Write;
        let mut token = Zeroizing::new(String::with_capacity(64));
        for byte in self.executor_secret.iter() {
            write!(&mut *token, "{byte:02x}").expect("write to string");
        }
        token
    }

    pub fn write(&self, mut writer: impl Write) -> io::Result<()> {
        let role = match &self.passphrase {
            Some(value) if value.is_empty() || value.len() > PASSPHRASE_LIMIT => {
                return Err(invalid())
            }
            Some(_) => GONGBU_PASSPHRASE,
            None => GONGBU,
        };
        write_frame(
            &mut writer,
            role,
            &self.run_id,
            &self.executor_secret,
            &self.verify_key,
        )?;
        if let Some(value) = &self.passphrase {
            writer.write_all(&(value.len() as u16).to_be_bytes())?;
            writer.write_all(value)?;
            writer.flush()?;
        }
        Ok(())
    }

    pub fn from_stdin() -> io::Result<Self> {
        let Frame {
            run_id,
            credential: executor_secret,
            key: verify_key,
            passphrase,
        } = read_frame(pipe()?, GONGBU)?;
        Ok(Self {
            run_id,
            executor_secret,
            verify_key: *verify_key,
            passphrase,
        })
    }
}

fn write_frame(
    mut writer: impl Write,
    role: u8,
    id: &[u8; 16],
    credential: &[u8; 32],
    key: &[u8; 32],
) -> io::Result<()> {
    for bytes in [VERSION, &[role], id, credential, key] {
        writer.write_all(bytes)?;
    }
    writer.flush()
}

#[cfg(unix)]
struct StartupPipe {
    file: std::fs::File,
    deadline: std::time::Instant,
}

#[cfg(unix)]
impl Read for StartupPipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        use std::os::fd::AsRawFd;
        // Refuse a missing message or a writer that never terminates the frame.
        let remaining = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        let mut fd = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is valid for the call and the one-element array is writable.
        if unsafe { libc::poll(&mut fd, 1, remaining.as_millis() as i32) } <= 0 {
            return Err(invalid());
        }
        self.file.read(buffer)
    }
}

#[cfg(unix)]
fn pipe() -> io::Result<StartupPipe> {
    use std::os::{
        fd::{AsFd, AsRawFd},
        unix::fs::FileTypeExt,
    };
    // Duplicate the pipe before replacing stdin with /dev/null. This avoids
    // leaving fd 0 free for an unrelated socket or file opened by the service.
    let stdin = io::stdin();
    let file = std::fs::File::from(stdin.as_fd().try_clone_to_owned().map_err(|_| invalid())?);
    if !file
        .metadata()
        .map_err(|_| invalid())?
        .file_type()
        .is_fifo()
    {
        return Err(invalid());
    }
    let null = std::fs::File::open("/dev/null").map_err(|_| invalid())?;
    // SAFETY: the source descriptor is held by null and fd 0 is stdin.
    if unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) } == -1 {
        return Err(invalid());
    }
    Ok(StartupPipe {
        file,
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
    })
}

#[cfg(not(unix))]
fn pipe() -> io::Result<std::fs::File> {
    Err(invalid())
}

struct Frame {
    run_id: [u8; 16],
    credential: Secret,
    key: Secret,
    passphrase: Option<Passphrase>,
}

fn read_frame(mut reader: impl Read, role: u8) -> io::Result<Frame> {
    let mut magic = [0; VERSION.len()];
    let mut recipient = [0];
    let mut run_id = [0; 16];
    let mut credential = Secret::default();
    let mut key = Secret::default();
    for field in [
        &mut magic[..],
        &mut recipient,
        &mut run_id,
        &mut *credential,
        &mut *key,
    ] {
        reader.read_exact(field).map_err(|_| invalid())?;
    }
    if magic != VERSION
        || (recipient != [role] && !(role == GONGBU && recipient == [GONGBU_PASSPHRASE]))
        || run_id == [0; 16]
        || *credential == [0; 32]
        || *key == [0; 32]
    {
        return Err(invalid());
    }
    let passphrase = if recipient == [GONGBU_PASSPHRASE] {
        let mut len = [0; 2];
        reader.read_exact(&mut len).map_err(|_| invalid())?;
        let len = usize::from(u16::from_be_bytes(len));
        if !(1..=PASSPHRASE_LIMIT).contains(&len) {
            return Err(invalid());
        }
        let mut value = Passphrase::new(vec![0; len]);
        reader.read_exact(&mut value).map_err(|_| invalid())?;
        Some(value)
    } else {
        None
    };
    if reader.read(&mut [0]).map_err(|_| invalid())? != 0 {
        return Err(invalid());
    }
    Ok(Frame {
        run_id,
        credential,
        key,
        passphrase,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executor_origin_identifies_one_literal_loopback_socket() {
        for (origin, address) in [
            ("http://127.0.0.1", "127.0.0.1:80"),
            ("http://127.0.0.2:8787/", "127.0.0.2:8787"),
            ("http://[::1]", "[::1]:80"),
            ("http://[::1]:8787", "[::1]:8787"),
        ] {
            assert_eq!(executor_socket(origin), Some(address.parse().unwrap()));
        }
        for origin in [
            "http://localhost:8787",
            "http://LOCALHOST",
            "http://127.1",
            "http://2130706433",
            "http://127.0.0.1.example",
            "http://192.0.2.1",
            "http://[::1%1]",
            "http://user@127.0.0.1",
            "http://127.0.0.1/path",
            "http://127.0.0.1?query",
            "https://127.0.0.1",
        ] {
            assert_eq!(executor_socket(origin), None, "{origin}");
        }
    }

    #[test]
    fn frames_are_exact_and_role_bound() {
        let (hubu, gongbu) = generate().unwrap();
        let mut first = Vec::new();
        let mut second = Vec::new();
        hubu.write(&mut first).unwrap();
        gongbu.write(&mut second).unwrap();
        for (frame, role) in [(&first, HUBU), (&second, GONGBU)] {
            let Frame {
                run_id: id,
                credential,
                key,
                passphrase,
            } = read_frame(frame.as_slice(), role).unwrap();
            assert!(passphrase.is_none());
            assert_eq!(id, hubu.run_id);
            assert!(!credential.iter().all(|&b| b == 0));
            assert!(!key.iter().all(|&b| b == 0));
            assert!(read_frame(frame.as_slice(), 3 - role).is_err());
            for n in 0..frame.len() {
                assert!(read_frame(&frame[..n], role).is_err());
            }
            let mut wrong = frame.clone();
            wrong[0] ^= 1;
            assert!(read_frame(wrong.as_slice(), role).is_err());
            assert!(read_frame(
                [frame.as_slice(), frame.as_slice()].concat().as_slice(),
                role
            )
            .is_err());
        }
        assert!(!first
            .windows(32)
            .any(|w| w == gongbu.executor_secret.as_slice()));
        assert!(!second
            .windows(32)
            .any(|w| w == hubu.signing_seed.as_slice()));
    }

    #[test]
    fn passphrase_is_bounded_and_gongbu_only() {
        let (_, mut gongbu) = generate().unwrap();
        let value = b"fixture passphrase";
        gongbu.passphrase = Some(Passphrase::new(value.to_vec()));
        let mut frame = Vec::new();
        gongbu.write(&mut frame).unwrap();
        assert!(read_frame(&frame[..], HUBU).is_err());
        let decoded = read_frame(&frame[..], GONGBU).unwrap();
        assert_eq!(&**decoded.passphrase.as_ref().unwrap(), value);
        for n in 0..frame.len() {
            assert!(read_frame(&frame[..n], GONGBU).is_err());
        }
        frame.push(0);
        assert!(read_frame(&frame[..], GONGBU).is_err());
        for n in [0, PASSPHRASE_LIMIT + 1] {
            gongbu.passphrase = Some(Passphrase::new(vec![1; n]));
            assert!(gongbu.write(Vec::new()).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn core_dumps_are_disabled() {
        if std::env::var_os("HUBU_TEST_CORE_CHILD").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .env("HUBU_TEST_CORE_CHILD", "1")
                .args(["--exact", "tests::core_dumps_are_disabled"])
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        disable_core_dumps().unwrap();
        let mut limits = libc::rlimit {
            rlim_cur: 1,
            rlim_max: 1,
        };
        // SAFETY: limits is a writable rlimit.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut limits) },
            0
        );
        assert_eq!((limits.rlim_cur, limits.rlim_max), (0, 0));
    }

    #[test]
    fn rotation_revokes_the_previous_executor() {
        let (hubu, gongbu) = generate().unwrap();
        let (next, new_gongbu) = generate().unwrap();
        let token = gongbu.executor_token();
        assert!(hubu.accepts(&token));
        assert!(!hubu.accepts(&token[..63]));
        assert!(!hubu.accepts(&"z".repeat(64)));
        assert!(!next.accepts(&token));
        assert!(next.accepts(&new_gongbu.executor_token()));
        assert_ne!(hubu.run_id, next.run_id);
        assert_ne!(gongbu.verify_key, new_gongbu.verify_key);
    }
}
