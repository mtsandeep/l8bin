//! Cross-cutting input validation shared by the orchestrator and the agent.
//!
//! The agent must not trust request fields that the orchestrator has already
//! validated: it is network-reachable on its own (mTLS) boundary, and
//! handlers join `project_id` into filesystem paths — so the rule lives here,
//! once, and every crate enforces it.

/// Check if a project ID is a valid DNS label.
/// - Lowercase alphanumeric and hyphens only
/// - 1-63 characters
/// - No leading or trailing hyphens
///
/// The rule doubles as path safety: agents join project ids directly into
/// filesystem paths, so anything that could escape `projects_dir()` is
/// rejected here.
pub fn is_valid_project_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 63 {
        return false;
    }
    if id.starts_with('-') || id.ends_with('-') {
        return false;
    }
    id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ids() {
        assert!(is_valid_project_id("my-app"));
        assert!(is_valid_project_id("app123"));
        assert!(is_valid_project_id("a"));
        assert!(is_valid_project_id("my-cool-app-v2"));
        assert!(is_valid_project_id(&"a".repeat(63)));
    }

    #[test]
    fn invalid_ids() {
        assert!(!is_valid_project_id(""));
        assert!(!is_valid_project_id(&"a".repeat(64)));
        assert!(!is_valid_project_id("-leading"));
        assert!(!is_valid_project_id("trailing-"));
        assert!(!is_valid_project_id("MY-APP"));
        assert!(!is_valid_project_id("my_app"));
        assert!(!is_valid_project_id("my.app"));
        assert!(!is_valid_project_id("my app"));
    }

    #[test]
    fn rejects_path_traversal_and_special_names() {
        assert!(!is_valid_project_id("."));
        assert!(!is_valid_project_id(".."));
        assert!(!is_valid_project_id("a/b"));
        assert!(!is_valid_project_id("a\\b"));
        assert!(!is_valid_project_id("a b"));
        assert!(!is_valid_project_id("...\u{0}"));
        assert!(!is_valid_project_id(".hidden"));
    }
}
