//! Owner-only, interactive provider key setup. Never take a key, a passphrase,
//! or a file containing either from an argument or environment variable.
use super::*;
use provider_vault::{
    Bytes, Reference, TouchIdPurpose, UnlockMethod, Vault, FILE_NAME, SECRET_LIMIT,
};

pub(crate) fn command(mut args: Vec<String>, hubu_home: &Path) -> Result<()> {
    if take_help(&mut args) {
        println!("Store a provider key under a credentials.toml opaque alias\n\nUsage:\n  hubu provider-key set ALIAS [--passphrase] [--profile ABSOLUTE_DIR]\n  hubu provider-key import [--passphrase] [--profile ABSOLUTE_DIR]\n\nNew macOS vaults use Touch ID. Use --passphrase at creation to choose a passphrase vault instead. Existing vaults keep their unlock method. Enter secrets only at the private terminal prompts. Import copies the configured provider items from macOS Keychain once. It never deletes them.");
        return Ok(());
    }
    let passphrase_requested = take_flag(&mut args, "--passphrase");
    let profile = take_profile(&mut args, hubu_home)?;
    let alias = match args.as_slice() {
        [cmd, alias] if cmd == "set" => Some(alias),
        [cmd] if cmd == "import" && cfg!(target_os="macos") => None,
        [cmd] if cmd == "import" => bail!("Keychain import requires macOS. Use hubu provider-key set instead."),
        _ => bail!("use hubu provider-key set ALIAS or hubu provider-key import. Never pass a key on the command line."),
    };
    let _lock = lifecycle::acquire_lifecycle_lock(&profile)?;
    lifecycle::ensure_profile_stopped(&profile)?;
    let credentials: CredentialsSource =
        toml::from_str(&fs::read_to_string(profile.join("credentials.toml"))?)
            .map_err(|_| anyhow!("invalid credentials.toml"))?;
    store(
        &profile,
        &credentials,
        alias,
        passphrase_requested,
        prompt,
        import_key,
    )?;
    println!("Provider vault saved. Start the stack with the owner present.");
    if alias.is_none() {
        println!("Delete the listed Keychain items. Rotate previously readable keys at the provider and update the vault with hubu provider-key set. Rotate the old Hubu owner bearer too.");
    }
    Ok(())
}

// Both operations hold the profile lifecycle lock. An interrupted upgrade
// may already have saved its vault. Authenticate it and check every reference
// before resuming without reading Keychain a second time.
#[cfg(unix)]
pub(super) fn upgrade(
    profile: &Path,
    credentials: &CredentialsSource,
    passphrase: bool,
) -> Result<()> {
    let dir = profile.join("state/vault");
    if existing_method(&dir)?.is_none() {
        if !cfg!(target_os = "macos") {
            bail!("Keychain import requires macOS. Set each alias with hubu provider-key set --passphrase first.");
        }
        store(profile, credentials, None, passphrase, prompt, import_key)?;
        println!(
            "Provider vault saved. Keep the listed Keychain items until installation succeeds."
        );
        return Ok(());
    }
    verify_existing(&dir, credentials, passphrase, prompt)
}

#[cfg(unix)]
fn verify_existing(
    dir: &Path,
    credentials: &CredentialsSource,
    passphrase: bool,
    prompt: impl Fn(&str) -> Result<Bytes>,
) -> Result<()> {
    let references = select(credentials, None)?;
    stack_bootstrap::disable_core_dumps()?;
    let method = provider_vault::unlock_method(dir)?;
    if passphrase != (method == UnlockMethod::Passphrase) {
        bail!("the selected upgrade mode differs from the existing vault. Use --passphrase only for a passphrase vault");
    }
    let (vault, _) = unlock_for_update(dir, Some(method), passphrase, prompt)?;
    for (name, reference) in references {
        if !vault.contains(&reference) {
            bail!("existing vault is missing {name:?}. Use hubu provider-key set for missing keys before retrying.");
        }
        eprintln!("Verified existing provider reference {name:?}");
    }
    Ok(())
}

fn store(
    profile: &Path,
    credentials: &CredentialsSource,
    alias: Option<&String>,
    passphrase_requested: bool,
    prompt: impl Fn(&str) -> Result<Bytes>,
    import_key: impl Fn(&Reference) -> Result<Bytes>,
) -> Result<()> {
    let references = select(credentials, alias)?;
    let dir = profile.join("state/vault");
    let existing = existing_method(&dir)?;
    let exists = existing.is_some();
    if exists && alias.is_none() && provider_vault::was_imported(&dir)? {
        bail!("Keychain was already imported. To replace one key, use hubu provider-key set.");
    }
    stack_bootstrap::disable_core_dumps()?;
    for (name, (service, account)) in &references {
        eprintln!("Provider reference {name:?}  service {service:?}  account {account:?}");
    }
    let (mut vault, passphrase) = unlock_for_update(&dir, existing, passphrase_requested, &prompt)?;
    for reference in references.into_values().collect::<BTreeSet<_>>() {
        let key = if alias.is_some() {
            prompt("Provider key: ")?
        } else {
            if vault.contains(&reference) {
                bail!("import would replace an existing key. Use hubu provider-key set instead.");
            }
            import_key(&reference)?
        };
        vault.insert(reference, key)?;
    }
    if alias.is_none() {
        vault.mark_imported();
    }
    create_secure_dir(&dir)?;
    match passphrase {
        Some(secret) => vault.save(&dir, &secret)?,
        None => vault.save_touch_id(&dir)?,
    }
    Ok(())
}

fn existing_method(dir: &Path) -> Result<Option<UnlockMethod>> {
    match fs::symlink_metadata(dir.join(FILE_NAME)) {
        Ok(_) => Ok(Some(provider_vault::unlock_method(dir)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn update_method(existing: Option<UnlockMethod>, passphrase: bool) -> Result<UnlockMethod> {
    match (existing, passphrase) {
        (Some(UnlockMethod::TouchId), true) => {
            bail!("this vault requires Touch ID. Omit --passphrase")
        }
        (Some(method), _) => Ok(method),
        (None, true) => Ok(UnlockMethod::Passphrase),
        (None, false) if cfg!(target_os = "macos") => Ok(UnlockMethod::TouchId),
        (None, false) => {
            bail!("Touch ID requires macOS. Use --passphrase to create a passphrase vault")
        }
    }
}

// Authenticate before collecting provider keys. A refusal never selects a
// different unlock method or falls back to reading the Keychain.
fn unlock_for_update(
    dir: &Path,
    existing: Option<UnlockMethod>,
    passphrase_requested: bool,
    prompt: impl Fn(&str) -> Result<Bytes>,
) -> Result<(Vault, Option<Bytes>)> {
    match update_method(existing, passphrase_requested)? {
        UnlockMethod::TouchId => {
            let vault = if existing.is_some() {
                Vault::open_touch_id(dir, TouchIdPurpose::ProviderKey)?
            } else {
                Vault::new_touch_id().context("Touch ID unavailable or cancelled. To create a passphrase vault, explicitly use --passphrase")?
            };
            Ok((vault, None))
        }
        UnlockMethod::Passphrase => {
            let passphrase = prompt(if existing.is_some() {
                "Vault passphrase: "
            } else {
                "New vault passphrase: "
            })?;
            let vault = if existing.is_some() {
                Vault::open(dir, &passphrase)?
            } else {
                if prompt("Confirm vault passphrase: ")? != passphrase {
                    bail!("passphrases differ, no changes made");
                }
                Vault::default()
            };
            Ok((vault, Some(passphrase)))
        }
    }
}

fn select(
    credentials: &CredentialsSource,
    alias: Option<&String>,
) -> Result<BTreeMap<String, Reference>> {
    let mut entries = BTreeMap::new();
    for (name, reference) in &credentials.opaque {
        if matches!(name.as_str(), "gongbu_caller" | "gongbu_hubu")
            || alias.is_some_and(|wanted| wanted != name)
        {
            continue;
        }
        let (Some(service), Some(account)) = (&reference.service, &reference.account) else {
            bail!("missing provider service or account in credentials.toml");
        };
        if service == MANAGED_GONGBU_SECRET_SERVICE
            || [name, service, account]
                .iter()
                .any(|s| s.trim().is_empty() || s.len() > 255 || s.contains(char::is_control))
        {
            bail!("invalid provider alias, service or account");
        }
        if ["gongbu_caller", "gongbu_hubu"].iter().any(|key| {
            credentials.opaque.get(*key).is_some_and(|other| {
                other.service == reference.service && other.account == reference.account
            })
        }) {
            bail!("provider and service credentials must be distinct");
        }
        entries.insert(name.clone(), (service.clone(), account.clone()));
    }
    if entries.is_empty() || credentials.schema_version != SOURCE_SCHEMA_VERSION {
        bail!("configure the provider alias under [opaque.ALIAS] in credentials.toml first");
    }
    Ok(entries)
}

#[cfg(unix)]
pub(super) fn prompt(label: &str) -> Result<Bytes> {
    use std::{
        io::{IsTerminal, Read},
        os::fd::AsRawFd,
    };

    struct PrivateTerminal {
        tty: fs::File,
        original: libc::termios,
    }
    impl Drop for PrivateTerminal {
        fn drop(&mut self) {
            // SAFETY: the tty descriptor is still owned by this guard.
            unsafe { libc::tcsetattr(self.tty.as_raw_fd(), libc::TCSAFLUSH, &self.original) };
        }
    }

    let unavailable =
        || anyhow!("vault_locked: the owner must enter the passphrase or key at a terminal");
    if !std::io::stdin().is_terminal() {
        return Err(unavailable());
    }
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|_| unavailable())?;
    let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: original is writable, and initialized on success.
    if unsafe { libc::tcgetattr(tty.as_raw_fd(), original.as_mut_ptr()) } != 0 {
        return Err(unavailable());
    }
    // SAFETY: tcgetattr succeeded above.
    let mut guard = PrivateTerminal {
        tty,
        original: unsafe { original.assume_init() },
    };
    let mut private = guard.original;
    private.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG);
    private.c_cc[libc::VMIN] = 1;
    private.c_cc[libc::VTIME] = 0;
    // SAFETY: both the tty and the modified termios are live for this call.
    // Hide input *before* showing the prompt, including immediate paste.
    if unsafe { libc::tcsetattr(guard.tty.as_raw_fd(), libc::TCSAFLUSH, &private) } != 0 {
        return Err(unavailable());
    }
    guard.tty.write_all(label.as_bytes())?;
    guard.tty.flush()?;
    let mut input = Bytes::new(Vec::with_capacity(SECRET_LIMIT));
    let mut byte = zeroize::Zeroizing::new([0u8]);
    loop {
        guard
            .tty
            .read_exact(&mut *byte)
            .map_err(|_| unavailable())?;
        match byte[0] {
            b'\n' | b'\r' => break,
            3 | 4 => return Err(unavailable()),
            8 | 127 => {
                input.pop();
            }
            21 => input.clear(),
            n if n.is_ascii_control() || input.len() == SECRET_LIMIT => {
                bail!("vault_locked: invalid or oversized private input")
            }
            n => input.push(n),
        }
    }
    writeln!(guard.tty)?;
    if input.iter().all(u8::is_ascii_whitespace) || std::str::from_utf8(&input).is_err() {
        bail!("vault_locked: expected nonempty private input up to {SECRET_LIMIT} bytes");
    }
    Ok(input)
}

#[cfg(not(unix))]
pub(super) fn prompt(_: &str) -> Result<Bytes> {
    bail!("vault_locked: private terminal required")
}

fn import_key((service, account): &Reference) -> Result<Bytes> {
    use std::{io::Read, process::Stdio};
    let mut child = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut bytes = Bytes::new(Vec::with_capacity(SECRET_LIMIT + 3));
    let read = child
        .stdout
        .take()
        .expect("piped stdout")
        .take((SECRET_LIMIT + 3) as u64)
        .read_to_end(&mut bytes);
    let status = child.wait()?;
    if !status.success() || read.is_err() || bytes.len() > SECRET_LIMIT + 2 {
        bail!("Keychain import failed. No provider keys were saved.");
    }
    while bytes.last().is_some_and(|n| matches!(n, b'\r' | b'\n')) {
        bytes.pop();
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_and_existing_unlock_methods_do_not_downgrade() {
        use UnlockMethod::{Passphrase, TouchId};
        if cfg!(target_os = "macos") {
            assert_eq!(update_method(None, false).unwrap(), TouchId);
        } else {
            assert!(update_method(None, false).is_err());
        }
        assert_eq!(update_method(None, true).unwrap(), Passphrase);
        assert_eq!(update_method(Some(Passphrase), false).unwrap(), Passphrase);
        assert_eq!(update_method(Some(TouchId), false).unwrap(), TouchId);
        assert!(update_method(Some(TouchId), true).is_err());
    }

    #[test]
    fn import_excludes_service_credentials_and_reserved_aliases() {
        let credentials: CredentialsSource = toml::from_str(
            r#"schema_version = 1
[opaque.gongbu_hubu]
service = "legacy"
account = "service"
[opaque.bfl]
service = "bfl"
account = "image"
"#,
        )
        .unwrap();
        assert_eq!(select(&credentials, None).unwrap().len(), 1);
        assert!(select(&credentials, Some(&"gongbu_hubu".to_owned())).is_err());
        let mut collision = credentials.clone();
        collision
            .opaque
            .insert("another".into(), credentials.opaque["gongbu_hubu"].clone());
        assert!(select(&collision, None).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn upgrade_authenticates_existing_vault_and_requires_every_reference() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let dir = profile.join("state/vault");
        let credentials: CredentialsSource = toml::from_str(
            "schema_version = 1\n[opaque.alias]\nservice = 'test'\naccount = 'fixture'\n",
        )
        .unwrap();
        let passphrase = |_: &str| Ok(Bytes::new(b"synthetic passphrase".to_vec()));
        assert!(
            store(profile, &credentials, None, true, passphrase, |_| bail!(
                "cancelled"
            ))
            .is_err()
        );
        assert!(!dir.join(FILE_NAME).exists());
        store(profile, &credentials, None, true, passphrase, |reference| {
            assert_eq!(reference, &("test".into(), "fixture".into()));
            Ok(Bytes::new(b"synthetic provider".to_vec()))
        })
        .unwrap();
        assert!(provider_vault::was_imported(&dir).unwrap());
        let before = fs::read(dir.join(FILE_NAME)).unwrap();
        assert!(verify_existing(&dir, &credentials, true, |_| Ok(Bytes::new(
            b"wrong".to_vec()
        )))
        .is_err());
        assert!(verify_existing(&dir, &credentials, false, |_| panic!(
            "wrong method prompted"
        ))
        .is_err());
        verify_existing(&dir, &credentials, true, passphrase).unwrap();
        let mut changed = credentials;
        changed.opaque.get_mut("alias").unwrap().account = Some("missing".into());
        assert!(verify_existing(&dir, &changed, true, passphrase).is_err());
        assert_eq!(fs::read(dir.join(FILE_NAME)).unwrap(), before);
    }
}
