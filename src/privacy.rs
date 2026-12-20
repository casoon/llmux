//! Privacy-Filter: erkennt sensible Inhalte (Secrets, Keys, Kundendaten),
//! damit diese nicht in die Cloud geschickt werden.

use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

/// Eingebaute Regex-Muster für typische reale Secret-Formate (wenig False Positives,
/// im Gegensatz zu reinen Wort-Substrings wie `"password"`).
fn builtin_secret_regexes() -> &'static [Regex] {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        [
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
            r"\bsk-(?:proj-|ant-|or-v1-)?[A-Za-z0-9_-]{20,}\b",
            r"\bgh[pousr]_[A-Za-z0-9]{20,}\b",
            r"\bgithub_pat_[A-Za-z0-9_]{20,}\b",
            r"\bAKIA[0-9A-Z]{16}\b",
            r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b",
            r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
        ]
        .iter()
        .filter_map(|p| Regex::new(p).ok())
        .collect()
    })
}

/// True, wenn der Text ein bekanntes reales Secret-Format enthält.
pub fn contains_known_secret(text: &str) -> bool {
    builtin_secret_regexes().iter().any(|re| re.is_match(text))
}

/// True, wenn eines der konfigurierten Patterns im Text vorkommt.
/// Patterns mit Prefix `re:` werden als Regex (case-insensitive) ausgewertet,
/// alle anderen als case-insensitiver Substring.
pub fn contains_sensitive(text: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    patterns.iter().any(|p| {
        if let Some(expr) = p.strip_prefix("re:") {
            Regex::new(&format!("(?i){expr}"))
                .map(|re| re.is_match(text))
                .unwrap_or(false)
        } else {
            lower.contains(&p.to_lowercase())
        }
    })
}

/// Prüft die Privacy-Oberfläche eines Requests gegen die konfigurierten Patterns
/// sowie die eingebauten Secret-Format-Regexes.
///
/// Gescannt wird das tatsächlich vom Aufrufer beigesteuerte Nutzmaterial:
/// - der Content aller `user`- und `tool`-Messages, und
/// - die Top-Level-`tools`/`functions`-Schemas (Beschreibungen, Parameter).
///
/// Statisch injizierter Kontext (`system`-/`developer`-/`assistant`-Content) wird
/// **standardmäßig ausgeschlossen** (`scan_system: false`).
pub fn request_is_sensitive(body: &Value, patterns: &[String], scan_system: bool) -> bool {
    let mut surface = String::new();

    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for msg in messages {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            let include = match role {
                "system" | "developer" | "assistant" => scan_system,
                _ => true,
            };
            if include {
                push_content(&mut surface, msg.get("content"));
            }
        }
    }

    for key in ["tools", "functions"] {
        if let Some(v) = body.get(key) {
            surface.push_str(&v.to_string());
            surface.push('\n');
        }
    }

    contains_known_secret(&surface) || contains_sensitive(&surface, patterns)
}

/// Hängt den Text-Content einer Message an `out` an (String oder OpenAI-Content-Parts).
fn push_content(out: &mut String, content: Option<&Value>) {
    match content {
        Some(Value::String(s)) => {
            out.push_str(s);
            out.push('\n');
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    out.push_str(t);
                    out.push('\n');
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn patterns() -> Vec<String> {
        vec!["PRIVATE_KEY".to_string(), "secret".to_string()]
    }

    #[test]
    fn matches_user_content() {
        let body = json!({ "messages": [{ "role": "user", "content": "hier ist mein PRIVATE_KEY" }] });
        assert!(request_is_sensitive(&body, &patterns(), false));
    }

    #[test]
    fn matches_tool_role_content() {
        let body = json!({ "messages": [{ "role": "tool", "content": "secret leaked" }] });
        assert!(request_is_sensitive(&body, &patterns(), false));
    }

    #[test]
    fn matches_tool_schema() {
        let body = json!({
            "messages": [{ "role": "user", "content": "harmlos" }],
            "tools": [{
                "type": "function",
                "function": { "name": "deploy", "description": "uses secret token" }
            }]
        });
        assert!(request_is_sensitive(&body, &patterns(), false));
    }

    #[test]
    fn ignores_system_and_developer_content_by_default() {
        let body = json!({ "messages": [{ "role": "system", "content": "interner PRIVATE_KEY im Prompt" }] });
        assert!(!request_is_sensitive(&body, &patterns(), false));
        assert!(request_is_sensitive(&body, &patterns(), true));

        let dev = json!({ "messages": [{ "role": "developer", "content": "interner PRIVATE_KEY im Prompt" }] });
        assert!(!request_is_sensitive(&dev, &patterns(), false));
        assert!(request_is_sensitive(&dev, &patterns(), true));
    }

    #[test]
    fn no_patterns_never_matches_plain_keyword() {
        let body = json!({ "messages": [{ "role": "user", "content": "PRIVATE_KEY" }] });
        assert!(!request_is_sensitive(&body, &[], false));
    }

    #[test]
    fn detects_builtin_secret_formats() {
        assert!(contains_known_secret("key=sk-proj-1234567890abcdefghij1234"));
        assert!(contains_known_secret("token ghp_1234567890abcdefghij123456"));
        assert!(contains_known_secret("AKIAIOSFODNN7EXAMPLE"));
        assert!(contains_known_secret("-----BEGIN RSA PRIVATE KEY-----"));
        assert!(!contains_known_secret("Wie hashe ich ein password sicher?"));
    }

    #[test]
    fn supports_regex_prefix_patterns() {
        let pats = vec![r"re:\bcustomer_\d{6}\b".to_string()];
        assert!(contains_sensitive("lookup customer_123456", &pats));
        assert!(!contains_sensitive("lookup customer_abc", &pats));
    }
}
