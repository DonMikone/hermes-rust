//! The web UI asset (ADR 0004): `HERMES_RS_WEBUI_DIR`, else `<home>/cache/webui/<version>/`,
//! downloaded on first use from the release, verified against the release `checksums.txt`
//! (SHA-256) and extracted atomically.

use std::path::{Path, PathBuf};

/// Release download base.
pub const RELEASE_BASE: &str = "https://github.com/donmikone/hermes-rust/releases/download";

/// `hermes-rs-webui_<ver>.tar.gz`.
pub fn asset_name(version: &str) -> String {
    format!("hermes-rs-webui_{version}.tar.gz")
}

/// Where the UI is served from.
pub fn webui_dir(home: &Path, version: &str) -> PathBuf {
    match std::env::var_os("HERMES_RS_WEBUI_DIR").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => home.join("cache").join("webui").join(version),
    }
}

/// The digest `checksums.txt` (sha256sum format) lists for `name`.
pub fn checksum_for(checksums: &str, name: &str) -> Option<String> {
    checksums.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let (sum, file) = (it.next()?, it.next()?);
        (file.trim_start_matches('*') == name && sum.len() == 64).then(|| sum.to_lowercase())
    })
}

/// Make sure `dir` holds the UI, downloading `<base>/v<ver>/…` when `index.html` is missing.
pub async fn ensure(dir: &Path, base: &str, version: &str) -> Result<(), String> {
    if dir.join("index.html").is_file() {
        return Ok(());
    }
    let name = asset_name(version);
    let client = reqwest::Client::builder()
        .user_agent(format!("hermes-rs/{version}"))
        .build()
        .map_err(|e| e.to_string())?;
    let get = |url: String| {
        let client = client.clone();
        async move {
            let r = client
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("{url}: {e}"))?;
            if !r.status().is_success() {
                return Err(format!("{url}: HTTP {}", r.status().as_u16()));
            }
            r.bytes().await.map_err(|e| format!("{url}: {e}"))
        }
    };
    let sums = get(format!("{base}/v{version}/checksums.txt")).await?;
    let want = checksum_for(&String::from_utf8_lossy(&sums), &name)
        .ok_or_else(|| format!("checksums.txt has no entry for {name}"))?;
    let tarball = get(format!("{base}/v{version}/{name}")).await?;
    let got = crate::util::sha256_hex(&tarball);
    if got != want {
        return Err(format!(
            "SHA-256 mismatch for {name}: expected {want}, got {got}"
        ));
    }
    extract(&tarball, dir)
}

/// Extract a `.tar.gz` into `dir` (atomic rename; a single top-level folder is unwrapped).
pub fn extract(tarball: &[u8], dir: &Path) -> Result<(), String> {
    let parent = dir.parent().ok_or("invalid web UI directory")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = parent.join(format!(".webui-{}", uuid::Uuid::new_v4().simple()));
    let res = (|| {
        let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(tarball));
        ar.unpack(&tmp).map_err(|e| e.to_string())?;
        let mut root = tmp.clone();
        if !root.join("index.html").is_file() {
            let kids: Vec<PathBuf> = std::fs::read_dir(&tmp)
                .map_err(|e| e.to_string())?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            match kids.as_slice() {
                [only] if only.join("index.html").is_file() => root = only.clone(),
                _ => return Err("web UI archive has no index.html".to_string()),
            }
        }
        if dir.exists() {
            std::fs::remove_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&root, dir).map_err(|e| e.to_string())
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    fn tarball(top: Option<&str>) -> Vec<u8> {
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let path = top.map_or("index.html".to_string(), |t| format!("{t}/index.html"));
        let data = b"<html></html>";
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, path, &data[..]).unwrap();
        b.into_inner().unwrap().finish().unwrap()
    }

    async fn serve(tar: Vec<u8>, sums: String) -> String {
        let app = axum::Router::new()
            .route(
                "/v9.9.9/hermes-rs-webui_9.9.9.tar.gz",
                get(move || async move { tar.clone() }),
            )
            .route(
                "/v9.9.9/checksums.txt",
                get(move || async move { sums.clone() }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[test]
    fn checksum_lookup() {
        let s = format!(
            "{}  a.tar.gz\n{} *hermes-rs-webui_1.tar.gz\n",
            "a".repeat(64),
            "B".repeat(64)
        );
        assert_eq!(
            checksum_for(&s, "hermes-rs-webui_1.tar.gz"),
            Some("b".repeat(64))
        );
        assert_eq!(checksum_for(&s, "missing"), None);
    }

    #[tokio::test]
    async fn download_verifies_and_extracts() {
        let tar = tarball(Some("dist"));
        let sum = crate::util::sha256_hex(&tar);
        let base = serve(tar, format!("{sum}  hermes-rs-webui_9.9.9.tar.gz\n")).await;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("cache/webui/9.9.9");
        ensure(&target, &base, "9.9.9").await.unwrap();
        assert!(target.join("index.html").is_file());
        // Already present: no network needed.
        ensure(&target, "http://127.0.0.1:1", "9.9.9")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sha_mismatch_aborts_without_extracting() {
        let tar = tarball(None);
        let base = serve(
            tar,
            format!("{}  hermes-rs-webui_9.9.9.tar.gz\n", "0".repeat(64)),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("cache/webui/9.9.9");
        let e = ensure(&target, &base, "9.9.9").await.unwrap_err();
        assert!(
            e.starts_with("SHA-256 mismatch for hermes-rs-webui_9.9.9.tar.gz"),
            "{e}"
        );
        assert!(!target.exists());
        let leftovers = std::fs::read_dir(dir.path().join("cache/webui"))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(leftovers, 0);
    }
}
