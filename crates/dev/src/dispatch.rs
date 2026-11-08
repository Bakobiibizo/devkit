use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use camino::Utf8PathBuf;
use clap::Parser;

use crate::cli::{CiCommand, Cli, Command, LanguageCommand, Verb};
use crate::config::DevConfig;
use crate::envfile;
use crate::tasks::TaskIndex;
use crate::{commands, config};

fn config_root_dir(config_path: &Utf8PathBuf) -> PathBuf {
    let p = Path::new(config_path.as_str());
    let parent = p.parent().unwrap_or(Path::new("."));

    if parent.file_name() == Some(std::ffi::OsStr::new(".dev")) {
        return parent.parent().unwrap_or(parent).to_path_buf();
    }

    if parent.file_name() == Some(std::ffi::OsStr::new("dev"))
        && let Some(tools) = parent.parent()
        && tools.file_name() == Some(std::ffi::OsStr::new("tools"))
    {
        return tools.parent().unwrap_or(tools).to_path_buf();
    }

    parent.to_path_buf()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConfigPathSource {
    Explicit,
    Operator,
    Discovered,
    HomeDefault,
}

impl ConfigPathSource {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            ConfigPathSource::Explicit => "explicit",
            ConfigPathSource::Operator => "operator",
            ConfigPathSource::Discovered => "discovered",
            ConfigPathSource::HomeDefault => "home-default",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedConfigPath {
    pub(crate) path: Utf8PathBuf,
    pub(crate) source: ConfigPathSource,
    /// The project root, when it is not the config's own folder (an operator config lives
    /// outside the repository it configures).
    pub(crate) root: Option<PathBuf>,
}

/// The operator's per-repository folders live under `~/.agentctl/repos/<owner>/<repo>/`,
/// shared with `agentctl` (which keeps the PR review scope there). `AGENTCTL_HOME` replaces
/// the home directory, as it does for `agentctl`.
const OPERATOR_REPOSITORIES: [&str; 2] = [".agentctl", "repos"];
const OPERATOR_CONFIG_FILE: &str = "dev.toml";

/// The git repository around `cwd`: its root and its `origin` as `owner/repo`.
fn git_repository(cwd: &Path) -> Option<(PathBuf, String)> {
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let root = PathBuf::from(git(&["rev-parse", "--show-toplevel"])?);
    let origin = git(&["remote", "get-url", "origin"])?;
    Some((root, repository_from_origin(&origin)?))
}

/// `owner/repo` from a git remote URL (`https://host/owner/repo(.git)` or `git@host:owner/repo(.git)`).
fn repository_from_origin(origin: &str) -> Option<String> {
    let path = match origin.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => origin.rsplit_once(':')?.1,
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    (!owner.is_empty() && !name.is_empty() && parts.next().is_none())
        .then(|| format!("{owner}/{name}"))
}

fn operator_home() -> Option<PathBuf> {
    std::env::var_os("AGENTCTL_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
}

fn normalize_external(cli: Cli) -> Result<Cli> {
    let Command::External(extra) = &cli.command else {
        return Ok(cli);
    };

    if extra.is_empty() {
        return Ok(cli);
    }

    let mut argv: Vec<String> = Vec::new();
    argv.push("dev".to_owned());

    if let Some(chdir) = &cli.chdir {
        argv.push("--chdir".to_owned());
        argv.push(chdir.to_string_lossy().to_string());
    }

    if let Some(file) = &cli.file {
        argv.push("--file".to_owned());
        argv.push(file.to_string_lossy().to_string());
    }

    if let Some(language) = &cli.language {
        argv.push("--language".to_owned());
        argv.push(language.clone());
    }

    if cli.dry_run {
        argv.push("--dry-run".to_owned());
    }

    if cli.no_color {
        argv.push("--no-color".to_owned());
    }

    for _ in 0..cli.verbose {
        argv.push("--verbose".to_owned());
    }

    argv.push("--project".to_owned());
    argv.push(extra[0].clone());

    argv.extend(extra[1..].iter().cloned());

    Cli::try_parse_from(argv).map_err(|err| anyhow!(err.to_string()))
}

pub fn run(cli: Cli) -> Result<()> {
    let cli = normalize_external(cli)?;
    let ctx = CliContext::from(&cli);
    ctx.apply_chdir()?;

    let _ = ctx.no_color;
    let _ = ctx.verbose;

    match cli.command {
        Command::Config { command } => commands::config::handle(&ctx, command),
        Command::Language {
            command: LanguageCommand::Set { name },
        } => commands::language::handle_set(&ctx, name),
        Command::Setup {
            command,
            skip_installed,
            no_deps,
        } => commands::setup::handle(&ctx, command, skip_installed, no_deps),
        Command::Review {
            output,
            include_working,
            main,
        } => commands::review::handle(&ctx, output, include_working, main),
        Command::Walk {
            directory,
            output,
            stdout,
            format: _format,
            max_depth,
            no_content,
            extensions,
            include_hidden,
        } => commands::walk::handle(
            &ctx,
            commands::walk::WalkRequest {
                directory,
                output,
                stdout,
                max_depth,
                no_content,
                extensions,
                include_hidden,
            },
        ),
        other => {
            let state = AppState::new(ctx)?;
            handle_with_state(&state, other)
        }
    }
}

fn handle_with_state(state: &AppState, command: Command) -> Result<()> {
    match command {
        Command::List => commands::task::handle_list(state),
        Command::Run { task } => commands::task::handle_run(state, &task),
        Command::Start(args) => commands::task::handle_start(state, args),
        Command::Fmt => commands::task::handle_verb(state, Verb::Fmt),
        Command::Lint => commands::task::handle_verb(state, Verb::Lint),
        Command::TypeCheck => commands::task::handle_verb(state, Verb::TypeCheck),
        Command::Test => commands::task::handle_verb(state, Verb::Test),
        Command::Fix => commands::task::handle_verb(state, Verb::Fix),
        Command::Check => commands::task::handle_verb(state, Verb::Check),
        Command::Ci { command: None } => commands::task::handle_verb(state, Verb::Ci),
        Command::Ci {
            command: Some(CiCommand::Install(args)),
        } => commands::ci::handle_install(state, args),
        Command::All { verb } => commands::task::handle_all(state, verb),
        Command::Install(args) => commands::task::handle_install(state, args),
        Command::Language { command } => commands::language::handle(state, command),
        Command::Git { command } => commands::git::handle(state, command),
        Command::Version { command } => commands::version::handle(state, command),
        Command::Update(args) => commands::update::handle(&state.ctx, args),
        Command::Env(args) => commands::env::handle(state, args),
        Command::Config { .. } => unreachable!("config commands handled earlier"),
        Command::Setup { .. } => unreachable!("setup commands handled earlier"),
        Command::Review { .. } => unreachable!("review commands handled earlier"),
        Command::Walk { .. } => unreachable!("walk commands handled earlier"),
        Command::External(extra) => {
            bail!("unknown command: {}", extra.join(" "))
        }
    }
}
#[derive(Clone, Debug)]
pub(crate) struct CliContext {
    pub(crate) chdir: Option<PathBuf>,
    pub(crate) file: Option<PathBuf>,
    pub(crate) project: Option<String>,
    pub(crate) language: Option<String>,
    pub(crate) dry_run: bool,
    pub(crate) verbose: u8,
    pub(crate) no_color: bool,
}

impl CliContext {
    pub(crate) fn apply_chdir(&self) -> Result<()> {
        if let Some(path) = &self.chdir {
            std::env::set_current_dir(path)
                .with_context(|| format!("changing directory to {}", path.display()))?;
        }
        Ok(())
    }

    pub(crate) fn resolve_config_path(&self) -> Result<ResolvedConfigPath> {
        if let Some(path) = &self.file {
            let path = Utf8PathBuf::from_path_buf(path.clone())
                .map_err(|_| anyhow!("config path must be valid UTF-8"))?;
            return Ok(ResolvedConfigPath {
                path,
                source: ConfigPathSource::Explicit,
                root: None,
            });
        }

        resolve_discovered_config()
    }

    pub(crate) fn effective_language(
        &self,
        config: &DevConfig,
        project_language: Option<&str>,
        override_lang: Option<String>,
    ) -> Option<String> {
        override_lang
            .or_else(|| self.language.clone())
            .or_else(|| project_language.map(|s| s.to_owned()))
            .or_else(|| config.default_language.clone())
    }
}

/// Return the platform suffix for config file selection.
fn platform_config_suffix() -> &'static str {
    match std::env::consts::OS {
        "linux" => "linux",
        "windows" => "windows",
        "macos" => "macos",
        _ => "linux",
    }
}

/// The config used when none is named with `--file`, in order: the operator's per-repository
/// config, the nearest `.dev/` (or `tools/dev/`) config, then `~/.dev/`.
pub(crate) fn resolve_discovered_config() -> Result<ResolvedConfigPath> {
    let cwd = std::env::current_dir().context("reading the current directory")?;
    resolve_config_in(&cwd, operator_home(), dirs::home_dir())
}

/// [`resolve_discovered_config`] from `cwd`, with the operator's home (holding `.agentctl/`)
/// and the user's home (holding `.dev/`) given.
fn resolve_config_in(
    cwd: &Path,
    operator_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Result<ResolvedConfigPath> {
    let discovered = discover_config(cwd);

    // A per-repository config kept by the operator, outside the repository. It is more
    // specific than a workspace or home config above the repository, so it wins over
    // those; a config inside the repository as well is ambiguous and an error.
    if let Some((root, repository)) = git_repository(cwd)
        && let Some(operator_home) = operator_home
    {
        let operator = OPERATOR_REPOSITORIES
            .iter()
            .fold(operator_home, |path, part| path.join(part))
            .join(&repository)
            .join(OPERATOR_CONFIG_FILE);
        if operator.exists() {
            let path = Utf8PathBuf::from_path_buf(operator)
                .map_err(|_| anyhow!("config path must be valid UTF-8"))?;
            if let Some(inside) = discovered
                .as_ref()
                .filter(|found| found.as_std_path().starts_with(&root))
            {
                bail!(
                    "{repository} has two dev configs: {path} (operator) and {inside} (in the repository); remove one"
                );
            }
            return Ok(ResolvedConfigPath {
                path,
                source: ConfigPathSource::Operator,
                root: Some(root),
            });
        }
    }

    if let Some(path) = discovered {
        return Ok(ResolvedConfigPath {
            path,
            source: ConfigPathSource::Discovered,
            root: None,
        });
    }

    let home = home.ok_or_else(|| anyhow!("unable to determine home directory"))?;
    let dev_dir = Utf8PathBuf::from_path_buf(home.join(".dev"))
        .map_err(|_| anyhow!("config path must be valid UTF-8"))?;

    let platform_path = dev_dir.join(format!("config.{}.toml", platform_config_suffix()));
    if platform_path.exists() {
        return Ok(ResolvedConfigPath {
            path: platform_path,
            source: ConfigPathSource::HomeDefault,
            root: None,
        });
    }

    let path = dev_dir.join("config.toml");
    Ok(ResolvedConfigPath {
        path,
        source: ConfigPathSource::HomeDefault,
        root: None,
    })
}

/// The nearest `.dev/` (or legacy `tools/dev/`) config at or above `cwd`.
fn discover_config(cwd: &Path) -> Option<Utf8PathBuf> {
    if let Ok(mut dir) = Utf8PathBuf::from_path_buf(cwd.to_path_buf()) {
        loop {
            let platform_suffix = platform_config_suffix();

            // .dev/ path — platform-specific first, then generic
            let platform_preferred = dir
                .join(".dev")
                .join(format!("config.{}.toml", platform_suffix));
            if platform_preferred.exists() {
                return Some(platform_preferred);
            }

            let preferred = dir.join(".dev").join("config.toml");
            if preferred.exists() {
                return Some(preferred);
            }

            // Legacy tools/dev/ path — same priority
            let legacy_platform = dir
                .join("tools")
                .join("dev")
                .join(format!("config.{}.toml", platform_suffix));
            if legacy_platform.exists() {
                return Some(legacy_platform);
            }

            let legacy = dir.join("tools").join("dev").join("config.toml");
            if legacy.exists() {
                return Some(legacy);
            }

            let Some(parent) = dir.parent() else {
                break;
            };
            dir = parent.to_path_buf();
        }
    }

    None
}

impl From<&Cli> for CliContext {
    fn from(cli: &Cli) -> Self {
        Self {
            chdir: cli.chdir.clone(),
            file: cli.file.clone(),
            project: cli.project.clone(),
            language: cli.language.clone(),
            dry_run: cli.dry_run,
            verbose: cli.verbose,
            no_color: cli.no_color,
        }
    }
}

pub(crate) struct AppState {
    pub(crate) ctx: CliContext,
    pub(crate) config_path: Utf8PathBuf,
    pub(crate) config_source: ConfigPathSource,
    pub(crate) config: DevConfig,
    pub(crate) project_language: Option<String>,
    pub(crate) tasks: TaskIndex,
}

impl AppState {
    pub(crate) fn new(ctx: CliContext) -> Result<Self> {
        let resolved = ctx.resolve_config_path()?;
        let config_root = resolved
            .root
            .clone()
            .unwrap_or_else(|| config_root_dir(&resolved.path));
        let config_path = resolved.path;
        let config_source = resolved.source;
        let config = if config_source == ConfigPathSource::HomeDefault && !config_path.exists() {
            DevConfig::empty()
        } else {
            config::load_from_path(&config_path)?
        };

        let requested_project = ctx
            .project
            .clone()
            .or_else(|| config.default_project.clone());
        let mut project_language: Option<String> = None;

        if let Some(project) = requested_project.as_deref() {
            let projects = config.projects.as_ref().with_context(|| {
                format!("project `{}` requested but no projects configured", project)
            })?;
            let spec = projects
                .get(project)
                .with_context(|| format!("unknown project `{}`", project))?;

            if let Some(chdir) = &spec.chdir {
                let chdir_path = Path::new(chdir);
                let target = if chdir_path.is_absolute() {
                    chdir_path.to_path_buf()
                } else {
                    config_root.join(chdir_path)
                };

                std::env::set_current_dir(&target).with_context(|| {
                    format!(
                        "changing directory to project `{}` at {}",
                        project,
                        target.display()
                    )
                })?;
            }
            project_language = spec.language.clone();
        }

        let tasks = TaskIndex::from_config(&config)?;
        Ok(Self {
            ctx,
            config_path,
            config_source,
            config,
            project_language,
            tasks,
        })
    }

    pub(crate) fn effective_language(&self, override_lang: Option<String>) -> Option<String> {
        self.ctx.effective_language(
            &self.config,
            self.project_language.as_deref(),
            override_lang,
        )
    }

    pub(crate) fn env_path(&self) -> Result<Utf8PathBuf> {
        let cwd = envfile::current_working_dir()?;
        envfile::locate(&cwd)
    }
}

pub(crate) fn exit_code_display(status: std::process::ExitStatus) -> String {
    status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "terminated".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("running git")
            .status;
        assert!(status.success(), "git {args:?}");
    }

    /// A git repository `owner/repo` inside a workspace with its own `.dev/config.toml`,
    /// and an operator home holding the repository's `dev.toml`.
    fn layout() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let repo = workspace.join("repo");
        std::fs::create_dir_all(workspace.join(".dev")).unwrap();
        std::fs::write(workspace.join(".dev/config.toml"), "").unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/owner/repo.git",
            ],
        );
        let operator_home = temp.path().join("operator");
        let operator = operator_home.join(".agentctl/repos/owner/repo");
        std::fs::create_dir_all(&operator).unwrap();
        std::fs::write(operator.join("dev.toml"), "").unwrap();
        let repo = repo.canonicalize().unwrap();
        (temp, repo, operator_home, operator.join("dev.toml"))
    }

    #[test]
    fn the_operator_config_wins_over_configs_above_the_repository() {
        let (_temp, repo, operator_home, operator) = layout();
        let resolved = resolve_config_in(&repo, Some(operator_home), None).unwrap();
        assert_eq!(resolved.source, ConfigPathSource::Operator);
        assert_eq!(resolved.path.as_std_path(), operator);
        assert_eq!(resolved.root.as_deref(), Some(repo.as_path()));
    }

    #[test]
    fn an_operator_config_and_one_in_the_repository_is_an_error() {
        let (_temp, repo, operator_home, _) = layout();
        std::fs::create_dir_all(repo.join(".dev")).unwrap();
        std::fs::write(repo.join(".dev/config.toml"), "").unwrap();
        let error = resolve_config_in(&repo, Some(operator_home), None).unwrap_err();
        assert!(error.to_string().contains("owner/repo has two dev configs"));
    }

    #[test]
    fn without_an_operator_config_the_nearest_config_is_used() {
        let (_temp, repo, _, _) = layout();
        let empty = tempfile::tempdir().unwrap();
        let resolved = resolve_config_in(&repo, Some(empty.path().to_path_buf()), None).unwrap();
        assert_eq!(resolved.source, ConfigPathSource::Discovered);
        assert!(resolved.path.ends_with("workspace/.dev/config.toml"));
    }

    #[test]
    fn origins_name_one_owner_and_repository() {
        for origin in [
            "https://github.com/owner/repo",
            "https://github.com/owner/repo.git",
            "git@github.com:owner/repo.git",
            "ssh://git@github.com/owner/repo.git",
        ] {
            assert_eq!(
                repository_from_origin(origin).as_deref(),
                Some("owner/repo")
            );
        }
        assert_eq!(repository_from_origin("https://github.com/owner"), None);
        assert_eq!(repository_from_origin("https://host/a/b/c"), None);
    }
}
