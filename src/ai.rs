//! Minimal Freehand-style AI repair and audit loop.
//!
//! No shell tool and no hardcoded Nix-debugging workflows: Bumpkin gives the
//! model capability-scoped primitives (`read_file`, `list_dir`, `edit_file`,
//! `nix_build`, `web_fetch`, optional Brave `web_search`, `trim_context`,
//! `finish`), a concise prompt, and a per-turn meter. Path confinement, SSRF
//! checks, Nix sandboxing, git commits, and final verification stay in Rust.

use std::{
    collections::HashSet,
    env, fs,
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::{Args, nix};

const OPENAI_DEFAULT_URL: &str = "https://api.openai.com/v1";
const ANTHROPIC_DEFAULT_URL: &str = "https://api.anthropic.com/v1";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_MAX_TOKENS: u32 = 8192;
const BRAVE_SEARCH_URL: &str = "https://api.search.brave.com/res/v1/web/search";
const MAX_FETCH_BYTES: usize = 24 * 1024;
const MAX_TOOL_BYTES: usize = 64 * 1024;
const MAX_READ_LINES: usize = 300;
const MAX_BUILD_TAIL_LINES: usize = 120;
const MAX_REDIRECTS: usize = 5;
const SESSION_TIMEOUT: Duration = Duration::from_secs(20 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiMode {
    OnFailure,
    Always,
}

impl AiMode {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "on-failure" => Ok(Self::OnFailure),
            "always" => Ok(Self::Always),
            other => Err(format!("unknown --ai mode `{other}` (expected on-failure or always)")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiApi {
    OpenAi,
    Anthropic,
}

#[derive(Debug, Clone)]
pub struct AiConfig {
    pub mode: AiMode,
    pub api: AiApi,
    pub api_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub brave_api_key: Option<String>,
    pub max_turns: usize,
    pub force: bool,
}

fn env_first(keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| env::var(k).ok().filter(|v| !v.trim().is_empty()))
}

/// Resolve AI configuration from CLI flags and environment variables.
/// Returns `Ok(None)` when `--ai` is not enabled.
pub fn resolve_config(a: &Args) -> Result<Option<AiConfig>, String> {
    let Some(mode_str) = a.ai.as_deref() else {
        return Ok(None);
    };
    let mode = AiMode::parse(mode_str)?;
    // Bumpkin builds what the AI writes. With `relaxed`, a package can set
    // `__noChroot` to leave the sandbox.
    if nix::config_value("sandbox")? != "true" {
        return Err("AI mode needs the Nix setting `sandbox = true`".into());
    }
    let api_spec = a
        .ai_api
        .clone()
        .or_else(|| env_first(&["BUMPKIN_AI_API", "AI_API"]))
        .unwrap_or_else(|| "auto".to_string());
    let explicit_url = a
        .ai_api_url
        .clone()
        .or_else(|| env_first(&["BUMPKIN_AI_API_URL", "AI_API_URL"]));
    let openai_url = env_first(&["OPENAI_BASE_URL"]);
    let anthropic_url = env_first(&["ANTHROPIC_BASE_URL"]);
    let generic_key = env_first(&["BUMPKIN_AI_API_KEY", "AI_API_KEY"]);
    let openai_key = env_first(&["OPENAI_API_KEY"]);
    let anthropic_key = env_first(&["ANTHROPIC_API_KEY"]);

    let api = resolve_api(
        &api_spec,
        explicit_url.as_deref(),
        openai_url.is_some() || openai_key.is_some(),
        anthropic_url.is_some() || anthropic_key.is_some(),
    )?;
    let (api_url, api_key, key_hint) = match api {
        AiApi::OpenAi => (
            explicit_url.or(openai_url).unwrap_or_else(|| OPENAI_DEFAULT_URL.into()),
            generic_key.or(openai_key),
            "BUMPKIN_AI_API_KEY, AI_API_KEY, or OPENAI_API_KEY",
        ),
        AiApi::Anthropic => (
            explicit_url.or(anthropic_url).unwrap_or_else(|| ANTHROPIC_DEFAULT_URL.into()),
            generic_key.or(anthropic_key),
            "BUMPKIN_AI_API_KEY, AI_API_KEY, or ANTHROPIC_API_KEY",
        ),
    };
    if api_key.is_none() && !is_loopback_url(&api_url) {
        return Err(format!(
            "AI mode needs an API key (set {key_hint}; or services.bumpkin.ai.apiKeyFile)"
        ));
    }
    let model = a
        .ai_model
        .clone()
        .or_else(|| env_first(&["BUMPKIN_AI_MODEL", "AI_MODEL"]))
        .ok_or("AI mode needs a model ID (pass --ai-model or set BUMPKIN_AI_MODEL / AI_MODEL)")?;

    Ok(Some(AiConfig {
        mode,
        api,
        api_url,
        model,
        api_key,
        brave_api_key: env_first(&["BUMPKIN_BRAVE_API_KEY", "BRAVE_API_KEY"]),
        max_turns: a.ai_max_turns.max(1),
        force: a.ai_force,
    }))
}

fn resolve_api(
    spec: &str,
    explicit_url: Option<&str>,
    has_openai_env: bool,
    has_anthropic_env: bool,
) -> Result<AiApi, String> {
    match spec {
        "openai" | "openai-completions" | "chat" => Ok(AiApi::OpenAi),
        "anthropic" | "messages" => Ok(AiApi::Anthropic),
        "auto" => {
            if let Some(url) = explicit_url {
                let lower = url.to_ascii_lowercase();
                if lower.contains("anthropic.com") || lower.trim_end_matches('/').ends_with("/messages") {
                    return Ok(AiApi::Anthropic);
                }
                return Ok(AiApi::OpenAi);
            }
            Ok(if has_anthropic_env && !has_openai_env { AiApi::Anthropic } else { AiApi::OpenAi })
        }
        other => Err(format!("unknown --ai-api `{other}` (expected auto, openai, or anthropic)")),
    }
}

fn is_loopback_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://")) else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let Ok((host, _)) = split_host_port(authority, url.starts_with("https://")) else {
        return false;
    };
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub enum AiPhase {
    RepairUpdate { error: String, diff: String },
    RepairBuild { build_log: String, diff: String, failed_checks: Vec<(String, String)> },
    AuditBump { build_log: String, diff: String, passed_checks: Vec<String> },
}

#[derive(Debug, Default, Clone)]
pub struct AiOutcome {
    pub commit_title: Option<String>,
    pub commit_body: Option<String>,
    pub pr_description: Option<String>,
    pub verifications: Vec<String>,
    pub needs_nixpkgs_bump: Option<String>,
    pub urls_consulted: Vec<String>,
    pub turns: usize,
    pub builds: usize,
}

/// Allowed read/write boundaries for a single package's AI session.
#[derive(Debug, Clone)]
pub struct Scope {
    pub root: PathBuf,
    pub writable_files: Vec<PathBuf>,
    pub writable_dirs: Vec<PathBuf>,
    pub related_modules: Vec<PathBuf>,
    pub related_checks: Vec<String>,
}

impl Scope {
    pub fn resolve_write(&self, rel: &str) -> Result<PathBuf, String> {
        let rel_path = sanitize_rel_path(rel)?;
        if is_forbidden_repo_path(&rel_path) {
            return Err(format!("refusing to modify forbidden path `{rel}`"));
        }
        let resolved = resolve_no_escape(&self.root, &self.root.join(&rel_path), true)?;
        if !self.path_in_allowlist(&resolved) {
            return Err(format!("path `{rel}` is outside writable scope"));
        }
        Ok(resolved)
    }

    pub fn verify_changed_paths(&self, changed: &[String]) -> Result<(), String> {
        for path in changed {
            let rel = sanitize_rel_path(path)?;
            if is_forbidden_repo_path(&rel) {
                return Err(format!("AI modified forbidden path `{path}`"));
            }
            let resolved = resolve_no_escape(&self.root, &self.root.join(&rel), false)?;
            if !self.path_in_allowlist(&resolved) {
                return Err(format!("AI modified out-of-scope path `{path}`"));
            }
        }
        Ok(())
    }

    fn path_in_allowlist(&self, resolved: &Path) -> bool {
        self.writable_files.iter().any(|f| f == resolved)
            || self.writable_dirs.iter().any(|d| resolved.starts_with(d))
    }

    pub fn writable_summary(&self) -> Vec<String> {
        let mut items: Vec<String> = self
            .writable_dirs
            .iter()
            .filter_map(|d| d.strip_prefix(&self.root).ok().map(|r| format!("{}/", r.display())))
            .chain(
                self.writable_files
                    .iter()
                    .filter_map(|f| f.strip_prefix(&self.root).ok().map(|r| r.display().to_string())),
            )
            .collect();
        items.sort();
        items.dedup();
        items
    }
}

/// Discover writable package/module/test paths and related flake checks for `package`.
pub fn discover_scope(
    root: &Path,
    package: &str,
    package_file: Option<&Path>,
) -> Result<Scope, String> {
    let canon_root = root
        .canonicalize()
        .map_err(|e| format!("canonicalize {}: {e}", root.display()))?;
    let (mut writable_files, mut writable_dirs) = (Vec::new(), Vec::new());

    let pkg_canon = package_file.and_then(|p| p.canonicalize().ok());
    if let Some(pkg) = pkg_canon.as_deref()
        && let Ok(rel) = pkg.strip_prefix(&canon_root)
        && !is_forbidden_repo_path(rel)
    {
        let name = pkg.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if let Some(dir) = pkg.parent().filter(|d| *d != canon_root)
            && (name == "package.nix"
                || name == "default.nix" && dir.file_name().is_some_and(|n| n == package))
        {
            writable_dirs.push(dir.to_path_buf());
        } else {
            writable_files.push(pkg.to_path_buf());
        }
    }

    let (mut related_modules, mut module_tokens, mut nix_files) = (Vec::new(), Vec::new(), Vec::new());
    collect_nix_files(&canon_root, &mut nix_files);

    for path in nix_files {
        if pkg_canon.as_deref() == Some(path.as_path())
            || writable_dirs.iter().any(|d| path.starts_with(d))
        {
            continue;
        }
        let Ok(rel) = path.strip_prefix(&canon_root) else { continue };
        if is_forbidden_repo_path(rel) {
            continue;
        }
        let comps: Vec<&str> = rel
            .components()
            .filter_map(|c| match c { Component::Normal(s) => s.to_str(), _ => None })
            .collect();
        if comps.len() >= 2 && comps[0] == "modules" && comps[1] == "flake" {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else { continue };
        let in_mod_tree = comps.iter().any(|c| matches!(*c, "modules" | "nixos" | "tests"));
        let defines_module = ["mkOption", "mkEnableOption", "mkPackageOption", "runNixOSTest"]
            .iter()
            .any(|m| content.contains(m));
        let is_mod_or_test = in_mod_tree || defines_module;
        let path_matches = comps.iter().any(|c| *c == package || c.strip_suffix(".nix") == Some(package));
        if !is_mod_or_test || (!path_matches && !contains_nix_token(&content, package)) {
            continue;
        }
        if !comps.contains(&"tests") {
            related_modules.push(rel.to_path_buf());
        }
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let parent = path.parent();
        let parent_name = parent.and_then(|p| p.file_name()).and_then(|n| n.to_str());
        // Only a directory with the name of the package belongs to it. Any
        // other `default.nix` can be the import list of unrelated modules.
        if parent_name == Some(package)
            && let Some(dir) = parent.filter(|d| *d != canon_root)
        {
            writable_dirs.push(dir.to_path_buf());
        } else {
            writable_files.push(path.clone());
            let token = if file_name == "default.nix" {
                parent_name.filter(|_| defines_module)
            } else {
                path.file_stem().and_then(|s| s.to_str())
            };
            module_tokens.extend(token.map(str::to_string));
        }
    }

    for v in [&mut writable_files, &mut writable_dirs, &mut related_modules] {
        v.sort();
        v.dedup();
    }
    module_tokens.sort();
    module_tokens.dedup();
    let related_checks = nix::related_checks(&canon_root, package, &module_tokens);

    Ok(Scope { root: canon_root, writable_files, writable_dirs, related_modules, related_checks })
}

fn collect_nix_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if meta.is_dir() {
            if !matches!(name.as_ref(), ".git" | ".jj" | "target" | "node_modules")
                && !name.starts_with("result")
            {
                collect_nix_files(&path, out);
            }
        } else if meta.is_file() && path.extension().is_some_and(|e| e == "nix") {
            out.push(path);
        }
    }
}

/// Whether `text` contains `token` bounded by non-identifier Nix characters.
fn contains_nix_token(text: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let mut from = 0;
    while let Some(pos) = text[from..].find(token) {
        let abs = from + pos;
        let end = abs + token.len();
        if (abs == 0 || !is_ident(bytes[abs - 1])) && (end == bytes.len() || !is_ident(bytes[end])) {
            return true;
        }
        from = abs + 1;
    }
    false
}

fn sanitize_rel_path(rel: &str) -> Result<PathBuf, String> {
    let rel = rel.trim();
    if rel.is_empty() {
        return Err("path must not be empty".into());
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(format!("absolute path `{rel}` is not allowed"));
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            _ => return Err(format!("path `{rel}` must not escape the repository root")),
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("path must not refer to the repository root directly".into());
    }
    Ok(clean)
}

fn is_forbidden_repo_path(rel: &Path) -> bool {
    let first = rel.components().next().and_then(|c| match c {
        Component::Normal(s) => s.to_str(),
        _ => None,
    });
    matches!(first, Some(".git" | ".jj")) || rel == Path::new("flake.nix") || rel == Path::new("flake.lock")
}

/// Canonicalize `target` (or nearest existing ancestor) and verify it stays in `base`.
fn resolve_no_escape(base: &Path, target: &Path, reject_leaf_symlink: bool) -> Result<PathBuf, String> {
    if let Ok(meta) = fs::symlink_metadata(target) {
        if reject_leaf_symlink && meta.file_type().is_symlink() {
            return Err(format!("refusing to follow symlink `{}`", target.display()));
        }
        let canon = target.canonicalize().map_err(|e| format!("canonicalize {}: {e}", target.display()))?;
        if !canon.starts_with(base) {
            return Err("path escapes allowed root".into());
        }
        return Ok(canon);
    }
    let mut tail = Vec::new();
    let mut cursor = target.to_path_buf();
    while !cursor.exists() {
        tail.push(cursor.file_name().ok_or("could not resolve parent directory")?.to_os_string());
        cursor = cursor.parent().ok_or("could not resolve parent directory")?.to_path_buf();
    }
    let mut canon = cursor.canonicalize().map_err(|e| format!("canonicalize {}: {e}", cursor.display()))?;
    if !canon.starts_with(base) {
        return Err("path escapes allowed root".into());
    }
    for part in tail.into_iter().rev() {
        canon.push(part);
    }
    Ok(canon)
}

/// Normalize an AI-proposed commit title into a single-line conventional commit.
pub fn normalize_commit_title(title: Option<&str>, package: &str, new_version: &str) -> String {
    title
        .and_then(|raw| raw.lines().map(str::trim).find(|l| !l.is_empty()))
        .map(str::to_string)
        .unwrap_or_else(|| format!("fix({package}): adjust for {new_version}"))
}

fn existing_src_dir(info: Option<&nix::PackageInfo>) -> Option<PathBuf> {
    let path = PathBuf::from(&info?.src_out_path);
    (path.is_absolute() && path.is_dir()).then(|| path.canonicalize().ok()).flatten()
}

/// Arguments of a tool call. Some servers send "" for a call without arguments.
fn tool_args(raw: &str) -> Result<Value, String> {
    let raw = if raw.trim().is_empty() { "{}" } else { raw };
    serde_json::from_str(raw).map_err(|e| format!("tool arguments are not valid JSON: {e}"))
}

/// Run the Freehand-style AI loop for one package.
pub fn run_session(
    cfg: &AiConfig,
    root: &Path,
    package: &str,
    before: &nix::PackageInfo,
    after: Option<&nix::PackageInfo>,
    scope: &Scope,
    phase: AiPhase,
) -> Result<AiOutcome, String> {
    let session_dir = SessionDir::create()?;
    let mut src_dir = existing_src_dir(after.or(Some(before)));
    let tools = tool_specs(cfg.brave_api_key.is_some());
    let mut messages = vec![
        ChatMessage::text("system", build_system_prompt(package, scope, cfg.brave_api_key.is_some())),
        ChatMessage::text(
            "user",
            build_initial_message(package, before, after, scope, &phase, &session_dir, src_dir.is_some())?,
        ),
    ];
    let mut turn_tags: Vec<Option<usize>> = vec![None, None];
    let started = Instant::now();
    let mut builds = 0usize;
    let mut urls_consulted = Vec::new();
    let mut seen_urls = HashSet::new();

    for turn in 1..=cfg.max_turns {
        if started.elapsed() >= SESSION_TIMEOUT {
            warn!("{package}: AI session reached wall-clock timeout ({SESSION_TIMEOUT:?})");
            break;
        }
        debug!("{package}: AI turn {turn}/{}", cfg.max_turns);
        let reply = chat_completion(cfg, &session_dir.path, &messages, &tools)?;

        if reply.tool_calls.is_empty() {
            let text = reply.content.unwrap_or_default().trim().to_string();
            return Ok(AiOutcome {
                pr_description: (!text.is_empty()).then_some(text),
                urls_consulted,
                turns: turn,
                builds,
                ..Default::default()
            });
        }

        messages.push(ChatMessage {
            role: "assistant".into(),
            content: reply.content.clone(),
            reasoning_content: reply.reasoning_content.clone(),
            tool_calls: Some(reply.tool_calls.clone()),
            tool_call_id: None,
        });
        turn_tags.push(Some(turn));

        let mut finished: Option<FinishArgs> = None;
        for call in &reply.tool_calls {
            let name = call.function.name.as_str();
            debug!("{package}: AI tool {name}({})", truncate_chars(&call.function.arguments, 160));
            let args = match tool_args(&call.function.arguments) {
                Ok(args) => args,
                Err(e) => {
                    messages.push(ChatMessage::tool(call.id.clone(), format!("ERROR: {e}")));
                    turn_tags.push(Some(turn));
                    continue;
                }
            };

            let res = match name {
                "read_file" => tool_read_file(scope, src_dir.as_deref(), &session_dir.logs_dir, &args),
                "list_dir" => tool_list_dir(scope, src_dir.as_deref(), &session_dir.logs_dir, &args),
                "edit_file" => tool_edit_file(scope, &args),
                "nix_build" => {
                    builds += 1;
                    let timeout = SESSION_TIMEOUT.saturating_sub(started.elapsed());
                    let r = tool_nix_build(root, package, scope, &session_dir.logs_dir, builds, timeout, &args);
                    if args.get("target").and_then(Value::as_str).unwrap_or("package") == "package"
                        && let Some(dir) = nix::package_info(root, package).ok().as_ref().and_then(|i| existing_src_dir(Some(i)))
                    {
                        src_dir = Some(dir);
                    }
                    r
                }
                "web_fetch" => {
                    let r = tool_web_fetch(&args);
                    if r.is_ok()
                        && let Some(u) = args.get("url").and_then(Value::as_str)
                        && seen_urls.insert(u.to_string())
                    {
                        urls_consulted.push(u.to_string());
                    }
                    r
                }
                "web_search" if cfg.brave_api_key.is_some() => {
                    tool_web_search(cfg.brave_api_key.as_deref().unwrap_or(""), &args)
                }
                "trim_context" => tool_trim_context(&mut messages, &turn_tags, &args),
                "finish" => serde_json::from_value::<FinishArgs>(args)
                    .map(|f| {
                        finished = Some(f);
                        "Recorded final report.".to_string()
                    })
                    .map_err(|e| format!("invalid finish arguments: {e}")),
                other => Err(format!("unknown tool `{other}`")),
            };

            let body = res.unwrap_or_else(|e| format!("ERROR: {e}"));
            let ctx_k: usize = messages.iter().map(ChatMessage::approx_chars).sum::<usize>() / 1000;
            let meter = format!(
                "\n\n[meter: turn {turn}/{} | ctx ~{ctx_k}k chars | builds {builds} | elapsed {}s]",
                cfg.max_turns,
                started.elapsed().as_secs()
            );
            messages.push(ChatMessage::tool(call.id.clone(), format!("{body}{meter}")));
            turn_tags.push(Some(turn));
        }

        if let Some(f) = finished {
            let nonempty = |o: Option<String>| o.filter(|s| !s.trim().is_empty());
            return Ok(AiOutcome {
                commit_title: nonempty(f.commit_title),
                commit_body: nonempty(f.commit_body),
                pr_description: nonempty(f.pr_description),
                verifications: f
                    .verifications
                    .unwrap_or_default()
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
                needs_nixpkgs_bump: nonempty(f.needs_nixpkgs_bump),
                urls_consulted,
                turns: turn,
                builds,
            });
        }
    }

    warn!("{package}: AI reached max turns ({}) without calling finish", cfg.max_turns);
    Ok(AiOutcome { urls_consulted, turns: cfg.max_turns, builds, ..Default::default() })
}

fn build_system_prompt(package: &str, scope: &Scope, has_search: bool) -> String {
    let join_or_none = |v: Vec<String>| if v.is_empty() { "(none)".into() } else { v.join(", ") };
    let writable = join_or_none(scope.writable_summary());
    let checks = join_or_none(scope.related_checks.clone());
    let search_tool = if has_search { ", `web_search`" } else { "" };
    format!(
        "You maintain the Nix flake package `{package}` and its related NixOS modules/tests.\n\
         Allowed writable paths: {writable}.\n\
         Related flake checks: {checks}.\n\
         You have no shell; use `read_file`, `list_dir`, `edit_file`, `nix_build`, `web_fetch`{search_tool}, `trim_context`, `finish`.\n\
         Rules:\n\
         - NEVER edit `flake.nix` or `flake.lock`. If updating `nixpkgs` is required, do NOT bump it; explain why in `finish.needs_nixpkgs_bump`.\n\
         - Keep fixes minimal, idiomatic Nix. No cosmetic churn. Do not disable tests unless upstream broke them and you note why.\n\
         - For new Nix hashes, write `sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=` and run `nix_build` to read `got:`.\n\
         - `finish.commit_title`: Nix-flavoured conventional commit (e.g. `fix({package}): ...`, `feat(nixos/{package}): ...`).\n\
         - `finish.pr_description`: concise markdown for notable extra changes (module/config updates with links, `BREAKING: ...`).\n\
         - Verify edits with `nix_build` before calling `finish`. Use `trim_context` to compact bulky earlier tool outputs."
    )
}

fn build_initial_message(
    package: &str,
    before: &nix::PackageInfo,
    after: Option<&nix::PackageInfo>,
    scope: &Scope,
    phase: &AiPhase,
    session_dir: &SessionDir,
    has_src_dir: bool,
) -> Result<String, String> {
    let pkg_file = before
        .file
        .as_deref()
        .and_then(|p| p.canonicalize().ok())
        .and_then(|p| p.strip_prefix(&scope.root).ok().map(Path::to_path_buf))
        .map_or_else(|| "unknown".into(), |p| p.display().to_string());
    let meta = after.unwrap_or(before);
    let mut msg = format!("Package: `{package}` (file: `{pkg_file}`)\nOld version: `{}`\n", before.version);
    if let Some(a) = after {
        msg.push_str(&format!("New version: `{}`\n", a.version));
    }
    for (label, val) in [("Homepage", &meta.homepage), ("Changelog", &meta.changelog), ("Git repo", &meta.git_repo_url)] {
        if !val.is_empty() {
            msg.push_str(&format!("{label}: {val}\n"));
        }
    }
    if has_src_dir {
        msg.push_str("Unpacked upstream source is readable via `read_file`/`list_dir` under `src/`.\n");
    }
    if !scope.related_modules.is_empty() {
        let mods: Vec<String> = scope.related_modules.iter().map(|p| format!("`{}`", p.display())).collect();
        msg.push_str(&format!("Related modules: {}\n", mods.join(", ")));
    }
    if !scope.related_checks.is_empty() {
        msg.push_str(&format!("Related checks: {}\n", scope.related_checks.join(", ")));
    }
    msg.push('\n');

    let append_log = |out: &mut String, title: &str, file: &str, text: &str, lines: usize| -> Result<(), String> {
        if !text.trim().is_empty() {
            let name = write_log_file(&session_dir.logs_dir, file, text)?;
            out.push_str(&format!("\n### {title} (full log: `logs/{name}`)\n```\n{}\n```\n", tail_lines(text, lines)));
        }
        Ok(())
    };
    let append_diff = |out: &mut String, title: &str, diff: &str| {
        if !diff.trim().is_empty() {
            out.push_str(&format!("### {title}\n```diff\n{}\n```\n", truncate_chars(diff, 6000)));
        }
    };

    match phase {
        AiPhase::RepairUpdate { error, diff } => {
            msg.push_str("## Task: Repair or perform package update\nCheck upstream for a newer stable release; if already up to date, make no edits and call `finish`. Otherwise update the package (and any affected modules/tests) and verify with `nix_build`.\n\n");
            append_diff(&mut msg, "Partial diff", diff);
            append_log(&mut msg, "Updater error", "update-error.log", error, 80)?;
        }
        AiPhase::RepairBuild { build_log, diff, failed_checks } => {
            msg.push_str("## Task: Fix failing build / checks after version bump\nBumpkin committed the version/hash bump (Commit 1), but verification failed. Diagnose via logs/upstream source/web, patch package and/or modules/tests cleanly, and verify with `nix_build`.\n\n");
            append_diff(&mut msg, "Bump diff (Commit 1)", diff);
            append_log(&mut msg, "Build output", "initial-build.log", build_log, 100)?;
            for (i, (check, log)) in failed_checks.iter().enumerate() {
                append_log(&mut msg, &format!("Failed check `{check}`"), &format!("check-fail-{i}.log"), log, 80)?;
            }
        }
        AiPhase::AuditBump { build_log, diff, passed_checks } => {
            msg.push_str("## Task: Post-bump audit & module sync (`--ai=always`)\nBumpkin committed the bump (Commit 1) and `nix build` succeeded. Inspect upstream changes, Nix eval/build warnings, runtime deps/dead workarounds, and any related NixOS modules/contracts/READMEs/tests. If nothing genuinely needs changing, make NO edits and call `finish`.\n\n");
            if !passed_checks.is_empty() {
                msg.push_str(&format!("Passed checks: {}\n", passed_checks.join(", ")));
            }
            append_diff(&mut msg, "Bump diff (Commit 1)", diff);
            append_log(&mut msg, "Build output / warnings", "initial-build.log", build_log, 80)?;
        }
    }
    Ok(msg)
}

// ---------------------------------------------------------------------------
// Tool handlers
// ---------------------------------------------------------------------------

fn tool_read_file(scope: &Scope, src_dir: Option<&Path>, logs_dir: &Path, args: &Value) -> Result<String, String> {
    let raw = args.get("path").and_then(Value::as_str).ok_or("read_file requires string `path`")?;
    let start = args.get("start_line").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
    let end_opt = args.get("end_line").and_then(Value::as_u64).map(|n| n as usize);
    let resolved = resolve_read_path(scope, src_dir, logs_dir, raw)?;
    let bytes = fs::read(&resolved).map_err(|e| format!("read `{raw}`: {e}"))?;
    if bytes.iter().take(4096).any(|&b| b == 0) {
        return Err(format!("`{raw}` appears to be binary ({} bytes)", bytes.len()));
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return Ok(format!("(empty file `{raw}`)"));
    }
    if start > lines.len() {
        return Ok(format!("(file `{raw}` has only {} lines)", lines.len()));
    }
    let end = end_opt.unwrap_or(usize::MAX).min(start + MAX_READ_LINES - 1).min(lines.len()).max(start);
    let mut out = format!("File `{raw}` (lines {start}-{end} of {}):\n", lines.len());
    for (i, line) in lines[start - 1..end].iter().enumerate() {
        out.push_str(&format!("{:>4}: {line}\n", start + i));
    }
    if end < lines.len() {
        out.push_str(&format!("... ({} more lines; use start_line={})\n", lines.len() - end, end + 1));
    }
    Ok(truncate_chars(&out, MAX_TOOL_BYTES))
}

fn tool_list_dir(scope: &Scope, src_dir: Option<&Path>, logs_dir: &Path, args: &Value) -> Result<String, String> {
    let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let resolved = match raw.trim_end_matches('/') {
        "" | "." => scope.root.clone(),
        "src" => src_dir.ok_or("upstream `src` directory is not available on disk yet")?.to_path_buf(),
        "logs" => logs_dir.to_path_buf(),
        _ => resolve_read_path(scope, src_dir, logs_dir, raw)?,
    };
    let mut entries = Vec::new();
    for entry in fs::read_dir(&resolved).map_err(|e| format!("list `{raw}`: {e}"))? {
        let entry = entry.map_err(|e| format!("read dir entry: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(name.as_str(), ".git" | ".jj") {
            continue;
        }
        let slash = if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) { "/" } else { "" };
        entries.push(format!("{name}{slash}"));
    }
    entries.sort();
    if entries.len() > 200 {
        entries.truncate(200);
        entries.push("... (truncated)".into());
    }
    Ok(entries.join("\n"))
}

fn resolve_read_path(scope: &Scope, src_dir: Option<&Path>, logs_dir: &Path, raw: &str) -> Result<PathBuf, String> {
    if let Some(rest) = raw.strip_prefix("src/") {
        let base = src_dir.ok_or("upstream `src` directory is not available on disk yet")?;
        return resolve_no_escape(base, &base.join(sanitize_rel_path(rest)?), false);
    }
    if let Some(rest) = raw.strip_prefix("logs/") {
        let base = logs_dir.canonicalize().map_err(|e| format!("canonicalize logs dir: {e}"))?;
        return resolve_no_escape(&base, &base.join(sanitize_rel_path(rest)?), false);
    }
    let rel = sanitize_rel_path(raw)?;
    if matches!(rel.components().next(), Some(Component::Normal(s)) if s == ".git" || s == ".jj") {
        return Err(format!("refusing to read VCS internals `{raw}`"));
    }
    resolve_no_escape(&scope.root, &scope.root.join(rel), false)
}

fn tool_edit_file(scope: &Scope, args: &Value) -> Result<String, String> {
    let raw = args.get("path").and_then(Value::as_str).ok_or("edit_file requires string `path`")?;
    let target = scope.resolve_write(raw)?;
    if args.get("delete").and_then(Value::as_bool) == Some(true) {
        if !target.exists() {
            return Err(format!("`{raw}` does not exist"));
        }
        fs::remove_file(&target).map_err(|e| format!("delete `{raw}`: {e}"))?;
        return Ok(format!("Deleted `{raw}`."));
    }
    let new_text = args
        .get("new_text")
        .and_then(Value::as_str)
        .ok_or("edit_file requires string `new_text` (or `delete: true`)")?;
    if args.get("create").and_then(Value::as_bool) == Some(true) {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        fs::write(&target, new_text).map_err(|e| format!("write `{raw}`: {e}"))?;
        return Ok(format!("Wrote `{raw}` ({} bytes).", new_text.len()));
    }
    let old_text = args
        .get("old_text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("edit_file requires non-empty `old_text` (or `create: true`)")?;
    let content = fs::read_to_string(&target).map_err(|e| format!("read `{raw}`: {e}"))?;
    match content.matches(old_text).count() {
        0 => Err(format!("`old_text` not found in `{raw}`")),
        1 => {
            fs::write(&target, content.replacen(old_text, new_text, 1))
                .map_err(|e| format!("write `{raw}`: {e}"))?;
            Ok(format!("Updated `{raw}`."))
        }
        n => Err(format!("`old_text` matched {n} times in `{raw}`; add surrounding lines")),
    }
}

fn tool_nix_build(
    root: &Path,
    package: &str,
    scope: &Scope,
    logs_dir: &Path,
    build_num: usize,
    timeout: Duration,
    args: &Value,
) -> Result<String, String> {
    let target = args.get("target").and_then(Value::as_str).unwrap_or("package");
    let (ok, log) = if target == "package" {
        nix::build_package_with_log(root, package, Some(timeout))?
    } else if let Some(check) = target.strip_prefix("check:") {
        if !scope.related_checks.iter().any(|c| c == check) {
            return Err(format!("check `{check}` is not in allowed checks: {:?}", scope.related_checks));
        }
        nix::build_check_with_log(root, check, Some(timeout))?
    } else {
        return Err(format!("unsupported target `{target}` (expected `package` or `check:<name>`)"));
    };
    let log_name = write_log_file(logs_dir, &format!("build-{build_num}.log"), &log)?;
    Ok(format!(
        "nix_build `{target}`: {} (full log: `logs/{log_name}`, {} lines)\n{}",
        if ok { "SUCCESS" } else { "FAILED" },
        log.lines().count(),
        tail_lines(&log, MAX_BUILD_TAIL_LINES)
    ))
}

fn tool_web_fetch(args: &Value) -> Result<String, String> {
    let url = args.get("url").and_then(Value::as_str).ok_or("web_fetch requires string `url`")?;
    let mut current = url.trim().to_string();
    for hop in 0..=MAX_REDIRECTS {
        let resolve = check_public_url(&current)?;
        let (status, redirect, body) = curl_get_no_follow(&current, resolve.as_deref())?;
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_REDIRECTS {
                return Err(format!("too many redirects fetching {url}"));
            }
            if redirect.is_empty() {
                return Err(format!("redirect HTTP {status} without Location header"));
            }
            current = redirect;
            continue;
        }
        let text = if body.iter().take(4096).any(|&b| b == 0) {
            format!("(binary response, {} bytes)", body.len())
        } else {
            truncate_chars(&String::from_utf8_lossy(&body), MAX_FETCH_BYTES)
        };
        return Ok(format!("HTTP {status} ({current})\n\n{text}"));
    }
    Err(format!("failed to fetch {url}"))
}

fn tool_web_search(brave_api_key: &str, args: &Value) -> Result<String, String> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or("web_search requires non-empty string `query`")?;
    let count = args.get("count").and_then(Value::as_u64).unwrap_or(5).clamp(1, 10);
    let url = format!("{BRAVE_SEARCH_URL}?q={}&count={count}", url_encode(query));
    let config = format!("header = \"X-Subscription-Token: {}\"\n", escape_curl_config_value(brave_api_key));
    let out = curl_with_config(
        &["-sS", "--fail-with-body", "--max-time", "20", "--config", "-", "-H", "Accept: application/json", &url],
        &config,
    )?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
        return Err(format!("Brave search failed: {}", truncate_chars(&err, 500)));
    }
    format_brave_results(&String::from_utf8_lossy(&out.stdout))
}

fn format_brave_results(json_str: &str) -> Result<String, String> {
    let root: Value = serde_json::from_str(json_str).map_err(|e| format!("parse Brave JSON: {e}"))?;
    let results = root.get("web").and_then(|w| w.get("results")).and_then(Value::as_array);
    let Some(results) = results.filter(|r| !r.is_empty()) else {
        return Ok("No web search results found.".into());
    };
    let mut out = String::new();
    for (i, item) in results.iter().enumerate() {
        let title = item.get("title").and_then(Value::as_str).unwrap_or("(untitled)");
        let url = item.get("url").and_then(Value::as_str).unwrap_or("");
        let desc = item.get("description").and_then(Value::as_str).unwrap_or("");
        out.push_str(&format!("{}. {title}\n   {url}\n", i + 1));
        if !desc.is_empty() {
            out.push_str(&format!("   {desc}\n"));
        }
    }
    Ok(out)
}

fn tool_trim_context(messages: &mut [ChatMessage], turn_tags: &[Option<usize>], args: &Value) -> Result<String, String> {
    let turn = args.get("turn").and_then(Value::as_u64).ok_or("trim_context requires integer `turn`")? as usize;
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("trim_context requires non-empty `summary`")?;
    let mut trimmed = 0usize;
    for (msg, tag) in messages.iter_mut().zip(turn_tags.iter()) {
        if *tag == Some(turn) && msg.role == "tool" {
            msg.content = Some(format!("[trimmed turn {turn}]: {summary}"));
            trimmed += 1;
        }
    }
    if trimmed == 0 {
        return Err(format!("no tool messages found for turn {turn}"));
    }
    Ok(format!("Trimmed {trimmed} tool message(s) from turn {turn}."))
}

// ---------------------------------------------------------------------------
// URL / SSRF safety & curl helpers
// ---------------------------------------------------------------------------

/// Refuse URLs of non-public hosts. For a host name, return the checked
/// addresses as a curl `--resolve` value: curl must not do a second DNS lookup,
/// which can give a different answer.
fn check_public_url(url: &str) -> Result<Option<String>, String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| format!("only http:// and https:// URLs are allowed (got `{url}`)"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("invalid or credentialed URL authority in `{url}`"));
    }
    let (host, port) = split_host_port(authority, url.starts_with("https://"))?;
    let lower = host.to_ascii_lowercase();
    if lower.is_empty()
        || lower == "localhost"
        || [".localhost", ".local", ".internal"].iter().any(|s| lower.ends_with(s))
    {
        return Err(format!("refusing private/local host `{host}`"));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return is_public_ip(ip).then_some(None).ok_or_else(|| format!("refusing non-public IP `{ip}`"));
    }
    let mut ips = Vec::new();
    for addr in (host.as_str(), port).to_socket_addrs().map_err(|e| format!("DNS failed for `{host}`: {e}"))? {
        if !is_public_ip(addr.ip()) {
            return Err(format!("host `{host}` resolved to non-public IP `{}`", addr.ip()));
        }
        ips.push(match addr.ip() {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        });
    }
    if ips.is_empty() {
        return Err(format!("host `{host}` resolved to no addresses"));
    }
    Ok(Some(format!("{host}:{port}:{}", ips.join(","))))
}

fn split_host_port(authority: &str, https: bool) -> Result<(String, u16), String> {
    let default_port = if https { 443 } else { 80 };
    if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, rest) = bracketed.split_once(']').ok_or_else(|| format!("malformed IPv6 `{authority}`"))?;
        let port = match rest.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| format!("invalid port `{p}`"))?,
            None if rest.is_empty() => default_port,
            None => return Err(format!("malformed authority `{authority}`")),
        };
        return Ok((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, p)) => Ok((host.to_string(), p.parse::<u16>().map_err(|_| format!("invalid port `{p}`"))?)),
        None => Ok((authority.to_string(), default_port)),
    }
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let s0 = v6.segments()[0];
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && (s0 & 0xfe00) != 0xfc00
                && (s0 & 0xffc0) != 0xfe80
                && v6 != Ipv6Addr::LOCALHOST
        }
    }
}

fn is_public_v4(v4: Ipv4Addr) -> bool {
    let [a, b, ..] = v4.octets();
    !v4.is_private()
        && !v4.is_loopback()
        && !v4.is_link_local()
        && !v4.is_broadcast()
        && !v4.is_multicast()
        && !v4.is_unspecified()
        && !v4.is_documentation()
        && !(a == 100 && (64..=127).contains(&b))
        && a != 0
}

fn curl_with_config(args: &[&str], config_stdin: &str) -> Result<std::process::Output, String> {
    let mut child = Command::new("curl")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn curl: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("curl stdin unavailable")?
        .write_all(config_stdin.as_bytes())
        .map_err(|e| format!("write curl config: {e}"))?;
    child.wait_with_output().map_err(|e| format!("wait curl: {e}"))
}

/// GET `url` and return the HTTP status, the redirect target ("" if none) and the body.
fn curl_get_no_follow(url: &str, resolve: Option<&str>) -> Result<(u16, String, Vec<u8>), String> {
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "--globoff", "--max-time", "30", "--max-filesize", "2097152", "--proto", "=http,https"])
        .args(["-H", "User-Agent: bumpkin-ai/1", "-w", "\n%{http_code} %{redirect_url}"]);
    if let Some(resolve) = resolve {
        cmd.args(["--resolve", resolve]);
    }
    let out = cmd.arg(url).output().map_err(|e| format!("curl {url}: {e}"))?;
    if !out.status.success() {
        return Err(format!("fetch {url} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let split = out.stdout.iter().rposition(|&b| b == b'\n').ok_or("unexpected curl status output")?;
    let trailer = String::from_utf8_lossy(&out.stdout[split + 1..]);
    let (code, redirect) = trailer.split_once(' ').ok_or("unexpected curl status output")?;
    let status = code.parse::<u16>().map_err(|_| format!("invalid HTTP status `{code}`"))?;
    Ok((status, redirect.to_string(), out.stdout[..split].to_vec()))
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn escape_curl_config_value(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

// ---------------------------------------------------------------------------
// LLM HTTP clients (OpenAI Chat Completions & Anthropic Messages API)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct ChatMessage {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

impl ChatMessage {
    fn text(role: &str, content: String) -> Self {
        Self { role: role.into(), content: Some(content), ..Default::default() }
    }

    fn tool(tool_call_id: String, content: String) -> Self {
        Self { role: "tool".into(), content: Some(content), tool_call_id: Some(tool_call_id), ..Default::default() }
    }

    fn approx_chars(&self) -> usize {
        self.content.as_ref().map_or(0, String::len)
            + self.reasoning_content.as_ref().map_or(0, String::len)
            + self.tool_calls.as_ref().map_or(0, |cs| {
                cs.iter().map(|c| c.function.name.len() + c.function.arguments.len()).sum()
            })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ToolCall {
    id: String,
    #[serde(rename = "type", default = "default_fn_type")]
    kind: String,
    function: ToolCallFunction,
}

fn default_fn_type() -> String {
    "function".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ToolCallFunction {
    name: String,
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    #[serde(default)]
    error: Option<ApiError>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: AssistantReply,
}

#[derive(Debug, Deserialize)]
struct AssistantReply {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "null_as_empty")]
    tool_calls: Vec<ToolCall>,
}

/// Some servers send `"tool_calls": null` for a reply without tool calls.
fn null_as_empty<'de, D: Deserializer<'de>>(value: D) -> Result<Vec<ToolCall>, D::Error> {
    Ok(Option::deserialize(value)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct ApiError {
    #[serde(default)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct FinishArgs {
    #[serde(default)]
    commit_title: Option<String>,
    #[serde(default)]
    commit_body: Option<String>,
    #[serde(default)]
    pr_description: Option<String>,
    #[serde(default)]
    verifications: Option<Vec<String>>,
    #[serde(default)]
    needs_nixpkgs_bump: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicResponse {
    #[serde(default)]
    content: Vec<AnthropicBlock>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    error: Option<ApiError>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum AnthropicBlock {
    #[serde(rename = "text")]
    Text { #[serde(default)] text: String },
    #[serde(rename = "tool_use")]
    ToolUse { id: String, name: String, #[serde(default)] input: Value },
    #[serde(other)]
    Other,
}

struct ToolSpec {
    name: &'static str,
    description: &'static str,
    parameters: Value,
}

impl ToolSpec {
    fn new(name: &'static str, description: &'static str, parameters: Value) -> Self {
        Self { name, description, parameters }
    }
}

fn join_endpoint(base: &str, suffix: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.ends_with(suffix) { trimmed.to_string() } else { format!("{trimmed}{suffix}") }
}

fn build_anthropic_payload(model: &str, messages: &[ChatMessage], tools: &[ToolSpec]) -> Value {
    let (mut system_parts, mut out_msgs, mut idx) = (Vec::new(), Vec::new(), 0);
    while idx < messages.len() {
        let m = &messages[idx];
        match m.role.as_str() {
            "system" => {
                if let Some(t) = m.content.as_deref() { system_parts.push(t); }
                idx += 1;
            }
            "user" => {
                out_msgs.push(json!({ "role": "user", "content": m.content.as_deref().unwrap_or("") }));
                idx += 1;
            }
            "assistant" => {
                let mut blocks = Vec::new();
                if let Some(t) = m.content.as_deref().filter(|s| !s.is_empty()) {
                    blocks.push(json!({ "type": "text", "text": t }));
                }
                for c in m.tool_calls.as_deref().unwrap_or(&[]) {
                    let input: Value = serde_json::from_str(&c.function.arguments).unwrap_or_else(|_| json!({}));
                    blocks.push(json!({ "type": "tool_use", "id": c.id, "name": c.function.name, "input": input }));
                }
                out_msgs.push(json!({ "role": "assistant", "content": blocks }));
                idx += 1;
            }
            "tool" => {
                // Anthropic requires consecutive tool results in a single user message.
                let mut blocks = Vec::new();
                while idx < messages.len() && messages[idx].role == "tool" {
                    let tm = &messages[idx];
                    blocks.push(json!({
                        "type": "tool_result",
                        "tool_use_id": tm.tool_call_id.as_deref().unwrap_or(""),
                        "content": tm.content.as_deref().unwrap_or(""),
                    }));
                    idx += 1;
                }
                out_msgs.push(json!({ "role": "user", "content": blocks }));
            }
            _ => idx += 1,
        }
    }
    let anthropic_tools: Vec<Value> = tools
        .iter()
        .map(|t| json!({ "name": t.name, "description": t.description, "input_schema": t.parameters }))
        .collect();
    let mut payload = json!({
        "model": model,
        "max_tokens": ANTHROPIC_MAX_TOKENS,
        "messages": out_msgs,
        "tools": anthropic_tools,
    });
    if !system_parts.is_empty() {
        payload["system"] = Value::String(system_parts.join("\n\n"));
    }
    payload
}

fn chat_completion(
    cfg: &AiConfig,
    session_dir: &Path,
    messages: &[ChatMessage],
    tools: &[ToolSpec],
) -> Result<AssistantReply, String> {
    let (url, payload, auth_headers) = match cfg.api {
        AiApi::OpenAi => {
            let openai_tools: Vec<Value> = tools
                .iter()
                .map(|t| json!({ "type": "function", "function": { "name": t.name, "description": t.description, "parameters": t.parameters } }))
                .collect();
            let headers = cfg.api_key.as_deref().map_or_else(String::new, |k| {
                format!("header = \"Authorization: Bearer {}\"\n", escape_curl_config_value(k))
            });
            (
                join_endpoint(&cfg.api_url, "/chat/completions"),
                json!({ "model": cfg.model, "messages": messages, "tools": openai_tools, "tool_choice": "auto" }),
                headers,
            )
        }
        AiApi::Anthropic => {
            let mut headers = format!("header = \"anthropic-version: {ANTHROPIC_VERSION}\"\n");
            if let Some(k) = cfg.api_key.as_deref() {
                headers.push_str(&format!("header = \"x-api-key: {}\"\n", escape_curl_config_value(k)));
            }
            (
                join_endpoint(&cfg.api_url, "/messages"),
                build_anthropic_payload(&cfg.model, messages, tools),
                headers,
            )
        }
    };

    let req_path = session_dir.join("request.json");
    fs::write(&req_path, serde_json::to_vec(&payload).map_err(|e| format!("serialize AI request: {e}"))?)
        .map_err(|e| format!("write AI request file: {e}"))?;
    let data_arg = format!("@{}", req_path.display());

    let mut last_err = String::new();
    for attempt in 0..2 {
        let out = curl_with_config(
            &[
                "-sS", "--max-time", "180", "--config", "-", "-X", "POST",
                "-H", "Content-Type: application/json", "--data-binary", &data_arg,
                "-w", "\n%{http_code}", &url,
            ],
            &auth_headers,
        )?;
        if !out.status.success() {
            last_err = format!("AI API curl failed: {}", String::from_utf8_lossy(&out.stderr).trim());
            if attempt == 0 {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            break;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let (body, status) = match stdout.rsplit_once('\n') {
            Some((b, c)) => (b, c.trim().parse::<u16>().unwrap_or(0)),
            None => (stdout.as_ref(), 0),
        };
        if matches!(status, 429 | 500..=599) && attempt == 0 {
            debug!("AI API HTTP {status}, retrying once...");
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        let _ = fs::remove_file(&req_path);
        return match cfg.api {
            AiApi::OpenAi => parse_openai_response(status, body),
            AiApi::Anthropic => parse_anthropic_response(status, body),
        };
    }
    let _ = fs::remove_file(&req_path);
    Err(last_err)
}

fn parse_openai_response(status: u16, body: &str) -> Result<AssistantReply, String> {
    let parsed: ChatCompletionResponse = serde_json::from_str(body)
        .map_err(|e| format!("parse OpenAI response (HTTP {status}): {e}\n{}", truncate_chars(body, 500)))?;
    if let Some(err) = parsed.error {
        return Err(format!("AI API error (HTTP {status}): {}", err.message));
    }
    if !(200..300).contains(&status) {
        return Err(format!("AI API returned HTTP {status}: {}", truncate_chars(body, 500)));
    }
    parsed.choices.into_iter().next().map(|c| c.message).ok_or_else(|| "AI API returned empty choices".into())
}

fn parse_anthropic_response(status: u16, body: &str) -> Result<AssistantReply, String> {
    let parsed: AnthropicResponse = serde_json::from_str(body)
        .map_err(|e| format!("parse Anthropic response (HTTP {status}): {e}\n{}", truncate_chars(body, 500)))?;
    if let Some(err) = parsed.error {
        return Err(format!("AI API error (HTTP {status}): {}", err.message));
    }
    if !(200..300).contains(&status) {
        return Err(format!("AI API returned HTTP {status}: {}", truncate_chars(body, 500)));
    }
    if parsed.stop_reason.as_deref() == Some("max_tokens") {
        return Err(format!("AI reply was cut off at {ANTHROPIC_MAX_TOKENS} tokens"));
    }
    let (mut texts, mut tool_calls) = (Vec::new(), Vec::new());
    for block in parsed.content {
        match block {
            AnthropicBlock::Text { text } if !text.is_empty() => texts.push(text),
            AnthropicBlock::ToolUse { id, name, input } => tool_calls.push(ToolCall {
                id,
                kind: "function".into(),
                function: ToolCallFunction {
                    name,
                    arguments: serde_json::to_string(&input).unwrap_or_else(|_| "{}".into()),
                },
            }),
            _ => {}
        }
    }
    Ok(AssistantReply {
        content: (!texts.is_empty()).then(|| texts.join("\n")),
        reasoning_content: None,
        tool_calls,
    })
}

fn tool_specs(include_search: bool) -> Vec<ToolSpec> {
    let mut tools = vec![
        ToolSpec::new(
            "read_file",
            "Read a text file in the repo (relative path), upstream source (`src/...`), or build logs (`logs/...`).",
            json!({ "type": "object", "required": ["path"], "properties": {
                "path": { "type": "string" },
                "start_line": { "type": "integer", "description": "1-based start line (default 1)" },
                "end_line": { "type": "integer", "description": "1-based inclusive end line (max 300 lines)" }
            }}),
        ),
        ToolSpec::new(
            "list_dir",
            "List entries in a repo directory (default `.`), `src/...`, or `logs`.",
            json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        ),
        ToolSpec::new(
            "edit_file",
            "Edit, create, or delete a file inside the allowed package/module paths.",
            json!({ "type": "object", "required": ["path"], "properties": {
                "path": { "type": "string" },
                "old_text": { "type": "string", "description": "Exact unique text to replace" },
                "new_text": { "type": "string", "description": "Replacement text (or full content with create=true)" },
                "create": { "type": "boolean" },
                "delete": { "type": "boolean" }
            }}),
        ),
        ToolSpec::new(
            "nix_build",
            "Build the target package (`package`) or a related flake check (`check:<name>`) inside the Nix sandbox.",
            json!({ "type": "object", "properties": { "target": { "type": "string", "description": "`package` (default) or `check:<name>`" } } }),
        ),
        ToolSpec::new(
            "web_fetch",
            "Read-only HTTP GET of a public URL (diffs, releases, commits, raw files, issues).",
            json!({ "type": "object", "required": ["url"], "properties": { "url": { "type": "string" } } }),
        ),
        ToolSpec::new(
            "trim_context",
            "Replace verbose tool output from an earlier turn with a concise summary.",
            json!({ "type": "object", "required": ["turn", "summary"], "properties": {
                "turn": { "type": "integer" },
                "summary": { "type": "string" }
            }}),
        ),
        ToolSpec::new(
            "finish",
            "End the session and report structured commit & PR metadata.",
            json!({ "type": "object", "properties": {
                "commit_title": { "type": "string", "description": "Nix-flavoured conventional commit title for AI edits" },
                "commit_body": { "type": "string" },
                "pr_description": { "type": "string", "description": "Concise markdown added below the PR opening line (module updates, links, BREAKING notices)" },
                "verifications": { "type": "array", "items": { "type": "string" }, "description": "Checks you did. Start an item with `- [ ] ` if you did not run it or it failed" },
                "needs_nixpkgs_bump": { "type": "string", "description": "Reason nixpkgs must be bumped (do not edit flake.lock)" }
            }}),
        ),
    ];
    if include_search {
        tools.insert(
            5,
            ToolSpec::new(
                "web_search",
                "Search the web via Brave Search API for upstream releases, issues, PRs, or Nixpkgs fixes.",
                json!({ "type": "object", "required": ["query"], "properties": {
                    "query": { "type": "string" },
                    "count": { "type": "integer", "description": "Number of results (1-10, default 5)" }
                }}),
            ),
        );
    }
    tools
}

// ---------------------------------------------------------------------------
// Temp session directory & small text helpers
// ---------------------------------------------------------------------------

struct SessionDir {
    path: PathBuf,
    logs_dir: PathBuf,
}

impl SessionDir {
    fn create() -> Result<Self, String> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| format!("system time: {e}"))?.as_nanos();
        let path = env::temp_dir().join(format!("bumpkin-ai-{}-{stamp}", std::process::id()));
        let logs_dir = path.join("logs");
        fs::create_dir_all(&logs_dir).map_err(|e| format!("create AI session dir {}: {e}", logs_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
        }
        Ok(Self { path, logs_dir })
    }
}

impl Drop for SessionDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_log_file(logs_dir: &Path, name: &str, content: &str) -> Result<String, String> {
    fs::write(logs_dir.join(name), content).map_err(|e| format!("write log `{name}`: {e}"))?;
    Ok(name.to_string())
}

/// The end of `text`: at most `max_lines` lines and `MAX_TOOL_BYTES` bytes.
fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(max_lines)..].join("\n");
    let mut start = tail.len().saturating_sub(MAX_TOOL_BYTES);
    while !tail.is_char_boundary(start) {
        start += 1;
    }
    if start == 0 && lines.len() <= max_lines {
        return tail;
    }
    format!("... (earlier output omitted; read full file in `logs/`) ...\n{}", &tail[start..])
}

fn truncate_chars(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...\n(truncated at {end} bytes)", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_repo() -> PathBuf {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = env::temp_dir().join(format!("bumpkin-ai-test-{}-{stamp}", std::process::id()));
        for sub in [
            "pkgs/gp/gpt-load",
            "pkgs/zu",
            "modules/nixos/services/gpt-load",
            "modules/tests/nixos/services/gpt-load",
            "modules/nixos/services/figcraft-server",
        ] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        fs::write(dir.join("flake.nix"), "{}").unwrap();
        fs::write(dir.join("flake.lock"), "{}").unwrap();
        fs::write(dir.join("pkgs/gp/gpt-load/package.nix"), "version = \"1.0\";").unwrap();
        fs::write(dir.join("pkgs/zu/zui.nix"), "version = \"1.0\";").unwrap();
        fs::write(dir.join("pkgs/zu/zui-other.nix"), "version = \"1.0\";").unwrap();
        fs::write(
            dir.join("modules/nixos/services/gpt-load/default.nix"),
            "package = lib.mkPackageOption tixpkgs \"gpt-load\" { };",
        )
        .unwrap();
        fs::write(
            dir.join("modules/tests/nixos/services/gpt-load/basic.nix"),
            "services.gpt-load.enable = true;",
        )
        .unwrap();
        fs::write(
            dir.join("modules/nixos/services/figcraft-server/default.nix"),
            "package = lib.mkPackageOption tixpkgs \"figcraft-server\" { };",
        )
        .unwrap();
        dir
    }

    #[test]
    fn scope_confines_writes_and_blocks_flake_lock_and_siblings() {
        let repo = temp_repo();
        let scope = discover_scope(&repo, "gpt-load", Some(&repo.join("pkgs/gp/gpt-load/package.nix"))).unwrap();
        assert!(scope.resolve_write("pkgs/gp/gpt-load/package.nix").is_ok());
        assert!(scope.resolve_write("pkgs/gp/gpt-load/fix.patch").is_ok());
        assert!(scope.resolve_write("modules/nixos/services/gpt-load/default.nix").is_ok());
        assert!(scope.resolve_write("modules/nixos/services/gpt-load/README.md").is_ok());
        assert!(scope.resolve_write("modules/tests/nixos/services/gpt-load/basic.nix").is_ok());

        for blocked in [
            "flake.lock",
            "flake.nix",
            ".git/config",
            "../outside.nix",
            "pkgs/zu/zui.nix",
            "modules/nixos/services/figcraft-server/default.nix",
        ] {
            assert!(scope.resolve_write(blocked).is_err(), "{blocked} should be rejected");
        }

        let zui_scope = discover_scope(&repo, "zui", Some(&repo.join("pkgs/zu/zui.nix"))).unwrap();
        assert!(zui_scope.resolve_write("pkgs/zu/zui.nix").is_ok());
        assert!(zui_scope.resolve_write("pkgs/zu/zui-other.nix").is_err());
        assert!(zui_scope.resolve_write("pkgs/zu/new.patch").is_err());

        let fig_scope = discover_scope(&repo, "figcraft", None).unwrap();
        assert!(fig_scope.related_modules.is_empty());
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn symlink_escape_is_rejected() {
        let repo = temp_repo();
        let outside = env::temp_dir().join(format!("bumpkin-outside-{}", std::process::id()));
        fs::write(&outside, "secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, repo.join("pkgs/gp/gpt-load/escape.nix")).unwrap();

        let scope = discover_scope(&repo, "gpt-load", Some(&repo.join("pkgs/gp/gpt-load/package.nix"))).unwrap();
        assert!(scope.resolve_write("pkgs/gp/gpt-load/escape.nix").is_err());
        let _ = fs::remove_file(&outside);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn ssrf_blocks_local_private_and_non_http_urls() {
        for blocked in [
            "file:///etc/passwd",
            "http://localhost:8080/x",
            "http://127.0.0.1/x",
            "http://10.0.0.1/x",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/tailscale",
            "http://[::1]/x",
            "https://user:pass@1.1.1.1/",
        ] {
            assert!(check_public_url(blocked).is_err(), "{blocked} should be blocked");
        }
        assert_eq!(check_public_url("https://1.1.1.1/test"), Ok(None));
        assert!(is_public_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
    }

    #[test]
    fn parses_openai_response_with_reasoning_content_and_tool_calls() {
        let json = r#"{"choices":[{"message":{"role":"assistant","content":null,"reasoning_content":"check package.nix","tool_calls":[{"id":"call_1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"package.nix\"}"}}]}}]}"#;
        let reply = parse_openai_response(200, json).unwrap();
        assert_eq!(reply.reasoning_content.as_deref(), Some("check package.nix"));
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].function.name, "read_file");
    }

    #[test]
    fn parses_anthropic_response_and_batches_tool_results() {
        let resp = r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Inspecting"},{"type":"tool_use","id":"toolu_1","name":"read_file","input":{"path":"package.nix"}}]}"#;
        let reply = parse_anthropic_response(200, resp).unwrap();
        assert_eq!(reply.content.as_deref(), Some("Inspecting"));
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "toolu_1");

        let msgs = vec![
            ChatMessage::text("system", "sys".into()),
            ChatMessage::text("user", "go".into()),
            ChatMessage { role: "assistant".into(), content: reply.content, tool_calls: Some(reply.tool_calls), ..Default::default() },
            ChatMessage::tool("toolu_1".into(), "out1".into()),
            ChatMessage::tool("toolu_2".into(), "out2".into()),
        ];
        let payload = build_anthropic_payload("claude-test", &msgs, &tool_specs(false));
        assert_eq!(payload["system"], "sys");
        let sent = payload["messages"].as_array().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[2]["role"], "user");
        assert_eq!(sent[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(sent[2]["content"][0]["type"], "tool_result");
    }

    #[test]
    fn resolves_api_protocol_and_endpoints_generically() {
        assert_eq!(resolve_api("auto", Some("https://api.example.com/v1"), false, false).unwrap(), AiApi::OpenAi);
        assert_eq!(resolve_api("auto", Some("https://api.anthropic.com/v1"), false, false).unwrap(), AiApi::Anthropic);
        assert_eq!(resolve_api("auto", Some("https://proxy.example.com/v1/messages"), false, false).unwrap(), AiApi::Anthropic);
        assert_eq!(resolve_api("auto", None, false, true).unwrap(), AiApi::Anthropic);
        assert_eq!(resolve_api("auto", None, true, false).unwrap(), AiApi::OpenAi);
        assert_eq!(resolve_api("anthropic", Some("https://proxy.example.com"), false, false).unwrap(), AiApi::Anthropic);
        assert_eq!(resolve_api("chat", None, false, false).unwrap(), AiApi::OpenAi);
        assert!(resolve_api("nope", None, false, false).is_err());

        assert_eq!(join_endpoint("https://api.example.com/v1/", "/chat/completions"), "https://api.example.com/v1/chat/completions");
        assert_eq!(join_endpoint("https://api.example.com/v1/chat/completions", "/chat/completions"), "https://api.example.com/v1/chat/completions");
        assert_eq!(join_endpoint("https://api.anthropic.com/v1", "/messages"), "https://api.anthropic.com/v1/messages");
        assert!(is_loopback_url("http://localhost:11434/v1"));
        assert!(is_loopback_url("http://127.0.0.1:8080/v1"));
        assert!(!is_loopback_url("https://api.example.com/v1"));
    }

    #[test]
    fn formats_brave_search_results() {
        let json = r#"{"web":{"results":[{"title":"Release v2.0","url":"https://github.com/a/b/releases","description":"Breaking changes"}]}}"#;
        let out = format_brave_results(json).unwrap();
        assert!(out.contains("Release v2.0") && out.contains("https://github.com/a/b/releases") && out.contains("Breaking changes"));
    }

    #[test]
    fn trim_context_compacts_only_target_turn_tool_messages() {
        let mut msgs = vec![
            ChatMessage::text("system", "sys".into()),
            ChatMessage::tool("c1".into(), "huge log".into()),
            ChatMessage::tool("c2".into(), "keep me".into()),
        ];
        let tags = vec![None, Some(1), Some(2)];
        let res = tool_trim_context(&mut msgs, &tags, &json!({ "turn": 1, "summary": "failed on cmake" })).unwrap();
        assert!(res.contains("Trimmed 1"));
        assert_eq!(msgs[1].content.as_deref(), Some("[trimmed turn 1]: failed on cmake"));
        assert_eq!(msgs[2].content.as_deref(), Some("keep me"));
    }

    #[test]
    fn nix_token_boundary_avoids_hyphenated_false_matches() {
        assert!(contains_nix_token(r#"mkPackageOption tixpkgs "gpt-load" {}"#, "gpt-load"));
        assert!(!contains_nix_token(r#"mkPackageOption tixpkgs "figcraft-server" {}"#, "figcraft"));
        assert!(contains_nix_token("pkgs.arcbrush", "arcbrush"));
    }

    #[test]
    fn import_lists_do_not_open_their_directory() {
        let repo = temp_repo();
        let imports = "{ imports = [ ./services/gpt-load ./services/figcraft-server ]; }";
        fs::write(repo.join("modules/nixos/default.nix"), imports).unwrap();
        fs::write(repo.join("pkgs/default.nix"), "{ inherit gpt-load; }").unwrap();
        for package_file in ["pkgs/gp/gpt-load/package.nix", "pkgs/default.nix"] {
            let scope = discover_scope(&repo, "gpt-load", Some(&repo.join(package_file))).unwrap();
            assert!(scope.resolve_write(package_file).is_ok());
            assert!(scope.resolve_write("modules/nixos/default.nix").is_ok());
            assert!(scope.resolve_write("modules/nixos/services/gpt-load/README.md").is_ok());
            assert!(scope.resolve_write("modules/nixos/services/figcraft-server/default.nix").is_err());
            assert!(scope.resolve_write("pkgs/zu/zui.nix").is_err());
        }
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn read_file_bounds_long_lines_and_reversed_ranges() {
        let repo = temp_repo();
        fs::write(repo.join("pkgs/zu/bundle.min.js"), "x".repeat(1_000_000)).unwrap();
        fs::write(repo.join("pkgs/zu/lines"), "line\n".repeat(20)).unwrap();
        let scope = discover_scope(&repo, "zui", None).unwrap();
        let read = |args: Value| tool_read_file(&scope, None, &repo, &args).unwrap();
        assert!(read(json!({ "path": "pkgs/zu/bundle.min.js" })).len() < MAX_TOOL_BYTES + 100);
        assert!(read(json!({ "path": "pkgs/zu/lines", "start_line": 10, "end_line": 5 })).contains("(lines 10-10 of 20)"));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn tail_lines_keeps_the_end_within_the_byte_limit() {
        assert_eq!(tail_lines("a\nb", 2), "a\nb");
        assert!(tail_lines("a\nb\nc", 2).ends_with("...\nb\nc"));
        let tail = tail_lines(&format!("{}error", "é".repeat(MAX_TOOL_BYTES)), 2);
        assert!(tail.ends_with("éerror") && tail.len() < MAX_TOOL_BYTES + 100);
    }

    #[test]
    fn incomplete_replies_are_errors() {
        assert!(tool_args(r#"{"commit_title":"fix(foo): trunc"#).is_err());
        assert_eq!(tool_args("").unwrap(), json!({}));
        let cut_off = r#"{"content":[{"type":"tool_use","id":"t","name":"finish","input":{}}],"stop_reason":"max_tokens"}"#;
        assert!(parse_anthropic_response(200, cut_off).is_err());
    }

    #[test]
    fn null_tool_calls_mean_none() {
        let json = r#"{"choices":[{"message":{"role":"assistant","content":"hi","tool_calls":null}}]}"#;
        assert!(parse_openai_response(200, json).unwrap().tool_calls.is_empty());
    }
}
