//! In-place migration of a stopped v0.3.1 managed stack.
use super::*;
use std::os::{
    fd::{AsRawFd, FromRawFd},
    unix::ffi::OsStrExt,
};

pub(super) fn command(mut args: Vec<String>) -> Result<()> {
    if take_help(&mut args) {
        println!("Upgrade a stopped managed v0.3.1 profile in place\n\nUsage:\n  hubu stack upgrade [--touch-id|--passphrase] --profile ABSOLUTE_DIR\n\nSandbox and disabled providers use the binaries beside this launcher. Omit both vault flags. For live providers run scripts/install-managed-stack.py --upgrade from the reviewed checkout to include the protected installation. It selects --touch-id on macOS by default. Add --passphrase for a passphrase vault. Never pass a secret as an argument.");
        return Ok(());
    }
    run(
        args,
        &env::current_exe()?.canonicalize()?,
        provider_key::upgrade,
    )
}

fn run(
    mut args: Vec<String>,
    renderer: &Path,
    import: impl FnOnce(&Path, &CredentialsSource, bool) -> Result<()>,
) -> Result<()> {
    let touch_id = take_flag(&mut args, "--touch-id");
    let passphrase = take_flag(&mut args, "--passphrase");
    if touch_id && passphrase {
        bail!("choose only one of --touch-id or --passphrase");
    }
    let profile = take_required_profile(&mut args)?;
    if !args.is_empty() {
        bail!("unexpected arguments. Never pass secrets on the command line");
    }
    migrate(
        &profile,
        renderer,
        touch_id || passphrase,
        |profile, credentials| import(profile, credentials, passphrase),
    )
}

fn migrate(
    profile: &Path,
    renderer: &Path,
    live: bool,
    import: impl FnOnce(&Path, &CredentialsSource) -> Result<()>,
) -> Result<()> {
    validate_safe_absolute(profile, "--profile")?;
    let retired = Retired::inspect(profile)?;
    for name in ["stack.toml", "credentials.toml", "providers.toml"] {
        if !fs::symlink_metadata(profile.join(name))?.is_file() {
            bail!("upgrade requires regular profile sources without symlinks");
        }
    }
    for name in [
        "runtime",
        "generated",
        "generated/generations",
        "state/vault",
        "state/vault/provider-keys.v1",
        "state/vault/provider-keys.v1.enclave",
    ] {
        match fs::symlink_metadata(profile.join(name)) {
            Ok(m) if m.is_symlink() => bail!("upgrade refuses a symlink at {name}"),
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    let _lock = lifecycle::acquire_lifecycle_lock(profile)?;
    lifecycle::ensure_profile_stopped(profile)?;
    let path = profile.join("stack.toml");
    let original = fs::read_to_string(&path)?;
    let stack: StackSource =
        toml::from_str(&original).map_err(|_| anyhow!("invalid stack.toml"))?;
    // A live topology may intentionally disable provider work. Preserve that
    // setting and still retire the owner-bearer copy without a vault.
    let provider_bytes = fs::read(profile.join("providers.toml"))?;
    let providers: ProvidersSource = toml::from_str(std::str::from_utf8(&provider_bytes)?)
        .map_err(|_| anyhow!("invalid providers.toml"))?;
    validate_stack_mode(&stack, &providers)?;
    if live != (providers.mode == Some(ProviderMode::Live)) {
        bail!("live providers require --touch-id or --passphrase. Omit both for sandbox or disabled providers");
    }
    let credential_bytes = fs::read(profile.join("credentials.toml"))?;
    let credentials: CredentialsSource = toml::from_str(std::str::from_utf8(&credential_bytes)?)
        .map_err(|_| anyhow!("invalid credentials.toml"))?;
    if stack.hubu.as_ref().and_then(|s| s.ownership) != Some(Ownership::Managed)
        || !uses_managed_gongbu_handoff(&stack, &credentials)
        || credentials.opaque.contains_key("gongbu_hubu")
    {
        bail!("upgrade requires managed Hubu and Gongbu with the managed caller. Review any external executor or credential overrides first");
    }
    let updated = update_binaries(&original, renderer, live)?;
    let manifest = prepare_generation(profile, renderer, live, updated.as_bytes())?.manifest;
    if manifest.source_digests["credentials.toml"] != digest(&credential_bytes)
        || manifest.source_digests["providers.toml"] != digest(&provider_bytes)
    {
        bail!("provider or credential settings changed during validation. Review the profile and retry");
    }
    if live {
        import(profile, &credentials)?;
    }

    // The owner may have spent time at a private prompt. Check the inputs
    // again before committing. A saved vault is reusable if a later step fails.
    lifecycle::ensure_profile_stopped(profile)?;
    if fs::read_to_string(&path)? != original
        || fs::read(profile.join("credentials.toml"))? != credential_bytes
        || digest(&fs::read(profile.join("providers.toml"))?)
            != manifest.source_digests["providers.toml"]
    {
        bail!("profile changed during upgrade. Review the sources and retry");
    }
    let generated = profile.join("generated");
    validate_manifest_integrity(&generated, &manifest)?;
    if original != updated {
        let mut temp = tempfile::NamedTempFile::new_in(profile)?;
        temp.write_all(updated.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(&path)?;
    }
    activate_manifest(&generated, &manifest)?;
    eprintln!("The v0.3.1 executor copy exposed the Hubu owner bearer. Rotate the owner bearer. Review doctor warnings and rotate previously readable provider keys.");
    if let Some(file) = retired {
        file.remove(profile)?;
        println!("Removed the retired Gongbu hubu-executor copy.");
    }
    println!("Selected generation {}", manifest.generation_id);
    if live {
        println!("Review and install this generation before starting the live stack.");
    } else {
        println!("Start the stack with this launcher and the same --profile.");
    }
    Ok(())
}

// Use the TOML parser's byte ranges so comments, formatting and unrelated
// settings survive, even if they contain a copy of an old binary path.
fn update_binaries(original: &str, renderer: &Path, live: bool) -> Result<String> {
    #[derive(Deserialize)]
    struct Source {
        binaries: BTreeMap<String, toml::Spanned<String>>,
    }
    let source: Source =
        toml::from_str(original).map_err(|_| anyhow!("invalid [binaries] in stack.toml"))?;
    let mut edits = Vec::new();
    for name in install::BINARIES {
        let key = name.replace('-', "_");
        let field = source
            .binaries
            .get(&key)
            .with_context(|| format!("missing binaries.{key}"))?;
        let path = if live {
            install::binary(name)
        } else {
            renderer.with_file_name(name)
        };
        let value = path.to_str().context("binary path is not UTF-8")?;
        if value != field.get_ref() {
            edits.push((field.span(), quote(value)));
        }
    }
    edits.sort_by_key(|(span, _)| span.start);
    let mut updated = original.to_owned();
    for (span, value) in edits.into_iter().rev() {
        updated.replace_range(span, &value);
    }
    Ok(updated)
}

// Pin the directory while the owner is at the prompt. Resolve each component
// relative to a real directory, and never open/read the bearer itself.
struct Retired {
    dir: fs::File,
    identity: (libc::dev_t, libc::ino_t),
}

impl Retired {
    fn inspect(profile: &Path) -> Result<Option<Self>> {
        let mut dir = fs::File::open("/")?;
        for part in managed_gongbu_credential_root(profile).components() {
            let Component::Normal(name) = part else {
                continue;
            };
            let name = std::ffi::CString::new(name.as_bytes())?;
            // SAFETY: both the directory descriptor and C string are live.
            let fd = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::NotFound {
                    return Ok(None);
                }
                return Err(error).context("upgrade needs a real profile path without symlinks");
            }
            // SAFETY: openat returned a fresh owned descriptor above.
            dir = unsafe { fs::File::from_raw_fd(fd) };
        }
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: dir is live and stat points to writable memory.
        if unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                c"hubu-executor".as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(error.into());
        }
        // SAFETY: fstatat succeeded above.
        let stat = unsafe { stat.assume_init() };
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_nlink != 1 {
            bail!("refusing to remove hubu-executor unless it is a single regular file");
        }
        Ok(Some(Self {
            dir,
            identity: (stat.st_dev, stat.st_ino),
        }))
    }

    fn remove(self, profile: &Path) -> Result<()> {
        let current =
            Self::inspect(profile)?.context("hubu-executor disappeared during upgrade")?;
        use std::os::unix::fs::MetadataExt;
        let pinned = self.dir.metadata()?;
        let checked = current.dir.metadata()?;
        if self.identity != current.identity
            || (pinned.dev(), pinned.ino()) != (checked.dev(), checked.ino())
        {
            bail!("hubu-executor changed during upgrade. Review the profile and retry");
        }
        // SAFETY: the descriptor is live and the fixed basename has no path
        // components. unlinkat cannot follow a link at the leaf.
        if unsafe { libc::unlinkat(current.dir.as_raw_fd(), c"hubu-executor".as_ptr(), 0) } != 0 {
            return Err(std::io::Error::last_os_error()).context(
                "could not remove retired hubu-executor. Check permissions and retry the upgrade",
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stack::tests::{write_fake_binary, write_fake_gongbu_v3_binary};
    use std::{net::TcpListener, os::unix::fs::symlink};

    fn fixture(live: bool) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let profile = base.join("profile");
        let bin = base.join("new bin");
        fs::create_dir(&bin).unwrap();
        for name in ["hubu", "hubu-server", "hubu-unified-mcp"] {
            write_fake_binary(&bin.join(name), false);
        }
        write_fake_gongbu_v3_binary(&bin.join("gongbu-server"), false);
        let dir = managed_gongbu_credential_root(&profile);
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(managed_hubu_credential_root(&profile)).unwrap();
        fs::write(
            managed_hubu_credential_root(&profile).join("auth"),
            b"owner",
        )
        .unwrap();
        fs::write(dir.join("caller"), b"caller").unwrap();
        fs::write(dir.join("hubu-executor"), b"owner").unwrap();
        let hubu = TcpListener::bind("127.0.0.1:0").unwrap();
        let gongbu = TcpListener::bind("127.0.0.1:0").unwrap();
        let mode = if live { "live" } else { "sandbox" };
        fs::write(
            profile.join("stack.toml"),
            format!(
                r#"schema_version = 1
mode = "{mode}"
allow_development_builds = true
[binaries]
hubu = '/old/hubu' # Keep /old/hubu here
hubu_server = "/old/hubu-server"
gongbu_server = "/old/gongbu-server"
hubu_unified_mcp = "/old/hubu-unified-mcp"
[hubu]
ownership = "managed"
endpoint = "http://{0}"
listen = "{0}"
database_path = "{2}/state/hubu.sqlite3"
[gongbu]
ownership = "managed"
endpoint = "http://{1}"
listen = "{1}"
database_path = "{2}/state/gongbu.sqlite3"
artifact_root = "{2}/state/artifacts"
[temporal]
mode = "external"
address = "http://127.0.0.1:7233"
namespace = "default"
task_queue = "gongbu-local"
"#,
                hubu.local_addr().unwrap(),
                gongbu.local_addr().unwrap(),
                profile.display()
            ),
        )
        .unwrap();
        let providers = if live {
            r#"schema_version = 1
mode = "live"
maximum_spend_minor = 10
live_spend_acknowledgement = "I_ACKNOWLEDGE_LIVE_PROVIDER_SPEND"
[[contract_bindings]]
contract = "hubu.flux-2-pro.text-to-image/v1"
credential = "fixture"
"#
            .to_owned()
        } else {
            providers_template(StackMode::Sandbox)
        };
        fs::write(profile.join("providers.toml"), providers).unwrap();
        fs::write(
            profile.join("credentials.toml"),
            "schema_version = 1\n[opaque.fixture]\nservice = 'test'\naccount = 'fixture'\n",
        )
        .unwrap();
        (temp, profile, bin.join("hubu"))
    }

    #[test]
    fn live_upgrade_requires_one_explicit_vault_method() {
        let (_temp, profile, renderer) = fixture(true);
        let upgrade = |flags: &[&str], expected| {
            let mut args = vec!["--profile".to_owned(), profile.display().to_string()];
            args.extend(flags.iter().map(|flag| (*flag).to_owned()));
            let mut imported = None;
            let result = run(args, &renderer, |_, _, passphrase| {
                imported = Some(passphrase);
                Ok(())
            });
            assert_eq!(imported, expected);
            result
        };
        assert!(upgrade(&[], None).is_err());
        assert!(upgrade(&["--touch-id", "--passphrase"], None).is_err());
        assert!(upgrade(&["--touch-id", "--touch-id"], None).is_err());
        assert!(upgrade(&["--passphrase", "--passphrase"], None).is_err());
        assert!(managed_gongbu_credential_root(&profile)
            .join("hubu-executor")
            .is_file());
        upgrade(&["--touch-id"], Some(false)).unwrap();
        upgrade(&["--passphrase"], Some(true)).unwrap();
    }

    #[test]
    fn refuses_linked_enclave_blob_before_import() {
        let (_temp, profile, renderer) = fixture(true);
        let vault = profile.join("state/vault");
        fs::create_dir_all(&vault).unwrap();
        symlink(
            profile.join("other"),
            vault.join("provider-keys.v1.enclave"),
        )
        .unwrap();
        let error = migrate(&profile, &renderer, true, |_, _| {
            panic!("unexpected import")
        })
        .unwrap_err();
        assert!(error.to_string().contains("provider-keys.v1.enclave"));
        assert!(managed_gongbu_credential_root(&profile)
            .join("hubu-executor")
            .is_file());
    }

    #[test]
    fn vault_flags_are_invalid_for_sandbox_and_disabled_providers() {
        for disabled in [false, true] {
            let (_temp, profile, renderer) = fixture(disabled);
            if disabled {
                fs::write(
                    profile.join("providers.toml"),
                    "schema_version = 1\nmode = 'disabled'\n",
                )
                .unwrap();
            }
            for method in ["--touch-id", "--passphrase"] {
                let args = vec![
                    method.to_owned(),
                    "--profile".to_owned(),
                    profile.display().to_string(),
                ];
                let error =
                    run(args, &renderer, |_, _, _| panic!("unexpected import")).unwrap_err();
                assert!(error.to_string().contains("Omit both"));
                assert!(managed_gongbu_credential_root(&profile)
                    .join("hubu-executor")
                    .is_file());
                assert!(!profile.join("generated/active-manifest.json").exists());
            }
        }
    }

    #[test]
    fn live_upgrade_keeps_sources_and_copy_until_import_succeeds_then_resumes() {
        let (_temp, profile, renderer) = fixture(true);
        let dir = managed_gongbu_credential_root(&profile);
        let path = profile.join("stack.toml");
        let old = fs::read_to_string(&path).unwrap();
        let active = profile.join("generated/active-manifest.json");
        let copy = dir.join("hubu-executor");
        let error = migrate(&profile, &renderer, true, |p, _| {
            assert!(lifecycle::acquire_lifecycle_lock(p).is_err());
            bail!("fixture import failed")
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "fixture import failed");
        assert_eq!(fs::read_to_string(&path).unwrap(), old);
        assert!(!active.exists());
        assert!(copy.is_file());
        migrate(&profile, &renderer, true, |_, _| {
            assert!(copy.is_file());
            Ok(())
        })
        .unwrap();
        assert!(!copy.exists());
        assert_eq!(fs::read(dir.join("caller")).unwrap(), b"caller");
        assert_eq!(
            fs::read(managed_hubu_credential_root(&profile).join("auth")).unwrap(),
            b"owner"
        );
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# Keep /old/hubu here"));
        assert_eq!(
            updated.split_once("[hubu]").unwrap().1,
            old.split_once("[hubu]").unwrap().1
        );
        install::check_paths(&toml::from_str(&updated).unwrap()).unwrap();
        let manifest = fs::read(&active).unwrap();
        migrate(&profile, &renderer, true, |_, _| Ok(())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), updated.as_bytes());
        assert_eq!(fs::read(&active).unwrap(), manifest);
    }

    #[test]
    fn sandbox_selects_sibling_binaries_without_touching_the_vault() {
        let (_temp, profile, renderer) = fixture(false);
        migrate(&profile, &renderer, false, |_, _| {
            panic!("unexpected import")
        })
        .unwrap();
        let manifest: ActiveManifest =
            read_json(&profile.join("generated/active-manifest.json")).unwrap();
        for item in manifest.binary_provenance {
            assert_eq!(item.path, renderer.with_file_name(item.component));
        }
        assert!(!profile.join("state/vault").exists());
        assert!(!managed_gongbu_credential_root(&profile)
            .join("hubu-executor")
            .exists());
    }

    #[test]
    fn disabled_providers_keep_live_topology_and_retire_owner_copy_without_import() {
        let (_temp, profile, renderer) = fixture(true);
        let providers = profile.join("providers.toml");
        let disabled = "schema_version = 1\nmode = 'disabled'\n";
        fs::write(&providers, disabled).unwrap();
        let retired = managed_gongbu_credential_root(&profile).join("hubu-executor");
        let upgrade = |live| {
            migrate(&profile, &renderer, live, |_, _| {
                panic!("unexpected import")
            })
        };
        assert!(upgrade(true).is_err());
        assert!(retired.is_file());
        upgrade(false).unwrap();
        upgrade(false).unwrap();
        assert!(!retired.exists());
        assert!(!profile.join("state/vault").exists());
        assert_eq!(fs::read_to_string(providers).unwrap(), disabled);
        let stack: StackSource =
            toml::from_str(&fs::read_to_string(profile.join("stack.toml")).unwrap()).unwrap();
        assert_eq!(stack.mode, StackMode::Live);
        let manifest: ActiveManifest =
            read_json(&profile.join("generated/active-manifest.json")).unwrap();
        assert!(manifest
            .binary_provenance
            .iter()
            .all(|item| item.path == renderer.with_file_name(&item.component)));
    }

    #[test]
    fn refuses_running_profile_or_invalid_staging_before_import() {
        let (_temp, profile, renderer) = fixture(true);
        let reject = || {
            migrate(&profile, &renderer, true, |_, _| {
                panic!("unexpected import")
            })
            .unwrap_err()
        };
        fs::create_dir(profile.join("runtime")).unwrap();
        let state = profile.join("runtime/launcher-state.json");
        fs::write(&state, b"fixture").unwrap();
        assert!(reject().to_string().contains("stopped"));
        fs::remove_file(state).unwrap();
        write_fake_gongbu_v3_binary(&renderer.with_file_name("gongbu-server"), true);
        assert!(reject()
            .to_string()
            .contains("rejected generated configuration"));
        assert!(managed_gongbu_credential_root(&profile)
            .join("hubu-executor")
            .exists());
    }

    #[test]
    fn refuses_links_and_directory_replacement_before_cleanup() {
        let (_temp, profile, renderer) = fixture(false);
        let dir = managed_gongbu_credential_root(&profile);
        let copy = dir.join("hubu-executor");
        let pinned = Retired::inspect(&profile).unwrap().unwrap();
        let other = profile.join("other");
        fs::rename(&dir, &other).unwrap();
        symlink(&other, &dir).unwrap();
        assert!(pinned.remove(&profile).is_err());
        assert!(other.join("hubu-executor").is_file());
        fs::remove_file(&dir).unwrap();
        fs::create_dir(&dir).unwrap();
        let target = other.join("caller");
        symlink(&target, &copy).unwrap();
        assert!(Retired::inspect(&profile).is_err());
        assert!(copy.is_symlink());
        fs::remove_file(&copy).unwrap();
        fs::hard_link(&target, &copy).unwrap();
        assert!(Retired::inspect(&profile).is_err());
        fs::remove_file(&copy).unwrap();
        fs::create_dir(&copy).unwrap();
        assert!(Retired::inspect(&profile).is_err());
        assert_eq!(fs::read(target).unwrap(), b"caller");
        assert!(migrate(&profile.join("../profile"), &renderer, false, |_, _| Ok(())).is_err());
    }
}
