//! Share Hub: the phone's shared shelf of files, mirrored on this PC.
//!
//! Neither side sends file bytes here. A device announces files on File Station (service 168) with
//! `cmd 2001` (`syncFileItems`), the receiver acknowledges with `cmd 102001`, and the other side
//! fetches a file it wants over File Station NFS (see `docs/protocol/file-exchange.md` §4):
//!
//! - **Phone → PC:** items the phone adds are kept in `hub.json`; *Save* runs
//!   `smartconnect-files get` on the item's `/sdcard/…` path into `Downloads/SmartConnect`.
//! - **PC → phone:** files added on the PC are copied into a private hub folder, which is shared
//!   read-only to the phone as `/ShareHub` by a supervised `smartconnect-files serve`, and announced
//!   with paths inside that export. The phone fetches them when the user opens them in its hub.
//!
//! The phone sends `cmd 2005` at every connect; we answer it by announcing our items again
//! (INFERRED: it asks for the peer's hub).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::server::Daemon;

/// File Station, where Share Hub messages travel.
pub const SERVICE_FILE_STATION: i64 = 168;
const CMD_SYNC: i64 = 2001;
const CMD_REMOVE: i64 = 2002;
const CMD_HUB_REQUEST: i64 = 2005;
/// A receiver acknowledges `cmd` with `ACK_BASE + cmd` (OBSERVED: 102001 for 2001).
const ACK_BASE: i64 = 100_000;
/// The export name the phone sees for the PC's hub files.
const LABEL: &str = "/ShareHub";
/// `deviceType` of a PC in an announcement (the phone uses 1 for itself; 2 was accepted).
const DEVICE_TYPE_PC: i64 = 2;

/// A file the phone put in its hub.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PhoneItem {
    pub file_id: String,
    pub name: String,
    /// Absolute path on the phone, e.g. `/sdcard/DCIM/Camera/IMG_1.jpg`.
    pub path: String,
    pub size: u64,
    pub file_type: i64,
    /// Milliseconds since the epoch.
    pub time: i64,
    pub device: String,
    /// The phone's JPEG thumbnail, base64 without line breaks (may be empty).
    #[serde(default)]
    pub icon: String,
}

/// A file this PC put in the hub (a copy lives in the hub folder under `name`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PcItem {
    pub file_id: String,
    pub name: String,
    pub size: u64,
    pub time: i64,
    /// Where the user added it from (informational).
    pub source: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    phone: Vec<PhoneItem>,
    pc: Vec<PcItem>,
}

struct Hub {
    dir: PathBuf,
    stored: Stored,
    serve: Option<tokio::process::Child>,
    /// Why the hub folder can't be shared right now, if it can't.
    serve_problem: Option<String>,
}

static HUB: Mutex<Option<Hub>> = Mutex::new(None);

/// Saves run one at a time: each `get` does its own File Station handshake, and the phone drops
/// overlapping ones (OBSERVED: two of three parallel saves failed with a closed TLS connection).
static SAVE_QUEUE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// Runs `f` on the hub state, loading it from `<state dir>/share-hub/` on first use.
fn with_hub<T>(daemon: &Daemon, f: impl FnOnce(&mut Hub) -> T) -> T {
    let mut guard = HUB.lock().unwrap();
    let hub = guard.get_or_insert_with(|| {
        let dir = daemon.session_dir.parent().map(Path::to_path_buf).unwrap_or_else(|| daemon.session_dir.clone()).join("share-hub");
        let stored = std::fs::read(dir.join("hub.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Hub { dir, stored, serve: None, serve_problem: None }
    });
    f(hub)
}

impl Hub {
    fn files_dir(&self) -> PathBuf {
        self.dir.join("files")
    }

    fn save(&self) {
        let result = std::fs::create_dir_all(&self.dir)
            .and_then(|_| std::fs::write(self.dir.join("hub.json"), serde_json::to_vec_pretty(&self.stored).unwrap_or_default()));
        if let Err(e) = result {
            warn!("share hub: saving {} failed: {e}", self.dir.display());
        }
    }

    /// Starts `smartconnect-files serve` on the hub folder unless it is already running.
    fn ensure_serving(&mut self) {
        if let Some(child) = &mut self.serve {
            match child.try_wait() {
                Ok(None) => return,
                Ok(Some(status)) => {
                    self.serve_problem = Some(format!(
                        "sharing the hub folder stopped ({status}); is a PC folder already shared with the phone? Only one share can run at a time"
                    ));
                }
                Err(_) => {}
            }
        }
        let files = self.files_dir();
        if let Err(e) = std::fs::create_dir_all(&files) {
            self.serve_problem = Some(format!("creating {}: {e}", files.display()));
            return;
        }
        let bin = crate::helpers::binary("smartconnect-files");
        let spawned = tokio::process::Command::new(&bin)
            .arg("serve")
            .arg("--sharedir")
            .arg(&files)
            .args(["--read-only", "--label", LABEL])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn();
        match spawned {
            Ok(child) => {
                info!("share hub: sharing the hub folder with the phone as {LABEL}");
                self.serve = Some(child);
                self.serve_problem = None;
            }
            Err(e) => self.serve_problem = Some(format!("starting {}: {e}", bin.display())),
        }
    }
}

/// A service 168 frame from the phone. Only Share Hub commands are handled here.
pub fn on_file_station(daemon: &Daemon, data: &Value) {
    let Some(cmd) = data.get("cmd").and_then(Value::as_i64) else { return };
    let inner = || -> Option<Value> {
        match data.get("data")? {
            Value::String(s) if !s.is_empty() => serde_json::from_str(s).ok(),
            Value::String(_) => None,
            other => Some(other.clone()),
        }
    };
    match cmd {
        CMD_SYNC => {
            let Some(body) = inner() else { return };
            let items = parse_items(&body);
            let ids: Vec<Value> = items.iter().map(|i| json!({ "extra": "", "fileId": i.file_id, "syncStatus": 0 })).collect();
            with_hub(daemon, |hub| {
                for item in items.iter().cloned() {
                    hub.stored.phone.retain(|p| p.file_id != item.file_id);
                    hub.stored.phone.insert(0, item);
                }
                hub.save();
            });
            info!(files = items.len(), "share hub: the phone added files");
            send(daemon, ACK_BASE + CMD_SYNC, json!({ "fileIds": ids }));
        }
        CMD_REMOVE => {
            let body = inner().unwrap_or(Value::Null);
            let gone = removed_ids(&body);
            info!(files = gone.len(), "share hub: the phone removed files");
            if gone.is_empty() {
                warn!("share hub: a remove (2002) without recognisable file ids; keys: {:?}", body.as_object().map(|o| o.keys().collect::<Vec<_>>()));
            }
            with_hub(daemon, |hub| {
                hub.stored.phone.retain(|p| !gone.iter().any(|g| same_id(g, &p.file_id)));
                hub.save();
            });
        }
        CMD_HUB_REQUEST => announce_all(daemon),
        c if c == ACK_BASE + CMD_SYNC => {
            if let Some(body) = inner() {
                let statuses: Vec<i64> = body.get("fileIds").and_then(Value::as_array).map(|a| a.iter().filter_map(|f| f.get("syncStatus").and_then(Value::as_i64)).collect()).unwrap_or_default();
                info!(?statuses, "share hub: the phone acknowledged our files");
            }
        }
        _ => {}
    }
}

/// Announces every PC item to the phone (after a connect, or when the phone asks).
pub fn announce_all(daemon: &Daemon) {
    let items = with_hub(daemon, |hub| {
        if hub.stored.pc.is_empty() {
            return Vec::new();
        }
        hub.ensure_serving();
        hub.stored.pc.clone()
    });
    if !items.is_empty() && daemon.is_connected() {
        announce(daemon, CMD_SYNC, &items);
    }
}

fn announce(daemon: &Daemon, cmd: i64, items: &[PcItem]) {
    let id = &daemon.identity;
    let list: Vec<Value> = items
        .iter()
        .map(|i| {
            let path = format!("{LABEL}/{}", i.name);
            json!({
                "content": "", "extra": "",
                "createTime": i.time, "updateTime": i.time,
                "device": { "deviceId": id.real_device_id, "deviceName": android_b64(id.device_name.as_bytes()), "deviceType": DEVICE_TYPE_PC },
                "fileId": i.file_id,
                "fileName": android_b64(i.name.as_bytes()),
                "filePath": android_b64(path.as_bytes()),
                "fileSize": i.size, "fileSource": 0, "fileType": file_type(&i.name),
                "iconBase64": "",
            })
        })
        .collect();
    send(daemon, cmd, json!({ "size": list.len(), "syncFileItems": list }));
}

/// Sends a File Station message whose `data` is a JSON string, as the phone does.
fn send(daemon: &Daemon, cmd: i64, body: Value) {
    let _ = daemon.to_phone.send((SERVICE_FILE_STATION, json!({ "ver": "1.0", "cmd": cmd, "data": body.to_string() })));
}

/// The hub as JSON for the control socket.
pub fn list(daemon: &Daemon) -> Value {
    with_hub(daemon, |hub| {
        if !hub.stored.pc.is_empty() {
            hub.ensure_serving();
        }
        json!({
            "ok": true,
            "connected": daemon.is_connected(),
            "phone": hub.stored.phone,
            "pc": hub.stored.pc,
            "problem": hub.serve_problem,
        })
    })
}

/// Copies `paths` into the hub folder and announces them to the phone.
pub fn add(daemon: &Daemon, paths: &[String]) -> Result<usize> {
    if paths.is_empty() {
        bail!("no files given");
    }
    let added = with_hub(daemon, |hub| -> Result<Vec<PcItem>> {
        let files = hub.files_dir();
        std::fs::create_dir_all(&files).with_context(|| format!("creating {}", files.display()))?;
        let mut added = Vec::new();
        for p in paths {
            let src = Path::new(p);
            let meta = std::fs::metadata(src).with_context(|| p.clone())?;
            if !meta.is_file() {
                bail!("{p} is not a regular file");
            }
            let name = src.file_name().context("no file name")?.to_string_lossy().into_owned();
            let target = crate::received_files::free_path(&files.join(&name))?;
            std::fs::copy(src, &target).with_context(|| format!("copying {p}"))?;
            let name = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let item = PcItem {
                file_id: format!("{}.{}", daemon.identity.real_device_id, android_b64(format!("{LABEL}/{name}").as_bytes())),
                name,
                size: meta.len(),
                time: now_ms(),
                source: p.clone(),
            };
            hub.stored.pc.insert(0, item.clone());
            added.push(item);
        }
        hub.save();
        hub.ensure_serving();
        Ok(added)
    })?;
    if daemon.is_connected() {
        announce(daemon, CMD_SYNC, &added);
    }
    Ok(added.len())
}

/// Removes an item: a PC item is deleted from the hub folder and the phone is told (2002, INFERRED
/// shape); a phone item is only forgotten here.
pub fn remove(daemon: &Daemon, file_id: &str) -> Result<()> {
    let pc = with_hub(daemon, |hub| -> Result<Option<PcItem>> {
        let pc = hub.stored.pc.iter().position(|i| same_id(&i.file_id, file_id)).map(|i| hub.stored.pc.remove(i));
        if let Some(item) = &pc {
            let _ = std::fs::remove_file(hub.files_dir().join(&item.name));
        } else {
            let before = hub.stored.phone.len();
            hub.stored.phone.retain(|i| !same_id(&i.file_id, file_id));
            if hub.stored.phone.len() == before {
                bail!("no such item in the hub");
            }
        }
        hub.save();
        Ok(pc)
    })?;
    if let Some(item) = pc {
        if daemon.is_connected() {
            announce(daemon, CMD_REMOVE, &[item]);
        }
    }
    Ok(())
}

/// Starts copying a phone item into `Downloads/SmartConnect`; the outcome is a notification.
pub fn save(daemon: &Daemon, file_id: &str) -> Result<PathBuf> {
    let item = with_hub(daemon, |hub| hub.stored.phone.iter().find(|i| same_id(&i.file_id, file_id)).cloned()).context("no such phone item in the hub")?;
    if !daemon.is_connected() {
        bail!("phone not connected");
    }
    let dir = crate::received_files::receive_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = Path::new(&item.name).file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.starts_with('.')).unwrap_or_else(|| "file".to_owned());
    let out = crate::received_files::free_path(&dir.join(&name))?;
    let notifier = daemon.notifier.get().cloned();
    let bin = crate::helpers::binary("smartconnect-files");
    let target = out.clone();
    tokio::spawn(async move {
        let _turn = SAVE_QUEUE.acquire().await;
        let run = || {
            tokio::process::Command::new(&bin)
                .args(["get", "--phone-path", &item.path, "--out"])
                .arg(&target)
                .stdin(std::process::Stdio::null())
                .output()
        };
        let mut result = run().await;
        if matches!(&result, Ok(o) if !o.status.success()) {
            // One retry: a handshake can lose a race with the phone's own File Station traffic.
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            result = run().await;
        }
        let (summary, body) = match result {
            Ok(o) if o.status.success() => {
                info!(file = %target.display(), "share hub: saved a phone file");
                ("Saved from your phone".to_owned(), format!("{} saved to {}", item.name, dir.display()))
            }
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("unknown error").to_owned();
                warn!("share hub: saving {} failed: {last}", item.path);
                let _ = std::fs::remove_file(&target);
                ("Couldn't save from your phone".to_owned(), last)
            }
            Err(e) => ("Couldn't save from your phone".to_owned(), format!("starting {}: {e}", bin.display())),
        };
        if let Some(n) = notifier {
            n.notify_info(&summary, &body).await;
        }
    });
    Ok(out)
}

/// Reads the `syncFileItems` of a 2001 body into phone items, decoding the Base64 fields.
fn parse_items(body: &Value) -> Vec<PhoneItem> {
    let Some(list) = body.get("syncFileItems").and_then(Value::as_array) else { return Vec::new() };
    list.iter()
        .filter_map(|it| {
            let s = |k: &str| it.get(k).and_then(Value::as_str).unwrap_or_default();
            let file_id = s("fileId").to_owned();
            if file_id.is_empty() {
                return None;
            }
            Some(PhoneItem {
                name: decode_b64(s("fileName")).unwrap_or_else(|| s("fileName").to_owned()),
                path: decode_b64(s("filePath")).unwrap_or_default(),
                size: it.get("fileSize").and_then(Value::as_u64).unwrap_or(0),
                file_type: it.get("fileType").and_then(Value::as_i64).unwrap_or(0),
                time: it.get("updateTime").or_else(|| it.get("createTime")).and_then(Value::as_i64).unwrap_or(0),
                device: it.pointer("/device/deviceName").and_then(Value::as_str).and_then(decode_b64).unwrap_or_default(),
                icon: s("iconBase64").split_whitespace().collect(),
                file_id,
            })
        })
        .collect()
}

/// File ids named by a remove (2002): `fileIds[].fileId` or `syncFileItems[].fileId`.
fn removed_ids(body: &Value) -> Vec<String> {
    ["fileIds", "syncFileItems"]
        .iter()
        .filter_map(|k| body.get(*k).and_then(Value::as_array))
        .flatten()
        .filter_map(|f| f.get("fileId").and_then(Value::as_str).or_else(|| f.as_str()).map(str::to_owned))
        .collect()
}

/// Android `Base64.DEFAULT`: standard alphabet, 76-column lines, trailing newline.
fn android_b64(bytes: &[u8]) -> String {
    let flat = B64.encode(bytes);
    let mut out = String::with_capacity(flat.len() + flat.len() / 76 + 1);
    for chunk in flat.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push('\n');
    }
    out
}

fn decode_b64(s: &str) -> Option<String> {
    let flat: String = s.split_whitespace().collect();
    B64.decode(flat).ok().and_then(|b| String::from_utf8(b).ok())
}

/// The phone's `fileType` for a name (1 = image, OBSERVED; others INFERRED as 0).
fn file_type(name: &str) -> i64 {
    let lower = name.to_ascii_lowercase();
    if [".jpg", ".jpeg", ".png", ".gif", ".webp", ".heic", ".bmp"].iter().any(|e| lower.ends_with(e)) { 1 } else { 0 }
}

/// File ids end in Android Base64's newline; compare them without surrounding whitespace.
fn same_id(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_base64_wraps_like_the_phone() {
        // The phone's own fileName for this name (OBSERVED), with its trailing newline.
        assert_eq!(android_b64(b"IMG_20261129_185140482.jpg"), "SU1HXzIwMjYxMTI5XzE4NTE0MDQ4Mi5qcGc=\n");
        let long = android_b64(&[b'a'; 100]);
        assert!(long.lines().all(|l| l.len() <= 76));
        assert_eq!(decode_b64(&long).unwrap(), "a".repeat(100));
    }

    #[test]
    fn parses_a_phone_sync() {
        let body = json!({ "size": 1, "syncFileItems": [{
            "fileId": "<device-id>.L3NkY2FyZC9hLmpwZw==\n",
            "fileName": "YS5qcGc=\n", "filePath": "L3NkY2FyZC9hLmpwZw==\n",
            "fileSize": 12, "fileType": 1, "createTime": 5, "updateTime": 6,
            "iconBase64": "/9j/\nAAA=\n",
            "device": { "deviceId": "<device-id>", "deviceName": "cGhvbmU=\n", "deviceType": 1 }
        }]});
        let items = parse_items(&body);
        assert_eq!(items.len(), 1);
        let i = &items[0];
        assert_eq!((i.name.as_str(), i.path.as_str(), i.size, i.time, i.device.as_str(), i.icon.as_str()), ("a.jpg", "/sdcard/a.jpg", 12, 6, "phone", "/9j/AAA="));
    }

    #[test]
    fn remove_ids_in_either_shape() {
        assert_eq!(removed_ids(&json!({ "fileIds": [{ "fileId": "a" }, "b"] })), vec!["a", "b"]);
        assert_eq!(removed_ids(&json!({ "syncFileItems": [{ "fileId": "c" }] })), vec!["c"]);
        assert!(removed_ids(&json!({})).is_empty());
    }
}
