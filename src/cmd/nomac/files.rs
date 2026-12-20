//! A NoMac transfer link authorizes its holder to read or write one object.
//! Only link creation needs the API key. Keep even redirects on the anonymous
//! client and keep URLs (including those embedded in HTTP errors) out of logs.

use super::api::{Api, session};
use anyhow::{Context, Result, anyhow, ensure};
use clap::Args;
use rustix::fs::{CWD, Dir, Mode, OFlags, openat};
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Bound both the transfer and the disk space a compressed response can consume.
const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Args)]
pub struct PushArgs {
    /// Session ID returned by start.
    id: String,
    /// Local file or directory. Exclude any symlinks.
    local: PathBuf,
    /// Destination path on the Mac. A directory upload sends its contents here.
    remote: String,
    /// Skip this exact file or directory name at any depth. Repeat for more names.
    #[arg(long, value_name = "NAME", value_parser = basename)]
    exclude: Vec<String>,
}

#[derive(Args)]
pub struct PullArgs {
    /// Session ID returned by start.
    id: String,
    /// File or directory on the Mac.
    remote: String,
    /// New local path. Its parent directory must exist.
    local: PathBuf,
}

/// Reject paths rather than silently uploading a tree the caller meant to omit.
fn basename(name: &str) -> Result<String, String> {
    if matches!(name, "" | "." | "..") || name.contains('/') {
        return Err("expected a single file or directory name".into());
    }
    Ok(name.into())
}

/// Bound the archive itself, including padding and tar headers. Checking the
/// size after creation would let a large checkout exhaust the temporary disk.
struct LimitedTar {
    file: File,
    remaining: u64,
}

impl Write for LimitedTar {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.remaining {
            return Err(io::Error::other("archive exceeds the NoMac upload limit"));
        }
        let written = self.file.write(buf)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// NOFOLLOW protects the final component. Open one child at a time from
/// an already open directory so renaming a parent cannot redirect the walk.
/// NONBLOCK also lets us reject a FIFO without waiting for a writer.
fn open_source(parent: impl std::os::fd::AsFd, path: &Path) -> Result<File> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    Ok(openat(parent, path, flags, Mode::empty())
        .with_context(|| format!("opening {} without following links", path.display()))?
        .into())
}

/// Archive relative to the requested root. Derive both the type and the
/// archive contents from the same handle, even if the tree changes.
fn append_tree(
    tar: &mut tar::Builder<LimitedTar>,
    dir: &File,
    prefix: &Path,
    exclude: &[String],
) -> Result<()> {
    for item in Dir::read_from(dir)? {
        let item = item?;
        let name = OsStr::from_bytes(item.file_name().to_bytes());
        if name == "." || name == ".." || exclude.iter().any(|n| name == n.as_str()) {
            continue;
        }
        let relative = prefix.join(name);
        let file = open_source(dir, Path::new(name))?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() || metadata.is_dir(),
            "exclude special file {}",
            relative.display()
        );
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&metadata);
        if metadata.is_dir() {
            tar.append_data(&mut header, &relative, io::empty())?;
            append_tree(tar, &file, &relative, exclude)?;
        } else {
            let mut data = file.take(metadata.len());
            tar.append_data(&mut header, &relative, &mut data)?;
            ensure!(
                data.limit() == 0,
                "file shrank while archiving {}",
                relative.display()
            );
        }
    }
    Ok(())
}

/// Supply a Content-Length for the PUT. An unlinked temporary tar
/// bounds memory independently of the size of the project.
fn upload_source(path: &Path, exclude: &[String], body: &mut Value) -> Result<File> {
    // A trailing slash or '/.' makes the kernel follow a directory symlink
    // before it applies NOFOLLOW. Strip both first, preserving '..'.
    let path = path.components().collect::<PathBuf>();
    let input = open_source(CWD, &path)?;
    let metadata = input.metadata()?;
    let source = if metadata.is_dir() {
        body["extract"] = json!("tar");
        let mut tar = tar::Builder::new(LimitedTar {
            file: tempfile::tempfile()?,
            remaining: MAX_BYTES,
        });
        append_tree(&mut tar, &input, Path::new(""), exclude)?;
        let mut file = tar.into_inner()?.file;
        file.rewind()?;
        file
    } else {
        ensure!(metadata.is_file(), "expected a regular file or directory");
        ensure!(exclude.is_empty(), "--exclude requires a directory");
        body["executable"] = json!(metadata.permissions().mode() & 0o111 != 0);
        input
    };
    ensure!(
        source.metadata()?.len() <= MAX_BYTES,
        "upload exceeds the 2 GiB transfer limit"
    );
    Ok(source)
}

/// Enforce the limit on actual bytes. A corrupt zip can understate its
/// expanded size in the central directory.
fn copy_bounded(reader: impl Read, output: &mut File, budget: &mut u64) -> Result<()> {
    let size = io::copy(&mut reader.take(*budget + 1), output)?;
    ensure!(size <= *budget, "download exceeds 2 GiB");
    *budget -= size;
    Ok(())
}

/// Only extract into a new private staging directory. Never create symlinks,
/// follow archive paths outside that root, or honor privileged file modes.
fn unpack(file: File, root: &Path) -> Result<()> {
    let mut zip = zip::ZipArchive::new(file)?;
    let mut budget = MAX_BYTES;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let name = entry.enclosed_name().context("unsafe download path")?;
        ensure!(
            !entry.is_symlink()
                && !name.as_os_str().is_empty()
                && name.components().all(|c| matches!(c, Component::Normal(_))),
            "unsafe download entry"
        );
        let path = root.join(name);
        if entry.is_dir() {
            fs::create_dir_all(&path)?;
        } else {
            fs::create_dir_all(path.parent().context("missing parent directory")?)?;
            let mut output = File::create_new(&path)?;
            copy_bounded(&mut entry, &mut output, &mut budget)?;
            if entry.unix_mode().is_some_and(|mode| mode & 0o111 != 0) {
                output.set_permissions(Permissions::from_mode(0o700))?;
            }
        }
    }
    Ok(())
}

/// The download URL can redirect to object storage. Never send API
/// credentials to either the link service or the final object store.
fn anonymous() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(900)))
        .build()
        .into()
}

/// Only expose status codes. Transport errors can contain a signed URL.
fn transfer_error(error: ureq::Error) -> anyhow::Error {
    match error {
        ureq::Error::StatusCode(code) => anyhow!("NoMac transfer returned HTTP {code}"),
        _ => anyhow!("NoMac transfer request failed"),
    }
}

/// Polling the public link also asks NoMac to import a completed upload.
fn ready(agent: &ureq::Agent, base: &str, mut link: Value, expected: &str) -> Result<Value> {
    if link["state"] == expected {
        return Ok(link);
    }
    let token = link["url"]
        .as_str()
        .and_then(|url| url.rsplit('/').next())
        .filter(|token| {
            !token.is_empty()
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        .context("missing NoMac transfer token")?;
    let url = format!("{base}/mac/links/{token}?wait=20");
    let deadline = std::time::Instant::now() + Duration::from_secs(900);
    loop {
        ensure!(
            std::time::Instant::now() < deadline,
            "timed out waiting for NoMac transfer"
        );
        link = agent
            .get(&url)
            .call()
            .map_err(transfer_error)?
            .body_mut()
            .read_json()
            .map_err(transfer_error)?;
        match link["state"].as_str() {
            Some(state) if state == expected => return Ok(link),
            Some("failed" | "expired") => anyhow::bail!("NoMac transfer failed or expired"),
            None => anyhow::bail!("missing NoMac transfer state"),
            _ => std::thread::sleep(Duration::from_secs(1)),
        }
    }
}

/// Wait for the Mac to import the upload. A successful PUT only means the
/// bytes reached object storage and a following job could race extraction.
pub(super) fn push(api: &Api, args: PushArgs) -> Result<()> {
    push_with(api, args, &anonymous())
}

/// Keep both transport endpoints injectable so tests can exercise the
/// boundary between authenticated and anonymous requests on loopback.
fn push_with(api: &Api, args: PushArgs, agent: &ureq::Agent) -> Result<()> {
    let endpoint = format!("{}/links", session(&args.id)?);
    let mut body = json!({"direction":"upload","path":args.remote});
    let source = upload_source(&args.local, &args.exclude, &mut body)
        .with_context(|| format!("preparing {}", args.local.display()))?;
    let link = api.post(&endpoint, &body)?;
    let url = link["upload_url"]
        .as_str()
        .context("missing NoMac upload URL")?;
    let response = agent.put(url).send(source).map_err(transfer_error)?;
    ensure!(response.status().is_success(), "NoMac upload was refused");
    ready(agent, &api.base, link, "placed")?;
    Ok(())
}

/// Stage in the destination's parent so that incomplete downloads stay
/// private and publication takes place on the destination filesystem.
pub(super) fn pull(api: &Api, args: PullArgs) -> Result<()> {
    pull_with(api, args, &anonymous())
}

/// The caller supplies the same anonymous transport for polling and fetching.
fn pull_with(api: &Api, args: PullArgs, agent: &ureq::Agent) -> Result<()> {
    let endpoint = format!("{}/links", session(&args.id)?);
    let destination = args.local;
    match destination.symlink_metadata() {
        Ok(_) => anyhow::bail!("destination already exists: {}", destination.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let parent = destination.parent().context("missing destination parent")?;
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let payload = dir.path().join("payload");
    let mut file = File::create_new(&payload)?;
    let request = json!({"direction":"download","path":args.remote,"wait_seconds":20});
    let link = ready(agent, &api.base, api.post(&endpoint, &request)?, "ready")?;
    let url = link["download_url"]
        .as_str()
        .context("missing NoMac download URL")?;
    let mut response = agent
        .get(url)
        .header("Accept-Encoding", "identity")
        .call()
        .map_err(transfer_error)?;
    ensure!(response.status().is_success(), "NoMac download was refused");
    let mut budget = MAX_BYTES;
    copy_bounded(response.body_mut().as_reader(), &mut file, &mut budget)
        .map_err(|_| anyhow!("could not save transfer (maximum 2 GiB)"))?;
    if let Some(size) = link["size"].as_u64() {
        ensure!(size == MAX_BYTES - budget, "incomplete NoMac download");
    }

    // NoMac appends .zip to the directory name. A regular file named
    // report.zip must transfer verbatim, without interpreting its contents.
    let basename = Path::new(&args.remote)
        .file_name()
        .context("expected a remote name")?
        .to_string_lossy();
    let name = link["name"].as_str().context("missing download name")?;
    if name == format!("{basename}.zip") {
        let tree = dir.path().join("tree");
        fs::create_dir(&tree)?;
        unpack(File::open(&payload)?, &tree)?;
        let folder = tree.join(basename.as_ref());
        ensure!(
            folder.is_dir() && fs::read_dir(&tree)?.count() == 1,
            "unexpected NoMac folder archive layout"
        );
        fs::rename(folder, destination)?;
    } else {
        ensure!(name == basename, "unexpected NoMac download name");
        // A second download can have finished while we were waiting. Link
        // the file into place without replacing a concurrent writer's data.
        fs::hard_link(payload, destination)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::api::tests::serve;
    use super::*;
    use std::os::unix::fs::symlink;
    use zip::write::SimpleFileOptions;

    /// Avoid any configured HTTP proxy. The test server speaks plain HTTP
    /// only on loopback, while production refuses non-HTTPS links.
    fn local_agent() -> ureq::Agent {
        ureq::Agent::config_builder().proxy(None).build().into()
    }

    /// Close each connection so the scripted server can serve the next
    /// request even if it comes from a different agent.
    fn ok(bytes: &[u8]) -> Vec<u8> {
        let mut response = b"200 OK\r\nConnection: close\r\n\r\n".to_vec();
        response.extend_from_slice(bytes);
        response
    }

    /// A successful object-store PUT is insufficient. Require an anonymous
    /// poll and propagate a failed import even after the upload succeeded.
    #[test]
    fn push_waits_for_placement_without_forwarding_credentials() -> Result<()> {
        for state in ["failed", "placed"] {
            let (api, worker) = serve(|base| {
                vec![
                ok(json!({"url":format!("{base}/f/token"),"upload_url":format!("{base}/store")}).to_string().as_bytes()),
                ok(b""),
                ok(json!({"state":state}).to_string().as_bytes()),
            ]
            });
            let source = tempfile::NamedTempFile::new()?;
            fs::write(source.path(), b"hello")?;
            let args = PushArgs {
                id: "test".into(),
                local: source.path().into(),
                remote: "file".into(),
                exclude: vec![],
            };
            let result = push_with(&api, args, &local_agent());
            assert_eq!(result.is_ok(), state == "placed", "{result:?}");
            let requests = worker.join().unwrap();
            assert!(
                requests[0]
                    .to_lowercase()
                    .contains("authorization: bearer ")
            );
            assert!(requests[1].starts_with("PUT /store ") && requests[1].ends_with("hello"));
            assert!(requests[2].starts_with("GET /mac/links/token?wait=20 "));
            assert!(
                requests[1..]
                    .iter()
                    .all(|r| !r.to_lowercase().contains("authorization:"))
            );
        }
        Ok(())
    }

    /// Identical bytes and transfer names can describe either a folder or a
    /// literal ZIP. A malformed folder response must leave no partial output.
    #[test]
    fn pull_publishes_only_the_requested_level() -> Result<()> {
        let mut file = zipped("foo/result", false)?;
        file.rewind()?;
        let mut zip = Vec::new();
        file.read_to_end(&mut zip)?;
        for (remote, bytes) in [
            ("foo", &zip[..]),
            ("foo.zip", &zip[..]),
            ("foo", b"bad zip"),
        ] {
            let (api, worker) = serve(|base| {
                vec![
                ok(json!({"state":"ready","name":"foo.zip","download_url":format!("{base}/store")}).to_string().as_bytes()),
                ok(bytes),
            ]
            });
            let dir = tempfile::tempdir()?;
            let local = dir.path().join("output");
            let args = PullArgs {
                id: "test".into(),
                local: local.clone(),
                remote: remote.into(),
            };
            let result = pull_with(&api, args, &local_agent());
            if bytes == b"bad zip" {
                assert!(result.is_err() && !local.exists());
            } else {
                result?;
                if remote == "foo" {
                    assert_eq!(fs::read(local.join("result"))?, b"data");
                } else {
                    assert_eq!(fs::read(local)?, zip);
                }
            }
            assert!(
                !worker.join().unwrap()[1]
                    .to_lowercase()
                    .contains("authorization:")
            );
        }
        Ok(())
    }

    /// Shell completion commonly adds a slash to a directory symlink. It
    /// must not bypass the no-follow rule applied inside project trees.
    #[test]
    fn directory_link_with_trailing_separators_is_rejected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        symlink(".", dir.path().join("link"))?;
        for path in ["link/", "link/."] {
            assert!(upload_source(&dir.path().join(path), &[], &mut json!({})).is_err());
        }
        Ok(())
    }

    /// Even an empty archive needs two 512-byte end markers. Include them
    /// in the write budget before allowing the PUT.
    #[test]
    fn tar_trailer_counts_toward_limit() -> Result<()> {
        let file = tempfile::tempfile()?;
        let mut tar = tar::Builder::new(LimitedTar {
            file: file.try_clone()?,
            remaining: 1023,
        });
        assert!(tar.finish().is_err());
        assert!(file.metadata()?.len() <= 1023);
        Ok(())
    }

    /// A binary uploaded on its own bypasses tar and needs an explicit
    /// executable flag. Reading the body must start at byte zero.
    #[test]
    fn executable_file_is_not_archived() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        fs::write(file.path(), b"program")?;
        fs::set_permissions(file.path(), Permissions::from_mode(0o700))?;
        let mut body = json!({});
        let mut bytes = Vec::new();
        upload_source(file.path(), &[], &mut body)?.read_to_end(&mut bytes)?;
        assert_eq!(body, json!({"executable": true}));
        assert_eq!(bytes, b"program");
        Ok(())
    }

    /// Connection diagnostics can include a full link. Avoid even a
    /// chained cause that verbose error formatting could print.
    #[test]
    fn discard_transport_diagnostics() {
        let err = transfer_error(ureq::Error::Io(io::Error::other("private link")));
        assert!(!format!("{err:#}").contains("private link"));
    }

    /// A project can contain links into a developer's home directory. Refuse
    /// them by default and let the user exclude their containing subtree.
    #[test]
    fn exclusions_prune_before_descent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::create_dir_all(dir.path().join("sub/target"))?;
        symlink("../..", dir.path().join("sub/target/loop"))?;
        let file = dir.path().join("sub/run");
        fs::write(&file, b"test")?;
        fs::set_permissions(&file, Permissions::from_mode(0o700))?;
        assert!(upload_source(dir.path(), &[], &mut json!({})).is_err());
        let mut body = json!({});
        let tar = upload_source(dir.path(), &["target".into()], &mut body)?;
        assert_eq!(body["extract"], "tar");
        let mut archive = tar::Archive::new(tar);
        let mut entries = archive.entries()?;
        assert!(entries.next().unwrap()?.header().entry_type().is_dir());
        let command = entries.next().unwrap()?;
        assert_eq!(command.path()?.as_ref(), Path::new("sub/run"));
        assert_ne!(command.header().mode()? & 0o100, 0);
        assert!(entries.next().is_none());
        assert!(basename("sub/target").is_err());
        Ok(())
    }

    /// Build the same kind of seekable download the link client supplies.
    fn zipped(name: &str, link: bool) -> Result<File> {
        let mut writer = zip::ZipWriter::new(tempfile::tempfile()?);
        let options = SimpleFileOptions::default().unix_permissions(0o755);
        if link {
            writer.add_symlink(name, "../outside", options)?;
        } else {
            writer.start_file(name, options)?;
            writer.write_all(b"data")?;
        }
        Ok(writer.finish()?)
    }

    /// A job on the Mac can produce arbitrary archives. Treat all paths
    /// and link targets as hostile even if the HTTP transfer was authenticated.
    #[test]
    fn reject_escape_paths_and_links() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("staging");
        fs::create_dir(&root)?;
        for (name, link) in [
            ("../outside", false),
            ("foo/../../outside", false),
            ("foo", true),
        ] {
            assert!(unpack(zipped(name, link)?, &root).is_err());
        }
        assert!(!temp.path().join("outside").exists());
        assert_eq!(fs::read_dir(root)?.count(), 0);
        Ok(())
    }

    /// Executable test programs must survive extraction even when the
    /// archive has no separate entry for their parent directory.
    #[test]
    fn zip_without_explicit_directories() -> Result<()> {
        let temp = tempfile::tempdir()?;
        unpack(zipped("bin/run", false)?, temp.path())?;
        let path = temp.path().join("bin/run");
        assert_eq!(fs::read(&path)?, b"data");
        assert_ne!(path.metadata()?.permissions().mode() & 0o100, 0);
        Ok(())
    }
}
