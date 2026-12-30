use crate::perflog::PerfLogger;
use crate::security::verify_host_not_private;
use crate::ytdlp;
use futures_util::StreamExt;
use reqwest::redirect::Policy;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::Command;
use url::Url;

/// Strictly official yt-dlp GitHub Releases API endpoint.
const OFFICIAL_RELEASE_API: &str = "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest";
const OFFICIAL_REPO_PREFIX: &str = "https://github.com/yt-dlp/yt-dlp/releases/download/";
/// Strictly official Deno GitHub Releases API endpoint (on-demand JS runtime for yt-dlp).
const DENO_RELEASE_API: &str = "https://api.github.com/repos/denoland/deno/releases/latest";
const DENO_REPO_PREFIX: &str = "https://github.com/denoland/deno/releases/download/";
/// Strictly official AmpEar GitHub Releases API endpoint (app update check / fallback).
const AMPEAR_RELEASE_API: &str = "https://api.github.com/repos/Josewcab/AmpEar/releases/latest";

const MAX_CHECKSUMS_BYTES: usize = 512 * 1024;
const MAX_BINARY_BYTES: u64 = 50 * 1024 * 1024;
const MAX_DENO_ZIP_BYTES: u64 = 100 * 1024 * 1024;
const MAX_DENO_BIN_BYTES: u64 = 180 * 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Serialize)]
pub struct YtdlpUpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub official_source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct YtdlpUpdateResult {
    pub version: String,
    pub sha256_short: String,
    pub installed_path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct JsRuntimeInstallResult {
    pub kind: String,
    pub version: String,
    pub sha256_short: String,
    pub installed_path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct JsRuntimeStatusInfo {
    pub installed: bool,
    pub kind: String,
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppUpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub can_auto_install: bool,
    pub is_portable: bool,
    pub platform: String,
    pub release_url: String,
    pub notes: String,
}

pub fn current_platform_tag() -> String {
    if cfg!(target_os = "macos") {
        "macos".to_string()
    } else if cfg!(target_os = "windows") {
        "windows".to_string()
    } else {
        "linux".to_string()
    }
}

#[cfg(target_os = "windows")]
fn platform_asset_name() -> &'static str {
    "yt-dlp.exe"
}

#[cfg(target_os = "macos")]
fn platform_asset_name() -> &'static str {
    "yt-dlp_macos"
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn platform_asset_name() -> &'static str {
    "yt-dlp_linux_aarch64"
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(all(target_os = "linux", target_arch = "aarch64"))))]
fn platform_asset_name() -> &'static str {
    "yt-dlp_linux"
}

#[cfg(target_os = "windows")]
fn installed_binary_name() -> &'static str {
    "yt-dlp.exe"
}

#[cfg(not(target_os = "windows"))]
fn installed_binary_name() -> &'static str {
    "yt-dlp"
}

/// Strictly allow ONLY official GitHub hosts over HTTPS (no third-party mirrors or HTTP).
fn is_allowed_official_url(url: &Url) -> bool {
    if url.scheme() != "https" || url.username() != "" || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "api.github.com"
            | "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    )
}

fn build_official_client() -> Result<reqwest::Client, String> {
    let redirect_policy = Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("Demasiadas redirecciones al descargar yt-dlp.");
        }
        if !is_allowed_official_url(attempt.url()) {
            return attempt.error("Redirección bloqueada: host fuera de GitHub oficial.");
        }
        attempt.follow()
    });

    reqwest::Client::builder()
        .redirect(redirect_policy)
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(12))
        .user_agent(format!("AmpEar/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("No se pudo iniciar cliente HTTP seguro: {}", e))
}

fn is_valid_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 32
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn parse_date_version(ver: &str) -> Option<Vec<u32>> {
    let trimmed = ver.trim().trim_start_matches('v');
    let parts: Vec<u32> = trimmed
        .split('.')
        .map(|p| p.parse::<u32>().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.len() >= 3 {
        Some(parts)
    } else {
        None
    }
}

pub fn version_is_newer(current: &str, latest: &str) -> bool {
    let cur = current.trim();
    let lat = latest.trim();
    if lat.is_empty() {
        return false;
    }
    if cur.is_empty() || cur.eq_ignore_ascii_case("unknown") || cur == "?" {
        return true;
    }
    match (parse_date_version(cur), parse_date_version(lat)) {
        (Some(c), Some(l)) => l > c,
        _ => cur != lat,
    }
}

/// Parses yt-dlp's official `SHA2-256SUMS` manifest for the exact target filename.
pub fn parse_sha256sums_for_asset(manifest: &str, asset_name: &str) -> Option<String> {
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(raw_name) = parts.next() else {
            continue;
        };
        let clean_name = raw_name.trim_start_matches('*');
        if clean_name == asset_name
            && hash.len() == 64
            && hash.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

struct OfficialReleaseAssets {
    tag: String,
    binary_url: Url,
    checksums_url: Url,
}

async fn fetch_official_release(client: &reqwest::Client) -> Result<OfficialReleaseAssets, String> {
    let api_url =
        Url::parse(OFFICIAL_RELEASE_API).map_err(|_| "URL de GitHub API inválida.".to_string())?;
    verify_host_not_private(&api_url).await?;

    let resp = client
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("No se pudo conectar con GitHub oficial: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!(
            "GitHub devolvió estado HTTP {} al comprobar yt-dlp.",
            resp.status().as_u16()
        ));
    }

    let body = resp
        .bytes()
        .await
        .map_err(|e| format!("Error leyendo respuesta de GitHub: {}", e))?;
    let json: Value = serde_json::from_slice(&body)
        .map_err(|_| "Respuesta JSON de GitHub no válida.".to_string())?;

    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !is_valid_release_tag(&tag) {
        return Err("Etiqueta de versión oficial no válida.".to_string());
    }

    let assets = json
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "La release oficial no contiene archivos adjuntos.".to_string())?;

    let target_bin = platform_asset_name();
    let mut binary_url: Option<Url> = None;
    let mut checksums_url: Option<Url> = None;

    for asset in assets {
        let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let dl = asset
            .get("browser_download_url")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !dl.starts_with(OFFICIAL_REPO_PREFIX) {
            continue;
        }
        let Ok(parsed) = Url::parse(dl) else {
            continue;
        };
        if !is_allowed_official_url(&parsed) {
            continue;
        }
        if name == target_bin {
            binary_url = Some(parsed);
        } else if name == "SHA2-256SUMS" {
            checksums_url = Some(parsed);
        }
    }

    let binary_url = binary_url.ok_or_else(|| {
        format!(
            "No se encontró '{}' en la release oficial {}.",
            target_bin, tag
        )
    })?;
    let checksums_url = checksums_url.ok_or_else(|| {
        "No se encontró SHA2-256SUMS en la release oficial (descarga cancelada por seguridad)."
            .to_string()
    })?;

    Ok(OfficialReleaseAssets {
        tag,
        binary_url,
        checksums_url,
    })
}

pub async fn check_official_ytdlp_update(
    current_version: &str,
    perf: &PerfLogger,
) -> Result<YtdlpUpdateInfo, String> {
    let t0 = Instant::now();
    let client = build_official_client()?;
    let release = fetch_official_release(&client).await?;
    let update_available = version_is_newer(current_version, &release.tag);

    perf.log(
        "ytdlp.update.check",
        &format!(
            "current={} latest={} available={} ms={}",
            current_version,
            release.tag,
            update_available,
            t0.elapsed().as_millis()
        ),
    );

    Ok(YtdlpUpdateInfo {
        current_version: current_version.to_string(),
        latest_version: release.tag,
        update_available,
        official_source: "github.com/yt-dlp/yt-dlp".to_string(),
    })
}

pub async fn install_official_ytdlp_update(
    update_dir: &Path,
    perf: &PerfLogger,
) -> Result<YtdlpUpdateResult, String> {
    let t0 = Instant::now();
    let client = build_official_client()?;
    let release = fetch_official_release(&client).await?;

    // 1. Download & parse official SHA2-256SUMS
    verify_host_not_private(&release.checksums_url).await?;
    let sums_resp = client
        .get(release.checksums_url.clone())
        .send()
        .await
        .map_err(|e| format!("No se pudo descargar SHA2-256SUMS oficial: {}", e))?;
    if !sums_resp.status().is_success() {
        return Err(format!(
            "Error HTTP {} al descargar SHA2-256SUMS oficial.",
            sums_resp.status().as_u16()
        ));
    }
    let sums_bytes = sums_resp
        .bytes()
        .await
        .map_err(|e| format!("Error leyendo SHA2-256SUMS: {}", e))?;
    if sums_bytes.len() > MAX_CHECKSUMS_BYTES {
        return Err("Archivo SHA2-256SUMS demasiado grande.".to_string());
    }
    let sums_text = String::from_utf8_lossy(&sums_bytes);
    let expected_sha = parse_sha256sums_for_asset(&sums_text, platform_asset_name())
        .ok_or_else(|| {
            format!(
                "SHA2-256SUMS oficial no contiene firma para '{}'.",
                platform_asset_name()
            )
        })?;

    // 2. Prepare confined target directory
    fs::create_dir_all(update_dir)
        .map_err(|e| format!("No se pudo crear carpeta de yt-dlp: {}", e))?;
    let canon_dir = fs::canonicalize(update_dir)
        .map_err(|e| format!("No se pudo resolver carpeta de yt-dlp: {}", e))?;

    let final_path = canon_dir.join(installed_binary_name());
    let temp_path = canon_dir.join(format!("{}.new", installed_binary_name()));
    let backup_path = canon_dir.join(format!("{}.old", installed_binary_name()));

    // Refuse symlink targets inside update directory
    for p in [&final_path, &temp_path, &backup_path] {
        if let Ok(meta) = fs::symlink_metadata(p) {
            if meta.file_type().is_symlink() {
                return Err("Ruta de actualización bloqueada (enlace simbólico).".to_string());
            }
        }
    }

    // 3. Stream-download official binary while computing SHA-256
    verify_host_not_private(&release.binary_url).await?;
    let bin_resp = client
        .get(release.binary_url.clone())
        .send()
        .await
        .map_err(|e| format!("No se pudo descargar yt-dlp oficial: {}", e))?;
    if !bin_resp.status().is_success() {
        return Err(format!(
            "Error HTTP {} al descargar binario oficial de yt-dlp.",
            bin_resp.status().as_u16()
        ));
    }
    if let Some(len) = bin_resp.content_length() {
        if len > MAX_BINARY_BYTES {
            return Err("El binario excede el límite máximo permitido (50 MB).".to_string());
        }
    }

    let mut file = fs::File::create(&temp_path)
        .map_err(|e| format!("No se pudo crear archivo temporal: {}", e))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut stream = bin_resp.bytes_stream();

    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                drop(file);
                let _ = fs::remove_file(&temp_path);
                return Err(format!("Error descargando yt-dlp oficial: {}", e));
            }
        };
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_BINARY_BYTES {
            drop(file);
            let _ = fs::remove_file(&temp_path);
            return Err("Descarga abortada: tamaño mayor de 50 MB.".to_string());
        }
        hasher.update(&chunk);
        if let Err(e) = file.write_all(&chunk) {
            drop(file);
            let _ = fs::remove_file(&temp_path);
            return Err(format!("Error escribiendo binario temporal: {}", e));
        }
    }
    if let Err(e) = file.flush() {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(format!("Error finalizando escritura: {}", e));
    }
    drop(file);

    // 4. Verify SHA-256 bit-for-bit
    let actual_sha = encode_hex_lower(&hasher.finalize());
    if actual_sha != expected_sha {
        let _ = fs::remove_file(&temp_path);
        perf.log(
            "ytdlp.update.sha_mismatch",
            &format!("expected={} actual={}", &expected_sha[..12], &actual_sha[..12]),
        );
        return Err(
            "Verificación SHA-256 fallida: el archivo descargado no coincide con la firma oficial."
                .to_string(),
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o755));
    }

    // 5. Smoke-test new binary with --version BEFORE touching the existing working binary
    let verified_ver = match ytdlp::check_ytdlp_version(Some(&temp_path), perf).await {
        Ok(v) if !v.is_empty() => v,
        Ok(_) => {
            let _ = fs::remove_file(&temp_path);
            return Err("El nuevo yt-dlp no devolvió una versión válida.".to_string());
        }
        Err(e) => {
            let _ = fs::remove_file(&temp_path);
            return Err(format!(
                "El binario verificado no pudo ejecutarse en la prueba previa: {}",
                e
            ));
        }
    };

    // 6. Safe atomic swap with rollback
    let _ = fs::remove_file(&backup_path);
    let had_existing = final_path.exists();
    if had_existing {
        if let Err(e) = fs::rename(&final_path, &backup_path) {
            let _ = fs::remove_file(&temp_path);
            return Err(format!(
                "No se pudo reemplazar yt-dlp (puede estar en uso ahora mismo): {}",
                e
            ));
        }
    }

    if let Err(e) = fs::rename(&temp_path, &final_path) {
        if had_existing {
            let _ = fs::rename(&backup_path, &final_path);
        }
        let _ = fs::remove_file(&temp_path);
        return Err(format!("No se pudo instalar la nueva versión: {}", e));
    }
    let _ = fs::remove_file(&backup_path);

    let sha_short = actual_sha.chars().take(12).collect::<String>();
    perf.log(
        "ytdlp.update.ok",
        &format!(
            "tag={} ver={} bytes={} sha256={} ms={}",
            release.tag,
            verified_ver,
            downloaded,
            sha_short,
            t0.elapsed().as_millis()
        ),
    );

    Ok(YtdlpUpdateResult {
        version: verified_ver,
        sha256_short: sha_short,
        installed_path: final_path,
    })
}

// ---- Official On-Demand JS Runtime Installer (Deno from github.com/denoland/deno) ----

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
fn deno_platform_asset_name() -> &'static str {
    "deno-x86_64-pc-windows-msvc.zip"
}

#[cfg(all(target_os = "windows", not(target_arch = "x86_64")))]
fn deno_platform_asset_name() -> &'static str {
    "deno-x86_64-pc-windows-msvc.zip"
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn deno_platform_asset_name() -> &'static str {
    "deno-aarch64-apple-darwin.zip"
}

#[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
fn deno_platform_asset_name() -> &'static str {
    "deno-x86_64-apple-darwin.zip"
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn deno_platform_asset_name() -> &'static str {
    "deno-aarch64-unknown-linux-gnu.zip"
}

#[cfg(all(
    not(target_os = "windows"),
    not(target_os = "macos"),
    not(all(target_os = "linux", target_arch = "aarch64"))
))]
fn deno_platform_asset_name() -> &'static str {
    "deno-x86_64-unknown-linux-gnu.zip"
}

#[cfg(target_os = "windows")]
fn deno_installed_binary_name() -> &'static str {
    "deno.exe"
}

#[cfg(not(target_os = "windows"))]
fn deno_installed_binary_name() -> &'static str {
    "deno"
}

/// Parses a single-file `.sha256sum` payload across all official release formats:
/// - GNU coreutils: `<64-hex>  <filename>`
/// - PowerShell `Get-FileHash | Format-List` (used by Deno Windows releases):
///   `Algorithm : SHA256` / `Hash : <64-hex>` / `Path : ...\deno-x86_64-pc-windows-msvc.zip`
/// - BSD `shasum`: `SHA256 (<filename>) = <64-hex>`
/// - Bare `<64-hex>`
pub fn parse_single_sha256sum(content: &str, expected_asset: &str) -> Option<String> {
    if let Some(matched) = parse_sha256sums_for_asset(content, expected_asset) {
        return Some(matched);
    }

    // PowerShell Format-List (`Hash : <64-hex>`)
    let mut ps_hash: Option<String> = None;
    let mut ps_path_ok = true;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some((lhs, rhs)) = trimmed.split_once(':') {
            let key = lhs.trim();
            let val = rhs.trim();
            if key.eq_ignore_ascii_case("Hash")
                && val.len() == 64
                && val.chars().all(|c| c.is_ascii_hexdigit())
            {
                ps_hash = Some(val.to_ascii_lowercase());
            } else if key.eq_ignore_ascii_case("Path") {
                ps_path_ok = val.ends_with(expected_asset);
            }
        }
    }
    if let Some(h) = ps_hash {
        if ps_path_ok {
            return Some(h);
        }
        return None;
    }

    // BSD `SHA256 (asset) = <64-hex>` or bare `<64-hex>`
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((lhs, rhs)) = trimmed.split_once('=') {
            let hash = rhs.trim();
            if lhs.contains(expected_asset)
                && hash.len() == 64
                && hash.chars().all(|c| c.is_ascii_hexdigit())
            {
                return Some(hash.to_ascii_lowercase());
            }
        }
        let token = trimmed.split_whitespace().next()?;
        if token.len() == 64 && token.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(token.to_ascii_lowercase());
        }
    }
    None
}

/// Safely extracts a single flat executable (`deno.exe` / `deno`) from a verified ZIP archive.
/// Rejects path traversal, nested paths, and oversized entries (zip-bomb defense).
pub fn extract_single_binary_from_zip(
    zip_path: &Path,
    expected_entry: &str,
    dest_path: &Path,
    max_bytes: u64,
) -> Result<u64, String> {
    let zip_file = fs::File::open(zip_path)
        .map_err(|e| format!("No se pudo abrir archivo ZIP de Deno: {}", e))?;
    let mut archive = zip::ZipArchive::new(zip_file)
        .map_err(|e| format!("Archivo ZIP de Deno no válido: {}", e))?;

    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|e| format!("Error leyendo entrada ZIP: {}", e))?;
        let Ok(raw_name) = entry.name() else {
            continue;
        };
        let name = raw_name.into_owned();
        if name.contains('/') || name.contains('\\') || name.contains("..") {
            continue;
        }
        if name != expected_entry {
            continue;
        }
        if entry.size() > max_bytes {
            return Err("El ejecutable dentro del ZIP excede el límite permitido.".to_string());
        }

        let mut out = fs::File::create(dest_path)
            .map_err(|e| format!("No se pudo crear binario temporal de Deno: {}", e))?;
        let mut limited = entry.by_ref().take(max_bytes + 1);
        let written = std::io::copy(&mut limited, &mut out)
            .map_err(|e| format!("Error extrayendo binario de Deno: {}", e))?;
        if written > max_bytes || written == 0 {
            drop(out);
            let _ = fs::remove_file(dest_path);
            return Err("Tamaño extraído de Deno fuera de rango seguro.".to_string());
        }
        out.flush()
            .map_err(|e| format!("Error finalizando extracción de Deno: {}", e))?;
        return Ok(written);
    }

    Err(format!(
        "No se encontró '{}' dentro del paquete oficial de Deno.",
        expected_entry
    ))
}

async fn check_deno_binary_version(bin_path: &Path) -> Result<String, String> {
    let mut cmd = Command::new(bin_path);
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.arg("--version");
    let output = tokio::time::timeout(Duration::from_secs(12), cmd.output())
        .await
        .map_err(|_| "Tiempo agotado verificando deno --version.".to_string())?
        .map_err(|e| format!("No se pudo ejecutar Deno en la prueba previa: {}", e))?;

    if !output.status.success() {
        return Err("Deno devolvió error en la comprobación --version.".to_string());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_line = stdout.lines().next().unwrap_or("").trim();
    let ver = first_line
        .strip_prefix("deno ")
        .unwrap_or(first_line)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if ver.is_empty() {
        return Err("Deno no devolvió una versión reconocible.".to_string());
    }
    Ok(ver)
}

async fn fetch_official_deno_release(
    client: &reqwest::Client,
) -> Result<OfficialReleaseAssets, String> {
    let api_url =
        Url::parse(DENO_RELEASE_API).map_err(|_| "URL de GitHub API inválida.".to_string())?;
    verify_host_not_private(&api_url).await?;

    let resp = client
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("No se pudo conectar con GitHub oficial de Deno: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!(
            "GitHub devolvió HTTP {} al consultar Deno oficial.",
            resp.status().as_u16()
        ));
    }

    let body = resp
        .bytes()
        .await
        .map_err(|e| format!("Error leyendo respuesta de GitHub: {}", e))?;
    let json: Value = serde_json::from_slice(&body)
        .map_err(|_| "Respuesta JSON de GitHub no válida.".to_string())?;

    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !is_valid_release_tag(&tag) {
        return Err("Etiqueta de versión oficial de Deno no válida.".to_string());
    }

    let assets = json
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "La release oficial de Deno no contiene archivos.".to_string())?;

    let target_zip = deno_platform_asset_name();
    let target_sum = format!("{}.sha256sum", target_zip);
    let mut binary_url: Option<Url> = None;
    let mut checksums_url: Option<Url> = None;

    for asset in assets {
        let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let dl = asset
            .get("browser_download_url")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !dl.starts_with(DENO_REPO_PREFIX) {
            continue;
        }
        let Ok(parsed) = Url::parse(dl) else {
            continue;
        };
        if !is_allowed_official_url(&parsed) {
            continue;
        }
        if name == target_zip {
            binary_url = Some(parsed);
        } else if name == target_sum {
            checksums_url = Some(parsed);
        }
    }

    let binary_url = binary_url.ok_or_else(|| {
        format!(
            "No se encontró '{}' en la release oficial de Deno {}.",
            target_zip, tag
        )
    })?;
    let checksums_url = checksums_url.ok_or_else(|| {
        format!(
            "No se encontró '{}' en la release oficial de Deno (descarga cancelada por seguridad).",
            target_sum
        )
    })?;

    Ok(OfficialReleaseAssets {
        tag,
        binary_url,
        checksums_url,
    })
}

pub async fn install_official_js_runtime(
    update_dir: &Path,
    perf: &PerfLogger,
) -> Result<JsRuntimeInstallResult, String> {
    let t0 = Instant::now();
    let client = build_official_client()?;
    let release = fetch_official_deno_release(&client).await?;

    // 1. Download & parse official .sha256sum
    verify_host_not_private(&release.checksums_url).await?;
    let sums_resp = client
        .get(release.checksums_url.clone())
        .send()
        .await
        .map_err(|e| format!("No se pudo descargar firma SHA-256 de Deno: {}", e))?;
    if !sums_resp.status().is_success() {
        return Err(format!(
            "Error HTTP {} al descargar firma SHA-256 oficial de Deno.",
            sums_resp.status().as_u16()
        ));
    }
    let sums_bytes = sums_resp
        .bytes()
        .await
        .map_err(|e| format!("Error leyendo firma SHA-256 de Deno: {}", e))?;
    if sums_bytes.len() > MAX_CHECKSUMS_BYTES {
        return Err("Archivo de firma SHA-256 demasiado grande.".to_string());
    }
    let sums_text = String::from_utf8_lossy(&sums_bytes);
    let expected_sha = parse_single_sha256sum(&sums_text, deno_platform_asset_name())
        .ok_or_else(|| "Firma SHA-256 oficial de Deno inválida.".to_string())?;

    // 2. Prepare confined target directory (`bin/js/`)
    fs::create_dir_all(update_dir)
        .map_err(|e| format!("No se pudo crear carpeta de complemento JS: {}", e))?;
    let canon_dir = fs::canonicalize(update_dir)
        .map_err(|e| format!("No se pudo resolver carpeta de complemento JS: {}", e))?;

    let bin_name = deno_installed_binary_name();
    let final_path = canon_dir.join(bin_name);
    let temp_bin_path = canon_dir.join(format!("{}.new", bin_name));
    let backup_path = canon_dir.join(format!("{}.old", bin_name));
    let temp_zip_path = canon_dir.join("deno.zip.part");

    for p in [&final_path, &temp_bin_path, &backup_path, &temp_zip_path] {
        if let Ok(meta) = fs::symlink_metadata(p) {
            if meta.file_type().is_symlink() {
                return Err("Ruta de instalación JS bloqueada (enlace simbólico).".to_string());
            }
        }
    }

    // 3. Stream-download official ZIP while computing SHA-256
    verify_host_not_private(&release.binary_url).await?;
    let zip_resp = client
        .get(release.binary_url.clone())
        .send()
        .await
        .map_err(|e| format!("No se pudo descargar Deno oficial: {}", e))?;
    if !zip_resp.status().is_success() {
        return Err(format!(
            "Error HTTP {} al descargar Deno oficial.",
            zip_resp.status().as_u16()
        ));
    }
    if let Some(len) = zip_resp.content_length() {
        if len > MAX_DENO_ZIP_BYTES {
            return Err("El paquete de Deno excede el límite máximo permitido (100 MB).".to_string());
        }
    }

    let mut file = fs::File::create(&temp_zip_path)
        .map_err(|e| format!("No se pudo crear archivo temporal de Deno: {}", e))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut stream = zip_resp.bytes_stream();

    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                drop(file);
                let _ = fs::remove_file(&temp_zip_path);
                return Err(format!("Error descargando Deno oficial: {}", e));
            }
        };
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_DENO_ZIP_BYTES {
            drop(file);
            let _ = fs::remove_file(&temp_zip_path);
            return Err("Descarga de Deno abortada: tamaño mayor de 100 MB.".to_string());
        }
        hasher.update(&chunk);
        if let Err(e) = file.write_all(&chunk) {
            drop(file);
            let _ = fs::remove_file(&temp_zip_path);
            return Err(format!("Error escribiendo paquete temporal de Deno: {}", e));
        }
    }
    if let Err(e) = file.flush() {
        drop(file);
        let _ = fs::remove_file(&temp_zip_path);
        return Err(format!("Error finalizando descarga de Deno: {}", e));
    }
    drop(file);

    // 4. Verify SHA-256 BEFORE unzipping
    let actual_sha = encode_hex_lower(&hasher.finalize());
    if actual_sha != expected_sha {
        let _ = fs::remove_file(&temp_zip_path);
        perf.log(
            "js_runtime.install.sha_mismatch",
            &format!("expected={} actual={}", &expected_sha[..12], &actual_sha[..12]),
        );
        return Err(
            "Verificación SHA-256 fallida: el paquete de Deno no coincide con la firma oficial."
                .to_string(),
        );
    }

    // 5. Extract only the single flat deno executable safely
    let extract_res =
        extract_single_binary_from_zip(&temp_zip_path, bin_name, &temp_bin_path, MAX_DENO_BIN_BYTES);
    let _ = fs::remove_file(&temp_zip_path);
    let extracted_bytes = extract_res?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temp_bin_path, fs::Permissions::from_mode(0o755));
    }

    // 6. Smoke-test `deno --version` before swapping in place
    let verified_ver = match check_deno_binary_version(&temp_bin_path).await {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_file(&temp_bin_path);
            return Err(e);
        }
    };

    // 7. Atomic swap with rollback
    let _ = fs::remove_file(&backup_path);
    let had_existing = final_path.exists();
    if had_existing {
        if let Err(e) = fs::rename(&final_path, &backup_path) {
            let _ = fs::remove_file(&temp_bin_path);
            return Err(format!("No se pudo reemplazar el complemento JS actual: {}", e));
        }
    }
    if let Err(e) = fs::rename(&temp_bin_path, &final_path) {
        if had_existing {
            let _ = fs::rename(&backup_path, &final_path);
        }
        let _ = fs::remove_file(&temp_bin_path);
        return Err(format!("No se pudo activar el complemento JS: {}", e));
    }
    let _ = fs::remove_file(&backup_path);

    let sha_short = actual_sha.chars().take(12).collect::<String>();
    perf.log(
        "js_runtime.install.ok",
        &format!(
            "kind=deno tag={} ver={} zip_bytes={} bin_bytes={} sha256={} ms={}",
            release.tag,
            verified_ver,
            downloaded,
            extracted_bytes,
            sha_short,
            t0.elapsed().as_millis()
        ),
    );

    let clean_final_path = {
        #[cfg(target_os = "windows")]
        {
            let s = final_path.to_string_lossy();
            PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
        }
        #[cfg(not(target_os = "windows"))]
        {
            final_path.clone()
        }
    };

    Ok(JsRuntimeInstallResult {
        kind: "deno".to_string(),
        version: verified_ver,
        sha256_short: sha_short,
        installed_path: clean_final_path,
    })
}

/// Checks local JS runtime status; performs ZERO network calls when no runtime is installed.
pub async fn check_official_js_runtime_status(
    current_runtime: Option<&(String, PathBuf)>,
    perf: &PerfLogger,
) -> Result<JsRuntimeStatusInfo, String> {
    let Some((kind, bin_path)) = current_runtime else {
        return Ok(JsRuntimeStatusInfo {
            installed: false,
            kind: String::new(),
            current_version: String::new(),
            latest_version: String::new(),
            update_available: false,
        });
    };

    if kind != "deno" {
        return Ok(JsRuntimeStatusInfo {
            installed: true,
            kind: kind.clone(),
            current_version: "local".to_string(),
            latest_version: String::new(),
            update_available: false,
        });
    }

    let t0 = Instant::now();
    let current_ver = check_deno_binary_version(bin_path)
        .await
        .unwrap_or_else(|_| "unknown".to_string());
    let client = build_official_client()?;
    let release = fetch_official_deno_release(&client).await?;
    let latest_clean = release.tag.trim_start_matches('v').to_string();
    let update_available = version_is_newer(&current_ver, &latest_clean);

    perf.log(
        "js_runtime.update.check",
        &format!(
            "kind=deno current={} latest={} available={} ms={}",
            current_ver,
            latest_clean,
            update_available,
            t0.elapsed().as_millis()
        ),
    );

    Ok(JsRuntimeStatusInfo {
        installed: true,
        kind: "deno".to_string(),
        current_version: current_ver,
        latest_version: latest_clean,
        update_available,
    })
}

// ---- Official AmpEar GitHub Release Checker (Fallback for Portable / macOS / unsigned builds) ----

pub async fn check_official_app_release_fallback(
    is_portable: bool,
    perf: &PerfLogger,
) -> Result<AppUpdateInfo, String> {
    let t0 = Instant::now();
    let current = env!("CARGO_PKG_VERSION").to_string();
    let client = build_official_client()?;
    let api_url =
        Url::parse(AMPEAR_RELEASE_API).map_err(|_| "URL de GitHub API inválida.".to_string())?;
    verify_host_not_private(&api_url).await?;

    let resp = client
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("No se pudo comprobar actualizaciones de AmpEar: {}", e))?;

    if resp.status().as_u16() == 404 {
        // No public release published yet — cleanly report up to date
        return Ok(AppUpdateInfo {
            current_version: current.clone(),
            latest_version: current,
            update_available: false,
            can_auto_install: false,
            is_portable,
            platform: current_platform_tag(),
            release_url: "https://github.com/Josewcab/AmpEar/releases".to_string(),
            notes: String::new(),
        });
    }

    if !resp.status().is_success() {
        return Err(format!(
            "GitHub devolvió HTTP {} al comprobar versión de AmpEar.",
            resp.status().as_u16()
        ));
    }

    let body = resp
        .bytes()
        .await
        .map_err(|e| format!("Error leyendo release de AmpEar: {}", e))?;
    let json: Value = serde_json::from_slice(&body)
        .map_err(|_| "Respuesta JSON de GitHub no válida.".to_string())?;

    let raw_tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !is_valid_release_tag(raw_tag) {
        return Err("Etiqueta de versión de AmpEar no válida.".to_string());
    }
    let latest_clean = raw_tag.trim_start_matches('v').to_string();
    let update_available = version_is_newer(&current, &latest_clean);

    let html_url = json
        .get("html_url")
        .and_then(|v| v.as_str())
        .and_then(|raw| Url::parse(raw.trim()).ok())
        .filter(|parsed| {
            parsed.scheme() == "https"
                && parsed.host_str() == Some("github.com")
                && parsed.port().is_none()
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && (parsed.path() == "/Josewcab/AmpEar/releases"
                    || parsed.path().starts_with("/Josewcab/AmpEar/releases/"))
        })
        .map(|u| u.to_string())
        .unwrap_or_else(|| "https://github.com/Josewcab/AmpEar/releases".to_string());

    let notes = json
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(400)
        .collect::<String>();

    perf.log(
        "app.update.check_fallback",
        &format!(
            "current={} latest={} available={} portable={} ms={}",
            current,
            latest_clean,
            update_available,
            is_portable,
            t0.elapsed().as_millis()
        ),
    );

    Ok(AppUpdateInfo {
        current_version: current,
        latest_version: latest_clean,
        update_available,
        can_auto_install: false,
        is_portable,
        platform: current_platform_tag(),
        release_url: html_url,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_only_official_github_https_hosts() {
        assert!(is_allowed_official_url(
            &Url::parse("https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest").unwrap()
        ));
        assert!(is_allowed_official_url(
            &Url::parse("https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp.exe").unwrap()
        ));
        assert!(is_allowed_official_url(
            &Url::parse("https://objects.githubusercontent.com/github-production-release-asset/123").unwrap()
        ));
        assert!(is_allowed_official_url(
            &Url::parse("https://release-assets.githubusercontent.com/abc").unwrap()
        ));

        // Reject HTTP, lookalike hosts, local hosts, and arbitrary mirrors
        assert!(!is_allowed_official_url(
            &Url::parse("http://github.com/yt-dlp/yt-dlp/releases/download/x/yt-dlp.exe").unwrap()
        ));
        assert!(!is_allowed_official_url(
            &Url::parse("https://github.com.evil.example/yt-dlp.exe").unwrap()
        ));
        assert!(!is_allowed_official_url(
            &Url::parse("https://127.0.0.1/yt-dlp.exe").unwrap()
        ));
        assert!(!is_allowed_official_url(
            &Url::parse("https://mirror.randomsite.net/yt-dlp.exe").unwrap()
        ));
    }

    #[test]
    fn parses_official_sha256sums_manifest() {
        let sample = "\
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  yt-dlp_linux
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  yt-dlp.exe
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *yt-dlp_macos
short_invalid_hash  yt-dlp_broken
";
        assert_eq!(
            parse_sha256sums_for_asset(sample, "yt-dlp.exe"),
            Some("a".repeat(64))
        );
        assert_eq!(
            parse_sha256sums_for_asset(sample, "yt-dlp_macos"),
            Some("b".repeat(64))
        );
        assert_eq!(parse_sha256sums_for_asset(sample, "yt-dlp_broken"), None);
        assert_eq!(parse_sha256sums_for_asset(sample, "missing.exe"), None);
    }

    #[test]
    fn compares_ytdlp_date_versions() {
        assert!(version_is_newer("2026.03.17", "2026.12.12"));
        assert!(!version_is_newer("2026.12.12", "2026.12.12"));
        assert!(!version_is_newer("2026.12.12", "2026.03.17"));
        assert!(version_is_newer("unknown", "2026.12.12"));
        assert!(version_is_newer("2026.03.17", "2026.03.17.1"));
        assert!(version_is_newer("1.0.0", "1.0.1"));
        assert!(!version_is_newer("1.0.1", "1.0.0"));
    }

    #[test]
    fn parses_single_deno_sha256sum_formats() {
        let hex = "c".repeat(64);
        let with_name = format!("{}  deno-x86_64-pc-windows-msvc.zip\n", hex);
        assert_eq!(
            parse_single_sha256sum(&with_name, "deno-x86_64-pc-windows-msvc.zip"),
            Some(hex.clone())
        );
        let bare = format!("{}\n", hex.to_uppercase());
        assert_eq!(
            parse_single_sha256sum(&bare, "deno-x86_64-pc-windows-msvc.zip"),
            Some(hex.clone())
        );
        let ps_format = format!(
            "\r\nAlgorithm : SHA256\r\nHash      : {}\r\nPath      : C:\\a\\deno\\target\\release\\deno-x86_64-pc-windows-msvc.zip\r\n",
            hex.to_uppercase()
        );
        assert_eq!(
            parse_single_sha256sum(&ps_format, "deno-x86_64-pc-windows-msvc.zip"),
            Some(hex.clone())
        );
        let bsd_format = format!("SHA256 (deno-x86_64-pc-windows-msvc.zip) = {}\n", hex);
        assert_eq!(
            parse_single_sha256sum(&bsd_format, "deno-x86_64-pc-windows-msvc.zip"),
            Some(hex)
        );
        assert_eq!(
            parse_single_sha256sum("not-a-hash", "deno-x86_64-pc-windows-msvc.zip"),
            None
        );
    }

    #[test]
    fn extracts_only_flat_binary_and_blocks_zip_slip() {
        let tmp = std::env::temp_dir().join(format!(
            "ampear_zip_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let zip_path = tmp.join("test.zip");
        let out_path = tmp.join("deno.exe");

        {
            let f = fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../evil.exe", opts).unwrap();
            zw.write_all(b"evil").unwrap();
            zw.start_file("sub/deno.exe", opts).unwrap();
            zw.write_all(b"nested").unwrap();
            zw.start_file("deno.exe", opts).unwrap();
            zw.write_all(b"good-deno-binary").unwrap();
            zw.finish().unwrap();
        }

        let bytes = extract_single_binary_from_zip(&zip_path, "deno.exe", &out_path, 1024).unwrap();
        assert_eq!(bytes, 16);
        assert_eq!(fs::read(&out_path).unwrap(), b"good-deno-binary");
        assert!(!tmp.join("evil.exe").exists());

        // Zip-bomb limit enforcement
        assert!(extract_single_binary_from_zip(&zip_path, "deno.exe", &out_path, 4).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    #[ignore = "Manual live network test against official github.com/denoland/deno releases"]
    async fn live_downloads_verifies_and_extracts_official_deno_binary() {
        let project_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        let tmp_dir = project_root.join("data").join("tmp_deno_live_test");
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let perf = PerfLogger::new(&tmp_dir).unwrap();
        let res = install_official_js_runtime(&tmp_dir, &perf).await;

        let cleanup = || {
            let _ = fs::remove_dir_all(&tmp_dir);
        };

        let installed = match res {
            Ok(r) => r,
            Err(e) => {
                cleanup();
                panic!("Live Deno install failed: {}", e);
            }
        };

        println!(
            "LIVE_DENO_OK kind={} ver={} sha256={} path={}",
            installed.kind,
            installed.version,
            installed.sha256_short,
            installed.installed_path.display()
        );
        assert_eq!(installed.kind, "deno");
        assert!(!installed.version.is_empty());
        assert!(installed.installed_path.is_file());

        // Also verify real end-to-end audio extraction using `default_js_fallback` + freshly installed Deno!
        let local_ytdlp = project_root.join("bin").join("yt-dlp").join("yt-dlp.exe");
        if local_ytdlp.is_file() {
            let js_tuple = (installed.kind.clone(), installed.installed_path.clone());
            let test_url = "https://www.youtube.com/watch?v=4Tr0otuiQuU";
            let t_ext = Instant::now();
            let ext_res = ytdlp::resolve_audio_candidates_for_profile(
                test_url,
                Some(&local_ytdlp),
                Some(&js_tuple),
                &perf,
                ytdlp::EXTRACTION_PROFILES[1], // default_js_fallback (with JS runtime)
            )
            .await;

            match ext_res {
                Ok(candidates) => {
                    println!(
                        "YTDLP_DENO_EXTRACT_OK candidates={} ms={}",
                        candidates.len(),
                        t_ext.elapsed().as_millis()
                    );
                    for (i, c) in candidates.iter().take(3).enumerate() {
                        println!(
                            "  candidate[{}]: format={} mime={} bitrate={:?} title=\"{}\" dur={:?}",
                            i, c.format_id, c.content_type, c.bitrate, c.title, c.duration
                        );
                    }
                    assert!(
                        !candidates.is_empty(),
                        "Expected at least 1 audio candidate via default_js_fallback + Deno"
                    );
                }
                Err(e) => {
                    cleanup();
                    panic!("End-to-end yt-dlp + Deno extraction failed: {}", e);
                }
            }
        }

        cleanup();
        assert!(!tmp_dir.exists(), "Temp Deno test directory was not cleaned up");
    }
}
