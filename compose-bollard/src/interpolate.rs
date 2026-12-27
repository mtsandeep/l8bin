use std::collections::HashMap;

use crate::Result;
use crate::error::ComposeError;

/// Interpolate `${VAR}`, `${VAR:-default}`, `${VAR:+alternate}`, and `$VAR` patterns
/// in all string values within a serde_yaml::Value tree.
///
/// Variable lookup order: (1) provided `env` map, (2) system environment variables.
/// `$$` produces a literal `$`.
///
/// `strict` controls `${VAR:?msg}`: when true, a missing/empty required variable is a
/// hard error; when false it resolves to empty. Use strict only where the full env is
/// known (e.g. on the node, with its `.env` loaded), not for central validation.
pub fn interpolate(value: &mut serde_yaml::Value, env: &HashMap<String, String>, strict: bool) -> Result<()> {
    match value {
        serde_yaml::Value::Mapping(map) => {
            // Collect keys to avoid borrow issues
            let keys: Vec<serde_yaml::Value> = map.keys().cloned().collect();
            for key in keys {
                if let Some(v) = map.get_mut(&key) {
                    interpolate(v, env, strict)?;
                }
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq.iter_mut() {
                interpolate(item, env, strict)?;
            }
        }
        serde_yaml::Value::String(s) => {
            *s = interpolate_string(s, env, strict)?;
        }
        _ => {}
    }
    Ok(())
}

/// Replace variable references in a single string.
/// Public so env-file loaders can interpolate individual `KEY=VALUE` values
/// with the same rules as the rest of the compose file.
pub fn interpolate_string(s: &str, env: &HashMap<String, String>, strict: bool) -> Result<String> {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '$' {
            match chars.peek() {
                Some('$') => {
                    // $$ -> literal $
                    chars.next();
                    result.push('$');
                }
                Some('{') => {
                    // ${...} form — braces may nest (e.g. ${A:-${B:-c}})
                    chars.next(); // consume '{'
                    let mut expr = String::new();
                    let mut depth = 0usize;
                    loop {
                        match chars.next() {
                            Some('}') if depth == 0 => break,
                            Some('}') => {
                                depth -= 1;
                                expr.push('}');
                            }
                            Some('{') => {
                                depth += 1;
                                expr.push('{');
                            }
                            Some(c) => expr.push(c),
                            None => {
                                return Err(ComposeError::InterpolationError(format!(
                                    "unterminated ${{}}: missing closing brace in '${{{expr}'"
                                )));
                            }
                        }
                    }
                    result.push_str(&resolve_expression(&expr, env, strict)?);
                }
                _ => {
                    // $VAR form — take alphanumeric + underscore chars
                    let mut var_name = String::new();
                    while let Some(&c) = chars.peek() {
                        if c.is_ascii_alphanumeric() || c == '_' {
                            var_name.push(c);
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    if var_name.is_empty() {
                        result.push('$');
                    } else {
                        result.push_str(&resolve_var(&var_name, env));
                    }
                }
            }
        } else {
            result.push(ch);
        }
    }

    Ok(result)
}

/// Resolve a `${expr}` with modifiers. Colon forms test **unset or empty**:
/// `:-` (default), `:+` (alternate), `:?` (error). Bare forms test **unset
/// only**, per the Compose spec: `-` (default), `+` (alternate), `?` (error).
/// Default/alternate/error texts are themselves interpolated, so nested
/// references like `${A:-${B}}` resolve.
fn resolve_expression(expr: &str, env: &HashMap<String, String>, strict: bool) -> Result<String> {
    let (var, rest) = match expr.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        Some(idx) => (&expr[..idx], &expr[idx..]),
        None => (expr, ""),
    };

    if var.is_empty() {
        return Ok(resolve_var(expr, env));
    }

    let set = lookup(var, env);
    let is_set = set.is_some();
    let value = set.clone().unwrap_or_default();
    let empty = value.is_empty();

    // Operator texts may contain nested references.
    let text = |s: &str| interpolate_string(s, env, strict);

    if let Some(default) = rest.strip_prefix(":-") {
        return if empty { text(default) } else { Ok(value) };
    }
    if let Some(default) = rest.strip_prefix('-') {
        return if is_set { Ok(value) } else { text(default) };
    }
    if let Some(alternate) = rest.strip_prefix(":+") {
        return if empty { Ok(String::new()) } else { text(alternate) };
    }
    if let Some(alternate) = rest.strip_prefix('+') {
        return if is_set { text(alternate) } else { Ok(String::new()) };
    }
    if let Some(msg) = rest.strip_prefix(":?") {
        if empty && strict {
            let message = if msg.is_empty() {
                format!("required variable '{var}' is not set or is empty")
            } else {
                msg.to_string()
            };
            return Err(ComposeError::InterpolationError(message));
        }
        return Ok(value);
    }
    if let Some(msg) = rest.strip_prefix('?') {
        if !is_set && strict {
            let message =
                if msg.is_empty() { format!("required variable '{var}' is not set") } else { msg.to_string() };
            return Err(ComposeError::InterpolationError(message));
        }
        return Ok(value);
    }
    if rest.is_empty() {
        Ok(value)
    } else {
        // Unknown operator suffix (e.g. `${VAR/foo/bar}`, unsupported by Compose);
        // resolve as a plain lookup of the whole expression.
        Ok(resolve_var(expr, env))
    }
}

/// Look up a plain variable name in env, falling back to system env.
fn lookup(name: &str, env: &HashMap<String, String>) -> Option<String> {
    env.get(name).cloned().or_else(|| std::env::var(name).ok())
}

/// Look up a plain variable name, resolving to an empty string when unset.
fn resolve_var(name: &str, env: &HashMap<String, String>) -> String {
    lookup(name, env).unwrap_or_default()
}

/// Build an environment map from extra_env KEY=VALUE strings and system env vars.
/// Extra env takes priority over system env.
pub fn build_env_map(extra_env: &[String]) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    for item in extra_env {
        if let Some((k, v)) = item.split_once('=') {
            env.insert(k.to_string(), v.to_string());
        }
    }
    env
}

/// Seed literal `environment:` values for cross-field interpolation (e.g.
/// `command: ${DB_URL}`). Templated values (`$`) are skipped so self-referential
/// vars resolve in place instead of to their own literal.
pub fn extract_compose_env(compose_value: &serde_yaml::Value) -> HashMap<String, String> {
    let mut env = HashMap::new();
    let services = match compose_value.get("services").and_then(|s| s.as_mapping()) {
        Some(m) => m,
        None => return env,
    };
    for (_, svc) in services {
        if let Some(env_val) = svc.get("environment").and_then(|e| e.as_mapping()) {
            for (k, v) in env_val {
                if let (Some(key), Some(val)) = (k.as_str(), v.as_str())
                    && !val.contains('$')
                {
                    env.insert(key.to_string(), val.to_string());
                }
            }
        }
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simple_var() {
        let mut env = HashMap::new();
        env.insert("PORT".to_string(), "8080".to_string());

        let mut val = serde_yaml::Value::String("${PORT}".to_string());
        interpolate(&mut val, &env, false).unwrap();
        assert_eq!(val.as_str().unwrap(), "8080");
    }

    #[test]
    fn test_bare_var() {
        let mut env = HashMap::new();
        env.insert("HOST".to_string(), "localhost".to_string());

        let mut val = serde_yaml::Value::String("$HOST".to_string());
        interpolate(&mut val, &env, false).unwrap();
        assert_eq!(val.as_str().unwrap(), "localhost");
    }

    #[test]
    fn test_default_value() {
        let env = HashMap::new();
        // MISSING_VAR is not set

        let mut val = serde_yaml::Value::String("${MISSING_VAR:-3306}".to_string());
        interpolate(&mut val, &env, false).unwrap();
        assert_eq!(val.as_str().unwrap(), "3306");
    }

    #[test]
    fn test_alternate_value() {
        let mut env = HashMap::new();
        env.insert("DEBUG".to_string(), "1".to_string());

        let mut val = serde_yaml::Value::String("${DEBUG:+verbose}".to_string());
        interpolate(&mut val, &env, false).unwrap();
        assert_eq!(val.as_str().unwrap(), "verbose");
    }

    #[test]
    fn test_alternate_unset() {
        let env = HashMap::new();
        // DEBUG is not set

        let mut val = serde_yaml::Value::String("${DEBUG:+verbose}".to_string());
        interpolate(&mut val, &env, false).unwrap();
        assert_eq!(val.as_str().unwrap(), "");
    }

    #[test]
    fn test_escaped_dollar() {
        let mut val = serde_yaml::Value::String("$$HOME".to_string());
        interpolate(&mut val, &HashMap::new(), false).unwrap();
        assert_eq!(val.as_str().unwrap(), "$HOME");
    }

    #[test]
    fn test_unset_empty() {
        let mut val = serde_yaml::Value::String("${NONEXISTENT}".to_string());
        interpolate(&mut val, &HashMap::new(), false).unwrap();
        assert_eq!(val.as_str().unwrap(), "");
    }

    #[test]
    fn test_nested_in_mapping() {
        let mut env = HashMap::new();
        env.insert("DB_HOST".to_string(), "postgres".to_string());

        let yaml = "environment:\n  DATABASE_URL: postgres://${DB_HOST}:5432/mydb";
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        interpolate(&mut value, &env, false).unwrap();

        let url = value.get("environment").unwrap().get("DATABASE_URL").unwrap().as_str().unwrap();
        assert_eq!(url, "postgres://postgres:5432/mydb");
    }

    #[test]
    fn test_default_with_empty_var() {
        let mut env = HashMap::new();
        env.insert("PORT".to_string(), "".to_string());

        let mut val = serde_yaml::Value::String("${PORT:-3000}".to_string());
        interpolate(&mut val, &env, false).unwrap();
        // :- checks if empty, should use default
        assert_eq!(val.as_str().unwrap(), "3000");
    }

    #[test]
    fn test_build_env_map() {
        let env = build_env_map(&["FOO=bar".to_string(), "BAZ=qux".to_string()]);
        assert_eq!(env.get("FOO").unwrap(), "bar");
        assert_eq!(env.get("BAZ").unwrap(), "qux");
    }

    // ── Self-referential env vars (the original bug) ─────────────────────────

    #[test]
    fn test_self_referential_default_when_unset() {
        // A service defines `PUBLIC_URL: ${PUBLIC_URL:-https://x}` and PUBLIC_URL
        // is not provided anywhere. extract_compose_env must NOT seed the literal,
        // so the `:-` default fires instead of resolving to the raw `${...}` text.
        let yaml = "services:\n  web:\n    environment:\n      PUBLIC_URL: ${PUBLIC_URL:-https://cms.example.com}\n";
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        let compose_env = extract_compose_env(&value);
        // Templated value must not be seeded.
        assert!(!compose_env.contains_key("PUBLIC_URL"));

        let env = build_env_map(&[]);
        interpolate(&mut value, &env, false).unwrap();
        let url = value["services"]["web"]["environment"]["PUBLIC_URL"].as_str().unwrap();
        assert_eq!(url, "https://cms.example.com");
    }

    #[test]
    fn test_self_referential_uses_extra_env_when_provided() {
        // When the var IS provided via extra_env, the self-referential reference
        // resolves to that value rather than the default.
        let yaml = "services:\n  web:\n    environment:\n      PUBLIC_URL: ${PUBLIC_URL:-https://default}\n";
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        let mut env = build_env_map(&[]);
        env.insert("PUBLIC_URL".to_string(), "https://override".to_string());
        interpolate(&mut value, &env, false).unwrap();
        let url = value["services"]["web"]["environment"]["PUBLIC_URL"].as_str().unwrap();
        assert_eq!(url, "https://override");
    }

    // ── `:?` error-if-unset ───────────────────────────────────────────────────

    #[test]
    fn test_required_var_set() {
        let mut env = HashMap::new();
        env.insert("SECRET".to_string(), "abc123".to_string());

        let mut val = serde_yaml::Value::String("${SECRET:?SECRET is required}".to_string());
        interpolate(&mut val, &env, false).unwrap();
        assert_eq!(val.as_str().unwrap(), "abc123");
    }

    #[test]
    fn test_required_var_unset_errors() {
        let env = HashMap::new();
        let mut val = serde_yaml::Value::String("${SECRET:?SECRET is required}".to_string());
        let err = interpolate(&mut val, &env, true).unwrap_err();
        match err {
            ComposeError::InterpolationError(msg) => assert_eq!(msg, "SECRET is required"),
            other => panic!("expected InterpolationError, got {other:?}"),
        }
    }

    #[test]
    fn test_required_var_empty_errors() {
        let mut env = HashMap::new();
        env.insert("SECRET".to_string(), "".to_string());

        let mut val = serde_yaml::Value::String("${SECRET:?}".to_string());
        let err = interpolate(&mut val, &env, true).unwrap_err();
        match err {
            ComposeError::InterpolationError(msg) => assert!(msg.contains("SECRET"), "msg was: {msg}"),
            other => panic!("expected InterpolationError, got {other:?}"),
        }
    }

    #[test]
    fn test_required_var_lenient_resolves_empty() {
        // Non-strict mode (central validation, no runtime secrets): a missing
        // required var resolves to empty instead of erroring.
        let env = HashMap::new();
        let mut val = serde_yaml::Value::String("${SECRET:?SECRET is required}".to_string());
        interpolate(&mut val, &env, false).unwrap();
        assert_eq!(val.as_str().unwrap(), "");
    }

    // ── Cross-field literal resolution still works ────────────────────────────

    #[test]
    fn test_cross_field_literal_env_reference() {
        // A literal env value is available for interpolation of OTHER fields.
        let yaml = "services:\n  web:\n    environment:\n      DB_URL: postgres://x\n    command: app --db ${DB_URL}\n";
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        // Mirror parse_with_interpolation: literal env values are seeded for cross-field use.
        let mut env = build_env_map(&[]);
        env.extend(extract_compose_env(&value));
        interpolate(&mut value, &env, false).unwrap();
        let cmd = value["services"]["web"]["command"].as_str().unwrap();
        assert_eq!(cmd, "app --db postgres://x");
    }

    // ── Nested braces and recursive operator texts ────────────────────────────

    #[test]
    fn test_nested_default_resolves() {
        let env = HashMap::new();
        let mut val = serde_yaml::Value::String("${A:-${B:-c}}".to_string());
        interpolate(&mut val, &env, false).unwrap();
        assert_eq!(val.as_str().unwrap(), "c");
    }

    #[test]
    fn test_nested_default_uses_inner_value() {
        let mut env = HashMap::new();
        env.insert("B".to_string(), "bee".to_string());
        let mut val = serde_yaml::Value::String("${A:-${B:-c}}".to_string());
        interpolate(&mut val, &env, false).unwrap();
        assert_eq!(val.as_str().unwrap(), "bee");
    }

    #[test]
    fn test_default_text_is_interpolated() {
        let mut env = HashMap::new();
        env.insert("B".to_string(), "bee".to_string());
        let mut val = serde_yaml::Value::String("${A:-x$B}".to_string());
        interpolate(&mut val, &env, false).unwrap();
        assert_eq!(val.as_str().unwrap(), "xbee");
    }

    // ── Bare (unset-only) operator forms ──────────────────────────────────────

    #[test]
    fn test_bare_dash_defaults_only_when_unset() {
        let mut env = HashMap::new();
        env.insert("SET_EMPTY".to_string(), String::new());
        let mut set = serde_yaml::Value::String("${SET_EMPTY-fallback}".to_string());
        interpolate(&mut set, &env, false).unwrap();
        assert_eq!(set.as_str().unwrap(), "", "set-but-empty keeps the empty value");

        let mut unset = serde_yaml::Value::String("${UNSET-fallback}".to_string());
        interpolate(&mut unset, &env, false).unwrap();
        assert_eq!(unset.as_str().unwrap(), "fallback");
    }

    #[test]
    fn test_bare_plus_alternates_only_when_unset() {
        let mut env = HashMap::new();
        env.insert("SET_EMPTY".to_string(), String::new());
        let mut set = serde_yaml::Value::String("${SET_EMPTY+alt}".to_string());
        interpolate(&mut set, &env, false).unwrap();
        assert_eq!(set.as_str().unwrap(), "alt", "bare + fires when set, even if empty");

        let mut unset = serde_yaml::Value::String("${UNSET+alt}".to_string());
        interpolate(&mut unset, &env, false).unwrap();
        assert_eq!(unset.as_str().unwrap(), "");
    }

    #[test]
    fn test_bare_question_errors_only_when_unset() {
        let mut env = HashMap::new();
        env.insert("SET_EMPTY".to_string(), String::new());
        let mut set = serde_yaml::Value::String("${SET_EMPTY?required}".to_string());
        interpolate(&mut set, &env, true).unwrap();
        assert_eq!(set.as_str().unwrap(), "", "set-but-empty passes bare ?");

        let mut unset = serde_yaml::Value::String("${UNSET?required}".to_string());
        let err = interpolate(&mut unset, &env, true).unwrap_err();
        assert!(matches!(err, ComposeError::InterpolationError(m) if m == "required"));
    }
}
