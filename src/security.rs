use std::sync::OnceLock;

use regex::Regex;

const MAX_DIAGNOSTIC_CHARS: usize = 4096;

fn key_value_secret() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(token|pass(?:word)?|api[_-]?key|authorization|auth|secret)(\s*[:=]\s*)[^\s&]+",
        )
        .expect("secret key/value regex")
    })
}

fn bearer_secret() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| Regex::new(r"(?i)Bearer\s+[^\s]+").expect("bearer regex"))
}

fn url_userinfo() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| Regex::new(r"://[^/@\s]+@").expect("URL userinfo regex"))
}

fn magnet_uri() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| Regex::new(r"(?i)magnet:\?[^\s]+").expect("magnet regex"))
}

fn telegram_token() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"/bot[0-9]+:[A-Za-z0-9_-]+(?:/|$)").expect("Telegram token regex")
    })
}

/// Redact known credentials plus common generic secret forms before a child-process, HTTP, or
/// Telegram diagnostic reaches logs, durable state, or a user-facing error card.
pub fn redact_diagnostic(value: &str, known_values: &[&str]) -> String {
    let mut redacted = value.to_string();
    for secret in known_values
        .iter()
        .copied()
        .filter(|secret| !secret.is_empty())
    {
        redacted = redacted.replace(secret, "<redacted>");
    }
    redacted = key_value_secret()
        .replace_all(&redacted, "$1$2<redacted>")
        .into_owned();
    redacted = bearer_secret()
        .replace_all(&redacted, "Bearer <redacted>")
        .into_owned();
    redacted = url_userinfo()
        .replace_all(&redacted, "://<redacted>@")
        .into_owned();
    redacted = magnet_uri()
        .replace_all(&redacted, "magnet:<redacted>")
        .into_owned();
    redacted = telegram_token()
        .replace_all(&redacted, "/bot<redacted>/")
        .into_owned();
    redacted.chars().take(MAX_DIAGNOSTIC_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_hide_known_http_magnet_and_telegram_secrets() {
        let raw = "password=hunter2 Bearer abc https://user:pass@example.test magnet:?xt=urn:btih:abc&tr=https://tracker/passkey /bot123:ABC_xyz/sendMessage";
        let redacted = redact_diagnostic(raw, &["hunter2"]);
        for secret in [
            "hunter2",
            "Bearer abc",
            "user:pass",
            "passkey",
            "123:ABC_xyz",
        ] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
        }
    }
}
