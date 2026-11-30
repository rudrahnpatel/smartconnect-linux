//! Files the phone sends with Smart Connect's **Send files** (phone → PC), saved to Downloads.
//!
//! The phone offers them on service 2 like a clipboard image (see `docs/protocol/file-exchange.md`
//! §3), but with `serviceId` 0 instead of 9: `{cmd:2, serviceId:0, port, fingerprint, token,
//! autoDownload:false, …}` (OBSERVED). Its transfer stays at 0 % until the PC pulls the offer, so
//! the daemon pulls it straight away with the fex client, writes every file into `SmartConnect/` in
//! the XDG download directory (never overwriting: `name (1).ext`, …) and shows a desktop notification. The client
//! reports success to the phone only after the whole archive arrived.

use std::collections::HashSet;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde_json::Value;
use tracing::{info, warn};

use crate::notifications::Notifier;

/// `FileExSendData.serviceId` of a **Send files** offer (clipboard images use 9).
pub const SEND_FILES_SERVICE: i64 = 0;
/// Largest transfer we accept (the client keeps the archive in memory).
const MAX_BYTES: usize = smartconnect_fex::client::DEFAULT_MAX_BYTES;

/// Offers being pulled, by port, so a repeated advert isn't pulled twice.
static IN_FLIGHT: Mutex<Option<HashSet<u16>>> = Mutex::new(None);

/// A service 2 frame from the phone at `phone`: if it is a Send files offer, receive it.
pub fn on_file_ex(phone: IpAddr, data: &Value, notifier: Option<Arc<Notifier>>) {
    if data.get("serviceId").and_then(Value::as_i64) != Some(SEND_FILES_SERVICE) {
        return;
    }
    let port = data.get("port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0);
    let fingerprint = data.get("fingerprint").and_then(Value::as_str).filter(|f| !f.is_empty());
    let (Some(port), Some(fingerprint)) = (port, fingerprint) else {
        warn!("send files: the phone's offer has no port or fingerprint");
        return;
    };
    if !IN_FLIGHT.lock().unwrap().get_or_insert_with(HashSet::new).insert(port) {
        return;
    }
    let offer = smartconnect_fex::client::Offer {
        host: phone,
        port,
        fingerprint: fingerprint.to_owned(),
        token: data.get("token").and_then(Value::as_str).unwrap_or_default().to_owned(),
    };
    tokio::spawn(async move {
        let result = receive(&offer).await;
        IN_FLIGHT.lock().unwrap().get_or_insert_with(HashSet::new).remove(&port);
        let (summary, body) = match &result {
            Ok(saved) => {
                info!(files = saved.len(), dir = %receive_dir().display(), "send files: saved what the phone sent");
                ("Received from your phone".to_owned(), describe(saved))
            }
            Err(e) => {
                warn!("send files: receiving the phone's files failed: {e:#}");
                ("Couldn't receive files from your phone".to_owned(), format!("{e:#}"))
            }
        };
        if let Some(n) = notifier {
            n.notify_info(&summary, &body).await;
        }
    });
}

/// Pulls the offer and writes its files into the download directory; returns the saved paths.
async fn receive(offer: &smartconnect_fex::client::Offer) -> Result<Vec<PathBuf>> {
    let pulled = smartconnect_fex::client::pull(offer, MAX_BYTES).await?;
    let entries = smartconnect_fex::zip::read_all(&pulled.archive)?;
    let dir = receive_dir();
    tokio::task::spawn_blocking(move || save_all(&dir, &entries)).await?
}

fn save_all(dir: &Path, entries: &[smartconnect_fex::zip::Entry]) -> Result<Vec<PathBuf>> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut saved = Vec::new();
    for e in entries {
        let Some(rel) = safe_relative(&e.name) else {
            warn!(name = ?e.name, "send files: skipping an entry with an unsafe name");
            continue;
        };
        if e.name.ends_with('/') {
            continue; // a directory entry; its files create it
        }
        let target = dir.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        saved.push(write_new(&target, &e.data)?);
    }
    Ok(saved)
}

/// Writes `data` to `path`, or to `name (1).ext`, `name (2).ext`, … if it exists. Never overwrites.
fn write_new(path: &Path, data: &[u8]) -> Result<PathBuf> {
    for n in 0..1000 {
        let candidate = if n == 0 { path.to_path_buf() } else { numbered(path, n) };
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(mut f) => {
                f.write_all(data).with_context(|| format!("writing {}", candidate.display()))?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("creating {}", candidate.display())),
        }
    }
    anyhow::bail!("too many files named like {}", path.display())
}

/// The first of `path`, `name (1).ext`, `name (2).ext`, … that doesn't exist yet.
pub fn free_path(path: &Path) -> Result<PathBuf> {
    (0..1000)
        .map(|n| if n == 0 { path.to_path_buf() } else { numbered(path, n) })
        .find(|p| !p.exists())
        .with_context(|| format!("too many files named like {}", path.display()))
}

/// `dir/photo.jpg` → `dir/photo (n).jpg`; `dir/archive.tar.gz` → `dir/archive.tar (n).gz`.
fn numbered(path: &Path, n: u32) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let name = match path.extension() {
        Some(ext) => format!("{stem} ({n}).{}", ext.to_string_lossy()),
        None => format!("{stem} ({n})"),
    };
    path.with_file_name(name)
}

/// The entry name as a relative path made only of normal components, none of them hidden.
/// `None` for absolute paths, `..`, empty names, backslashes or NUL bytes.
fn safe_relative(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains(['\\', '\0']) {
        return None;
    }
    let path = Path::new(name.trim_end_matches('/'));
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(part) if !part.to_string_lossy().starts_with('.') => out.push(part),
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// Where received files go: `SmartConnect/` in the download directory.
pub fn receive_dir() -> PathBuf {
    downloads_dir().join("SmartConnect")
}

/// The XDG download directory (`XDG_DOWNLOAD_DIR` in `user-dirs.dirs`), else `~/Downloads`.
pub fn downloads_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".config"));
    std::fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|text| parse_user_dirs(&text, &home))
        .unwrap_or_else(|| home.join("Downloads"))
}

fn parse_user_dirs(text: &str, home: &Path) -> Option<PathBuf> {
    let line = text.lines().map(str::trim).find(|l| l.starts_with("XDG_DOWNLOAD_DIR="))?;
    let value = line.trim_start_matches("XDG_DOWNLOAD_DIR=").trim_matches('"');
    let path = match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    path.is_absolute().then_some(path)
}

fn describe(saved: &[PathBuf]) -> String {
    let dir = receive_dir();
    let shown = |p: &PathBuf| p.strip_prefix(&dir).unwrap_or(p).display().to_string();
    match saved {
        [] => "The transfer held no files.".to_owned(),
        [one] => format!("{} saved to {}", shown(one), dir.display()),
        many => format!("{} files saved to {}: {}", many.len(), dir.display(), many.iter().take(3).map(shown).collect::<Vec<_>>().join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_names() {
        assert_eq!(safe_relative("IMG_1.jpg"), Some(PathBuf::from("IMG_1.jpg")));
        assert_eq!(safe_relative("Folder/a b.pdf"), Some(PathBuf::from("Folder/a b.pdf")));
        assert_eq!(safe_relative("Folder/"), Some(PathBuf::from("Folder")));
        for bad in ["", "/etc/passwd", "../x", "a/../../x", ".hidden", "a/.ssh/k", "a\\b", "a\0b", "./x"] {
            assert_eq!(safe_relative(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn numbering() {
        assert_eq!(numbered(Path::new("/d/photo.jpg"), 2), PathBuf::from("/d/photo (2).jpg"));
        assert_eq!(numbered(Path::new("/d/README"), 1), PathBuf::from("/d/README (1)"));
    }

    #[test]
    fn user_dirs() {
        let home = Path::new("/home/u");
        let text = "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Téléchargements\"\n";
        assert_eq!(parse_user_dirs(text, home), Some(PathBuf::from("/home/u/Téléchargements")));
        assert_eq!(parse_user_dirs("XDG_DOWNLOAD_DIR=\"/data/dl\"", home), Some(PathBuf::from("/data/dl")));
        assert_eq!(parse_user_dirs("XDG_DOWNLOAD_DIR=\"rel\"", home), None);
        assert_eq!(parse_user_dirs("", home), None);
    }

    #[test]
    fn saves_without_overwriting() {
        let dir = std::env::temp_dir().join(format!("sc-recv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let entries = vec![
            smartconnect_fex::zip::Entry { name: "a.txt".into(), data: b"one".to_vec() },
            smartconnect_fex::zip::Entry { name: "a.txt".into(), data: b"two".to_vec() },
            smartconnect_fex::zip::Entry { name: "../evil".into(), data: b"x".to_vec() },
            smartconnect_fex::zip::Entry { name: "sub/b.txt".into(), data: b"three".to_vec() },
        ];
        let saved = save_all(&dir, &entries).unwrap();
        assert_eq!(saved, vec![dir.join("a.txt"), dir.join("a (1).txt"), dir.join("sub/b.txt")]);
        assert_eq!(std::fs::read(dir.join("a (1).txt")).unwrap(), b"two");
        assert!(!dir.parent().unwrap().join("evil").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
