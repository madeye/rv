use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const LATEST: &str = "https://api.github.com/repos/madeye/rv/releases/latest";
const DOWNLOADS: &str = "https://github.com/madeye/rv/releases/download";
const MAX_PACKAGE: u64 = 256 * 1024 * 1024;
const USER_AGENT: &str = concat!("rv-viewer/", env!("CARGO_PKG_VERSION"));

#[derive(Clone)]
pub struct Release {
    pub version: Version,
    tag: String,
    asset: String,
    size: u64,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
}

#[derive(Clone)]
pub struct Installation {
    path: PathBuf,
    stamp: (u64, SystemTime),
}

impl Installation {
    pub fn current() -> Result<Self> {
        let path = std::env::current_exe()?.canonicalize()?;
        #[cfg(target_os = "macos")]
        bundle_path(&path)?;
        Ok(Self {
            stamp: stamp(&path)?,
            path,
        })
    }

    pub fn install(self, release: &Release) -> Result<()> {
        let agent = agent(Duration::from_secs(300));
        let base = format!("{DOWNLOADS}/{}", release.tag);
        let checksums = agent
            .get(format!("{base}/SHA256SUMS.txt"))
            .call()?
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_to_string()?;
        let expected = checksum(&checksums, &release.asset)?;
        let mut response = agent.get(format!("{base}/{}", release.asset)).call()?;
        let archive = verified_download(response.body_mut().as_reader(), release.size, &expected)?;

        #[cfg(target_os = "macos")]
        let path = bundle_path(&self.path)?;
        #[cfg(not(target_os = "macos"))]
        let path = self.path.as_path();
        let parent = path.parent().context("RV has no installation directory")?;
        // Keep the lock file so competing instances always lock the same inode.
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(parent.join(".rv-update.lock"))?;
        lock.try_lock()
            .context("Another RV update is in progress")?;
        ensure!(
            stamp(&self.path)? == self.stamp,
            "RV has already changed on disk. Restart and check for updates again."
        );
        replace(archive, release, path, parent)
    }
}

fn stamp(path: &Path) -> Result<(u64, SystemTime)> {
    let metadata = fs::metadata(path)?;
    Ok((metadata.len(), metadata.modified()?))
}

fn verified_download(input: impl Read, size: u64, expected: &str) -> Result<File> {
    let mut archive = tempfile::tempfile()?;
    let mut sha = Sha256::new();
    let copied = io::copy(
        &mut input.take(size + 1),
        &mut VerifiedWriter {
            file: &mut archive,
            sha: &mut sha,
        },
    )?;
    ensure!(copied == size, "Unexpected update download size");
    ensure!(
        format!("{:x}", sha.finalize()) == expected,
        "Update checksum does not match"
    );
    archive.rewind()?;
    Ok(archive)
}

struct VerifiedWriter<'a> {
    file: &'a mut File,
    sha: &'a mut Sha256,
}

impl io::Write for VerifiedWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let written = self.file.write(buffer)?;
        self.sha.update(&buffer[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(USER_AGENT)
        .timeout_global(Some(timeout))
        .https_only(true)
        .build()
        .into()
}

pub fn check() -> Result<Option<Release>> {
    let mut response = match agent(Duration::from_secs(15))
        .get(LATEST)
        .header("Accept", "application/vnd.github+json")
        .call()
    {
        Ok(response) => response,
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let json = response
        .body_mut()
        .with_config()
        .limit(512 * 1024)
        .read_to_vec()?;
    select_release(
        serde_json::from_slice(&json)?,
        &Version::parse(env!("CARGO_PKG_VERSION"))?,
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

fn artifact(version: &Version, os: &str, arch: &str) -> Result<String> {
    ensure!(
        matches!(arch, "aarch64" | "x86_64"),
        "Unsupported architecture"
    );
    match os {
        "macos" => Ok(format!("rv-{version}-macos-universal.dmg")),
        "linux" => Ok(format!("rv-{version}-linux-{arch}.tar.gz")),
        "windows" => Ok(format!("rv-{version}-windows-{arch}.zip")),
        _ => bail!("Unsupported operating system"),
    }
}

fn select_release(
    release: GitHubRelease,
    current: &Version,
    os: &str,
    arch: &str,
) -> Result<Option<Release>> {
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let version = Version::parse(
        release
            .tag_name
            .strip_prefix('v')
            .context("Invalid RV release tag")?,
    )?;
    if !version.pre.is_empty() || version.cmp_precedence(current).is_le() {
        return Ok(None);
    }
    ensure!(version.build.is_empty(), "Invalid RV release tag");
    let asset = artifact(&version, os, arch)?;
    let size = release
        .assets
        .iter()
        .find(|a| a.name == asset)
        .context("No update package for this system")?
        .size;
    ensure!(
        (1..=MAX_PACKAGE).contains(&size),
        "Invalid update package size"
    );
    ensure!(
        release.assets.iter().any(|a| a.name == "SHA256SUMS.txt"),
        "Release has no checksums"
    );
    Ok(Some(Release {
        version,
        tag: release.tag_name,
        asset,
        size,
    }))
}

fn checksum(manifest: &str, asset: &str) -> Result<String> {
    let mut entries = manifest.lines().filter_map(|line| {
        let (digest, name) = line.split_once(' ')?;
        let name = name.strip_prefix([' ', '*'])?;
        (name == asset).then_some(digest)
    });
    let digest = entries.next().context("Update checksum is missing")?;
    ensure!(
        entries.next().is_none()
            && digest.len() == 64
            && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid update checksum"
    );
    Ok(digest.to_ascii_lowercase())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn copy_executable(mut input: impl Read, size: u64, output: &mut File) -> Result<()> {
    ensure!((1..=MAX_PACKAGE).contains(&size), "Invalid executable size");
    let copied = io::copy(&mut input.by_ref().take(size + 1), output)?;
    ensure!(copied == size, "Unexpected executable size");
    output.sync_all()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn replace(archive: File, release: &Release, path: &Path, parent: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let stage = release
        .asset
        .strip_suffix(".tar.gz")
        .context("Invalid archive name")?;
    let expected = Path::new(stage).join("rv");
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let mut output = tempfile::NamedTempFile::new_in(parent)?;
    for entry in tar.entries()? {
        let entry = entry?;
        if entry.path()? != expected {
            continue;
        }
        ensure!(
            entry.header().entry_type().is_file(),
            "Update executable is not a regular file"
        );
        let size = entry.size();
        copy_executable(entry, size, output.as_file_mut())?;
        let permissions = fs::metadata(path)?.permissions().mode() & 0o777;
        output
            .as_file()
            .set_permissions(fs::Permissions::from_mode(permissions))?;
        output.persist(path)?;
        return Ok(());
    }
    bail!("Update executable is missing")
}

#[cfg(target_os = "windows")]
fn replace(archive: File, release: &Release, path: &Path, parent: &Path) -> Result<()> {
    let stage = release
        .asset
        .strip_suffix(".zip")
        .context("Invalid archive name")?;
    let mut zip = zip::ZipArchive::new(archive)?;
    let unix_name = format!("{stage}/rv.exe");
    let windows_name = format!("{stage}\\rv.exe");
    let index = zip
        .index_for_name(&unix_name)
        .or_else(|| zip.index_for_name(&windows_name))
        .context("Update executable is missing")?;
    let entry = zip.by_index(index)?;
    ensure!(
        entry.is_file() && !entry.is_symlink(),
        "Update executable is not a regular file"
    );
    let size = entry.size();
    let staging = tempfile::tempdir_in(parent)?;
    let executable = staging.path().join("rv.exe");
    let mut output = File::create(&executable)?;
    copy_executable(entry, size, &mut output)?;
    drop(output);
    replace_windows_executable(path, &executable)
}

#[cfg(target_os = "windows")]
fn replace_windows_executable(path: &Path, staged: &Path) -> Result<()> {
    // Windows can rename a running executable but cannot overwrite it.
    // Keep one previous copy for rollback and remove it on the next update.
    let backup = path.with_extension("rv-update-backup");
    match fs::remove_file(&backup) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not clear the previous RV backup"),
    }

    fs::rename(path, &backup).context("Could not move the running RV executable")?;
    if let Err(error) = fs::rename(staged, path) {
        fs::rename(&backup, path).with_context(|| {
            format!(
                "Could not restore the original RV at {}; update failed: {error}",
                backup.display()
            )
        })?;
        return Err(error).context("Could not install the staged RV executable");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn bundle_path(executable: &Path) -> Result<&Path> {
    let contents = executable
        .parent()
        .and_then(Path::parent)
        .context("Run RV from its installed .app bundle")?;
    let bundle = contents
        .parent()
        .filter(|p| p.extension().is_some_and(|e| e == "app"))
        .context("Run RV from its installed .app bundle")?;
    ensure!(
        executable.strip_prefix(bundle)? == Path::new("Contents/MacOS/rv"),
        "Run RV from its installed .app bundle"
    );
    Ok(bundle)
}

#[cfg(target_os = "macos")]
fn replace(mut archive: File, _: &Release, path: &Path, parent: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::process::{Command, Stdio};

    fn run(command: &mut Command) -> Result<std::process::Output> {
        let output = command.output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output)
    }

    let staging = tempfile::tempdir_in(parent)?;
    let staged = staging.path().join("RV.app");
    let download = tempfile::tempdir()?;
    let dmg = download.path().join("update.dmg");
    io::copy(&mut archive, &mut File::create(&dmg)?)?;
    let mount = download.path().join("mounted");
    fs::create_dir(&mount)?;
    run(Command::new("/usr/bin/hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
        .arg(&mount)
        .arg(&dmg)
        .stdin(Stdio::null()))?;
    let copied = run(Command::new("/usr/bin/ditto")
        .arg(mount.join("RV.app"))
        .arg(&staged));
    let detached = run(Command::new("/usr/bin/hdiutil").arg("detach").arg(&mount));
    copied?;
    detached?;

    // Unsigned release builds are ad-hoc signed. A Developer ID build must
    // retain its designated requirement so the update keeps the same identity.
    let output = run(Command::new("/usr/bin/codesign")
        .args(["-d", "--verbose=4", "-r-"])
        .arg(path))?;
    let details = String::from_utf8_lossy(&output.stderr);
    let requirements = String::from_utf8_lossy(&output.stdout);
    let requirement = if details.lines().any(|line| line == "Signature=adhoc") {
        "identifier \"io.github.madeye.rv\""
    } else {
        requirements
            .lines()
            .chain(details.lines())
            .find_map(|line| line.strip_prefix("designated => "))
            .context("Missing designated code-signing requirement")?
    };
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict", "-R", requirement])
        .arg(&staged))?;
    ensure!(
        staged.join("Contents/MacOS/rv").is_file(),
        "Update executable is missing"
    );

    // Swap the verified bundle atomically, leaving the old bundle intact on failure.
    let from = CString::new(staged.as_os_str().as_bytes())?;
    let to = CString::new(path.as_os_str().as_bytes())?;
    let result = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn replace(_: File, _: &Release, _: &Path, _: &Path) -> Result<()> {
    bail!("Unsupported operating system")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str, arch: &str) -> GitHubRelease {
        GitHubRelease {
            tag_name: format!("v{version}"),
            draft: false,
            prerelease: false,
            assets: vec![
                Asset {
                    name: format!("rv-{version}-linux-{arch}.tar.gz"),
                    size: 1024,
                },
                Asset {
                    name: "SHA256SUMS.txt".into(),
                    size: 128,
                },
            ],
        }
    }

    #[test]
    fn selects_only_matching_newer_stable_releases() {
        let current = Version::new(0, 2, 10);
        let selected = select_release(release("0.10.0", "aarch64"), &current, "linux", "aarch64")
            .unwrap()
            .unwrap();
        assert_eq!(selected.version, Version::new(0, 10, 0));
        assert_eq!(selected.asset, "rv-0.10.0-linux-aarch64.tar.gz");
        for tag in ["0.2.9", "0.2.10", "0.3.0-rc.1"] {
            assert!(
                select_release(release(tag, "aarch64"), &current, "linux", "aarch64")
                    .unwrap()
                    .is_none()
            );
        }
        let mut draft = release("0.3.0", "aarch64");
        draft.draft = true;
        assert!(
            select_release(draft, &current, "linux", "aarch64")
                .unwrap()
                .is_none()
        );
        let mut prerelease = release("0.3.0", "aarch64");
        prerelease.prerelease = true;
        assert!(
            select_release(prerelease, &current, "linux", "aarch64")
                .unwrap()
                .is_none()
        );
        let mut missing_checksum = release("0.3.0", "aarch64");
        missing_checksum.assets.pop();
        assert!(select_release(missing_checksum, &current, "linux", "aarch64").is_err());
        assert!(select_release(release("0.3.0", "x86_64"), &current, "linux", "aarch64").is_err());
        assert!(
            select_release(
                release("0.3.0+unexpected", "aarch64"),
                &current,
                "linux",
                "aarch64"
            )
            .is_err()
        );
        assert_eq!(
            artifact(&current, "macos", "aarch64").unwrap(),
            "rv-0.2.10-macos-universal.dmg"
        );
        assert_eq!(
            artifact(&current, "macos", "x86_64").unwrap(),
            "rv-0.2.10-macos-universal.dmg"
        );
        assert_eq!(
            artifact(&current, "windows", "x86_64").unwrap(),
            "rv-0.2.10-windows-x86_64.zip"
        );
        assert!(artifact(&current, "linux", "arm").is_err());
    }

    #[test]
    fn checks_the_exact_asset_and_rejects_duplicate_or_invalid_hashes() {
        let hash = "A".repeat(64);
        let valid = format!("{hash}  another.zip\n{hash} *app.zip\n");
        assert_eq!(checksum(&valid, "app.zip").unwrap(), hash.to_lowercase());
        assert!(checksum(&valid, "pp.zip").is_err());
        assert!(checksum(&format!("{valid}{hash}  app.zip\n"), "app.zip").is_err());
        assert!(checksum("nope  app.zip\n", "app.zip").is_err());
        assert!(checksum(&format!("{}  app.zip\n", "x".repeat(64)), "app.zip").is_err());
    }

    #[test]
    fn verifies_download_before_it_can_be_installed() {
        let bytes = b"test update";
        let hash = format!("{:x}", Sha256::digest(bytes));
        let size = bytes.len() as u64;
        let mut file = verified_download(&bytes[..], size, &hash).unwrap();
        let mut actual = Vec::new();
        file.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, bytes);
        assert!(verified_download(&bytes[..], size - 1, &hash).is_err());
        assert!(verified_download(&bytes[..], size + 1, &hash).is_err());
        assert!(verified_download(&bytes[..], size, &"0".repeat(64)).is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_restores_the_original_when_the_staged_move_fails() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("rv.exe");
        let staged = dir.path().join("staged.exe");
        fs::write(&executable, b"old executable").unwrap();
        assert!(replace_windows_executable(&executable, &staged).is_err());
        assert_eq!(fs::read(&executable).unwrap(), b"old executable");
        fs::write(&staged, b"new executable").unwrap();
        replace_windows_executable(&executable, &staged).unwrap();
        assert_eq!(fs::read(&executable).unwrap(), b"new executable");
        assert_eq!(
            fs::read(executable.with_extension("rv-update-backup")).unwrap(),
            b"old executable"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_replaces_only_the_expected_executable_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("rv");
        fs::write(&executable, b"old executable").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o750)).unwrap();
        let current = Version::new(0, 2, 0);
        let release = select_release(release("0.3.0", "x86_64"), &current, "linux", "x86_64")
            .unwrap()
            .unwrap();

        let archive = |name: &str| {
            let bytes = b"new executable";
            let encoder = flate2::write::GzEncoder::new(
                tempfile::tempfile().unwrap(),
                flate2::Compression::fast(),
            );
            let mut tar = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o777);
            tar.append_data(&mut header, name, &bytes[..]).unwrap();
            let mut file = tar.into_inner().unwrap().finish().unwrap();
            file.rewind().unwrap();
            file
        };
        assert!(replace(archive("elsewhere/rv"), &release, &executable, dir.path()).is_err());
        assert_eq!(fs::read(&executable).unwrap(), b"old executable");
        replace(
            archive("rv-0.3.0-linux-x86_64/rv"),
            &release,
            &executable,
            dir.path(),
        )
        .unwrap();
        assert_eq!(fs::read(&executable).unwrap(), b"new executable");
        assert_eq!(
            fs::metadata(&executable).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }
}
