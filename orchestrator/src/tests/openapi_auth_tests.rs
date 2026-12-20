//! The spec declares auth per route group (`openapi::RouteAuth`); this checks
//! that declaration against the route groups actually assembled in `app.rs`.

use serde_json::{Value, json};
use utoipa::OpenApi;

use crate::openapi::{PUBLIC, RouteAuth, SESSION_ONLY, route_auth};

fn group_auth(group: &str) -> RouteAuth {
    match group {
        "auth_public" | "api" => RouteAuth::Public,
        "auth_protected" | "token_routes" | "registry_routes" => RouteAuth::SessionOnly,
        "read_routes"
        | "manage_routes"
        | "admin_routes"
        | "deploy_routes"
        | "github_admin_routes"
        | "backup_routes" => RouteAuth::SessionOrToken,
        other => panic!("classify the `{other}` route group here and in openapi.rs"),
    }
}

/// What the spec must print for each kind of route.
fn declared(auth: RouteAuth) -> Value {
    match auth {
        RouteAuth::Public => json!([]),
        RouteAuth::SessionOnly => json!([{"session_auth": []}]),
        RouteAuth::SessionOrToken => json!([{"session_auth": []}, {"bearer_token": []}]),
    }
}

/// A string literal and what follows it.
fn quoted(s: &str) -> Option<(&str, &str)> {
    let rest = s.trim_start().strip_prefix('"')?;
    rest.find('"').map(|end| (&rest[..end], &rest[end + 1..]))
}

/// A call's name (its last path segment) and what follows its `(…)` body.
fn call(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let end = s.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':')).filter(|end| *end > 0)?;
    let (name, rest) = s.split_at(end);
    let body = rest.strip_prefix('(')?;
    let mut depth = 1;
    let close = body.char_indices().find_map(|(i, c)| match c {
        '(' => {
            depth += 1;
            None
        }
        ')' if depth > 1 => {
            depth -= 1;
            None
        }
        ')' => Some(i),
        _ => None,
    })?;
    Some((name.rsplit(':').next().unwrap(), &body[close + 1..]))
}

/// `(group, METHOD, path)` for every literal route in `app.rs`.
fn app_routes() -> Vec<(&'static str, &'static str, String)> {
    const SRC: &str = include_str!("../app.rs");
    let starts: Vec<usize> = SRC.match_indices(" = Router::new()").map(|(i, _)| i).collect();
    let mut routes = Vec::new();

    for (n, &start) in starts.iter().enumerate() {
        let group = SRC[..start].trim_end().rsplit("let ").next().unwrap();
        let end = starts.get(n + 1).map_or(SRC.len(), |next| SRC[..*next].rfind('\n').unwrap());
        let mut rest = &SRC[start..end];
        while let Some(i) = rest.find(".route(") {
            let after = &rest[i + ".route(".len()..];
            // Generated paths (the upload routes) have no literal to compare against.
            let Some((path, after_path)) = quoted(after) else {
                rest = after;
                continue;
            };
            // The `,` between the path and its method router.
            let Some(mut cursor) = after_path.trim_start().strip_prefix(',') else {
                rest = after_path;
                continue;
            };
            while let Some((name, after_call)) = call(cursor) {
                let method = match name {
                    "get" => "GET",
                    "post" => "POST",
                    "put" => "PUT",
                    "patch" => "PATCH",
                    "delete" => "DELETE",
                    _ => "",
                };
                if !method.is_empty() {
                    routes.push((group, method, path.to_string()));
                }
                cursor = after_call;
                match cursor.trim_start().strip_prefix('.') {
                    Some(next) => cursor = next,
                    None => break,
                }
            }
            rest = cursor;
        }
    }
    routes
}

fn has(routes: &[(&'static str, &'static str, String)], group: &str, method: &str, path: &str) -> bool {
    routes.iter().any(|(g, m, p)| *g == group && *m == method && p == path)
}

#[test]
fn app_routes_are_read_from_every_group() {
    let routes = app_routes();
    for (group, method, path) in [
        ("auth_public", "POST", "/auth/login"),
        ("auth_protected", "POST", "/projects"),
        ("read_routes", "GET", "/projects"),
        ("manage_routes", "PUT", "/projects/{id}/env"),
        ("admin_routes", "GET", "/settings"),
        ("deploy_routes", "POST", "/deploy"),
        ("token_routes", "POST", "/deploy-tokens"),
        ("registry_routes", "POST", "/registries"),
        ("github_admin_routes", "POST", "/github/pat"),
        ("api", "GET", "/health"),
    ] {
        assert!(has(&routes, group, method, path), "missing {group}: {method} {path}");
    }
    // One path serving two methods is two routes.
    assert!(has(&routes, "admin_routes", "PATCH", "/nodes/{id}"));
    assert!(has(&routes, "admin_routes", "DELETE", "/nodes/{id}"));
}

#[test]
fn route_auth_is_per_method() {
    assert_eq!(route_auth("GET", "/projects"), RouteAuth::SessionOrToken);
    assert_eq!(route_auth("POST", "/projects"), RouteAuth::SessionOnly);
    assert_eq!(route_auth("GET", "/health"), RouteAuth::Public);
}

#[test]
fn every_documented_operation_declares_the_auth_its_route_group_enforces() {
    let routes = app_routes();
    let spec = crate::openapi::ApiDoc::openapi();
    let mut checked = 0;

    for (path, item) in &spec.paths.paths {
        for (method, op) in [
            ("GET", &item.get),
            ("POST", &item.post),
            ("PUT", &item.put),
            ("PATCH", &item.patch),
            ("DELETE", &item.delete),
        ] {
            let Some(op) = op else { continue };
            let enforced: Vec<_> = routes
                .iter()
                .filter(|(_, m, p)| *m == method && p == path)
                .map(|(g, ..)| declared(group_auth(g)))
                .collect();
            let is = serde_json::to_value(&op.security).unwrap();
            assert!(!enforced.is_empty(), "{method} {path} is documented but has no route in app.rs");
            assert!(
                enforced.iter().all(|want| *want == is),
                "{method} {path}: the spec declares {is} but its route group enforces {enforced:?}"
            );
            checked += 1;
        }
    }
    assert!(checked > 100, "only {checked} operations checked");
}

#[test]
fn auth_lists_name_only_real_routes() {
    let routes = app_routes();
    for (list, auth) in [(SESSION_ONLY, RouteAuth::SessionOnly), (PUBLIC, RouteAuth::Public)] {
        for entry in list {
            let (method, path) = entry.split_once(' ').unwrap();
            assert!(
                routes.iter().any(|(g, m, p)| *m == method && p == path && group_auth(g) == auth),
                "`{entry}` is listed as {auth:?} but app.rs has no such route"
            );
        }
    }
}
