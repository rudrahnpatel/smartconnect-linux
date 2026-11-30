//! Connects to the phone's NFSv3 server over mutual TLS and lists a directory.
//!
//! This is the core the FUSE layer will sit on. The ports and the phone's fingerprint come from the
//! `cmd=1001` File Station handshake (done by the daemon); here they are inputs so the path can be
//! driven directly for testing against a phone.

use anyhow::{Context, Result};
use nfs3_client::Nfs3Connection;
use nfs3_client::Nfs3ConnectionBuilder;
use nfs3_client::tokio::TokioIo;
use nfs3_types::nfs3::{GETATTR3args, LOOKUP3args, Nfs3Result, READ3args, READDIRPLUS3args, diropargs3, filename3};
use tokio::net::TcpStream;

use crate::cert::Identity;
use crate::tls::{TlsNfsConnector, client_config};

/// The concrete NFS-over-TLS connection type (NFSv3 carried over our pinned-mutual-TLS stream).
pub type NfsConn = Nfs3Connection<TokioIo<tokio_rustls::client::TlsStream<TcpStream>>>;

/// Where the phone's NFS server is, as returned by the handshake.
#[derive(Clone)]
pub struct MountTarget {
    pub ip: String,
    pub mount_port: u16,
    pub nfs_port: u16,
    /// The phone server certificate fingerprint to pin.
    pub fingerprint: String,
    /// Export path, e.g. `/sdcard`.
    pub path: String,
}

/// Opens the fingerprint-pinned mutual-TLS connection and mounts the phone's NFS export.
pub async fn connect(id: &Identity, t: &MountTarget) -> Result<NfsConn> {
    // Make sure a process-default crypto provider exists (some rustls/tokio-rustls paths look it up).
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = client_config(id, &t.fingerprint)?;
    let connector = TlsNfsConnector::new(config);
    Nfs3ConnectionBuilder::new(connector, &t.ip, &t.path)
        .mount_port(t.mount_port)
        .nfs3_port(t.nfs_port)
        .connect_from_privileged_port(false)
        .mount()
        .await
        .context("mounting the phone's NFS export over TLS")
}

/// Mounts the phone's export over TLS and prints the names in its root directory.
pub async fn list_root(id: &Identity, t: &MountTarget) -> Result<()> {
    let mut conn = connect(id, t).await?;
    let root = conn.root_nfs_fh3();
    let args = READDIRPLUS3args {
        dir: root,
        cookie: 0,
        cookieverf: Default::default(),
        dircount: 8192,
        maxcount: 32768,
    };
    match conn.readdirplus(&args).await.context("READDIRPLUS on the root")? {
        Nfs3Result::Ok(ok) => {
            for entry in ok.reply.entries.into_inner() {
                println!("{}", String::from_utf8_lossy(entry.name.0.as_ref()));
            }
        }
        Nfs3Result::Err((code, _)) => {
            anyhow::bail!("the phone returned an NFS error for READDIRPLUS: {code:?}");
        }
    }

    conn.unmount().await.ok();
    Ok(())
}

/// Bytes asked for per READ.
const READ_CHUNK: u32 = 128 * 1024;

/// `phone_path` (e.g. `/sdcard/DCIM/a.jpg`) relative to the export `export` (e.g. `/sdcard`), as
/// its path components. `None` if it lies outside the export or has `.`/`..`/empty components.
pub fn components_under(export: &str, phone_path: &str) -> Option<Vec<String>> {
    let export = export.trim_end_matches('/');
    let rest = phone_path.strip_prefix(export)?;
    if !rest.starts_with('/') {
        return None;
    }
    let parts: Vec<String> = rest.split('/').filter(|p| !p.is_empty()).map(str::to_owned).collect();
    if parts.is_empty() || parts.iter().any(|p| p == "." || p == ".." || p.contains('\0')) {
        return None;
    }
    Some(parts)
}

/// Copies one file from the phone (`phone_path`, absolute, under the export) to `out`, a local file
/// path. Writes to `out` + `.part` first and renames when complete. Returns the byte count.
pub async fn get_file(id: &Identity, t: &MountTarget, phone_path: &str, out: &std::path::Path) -> Result<u64> {
    use tokio::io::AsyncWriteExt;
    let parts = components_under(&t.path, phone_path)
        .with_context(|| format!("{phone_path} is not a file under the phone's export {}", t.path))?;
    let mut conn = connect(id, t).await?;
    let mut fh = conn.root_nfs_fh3();
    for name in &parts {
        let args = LOOKUP3args { what: diropargs3 { dir: fh, name: filename3::from(name.as_bytes()) } };
        fh = match conn.lookup(&args).await.context("LOOKUP")? {
            Nfs3Result::Ok(ok) => ok.object,
            Nfs3Result::Err((code, _)) => anyhow::bail!("the phone has no {phone_path} ({code:?})"),
        };
    }
    // The phone's server pads READ replies past the end and may never set `eof` (OBSERVED), so the
    // file's size from GETATTR bounds the copy.
    let size = match conn.getattr(&GETATTR3args { object: fh.clone() }).await.context("GETATTR")? {
        Nfs3Result::Ok(ok) => ok.obj_attributes.size,
        Nfs3Result::Err((code, _)) => anyhow::bail!("the phone returned an NFS error for GETATTR: {code:?}"),
    };
    let part = {
        let mut p = out.as_os_str().to_owned();
        p.push(".part");
        std::path::PathBuf::from(p)
    };
    let mut file = tokio::fs::File::create(&part).await.with_context(|| format!("creating {}", part.display()))?;
    let mut offset = 0u64;
    let result: Result<()> = async {
        while offset < size {
            let want = READ_CHUNK.min(u32::try_from(size - offset).unwrap_or(READ_CHUNK));
            let args = READ3args { file: fh.clone(), offset, count: want };
            match conn.read(&args).await.context("READ")? {
                Nfs3Result::Ok(ok) => {
                    let data = ok.data.as_ref();
                    let data = &data[..data.len().min((size - offset) as usize)];
                    if data.is_empty() {
                        anyhow::bail!("the phone sent no data at offset {offset} of {size}");
                    }
                    file.write_all(data).await?;
                    offset += data.len() as u64;
                }
                Nfs3Result::Err((code, _)) => anyhow::bail!("the phone returned an NFS error for READ: {code:?}"),
            }
        }
        file.flush().await?;
        Ok(())
    }
    .await;
    conn.unmount().await.ok();
    if let Err(e) = result {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(e);
    }
    tokio::fs::rename(&part, out).await.with_context(|| format!("moving into {}", out.display()))?;
    Ok(offset)
}

#[cfg(test)]
mod tests {
    use super::components_under;

    #[test]
    fn paths_under_the_export() {
        assert_eq!(components_under("/sdcard", "/sdcard/DCIM/a.jpg"), Some(vec!["DCIM".into(), "a.jpg".into()]));
        assert_eq!(components_under("/sdcard/", "/sdcard/a.jpg"), Some(vec!["a.jpg".into()]));
        assert_eq!(components_under("/sdcard", "/sdcardx/a.jpg"), None);
        assert_eq!(components_under("/sdcard", "/sdcard/../etc/passwd"), None);
        assert_eq!(components_under("/sdcard", "/sdcard"), None);
        assert_eq!(components_under("/sdcard", "/data/a"), None);
    }
}
