//! Global resources are independent of authentication profiles. Only owned entries
//! are published; all changes are checked before a recoverable transaction starts.
use crate::{
    AppError, ChildGuard, Lock, Paths, Result, ResultContext, VERSION, atomic_write, secure_dir,
};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use toml_edit::{DocumentMut, Item, Table, value};
use yaml_rust2::YamlLoader;

const MAX_FILE: u64 = 2 * 1024 * 1024;
const MAX_BUNDLE: usize = 16 * 1024 * 1024;

mod encoded {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(
        bytes: &[u8],
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Vec<u8>, D::Error> {
        base64::engine::general_purpose::STANDARD
            .decode(String::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}
mod encoded_files {
    use super::*;
    use base64::Engine;
    pub fn serialize<S: serde::Serializer>(
        files: &BTreeMap<String, Vec<u8>>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let encoded: BTreeMap<_, _> = files
            .iter()
            .map(|(name, bytes)| {
                (
                    name,
                    base64::engine::general_purpose::STANDARD.encode(bytes),
                )
            })
            .collect();
        encoded.serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<BTreeMap<String, Vec<u8>>, D::Error> {
        BTreeMap::<String, String>::deserialize(deserializer)?
            .into_iter()
            .map(|(name, text)| {
                base64::engine::general_purpose::STANDARD
                    .decode(text)
                    .map(|bytes| (name, bytes))
                    .map_err(serde::de::Error::custom)
            })
            .collect()
    }
}

#[derive(Debug, Subcommand)]
pub enum SkillCommand {
    /// Import a UTF-8 file, HTTPS URL, file URL, or complete local skill directory.
    Add {
        source: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    List,
    Show {
        name: String,
    },
    /// Open a temporary copy with EDITOR, validate it, and publish the new revision.
    Edit {
        name: String,
    },
    Update {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    Rollback {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    Enable {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    Disable {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    Remove {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Args)]
pub struct ConnectionArgs {
    pub name: String,
    #[arg(long, conflicts_with = "command")]
    url: Option<String>,
    /// Names of environment variables forwarded to a STDIO server (never values).
    #[arg(long, conflicts_with = "url")]
    env_var: Vec<String>,
    /// STDIO variables loaded from macOS Keychain, also available to desktop clients.
    #[arg(long, conflicts_with = "url")]
    keychain_env: Vec<String>,
    #[arg(long, requires = "url")]
    bearer_token_env_var: Option<String>,
    /// HTTP header mapped to an environment variable: Header-Name=VARIABLE.
    #[arg(long, requires = "url")]
    header_env: Vec<String>,
    #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u32).range(1..=120))]
    startup_timeout: u32,
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=600))]
    tool_timeout: u32,
    #[arg(long)]
    disabled: bool,
    #[arg(long)]
    dry_run: bool,
    #[arg(last = true)]
    command: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum McpCommand {
    Add(ConnectionArgs),
    /// Replace an owned connection using the same flags as add.
    Edit(ConnectionArgs),
    /// Adopt a connection from the effective user's Codex config, without overwriting it.
    Import {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    List,
    Show {
        name: String,
    },
    Enable {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    Disable {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    Remove {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    Login {
        name: String,
    },
    Logout {
        name: String,
    },
    /// Initialize only this server through Codex and list its tools. Does not call tools.
    Test {
        name: String,
    },
    /// Print a secret-free JetBrains configuration and any manual setup requirements.
    Export,
    /// Store or remove a STDIO credential in macOS Keychain (never in config files).
    Secret {
        #[command(subcommand)]
        command: SecretCommand,
    },
    /// Internal STDIO launcher used by native clients and JetBrains exports.
    #[command(hide = true)]
    Run {
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum SecretCommand {
    Set { name: String, variable: String },
    Remove { name: String, variable: String },
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    version: u32,
    skills: BTreeMap<String, Skill>,
    mcp: BTreeMap<String, Connection>,
    /// Last applied native TOML entries; detects edits made outside the switcher.
    published_mcp: BTreeMap<String, String>,
    published_skills: BTreeMap<String, PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Skill {
    source: String,
    description: String,
    enabled: bool,
    revision: Bundle,
    previous: Option<Bundle>,
    updated_at: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Bundle {
    digest: String,
    #[serde(default)]
    executable: std::collections::BTreeSet<String>,
    /// Files remain in the protected registry as the canonical source. Published
    /// immutable revisions can be verified and regenerated without the source URL.
    #[serde(with = "encoded_files")]
    files: BTreeMap<String, Vec<u8>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Connection {
    command: Option<String>,
    args: Vec<String>,
    url: Option<String>,
    env_vars: Vec<String>,
    #[serde(default)]
    keychain_env: Vec<String>,
    bearer_token_env_var: Option<String>,
    env_http_headers: BTreeMap<String, String>,
    enabled: bool,
    startup_timeout_sec: u32,
    tool_timeout_sec: u32,
}

fn error(message: impl Into<String>) -> AppError {
    AppError::runtime(message)
}
fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn registry_path(paths: &Paths) -> PathBuf {
    paths.switcher_home.join("resources.json")
}
fn journal_path(paths: &Paths) -> PathBuf {
    paths.switcher_home.join("resources-transaction.json")
}
fn skill_root() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(|p| PathBuf::from(p).join(".agents/skills"))
        .ok_or_else(|| error("HOME is not set"))
}
fn read_registry(paths: &Paths) -> Result<Registry> {
    if journal_path(paths).exists() {
        return Err(error(
            "interrupted resource transaction: run codex-switcher sync to recover",
        ));
    }
    match fs::read(registry_path(paths)) {
        Ok(bytes) => {
            let registry: Registry =
                serde_json::from_slice(&bytes).runtime(|| "invalid resource registry".into())?;
            if registry.version != 1 {
                return Err(error("unsupported resource registry version"));
            }
            for name in registry.skills.keys().chain(registry.mcp.keys()) {
                valid_name(name)?;
            }
            for (name, skill) in &registry.skills {
                for bundle in std::iter::once(&skill.revision).chain(skill.previous.iter()) {
                    if bundle.files.len() > 512
                        || bundle.files.values().map(Vec::len).sum::<usize>() > MAX_BUNDLE
                    {
                        return Err(error("saved skill exceeds size limits"));
                    }
                    for (relative, bytes) in &bundle.files {
                        relative_file(relative)?;
                        if bytes.len() as u64 > MAX_FILE {
                            return Err(error("saved skill file exceeds size limit"));
                        }
                    }
                    if bundle
                        .executable
                        .iter()
                        .any(|p| !bundle.files.contains_key(p))
                        || digest(&bundle.files, &bundle.executable) != bundle.digest
                    {
                        return Err(error("invalid skill revision checksum or permissions"));
                    }
                    let text = bundle
                        .files
                        .get("SKILL.md")
                        .ok_or_else(|| error("saved skill is missing SKILL.md"))?;
                    if metadata(
                        std::str::from_utf8(text).map_err(|_| error("saved skill is not UTF-8"))?,
                    )?
                    .0 != *name
                    {
                        return Err(error("saved skill name does not match its registry entry"));
                    }
                }
            }
            for (name, target) in &registry.published_skills {
                let skill = registry
                    .skills
                    .get(name)
                    .ok_or_else(|| error("unknown published skill"))?;
                if *target
                    != paths
                        .switcher_home
                        .join("skill-revisions")
                        .join(name)
                        .join(&skill.revision.digest)
                {
                    return Err(error("invalid skill publication target"));
                }
            }
            for connection in registry.mcp.values() {
                connection.validate()?;
            }
            for name in registry.published_mcp.keys() {
                valid_name(name)?;
            }
            Ok(registry)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry {
            version: 1,
            ..Default::default()
        }),
        Err(e) => Err(error(format!("cannot read resource registry: {e}"))),
    }
}
fn valid_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(error(
            "resource name must be 1-64 lowercase letters, digits or hyphens, starting with a letter or digit",
        ));
    }
    Ok(())
}
fn valid_env(name: &str) -> Result<()> {
    if name.is_empty()
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || name.as_bytes()[0].is_ascii_digit()
    {
        return Err(error("invalid environment variable name"));
    }
    Ok(())
}
fn config(paths: &Paths) -> Result<DocumentMut> {
    let text = match fs::read_to_string(paths.config()) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(error(format!("cannot read Codex config: {e}"))),
    };
    text.parse()
        .map_err(|_| error("invalid Codex TOML; nothing changed"))
}
fn relative_file(path: &str) -> Result<()> {
    if path.is_empty()
        || Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(error("skill contains an unsafe relative path"));
    }
    Ok(())
}
fn digest(
    files: &BTreeMap<String, Vec<u8>>,
    executable: &std::collections::BTreeSet<String>,
) -> String {
    let mut hash = Sha256::new();
    for (path, bytes) in files {
        hash.update((path.len() as u64).to_be_bytes());
        hash.update(path.as_bytes());
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
        hash.update([u8::from(executable.contains(path))]);
    }
    format!("{:x}", hash.finalize())
}
fn bounded_read(path: &Path) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).runtime(|| "cannot inspect source file".into())?;
    if !metadata.is_file() || metadata.len() > MAX_FILE {
        return Err(error(
            "source must be a regular file of at most 2 MiB (symlinks are not imported)",
        ));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .runtime(|| "cannot open source".into())?
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .runtime(|| "cannot read source".into())?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(error("source exceeds 2 MiB"));
    }
    Ok(bytes)
}
fn collect_directory(
    root: &Path,
    directory: &Path,
    files: &mut BTreeMap<String, Vec<u8>>,
    total: &mut usize,
) -> Result<()> {
    if directory
        .strip_prefix(root)
        .unwrap_or(directory)
        .components()
        .count()
        > 20
    {
        return Err(error("skill directory nesting exceeds 20 levels"));
    }
    for entry in fs::read_dir(directory).runtime(|| "cannot read skill directory".into())? {
        let entry = entry.runtime(|| "cannot read skill entry".into())?;
        let path = entry.path();
        if entry.file_name() == ".git" {
            continue;
        }
        let kind = entry
            .file_type()
            .runtime(|| "cannot inspect skill entry".into())?;
        if kind.is_symlink() {
            return Err(error("skill directories must not contain symlinks"));
        }
        if kind.is_dir() {
            collect_directory(root, &path, files, total)?;
        } else {
            let relative = path
                .strip_prefix(root)
                .map_err(|_| error("invalid skill path"))?
                .to_str()
                .ok_or_else(|| error("skill paths must be UTF-8"))?
                .to_owned();
            relative_file(&relative)?;
            let bytes = bounded_read(&path)?;
            *total += bytes.len();
            if *total > MAX_BUNDLE || files.len() >= 512 {
                return Err(error("skill exceeds 16 MiB or 512 files"));
            }
            files.insert(relative, bytes);
        }
    }
    Ok(())
}
fn fetch(source: &str) -> Result<Vec<u8>> {
    let url = reqwest::Url::parse(source).map_err(|_| error("invalid HTTPS source URL"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
    {
        return Err(error(
            "skill URLs must use HTTPS without credentials or query parameters; download private sources locally first",
        ));
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .https_only(true)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|_| error("cannot initialize HTTPS client"))?;
    let response = client
        .get(url)
        .send()
        .map_err(|_| error("cannot download skill"))?
        .error_for_status()
        .map_err(|_| error("skill source returned an HTTP error"))?;
    if response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| h.contains("text/html"))
    {
        return Err(error("source returned HTML; use a raw file URL"));
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| error("cannot read downloaded skill"))?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(error("download exceeds 2 MiB"));
    }
    Ok(bytes)
}
fn metadata(text: &str) -> Result<(String, String)> {
    let normalized = text.replace("\r\n", "\n");
    let content = normalized
        .strip_prefix("---\n")
        .ok_or_else(|| error("SKILL.md requires YAML front matter"))?;
    let (header, body) = content
        .split_once("\n---\n")
        .ok_or_else(|| error("unterminated skill front matter"))?;
    if body.trim().is_empty() {
        return Err(error("skill instructions are empty"));
    }
    let documents =
        YamlLoader::load_from_str(header).map_err(|_| error("invalid skill YAML metadata"))?;
    if documents.len() != 1 {
        return Err(error("skill must contain one metadata document"));
    }
    let name = documents[0]["name"]
        .as_str()
        .ok_or_else(|| error("skill metadata requires a string name"))?
        .to_owned();
    let description = documents[0]["description"]
        .as_str()
        .ok_or_else(|| error("skill metadata requires a string description"))?
        .to_owned();
    valid_name(&name)?;
    if description.trim().is_empty() || description.len() > 1024 {
        return Err(error("description must contain 1-1024 bytes"));
    }
    Ok((name, description))
}
fn import_skill(
    source: &str,
    name: Option<&str>,
    description: Option<&str>,
) -> Result<(String, Skill)> {
    let mut files = BTreeMap::new();
    let mut executable = std::collections::BTreeSet::new();
    let saved_source;
    if source.starts_with("https://") {
        files.insert("SKILL.md".into(), fetch(source)?);
        saved_source = source.to_owned();
    } else {
        let path = if source.starts_with("file://") {
            reqwest::Url::parse(source)
                .map_err(|_| error("invalid file URL"))?
                .to_file_path()
                .map_err(|_| error("invalid local file URL"))?
        } else {
            if source.contains("://") {
                return Err(error(
                    "only local paths, file URLs and HTTPS URLs are supported",
                ));
            }
            PathBuf::from(source)
        };
        let raw_meta =
            fs::symlink_metadata(&path).runtime(|| "cannot inspect skill source".into())?;
        if raw_meta.is_symlink() {
            return Err(error(
                "select the source directory or file directly, not a symlink",
            ));
        }
        let path = path
            .canonicalize()
            .runtime(|| "cannot resolve skill source".into())?;
        saved_source = path.to_string_lossy().into_owned();
        if path.is_dir() {
            collect_directory(&path, &path, &mut files, &mut 0)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for relative in files.keys() {
                    if fs::metadata(path.join(relative))
                        .runtime(|| "cannot inspect source permissions".into())?
                        .permissions()
                        .mode()
                        & 0o111
                        != 0
                    {
                        executable.insert(relative.clone());
                    }
                }
            }
        } else {
            if !matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("md" | "txt")
            ) {
                return Err(error("single-file imports support .md and .txt"));
            }
            files.insert("SKILL.md".into(), bounded_read(&path)?);
        }
    }
    let bytes = files
        .get("SKILL.md")
        .ok_or_else(|| error("skill directory must contain SKILL.md"))?;
    let text = std::str::from_utf8(bytes).map_err(|_| error("SKILL.md must be UTF-8"))?;
    let normalized = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let text = if normalized.starts_with("---\n") {
        let (existing, _) = metadata(&normalized)?;
        if name.is_some_and(|n| n != existing) || description.is_some() {
            return Err(error(
                "a complete SKILL.md already defines its name and description; edit its metadata instead",
            ));
        }
        normalized
    } else {
        let name =
            name.ok_or_else(|| error("plain text import requires --name and --description"))?;
        let description = description.ok_or_else(|| {
            error("plain text import requires --description explaining when to use it")
        })?;
        format!(
            "---\nname: {}\ndescription: {}\n---\n\n{}",
            json!(name),
            json!(description),
            normalized
        )
    };
    let (name, description) = metadata(&text)?;
    files.insert("SKILL.md".into(), text.into_bytes());
    Ok((
        name,
        Skill {
            source: saved_source,
            description,
            enabled: true,
            revision: Bundle {
                digest: digest(&files, &executable),
                executable,
                files,
            },
            previous: None,
            updated_at: timestamp(),
        },
    ))
}

pub fn skills(paths: &Paths, command: SkillCommand) -> Result<()> {
    if matches!(
        &command,
        SkillCommand::Enable { .. } | SkillCommand::Disable { .. }
    ) {
        let enabled = matches!(&command, SkillCommand::Enable { .. });
        let (SkillCommand::Enable { name, dry_run } | SkillCommand::Disable { name, dry_run }) =
            command
        else {
            unreachable!()
        };
        let _lock = resource_lock(paths, dry_run)?;
        let mut registry = read_registry(paths)?;
        registry
            .skills
            .get_mut(&name)
            .ok_or_else(|| error("unknown managed skill"))?
            .enabled = enabled;
        return publish(paths, registry, dry_run);
    }
    match command {
        SkillCommand::List => {
            let registry = read_registry(paths)?;
            for (name, skill) in &registry.skills {
                println!(
                    "{name}\t{}\t{}\t{}",
                    if skill.enabled { "enabled" } else { "disabled" },
                    &skill.revision.digest[..12],
                    skill.description.escape_default()
                );
            }
            for root in [skill_root()?, paths.codex_home.join("skills")] {
                let entries = match fs::read_dir(&root) {
                    Ok(entries) => entries,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => return Err(error("cannot inspect global skill directory")),
                };
                for entry in entries {
                    let entry = entry.runtime(|| "cannot inspect global skill".into())?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !registry.skills.contains_key(&name)
                        && entry.path().join("SKILL.md").is_file()
                    {
                        println!(
                            "{}\tunmanaged\t{}",
                            name.escape_default(),
                            entry.path().display()
                        );
                    }
                }
            }
            Ok(())
        }
        SkillCommand::Show { name } => {
            let registry = read_registry(paths)?;
            let skill = registry
                .skills
                .get(&name)
                .ok_or_else(|| error("unknown managed skill"))?;
            println!(
                "{}",
                String::from_utf8_lossy(&skill.revision.files["SKILL.md"])
            );
            Ok(())
        }
        command => {
            let dry = match &command {
                SkillCommand::Add { dry_run, .. }
                | SkillCommand::Update { dry_run, .. }
                | SkillCommand::Rollback { dry_run, .. }
                | SkillCommand::Remove { dry_run, .. } => *dry_run,
                _ => false,
            };
            let _lock = resource_lock(paths, dry)?;
            let mut registry = read_registry(paths)?;
            let dry_run = match command {
                SkillCommand::Add {
                    source,
                    name,
                    description,
                    dry_run,
                } => {
                    let (name, skill) =
                        import_skill(&source, name.as_deref(), description.as_deref())?;
                    if registry.skills.contains_key(&name) {
                        return Err(error("skill already exists; use update or edit"));
                    }
                    registry.skills.insert(name, skill);
                    dry_run
                }
                SkillCommand::Update { name, dry_run } => {
                    let old = registry
                        .skills
                        .get(&name)
                        .ok_or_else(|| error("unknown managed skill"))?;
                    let imported = import_skill(&old.source, None, None).or_else(|e| {
                        if e.message.contains("plain text import requires") {
                            import_skill(&old.source, Some(&name), Some(&old.description))
                        } else {
                            Err(e)
                        }
                    })?;
                    if imported.0 != name {
                        return Err(error("source changed the skill name; import it separately"));
                    }
                    let mut new = imported.1;
                    if new.revision.digest == old.revision.digest {
                        println!("Skill is up to date.");
                        return Ok(());
                    }
                    print_bundle_diff(&old.revision, &new.revision);
                    new.enabled = old.enabled;
                    new.previous = Some(old.revision.clone());
                    registry.skills.insert(name, new);
                    dry_run
                }
                SkillCommand::Edit { name } => {
                    let skill = registry
                        .skills
                        .get_mut(&name)
                        .ok_or_else(|| error("unknown managed skill"))?;
                    let editor = std::env::var_os("EDITOR").ok_or_else(|| {
                        error("set EDITOR to an executable path (without shell arguments)")
                    })?;
                    let path = paths
                        .switcher_home
                        .join(format!("skill-edit-{}.md", std::process::id()));
                    if path.exists() {
                        return Err(error(
                            "a previous editor draft exists; recover it before editing again",
                        ));
                    }
                    atomic_write(&path, &skill.revision.files["SKILL.md"], 0o600)?;
                    let status = Command::new(editor)
                        .arg(&path)
                        .status()
                        .runtime(|| "cannot run EDITOR; draft retained".into())?;
                    if !status.success() {
                        return Err(error("editor failed; draft retained"));
                    }
                    let bytes = bounded_read(&path)?;
                    let text = std::str::from_utf8(&bytes)
                        .map_err(|_| error("edited skill must be UTF-8; draft retained"))?;
                    let (new_name, description) = metadata(text)?;
                    if name != new_name {
                        return Err(error("edit cannot rename a skill; draft retained"));
                    }
                    let old = skill.revision.clone();
                    skill.revision.files.insert("SKILL.md".into(), bytes);
                    skill.revision.digest =
                        digest(&skill.revision.files, &skill.revision.executable);
                    skill.previous = Some(old);
                    skill.description = description;
                    skill.updated_at = timestamp();
                    publish(paths, registry, false)?;
                    fs::remove_file(path).runtime(|| "cannot remove editor draft".into())?;
                    return Ok(());
                }
                SkillCommand::Rollback { name, dry_run } => {
                    let skill = registry
                        .skills
                        .get_mut(&name)
                        .ok_or_else(|| error("unknown managed skill"))?;
                    let previous = skill
                        .previous
                        .take()
                        .ok_or_else(|| error("no previous skill revision"))?;
                    print_bundle_diff(&skill.revision, &previous);
                    skill.previous = Some(std::mem::replace(&mut skill.revision, previous));
                    skill.description = metadata(
                        std::str::from_utf8(&skill.revision.files["SKILL.md"])
                            .map_err(|_| error("invalid saved revision"))?,
                    )?
                    .1;
                    skill.updated_at = timestamp();
                    dry_run
                }
                SkillCommand::Enable { name, dry_run }
                | SkillCommand::Disable { name, dry_run } => {
                    // Toggle operations are dispatched below to preserve the requested state.
                    let _ = (name, dry_run);
                    unreachable!()
                }
                SkillCommand::Remove { name, dry_run } => {
                    if registry.skills.remove(&name).is_none() {
                        return Err(error("unknown managed skill"));
                    }
                    dry_run
                }
                SkillCommand::List | SkillCommand::Show { .. } => unreachable!(),
            };
            publish(paths, registry, dry_run)
        }
    }
}

fn print_bundle_diff(old: &Bundle, new: &Bundle) {
    for name in old
        .files
        .keys()
        .chain(new.files.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        if old.files.get(name) != new.files.get(name) {
            println!(
                "{} {name}",
                if !old.files.contains_key(name) {
                    "ADD"
                } else if !new.files.contains_key(name) {
                    "REMOVE"
                } else {
                    "UPDATE"
                }
            );
            if name == "SKILL.md" {
                if let Some(bytes) = old.files.get(name) {
                    println!("--- previous\n{}", String::from_utf8_lossy(bytes));
                }
                if let Some(bytes) = new.files.get(name) {
                    println!("+++ proposed\n{}", String::from_utf8_lossy(bytes));
                }
            }
        }
    }
}

impl Connection {
    fn from_args(args: &ConnectionArgs) -> Result<Self> {
        valid_name(&args.name)?;
        if args.url.is_some() != args.command.is_empty() {
            return Err(error("provide either --url or a command after --"));
        }
        let mut headers = BTreeMap::new();
        for pair in &args.header_env {
            let (header, variable) = pair
                .split_once('=')
                .ok_or_else(|| error("--header-env expects Header=VARIABLE"))?;
            reqwest::header::HeaderName::from_bytes(header.as_bytes())
                .map_err(|_| error("invalid HTTP header name"))?;
            valid_env(variable)?;
            headers.insert(header.to_owned(), variable.to_owned());
        }
        let result = Self {
            command: args.command.first().cloned(),
            args: args.command.iter().skip(1).cloned().collect(),
            url: args.url.clone(),
            env_vars: args.env_var.clone(),
            keychain_env: args.keychain_env.clone(),
            bearer_token_env_var: args.bearer_token_env_var.clone(),
            env_http_headers: headers,
            enabled: !args.disabled,
            startup_timeout_sec: args.startup_timeout,
            tool_timeout_sec: args.tool_timeout,
        };
        result.validate()?;
        Ok(result)
    }
    fn validate(&self) -> Result<()> {
        if self.command.is_some() == self.url.is_some() {
            return Err(error("MCP requires exactly one transport"));
        }
        if self.command.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return Err(error("MCP command cannot be empty"));
        }
        for variable in self
            .env_vars
            .iter()
            .chain(self.keychain_env.iter())
            .chain(self.bearer_token_env_var.iter())
            .chain(self.env_http_headers.values())
        {
            valid_env(variable)?;
        }
        if self.env_vars.iter().any(|v| self.keychain_env.contains(v)) {
            return Err(error("a variable cannot use both environment and Keychain"));
        }
        if let Some(url) = &self.url {
            let url = reqwest::Url::parse(url).map_err(|_| error("invalid MCP URL"))?;
            let loopback = matches!(
                url.host_str(),
                Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
            );
            if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
                return Err(error("MCP requires HTTPS, or HTTP on loopback"));
            }
            if !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(error(
                    "MCP URL must not contain credentials, query parameters or fragments",
                ));
            }
            if !self.env_vars.is_empty() || !self.keychain_env.is_empty() || !self.args.is_empty() {
                return Err(error(
                    "HTTP MCP cannot use STDIO arguments or environment forwarding",
                ));
            }
        } else if self.bearer_token_env_var.is_some() || !self.env_http_headers.is_empty() {
            return Err(error("HTTP authentication fields require a URL"));
        }
        if !(1..=120).contains(&self.startup_timeout_sec)
            || !(1..=600).contains(&self.tool_timeout_sec)
        {
            return Err(error("invalid MCP timeout"));
        }
        Ok(())
    }
    fn item(&self) -> Item {
        let mut table = Table::new();
        if let Some(command) = &self.command {
            table["command"] = value(command);
            table["args"] = value(strings(&self.args));
            if !self.env_vars.is_empty() {
                table["env_vars"] = value(strings(&self.env_vars));
            }
        }
        if let Some(url) = &self.url {
            table["url"] = value(url);
        }
        if let Some(variable) = &self.bearer_token_env_var {
            table["bearer_token_env_var"] = value(variable);
        }
        if !self.env_http_headers.is_empty() {
            let mut headers = Table::new();
            for (header, variable) in &self.env_http_headers {
                headers[header] = value(variable);
            }
            table["env_http_headers"] = Item::Table(headers);
        }
        table["enabled"] = value(self.enabled);
        table["startup_timeout_sec"] = value(i64::from(self.startup_timeout_sec));
        table["tool_timeout_sec"] = value(i64::from(self.tool_timeout_sec));
        Item::Table(table)
    }
    fn import(item: &Item) -> Result<Self> {
        let table = item
            .as_table_like()
            .ok_or_else(|| error("MCP entry must be a table"))?;
        let allowed = [
            "command",
            "args",
            "url",
            "env_vars",
            "bearer_token_env_var",
            "env_http_headers",
            "enabled",
            "startup_timeout_sec",
            "tool_timeout_sec",
        ];
        if table.iter().any(|(key, _)| !allowed.contains(&key)) {
            return Err(error(
                "entry contains unsupported fields or literal secrets; convert credentials to environment references before importing",
            ));
        }
        let optional = |key| -> Result<Option<String>> {
            match table.get(key) {
                None => Ok(None),
                Some(v) => v
                    .as_str()
                    .map(|s| Some(s.to_owned()))
                    .ok_or_else(|| error("MCP string field has wrong type")),
            }
        };
        let array = |key| -> Result<Vec<String>> {
            match table.get(key) {
                None => Ok(Vec::new()),
                Some(v) => v
                    .as_array()
                    .ok_or_else(|| error("MCP array field has wrong type"))?
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| error("MCP array must contain strings"))
                    })
                    .collect(),
            }
        };
        let integer = |key, default| -> Result<u32> {
            match table.get(key) {
                None => Ok(default),
                Some(v) => v
                    .as_integer()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| error("invalid MCP timeout")),
            }
        };
        let mut headers = BTreeMap::new();
        if let Some(item) = table.get("env_http_headers") {
            for (key, value) in item
                .as_table_like()
                .ok_or_else(|| error("invalid header mapping"))?
                .iter()
            {
                reqwest::header::HeaderName::from_bytes(key.as_bytes())
                    .map_err(|_| error("invalid header name"))?;
                headers.insert(
                    key.into(),
                    value
                        .as_str()
                        .ok_or_else(|| error("invalid header variable"))?
                        .into(),
                );
            }
        }
        let result = Self {
            command: optional("command")?,
            url: optional("url")?,
            args: array("args")?,
            env_vars: array("env_vars")?,
            keychain_env: Vec::new(),
            bearer_token_env_var: optional("bearer_token_env_var")?,
            env_http_headers: headers,
            enabled: match table.get("enabled") {
                Some(v) => v.as_bool().ok_or_else(|| error("invalid enabled field"))?,
                None => true,
            },
            startup_timeout_sec: integer("startup_timeout_sec", 15)?,
            tool_timeout_sec: integer("tool_timeout_sec", 60)?,
        };
        result.validate()?;
        Ok(result)
    }
}
fn strings(values: &[String]) -> toml_edit::Array {
    values.iter().map(String::as_str).collect()
}

fn native_item(paths: &Paths, name: &str, connection: &Connection) -> Result<Item> {
    let mut item = connection.item();
    if !connection.keychain_env.is_empty() {
        item["command"] = value(
            std::env::current_exe()
                .runtime(|| "cannot locate switcher executable".into())?
                .to_string_lossy()
                .as_ref(),
        );
        item["args"] = value(strings(&["mcp".into(), "run".into(), name.into()]));
        let mut environment = Table::new();
        environment["CODEX_SWITCHER_HOME"] = value(paths.switcher_home.to_string_lossy().as_ref());
        environment["CODEX_HOME"] = value(paths.codex_home.to_string_lossy().as_ref());
        item["env"] = Item::Table(environment);
    }
    Ok(item)
}

#[cfg(target_os = "macos")]
fn keychain_service(paths: &Paths, name: &str) -> String {
    format!(
        "codex-switcher.mcp.{:x}.{name}",
        Sha256::digest(paths.switcher_home.to_string_lossy().as_bytes())
    )
}

fn secret(paths: &Paths, command: SecretCommand) -> Result<()> {
    let (name, variable) = match &command {
        SecretCommand::Set { name, variable } | SecretCommand::Remove { name, variable } => {
            (name, variable)
        }
    };
    let registry = read_registry(paths)?;
    let connection = registry
        .mcp
        .get(name)
        .ok_or_else(|| error("unknown managed MCP"))?;
    if !connection.keychain_env.contains(variable) {
        return Err(error(
            "declare this variable with --keychain-env when adding or editing the connection",
        ));
    }
    #[cfg(target_os = "macos")]
    {
        let service = keychain_service(paths, name);
        match command {
            SecretCommand::Set { .. } => {
                let password = rpassword::prompt_password("Secret (stored in macOS Keychain): ")
                    .runtime(|| "cannot read secret from terminal".into())?;
                if password.is_empty() {
                    return Err(error("secret cannot be empty"));
                }
                security_framework::passwords::set_generic_password(
                    &service,
                    variable,
                    password.as_bytes(),
                )
                .map_err(|_| error("cannot save secret in macOS Keychain"))?;
            }
            SecretCommand::Remove { .. } => {
                security_framework::passwords::delete_generic_password(&service, variable)
                    .map_err(|_| error("cannot remove secret from macOS Keychain"))?;
            }
        }
        println!("Keychain credential updated.");
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(error("Keychain credentials require macOS"))
    }
}

fn run_stdio(paths: &Paths, name: &str) -> Result<()> {
    let registry = read_registry(paths)?;
    let connection = registry
        .mcp
        .get(name)
        .ok_or_else(|| error("unknown managed MCP"))?;
    if !connection.enabled {
        return Err(error("MCP connection is disabled"));
    }
    let executable = connection
        .command
        .as_ref()
        .ok_or_else(|| error("only STDIO connections can use the launcher"))?;
    let mut command = Command::new(executable);
    command.args(&connection.args).env_clear();
    for variable in ["HOME", "PATH", "TMPDIR", "LANG", "LC_ALL", "SYSTEMROOT"] {
        if let Some(value) = std::env::var_os(variable) {
            command.env(variable, value);
        }
    }
    for variable in &connection.env_vars {
        let value = std::env::var_os(variable)
            .ok_or_else(|| error(format!("missing environment variable {variable}")))?;
        command.env(variable, value);
    }
    for variable in &connection.keychain_env {
        #[cfg(target_os = "macos")]
        {
            let bytes = security_framework::passwords::get_generic_password(
                &keychain_service(paths, name),
                variable,
            )
            .map_err(|_| {
                error(format!(
                    "missing or inaccessible Keychain credential for {name}/{variable}"
                ))
            })?;
            let value = String::from_utf8(bytes).map_err(|_| error("credential must be UTF-8"))?;
            command.env(variable, value);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = variable;
            return Err(error("Keychain credentials require macOS"));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let _ = command.exec();
        Err(error(
            "cannot execute MCP server; check its executable and dependencies",
        ))
    }
    #[cfg(not(unix))]
    {
        let status = command
            .status()
            .map_err(|_| error("cannot start MCP server"))?;
        if status.success() {
            Ok(())
        } else {
            Err(error("MCP server exited with an error"))
        }
    }
}

/// Build an account-query config with no external tools, preserving authentication
/// and provider settings while preventing background quota queries from starting MCPs.
pub fn account_query_config(text: &str) -> Result<String> {
    let mut doc: DocumentMut = text.parse().map_err(|_| error("invalid Codex TOML"))?;
    doc.remove("mcp_servers");
    doc.remove("skills");
    doc.remove("plugins");
    Ok(doc.to_string())
}

pub fn healthy(paths: &Paths) -> bool {
    (|| -> Result<()> {
        let registry = read_registry(paths)?;
        verify_published(paths, &registry)?;
        verify_skill_files(&registry)?;
        let root = skill_root()?;
        for (name, target) in &registry.published_skills {
            if inspect(&root.join(name))? != Content::Link(target.clone()) {
                return Err(error("skill link drift"));
            }
            let skill = registry
                .skills
                .get(name)
                .ok_or_else(|| error("invalid skill publication"))?;
            for (relative, bytes) in &skill.revision.files {
                relative_file(relative)?;
                if inspect(&target.join(relative))?
                    != bundle_content(&skill.revision, relative, bytes)
                {
                    return Err(error("skill file drift"));
                }
            }
        }
        Ok(())
    })()
    .is_ok()
}

pub fn mcp(paths: &Paths, command: McpCommand) -> Result<()> {
    match command {
        McpCommand::Run { name } => run_stdio(paths, &name),
        McpCommand::Secret { command } => secret(paths, command),
        McpCommand::List => {
            let registry = read_registry(paths)?;
            for (name, connection) in &registry.mcp {
                println!(
                    "{name}\t{}\t{}",
                    if connection.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    if connection.url.is_some() {
                        "http"
                    } else {
                        "stdio"
                    }
                );
            }
            let doc = config(paths)?;
            if let Some(table) = doc.get("mcp_servers").and_then(Item::as_table_like) {
                for (name, _) in table.iter() {
                    if !registry.mcp.contains_key(name) {
                        println!(
                            "{}\tunmanaged\tuse mcp import to adopt",
                            name.escape_default()
                        );
                    }
                }
            }
            Ok(())
        }
        McpCommand::Show { name } => {
            let registry = read_registry(paths)?;
            let connection = registry
                .mcp
                .get(&name)
                .ok_or_else(|| error("unknown managed MCP"))?;
            // Command arguments may contain user-provided secrets, so omit them from display.
            println!(
                "{}",
                json!({"name": name, "enabled": connection.enabled, "transport": if connection.url.is_some() { "http" } else { "stdio" }, "environment_variables": connection.env_vars, "keychain_variables": connection.keychain_env, "bearer_token_env_var": connection.bearer_token_env_var, "header_variables": connection.env_http_headers})
            );
            Ok(())
        }
        McpCommand::Export => {
            let (export, notes) = jetbrains(paths, &read_registry(paths)?)?;
            println!("{}", String::from_utf8_lossy(&export));
            eprintln!("{notes}");
            Ok(())
        }
        McpCommand::Login { name } => oauth(paths, &name, "login"),
        McpCommand::Logout { name } => oauth(paths, &name, "logout"),
        McpCommand::Test { name } => test_connection(paths, &name),
        command => {
            let dry = match &command {
                McpCommand::Add(args) | McpCommand::Edit(args) => args.dry_run,
                McpCommand::Import { dry_run, .. }
                | McpCommand::Enable { dry_run, .. }
                | McpCommand::Disable { dry_run, .. }
                | McpCommand::Remove { dry_run, .. } => *dry_run,
                _ => false,
            };
            let _lock = resource_lock(paths, dry)?;
            let mut registry = read_registry(paths)?;
            let dry_run = match command {
                McpCommand::Add(args) => {
                    let connection = Connection::from_args(&args)?;
                    if registry.mcp.contains_key(&args.name) {
                        return Err(error("connection already exists; use mcp edit"));
                    }
                    registry.mcp.insert(args.name, connection);
                    args.dry_run
                }
                McpCommand::Edit(args) => {
                    let connection = Connection::from_args(&args)?;
                    if !registry.mcp.contains_key(&args.name) {
                        return Err(error("unknown managed MCP"));
                    }
                    registry.mcp.insert(args.name, connection);
                    args.dry_run
                }
                McpCommand::Import { name, dry_run } => {
                    valid_name(&name)?;
                    if registry.mcp.contains_key(&name) {
                        return Err(error("connection is already managed"));
                    }
                    let doc = config(paths)?;
                    let item = doc
                        .get("mcp_servers")
                        .and_then(|t| t.get(&name))
                        .ok_or_else(|| error("connection not found in Codex config"))?;
                    let connection = Connection::import(item)?;
                    registry
                        .published_mcp
                        .insert(name.clone(), item.to_string());
                    registry.mcp.insert(name, connection);
                    dry_run
                }
                McpCommand::Enable { name, dry_run } => {
                    registry
                        .mcp
                        .get_mut(&name)
                        .ok_or_else(|| error("unknown managed MCP"))?
                        .enabled = true;
                    dry_run
                }
                McpCommand::Disable { name, dry_run } => {
                    registry
                        .mcp
                        .get_mut(&name)
                        .ok_or_else(|| error("unknown managed MCP"))?
                        .enabled = false;
                    dry_run
                }
                McpCommand::Remove { name, dry_run } => {
                    if registry.mcp.remove(&name).is_none() {
                        return Err(error("unknown managed MCP"));
                    }
                    dry_run
                }
                _ => unreachable!(),
            };
            publish(paths, registry, dry_run)
        }
    }
}

fn oauth(paths: &Paths, name: &str, action: &str) -> Result<()> {
    let registry = read_registry(paths)?;
    let connection = registry
        .mcp
        .get(name)
        .ok_or_else(|| error("unknown managed MCP"))?;
    if connection.url.is_none() {
        return Err(error("OAuth login is available only for HTTP servers"));
    }
    verify_published(paths, &registry)?;
    let status = Command::new("codex")
        .args(["mcp", action, name])
        .env("CODEX_HOME", &paths.codex_home)
        .current_dir(&paths.codex_home)
        .status()
        .runtime(|| "cannot start Codex OAuth flow".into())?;
    if !status.success() {
        return Err(error("Codex OAuth operation failed"));
    }
    Ok(())
}

fn verify_published(paths: &Paths, registry: &Registry) -> Result<()> {
    let doc = config(paths)?;
    for (name, previous) in &registry.published_mcp {
        if doc
            .get("mcp_servers")
            .and_then(|t| t.get(name))
            .map(ToString::to_string)
            .as_ref()
            != Some(previous)
        {
            return Err(error(format!(
                "MCP '{name}' changed outside switcher; restore its last managed configuration before syncing"
            )));
        }
    }
    Ok(())
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
enum Content {
    Missing,
    File(#[serde(with = "encoded")] Vec<u8>),
    Executable(#[serde(with = "encoded")] Vec<u8>),
    Link(PathBuf),
}

fn bundle_content(bundle: &Bundle, relative: &str, bytes: &[u8]) -> Content {
    if bundle.executable.contains(relative) {
        Content::Executable(bytes.to_vec())
    } else {
        Content::File(bytes.to_vec())
    }
}
#[derive(Serialize, Deserialize)]
struct Change {
    path: PathBuf,
    before: Content,
    after: Content,
}
fn inspect(path: &Path) -> Result<Content> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Content::Missing),
        Err(e) => Err(error(format!("cannot inspect {}: {e}", path.display()))),
        Ok(m) if m.is_symlink() => Ok(Content::Link(
            fs::read_link(path).runtime(|| "cannot read symlink".into())?,
        )),
        Ok(m) if m.is_file() => {
            let bytes = fs::read(path).runtime(|| "cannot read managed file".into())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if m.permissions().mode() & 0o111 != 0 {
                    return Ok(Content::Executable(bytes));
                }
            }
            Ok(Content::File(bytes))
        }
        Ok(_) => Err(error(format!(
            "{} is a directory or special file; refusing to replace it",
            path.display()
        ))),
    }
}
fn safe_parents(path: &Path) -> Result<()> {
    for parent in path.ancestors().skip(1) {
        // macOS exposes its system temporary directories through root-owned links.
        #[cfg(target_os = "macos")]
        if parent == Path::new("/var") || parent == Path::new("/tmp") {
            continue;
        }
        if fs::symlink_metadata(parent).is_ok_and(|m| m.is_symlink()) {
            return Err(error(format!(
                "refusing managed write through symlink parent {}",
                parent.display()
            )));
        }
    }
    Ok(())
}
fn add_change(changes: &mut Vec<Change>, path: PathBuf, after: Content) -> Result<()> {
    safe_parents(&path)?;
    let before = inspect(&path)?;
    if before != after {
        changes.push(Change {
            path,
            before,
            after,
        });
    }
    Ok(())
}
fn apply(path: &Path, content: &Content) -> Result<()> {
    safe_parents(path)?;
    match content {
        Content::File(bytes) => atomic_write(path, bytes, 0o600),
        Content::Executable(bytes) => atomic_write(path, bytes, 0o700),
        Content::Missing => crate::remove_if_exists(path),
        Content::Link(target) => {
            #[cfg(unix)]
            {
                let parent = path.parent().ok_or_else(|| error("missing link parent"))?;
                secure_dir(parent)?;
                let temp = parent.join(format!(".switcher-link-{}", std::process::id()));
                std::os::unix::fs::symlink(target, &temp)
                    .runtime(|| "cannot stage skill link".into())?;
                let result = fs::rename(&temp, path).runtime(|| "cannot publish skill link".into());
                if result.is_err() {
                    let _ = fs::remove_file(&temp);
                }
                result
            }
            #[cfg(not(unix))]
            {
                let _ = target;
                Err(error("skill publication currently requires Unix symlinks"))
            }
        }
    }
}
fn transaction(paths: &Paths, changes: Vec<Change>) -> Result<()> {
    if changes.is_empty() {
        println!("Resources are already synchronized.");
        return Ok(());
    }
    // Recheck after planning, before creating the recovery journal.
    for change in &changes {
        if inspect(&change.path)? != change.before {
            return Err(error("configuration changed during planning; retry"));
        }
    }
    let bytes =
        serde_json::to_vec_pretty(&changes).runtime(|| "cannot encode transaction".into())?;
    atomic_write(&journal_path(paths), &bytes, 0o600)?;
    for change in &changes {
        if let Err(e) = apply(&change.path, &change.after) {
            recover(paths)?;
            return Err(e);
        }
    }
    let backups = paths.switcher_home.join("resource-backups");
    secure_dir(&backups)?;
    let backup = backups.join(format!("{}-{}.json", timestamp(), std::process::id()));
    fs::rename(journal_path(paths), &backup)
        .runtime(|| "cannot finalize transaction; run sync to recover".into())?;
    println!("Published resources. Backup: {}", backup.display());
    println!(
        "Restart affected clients if changes are not visible. JetBrains setup: {}",
        paths
            .switcher_home
            .join("exports/jetbrains-setup.txt")
            .display()
    );
    Ok(())
}
fn recover(paths: &Paths) -> Result<()> {
    let path = journal_path(paths);
    if !path.exists() {
        return Ok(());
    }
    let changes: Vec<Change> =
        serde_json::from_slice(&fs::read(&path).runtime(|| "cannot read recovery journal".into())?)
            .runtime(|| "invalid recovery journal".into())?;
    // Never erase third-party edits made after an interrupted transaction.
    for change in &changes {
        let current = inspect(&change.path)?;
        if current != change.before && current != change.after {
            return Err(error(
                "recovery conflict: a transaction target was modified; journal retained",
            ));
        }
    }
    for change in changes.iter().rev() {
        apply(&change.path, &change.before)?;
    }
    fs::remove_file(path).runtime(|| "cannot finish recovery".into())?;
    println!("Recovered interrupted resource transaction.");
    Ok(())
}

fn jetbrains(paths: &Paths, registry: &Registry) -> Result<(Vec<u8>, String)> {
    let mut servers = serde_json::Map::new();
    let mut notes = format!(
        "JetBrains AI Assistant 2026.2\nSkills: add {} as a Global skill directory under Tools > AI Assistant > Skills; install selected skills at IDE level. An IDE import may be a copy: reimport after updates.\nMCP: add the entries from jetbrains-mcp.json under Tools > AI Assistant > Model Context Protocol. Enable 'Pass custom MCP servers' under Agents for Codex. Avoid adding the same connection through two routes.\nThis export does not modify private IDE settings.\n",
        skill_root()?.display()
    );
    for (name, connection) in &registry.mcp {
        if !connection.enabled {
            continue;
        }
        // No guessed variable interpolation in JetBrains JSON: omit entries that
        // require host-specific credentials, and explicitly report what to configure.
        if connection.url.is_some()
            && (connection.bearer_token_env_var.is_some()
                || !connection.env_http_headers.is_empty())
        {
            notes.push_str(&format!("{name}: omitted from automatic export; configure its environment/header credentials in the IDE. No secret values were exported.\n"));
            continue;
        }
        let entry = if let Some(url) = &connection.url {
            notes.push_str(&format!("{name}: authenticate separately in the IDE if OAuth is required; credential sharing is not assumed.\n"));
            json!({"type": "streamable-http", "url": url})
        } else {
            if !connection.env_vars.is_empty() {
                notes.push_str(&format!("{name}: IDE must inherit its environment variables; use --keychain-env on macOS for Finder-launched clients.\n"));
            }
            json!({"command": std::env::current_exe().runtime(|| "cannot locate switcher executable".into())?, "args": ["mcp", "run", name],
                "env": {"CODEX_SWITCHER_HOME": paths.switcher_home, "CODEX_HOME": paths.codex_home}})
        };
        servers.insert(name.clone(), entry);
    }
    Ok((
        serde_json::to_vec_pretty(&json!({"mcpServers": servers}))
            .runtime(|| "cannot encode JetBrains export".into())?,
        notes,
    ))
}

fn publish(paths: &Paths, mut registry: Registry, dry_run: bool) -> Result<()> {
    let previous_registry = read_registry(paths)?;
    verify_skill_files(&previous_registry)?;
    if matches!(inspect(&paths.config())?, Content::Link(_)) {
        return Err(error(
            "Codex config is a symlink; configure a direct CODEX_HOME before managing it",
        ));
    }
    verify_published(paths, &registry)?;
    let mut changes = Vec::new();
    let mut doc = config(paths)?;
    if doc
        .get("mcp_servers")
        .is_some_and(|i| i.as_table().is_none())
    {
        return Err(error(
            "mcp_servers must be a standard TOML table; nothing changed",
        ));
    }
    if !registry.mcp.is_empty() || !registry.published_mcp.is_empty() {
        if doc.get("mcp_servers").is_none() {
            doc["mcp_servers"] = Item::Table(Table::new());
        }
        let table = doc["mcp_servers"]
            .as_table_mut()
            .ok_or_else(|| error("invalid MCP table"))?;
        for name in registry.published_mcp.keys() {
            if !registry.mcp.contains_key(name) {
                table.remove(name);
            }
        }
        for (name, connection) in &registry.mcp {
            connection.validate()?;
            if table.contains_key(name) && !registry.published_mcp.contains_key(name) {
                return Err(error(format!(
                    "MCP '{name}' is unmanaged; use mcp import or choose another name"
                )));
            }
            let desired = native_item(paths, name, connection)?;
            // Preserve comments and formatting for unchanged managed entries.
            if table
                .get(name)
                .is_none_or(|item| item.to_string() != desired.to_string())
            {
                table.insert(name, desired);
            }
        }
    }
    registry.published_mcp = registry
        .mcp
        .keys()
        .map(|name| (name.clone(), doc["mcp_servers"][name].to_string()))
        .collect();
    // Reparse after serialization to match formatting on the next invocation.
    let rendered = doc.to_string();
    let reparsed: DocumentMut = rendered
        .parse()
        .map_err(|_| error("generated invalid TOML"))?;
    for (name, previous) in &mut registry.published_mcp {
        *previous = reparsed["mcp_servers"][name].to_string();
    }
    if !rendered.is_empty() || paths.config().exists() {
        add_change(
            &mut changes,
            paths.config(),
            Content::File(rendered.into_bytes()),
        )?;
    }
    let root = skill_root()?;
    for (name, target) in &registry.published_skills {
        if inspect(&root.join(name))? != Content::Link(target.clone()) {
            return Err(error(format!(
                "skill '{name}' publication changed outside switcher"
            )));
        }
    }
    let mut published = BTreeMap::new();
    for (name, skill) in &registry.skills {
        if !skill.enabled {
            continue;
        }
        if paths
            .codex_home
            .join("skills")
            .join(name)
            .symlink_metadata()
            .is_ok()
        {
            return Err(error(format!(
                "skill '{name}' already exists in CODEX_HOME/skills; resolve the duplicate before publishing"
            )));
        }
        if digest(&skill.revision.files, &skill.revision.executable) != skill.revision.digest {
            return Err(error("skill registry checksum mismatch"));
        }
        let target = paths
            .switcher_home
            .join("skill-revisions")
            .join(name)
            .join(&skill.revision.digest);
        for (relative, bytes) in &skill.revision.files {
            relative_file(relative)?;
            let path = target.join(relative);
            let current = inspect(&path)?;
            let desired = bundle_content(&skill.revision, relative, bytes);
            if current != Content::Missing && current != desired {
                return Err(error(format!(
                    "published skill '{name}' was edited directly; use skills edit"
                )));
            }
            add_change(&mut changes, path, desired)?;
        }
        if !registry.published_skills.contains_key(name)
            && inspect(&root.join(name))? != Content::Missing
        {
            return Err(error(format!(
                "skill '{name}' already exists outside switcher"
            )));
        }
        add_change(&mut changes, root.join(name), Content::Link(target.clone()))?;
        published.insert(name.clone(), target);
    }
    for name in registry.published_skills.keys() {
        if !published.contains_key(name) {
            add_change(&mut changes, root.join(name), Content::Missing)?;
        }
    }
    registry.published_skills = published;
    let (export, notes) = jetbrains(paths, &registry)?;
    add_change(
        &mut changes,
        paths.switcher_home.join("exports/jetbrains-mcp.json"),
        Content::File(export),
    )?;
    add_change(
        &mut changes,
        paths.switcher_home.join("exports/jetbrains-setup.txt"),
        Content::File(notes.into_bytes()),
    )?;
    let bytes = serde_json::to_vec_pretty(&registry)
        .runtime(|| "cannot encode resource registry".into())?;
    add_change(&mut changes, registry_path(paths), Content::File(bytes))?;
    for change in &changes {
        println!(
            "{} {}",
            if change.after == Content::Missing {
                "REMOVE"
            } else {
                "WRITE"
            },
            change.path.display()
        );
    }
    if dry_run {
        println!("Dry run: no resources changed.");
        return Ok(());
    }
    transaction(paths, changes)
}

fn verify_skill_files(registry: &Registry) -> Result<()> {
    for (name, target) in &registry.published_skills {
        let skill = registry
            .skills
            .get(name)
            .ok_or_else(|| error("unknown published skill"))?;
        let mut files = BTreeMap::new();
        collect_directory(target, target, &mut files, &mut 0)?;
        if files != skill.revision.files {
            return Err(error(format!(
                "published skill '{name}' has local changes; preserve them before restoring or updating"
            )));
        }
        for (relative, bytes) in &files {
            if inspect(&target.join(relative))? != bundle_content(&skill.revision, relative, bytes)
            {
                return Err(error(format!(
                    "published skill '{name}' permissions were changed"
                )));
            }
        }
    }
    Ok(())
}

pub fn sync(paths: &Paths, dry_run: bool) -> Result<()> {
    if dry_run {
        return publish(paths, read_registry(paths)?, true);
    }
    secure_dir(&paths.switcher_home)?;
    let _lock = Lock::acquire(paths)?;
    recover(paths)?;
    publish(paths, read_registry(paths)?, false)
}

pub fn restore(paths: &Paths, backup: &Path, dry_run: bool) -> Result<()> {
    let _lock = resource_lock(paths, dry_run)?;
    if journal_path(paths).exists() {
        return Err(error(
            "run sync to recover the interrupted transaction first",
        ));
    }
    let backup = backup
        .canonicalize()
        .runtime(|| "cannot resolve backup".into())?;
    let backup_root = paths
        .switcher_home
        .join("resource-backups")
        .canonicalize()
        .runtime(|| "no resource backups found".into())?;
    if backup.parent() != Some(backup_root.as_path()) {
        return Err(error(
            "select a backup from this switcher's resource-backups directory",
        ));
    }
    let changes: Vec<Change> =
        serde_json::from_slice(&fs::read(backup).runtime(|| "cannot read backup".into())?)
            .runtime(|| "invalid transaction backup".into())?;
    let mut reverse = Vec::new();
    for change in changes.into_iter().rev() {
        if inspect(&change.path)? != change.after {
            return Err(error(
                "backup restore conflicts with later edits; no changes made",
            ));
        }
        reverse.push(Change {
            path: change.path,
            before: change.after,
            after: change.before,
        });
    }
    for change in &reverse {
        println!("RESTORE {}", change.path.display());
    }
    if dry_run {
        return Ok(());
    }
    transaction(paths, reverse)
}

fn resource_lock(paths: &Paths, dry_run: bool) -> Result<Option<Lock>> {
    if dry_run {
        return Ok(None);
    }
    safe_parents(&registry_path(paths))?;
    secure_dir(&paths.switcher_home)?;
    Ok(Some(Lock::acquire(paths)?))
}

fn test_connection(paths: &Paths, name: &str) -> Result<()> {
    let registry = read_registry(paths)?;
    let connection = registry
        .mcp
        .get(name)
        .ok_or_else(|| error("unknown managed MCP"))?;
    if !connection.enabled {
        return Err(error("connection is disabled"));
    }
    verify_published(paths, &registry)?;
    for variable in connection
        .env_vars
        .iter()
        .chain(connection.bearer_token_env_var.iter())
        .chain(connection.env_http_headers.values())
    {
        if std::env::var_os(variable).is_none() {
            return Err(error(format!(
                "missing environment variable {variable}; desktop clients must receive it separately"
            )));
        }
    }
    // Override the entire table to avoid starting unrelated MCPs while testing.
    let mut table = toml_edit::InlineTable::new();
    table.insert(
        name,
        native_item(paths, name, connection)?
            .into_table()
            .map_err(|_| error("invalid connection"))?
            .into_inline_table()
            .into(),
    );
    let mut child = ChildGuard {
        child: Command::new("codex")
            .arg("app-server")
            .arg("-c")
            .arg(format!("mcp_servers={table}"))
            .env("CODEX_HOME", &paths.codex_home)
            .current_dir(&paths.codex_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .runtime(|| "cannot start Codex app-server".into())?,
    };
    let mut input = child
        .child
        .stdin
        .take()
        .ok_or_else(|| error("missing app-server stdin"))?;
    let output = child
        .child
        .stdout
        .take()
        .ok_or_else(|| error("missing app-server stdout"))?;
    let (sender, receiver) = mpsc::sync_channel(16);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(output);
        loop {
            let mut line = Vec::new();
            match reader
                .by_ref()
                .take(8 * 1024 * 1024 + 1)
                .read_until(b'\n', &mut line)
            {
                Ok(0) | Err(_) => break,
                Ok(_) if line.len() > 8 * 1024 * 1024 => break,
                Ok(_) => {
                    if let Ok(message) = serde_json::from_slice::<Value>(&line) {
                        if sender.send(message).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    let send = |input: &mut std::process::ChildStdin, message: Value| -> Result<()> {
        serde_json::to_writer(&mut *input, &message)
            .runtime(|| "cannot encode app-server request".into())?;
        input
            .write_all(b"\n")
            .runtime(|| "cannot send app-server request".into())?;
        input.flush().runtime(|| "cannot flush request".into())
    };
    send(
        &mut input,
        json!({"id":0,"method":"initialize","params":{"clientInfo":{"name":"codex_switcher","version":VERSION}}}),
    )?;
    let deadline = std::time::Instant::now()
        + Duration::from_secs(u64::from(connection.startup_timeout_sec) + 20);
    let mut initialized = false;
    let mut cursor: Option<String> = None;
    loop {
        let message = receiver
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .map_err(|_| AppError::timeout("MCP initialization timed out or app-server stopped"))?;
        if message.get("error").is_some() && message.get("id").is_some() {
            return Err(error(
                "Codex rejected MCP diagnostics; check installed Codex version and configuration",
            ));
        }
        if message.get("id") == Some(&json!(0)) && !initialized {
            initialized = true;
            send(&mut input, json!({"method":"initialized","params":{}}))?;
            send(
                &mut input,
                json!({"id":1,"method":"mcpServerStatus/list","params":{"limit":100}}),
            )?;
        } else if message.get("id") == Some(&json!(1)) {
            let result = &message["result"];
            if let Some(server) = result["data"]
                .as_array()
                .and_then(|rows| rows.iter().find(|s| s["name"] == name))
            {
                if server["authStatus"] == "notLoggedIn" {
                    return Err(error("MCP requires authentication; run mcp login"));
                }
                let tools = server["tools"]
                    .as_object()
                    .ok_or_else(|| error("Codex returned no tool inventory"))?;
                if matches!(
                    server["runtimeStatus"].as_str(),
                    Some("failed" | "authenticationRequired" | "disabled" | "cancelled")
                ) {
                    return Err(error("MCP is not connected"));
                }
                if tools.is_empty() && server["runtimeStatus"] != "connected" {
                    return Err(error(
                        "connection could not be verified: no tools or connected status returned",
                    ));
                }
                println!(
                    "{name}: connected; {} tools; auth={}",
                    tools.len(),
                    server["authStatus"]
                );
                for tool in tools.keys() {
                    println!("  {}", tool.escape_default());
                }
                return Ok(());
            }
            let next = result["nextCursor"].as_str().map(str::to_owned);
            if next.is_none() || next == cursor {
                return Err(error("server was not present in Codex MCP inventory"));
            }
            cursor = next;
            send(
                &mut input,
                json!({"id":1,"method":"mcpServerStatus/list","params":{"limit":100,"cursor":cursor}}),
            )?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quota_queries_keep_provider_settings_but_drop_external_resources() {
        let config = "# preserved\nmodel = 'example'\ncli_auth_credentials_store = 'file'\n[mcp_servers.jira]\ncommand = 'never-start'\n[plugins.example]\nenabled = true\n[[skills.config]]\npath = '/some/skill'\nenabled = true\n[model_providers.custom]\nbase_url = 'https://example.org'\n";
        let filtered = account_query_config(config).unwrap();
        assert!(filtered.contains("# preserved"));
        assert!(filtered.contains("model_providers.custom"));
        assert!(filtered.contains("cli_auth_credentials_store"));
        assert!(!filtered.contains("never-start"));
        assert!(!filtered.contains("plugins"));
        assert!(!filtered.contains("skills"));
    }
}
