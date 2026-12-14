//! Live custody only runs the fixed installation and its reviewed snapshot.
//! Never use a profile-controlled executable path as a trust anchor.
use super::*;

#[cfg(target_os = "macos")]
const ROOT: &str = "/Library/Hubu";
#[cfg(not(target_os = "macos"))]
const ROOT: &str = "/opt/hubu";
pub(super) const BINARIES: [&str; 4] = ["hubu", "hubu-server", "gongbu-server", "hubu-unified-mcp"];
const FILES: [&str; 5] = [
    "hubu-launch.json",
    "gongbu-server.json",
    "client-handoff.json",
    "provider-targets.json",
    "pricing-catalog.json",
];

pub(super) fn binary(component: &str) -> PathBuf {
    Path::new(ROOT).join("bin").join(component)
}

pub(super) fn needs_vault(providers: &ProvidersSource) -> bool {
    let fixture = cfg!(feature = "local-fixture-canary")
        && env::var("HUBU_LOCAL_FIXTURE_CANARY").as_deref() == Ok("1");
    !fixture && providers.mode == Some(ProviderMode::Live)
}

pub(super) fn check_paths(stack: &StackSource) -> Result<()> {
    let paths = stack
        .binaries
        .as_ref()
        .context("missing managed binary paths")?;
    if stack.hubu.as_ref().and_then(|s| s.ownership) != Some(Ownership::Managed)
        || stack.gongbu.as_ref().and_then(|s| s.ownership) != Some(Ownership::Managed)
    {
        bail!("live provider keys require the managed Hubu and Gongbu services");
    }
    for (name, path) in BINARIES.into_iter().zip([
        &paths.hubu,
        &paths.hubu_server,
        &paths.gongbu_server,
        &paths.hubu_unified_mcp,
    ]) {
        if path.as_ref() != Some(&binary(name)) {
            bail!("live provider keys require the fixed managed installation under {ROOT}/bin");
        }
    }
    Ok(())
}

pub(super) fn check_binaries(stack: &StackSource) -> Result<()> {
    check_paths(stack)?;
    if env::current_exe()?.canonicalize()? != binary("hubu") {
        bail!("run the root-owned launcher at {ROOT}/bin/hubu");
    }
    for name in BINARIES {
        trusted_file(&binary(name))?;
    }
    Ok(())
}

pub(super) fn generation(profile: &Path, manifest: &ActiveManifest) -> Result<PathBuf> {
    let dir = active_generation_path(Path::new(ROOT), manifest)?;
    if manifest.binary_provenance.len() != BINARIES.len()
        || BINARIES.iter().any(|name| {
            !manifest
                .binary_provenance
                .iter()
                .any(|item| item.component == *name && item.path == binary(name))
        })
    {
        bail!("live generation does not select the installed binaries");
    }
    for name in FILES {
        trusted_file(&dir.join(name))
            .context("install the reviewed live generation before starting the stack")?;
        verify_generated_file(&dir, manifest, name)?;
    }
    let (paths, _) = credential_paths_in_generation(profile, manifest, &dir)?;
    if !paths.managed_gongbu_handoff
        || paths.gongbu_caller != Some(paths.gongbu_secret_dir.join("caller"))
    {
        bail!("live provider keys require the managed caller in this profile");
    }
    Ok(dir)
}

#[cfg(unix)]
fn trusted_file(path: &Path) -> Result<()> {
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    for part in path.ancestors() {
        let meta = fs::symlink_metadata(part)
            .with_context(|| format!("inspect protected path {}", part.display()))?;
        let name = std::ffi::CString::new(part.as_os_str().as_bytes())?;
        // SAFETY: name is a live, nul-terminated C string. access also
        // catches write permission granted by a local ACL.
        let writable = unsafe { libc::access(name.as_ptr(), libc::W_OK) } == 0;
        let kind_ok = if part == path {
            meta.is_file()
        } else {
            meta.is_dir()
        };
        if !kind_ok || meta.uid() != 0 || meta.mode() & 0o022 != 0 || writable {
            bail!(
                "live launch requires a root-owned, non-writable installation without symlinks: {}",
                part.display()
            );
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn trusted_file(_: &Path) -> Result<()> {
    bail!("managed live stack requires Unix file ownership checks")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    #[test]
    fn owner_writable_files_symlinks_and_owner_controlled_ancestors_are_refused() {
        let root = tempfile::tempdir().unwrap();
        for name in ["gongbu-server", "hubu-launch.json"] {
            let path = root.path().join(name);
            fs::write(&path, b"fixture").unwrap();
            assert!(trusted_file(&path).is_err());
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
            assert!(trusted_file(&path).is_err());
        }
        let link = root.path().join("hubu");
        symlink("/bin/ls", &link).unwrap();
        assert!(trusted_file(&link).is_err());
    }
}
