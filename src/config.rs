use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// The fields of gbandit.jsonc the CLI itself consumes. The platform owns
/// the config schema and validates it server-side, so unknown fields (and
/// fields the CLI doesn't need, like `frontend`/`backend`/`database`) are
/// deliberately ignored here.
#[derive(Debug, Deserialize)]
pub(crate) struct ProjectConfig {
    pub(crate) project: String,
    /// Display title. When present, deploy keeps the platform title in sync
    /// with this field (and uses it when first creating the project). Absent
    /// = deploy leaves the platform title alone, so a title set in the web
    /// UI stays.
    #[serde(default)]
    pub(crate) title: Option<String>,
}

/// Env vars are dev overrides (set by the gbandit-dev alias); defaults point at prod.
pub(crate) fn auth_origin() -> String {
    std::env::var("GBANDIT_AUTH_ORIGIN").unwrap_or_else(|_| "https://auth.gbandit.com".into())
}

pub(crate) fn docs_origin() -> String {
    std::env::var("GBANDIT_DOCS_ORIGIN").unwrap_or_else(|_| "https://docs.gbandit.com".into())
}

pub(crate) fn platform_api_origin() -> String {
    std::env::var("GBANDIT_PLATFORM_API_ORIGIN")
        .unwrap_or_else(|_| "https://platform.gbandit.com/api".into())
}

/// The platform web UI, derived from the API origin (same host minus `/api`).
pub(crate) fn platform_web_origin() -> String {
    let api = platform_api_origin();
    api.strip_suffix("/api").map(str::to_string).unwrap_or(api)
}

/// The address of a game's Environment, e.g. `dev-chess` → https://dev-chess.gbandit.app.
pub(crate) fn game_origin(environment_slug: &str) -> Result<String> {
    let web = platform_web_origin();
    let Some((scheme, host)) = web.split_once("://") else {
        bail!("the platform origin {web} has no scheme");
    };
    let Some(base_domain) = host.strip_prefix("platform.") else {
        bail!("the platform origin {web} is not platform.<base domain>");
    };
    let game_base_domain = game_base_domain(base_domain)?;
    Ok(format!("{scheme}://{environment_slug}.{game_base_domain}"))
}

/// Games answer on a domain of their own beside the platform's: gbandit.app
/// beside gbandit.com, and `<instance>-app.gbandit` beside a dev instance's
/// `<instance>.gbandit`.
fn game_base_domain(base_domain: &str) -> Result<String> {
    match base_domain.split_once('.') {
        Some((instance, "gbandit")) => Ok(format!("{instance}-app.gbandit")),
        Some((name, _)) => Ok(format!("{name}.app")),
        None => bail!("the platform's domain {base_domain} has no top-level domain"),
    }
}

pub(crate) fn resolve_project(cli_project: Option<String>) -> Result<String> {
    if let Some(project) = cli_project {
        return Ok(project);
    }
    Ok(read_gbandit_jsonc()?.project)
}

/// The project's gbandit.jsonc, with `--project` naming a different project
/// when given. The platform reads the same file from the upload, so a deploy
/// without one cannot work.
pub(crate) fn load_project_config(cli_project: Option<String>) -> Result<ProjectConfig> {
    let mut config = read_gbandit_jsonc()?;
    if let Some(project) = cli_project {
        config.project = project;
    }
    Ok(config)
}

fn read_gbandit_jsonc() -> Result<ProjectConfig> {
    let path = PathBuf::from("gbandit.jsonc");
    if !path.is_file() {
        bail!("no gbandit.jsonc found in the current directory");
    }
    let text = fs::read_to_string(&path).context("failed to read gbandit.jsonc")?;
    parse_config(&text)
}

fn parse_config(text: &str) -> Result<ProjectConfig> {
    let value =
        jsonc_parser::parse_to_serde_value::<Option<serde_json::Value>>(text, &Default::default())
            .map_err(|err| anyhow::anyhow!("failed to parse gbandit.jsonc: {err}"))?
            .context("gbandit.jsonc is empty")?;
    serde_json::from_value(value).context(
        "failed to read gbandit.jsonc; see https://docs.gbandit.com/deploy#gbandit-jsonc \
         (or run: gbandit docs deploy)",
    )
}

#[cfg(test)]
mod tests {
    use super::parse_config;

    #[test]
    fn parses_jsonc_and_ignores_server_owned_fields() {
        let cfg = parse_config(
            r#"{
                // comment
                "project": "my-game",
                "title": "My Game",
                "frontend": { "dockerfile": "frontend/Dockerfile", "context": "frontend" },
                "backend": { "dockerfile": "backend/Dockerfile", "context": "backend", "volume": { "sqlite": true } },
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.project, "my-game");
        assert_eq!(cfg.title.as_deref(), Some("My Game"));
    }

    #[test]
    fn minimal_config_has_no_title() {
        let cfg = parse_config(r#"{ "project": "p" }"#).unwrap();
        assert_eq!(cfg.project, "p");
        assert_eq!(cfg.title, None);
    }
}
