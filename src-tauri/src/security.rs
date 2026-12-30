use sha2::{Digest, Sha256};
use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

const MAX_URL_LEN: usize = 2048;
const MAX_SKIN_BYTES: usize = 64 * 1024;
const MAX_SKIN_PACK_CSS_BYTES: usize = 256 * 1024;
pub const MAX_SKIN_ASSET_BYTES: u64 = 4 * 1024 * 1024;

pub fn generate_session_token() -> String {
    let mut sha = Sha256::new();
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    sha.update(pid.to_le_bytes());
    sha.update(nanos.to_le_bytes());
    for i in 0u64..8 {
        let state = RandomState::new();
        let mut hasher = state.build_hasher();
        hasher.write_u64(i);
        hasher.write_u32(pid);
        sha.update(hasher.finish().to_le_bytes());
    }
    let digest = sha.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn validate_https_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("La URL está vacía.".to_string());
    }
    if trimmed.len() > MAX_URL_LEN {
        return Err("La URL supera la longitud máxima permitida.".to_string());
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("La URL contiene caracteres de control no permitidos.".to_string());
    }

    let parsed = Url::parse(trimmed).map_err(|_| "URL no válida.".to_string())?;
    if parsed.scheme() != "https" {
        return Err("Solo se permiten URLs con esquema https://.".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("No se permiten credenciales incrustadas en la URL.".to_string());
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| "La URL no tiene un host válido.".to_string())?
        .to_ascii_lowercase();

    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return Err("Host local o interno bloqueado por política de seguridad.".to_string());
    }

    if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err("Dirección IP privada o reservada bloqueada.".to_string());
        }
    }

    Ok(parsed)
}

pub async fn verify_host_not_private(url: &Url) -> Result<(), String> {
    let host = url
        .host_str()
        .ok_or_else(|| "Host ausente en la URL.".to_string())?;
    let port = url.port_or_known_default().unwrap_or(443);

    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("No se pudo resolver el dominio '{}': {}", host, e))?;

    let mut count = 0usize;
    for addr in addrs {
        count += 1;
        if is_forbidden_ip(addr.ip()) {
            return Err("Bloqueado por protección anti-SSRF (IP privada o reservada).".to_string());
        }
    }

    if count == 0 {
        return Err("El dominio no devolvió direcciones IP válidas.".to_string());
    }

    Ok(())
}

pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => is_forbidden_v6(v6),
    }
}

fn is_forbidden_v4(ip: Ipv4Addr) -> bool {
    let oct = ip.octets();
    let is_cgnat = oct[0] == 100 && (oct[1] & 0b1100_0000) == 0b0100_0000;
    let is_benchmark = oct[0] == 198 && (oct[1] == 18 || oct[1] == 19);
    let is_reserved = oct[0] >= 240;

    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_cgnat
        || is_benchmark
        || is_reserved
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_v4(v4);
    }
    let seg0 = ip.segments()[0];
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;

    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_unique_local
        || is_link_local
}

pub fn is_safe_filename(name: &str) -> bool {
    if name.is_empty() || name.len() > 180 {
        return false;
    }
    if name == "." || name == ".." {
        return false;
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") || name.contains('\0') {
        return false;
    }
    !name.chars().any(|c| c.is_control())
}

pub fn safe_resolve_inside(base_dir: &Path, filename: &str) -> Result<PathBuf, String> {
    if !is_safe_filename(filename) {
        return Err("Nombre de archivo no permitido.".to_string());
    }

    let canon_base = fs::canonicalize(base_dir)
        .map_err(|_| "Directorio base no accesible.".to_string())?;
    let candidate = canon_base.join(filename);

    let meta = fs::symlink_metadata(&candidate)
        .map_err(|_| "El archivo solicitado no existe.".to_string())?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("Solo se permiten archivos regulares (sin enlaces simbólicos).".to_string());
    }

    let canon_target = fs::canonicalize(&candidate)
        .map_err(|_| "No se pudo validar la ruta del archivo.".to_string())?;

    if !canon_target.starts_with(&canon_base) {
        return Err("Acceso denegado: ruta fuera del directorio confinado.".to_string());
    }

    Ok(canon_target)
}

/// Decodes CSS backslash escapes (e.g. `\40 import`, `u\72 l(`, `\75\72\6c(`) into a lowercase
/// inspection string so obfuscated forbidden tokens cannot bypass CSS policy checks, while
/// keeping legitimate Unicode escapes like `content: "\25B6"` working untouched.
fn decode_css_escapes_for_check(css: &str) -> String {
    let chars: Vec<char> = css.chars().collect();
    let mut out = String::with_capacity(css.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            let next = chars[i + 1];
            if next == '\n' || next == '\r' || next == '\x0c' {
                // Escaped newline (line continuation) in CSS
                i += 2;
                if next == '\r' && i < chars.len() && chars[i] == '\n' {
                    i += 1;
                }
                continue;
            }
            if next.is_ascii_hexdigit() {
                let mut val: u32 = 0;
                let mut j = i + 1;
                let mut count = 0;
                while j < chars.len() && count < 6 && chars[j].is_ascii_hexdigit() {
                    val = (val << 4) | chars[j].to_digit(16).unwrap_or(0);
                    j += 1;
                    count += 1;
                }
                // CSS consumes a single optional whitespace after a hex escape
                if j < chars.len() && matches!(chars[j], ' ' | '\t' | '\n' | '\r' | '\x0c') {
                    if chars[j] == '\r' && j + 1 < chars.len() && chars[j + 1] == '\n' {
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                if let Some(decoded) = char::from_u32(val).filter(|&c| c != '\0') {
                    out.push(decoded.to_ascii_lowercase());
                }
                i = j;
                continue;
            }
            // Non-hex escaped character (e.g. `u\rl(`)
            out.push(next.to_ascii_lowercase());
            i += 2;
            continue;
        }
        out.push(chars[i].to_ascii_lowercase());
        i += 1;
    }
    out
}

pub fn validate_skin_css(css: &str) -> Result<String, String> {
    if css.len() > MAX_SKIN_BYTES {
        return Err("La skin supera el tamaño máximo permitido (64 KB).".to_string());
    }
    let normalized = decode_css_escapes_for_check(css);
    let forbidden_tokens = [
        "@import",
        "url(",
        "expression(",
        "javascript:",
        "</style",
        "behavior:",
        "-moz-binding",
    ];
    for token in forbidden_tokens {
        if normalized.contains(token) {
            return Err(format!(
                "Skin bloqueada por política de seguridad: contiene '{}'.",
                token
            ));
        }
    }
    Ok(css.to_string())
}

pub fn is_valid_skin_id(skin_id: &str) -> bool {
    !skin_id.is_empty()
        && skin_id.len() <= 64
        && skin_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn skin_asset_mime_for_extension(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "svg" => Some("image/svg+xml"),
        "woff2" => Some("font/woff2"),
        "woff" => Some("font/woff"),
        "ttf" => Some("font/ttf"),
        "otf" => Some("font/otf"),
        _ => None,
    }
}

/// Validates a relative asset path inside a folder Skin Pack (`./assets/bg.png`, `fonts/lcd.woff2`).
/// Strictly rejects absolute paths, URL schemes (`http:`, `https:`, `data:`, `file:`), traversal (`..`),
/// query/fragment tricks, hidden depth > 3, and non-image/non-font extensions.
pub fn normalize_skin_asset_relpath(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if trimmed.is_empty() || trimmed.len() > 200 {
        return Err("Ruta de asset de skin vacía o demasiado larga.".to_string());
    }
    if trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with("//")
        || trimmed.contains(':')
        || trimmed.contains('\\')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains('\0')
    {
        return Err(format!(
            "Skin bloqueada: solo se permiten assets locales relativos (rechazado '{}').",
            trimmed
        ));
    }

    let stripped = trimmed.strip_prefix("./").unwrap_or(trimmed);
    let segments: Vec<String> = stripped
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(|s| s.to_string())
        .collect();
    if segments.is_empty() || segments.len() > 3 {
        return Err(format!(
            "Skin bloqueada: ruta de asset inválida '{}'.",
            trimmed
        ));
    }
    for seg in &segments {
        if !is_safe_filename(seg) {
            return Err(format!(
                "Skin bloqueada: segmento de ruta no permitido '{}'.",
                seg
            ));
        }
    }
    let last = segments.last().unwrap();
    let ext = Path::new(last)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if skin_asset_mime_for_extension(ext).is_none() {
        return Err(format!(
            "Skin bloqueada: formato de asset no permitido en '{}'. Usa PNG, WebP, JPG, GIF, SVG o WOFF2/TTF/OTF.",
            trimmed
        ));
    }
    Ok(segments)
}

pub fn safe_resolve_skin_asset(skin_dir: &Path, segments: &[String]) -> Result<PathBuf, String> {
    if segments.is_empty() || segments.len() > 3 {
        return Err("Ruta de asset inválida.".to_string());
    }
    let canon_base =
        fs::canonicalize(skin_dir).map_err(|_| "Carpeta de skin no accesible.".to_string())?;
    let mut cur = canon_base.clone();
    for (idx, seg) in segments.iter().enumerate() {
        if !is_safe_filename(seg) {
            return Err("Segmento de asset inválido.".to_string());
        }
        cur = cur.join(seg);
        let meta = fs::symlink_metadata(&cur)
            .map_err(|_| format!("Asset de skin no encontrado: '{}'.", segments.join("/")))?;
        if meta.file_type().is_symlink() {
            return Err("No se permiten enlaces simbólicos dentro de una skin.".to_string());
        }
        let is_last = idx + 1 == segments.len();
        if is_last {
            if !meta.is_file() {
                return Err("El asset de skin debe ser un archivo regular.".to_string());
            }
            if meta.len() > MAX_SKIN_ASSET_BYTES {
                return Err("Un asset de la skin supera el límite permitido (4 MB).".to_string());
            }
        } else if !meta.is_dir() {
            return Err("Subcarpeta de asset de skin inválida.".to_string());
        }
    }
    let canon_target = fs::canonicalize(&cur)
        .map_err(|_| "No se pudo validar el asset de la skin.".to_string())?;
    if !canon_target.starts_with(&canon_base) {
        return Err("Acceso denegado: asset fuera de la carpeta de la skin.".to_string());
    }
    Ok(canon_target)
}

/// Validates a folder Skin Pack (`skins/<id>/skin.css`) and rewrites safe local relative `url(...)`
/// references to authenticated loopback proxy URLs (`asset_url_prefix` e.g. `http://127.0.0.1:PORT/skin/TOKEN/id`).
/// Blocks ALL external URLs, `@import`, scripts, traversal, symlinks, and missing/disallowed assets.
pub fn validate_and_rewrite_skin_pack_css(
    css: &str,
    skin_dir: &Path,
    asset_url_prefix: &str,
) -> Result<String, String> {
    if css.len() > MAX_SKIN_PACK_CSS_BYTES {
        return Err("La skin supera el tamaño máximo permitido (256 KB de CSS).".to_string());
    }
    let normalized_all = decode_css_escapes_for_check(css);
    let forbidden_tokens = [
        "@import",
        "expression(",
        "javascript:",
        "</style",
        "behavior:",
        "-moz-binding",
    ];
    for token in forbidden_tokens {
        if normalized_all.contains(token) {
            return Err(format!(
                "Skin bloqueada por política de seguridad: contiene '{}'.",
                token
            ));
        }
    }

    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len() + 256);
    let mut non_url_non_comment = String::with_capacity(css.len());
    let mut i = 0usize;

    while i < bytes.len() {
        // Preserve CSS block comments untouched so examples in comments never fail asset checks
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            if let Some(rel_end) = css[i + 2..].find("*/") {
                let end = i + 2 + rel_end + 2;
                out.push_str(&css[i..end]);
                i = end;
                continue;
            } else {
                out.push_str(&css[i..]);
                break;
            }
        }

        // Match `url(` case-insensitively when not preceded by an identifier character
        let is_url_start = i + 4 <= bytes.len()
            && css[i..i + 4].eq_ignore_ascii_case("url(")
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'-'
                    || bytes[i - 1] == b'_'));

        if is_url_start {
            let content_start = i + 4;
            let Some(rel_close) = css[content_start..].find(')') else {
                return Err("Skin inválida: expresión url(...) sin cerrar.".to_string());
            };
            let content_end = content_start + rel_close;
            let raw_target = &css[content_start..content_end];

            let segments = normalize_skin_asset_relpath(raw_target)?;
            safe_resolve_skin_asset(skin_dir, &segments)?;

            let encoded_rel = segments
                .iter()
                .map(|seg| encode_uri_segment(seg))
                .collect::<Vec<_>>()
                .join("/");
            out.push_str("url(\"");
            out.push_str(asset_url_prefix.trim_end_matches('/'));
            out.push('/');
            out.push_str(&encoded_rel);
            out.push_str("\")");
            i = content_end + 1;
            continue;
        }

        let ch = css[i..].chars().next().unwrap();
        out.push(ch);
        non_url_non_comment.push(ch);
        i += ch.len_utf8();
    }

    // Block obfuscated CSS-escaped `url(` (e.g. `u\72 l(...)` or `\75\72\6c(...)`) that bypassed
    // the literal scanner above.
    if decode_css_escapes_for_check(&non_url_non_comment).contains("url(") {
        return Err("Skin bloqueada por política de seguridad: expresión url() ofuscada.".to_string());
    }

    Ok(out)
}

fn encode_uri_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub fn audio_mime_for_extension(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "mp3" => Some("audio/mpeg"),
        "m4a" | "mp4" => Some("audio/mp4"),
        "webm" => Some("audio/webm"),
        "ogg" | "oga" => Some("audio/ogg"),
        "opus" => Some("audio/opus"),
        "wav" => Some("audio/wav"),
        "flac" => Some("audio/flac"),
        "aac" => Some("audio/aac"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn url_validation_blocks_non_https_and_local_hosts() {
        assert!(validate_https_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ").is_ok());
        assert!(validate_https_url("http://www.youtube.com/watch?v=dQw4w9WgXcQ").is_err());
        assert!(validate_https_url("file:///C:/Windows/System32/cmd.exe").is_err());
        assert!(validate_https_url("https://localhost/test").is_err());
        assert!(validate_https_url("https://127.0.0.1/test").is_err());
        assert!(validate_https_url("https://192.168.1.1/test").is_err());
        assert!(validate_https_url("https://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_https_url("https://user:pass@youtube.com/watch").is_err());
    }

    #[test]
    fn ip_ssrf_checks_work() {
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(is_forbidden_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(142, 250, 185, 78))));
    }

    #[test]
    fn filename_and_skin_validation_block_traversal_and_remote_css() {
        assert!(is_safe_filename("minimal-dark.css"));
        assert!(!is_safe_filename("../secrets.txt"));
        assert!(!is_safe_filename("sub/file.css"));
        assert!(!is_safe_filename("sub\\file.css"));

        assert!(validate_skin_css(":root { --accent: #3be49c; }").is_ok());
        assert!(validate_skin_css("@import url('https://evil.example/a.css');").is_err());
        assert!(validate_skin_css("body { background: url(https://evil.example/x.png); }").is_err());
        assert!(validate_skin_css("</style><script>alert(1)</script>").is_err());
    }

    #[test]
    fn skin_pack_rewrites_local_assets_and_blocks_remote_or_traversal_urls() {
        let dir = std::env::temp_dir().join(format!("ampear_skin_sec_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets").join("bg.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        fs::write(dir.join("assets").join("lcd.woff2"), b"wOF2").unwrap();
        fs::write(dir.join("assets").join("bad.js"), b"alert(1)").unwrap();

        let css = r#"
            /* Example comment: url("https://ignored-in-comment.example/a.png") */
            @font-face { font-family: "ZergLCD"; src: url('./assets/lcd.woff2'); }
            .main-module { background-image: url("assets/bg.png"); }
        "#;
        let rewritten = validate_and_rewrite_skin_pack_css(
            css,
            &dir,
            "http://127.0.0.1:4321/skin/tok/zerg-amp",
        )
        .unwrap();
        assert!(rewritten.contains("url(\"http://127.0.0.1:4321/skin/tok/zerg-amp/assets/bg.png\")"));
        assert!(rewritten.contains("url(\"http://127.0.0.1:4321/skin/tok/zerg-amp/assets/lcd.woff2\")"));

        // Must strictly reject remote URLs, protocol-relative, data:, traversal, and non-media assets
        assert!(validate_and_rewrite_skin_pack_css(
            ".a { background: url(https://evil.example/x.png); }",
            &dir,
            "http://127.0.0.1:4321/skin/tok/zerg-amp"
        )
        .is_err());
        assert!(validate_and_rewrite_skin_pack_css(
            ".a { background: url(//evil.example/x.png); }",
            &dir,
            "http://127.0.0.1:4321/skin/tok/zerg-amp"
        )
        .is_err());
        assert!(validate_and_rewrite_skin_pack_css(
            ".a { background: url(../secret.png); }",
            &dir,
            "http://127.0.0.1:4321/skin/tok/zerg-amp"
        )
        .is_err());
        assert!(validate_and_rewrite_skin_pack_css(
            ".a { background: url(data:image/svg+xml,<svg/>); }",
            &dir,
            "http://127.0.0.1:4321/skin/tok/zerg-amp"
        )
        .is_err());
        assert!(validate_and_rewrite_skin_pack_css(
            ".a { background: url(assets/bad.js); }",
            &dir,
            "http://127.0.0.1:4321/skin/tok/zerg-amp"
        )
        .is_err());
        assert!(validate_and_rewrite_skin_pack_css(
            ".a { background: url(assets/missing.png); }",
            &dir,
            "http://127.0.0.1:4321/skin/tok/zerg-amp"
        )
        .is_err());

        // Block CSS escape obfuscation (`\40 import`, `u\72 l(...)`), while allowing safe Unicode escapes
        assert!(validate_skin_css(r"\40 import 'https://evil.example/x.css';").is_err());
        assert!(validate_skin_css(r".a { background: u\72 l(https://evil.example/x.png); }").is_err());
        assert!(validate_skin_css(r#".a::before { content: "\25B6"; }"#).is_ok());
        assert!(validate_and_rewrite_skin_pack_css(
            r".a { background: u\72 l(https://evil.example/x.png); }",
            &dir,
            "http://127.0.0.1:4321/skin/tok/zerg-amp"
        )
        .is_err());
        assert!(validate_and_rewrite_skin_pack_css(
            r#".a::before { content: "\25B6"; background: url('./assets/bg.png'); }"#,
            &dir,
            "http://127.0.0.1:4321/skin/tok/zerg-amp"
        )
        .is_ok());

        let tok = generate_session_token();
        assert_eq!(tok.len(), 64);
        assert!(tok.chars().all(|c| c.is_ascii_hexdigit()));

        let _ = fs::remove_dir_all(&dir);
    }
}
