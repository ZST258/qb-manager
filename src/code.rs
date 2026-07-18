use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::RwLock;

use regex::Regex;

static RE_URL: OnceLock<Regex> = OnceLock::new();
static RE_SITE_AT: OnceLock<Regex> = OnceLock::new();
static RE_DOMAIN: OnceLock<Regex> = OnceLock::new();
static RE_BRACKETS: OnceLock<Regex> = OnceLock::new();
static RE_RES: OnceLock<Regex> = OnceLock::new();
static RE_FC2: OnceLock<Regex> = OnceLock::new();
static RE_HEYZO: OnceLock<Regex> = OnceLock::new();
static RE_HEYDOUGA: OnceLock<Regex> = OnceLock::new();
static RE_T28: OnceLock<Regex> = OnceLock::new();
static RE_SEP: OnceLock<Regex> = OnceLock::new();
static RE_NOSEP: OnceLock<Regex> = OnceLock::new();
static RE_IBW: OnceLock<Regex> = OnceLock::new();
static RE_PURE_NUM: OnceLock<Regex> = OnceLock::new();
static EXTRA_REGEXES: OnceLock<RwLock<HashMap<String, Regex>>> = OnceLock::new();
const MAX_EXTRA_REGEX_CACHE_ENTRIES: usize = 128;

fn re_url() -> &'static Regex {
    RE_URL.get_or_init(|| Regex::new(r"(?i)https?://\S+").expect("re_url"))
}
fn re_site_at() -> &'static Regex {
    // hhd800.com@ / any-site@ prefix
    RE_SITE_AT.get_or_init(|| Regex::new(r"(?i)^[^@\s]{1,60}@").expect("re_site_at"))
}
fn re_domain() -> &'static Regex {
    // JavSP-style domain tokens expanded TLDs
    RE_DOMAIN.get_or_init(|| {
        Regex::new(
            r"(?i)\b[A-Z0-9][A-Z0-9-]{0,40}\.(COM|NET|ORG|CC|XYZ|TOP|ME|APP|INFO|CN|TV|TO|CO|IO|CLUB|VIP|PW|TK|GA|ML|CF|GQ)\b",
        )
        .expect("re_domain")
    })
}
fn re_brackets() -> &'static Regex {
    RE_BRACKETS
        .get_or_init(|| Regex::new(r"[\[\(（【][^\]\)）】]{0,60}[\]\)）】]").expect("re_brackets"))
}
fn re_res() -> &'static Regex {
    RE_RES.get_or_init(|| {
        Regex::new(
            r"(?i)(?:\b(?:144|240|360|480|720|1080|2160)[PI]\b|\b[24]K\b|\bX26[45]\b|\bH\.?26[45]\b|\bHEVC\b|\bAVC\b|\b60FPS\b|\bX1080X\b)",
        )
        .expect("re_res")
    })
}
fn re_fc2() -> &'static Regex {
    RE_FC2.get_or_init(|| Regex::new(r"(?i)FC2(?:[-_]?PPV)?[-_]?(\d{5,7})").expect("re_fc2"))
}
fn re_heyzo() -> &'static Regex {
    RE_HEYZO.get_or_init(|| Regex::new(r"(?i)HEYZO[-_]?(\d{3,5})").expect("re_heyzo"))
}
fn re_heydouga() -> &'static Regex {
    RE_HEYDOUGA.get_or_init(|| {
        Regex::new(r"(?i)(?:HEYDOUGA|HEY)[-_]*(\d{4})[-_]0?(\d{3,5})").expect("re_heydouga")
    })
}
fn re_t28() -> &'static Regex {
    RE_T28.get_or_init(|| Regex::new(r"(?i)(T[23]8)[-_]?(\d{3,4})").expect("re_t28"))
}
fn re_sep() -> &'static Regex {
    // Prefer explicit separator: ABC-123 / ABC_123
    RE_SEP.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[^A-Z0-9])([A-Z]{2,10})[-_](\d{2,5})(?:[-_][A-Z0-9]+)?")
            .expect("re_sep")
    })
}
fn re_nosep() -> &'static Regex {
    RE_NOSEP.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[^A-Z0-9])([A-Z]{2,10})(\d{2,5})(?:[^0-9]|$)").expect("re_nosep")
    })
}
fn re_ibw() -> &'static Regex {
    RE_IBW.get_or_init(|| Regex::new(r"(?i)(IBW)[-_](\d{2,5}Z)").expect("re_ibw"))
}
fn re_pure_num() -> &'static Regex {
    // uncensored style 011515_001
    RE_PURE_NUM.get_or_init(|| Regex::new(r"(?i)(\d{6})[-_](\d{2,3})").expect("re_pure_num"))
}

fn is_noise_prefix(letters: &str) -> bool {
    matches!(
        letters,
        "HTTP"
            | "HTTPS"
            | "WWW"
            | "COM"
            | "NET"
            | "ORG"
            | "MP4"
            | "MKV"
            | "AVI"
            | "WMV"
            | "FPS"
            | "X264"
            | "X265"
            | "H264"
            | "H265"
            | "HEVC"
            | "AVC"
            | "PART"
            | "DISC"
            | "VOL"
            | "CD"
    )
}

/// Clean site prefixes / domains / resolution noise before ID matching.
/// Inspired by JavSP (domain strip) + MDCX (escape strings), but generic.
pub fn sanitize_name(input: &str, extra_strip: &[String]) -> String {
    let mut s = input.trim().to_string();

    // Use stem-ish: drop common video extensions for matching
    if let Some(pos) = s.rfind('.') {
        let ext = s[pos + 1..].to_ascii_lowercase();
        if matches!(
            ext.as_str(),
            "mp4"
                | "mkv"
                | "avi"
                | "wmv"
                | "ts"
                | "m2ts"
                | "iso"
                | "mov"
                | "flv"
                | "webm"
                | "mpg"
                | "mpeg"
        ) {
            s.truncate(pos);
        }
    }

    s = re_url().replace_all(&s, " ").into_owned();

    // Repeatedly strip leading site@ prefixes
    loop {
        let next = re_site_at().replace(&s, "").into_owned();
        if next == s {
            break;
        }
        s = next;
    }

    s = re_domain().replace_all(&s, " ").into_owned();
    s = re_brackets().replace_all(&s, " ").into_owned();
    s = re_res().replace_all(&s, " ").into_owned();

    for pat in extra_strip {
        if pat.is_empty() {
            continue;
        }
        if let Some(re) = cached_extra_regex(pat) {
            s = re.replace_all(&s, " ").into_owned();
        }
    }

    // Normalize separators for readability (keep - _ for ID match)
    s = s.replace(['.', ' '], "-");
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    s.trim_matches(['-', '_', ' ', '.']).to_string()
}

fn cached_extra_regex(pattern: &str) -> Option<Regex> {
    let cache = EXTRA_REGEXES.get_or_init(|| RwLock::new(HashMap::new()));
    if let Ok(guard) = cache.read() {
        if let Some(regex) = guard.get(pattern) {
            return Some(regex.clone());
        }
    }
    let regex = Regex::new(pattern).ok()?;
    if let Ok(mut guard) = cache.write() {
        // Runtime configuration can be reloaded repeatedly in a long-running daemon. Bound the
        // cache so a sequence of distinct operator-supplied patterns cannot grow memory forever.
        if guard.len() < MAX_EXTRA_REGEX_CACHE_ENTRIES {
            guard.insert(pattern.to_string(), regex.clone());
        }
    }
    Some(regex)
}

fn extract_from_sanitized(norm: &str) -> Option<String> {
    let upper = norm.to_ascii_uppercase();

    // FC2
    if upper.contains("FC2") {
        if let Some(c) = re_fc2().captures(&upper) {
            return Some(format!("FC2-{}", &c[1]));
        }
    }

    // HEYZO
    if upper.contains("HEYZO") {
        if let Some(c) = re_heyzo().captures(&upper) {
            return Some(format!("HEYZO-{}", &c[1]));
        }
    }

    // HEYDOUGA / HEY-####-###
    if upper.contains("HEYDOUGA") || upper.contains("HEY-") || upper.starts_with("HEY") {
        if let Some(c) = re_heydouga().captures(&upper) {
            return Some(format!("HEYDOUGA-{}-{}", &c[1], &c[2]));
        }
    }

    // T28 / T38
    if let Some(c) = re_t28().captures(&upper) {
        return Some(format!("{}-{}", c[1].to_ascii_uppercase(), &c[2]));
    }

    // IBW-xxxz
    if let Some(c) = re_ibw().captures(&upper) {
        return Some(format!(
            "{}-{}",
            c[1].to_ascii_uppercase(),
            c[2].to_ascii_uppercase()
        ));
    }

    // Prefer hyphen/underscore separated codes
    if let Some(c) = re_sep().captures(&upper) {
        let letters = c[1].to_ascii_uppercase();
        if !is_noise_prefix(&letters) {
            return Some(format!("{letters}-{}", &c[2]));
        }
    }

    // No-separator: IPX034
    if let Some(c) = re_nosep().captures(&upper) {
        let letters = c[1].to_ascii_uppercase();
        if !is_noise_prefix(&letters) {
            return Some(format!("{letters}-{}", &c[2]));
        }
    }

    // Pure numeric uncensored style
    if let Some(c) = re_pure_num().captures(&upper) {
        return Some(format!("{}-{}", &c[1], &c[2]));
    }

    None
}

/// Extract a normalized code like `SSIS-082` / `FC2-123456` from a free-form name.
pub fn extract_code(input: &str) -> Option<String> {
    extract_code_with_strip(input, &[])
}

pub fn extract_code_with_strip(input: &str, extra_strip: &[String]) -> Option<String> {
    let cleaned = sanitize_name(input, extra_strip);
    if let Some(code) = extract_from_sanitized(&cleaned) {
        return Some(code);
    }
    // Fallback: try original (upper) without aggressive strip, for edge cases
    extract_from_sanitized(&input.to_ascii_uppercase())
}

/// Normalize a code for duplicate comparison.
/// Strips common edition suffixes so `ABP-984-UC` and `ABP-984` match.
pub fn normalize_code(code: &str) -> String {
    let mut s = code.trim().to_ascii_uppercase();
    // strip trailing edition markers repeatedly
    loop {
        let before = s.clone();
        for suf in [
            "-UNCENSORED",
            "_UNCENSORED",
            "-NOWATERMARK",
            "_NOWATERMARK",
            "-LEAKED",
            "_LEAKED",
            "-UC",
            "_UC",
            "-C",
            "_C",
            "-FHD",
            "_FHD",
            "-HD",
            "_HD",
        ] {
            if s.ends_with(suf) {
                s.truncate(s.len() - suf.len());
            }
        }
        s = s.trim_matches(['-', '_', ' ']).to_string();
        if s == before {
            break;
        }
    }
    s
}

/// Extract + normalize in one step.
pub fn extract_normalized_code(input: &str) -> Option<String> {
    extract_normalized_code_with_strip(input, &[])
}

pub fn extract_normalized_code_with_strip(input: &str, extra_strip: &[String]) -> Option<String> {
    extract_code_with_strip(input, extra_strip).map(|c| normalize_code(&c))
}

/// Folder / file stem used when code cannot be extracted.
pub fn fallback_name(path: &Path) -> String {
    if path.is_file() || path.extension().is_some() {
        path.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                path.file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "unknown".into())
            })
    } else {
        path.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".into())
    }
}

pub fn resolve_folder_name(path: &Path, torrent_name: &str) -> String {
    resolve_folder_name_with_strip(path, torrent_name, &[])
}

pub fn resolve_folder_name_with_strip(
    path: &Path,
    torrent_name: &str,
    extra_strip: &[String],
) -> String {
    let from_path = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(code) = extract_code_with_strip(&from_path, extra_strip) {
        return code;
    }
    if let Some(code) = extract_code_with_strip(torrent_name, extra_strip) {
        return code;
    }
    if path.is_file() {
        let stem = fallback_name(path);
        if let Some(code) = extract_code_with_strip(&stem, extra_strip) {
            return code;
        }
        return stem;
    }
    if from_path.is_empty() {
        fallback_name(path)
    } else {
        from_path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_common_codes() {
        assert_eq!(extract_code("MIDE-906.mp4").as_deref(), Some("MIDE-906"));
        assert_eq!(extract_code("SSIS-082").as_deref(), Some("SSIS-082"));
        assert_eq!(
            extract_code("hhd800.com@STARS-145_UNCENSORED_LEAKED.mp4").as_deref(),
            Some("STARS-145")
        );
        assert_eq!(
            extract_code("hdd600.com@STARS-232_UNCENSORED_LEAKED_NOWATERMARK.mp4").as_deref(),
            Some("STARS-232")
        );
        assert_eq!(extract_code("IPX034MP4").as_deref(), Some("IPX-034"));
        assert_eq!(
            extract_code("CAWD-365-C_60FPS_X1080X").as_deref(),
            Some("CAWD-365")
        );
        assert_eq!(
            extract_code("ABP-159-uncensored-HD").as_deref(),
            Some("ABP-159")
        );
        assert_eq!(extract_code("SSNI-621.mp4").as_deref(), Some("SSNI-621"));
    }

    #[test]
    fn strips_unknown_domains_and_brackets() {
        assert_eq!(
            extract_code("brandnew-site.xyz@SSIS-082.mp4").as_deref(),
            Some("SSIS-082")
        );
        assert_eq!(
            extract_code("www.foo.net_ABP-159-HD.mp4").as_deref(),
            Some("ABP-159")
        );
        assert_eq!(
            extract_code("[456k.me]IPX-727.mp4").as_deref(),
            Some("IPX-727")
        );
        assert_eq!(
            extract_code("22-sht.me@SONE-417-FHD.mp4").as_deref(),
            Some("SONE-417")
        );
    }

    #[test]
    fn extracts_special_series() {
        assert_eq!(
            extract_code("FC2-PPV-1234567.mp4").as_deref(),
            Some("FC2-1234567")
        );
        assert_eq!(
            extract_code("fc2-ppv_123456-1.mp4").as_deref(),
            Some("FC2-123456")
        );
        assert_eq!(
            extract_code("FC2PPV-123456.mp4").as_deref(),
            Some("FC2-123456")
        );
        assert_eq!(
            extract_code("HEYZO-1234.mp4").as_deref(),
            Some("HEYZO-1234")
        );
        assert_eq!(extract_code("heyzo1234.mp4").as_deref(), Some("HEYZO-1234"));
        assert_eq!(
            extract_code("HEYDOUGA-4030-1234.mp4").as_deref(),
            Some("HEYDOUGA-4030-1234")
        );
        assert_eq!(extract_code("T28-557.mp4").as_deref(), Some("T28-557"));
        assert_eq!(
            extract_code("011515_001.mp4").as_deref(),
            Some("011515-001")
        );
    }

    #[test]
    fn sanitize_removes_site_prefix() {
        let s = sanitize_name("hhd800.com@STARS-145_UNCENSORED.mp4", &[]);
        assert!(!s.to_ascii_lowercase().contains("hhd800"));
        assert!(s.to_ascii_uppercase().contains("STARS"));
    }

    #[test]
    fn normalize_strips_edition_suffixes() {
        assert_eq!(normalize_code("ABP-984-UC"), "ABP-984");
        assert_eq!(normalize_code("ABP-984"), "ABP-984");
        assert_eq!(normalize_code("SSIS-082_UNCENSORED"), "SSIS-082");
        assert_eq!(normalize_code("STARS-145-UC"), "STARS-145");
        assert_eq!(
            normalize_code(&extract_code("hhd800.com@STARS-145_UNCENSORED.mp4").unwrap()),
            "STARS-145"
        );
        assert_eq!(
            extract_normalized_code("ABP-984-UC.mp4").as_deref(),
            Some("ABP-984")
        );
    }
}
