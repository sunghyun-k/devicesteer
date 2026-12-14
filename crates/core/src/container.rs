//! An app's files: its container (Documents, Library, tmp) over house_arrest and AFC.
//!
//! The device opens the whole container only for a development build (one signed with
//! `get-task-allow`); for any other app it opens at most the Documents folder, and only when the
//! app shares it (`UIFileSharingEnabled`). Other apps' data stays out of reach, which is what we
//! want: this is for the developer's own app.

use std::{
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use idevice::{
    IdeviceError,
    afc::{AfcClient, opcode::AfcFopenMode},
    house_arrest::HouseArrestClient,
};
use serde::Serialize;

use crate::apps::Apps;

/// How long one transfer (a whole folder, file by file) may take.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(600);
/// The most files one `pull` or `push` of a folder moves: a container's caches can hold tens of
/// thousands, which nobody meant to copy.
const MAX_FILES: usize = 2000;

/// What part of the app's files the device opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerScope {
    /// The whole container: Documents, Library, tmp (a development build).
    Container,
    /// Only Documents, which the app shares with the Files app and Finder.
    Documents,
}

/// One entry of a folder in the container.
#[derive(Debug, Clone, Serialize)]
pub struct ContainerEntry {
    pub name: String,
    /// `file`, `dir`, `link`, `other`, or `unknown` when the device won't say.
    pub kind: &'static str,
    pub size: u64,
    /// Last change, in seconds since 1970.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<i64>,
}

/// What a `pull` or `push` moved.
#[derive(Debug, Clone, Serialize)]
pub struct Transfer {
    pub files: usize,
    pub bytes: u64,
}

impl Apps {
    /// Opens the app's container, or its shared Documents when the device won't open the rest.
    async fn container(&mut self, bundle_id: &str) -> Result<(AfcClient, ContainerScope)> {
        let app = self.find(bundle_id).await?;
        let client: HouseArrestClient = self.connect().await?;
        let whole = crate::step("app container", client.vend_container(bundle_id)).await;
        match whole {
            Ok(afc) => Ok((afc, ContainerScope::Container)),
            Err(whole) => {
                let client: HouseArrestClient = self.connect().await?;
                match crate::step("app documents", client.vend_documents(bundle_id)).await {
                    Ok(afc) => Ok((afc, ContainerScope::Documents)),
                    Err(_) => {
                        tracing::debug!("VendContainer for {bundle_id}: {whole:#}");
                        let why = if app.kind == "user" {
                            "only a development build (signed for debugging) opens its container, and other apps only a \
                             Documents folder they share"
                        } else {
                            "apps that came with iOS don't open their files"
                        };
                        bail!("the device won't open the files of {bundle_id}: {why}")
                    }
                }
            }
        }
    }

    /// The entries of a folder in the app's container, by name.
    pub async fn list_files(&mut self, bundle_id: &str, path: &str) -> Result<(ContainerScope, String, Vec<ContainerEntry>)> {
        let (mut afc, scope) = self.container(bundle_id).await?;
        let path = remote_path(path, scope)?;
        let names = afc_step("folder listing", &path, afc.list_dir(&path)).await?;
        let mut entries = Vec::new();
        for name in names.into_iter().filter(|n| n != "." && n != "..") {
            // At the container's top some entries (the container manager's own) refuse to be
            // looked at: list them without details instead of failing the whole folder.
            let info = match afc_step("file info", &path, afc.get_file_info_raw(join(&path, &name))).await {
                Ok(info) => info,
                Err(e) if is_connection_error(&e) => return Err(e),
                Err(_) => Default::default(),
            };
            entries.push(entry(name, &info));
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok((scope, path, entries))
    }

    /// Copies a file or a folder from the app's container to `local` on this computer. A folder
    /// lands at `local` with its contents inside.
    pub async fn pull_files(&mut self, bundle_id: &str, path: &str, local: &Path) -> Result<(ContainerScope, String, Transfer)> {
        let (mut afc, scope) = self.container(bundle_id).await?;
        let path = remote_path(path, scope)?;
        let mut done = Transfer { files: 0, bytes: 0 };
        let pull = Box::pin(pull(&mut afc, &path, local, &mut done));
        match tokio::time::timeout(TRANSFER_TIMEOUT, pull).await {
            Ok(r) => r?,
            Err(_) => bail!("copying {path} timed out after {}s, with {} files copied", TRANSFER_TIMEOUT.as_secs(), done.files),
        }
        Ok((scope, path, done))
    }

    /// Copies a file or a folder from this computer to `path` in the app's container, replacing
    /// files of the same name.
    pub async fn push_files(&mut self, bundle_id: &str, local: &Path, path: &str) -> Result<(ContainerScope, String, Transfer)> {
        let meta = tokio::fs::metadata(local).await.with_context(|| format!("could not read {}", local.display()))?;
        let (mut afc, scope) = self.container(bundle_id).await?;
        let path = remote_path(path, scope)?;
        if path == "/" {
            bail!("give a folder inside the container to copy into, such as /Documents/{}", file_name(local));
        }
        let mut done = Transfer { files: 0, bytes: 0 };
        let push = Box::pin(push(&mut afc, local, meta.is_dir(), &path, &mut done));
        match tokio::time::timeout(TRANSFER_TIMEOUT, push).await {
            Ok(r) => r?,
            Err(_) => bail!("copying to {path} timed out after {}s, with {} files copied", TRANSFER_TIMEOUT.as_secs(), done.files),
        }
        Ok((scope, path, done))
    }
}

/// A path in the container as AFC takes it: absolute, without `..`. With only Documents open, it
/// must be inside it.
fn remote_path(path: &str, scope: ContainerScope) -> Result<String> {
    let mut parts = Vec::new();
    for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
        if part == ".." {
            bail!("{path}: `..` is not allowed; give the path from the container's top, such as /Documents/data.json");
        }
        parts.push(part);
    }
    let path = format!("/{}", parts.join("/"));
    if scope == ContainerScope::Documents && path != "/" && !(path == "/Documents" || path.starts_with("/Documents/")) {
        bail!("{path} is outside /Documents, the only folder this app shares (a development build opens all of it)");
    }
    Ok(path)
}

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

fn file_name(p: &Path) -> String {
    p.file_name().map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned())
}

fn entry(name: String, info: &std::collections::HashMap<String, String>) -> ContainerEntry {
    let kind = match info.get("st_ifmt").map(String::as_str) {
        Some("S_IFREG") => "file",
        Some("S_IFDIR") => "dir",
        Some("S_IFLNK") => "link",
        Some(_) => "other",
        None => "unknown",
    };
    let size = info.get("st_size").and_then(|s| s.parse().ok()).unwrap_or(0);
    // Nanoseconds.
    let modified = info.get("st_mtime").and_then(|s| s.parse::<i64>().ok()).map(|ns| ns / 1_000_000_000);
    ContainerEntry { name, kind, size, modified }
}

/// An AFC step, with the path in the error. AFC's own errors (no such file, permission) are not
/// connection failures, and are not worded as one.
async fn afc_step<T>(what: &str, path: &str, fut: impl Future<Output = Result<T, IdeviceError>>) -> Result<T> {
    match tokio::time::timeout(crate::STEP_TIMEOUT, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e @ IdeviceError::Socket(_))) => Err(anyhow!("{what} of {path} failed (connection error: {e:?})")),
        Ok(Err(e)) => Err(anyhow!("{what} of {path} failed: {e}")),
        Err(_) => Err(anyhow!("{what} of {path} timed out after {}s (connection stalled)", crate::STEP_TIMEOUT.as_secs())),
    }
}

async fn pull(afc: &mut AfcClient, path: &str, local: &Path, done: &mut Transfer) -> Result<()> {
    let info = afc_step("file info", path, afc.get_file_info_raw(path)).await?;
    if info.get("st_ifmt").map(String::as_str) == Some("S_IFDIR") {
        tokio::fs::create_dir_all(local).await.with_context(|| format!("could not make {}", local.display()))?;
        let names = afc_step("folder listing", path, afc.list_dir(path)).await?;
        for name in names.into_iter().filter(|n| n != "." && n != "..") {
            Box::pin(pull(afc, &join(path, &name), &local.join(&name), done)).await?;
        }
        return Ok(());
    }
    if info.get("st_ifmt").map(String::as_str) != Some("S_IFREG") {
        // Links and the like: their target is somewhere else in the container, or outside it.
        return Ok(());
    }
    count(done)?;
    let bytes = {
        let mut fd = afc_step("file open", path, afc.open(path, AfcFopenMode::RdOnly)).await?;
        let bytes = fd.read_entire().await.map_err(|e| anyhow!("reading {path} failed: {e}"));
        let _ = fd.close().await;
        bytes?
    };
    if let Some(parent) = local.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await.with_context(|| format!("could not make {}", parent.display()))?;
    }
    tokio::fs::write(local, &bytes).await.with_context(|| format!("could not write {}", local.display()))?;
    done.bytes += bytes.len() as u64;
    Ok(())
}

async fn push(afc: &mut AfcClient, local: &Path, is_dir: bool, path: &str, done: &mut Transfer) -> Result<()> {
    if is_dir {
        match afc.get_file_info_raw(path).await {
            Ok(info) if info.get("st_ifmt").map(String::as_str) == Some("S_IFDIR") => {}
            Ok(_) => bail!("{path} is a file in the container; give a folder path to copy the folder to"),
            Err(_) => afc_step("folder creation", path, afc.mk_dir(path)).await?,
        }
        let mut dir = tokio::fs::read_dir(local).await.with_context(|| format!("could not read {}", local.display()))?;
        let mut children: Vec<(PathBuf, bool)> = Vec::new();
        while let Some(e) = dir.next_entry().await? {
            let t = e.file_type().await?;
            if t.is_dir() || t.is_file() {
                children.push((e.path(), t.is_dir()));
            }
        }
        children.sort();
        for (child, child_dir) in children {
            Box::pin(push(afc, &child, child_dir, &join(path, &file_name(&child)), done)).await?;
        }
        return Ok(());
    }
    count(done)?;
    let bytes = tokio::fs::read(local).await.with_context(|| format!("could not read {}", local.display()))?;
    let mut fd = afc_step("file open", path, afc.open(path, AfcFopenMode::WrOnly)).await?;
    let wrote = fd.write_entire(&bytes).await.map_err(|e| anyhow!("writing {path} failed: {e}"));
    let closed = fd.close().await.map_err(|e| anyhow!("writing {path} failed: {e}"));
    wrote.and(closed)?;
    done.bytes += bytes.len() as u64;
    Ok(())
}

fn is_connection_error(e: &anyhow::Error) -> bool {
    let t = format!("{e:#}");
    t.contains("connection") || t.contains("tunnel")
}

fn count(done: &mut Transfer) -> Result<()> {
    done.files += 1;
    if done.files > MAX_FILES {
        bail!("stopped after {MAX_FILES} files, with {} copied: copy a smaller folder", MAX_FILES);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_paths() {
        let c = ContainerScope::Container;
        assert_eq!(remote_path("", c).unwrap(), "/");
        assert_eq!(remote_path("Documents/a.json", c).unwrap(), "/Documents/a.json");
        assert_eq!(remote_path("/Library//Caches/./x", c).unwrap(), "/Library/Caches/x");
        assert!(remote_path("/Documents/../Library", c).is_err());
        let d = ContainerScope::Documents;
        assert_eq!(remote_path("/", d).unwrap(), "/");
        assert_eq!(remote_path("/Documents/x", d).unwrap(), "/Documents/x");
        assert!(remote_path("/Library/x", d).is_err());
        assert!(remote_path("/Documentsx", d).is_err());
        assert_eq!(join("/", "a"), "/a");
        assert_eq!(join("/D", "a"), "/D/a");
    }

    #[test]
    fn reads_file_info() {
        let info = std::collections::HashMap::from([
            ("st_ifmt".to_string(), "S_IFREG".to_string()),
            ("st_size".to_string(), "42".to_string()),
            ("st_mtime".to_string(), "1700000000123456789".to_string()),
        ]);
        let e = entry("a.json".into(), &info);
        assert_eq!((e.kind, e.size, e.modified), ("file", 42, Some(1_700_000_000)));
    }
}
