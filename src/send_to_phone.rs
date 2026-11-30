//! Sends PC files to the phone the way the phone's own **Send files** reaches the PC: a fex offer.
//!
//! The PC is the fex server (`smartconnect_fex::server`, served on the daemon's port by
//! `crate::fex_host`); the phone is told where to fetch with a service 2 message like the clipboard
//! image offer, but with `serviceId` 0 (direct send) instead of 9. Verified on a motorola edge 70 max
//! (Smart Connect 09.0.4): the phone accepts, downloads and reports the transfer complete.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tracing::info;

use crate::server::Daemon;

/// fex `cmd` for "download from the PC" (as the clipboard image offer uses).
const FEX_CMD_DOWNLOAD_FROM_PC: i64 = 1;
/// `FileExSendData.serviceId` of a direct send (the phone's own offers use it).
const SEND_FILES_SERVICE: i64 = 0;
/// The fex service id.
const SERVICE_FILE_EX: i64 = 2;
/// Largest total we offer in one go (the zip is built in memory).
const MAX_TOTAL: u64 = 256 * 1024 * 1024;

/// Offers `paths` (regular files) to the connected phone. Returns the message sent.
pub fn send(daemon: &Daemon, paths: &[String]) -> Result<Value> {
    if !daemon.is_connected() {
        bail!("phone not connected");
    }
    if paths.is_empty() {
        bail!("no files given");
    }
    let mut files = Vec::new();
    let mut total = 0u64;
    for p in paths {
        let path = Path::new(p);
        let meta = std::fs::metadata(path).with_context(|| format!("{p}"))?;
        if !meta.is_file() {
            bail!("{p} is not a regular file");
        }
        total += meta.len();
        if total > MAX_TOTAL {
            bail!("the files are over the {} MB limit", MAX_TOTAL / 1024 / 1024);
        }
        let name = path.file_name().context("no file name")?.to_string_lossy().into_owned();
        let data = std::fs::read(path).with_context(|| format!("reading {p}"))?;
        files.push(smartconnect_fex::server::OutFile { mime_type: mime_of(&name).to_owned(), name, data });
    }
    let (port, fingerprint) = daemon.clipboard.fex_endpoint().context("no fex endpoint configured")?;
    let offer = daemon.clipboard.fex().offer(&files, "", "");
    let msg = json!({
        "ver": "1.0",
        "cmd": FEX_CMD_DOWNLOAD_FROM_PC,
        "serviceId": SEND_FILES_SERVICE,
        "requestId": offer.task_id,
        "port": port,
        "fingerprint": fingerprint,
        "token": offer.token,
        "fexId": 0,
        "autoDownload": false,
    });
    info!(files = files.len(), bytes = total, "send files: offering PC files to the phone");
    let _ = daemon.to_phone.send((SERVICE_FILE_EX, msg.clone()));
    Ok(msg)
}

/// A MIME type from the file extension (`application/octet-stream` when unknown).
fn mime_of(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "ogg" | "opus" => "audio/ogg",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain",
        "zip" => "application/zip",
        "apk" => "application/vnd.android.package-archive",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}
