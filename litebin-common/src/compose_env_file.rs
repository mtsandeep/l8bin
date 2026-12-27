//! Node-side loading of compose `env_file:` references.
//!
//! Compose-declared env files live beside `compose.yaml` under `projects/<id>/`.
//! Every path is confined to that project directory — `..` escapes and paths
//! resolving outside it are rejected, so a compose file can never make LiteBin
//! read arbitrary node files.
//!
//! Files are parsed per the Compose spec's env-file format (comments, blank
//! lines, quoting, inline comments, escapes, yaml-style `KEY: value`, bare
//! `VAR` inheritance). Values are interpolated with compose-bollard's `${VAR}`
//! rules against a layered pool — project runtime env > compose `environment:`
//! values > keys from earlier env files — mirroring compose-go's resolver, with
//! the node system env as outermost fallback. Single-quoted values stay
//! literal, and `format: raw` files pass values as-is (quotes and `$` kept).
//!
//! dotenvy is deliberately NOT used here: it silently performs its own
//! `${VAR}` substitution (resolving against earlier keys in the file, unknown
//! vars → empty), which would fight the interpolation below.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use compose_bollard::interpolate::interpolate_string;
use compose_bollard::parse::EnvFileSpec;

/// Resolve `rel` inside `base`, lexically normalized, or error when it escapes `base`.
///
/// Rejects `..` components and absolute paths that don't land inside `base`
/// (an absolute `rel` replaces `base` when joined, so containment fails).
pub fn confine_path(base: &Path, rel: &str) -> Result<PathBuf> {
    if rel.trim().is_empty() {
        bail!("path is empty");
    }
    let mut normalized = PathBuf::new();
    for component in base.join(rel).components() {
        match component {
            Component::Normal(c) => normalized.push(c),
            Component::RootDir | Component::Prefix(_) => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => bail!("'..' is not allowed; env_file paths must stay inside the project directory"),
        }
    }
    if !normalized.starts_with(base) {
        bail!("resolves outside the project directory; use paths relative to compose.yaml");
    }
    Ok(normalized)
}

/// True for flat, safe file names accepted by the env-files upload API:
/// a single path component with a conservative charset (no separators,
/// no `..` traversal, no shell/host-specific characters).
pub fn is_flat_env_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Load one service's `env_file` entries into ordered `KEY=VALUE` strings.
///
/// Files are processed in declaration order; for duplicate keys the last file
/// wins (first-seen key order is kept). A missing file errors when `required`
/// and `strict` are both set (real container start) and is silently skipped
/// otherwise (validation, preflight, `required: false`).
///
/// `interp_env` is the external `${VAR}` lookup pool (per service: project
/// runtime env over compose `environment:` values); keys from the env files
/// join it as they are parsed, after the external layer — compose-go's order.
pub fn resolve_service_env_files(
    base: &Path,
    specs: &[EnvFileSpec],
    interp_env: &HashMap<String, String>,
    strict: bool,
) -> Result<Vec<String>> {
    let mut pool = interp_env.clone();
    let mut order: Vec<String> = Vec::new();
    let mut values: HashMap<String, String> = HashMap::new();

    for spec in specs {
        let path = confine_path(base, &spec.path).map_err(|e| anyhow!("env_file '{}': {e}", spec.path))?;
        if !path.exists() {
            if spec.required && strict {
                return Err(anyhow!(
                    "env_file '{}' is required but missing at '{}'; place the file on the node (re-run `l8b ship` with it next to the compose file, or create it manually) and start again",
                    spec.path,
                    path.display()
                ));
            }
            if spec.required {
                tracing::debug!(path = %path.display(), "env_file missing in lenient parse; skipping");
            }
            continue;
        }

        // Defense in depth: confinement is lexical — a symlink inside the
        // project dir could point outside, so verify the real target.
        let base_canonical = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
        match path.canonicalize() {
            Ok(target) if target.starts_with(&base_canonical) => {}
            Ok(target) => {
                if spec.required && strict {
                    return Err(anyhow!(
                        "env_file '{}' resolves outside the project directory ('{}' → '{}')",
                        spec.path,
                        path.display(),
                        target.display()
                    ));
                }
                tracing::warn!(
                    path = %path.display(),
                    target = %target.display(),
                    "env_file resolves outside the project directory; skipping"
                );
                continue;
            }
            // Canonicalize failed (e.g. race) — let the read below report it.
            Err(_) => {}
        }

        let format_raw = match spec.format.as_deref() {
            None => false,
            Some("raw") => true,
            Some(other) => {
                if spec.required && strict {
                    return Err(anyhow!("env_file '{}': unsupported format '{other}' (supported: raw)", spec.path));
                }
                tracing::warn!(format = %other, "unsupported env_file format; skipping");
                continue;
            }
        };

        let pairs = load_env_file(&path, format_raw, interp_env, &mut pool, strict)
            .with_context(|| format!("env_file '{}'", spec.path))?;
        for (key, value) in pairs {
            if !values.contains_key(&key) {
                order.push(key.clone());
            }
            values.insert(key, value);
        }
    }

    Ok(order.into_iter().map(|key| format!("{}={}", key, values[&key])).collect())
}

/// Parse one env file into ordered (key, value) pairs.
///
/// Unquoted and double-quoted values are `${VAR}`-interpolated against the
/// threaded `pool`; single-quoted values stay literal; bare `VAR` lines inherit
/// from the external environment and are skipped when unset. `format_raw`
/// passes values as-is (quotes and `$` kept), like `docker run --env-file`.
fn load_env_file(
    path: &Path,
    format_raw: bool,
    external: &HashMap<String, String>,
    pool: &mut HashMap<String, String>,
    strict: bool,
) -> Result<Vec<(String, String)>> {
    let content = std::fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;

    let mut pairs = Vec::new();
    for (key, value) in parse_env_file_content(&content, format_raw) {
        let resolved = match value {
            EnvValue::Inherited => match external.get(&key) {
                Some(v) => v.clone(),
                None => continue,
            },
            EnvValue::Literal(v) => v,
            EnvValue::Interpolated(v) => {
                interpolate_string(&v, pool, strict).map_err(|e| anyhow!("interpolating '{key}': {e}"))?
            }
        };
        // Later references — and later files of this service — can resolve this
        // key, but the external environment wins on collisions (compose-go
        // checks its lookupFn before the accumulated file keys).
        if !external.contains_key(&key) {
            pool.insert(key.clone(), resolved.clone());
        }
        pairs.push((key, resolved));
    }
    Ok(pairs)
}

/// How a value was written, per the Compose env-file format.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EnvValue {
    /// Single-quoted (or anything under `format: raw`): used verbatim.
    Literal(String),
    /// Unquoted or double-quoted: `${VAR}`-interpolated on load.
    Interpolated(String),
    /// Bare `VAR` line: inherited from the external environment.
    Inherited,
}

/// Parse env file content per the Compose spec: `VAR[=[VAL]]` lines (`:`
/// works as the separator too), `#` comments, optional `export` prefix,
/// quoting (quoted values may span lines), inline comments needing a preceding
/// space. With `raw` set: everything after the `=` is kept verbatim — the
/// `docker run --env-file` parser.
fn parse_env_file_content(content: &str, raw: bool) -> Vec<(String, EnvValue)> {
    let lines: Vec<&str> = content.lines().collect();
    let mut pairs = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        i += 1;
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Optional `export` prefix — whitespace after it, so a key literally
        // named `exported` is not caught.
        let line = match trimmed.strip_prefix("export") {
            Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
            _ => trimmed,
        };
        // '=' terminates the key; the yaml-style `:` does too except in raw
        // mode, whose parser splits on '=' alone.
        let sep = if raw { line.find('=') } else { line.find(['=', ':']) };
        let Some(split) = sep else {
            let key = line.trim();
            if !key.is_empty() {
                pairs.push((key.to_string(), EnvValue::Inherited));
            }
            continue;
        };
        let key = line[..split].trim();
        if key.is_empty() {
            continue;
        }
        let raw_value = &line[split + 1..];

        // `raw` first: docker's kvfile keeps everything after the `=` verbatim,
        // including a leading `#` (only full-line comments are comments).
        let value = if raw {
            EnvValue::Literal(raw_value.trim_end().to_string())
        } else {
            // compose-go left-trims first, so a leading-# value is empty:
            // `FOO= # comment` → "".
            let v = raw_value.trim_start();
            if v.starts_with('#') {
                EnvValue::Interpolated(String::new())
            } else if let Some(rest) = v.strip_prefix('"') {
                EnvValue::Interpolated(quoted_across_lines(&lines, &mut i, rest, '"', true))
            } else if let Some(rest) = v.strip_prefix('\'') {
                EnvValue::Literal(quoted_across_lines(&lines, &mut i, rest, '\'', false))
            } else {
                EnvValue::Interpolated(strip_inline_comment(v))
            }
        };
        pairs.push((key.to_string(), value));
    }
    pairs
}

/// Scan a quoted value starting at `rest` (content after the opening quote on
/// the first line). If the closing quote is not on that line, continuation
/// lines are consumed (`*i` advances) until it closes or the file ends —
/// multi-line quoted values (PEM blocks, JSON) parse like in compose-go.
fn quoted_across_lines(lines: &[&str], i: &mut usize, rest: &str, quote: char, process_escapes: bool) -> String {
    let mut source = rest.to_string();
    loop {
        let (inner, closed) = parse_quoted(&source, quote, process_escapes);
        if closed || *i >= lines.len() {
            return inner;
        }
        source.push('\n');
        source.push_str(lines[*i]);
        *i += 1;
    }
}

/// Consume a quoted value up to the closing quote. Returns whether the closing
/// quote was found (unterminated values run to end of input). Double-quoted
/// (`process_escapes`) supports `\n`, `\r`, `\t`, `\\`, `\"`; single-quoted
/// only escapes `\'`. Newlines from continuation lines stay in the value.
fn parse_quoted(rest: &str, quote: char, process_escapes: bool) -> (String, bool) {
    let mut out = String::new();
    let mut chars = rest.chars();
    loop {
        match chars.next() {
            None => return (out, false),
            Some(c) if c == quote => return (out, true),
            Some('\\') => match chars.next() {
                Some('n') if process_escapes => out.push('\n'),
                Some('r') if process_escapes => out.push('\r'),
                Some('t') if process_escapes => out.push('\t'),
                Some(e) if process_escapes && (e == quote || e == '\\') => out.push(e),
                Some('\'') if !process_escapes => out.push('\''),
                Some(e) => {
                    out.push('\\');
                    out.push(e);
                }
                None => out.push('\\'),
            },
            Some(c) => out.push(c),
        }
    }
}

/// Unquoted values: an inline comment requires whitespace before `#`
/// (`VAR=VAL # c` → `VAL`, but `VAR=VAL# not a comment` keeps the `#`). With
/// several markers the earliest one wins (`bar\t# a " #"` cuts at the tab).
fn strip_inline_comment(v: &str) -> String {
    let cut = match (v.find(" #"), v.find("\t#")) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => v.len(),
    };
    v[..cut].trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("l8b-envfile-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spec(path: &str) -> EnvFileSpec {
        EnvFileSpec { path: path.to_string(), required: true, format: None }
    }

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    // ── confine_path ──────────────────────────────────────────────────────────

    #[test]
    fn confine_allows_relative_paths_under_base() {
        let base = Path::new("projects/app");
        assert_eq!(confine_path(base, ".env").unwrap(), PathBuf::from("projects/app/.env"));
        assert_eq!(confine_path(base, "./a.env").unwrap(), PathBuf::from("projects/app/a.env"));
        assert_eq!(confine_path(base, "config/api.env").unwrap(), PathBuf::from("projects/app/config/api.env"));
    }

    #[test]
    fn confine_rejects_escapes() {
        let base = Path::new("projects/app");
        assert!(confine_path(base, "../other.env").is_err());
        assert!(confine_path(base, "config/../../escape.env").is_err());
        assert!(confine_path(base, "/etc/passwd").is_err());
        assert!(confine_path(base, "").is_err());
    }

    // ── is_flat_env_file_name ─────────────────────────────────────────────────

    #[test]
    fn flat_names_accept_only_single_safe_components() {
        for ok in [".env", "api.env", ".env.prod", "my_file-1.env", "A.env"] {
            assert!(is_flat_env_file_name(ok), "{ok} should be accepted");
        }
        for bad in ["", ".", "..", "a/b.env", "a\\b.env", "../x", "name with space", "cfg;rm", "a:b"] {
            assert!(!is_flat_env_file_name(bad), "{bad} should be rejected");
        }
    }

    // ── resolve_service_env_files ─────────────────────────────────────────────

    #[test]
    fn later_file_wins_for_duplicate_keys() {
        let dir = temp_dir("later-wins");
        std::fs::write(dir.join("a.env"), "FOO=first\nONLY_A=1\n").unwrap();
        std::fs::write(dir.join("b.env"), "FOO=second\n").unwrap();

        let got = resolve_service_env_files(&dir, &[spec("a.env"), spec("b.env")], &HashMap::new(), false).unwrap();
        assert_eq!(got, vec!["FOO=second".to_string(), "ONLY_A=1".to_string()]);
    }

    #[test]
    fn missing_required_errors_only_when_strict() {
        let dir = temp_dir("missing");
        std::fs::write(dir.join("a.env"), "FOO=1\n").unwrap();

        let specs = [spec("a.env"), spec("nope.env")];
        let lenient = resolve_service_env_files(&dir, &specs, &HashMap::new(), false).unwrap();
        assert_eq!(lenient, vec!["FOO=1".to_string()]);

        let err = resolve_service_env_files(&dir, &specs, &HashMap::new(), true).unwrap_err();
        assert!(err.to_string().contains("nope.env"), "err: {err}");
    }

    #[test]
    fn optional_missing_is_skipped_even_when_strict() {
        let dir = temp_dir("optional");
        std::fs::write(dir.join("a.env"), "FOO=1\n").unwrap();
        let optional = EnvFileSpec { path: "nope.env".into(), required: false, format: None };

        let got = resolve_service_env_files(&dir, &[spec("a.env"), optional], &HashMap::new(), true).unwrap();
        assert_eq!(got, vec!["FOO=1".to_string()]);
    }

    #[test]
    fn values_interpolate_against_pool() {
        let dir = temp_dir("interp");
        std::fs::write(dir.join("a.env"), "URL=postgres://${L8B_T_USER}:${L8B_T_PASS}@db:5432/app\n").unwrap();

        let external = env(&[("L8B_T_USER", "app"), ("L8B_T_PASS", "secret")]);
        let got = resolve_service_env_files(&dir, &[spec("a.env")], &external, false).unwrap();
        assert_eq!(got, vec!["URL=postgres://app:secret@db:5432/app".to_string()]);
    }

    #[test]
    fn single_quoted_values_stay_literal() {
        let dir = temp_dir("single-quote");
        std::fs::write(dir.join("a.env"), "LIT='$NOT_A_VAR'\nEXP=\"${L8B_T_Q:-fallback}\"\n").unwrap();

        let got = resolve_service_env_files(&dir, &[spec("a.env")], &HashMap::new(), false).unwrap();
        assert_eq!(got, vec!["LIT=$NOT_A_VAR".to_string(), "EXP=fallback".to_string()]);
    }

    #[test]
    fn format_raw_passes_values_as_is() {
        let dir = temp_dir("raw");
        std::fs::write(dir.join("raw.env"), "RAW=${L8B_T_RAW}\nQUOTED=\"a b\"\n").unwrap();
        let raw = EnvFileSpec { path: "raw.env".into(), required: true, format: Some("raw".into()) };

        let got = resolve_service_env_files(&dir, &[raw], &HashMap::new(), false).unwrap();
        assert_eq!(got, vec!["RAW=${L8B_T_RAW}".to_string(), "QUOTED=\"a b\"".to_string()]);
    }

    #[test]
    fn raw_splits_on_equals_only() {
        let dir = temp_dir("raw-colon");
        std::fs::write(dir.join("raw.env"), "A:colon-not-separator\nB=plain\n").unwrap();
        let raw = EnvFileSpec { path: "raw.env".into(), required: true, format: Some("raw".into()) };

        let got = resolve_service_env_files(&dir, &[raw], &HashMap::new(), false).unwrap();
        // `A:…` has no '=' → inherited (absent here) → dropped, like docker kvfile.
        assert_eq!(got, vec!["B=plain".to_string()]);
    }

    #[test]
    fn raw_keeps_leading_hash_values_but_still_skips_comment_lines() {
        let dir = temp_dir("raw-hash");
        std::fs::write(dir.join("raw.env"), "# full-line comment still applies\nTOKEN=#abc123\nHASHED=##tag\n")
            .unwrap();
        let raw = EnvFileSpec { path: "raw.env".into(), required: true, format: Some("raw".into()) };

        let got = resolve_service_env_files(&dir, &[raw], &HashMap::new(), false).unwrap();
        assert_eq!(
            got,
            vec!["TOKEN=#abc123".to_string(), "HASHED=##tag".to_string()],
            "raw values keep leading # — only full-line comments are comments"
        );
    }

    #[test]
    fn unknown_format_is_rejected_strict_and_skipped_lenient() {
        let dir = temp_dir("bad-format");
        std::fs::write(dir.join("weird.env"), "A=1\n").unwrap();
        let weird = EnvFileSpec { path: "weird.env".into(), required: true, format: Some("Raw".into()) };

        let err = resolve_service_env_files(&dir, std::slice::from_ref(&weird), &HashMap::new(), true).unwrap_err();
        assert!(err.to_string().contains("unsupported format 'Raw'"), "err: {err}");

        let lenient = resolve_service_env_files(&dir, std::slice::from_ref(&weird), &HashMap::new(), false).unwrap();
        assert!(lenient.is_empty());
    }

    #[test]
    fn multiline_quoted_values_span_lines() {
        let dir = temp_dir("multiline");
        std::fs::write(dir.join("a.env"), "PEM=\"-----BEGIN-----\nline one\nline two-----\"\nAFTER=ok\n").unwrap();

        let got = resolve_service_env_files(&dir, &[spec("a.env")], &HashMap::new(), false).unwrap();
        assert_eq!(got, vec!["PEM=-----BEGIN-----\nline one\nline two-----".to_string(), "AFTER=ok".to_string()]);
    }

    #[test]
    fn comment_starting_value_leaves_it_empty_and_earliest_marker_wins() {
        let dir = temp_dir("comments");
        std::fs::write(
            dir.join("a.env"),
            "EMPTY= # trailing comment\nTAB=bar\t# early comment \" #\"\nKEEP=bar# not a comment\n",
        )
        .unwrap();

        let got = resolve_service_env_files(&dir, &[spec("a.env")], &HashMap::new(), false).unwrap();
        assert_eq!(got, vec!["EMPTY=".to_string(), "TAB=bar".to_string(), "KEEP=bar# not a comment".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_rejected_or_skipped() {
        use std::os::unix::fs::symlink;
        let dir = temp_dir("symlink");
        let outside = temp_dir("symlink-target");
        std::fs::write(outside.join("secret"), "TOP=secret\n").unwrap();
        symlink(outside.join("secret"), dir.join("link.env")).unwrap();

        let err = resolve_service_env_files(&dir, &[spec("link.env")], &HashMap::new(), true).unwrap_err();
        assert!(err.to_string().contains("outside the project directory"), "err: {err}");

        // Lenient parse skips it instead of reading the target.
        let lenient = resolve_service_env_files(&dir, &[spec("link.env")], &HashMap::new(), false).unwrap();
        assert!(lenient.is_empty());
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn file_keys_resolve_intra_file_and_across_files() {
        let dir = temp_dir("file-refs");
        std::fs::write(dir.join("a.env"), "BASE=foo\nEXT=${BASE}/bar\n").unwrap();
        std::fs::write(dir.join("b.env"), "FULL=${EXT}!\n").unwrap();

        let specs = [spec("a.env"), spec("b.env")];
        let got = resolve_service_env_files(&dir, &specs, &HashMap::new(), false).unwrap();
        assert_eq!(got, vec!["BASE=foo".to_string(), "EXT=foo/bar".to_string(), "FULL=foo/bar!".to_string()]);
    }

    #[test]
    fn external_pool_wins_over_file_redefinitions() {
        let dir = temp_dir("ext-wins");
        // The file redefines L8B_T_DUP and later references it.
        std::fs::write(dir.join("a.env"), "L8B_T_DUP=from-file\nUSE=${L8B_T_DUP}\n").unwrap();

        let external = env(&[("L8B_T_DUP", "from-runtime")]);
        let got = resolve_service_env_files(&dir, &[spec("a.env")], &external, false).unwrap();
        // Output keeps the file's own value; refs resolve from the external pool.
        assert_eq!(got, vec!["L8B_T_DUP=from-file".to_string(), "USE=from-runtime".to_string()]);
    }

    #[test]
    fn bare_keys_inherit_from_external_or_are_skipped() {
        let dir = temp_dir("inherited");
        std::fs::write(dir.join("a.env"), "L8B_T_SET\nL8B_T_UNSET\nGIVEN=1\n").unwrap();

        let external = env(&[("L8B_T_SET", "inherited-value")]);
        let got = resolve_service_env_files(&dir, &[spec("a.env")], &external, false).unwrap();
        assert_eq!(got, vec!["L8B_T_SET=inherited-value".to_string(), "GIVEN=1".to_string()]);
    }

    #[test]
    fn colon_separator_is_accepted() {
        let dir = temp_dir("colon");
        std::fs::write(dir.join("a.env"), "A: one\nB:two\nURL=http://x\n").unwrap();

        let got = resolve_service_env_files(&dir, &[spec("a.env")], &HashMap::new(), false).unwrap();
        assert_eq!(got, vec!["A=one".to_string(), "B=two".to_string(), "URL=http://x".to_string()]);
    }

    #[test]
    fn escaped_file_error_is_named() {
        let dir = temp_dir("escape-file");
        let err = resolve_service_env_files(&dir, &[spec("../outside.env")], &HashMap::new(), false).unwrap_err();
        assert!(err.to_string().contains("../outside.env"), "err: {err}");
        assert!(err.to_string().contains("project directory"), "err: {err}");
    }

    // ── parse_env_file_content (spec format rules) ────────────────────────────

    #[test]
    fn parse_handles_comments_blanks_and_inline_comments() {
        let got = parse_env_file_content(
            "# leading comment\n\nA=1 # trailing comment\nB=2# not a comment\nC=\"3\" # after quote\n",
            false,
        );
        assert_eq!(
            got,
            vec![
                ("A".to_string(), EnvValue::Interpolated("1".to_string())),
                ("B".to_string(), EnvValue::Interpolated("2# not a comment".to_string())),
                ("C".to_string(), EnvValue::Interpolated("3".to_string())),
            ]
        );
    }

    #[test]
    fn parse_handles_quotes_escapes_and_export() {
        let got = parse_env_file_content(
            "export D=\"a\\tb\\n\\\\\\\"x\"\nE='Let\\'s go'\nF = spaced\nG\nH=\nexport\tI=tabs\nexported=kept\n",
            false,
        );
        assert_eq!(got.len(), 7);
        assert_eq!(got[0], ("D".to_string(), EnvValue::Interpolated("a\tb\n\\\"x".to_string())));
        assert_eq!(got[1], ("E".to_string(), EnvValue::Literal("Let's go".to_string())));
        assert_eq!(got[2], ("F".to_string(), EnvValue::Interpolated("spaced".to_string())));
        // Bare VAR is inherited; VAR= is an explicit empty string.
        assert_eq!(got[3], ("G".to_string(), EnvValue::Inherited));
        assert_eq!(got[4], ("H".to_string(), EnvValue::Interpolated(String::new())));
        // `export` accepts any whitespace after it, and a key named `exported` is untouched.
        assert_eq!(got[5], ("I".to_string(), EnvValue::Interpolated("tabs".to_string())));
        assert_eq!(got[6], ("exported".to_string(), EnvValue::Interpolated("kept".to_string())));
    }

    #[test]
    fn parse_duplicate_keys_keep_both_for_dedup_layer() {
        let got = parse_env_file_content("A=1\nA=2\n", false);
        assert_eq!(
            got,
            vec![
                ("A".to_string(), EnvValue::Interpolated("1".to_string())),
                ("A".to_string(), EnvValue::Interpolated("2".to_string())),
            ]
        );
    }

    #[test]
    fn parse_raw_keeps_values_verbatim() {
        let got = parse_env_file_content("A=\"quoted value\"\nB=$notexpanded\nC=1 # not stripped\n", true);
        assert_eq!(
            got,
            vec![
                ("A".to_string(), EnvValue::Literal("\"quoted value\"".to_string())),
                ("B".to_string(), EnvValue::Literal("$notexpanded".to_string())),
                ("C".to_string(), EnvValue::Literal("1 # not stripped".to_string())),
            ]
        );
    }
}
