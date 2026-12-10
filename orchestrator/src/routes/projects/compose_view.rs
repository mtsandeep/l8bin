//! Read-only compose viewer. Returns the master's stored `compose.yaml` with
//! structured secret values redacted, preserving comments and formatting.

use std::path::PathBuf;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Serialize;

use litebin_common::types::{DeployType, find_compose_file};

use crate::AppState;

const MAX_COMPOSE_BYTES: usize = 1024 * 1024;
const REDACTED: &str = "\"**redacted**\"";
const SENSITIVE_KEY_PARTS: &[&str] = &["password", "passwd", "secret", "token", "key", "auth", "credential"];

#[derive(Serialize, utoipa::ToSchema)]
pub struct ComposeViewResponse {
    pub project_id: String,
    pub filename: String,
    /// Host-side path on the master, for SSH edits.
    pub compose_path: String,
    /// Redacted compose text; comments and formatting are preserved.
    pub content: String,
    /// Whether any value was replaced with `**redacted**`.
    pub redacted: bool,
}

#[utoipa::path(
    get,
    path = "/projects/{id}/compose",
    description = "Read the master's stored compose file with structured secret values redacted. Comments and formatting are preserved; values from `.env` are never included.",
    params(("id" = String, Path, description = "Project ID")),
    responses(
        (status = 200, body = ComposeViewResponse),
        (status = 400, description = "Project is not a compose project"),
        (status = 404, description = "Project or compose file not found"),
        (status = 413, description = "Compose file too large to display"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "projects",
    security(
        ("session_auth" = []),
        ("bearer_token" = []),
    ),
)]
pub async fn get_project_compose(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
) -> Result<Json<ComposeViewResponse>, (StatusCode, String)> {
    let project = sqlx::query_as::<_, crate::db::models::Project>("SELECT * FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("database error: {e}")))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("project '{project_id}' not found")))?;

    if project.deploy_type != Some(DeployType::Compose) {
        return Err((StatusCode::BAD_REQUEST, format!("project '{}' is not a compose project", project.id)));
    }

    let dir = PathBuf::from("projects").join(&project.id);
    let Some(filename) = find_compose_file(&dir) else {
        return Err((
            StatusCode::NOT_FOUND,
            format!(
                "compose file is not available on the master for project '{}' — redeploy to restore it",
                project.id
            ),
        ));
    };

    let content = std::fs::read_to_string(dir.join(filename))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("failed to read {filename}: {e}")))?;
    if content.len() > MAX_COMPOSE_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("compose file is larger than {MAX_COMPOSE_BYTES} bytes and cannot be displayed"),
        ));
    }

    let (content, redacted) = redact_compose(&content);
    let host_dir = state.docker.projects_host_dir().unwrap_or("projects");
    let compose_path = format!("{}/{}/{}", host_dir.trim_end_matches('/'), project.id, filename);
    Ok(Json(ComposeViewResponse {
        project_id: project.id,
        filename: filename.to_string(),
        compose_path,
        content,
        redacted,
    }))
}

/// Indentation frame for the block path (`services` → service → `environment` …).
struct Frame {
    indent: usize,
    key: String,
}

/// Redact literal values under `services.*.environment`, `services.*.build.args`
/// and sensitive `services.*.labels`, leaving comments and formatting untouched.
fn redact_compose(content: &str) -> (String, bool) {
    let mut out = String::with_capacity(content.len());
    let mut stack: Vec<Frame> = Vec::new();
    let mut changed = false;
    // Indent of a block scalar (`KEY: |` / `>`) whose body must be redacted.
    let mut block_scalar: Option<usize> = None;

    for line in content.split_inclusive('\n') {
        let (raw, ending) = split_line_ending(line);

        if let Some(parent_indent) = block_scalar {
            if raw.trim().is_empty() {
                out.push_str(line);
                continue;
            }
            let indent = indent_of(raw);
            if indent > parent_indent {
                // Everything inside a block scalar is content (including `#`), so
                // drop it all rather than preserving what looks like a comment.
                out.push_str(&" ".repeat(indent));
                out.push_str("**redacted**");
                out.push_str(ending);
                changed = true;
                continue;
            }
            block_scalar = None;
        }

        let (body, comment) = split_comment(raw);
        let indent = indent_of(body);
        let trimmed = &body[indent..];
        let is_seq = trimmed == "-" || trimmed.starts_with("- ");

        // Pop frames until the current line sits inside the remaining path.
        while let Some(top) = stack.last() {
            if top.indent > indent || (top.indent == indent && !is_seq) {
                stack.pop();
            } else {
                break;
            }
        }

        let path: Vec<&str> = stack.iter().map(|f| f.key.as_str()).collect();

        if is_seq {
            let entry = parse_seq_entry(body, indent);
            let target = is_env_path(&path)
                || is_build_args_path(&path)
                || (is_labels_path(&path) && entry.key.as_deref().is_some_and(sensitive_key));
            if target
                && let Some(start) = entry.value_start
                && let Some(end) = entry.value_end
                && let Some(new_body) = redact_value(body, start, end, entry.quote)
            {
                out.push_str(&new_body);
                out.push_str(comment);
                out.push_str(ending);
                changed = true;
                continue;
            }
        } else if let Some((key, value_start)) = parse_mapping(body, indent) {
            let key = unquote(&key).to_string();
            let value = body[value_start..].trim();
            let block_value = value.starts_with('|') || value.starts_with('>');

            let inline_secret = ((key == "environment" && is_service_path(&path))
                || (key == "args" && is_build_path(&path))
                || (key == "labels" && is_service_path(&path) && contains_sensitive_label(value)))
                && !value.is_empty();
            let entry_secret = (is_env_path(&path) || is_build_args_path(&path) || is_labels_path(&path))
                && (!is_labels_path(&path) || sensitive_key(&key));

            if inline_secret || entry_secret {
                if block_value && entry_secret {
                    // Keep the `|`/`>` header and redact its body on following lines.
                    block_scalar = Some(indent);
                } else if let Some(new_body) = redact_value(body, value_start, body.trim_end().len(), None) {
                    out.push_str(&new_body);
                    out.push_str(comment);
                    out.push_str(ending);
                    changed = true;
                    continue;
                }
            }

            if value.is_empty() || block_value {
                stack.push(Frame { indent, key });
            }
        }

        out.push_str(line);
    }

    (out, changed)
}

struct SeqEntry {
    key: Option<String>,
    /// Byte index where the (unquoted) value starts.
    value_start: Option<usize>,
    /// Byte index just past the value (before a closing quote, when the entry is quoted).
    value_end: Option<usize>,
    /// The quote wrapping the whole entry, if any.
    quote: Option<char>,
}

fn split_line_ending(line: &str) -> (&str, &str) {
    if let Some(raw) = line.strip_suffix("\r\n") {
        (raw, "\r\n")
    } else if let Some(raw) = line.strip_suffix('\n') {
        (raw, "\n")
    } else {
        (line, "")
    }
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn unquote(value: &str) -> &str {
    let value = value.trim();
    for quote in ['"', '\''] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            return &value[1..value.len() - 1];
        }
    }
    value
}

/// Split a line at a YAML comment (`#` at start or after whitespace, outside quotes).
fn split_comment(line: &str) -> (&str, &str) {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_single
                && !in_double
                && (i == 0 || line[..i].chars().next_back().is_some_and(char::is_whitespace)) =>
            {
                return (&line[..i], &line[i..]);
            }
            _ => {}
        }
    }
    (line, "")
}

/// `key: value` → key and the byte index where the value starts (after the `:`).
fn parse_mapping(body: &str, indent: usize) -> Option<(String, usize)> {
    let s = &body[indent..];
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            ':' if !in_single && !in_double => {
                let next = s[i + 1..].chars().next();
                if next.is_none() || next.is_some_and(char::is_whitespace) {
                    return Some((s[..i].trim().to_string(), indent + i + 1));
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse `- KEY=VALUE`, including the `- "KEY=VALUE"` form.
fn parse_seq_entry(body: &str, indent: usize) -> SeqEntry {
    let content = &body[indent + 1..];
    let rest = content.trim_start();
    let offset = body.len() - rest.len();
    let rest = rest.trim_end();
    if rest.is_empty() {
        return SeqEntry { key: None, value_start: None, value_end: None, quote: None };
    }

    let quote = ['"', '\''].into_iter().find(|q| rest.len() >= 2 && rest.starts_with(*q) && rest.ends_with(*q));
    let (inner, inner_offset, quote) = match quote {
        Some(q) => (&rest[1..rest.len() - 1], offset + 1, Some(q)),
        None => (rest, offset, None),
    };

    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '=' if !in_single && !in_double => {
                let value_start = inner_offset + i + 1;
                let value_end = match quote {
                    Some(_) => offset + rest.len() - 1,
                    None => body.trim_end().len(),
                };
                return SeqEntry {
                    key: Some(unquote(&inner[..i]).to_string()),
                    value_start: Some(value_start),
                    value_end: Some(value_end),
                    quote,
                };
            }
            _ => {}
        }
    }

    SeqEntry { key: Some(unquote(inner).to_string()), value_start: None, value_end: None, quote }
}

/// Replace `body[start..end]` with the redaction marker, unless it is only a
/// `${VAR}` / `$VAR` reference. Quoted sequence entries keep their outer quotes.
fn redact_value(body: &str, start: usize, end: usize, quote: Option<char>) -> Option<String> {
    let value = &body[start..end];
    let leading = value.len() - value.trim_start().len();
    let trimmed = value.trim();
    if trimmed.is_empty() || is_env_reference(unquote(trimmed)) {
        return None;
    }
    let marker = if quote.is_some() { "**redacted**" } else { REDACTED };
    let mut out = String::with_capacity(body.len() + marker.len());
    out.push_str(&body[..start + leading]);
    out.push_str(marker);
    out.push_str(&body[end..]);
    Some(out)
}

fn is_env_reference(value: &str) -> bool {
    if let Some(rest) = value.strip_prefix("${") {
        return rest.strip_suffix('}').is_some_and(is_var_name);
    }
    value.strip_prefix('$').is_some_and(is_var_name)
}

fn is_var_name(value: &str) -> bool {
    let mut chars = value.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_service_path(path: &[&str]) -> bool {
    path.len() == 2 && path[0] == "services"
}

fn is_env_path(path: &[&str]) -> bool {
    path.len() == 3 && path[0] == "services" && path[2] == "environment"
}

fn is_build_path(path: &[&str]) -> bool {
    path.len() == 3 && path[0] == "services" && path[2] == "build"
}

fn is_build_args_path(path: &[&str]) -> bool {
    path.len() == 4 && path[0] == "services" && path[2] == "build" && path[3] == "args"
}

fn is_labels_path(path: &[&str]) -> bool {
    path.len() == 3 && path[0] == "services" && path[2] == "labels"
}

fn sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_KEY_PARTS.iter().any(|part| lower.contains(part))
}

fn contains_sensitive_label(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    SENSITIVE_KEY_PARTS.iter().any(|part| lower.contains(part))
}

#[cfg(test)]
mod tests {
    use super::redact_compose;

    #[test]
    fn map_environment_redacts_values_and_keeps_comments() {
        let yaml = "services:\n  app:\n    environment:\n      # DB password\n      DB_PASSWORD: hunter2  # rotate me\n      DB_USER: admin\n      DB_HOST: \"${DB_HOST}\"\n";
        let (out, changed) = redact_compose(yaml);
        assert!(changed);
        assert!(out.contains("# DB password"));
        assert!(out.contains("DB_PASSWORD: \"**redacted**\"  # rotate me"));
        assert!(out.contains("DB_USER: \"**redacted**\""));
        assert!(out.contains("DB_HOST: \"${DB_HOST}\""));
    }

    #[test]
    fn list_environment_redacts_values_including_quoted_entries() {
        let yaml = "services:\n  app:\n    environment:\n      - TOKEN=abc123  # secret\n      - MODE=prod\n      - \"QUOTED=value\"\n      - FROM_HOST\n      - FROM_ENV=${SOME_VAR}\n";
        let (out, changed) = redact_compose(yaml);
        assert!(changed);
        assert!(out.contains("- TOKEN=\"**redacted**\"  # secret"));
        assert!(out.contains("- MODE=\"**redacted**\""));
        assert!(out.contains("- \"QUOTED=**redacted**\""));
        assert!(out.contains("- FROM_HOST"));
        assert!(out.contains("- FROM_ENV=${SOME_VAR}"));
    }

    #[test]
    fn quoted_value_with_hash_keeps_real_comment() {
        let yaml = "services:\n  app:\n    environment:\n      PASS: \"a # b\"  # real comment\n";
        let (out, changed) = redact_compose(yaml);
        assert!(changed);
        assert!(out.contains("PASS: \"**redacted**\"  # real comment"));
    }

    #[test]
    fn unrelated_services_and_flattened_lists_are_untouched() {
        let yaml = "services:\n  app:\n    image: nginx\n  db:\n    environment:\n      POSTGRES_PASSWORD: secret\n";
        let (out, changed) = redact_compose(yaml);
        assert!(changed);
        assert!(out.contains("image: nginx"));
        assert!(out.contains("POSTGRES_PASSWORD: \"**redacted**\""));
    }

    #[test]
    fn top_level_environment_is_not_a_service_environment() {
        let yaml = "environment:\n  NOT_A_SERVICE: value\nservices:\n  app:\n    image: nginx\n";
        let (out, changed) = redact_compose(yaml);
        assert!(!changed);
        assert!(out.contains("NOT_A_SERVICE: value"));
    }

    #[test]
    fn build_args_and_sensitive_labels_are_redacted() {
        let yaml = "services:\n  app:\n    build:\n      args:\n        NPM_TOKEN: npm_abc\n        NODE_ENV: production\n    labels:\n      traefik.http.middlewares.auth.basicauth.users: admin:$$apr1$$x\n      com.example.team: platform\n";
        let (out, changed) = redact_compose(yaml);
        assert!(changed);
        assert!(out.contains("NPM_TOKEN: \"**redacted**\""));
        assert!(out.contains("NODE_ENV: \"**redacted**\""));
        assert!(out.contains("basicauth.users: \"**redacted**\""));
        assert!(out.contains("com.example.team: platform"));
    }

    #[test]
    fn inline_environment_is_redacted_whole() {
        let yaml = "services:\n  app:\n    environment: { DB_PASSWORD: hunter2, DB_USER: admin }\n    image: nginx\n";
        let (out, changed) = redact_compose(yaml);
        assert!(changed);
        assert!(out.contains("environment: \"**redacted**\""));
        assert!(out.contains("image: nginx"));
    }

    #[test]
    fn block_scalar_environment_is_redacted() {
        let yaml = "services:\n  app:\n    environment:\n      PRIVATE_KEY: |\n        -----BEGIN KEY-----\n        abcdef\n        -----END KEY-----\n      OTHER: value\n";
        let (out, changed) = redact_compose(yaml);
        assert!(changed);
        assert!(out.contains("PRIVATE_KEY: |"));
        assert!(out.contains("**redacted**"));
        assert!(out.contains("OTHER: \"**redacted**\""));
        assert!(!out.contains("BEGIN KEY"));
    }

    #[test]
    fn same_indent_sequence_stays_inside_environment() {
        let yaml = "services:\n  app:\n    environment:\n    - A=1\n    - B=2\n    ports:\n    - \"80\"\n";
        let (out, changed) = redact_compose(yaml);
        assert!(changed);
        assert!(out.contains("- A=\"**redacted**\""));
        assert!(out.contains("- B=\"**redacted**\""));
        assert!(out.contains("ports:"));
        assert!(out.contains("- \"80\""));
    }

    #[test]
    fn no_secrets_means_no_change() {
        let yaml = "# plain\nservices:\n  app:\n    image: nginx:alpine\n    environment:\n      HOST: ${HOST}\n";
        let (out, changed) = redact_compose(yaml);
        assert!(!changed);
        assert_eq!(out, yaml);
    }
}
