//! Skill-Injection: lädt Verhaltensregeln aus Markdown-Dateien und injiziert sie
//! als System-Prompt-Prefix/-Suffix in eingehende Requests.

use crate::config::InjectAs;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SKILL_SESSION_TTL: Duration = Duration::from_secs(6 * 3600);
const SKILL_SESSION_MAX_ENTRIES: usize = 4096;

#[derive(Clone)]
struct SkillSessionEntry {
    skill: String,
    last_used: Instant,
}

/// In-Memory-Store für session-sticky Skills (session_id -> skill_name oder "off")
/// mit TTL und Größenlimit.
pub struct SkillSessionStore {
    inner: Mutex<HashMap<String, SkillSessionEntry>>,
    ttl: Duration,
    max_entries: usize,
}

impl Default for SkillSessionStore {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            ttl: SKILL_SESSION_TTL,
            max_entries: SKILL_SESSION_MAX_ENTRIES,
        }
    }
}

impl SkillSessionStore {
    #[cfg(test)]
    pub fn with_limits(ttl: Duration, max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            ttl,
            max_entries,
        }
    }

    pub fn get(&self, id: &str) -> Option<String> {
        let mut map = self.inner.lock().unwrap();
        let now = Instant::now();
        if let Some(entry) = map.get_mut(id) {
            if now.duration_since(entry.last_used) <= self.ttl {
                entry.last_used = now;
                return Some(entry.skill.clone());
            }
            map.remove(id);
        }
        None
    }

    pub fn set(&self, id: &str, skill: &str) {
        let mut map = self.inner.lock().unwrap();
        let now = Instant::now();
        map.retain(|_, v| now.duration_since(v.last_used) <= self.ttl);
        if map.len() >= self.max_entries && !map.contains_key(id) {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        map.insert(
            id.to_string(),
            SkillSessionEntry {
                skill: skill.to_string(),
                last_used: now,
            },
        );
    }
}

/// Validiert einen Skill-Namen: erlaubt sind nur `[a-zA-Z0-9_-]+` (kein `/`, `\`, `..`).
pub fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Bestimmt den aktiven Skill-Namen für diesen Request.
/// Priorität: Header > Session > Config-Default.
/// Gibt `None` zurück wenn kein Skill aktiv ist (inkl. explizitem "off").
pub fn resolve_skill(
    header: Option<&str>,
    session_id: Option<&str>,
    store: &SkillSessionStore,
    default: Option<&str>,
) -> Option<String> {
    if let Some(h) = header {
        return if h.eq_ignore_ascii_case("off") {
            None
        } else if is_valid_skill_name(h) {
            Some(h.to_string())
        } else {
            None
        };
    }
    if let Some(sid) = session_id {
        if let Some(stored) = store.get(sid) {
            return if stored == "off" || !is_valid_skill_name(&stored) {
                None
            } else {
                Some(stored)
            };
        }
    }
    default.filter(|d| is_valid_skill_name(d)).map(String::from)
}

/// Liest den Skill-Inhalt aus `<directory>/<name>.md`. Gibt `None` bei ungültigem
/// Namen, Path-Traversal oder Lesefehler.
pub fn load_skill(directory: &str, name: &str) -> Option<String> {
    if !is_valid_skill_name(name) {
        tracing::warn!(skill = %name, "ungültiger Skill-Name abgewiesen");
        return None;
    }
    let dir = Path::new(directory).canonicalize().ok()?;
    let candidate = dir.join(format!("{name}.md")).canonicalize().ok()?;
    if !candidate.starts_with(&dir) {
        tracing::warn!(skill = %name, "Skill-Pfad außerhalb des Skill-Verzeichnisses abgewiesen");
        return None;
    }
    std::fs::read_to_string(&candidate).ok()
}

/// Injiziert `content` in die erste `system`- oder `developer`-Message des Requests.
/// Unterstützt sowohl String-Content als auch Content-Block-Arrays (ohne bestehende
/// Blöcke oder `cache_control`-Metadaten zu zerstören).
/// Existiert keine System-/Developer-Message, wird eine neue `system`-Message vorangestellt.
pub fn inject_skill(body: &mut Value, content: &str, inject_as: &InjectAs) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };

    if let Some(sys) = messages.iter_mut().find(|m| {
        matches!(
            m.get("role").and_then(Value::as_str),
            Some("system") | Some("developer")
        )
    }) {
        match sys.get_mut("content") {
            Some(Value::String(existing)) => {
                let merged = match inject_as {
                    InjectAs::SystemPrepend => format!("{}\n\n{}", content.trim_end(), existing),
                    InjectAs::SystemAppend => format!("{}\n\n{}", existing, content.trim_start()),
                };
                *existing = merged;
            }
            Some(Value::Array(blocks)) => {
                let block = json!({ "type": "text", "text": content.trim() });
                match inject_as {
                    InjectAs::SystemPrepend => blocks.insert(0, block),
                    InjectAs::SystemAppend => blocks.push(block),
                }
            }
            _ => {
                if let Some(obj) = sys.as_object_mut() {
                    obj.insert("content".into(), json!(content));
                }
            }
        }
    } else {
        messages.insert(0, json!({ "role": "system", "content": content }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_skill_names_and_rejects_traversal() {
        assert!(is_valid_skill_name("precise"));
        assert!(is_valid_skill_name("my_skill-2"));
        assert!(!is_valid_skill_name(""));
        assert!(!is_valid_skill_name("../etc/passwd"));
        assert!(!is_valid_skill_name("sub/skill"));
        assert!(!is_valid_skill_name("a\\b"));
        assert!(!is_valid_skill_name(".."));
    }

    #[test]
    fn load_skill_blocks_path_traversal() {
        assert!(load_skill("config/skills", "../../README").is_none());
        assert!(load_skill("config/skills", "../llmux").is_none());
    }

    #[test]
    fn inject_skill_handles_developer_role_and_content_arrays() {
        let mut dev = json!({
            "messages": [
                { "role": "developer", "content": "existing dev" },
                { "role": "user", "content": "hi" }
            ]
        });
        inject_skill(&mut dev, "SKILL", &InjectAs::SystemPrepend);
        assert_eq!(dev["messages"][0]["content"], "SKILL\n\nexisting dev");

        let mut arr = json!({
            "messages": [
                { "role": "system", "content": [
                    { "type": "text", "text": "base prompt", "cache_control": { "type": "ephemeral" } }
                ]}
            ]
        });
        inject_skill(&mut arr, "SKILL", &InjectAs::SystemAppend);
        let blocks = arr["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(blocks[1]["text"], "SKILL");
    }

    #[test]
    fn session_store_enforces_ttl_and_max_entries() {
        let store = SkillSessionStore::with_limits(Duration::from_millis(20), 2);
        store.set("a", "precise");
        store.set("b", "explore");
        store.set("c", "draft");
        assert_eq!(store.get("c").as_deref(), Some("draft"));
        assert!(store.get("a").is_none() || store.get("b").is_none());
        std::thread::sleep(Duration::from_millis(30));
        assert!(store.get("c").is_none());
    }
}
