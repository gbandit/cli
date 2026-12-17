use std::fs;
use std::io::IsTerminal;

use anyhow::{Result, bail};
use reqwest::multipart::{Form, Part};

use crate::config::ProjectConfig;
use crate::deploy_archive::build_project_archive;
use crate::git;
use crate::http::{ApiError, problem_types};
use crate::platform_client::{DeployPipeline, PlatformClient};
use crate::printer::Printer;
use crate::scaffold::title_from_slug;
use crate::timing;

/// Everything the deploy command chose at the CLI layer, built once and
/// threaded through the workflow as a unit.
pub(crate) struct DeployArgs {
    pub(crate) message: Option<String>,
    pub(crate) create: bool,
    pub(crate) confirm_database_removal: bool,
    pub(crate) detach: bool,
    pub(crate) json: bool,
}

/// The expensive one-time work of a deploy, computed before the first upload
/// attempt. The confirmation retry re-uploads this as-is — the config cannot
/// change between the two attempts.
struct PreparedDeploy {
    client: PlatformClient,
    archive_bytes: Vec<u8>,
    commit_sha: Option<String>,
    deploy_message: Option<String>,
}

/// How an attempt that did not fail ended.
enum Attempt {
    Succeeded,
    Detached,
}

pub(crate) struct DeployWorkflow<'a> {
    printer: &'a Printer,
}

impl<'a> DeployWorkflow<'a> {
    pub(crate) fn new(printer: &'a Printer) -> Self {
        Self { printer }
    }

    pub(crate) async fn deploy(&self, config: &ProjectConfig, args: &DeployArgs) -> Result<()> {
        let result = self.deploy_inner(config, args).await;
        if args.json
            && let Err(err) = &result
        {
            println!("{}", json_error_payload(err));
        }
        result
    }

    async fn deploy_inner(&self, config: &ProjectConfig, args: &DeployArgs) -> Result<()> {
        let auth = timing::start("auth");
        self.ensure_credentials(args).await?;
        let client = PlatformClient::from_saved_auth().await?;
        auth.end();
        let mut prepared = self.prepare(client, config, args).await?;

        let mut result = self
            .deploy_attempt(&prepared, config, args, args.confirm_database_removal)
            .await;

        // Reactive Google sign-in: guests may only deploy frontends (403
        // google-account-required). Interactively, offer the Google login —
        // the auth server upgrades the guest in place so the project stays
        // owned — mint fresh credentials, and retry the same archive.
        if !args.json
            && std::io::stdin().is_terminal()
            && let Err(err) = &result
            && let Some(api) = err.downcast_ref::<ApiError>()
            && api.is(problem_types::GOOGLE_ACCOUNT_REQUIRED)
        {
            self.printer.progress(api.message());
            if confirm_google_login()? {
                crate::auth_session::login(self.printer).await?;
                prepared.client = PlatformClient::from_saved_auth().await?;
                result = self
                    .deploy_attempt(&prepared, config, args, args.confirm_database_removal)
                    .await;
            }
        }

        // Reactive confirmation: the platform rejects a deploy that drops the
        // `database` field (409 database-removal-requires-confirmation). In an
        // interactive session, confirm and retry instead of making the user
        // rediscover the --confirm-database-removal flag. The retry re-uploads
        // the already-built archive.
        if !args.confirm_database_removal
            && !args.json
            && std::io::stdin().is_terminal()
            && let Err(err) = &result
            && let Some(api) = err.downcast_ref::<ApiError>()
            && api.is(problem_types::DATABASE_REMOVAL_REQUIRES_CONFIRMATION)
        {
            self.printer.progress(api.message());
            confirm_database_removal_prompt(&config.project)?;
            result = self.deploy_attempt(&prepared, config, args, true).await;
        }

        if matches!(result, Ok(Attempt::Succeeded)) {
            let project = prepared
                .client
                .get_project(&config.project)
                .await
                .ok()
                .flatten();
            if let Some(project) = &project {
                self.printer
                    .progress(format!("Live at {}", project.dev_url));
            }

            // A guest's game is live but belongs to nobody who can log in to
            // the platform, and is deleted a week after it was created. The
            // claim link is how it gets into a Google account.
            let redirect = format!(
                "{}/projects/{}",
                crate::config::platform_web_origin(),
                config.project
            );
            let deletes_on = project
                .and_then(|project| project.deletes_at)
                .map(|at| crate::printer::readable_time(&at));
            match (crate::auth_session::claim_link(&redirect).await, deletes_on) {
                (Some(url), Some(on)) => self.printer.progress(format!(
                    "This game is deleted on {on} unless you open this link and log in with Google: {url}"
                )),
                (Some(url), None) => self.printer.progress(format!(
                    "To keep this game, open this link and log in with Google: {url}"
                )),
                (None, Some(on)) => self.printer.progress(format!(
                    "This game is deleted on {on} unless you run `gbandit login` and log in with Google."
                )),
                (None, None) => {}
            }
        }

        result.map(|_| ())
    }

    /// First-run guest intake: with no credentials at all, offer to create a
    /// guest interactively. Non-interactive runs never create accounts — one
    /// new owner per CI run is exactly the row growth we don't want.
    async fn ensure_credentials(&self, args: &DeployArgs) -> Result<()> {
        if crate::auth_session::has_credentials() {
            return Ok(());
        }
        if args.json || !std::io::stdin().is_terminal() {
            bail!(
                "You are not logged in. Run `gbandit login --guest` to deploy a frontend-only game as a guest, or `gbandit login` to log in with Google."
            );
        }
        if !crate::printer::confirm_yes("No account found. Continue as guest? [Y/n] ")? {
            bail!(
                "aborted: run `gbandit login` to log in with Google, or `gbandit login --guest` for a guest account"
            );
        }
        crate::auth_session::login_guest(self.printer).await
    }

    /// One-time work: project existence/title sync, archive build and the
    /// commit label. Never repeated by the confirmation retry.
    async fn prepare(
        &self,
        client: PlatformClient,
        config: &ProjectConfig,
        args: &DeployArgs,
    ) -> Result<PreparedDeploy> {
        // Ensure the platform project exists (and its title matches
        // gbandit.jsonc) before the archive is built, so answering "n" to
        // the create prompt costs nothing.
        let ensure_project = timing::start("ensure_project");
        self.ensure_project(&client, config, args.create, args.json)
            .await?;
        ensure_project.end();

        let archive_phase = timing::start("archive");
        let archive = build_project_archive()?;
        let archive_bytes = fs::read(archive.path())?;
        archive_phase.end();

        Ok(PreparedDeploy {
            client,
            archive_bytes,
            commit_sha: clean_head_sha()?,
            deploy_message: args.message.clone(),
        })
    }

    async fn deploy_attempt(
        &self,
        prepared: &PreparedDeploy,
        config: &ProjectConfig,
        args: &DeployArgs,
        confirm_database_removal: bool,
    ) -> Result<Attempt> {
        let upload = self
            .upload(prepared, config, confirm_database_removal)
            .await?;

        if args.json {
            println!("{}", serde_json::to_string(&upload)?);
        } else if args.detach {
            self.printer.progress(format!(
                "Started deployment for project {} (#{}).",
                config.project, upload.pipeline_run_id
            ));
        }

        if args.detach {
            return Ok(Attempt::Detached);
        }

        self.printer
            .progress(format!("Deploying project {}...", config.project));
        let watch = timing::start("watch");
        prepared
            .client
            .watch_pipeline(self.printer, upload.pipeline_run_id, "Deploy")
            .await?;
        watch.end();
        Ok(Attempt::Succeeded)
    }

    async fn upload(
        &self,
        prepared: &PreparedDeploy,
        config: &ProjectConfig,
        confirm_database_removal: bool,
    ) -> Result<DeployPipeline> {
        // Fresh per attempt: the platform dedupes on submission_id, so the
        // confirmed retry must not reuse the rejected attempt's id.
        let submission_id = uuid::Uuid::new_v4().to_string();
        let upload_phase = timing::start("upload");
        let make_form = || {
            let mut form = Form::new().text("submission_id", submission_id.clone());
            if let Some(sha) = prepared.commit_sha.as_deref() {
                form = form.text("commit_sha", sha.to_string());
            }
            if let Some(msg) = prepared.deploy_message.as_deref() {
                form = form.text("deploy_message", msg.to_string());
            }
            if confirm_database_removal {
                form = form.text("confirm_database_removal", "true");
            }
            Ok(form.part(
                "bundle",
                Part::bytes(prepared.archive_bytes.clone())
                    .file_name("project.tar.zst".to_string())
                    .mime_str("application/zstd")?,
            ))
        };
        let upload = prepared
            .client
            .start_deploy(&config.project, make_form)
            .await?;
        upload_phase.end();
        Ok(upload)
    }

    /// Create-on-deploy (with confirmation) plus title sync: gbandit.jsonc is
    /// the source of truth for the title whenever it carries one.
    async fn ensure_project(
        &self,
        client: &PlatformClient,
        config: &ProjectConfig,
        create: bool,
        json: bool,
    ) -> Result<()> {
        let slug = &config.project;
        match client.get_project(slug).await? {
            Some(existing) => {
                if let Some(title) = config.title.as_deref().map(str::trim) {
                    if title != existing.title {
                        client.update_project_title(slug, title).await?;
                        self.printer
                            .progress(format!("Updated project title to \"{title}\"."));
                    }
                }
            }
            None => {
                if !create && !confirm_create(slug, json)? {
                    bail!("aborted: project '{slug}' was not created");
                }
                let title = config
                    .title
                    .as_deref()
                    .map(str::trim)
                    .map(str::to_string)
                    .unwrap_or_else(|| title_from_slug(slug));
                self.printer.progress(format!(
                    "Creating project '{slug}' (title: \"{title}\") on the platform..."
                ));
                let created = client.create_project(slug, &title).await?;
                self.printer
                    .progress(format!("Project '{}' created.", created.slug));
            }
        }
        Ok(())
    }
}

fn confirm_google_login() -> Result<bool> {
    crate::printer::confirm_yes(
        "Log in with Google now? Your projects move to that account. [Y/n] ",
    )
}

/// Typo guard: a misspelled `project` in gbandit.jsonc must not silently
/// become a fresh project. `--create` is the non-interactive opt-in.
fn confirm_create(slug: &str, json: bool) -> Result<bool> {
    if json || !std::io::stdin().is_terminal() {
        bail!(
            "project '{slug}' does not exist on the platform (or you are not a member of it). \
             If gbandit.jsonc's \"project\" was edited, change it back; pass --create to \
             create '{slug}' on deploy"
        );
    }
    crate::printer::confirm_yes(&format!(
        "Project '{slug}' does not exist on the platform (or you are not a member of it). \
         If gbandit.jsonc's \"project\" was edited, answer no and change it back. Create it? [Y/n] "
    ))
}

/// Type-the-slug friction, mirroring `project delete`: removing a database
/// is destructive and must not happen off a reflexive "y".
pub(crate) fn confirm_database_removal_prompt(project: &str) -> Result<()> {
    crate::printer::confirm_typed(
        &format!("Type the slug ({project}) to confirm removing the database: "),
        project,
        "aborted: typed value did not match the slug",
    )
}

/// `--json` failure line for stdout: `{"status": "error", "error": <problem>}`,
/// matching the success line's `status`. The problem is the platform's when it
/// refused, with `detail` always set. A failure on this side is a problem of
/// the same shape, `about:blank` with no `status` because no response was
/// involved, retryable only when the platform could not be reached at all.
pub(crate) fn json_error_payload(err: &anyhow::Error) -> String {
    let error = match err.downcast_ref::<ApiError>() {
        Some(api) => {
            let mut problem = serde_json::to_value(api).expect("problem serializes to JSON");
            problem["detail"] = serde_json::Value::String(api.message().to_string());
            problem
        }
        None => {
            let platform_unreachable = err.chain().any(|cause| {
                cause
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(|error| error.is_connect() || error.is_timeout())
            });
            serde_json::json!({
                "type": "about:blank",
                "title": "gbandit CLI error",
                "detail": format!("{err:#}"),
                "retryable": platform_unreachable,
            })
        }
    };
    serde_json::json!({ "status": "error", "error": error }).to_string()
}

/// HEAD's sha when the working tree is clean, so the deploy is labelled with
/// the commit it uploads. A dirty tree, or no repository, uploads something
/// that is no commit at all, and the deploy goes without a sha.
fn clean_head_sha() -> Result<Option<String>> {
    if !git::in_repo()? || !git::is_clean().unwrap_or(false) {
        return Ok(None);
    }
    git::head_sha()
}
