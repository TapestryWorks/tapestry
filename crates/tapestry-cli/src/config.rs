use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize};
use std::sync::Arc;
use tapestry_core::{
    AgentProfile, FileSkill, GenaiProviderConfig, ReadFileTool, ShellTool, Skill, Tool, ToolFilter,
    WriteFileTool, LOAD_SKILL_TOOL_NAME,
};
use url::Url;

#[derive(Deserialize)]
struct ModelConfig {
    base_url: String,
    api_key: String,
    model: String,
}

/// System prompt used when no agent is selected.
pub(crate) const DEFAULT_SYSTEM_PROMPT: &str = "You are a helpful assistant.";

#[derive(Debug, Deserialize)]
pub(crate) struct AgentConfig {
    pub(crate) system_prompt: String,
    #[serde(default = "default_allow_tools")]
    allow_tools: Vec<String>,
    #[serde(default)]
    skills: Vec<PathBuf>,
}

fn default_allow_tools() -> Vec<String> {
    [
        "read_file",
        "write_file",
        "edit_file",
        "shell",
        LOAD_SKILL_TOOL_NAME,
    ]
    .map(str::to_owned)
    .to_vec()
}

impl AgentConfig {
    /// Full builtin tool set for the engine's shared pool. Visibility per
    /// agent is governed by `AgentProfile::tools`, not by which of these are
    /// constructed; the set is always complete.
    pub(crate) fn builtin_tools(cwd: &Path) -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(ReadFileTool::new(cwd)),
            Arc::new(WriteFileTool::new(cwd)),
            Arc::new(ShellTool::new(cwd)),
        ]
    }

    /// Maps this agent to an [`AgentProfile`]: `system_prompt` becomes the
    /// profile's prompt, and `allow_tools` becomes its tool allow list (an
    /// empty list denies every tool). `load_skill` is a framework tool and is never filtered by this
    /// subset; any configured skill directory is always reachable through it.
    pub(crate) fn profile(&self) -> AgentProfile {
        AgentProfile {
            kind: None,
            system_prompt: Some(self.system_prompt.clone()),
            tool_filters: if self.allow_tools.is_empty() {
                ToolFilter {
                    allow: Vec::new(),
                    deny: vec!["*".to_owned()],
                }
            } else {
                ToolFilter {
                    allow: self.allow_tools.clone(),
                    deny: Vec::new(),
                }
            },
            ..Default::default()
        }
    }

    /// Loads the configured skills as raw instances for registration into an
    /// `AgentEngineBuilder`'s shared pool. `load_skill` is no longer gated by
    /// `allow_tools`; any configured skill directory is always loaded.
    pub(crate) fn skills(&self) -> Result<Vec<Arc<dyn Skill>>> {
        self.skills
            .iter()
            .map(|directory| {
                FileSkill::read(directory)
                    .map(|skill| Arc::new(skill) as Arc<dyn Skill>)
                    .with_context(|| format!("load skill from {}", directory.display()))
            })
            .collect()
    }
}

pub(crate) fn load(
    cwd: &Path,
    home: Option<&Path>,
    agent_name: Option<&str>,
) -> Result<(GenaiProviderConfig, AgentConfig)> {
    load_from(&ConfigSource::Legacy { cwd, home }, agent_name)
}

pub(crate) fn load_sandbox(
    config_dir: &Path,
    workspace: &Path,
    output: Option<&Path>,
    agent_name: Option<&str>,
) -> Result<(GenaiProviderConfig, AgentConfig)> {
    ensure!(
        config_dir.is_absolute(),
        "--sandbox-config-dir must be absolute"
    );
    let config_dir = config_dir
        .canonicalize()
        .context("resolve sandbox config directory")?;
    ensure!(
        config_dir.is_dir(),
        "--sandbox-config-dir must be a directory"
    );
    for mount in std::iter::once(workspace).chain(output) {
        let mount = mount
            .canonicalize()
            .context("resolve sandbox task directory")?;
        ensure!(
            !config_dir.starts_with(&mount) && !mount.starts_with(&config_dir),
            "--sandbox-config-dir must be separate from the workspace and output"
        );
    }
    load_from(&ConfigSource::Trusted(&config_dir), agent_name)
}

enum ConfigSource<'a> {
    Legacy {
        cwd: &'a Path,
        home: Option<&'a Path>,
    },
    Trusted(&'a Path),
}

fn load_from(
    source: &ConfigSource<'_>,
    agent_name: Option<&str>,
) -> Result<(GenaiProviderConfig, AgentConfig)> {
    if let Some(agent_name) = agent_name {
        validate_agent_name(agent_name)?;
    }
    let (model, model_path): (ModelConfig, _) = read_yaml(source, Path::new("config.yaml"))?;
    let provider = provider_config(model, &model_path)?;
    let system_prompt = match agent_name {
        Some(agent_name) => load_agent(source, agent_name)?,
        None => AgentConfig {
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
            allow_tools: default_allow_tools(),
            skills: Vec::new(),
        },
    };
    Ok((provider, system_prompt))
}

fn validate_agent_name(agent_name: &str) -> Result<()> {
    ensure!(
        !agent_name.is_empty()
            && agent_name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "agent name must contain only ASCII letters, digits, hyphens, or underscores"
    );
    Ok(())
}

fn load_agent(source: &ConfigSource<'_>, agent_name: &str) -> Result<AgentConfig> {
    let agent_file = Path::new("agents").join(format!("{agent_name}.yaml"));
    let (mut agent, agent_path): (AgentConfig, _) = read_yaml(source, &agent_file)?;
    ensure!(
        !agent.system_prompt.trim().is_empty(),
        "{}: system_prompt is empty",
        agent_path.display()
    );
    for name in &agent.allow_tools {
        ensure!(
            matches!(name.as_str(), "read_file" | "write_file" | "edit_file" | "shell" | LOAD_SKILL_TOOL_NAME),
            "{}: unknown tool `{name}` in allow_tools; expected read_file, write_file, edit_file, shell, or load_skill",
            agent_path.display()
        );
    }
    let base = agent_path
        .parent()
        .context("determine agent template directory")?;
    for directory in &mut agent.skills {
        ensure!(
            !directory.as_os_str().is_empty(),
            "{}: empty skill directory",
            agent_path.display()
        );
        *directory = base.join(&*directory);
        if let ConfigSource::Trusted(root) = source {
            *directory = trusted_path(root, directory)?;
            trusted_file(root, &directory.join("SKILL.md"))?;
        }
    }
    Ok(agent)
}

fn provider_config(model: ModelConfig, model_path: &Path) -> Result<GenaiProviderConfig> {
    let endpoint = Url::parse(model.base_url.trim()).ok().filter(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    });
    let Some(endpoint) = endpoint else {
        bail!(
            "{}: base_url must be an HTTP(S) URL without credentials, a query, or a fragment",
            model_path.display()
        );
    };

    ensure!(
        !model.model.trim().is_empty(),
        "{}: model is empty",
        model_path.display()
    );
    ensure!(
        !model.api_key.trim().is_empty(),
        "{}: api_key is empty",
        model_path.display()
    );
    Ok(GenaiProviderConfig::new(model.model.trim())
        .with_endpoint(endpoint.as_str())
        .with_api_key(model.api_key.trim()))
}

fn trusted_path(root: &Path, path: &Path) -> Result<PathBuf> {
    let resolved = path
        .canonicalize()
        .with_context(|| format!("resolve {}", path.display()))?;
    ensure!(
        resolved.starts_with(root),
        "{} must resolve inside --sandbox-config-dir",
        path.display()
    );
    Ok(resolved)
}

fn trusted_file(root: &Path, path: &Path) -> Result<PathBuf> {
    let path = trusted_path(root, path)?;
    ensure!(path.is_file(), "{} must be a regular file", path.display());
    Ok(path)
}

fn read_yaml<T: DeserializeOwned>(
    source: &ConfigSource<'_>,
    relative: &Path,
) -> Result<(T, PathBuf)> {
    let paths = match source {
        ConfigSource::Trusted(root) => vec![trusted_file(root, &root.join(relative))?],
        ConfigSource::Legacy { cwd, home } => {
            let agents_relative = relative.strip_prefix("agents").unwrap_or(relative);
            std::iter::once(*cwd)
                .chain(home.filter(|home| home != cwd))
                .flat_map(|root| {
                    [
                        root.join(".tapestry").join(relative),
                        root.join(".agents").join(agents_relative),
                    ]
                })
                .collect()
        }
    };

    for path in &paths {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        // YAML parser diagnostics can contain field values, including the API key.
        let config = serde_yaml_ng::from_str(&contents).map_err(|error| {
            let location = error
                .location()
                .map(|at| format!(" at line {}, column {}", at.line(), at.column()))
                .unwrap_or_default();
            anyhow::anyhow!("invalid YAML configuration in {}{location}", path.display())
        })?;
        return Ok((config, path.clone()));
    }
    let searched = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    bail!("configuration file not found; searched {searched}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_uses_only_the_explicit_configuration_directory() {
        let workspace = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let trusted = tempfile::tempdir().unwrap();
        let local = workspace.path().join(".tapestry");
        fs::create_dir(&local).unwrap();
        fs::write(
            local.join("config.yaml"),
            "invalid where it must be ignored",
        )
        .unwrap();
        fs::write(
            trusted.path().join("config.yaml"),
            "base_url: https://example.com/v1\napi_key: test-key\nmodel: trusted",
        )
        .unwrap();
        fs::create_dir(trusted.path().join("agents")).unwrap();
        fs::write(
            trusted.path().join("agents/reviewer.yaml"),
            "system_prompt: Trusted reviewer",
        )
        .unwrap();

        let (provider, agent) = load_sandbox(
            trusted.path(),
            workspace.path(),
            Some(output.path()),
            Some("reviewer"),
        )
        .unwrap();
        assert_eq!(provider.model, "trusted");
        assert_eq!(agent.system_prompt, "Trusted reviewer");
        for overlapping in [local.as_path(), output.path()] {
            assert!(
                load_sandbox(overlapping, workspace.path(), Some(output.path()), None)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("must be separate")
            );
        }
        fs::remove_file(trusted.path().join("config.yaml")).unwrap();
        assert!(load_sandbox(trusted.path(), workspace.path(), None, None)
            .err()
            .unwrap()
            .to_string()
            .contains(
                &trusted
                    .path()
                    .canonicalize()
                    .unwrap()
                    .join("config.yaml")
                    .display()
                    .to_string()
            ));
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_rejects_configuration_links_outside_the_trusted_directory() {
        let workspace = tempfile::tempdir().unwrap();
        let trusted = tempfile::tempdir().unwrap();
        let config = workspace.path().join("config.yaml");
        fs::write(
            &config,
            "base_url: https://example.com/v1\napi_key: test-key\nmodel: example",
        )
        .unwrap();
        std::os::unix::fs::symlink(config, trusted.path().join("config.yaml")).unwrap();
        assert!(load_sandbox(trusted.path(), workspace.path(), None, None)
            .err()
            .unwrap()
            .to_string()
            .contains("must resolve inside --sandbox-config-dir"));
    }

    #[test]
    fn agent_allow_tools_defaults_subsets_empty_and_duplicates_map_to_the_profile_tool_list() {
        let cwd = tempfile::tempdir().unwrap();
        let agents = cwd.path().join(".agents");
        fs::create_dir_all(&agents).unwrap();
        for (config, expected) in [
            (
                "",
                vec![
                    "read_file",
                    "write_file",
                    "edit_file",
                    "shell",
                    LOAD_SKILL_TOOL_NAME,
                ],
            ),
            ("allow_tools: [read_file]", vec!["read_file"]),
            ("allow_tools: []", vec![]),
            (
                "allow_tools: [shell, write_file, shell]",
                vec!["shell", "write_file", "shell"],
            ),
        ] {
            fs::write(
                agents.join("reviewer.yaml"),
                format!("system_prompt: Review\n{config}"),
            )
            .unwrap();
            let source = ConfigSource::Legacy {
                cwd: cwd.path(),
                home: None,
            };
            let agent = load_agent(&source, "reviewer").unwrap();
            assert_eq!(
                {
                    let f = agent.profile().tool_filters;
                    (f.allow, f.deny)
                },
                (
                    expected.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                    if expected.is_empty() {
                        vec!["*".to_owned()]
                    } else {
                        Vec::new()
                    }
                )
            );
        }
    }

    #[test]
    fn configured_skills_load_regardless_of_the_tool_allowlist() {
        let cwd = tempfile::tempdir().unwrap();
        let agents = cwd.path().join(".agents");
        let skill = agents.join("skills/review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: review\ndescription: Review changes\n---\nCheck the diff.",
        )
        .unwrap();

        for allow_tools in ["", "allow_tools: []", "allow_tools: [read_file]"] {
            fs::write(
                agents.join("reviewer.yaml"),
                format!("system_prompt: Review\nskills: [skills/review]\n{allow_tools}"),
            )
            .unwrap();
            let source = ConfigSource::Legacy {
                cwd: cwd.path(),
                home: None,
            };
            let agent = load_agent(&source, "reviewer").unwrap();
            let skills = agent.skills().unwrap();
            assert!(
                !skills.is_empty(),
                "skills should load regardless of allow_tools"
            );
        }
    }

    #[test]
    fn invalid_allow_tools_fails_without_falling_back_to_home() {
        let cwd = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        for root in [cwd.path(), home.path()] {
            fs::create_dir_all(root.join(".agents")).unwrap();
        }
        fs::write(
            home.path().join(".agents/reviewer.yaml"),
            "system_prompt: Home",
        )
        .unwrap();
        let path = cwd.path().join(".agents/reviewer.yaml");
        for config in [
            "allow_tools: [typo]",
            "allow_tools: shell",
            "allow_tools: null",
            "allow_tools: [1]",
            "allow_tools: [\"\"]",
        ] {
            fs::write(&path, format!("system_prompt: Review\n{config}")).unwrap();
            let source = ConfigSource::Legacy {
                cwd: cwd.path(),
                home: Some(home.path()),
            };
            let error = load_agent(&source, "reviewer").unwrap_err().to_string();
            assert!(error.contains(&path.display().to_string()), "{error}");
        }
    }

    #[test]
    fn looks_up_files_in_tapestry_then_agents_then_home() {
        let cwd = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let local_tapestry = cwd.path().join(".tapestry");
        let local_agents = cwd.path().join(".agents");
        let home_tapestry = home.path().join(".tapestry");
        let home_agents = home.path().join(".agents");
        for dir in [
            local_tapestry.join("agents"),
            local_agents.clone(),
            home_tapestry.join("agents"),
            home_agents.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let model_config = |model: &str| {
            format!("base_url: https://example.com/v1\napi_key: test-key\nmodel: {model}")
        };
        fs::write(
            local_tapestry.join("config.yaml"),
            model_config("local-tapestry"),
        )
        .unwrap();
        fs::write(
            local_agents.join("config.yaml"),
            model_config("local-agents"),
        )
        .unwrap();
        fs::write(
            home_tapestry.join("config.yaml"),
            model_config("home-tapestry"),
        )
        .unwrap();
        fs::write(home_agents.join("config.yaml"), model_config("home-agents")).unwrap();
        fs::write(
            local_agents.join("reviewer.yaml"),
            "system_prompt: Local agents",
        )
        .unwrap();
        fs::write(
            home_tapestry.join("agents/reviewer.yaml"),
            "system_prompt: Home tapestry",
        )
        .unwrap();
        fs::write(
            home_agents.join("reviewer.yaml"),
            "system_prompt: Home agents",
        )
        .unwrap();

        let (model, prompt) = load(cwd.path(), Some(home.path()), Some("reviewer")).unwrap();
        assert_eq!(model.model, "local-tapestry");
        assert_eq!(prompt.system_prompt, "Local agents");

        fs::remove_file(local_tapestry.join("config.yaml")).unwrap();
        fs::write(
            local_tapestry.join("agents/reviewer.yaml"),
            "system_prompt: Local tapestry",
        )
        .unwrap();
        let (model, prompt) = load(cwd.path(), Some(home.path()), Some("reviewer")).unwrap();
        assert_eq!(model.model, "local-agents");
        assert_eq!(prompt.system_prompt, "Local tapestry");

        fs::remove_file(local_agents.join("config.yaml")).unwrap();
        fs::remove_file(local_tapestry.join("agents/reviewer.yaml")).unwrap();
        fs::remove_file(local_agents.join("reviewer.yaml")).unwrap();
        let (model, prompt) = load(cwd.path(), Some(home.path()), Some("reviewer")).unwrap();
        assert_eq!(model.model, "home-tapestry");
        assert_eq!(prompt.system_prompt, "Home tapestry");

        fs::remove_file(home_tapestry.join("config.yaml")).unwrap();
        fs::remove_file(home_tapestry.join("agents/reviewer.yaml")).unwrap();
        let (model, prompt) = load(cwd.path(), Some(home.path()), Some("reviewer")).unwrap();
        assert_eq!(model.model, "home-agents");
        assert_eq!(prompt.system_prompt, "Home agents");

        fs::write(
            home_agents.join("config.yaml"),
            "base_url: https://example.com/v1\napi_key: [sensitive-test-value]\nmodel: local",
        )
        .unwrap();
        let error = load(cwd.path(), Some(home.path()), Some("reviewer"))
            .unwrap_err()
            .to_string();
        assert!(error.contains(&home_agents.join("config.yaml").display().to_string()));
        assert!(!error.contains("sensitive-test-value"));
    }

    #[test]
    fn uses_the_default_system_prompt_without_an_agent() {
        let cwd = tempfile::tempdir().unwrap();
        let tapestry = cwd.path().join(".tapestry");
        fs::create_dir_all(&tapestry).unwrap();
        fs::write(
            tapestry.join("config.yaml"),
            "base_url: https://example.com/v1\napi_key: test-key\nmodel: m",
        )
        .unwrap();

        let (model, prompt) = load(cwd.path(), None, None).unwrap();
        assert_eq!(model.model, "m");
        assert_eq!(prompt.system_prompt, DEFAULT_SYSTEM_PROMPT);
        assert_eq!(prompt.system_prompt, "You are a helpful assistant.");

        let error = load(cwd.path(), None, Some("missing")).unwrap_err();
        assert!(error.to_string().contains("configuration file not found"));
    }

    #[test]
    fn requires_model_config_without_an_agent() {
        let cwd = tempfile::tempdir().unwrap();
        let error = load(cwd.path(), None, None).unwrap_err();
        assert!(error.to_string().contains("config.yaml"));
    }

    #[test]
    fn rejects_agent_names_that_can_escape_the_agents_directory() {
        let error = load(Path::new("."), None, Some("../reviewer")).unwrap_err();
        assert!(error.to_string().contains("agent name"));
    }
}
