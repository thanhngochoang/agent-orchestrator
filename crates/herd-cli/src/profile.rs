//! `herd profile add | list | login`.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use herd_core::config::{HerdConfig, ProfileConfig, ProfileKind};
use herd_core::ids::ProfileId;
use herd_core::request::ProfileStatus;
use toml_edit::{DocumentMut, Item, Table, value};

use crate::paths::HerdPaths;

pub(crate) fn kind_str(k: ProfileKind) -> &'static str {
    match k {
        ProfileKind::Claude => "claude",
        ProfileKind::Codex => "codex",
        ProfileKind::Antigravity => "antigravity",
        ProfileKind::Local => "local",
        ProfileKind::Exec => "exec",
    }
}

fn mkdir_0700(path: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    // `recursive` + umask/pre-existing dirs: make sure the mode is exact.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot chmod {}", path.display()))
}

/// `<home>/config.toml` of a `local` profile: Codex pointed at the local
/// server through a `herd-local` provider. Values are TOML-escaped.
pub(crate) fn local_config(endpoint: &str, model: &str) -> String {
    let q = |s: &str| toml_edit::Value::from(s).to_string();
    format!(
        "model = {}\nmodel_provider = \"herd-local\"\n\n[model_providers.herd-local]\nname = \"herd local\"\nbase_url = {}\nwire_api = \"responses\"\n",
        q(model),
        q(endpoint)
    )
}

/// Writes `text` to `path` only if nothing is there (never through a
/// symlink), mode 0600. Returns the line to print.
fn write_new_file(path: &Path, text: &str) -> Result<String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(mut f) => {
            f.write_all(text.as_bytes())
                .with_context(|| format!("cannot write {}", path.display()))?;
            Ok(format!("wrote {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(format!("kept existing {}", path.display()))
        }
        Err(e) => Err(e).with_context(|| format!("cannot create {}", path.display())),
    }
}

/// Adds the profile to `herd.toml`. Returns lines to print after it (a
/// `local` profile: whether its `config.toml` was written or kept).
pub fn add_profile(
    paths: &HerdPaths,
    id: &ProfileId,
    kind: ProfileKind,
    endpoint: Option<&str>,
    model: Option<&str>,
) -> Result<Vec<String>> {
    match kind {
        ProfileKind::Exec => {
            bail!("profiles of kind \"exec\" must be written in herd.toml by hand")
        }
        ProfileKind::Local if endpoint.is_none() || model.is_none() => {
            bail!("--kind local requires both --endpoint and --model")
        }
        ProfileKind::Local => {}
        _ if endpoint.is_some() || model.is_some() => {
            bail!("--endpoint and --model are only valid with --kind local")
        }
        _ => {}
    }

    let text = match std::fs::read_to_string(&paths.config) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", paths.config.display())),
    };
    let mut doc: DocumentMut = text
        .parse()
        .with_context(|| format!("cannot parse {}", paths.config.display()))?;

    let profiles = doc
        .entry("profiles")
        .or_insert_with(|| {
            let mut t = Table::new();
            t.set_implicit(true);
            Item::Table(t)
        })
        .as_table_mut()
        .context("`profiles` in herd.toml is not a table")?;
    if profiles.contains_key(id.as_str()) {
        bail!("profile \"{id}\" already exists");
    }
    if kind == ProfileKind::Antigravity {
        let existing = profiles.iter().find(|(_, v)| {
            v.get("kind").and_then(Item::as_str) == Some("antigravity") && v.get("home").is_none()
        });
        if let Some((other, _)) = existing {
            bail!(
                "antigravity profile \"{other}\" uses the OS user's agy config; give it a home \
                 (see README) before adding another"
            );
        }
    }

    let mut entry = Table::new();
    entry.insert("kind", value(kind_str(kind)));
    let profile_dir = paths.herd_home.join("profiles").join(id.as_str());
    match kind {
        ProfileKind::Claude => {
            entry.insert("config_dir", value(profile_dir.to_string_lossy().as_ref()));
        }
        ProfileKind::Codex | ProfileKind::Local | ProfileKind::Antigravity => {
            entry.insert("home", value(profile_dir.to_string_lossy().as_ref()));
        }
        _ => {}
    }
    if let Some(e) = endpoint {
        entry.insert("endpoint", value(e));
    }
    if let Some(m) = model {
        entry.insert("model", value(m));
    }
    profiles.insert(id.as_str(), Item::Table(entry));

    // Validate the resulting file before touching the filesystem.
    HerdConfig::from_toml_str(&doc.to_string()).context("resulting herd.toml would be invalid")?;

    if matches!(
        kind,
        ProfileKind::Claude | ProfileKind::Codex | ProfileKind::Local | ProfileKind::Antigravity
    ) {
        std::fs::create_dir_all(&paths.herd_home)
            .with_context(|| format!("cannot create {}", paths.herd_home.display()))?;
        mkdir_0700(&paths.herd_home.join("profiles"))?;
        mkdir_0700(&profile_dir)?;
        if kind == ProfileKind::Antigravity {
            mkdir_0700(&profile_dir.join("app-data"))?;
            mkdir_0700(&profile_dir.join("gemini"))?;
        }
    }
    let mut notes = Vec::new();
    if let (ProfileKind::Local, Some(e), Some(m)) = (kind, endpoint, model) {
        notes.push(write_new_file(
            &profile_dir.join("config.toml"),
            &local_config(e, m),
        )?);
    }
    // Write beside the target and rename: a crash never leaves a half-written herd.toml.
    let mut tmp_name = paths.config.as_os_str().to_owned();
    tmp_name.push(format!(".tmp-{}", std::process::id()));
    let tmp = PathBuf::from(tmp_name);
    let written =
        std::fs::write(&tmp, doc.to_string()).and_then(|()| std::fs::rename(&tmp, &paths.config));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot write {}", paths.config.display()));
    }
    Ok(notes)
}

/// Status column text for `profile list`.
fn status_text(s: &ProfileStatus, now_ms: i64) -> String {
    match s {
        ProfileStatus::Cooldown { until_ms } if *until_ms > now_ms => {
            let secs = until_ms / 1000;
            format!(
                "cooldown until {:02}:{:02} UTC",
                secs / 3600 % 24,
                secs / 60 % 60
            )
        }
        ProfileStatus::Cooldown { .. } => "ok".to_string(),
        other => other.as_str().to_string(),
    }
}

/// Read-only: with no herd state in the repo every profile shows `ok`.
pub async fn list_profiles(paths: &HerdPaths) -> Result<String> {
    let cfg = if paths.config.exists() {
        HerdConfig::load(&paths.config)?
    } else {
        HerdConfig::default()
    };
    let store = crate::task::open_existing_store(paths).await?;
    let now = crate::lifecycle::now_ms();
    let mut out = String::from("ID  KIND  STATUS  DIR\n");
    for (id, p) in &cfg.profiles {
        let dir: Option<&PathBuf> = p.config_dir.as_ref().or(p.home.as_ref());
        let dir = dir.map_or("-".to_string(), |d| d.display().to_string());
        let status = match &store {
            Some(s) => {
                s.get_profile_status(&ProfileId::parse(id.as_str())?)
                    .await?
                    .0
            }
            None => ProfileStatus::Ok,
        };
        out.push_str(&format!(
            "{id}  {}  {}  {dir}\n",
            kind_str(p.kind),
            status_text(&status, now)
        ));
    }
    Ok(out)
}

/// Default binary name looked up on PATH for a profile kind (`None` for exec).
pub(crate) fn default_binary(kind: ProfileKind) -> Option<&'static str> {
    match kind {
        ProfileKind::Claude => Some("claude"),
        ProfileKind::Codex | ProfileKind::Local => Some("codex"),
        ProfileKind::Antigravity => Some("agy"),
        ProfileKind::Exec => None,
    }
}

/// The interactive login command for a profile, with isolation env set.
pub fn login_command(_id: &ProfileId, p: &ProfileConfig) -> Option<Command> {
    let bin = |default: &str| -> PathBuf {
        p.binary.clone().unwrap_or_else(|| {
            debug_assert_eq!(default_binary(p.kind), Some(default));
            default.into()
        })
    };
    match p.kind {
        ProfileKind::Claude => {
            let mut c = Command::new(bin("claude"));
            c.args(["auth", "login"]);
            if let Some(d) = &p.config_dir {
                c.env("CLAUDE_CONFIG_DIR", d);
            }
            Some(c)
        }
        ProfileKind::Codex | ProfileKind::Local => {
            let mut c = Command::new(bin("codex"));
            c.arg("login");
            if let Some(h) = &p.home {
                c.env("CODEX_HOME", h);
            }
            Some(c)
        }
        ProfileKind::Antigravity => {
            let mut c = Command::new(bin("agy"));
            if let Some(h) = &p.home {
                c.args(["acp", "--login"])
                    .args(herd_adapters::acp::isolation_args(h));
            }
            Some(c)
        }
        ProfileKind::Exec => None,
    }
}

/// Run the login command with inherited stdio; returns the CLI's exit code.
pub fn run_login(paths: &HerdPaths, id: &ProfileId) -> Result<i32> {
    let cfg = HerdConfig::load(&paths.config)
        .with_context(|| format!("cannot load {}", paths.config.display()))?;
    let Some(p) = cfg.profiles.get(id.as_str()) else {
        bail!("unknown profile \"{id}\"");
    };
    let Some(mut cmd) = login_command(id, p) else {
        bail!("profile \"{id}\" (kind exec) has no login");
    };
    let status = cmd
        .status()
        .with_context(|| format!("cannot run {:?}", cmd.get_program()))?;
    Ok(status.code().unwrap_or(1))
}

/// After a successful `profile login`: a profile recorded as `needs-login` is `ok` again.
pub async fn clear_needs_login(paths: &HerdPaths, id: &ProfileId) -> Result<()> {
    let Some(store) = crate::task::open_existing_store(paths).await? else {
        return Ok(());
    };
    if store.get_profile_status(id).await?.0 == ProfileStatus::NeedsLogin {
        store
            .set_profile_status(id, &ProfileStatus::Ok, "", crate::lifecycle::now_ms())
            .await?;
    }
    Ok(())
}
