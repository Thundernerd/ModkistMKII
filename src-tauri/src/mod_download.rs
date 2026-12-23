use std::path::Path;

use crate::modio_client::ModioState;

const PLATFORM_HEADER: &str = "windows";

pub fn with_api_key(url: &str, api_key: &str) -> String {
    if url.contains("api_key=") {
        return url.to_string();
    }

    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}api_key={api_key}")
}

pub async fn download_modfile(
    state: &ModioState,
    download_url: &str,
    destination: &Path,
    expected_size: Option<u64>,
) -> Result<(), String> {
    log::info!("Downloading mod file to {}", destination.display());

    if let Some(token) = state.session_token() {
        if let Ok(()) = download_with_bearer(download_url, destination, expected_size, &token).await
        {
            return Ok(());
        }
        log::debug!("OAuth mod download failed, retrying with game API key");
    }

    let api_key = state.api_key()?;
    let request_url = with_api_key(download_url, api_key);
    download_with_api_key(&request_url, destination, expected_size).await
}

async fn download_with_bearer(
    download_url: &str,
    destination: &Path,
    expected_size: Option<u64>,
    token: &str,
) -> Result<(), String> {
    let response = reqwest::Client::new()
        .get(download_url)
        .header("X-Modio-Platform", PLATFORM_HEADER)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| format!("Mod download request failed: {e}"))?;

    write_download_response(response, destination, expected_size).await
}

async fn download_with_api_key(
    request_url: &str,
    destination: &Path,
    expected_size: Option<u64>,
) -> Result<(), String> {
    let response = reqwest::Client::new()
        .get(request_url)
        .header("X-Modio-Platform", PLATFORM_HEADER)
        .send()
        .await
        .map_err(|e| format!("Mod download request failed: {e}"))?;

    write_download_response(response, destination, expected_size).await
}

async fn write_download_response(
    response: reqwest::Response,
    destination: &Path,
    expected_size: Option<u64>,
) -> Result<(), String> {
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("Mod download failed while reading response: {e}"))?;

    if !status.is_success() {
        let preview = String::from_utf8_lossy(&bytes[..bytes.len().min(300)]);
        return Err(format!(
            "Mod download failed with status {status}. {preview}"
        ));
    }

    if bytes.is_empty() {
        return Err("The downloaded mod file is empty. Sign in to mod.io. Then try again.".into());
    }

    if let Some(expected) = expected_size {
        if expected > 0 && bytes.len() as u64 != expected {
            return Err(format!(
                "Download incomplete: received {} bytes, expected {expected}. Sign in to mod.io. Then try again.",
                bytes.len()
            ));
        }
    }

    write_downloaded_file(destination, &bytes)?;

    log::info!(
        "Downloaded {} bytes to {}",
        bytes.len(),
        destination.display()
    );
    Ok(())
}

/// Writes the downloaded bytes to `destination`, creating its parent
/// directory first if it is missing. The caller creates that directory before
/// the download starts, but it lives in the OS temp directory, and Windows
/// Storage Sense, disk-cleanup tools or a user clearing %TEMP% can remove it
/// while the download runs, which made the write fail with "The system cannot
/// find the path specified" (issue #322).
fn write_downloaded_file(destination: &Path, bytes: &[u8]) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        if let Some(parent) = destination.parent() {
            if !parent.exists() {
                // Deliberately warn, so it reaches Sentry: recurrences tell us
                // whether downloads need to move out of the OS temp directory.
                log::warn!(
                    "Download directory {} was removed during the download; recreating it",
                    parent.display()
                );
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(destination, bytes)
    };

    write().map_err(|e| {
        format!(
            "Did not write downloaded mod file to {}: {e}",
            destination.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "modkist-mod-download-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn writes_downloaded_file_when_its_directory_was_removed() {
        let dir = test_dir("removed");
        std::fs::create_dir_all(&dir).unwrap();
        // Simulates %TEMP% cleanup removing the directory mid-download.
        std::fs::remove_dir_all(&dir).unwrap();
        let destination = dir.join("1_2_mod.zip");

        write_downloaded_file(&destination, b"zip bytes").unwrap();

        assert_eq!(std::fs::read(&destination).unwrap(), b"zip bytes");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn writes_downloaded_file_into_existing_directory() {
        let dir = test_dir("existing");
        std::fs::create_dir_all(&dir).unwrap();
        let destination = dir.join("1_2_mod.zip");

        write_downloaded_file(&destination, b"zip bytes").unwrap();

        assert_eq!(std::fs::read(&destination).unwrap(), b"zip bytes");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reports_destination_when_write_fails() {
        let dir = test_dir("blocked");
        std::fs::create_dir_all(&dir).unwrap();
        // A file where the parent directory should be makes the write fail.
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"").unwrap();
        let destination = blocker.join("1_2_mod.zip");

        let error = write_downloaded_file(&destination, b"zip bytes").unwrap_err();

        assert!(error.starts_with("Did not write downloaded mod file to "));
        assert!(error.contains("1_2_mod.zip"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn appends_api_key_query_param() {
        assert_eq!(
            with_api_key(
                "https://g-1.modapi.io/v1/games/1/mods/2/files/3/download",
                "abc"
            ),
            "https://g-1.modapi.io/v1/games/1/mods/2/files/3/download?api_key=abc"
        );
        assert_eq!(
            with_api_key("https://example.com/file?foo=bar", "abc"),
            "https://example.com/file?foo=bar&api_key=abc"
        );
    }
}
