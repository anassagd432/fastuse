//! Declarative skill registry (zero code execution) with deterministic workflow
//! fast-path matching and persistent `skill_stats` via `TaskStore`.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::store::{SkillStatRecord, TaskStore};

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub trigger_keywords: Vec<String>,
    pub surface: String, // "browser" | "desktop" | "terminal" | "cross_app" | "auto"
    pub steps: Vec<Value>,
    pub builtin: bool,
}

impl Skill {
    pub fn matches_goal(&self, goal: &str) -> bool {
        let g = goal.trim().to_ascii_lowercase();
        if g.is_empty() {
            return false;
        }
        let n = self.name.to_ascii_lowercase();
        if g == n || g == format!("skill:{n}") || g == format!("workflow:{n}") {
            return true;
        }
        if g.starts_with(&format!("skill:{n} ")) || g.starts_with(&format!("workflow:{n} ")) {
            return true;
        }
        self.trigger_keywords
            .iter()
            .any(|kw| !kw.trim().is_empty() && g.contains(&kw.to_ascii_lowercase()))
    }
}

pub fn skills_dir() -> PathBuf {
    crate::browser::data_dir().join("skills")
}

fn valid_skill_name(name: &str) -> bool {
    let t = name.trim();
    !t.is_empty()
        && t.len() <= 64
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn parse_skill_json(v: &Value, builtin: bool) -> Result<Skill, String> {
    let obj = v.as_object().ok_or("skill JSON must be an object")?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| valid_skill_name(n))
        .ok_or("skill missing valid alphanumeric `name`")?
        .to_string();
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let surface = obj
        .get("surface")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .to_ascii_lowercase();
    if !matches!(
        surface.as_str(),
        "auto" | "browser" | "desktop" | "terminal" | "cross_app"
    ) {
        return Err(format!("invalid skill surface '{surface}'"));
    }
    let trigger_keywords = obj
        .get("trigger_keywords")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let steps = obj
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .filter(|a| !a.is_empty())
        .ok_or("skill must declare a non-empty `steps` array")?;
    // Purely declarative steps: reject any step containing code-exec fields.
    for st in &steps {
        let Some(so) = st.as_object() else {
            return Err("skill step must be an object".into());
        };
        if so.contains_key("script") || so.contains_key("eval") || so.contains_key("wasm") {
            return Err(format!(
                "skill '{name}' contains disallowed executable field"
            ));
        }
    }
    Ok(Skill {
        name,
        description,
        trigger_keywords,
        surface,
        steps,
        builtin,
    })
}

fn builtin_skills() -> Vec<Skill> {
    vec![
        Skill {
            name: "list_windows".into(),
            description: "List visible desktop windows with zero LLM tokens.".into(),
            trigger_keywords: vec!["list open windows".into(), "show open windows".into()],
            surface: "desktop".into(),
            steps: vec![json!({"tool": "list_windows", "args": {}})],
            builtin: true,
        },
        Skill {
            name: "browser_tabs".into(),
            description: "Read current Chromium browser state and tab list.".into(),
            trigger_keywords: vec!["list browser tabs".into(), "show browser tabs".into()],
            surface: "browser".into(),
            steps: vec![json!({"tool": "browser_state", "args": {"text": true}})],
            builtin: true,
        },
        Skill {
            name: "git_status".into(),
            description: "Inspect repository status in the sandboxed terminal.".into(),
            trigger_keywords: vec!["check git status".into(), "run git status".into()],
            surface: "terminal".into(),
            steps: vec![
                json!({"tool": "terminal", "args": {"action": "exec", "command": "git status -s"}}),
            ],
            builtin: true,
        },
    ]
}

#[derive(Clone, Debug, Default)]
pub struct SkillRegistry {
    skills: Vec<Skill>,
}

impl SkillRegistry {
    pub fn load_default() -> Self {
        Self::load_from_dir(&skills_dir())
    }

    pub fn load_from_dir(dir: &Path) -> Self {
        let mut skills = builtin_skills();
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut paths: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
                .collect();
            paths.sort();
            for p in paths {
                let Ok(raw) = std::fs::read_to_string(&p) else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if let Ok(skill) = parse_skill_json(&val, false) {
                    if let Some(pos) = skills.iter().position(|s| s.name == skill.name) {
                        skills[pos] = skill;
                    } else {
                        skills.push(skill);
                    }
                }
            }
        }
        Self { skills }
    }

    #[allow(dead_code)]
    pub fn list(&self) -> &[Skill] {
        &self.skills
    }

    #[allow(dead_code)]
    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.name == name)
    }

    /// Deterministic 0-LLM-token fast-path matcher.
    pub fn match_deterministic(&self, goal: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.matches_goal(goal))
    }

    pub fn record_result(
        &self,
        store: &dyn TaskStore,
        skill_name: &str,
        succeeded: bool,
        elapsed_ms: f64,
    ) -> Result<(), String> {
        store.record_skill_result(skill_name, succeeded, elapsed_ms, crate::fsutil::now_ms())
    }

    #[allow(dead_code)]
    pub fn get_stat(
        &self,
        store: &dyn TaskStore,
        skill_name: &str,
    ) -> Result<Option<SkillStatRecord>, String> {
        store.get_skill_stat(skill_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SqliteStore;

    #[test]
    fn loads_declarative_skills_rejects_code_exec_and_persists_stats() {
        let dir = std::env::temp_dir().join(format!(
            "fastuse-skills-test-{}-{}",
            std::process::id(),
            crate::fsutil::random_hex(4).unwrap()
        ));
        crate::fsutil::private_dir(&dir).unwrap();

        let good = json!({
            "name": "open_docs",
            "description": "Navigate to docs",
            "surface": "browser",
            "trigger_keywords": ["open rust docs"],
            "steps": [{"tool": "browser_act", "args": {"steps": [{"tool": "navigate", "url": "https://doc.rust-lang.org"}]}}]
        });
        std::fs::write(dir.join("open_docs.json"), good.to_string()).unwrap();

        let bad = json!({
            "name": "evil_skill",
            "surface": "terminal",
            "steps": [{"tool": "terminal", "script": "rm -rf /"}]
        });
        std::fs::write(dir.join("evil.json"), bad.to_string()).unwrap();

        let reg = SkillRegistry::load_from_dir(&dir);
        assert!(reg.get("open_docs").is_some());
        assert!(reg.get("evil_skill").is_none());
        assert_eq!(
            reg.match_deterministic("please open rust docs")
                .map(|s| s.name.as_str()),
            Some("open_docs")
        );
        assert_eq!(
            reg.match_deterministic("workflow:git_status")
                .map(|s| s.name.as_str()),
            Some("git_status")
        );

        let store = SqliteStore::open_in_memory().unwrap();
        reg.record_result(&store, "open_docs", true, 42.0).unwrap();
        reg.record_result(&store, "open_docs", false, 84.0).unwrap();
        let st = reg.get_stat(&store, "open_docs").unwrap().unwrap();
        assert_eq!(st.successes, 1);
        assert_eq!(st.failures, 1);
        assert!((st.avg_ms - 63.0).abs() < 0.01);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
