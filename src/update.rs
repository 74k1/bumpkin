use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::{self, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{Args, ai, forge, git, nix};

// Per-package outcomes; also the labels of the batch summary.
const NO_CHANGES: &str = "no changes";
const BUILD_OK: &str = "updated, build ok";
const BUILD_FAILED: &str = "updated, build failed";

/// Error prefix for packages the native updater cannot handle (as opposed to
/// an update that was attempted and failed); batch mode counts these as skipped.
const UNSUPPORTED: &str = "unsupported: ";

fn unsupported(reason: &str) -> String {
    format!("{UNSUPPORTED}{reason}; add an updateScript")
}

/// Per-machine blocklist from the BUMPKIN_SKIP env var (comma-separated).
pub fn env_skip() -> Vec<String> {
    env::var("BUMPKIN_SKIP")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn log_outcome(package: &str, outcome: &str) {
    if outcome == BUILD_FAILED {
        warn!("{package}: {outcome}");
    } else {
        info!("{package}: {outcome}");
    }
}

fn ensure_on_branch(branch: &str) -> Result<(), String> {
    if branch.is_empty() {
        return Err(
            "HEAD is detached (no current branch); commit mode needs a branch to return to - \
             check out a branch first"
                .to_string(),
        );
    }
    Ok(())
}

fn ensure_clean(root: &Path) -> Result<(), String> {
    if !git::clean(root)? {
        return Err(
            "working tree has uncommitted or untracked changes; commit/stash them before update"
                .to_string(),
        );
    }
    Ok(())
}

fn skip_build(a: &Args, package: &str) -> bool {
    a.no_build.iter().any(|s| s == "*" || s == package)
}

fn commit(root: &Path, paths: &[String], title: &str, body: &str, a: &Args) -> Result<(), String> {
    let config = [
        ("gpg.format", a.gpg_format.as_deref()),
        ("user.signingkey", a.signing_key.as_deref()),
    ];
    git::commit_paths(root, paths, title, body, a.signed, &config)
}

pub fn update_maintainer(
    root: &Path,
    maintainer: &str,
    a: &Args,
    ai_cfg: Option<&ai::AiConfig>,
) -> Result<(), String> {
    let main_branch = git::current_branch(root)?;
    if a.commit {
        ensure_on_branch(&main_branch)?;
        ensure_clean(root)?;
    }

    let packages: Vec<_> = nix::packages_by_maintainer(root, maintainer)?
        .into_iter()
        .filter(|p| !a.skip.contains(&p.attr_path))
        .collect();
    if packages.is_empty() {
        info!("No packages found for maintainer `{maintainer}`.");
        return Ok(());
    }

    // Ensure we're on the main branch and up to date at the start.
    if a.commit {
        git::checkout_branch(root, &main_branch)?;
        git::pull_ff_only(root)?;
    }

    let mut counts: HashMap<&str, usize> = HashMap::new();
    // Track which source files were already updated this run to avoid duplicate
    // PRs for packages that share the same .nix file (e.g. waterfox + waterfox-unwrapped).
    let mut updated_files: HashSet<PathBuf> = HashSet::new();
    for package in packages {
        let name = &package.attr_path;
        debug!("==> {name}");
        let label = if package.file.as_ref().is_some_and(|f| updated_files.contains(f)) {
            info!("{name}: skipped (source file already updated by a prior package)");
            "skipped"
        } else {
            let result = if a.commit {
                // Per-package branch flow: branch -> update -> build -> commit -> push -> cleanup.
                commit_update_one(root, &main_branch, name, a, ai_cfg)
            } else {
                // Temp worktree flow: no mutation of the checkout.
                worktree_update_one(root, name, a, ai_cfg)
            };
            if a.gc {
                nix::collect_garbage();
            }
            match result {
                Ok(outcome) => {
                    log_outcome(name, outcome);
                    if let Some(file) = package.file.filter(|_| outcome != NO_CHANGES) {
                        updated_files.insert(file);
                    }
                    outcome
                }
                Err(err) => match err.strip_prefix(UNSUPPORTED) {
                    Some(reason) => {
                        info!("{name}: skipped ({reason})");
                        "skipped"
                    }
                    None => {
                        error!("{name}: failed: {err}");
                        "failed"
                    }
                },
            }
        };
        *counts.entry(label).or_default() += 1;
    }

    // Return to the main branch.
    if a.commit {
        let _ = git::checkout_branch(root, &main_branch);
    }

    info!("--- summary ---");
    for label in [BUILD_OK, BUILD_FAILED, NO_CHANGES, "failed", "skipped"] {
        info!("{label}: {}", counts.get(label).copied().unwrap_or(0));
    }
    Ok(())
}

struct VerifyResult {
    build_ok: Option<bool>,
    build_log: String,
    check_results: Vec<(String, bool, String)>,
}

impl VerifyResult {
    fn failed(&self) -> bool {
        self.build_ok == Some(false) || self.check_results.iter().any(|(_, ok, _)| !*ok)
    }

    fn outcome_label(&self) -> &'static str {
        if self.failed() { BUILD_FAILED } else { BUILD_OK }
    }
}

fn run_related_checks(root: &Path, checks: &[String]) -> Vec<(String, bool, String)> {
    checks
        .iter()
        .map(|check| {
            debug!("running flake check `{check}`...");
            match nix::build_check_with_log(root, check, None) {
                Ok((ok, log)) => (check.clone(), ok, log),
                Err(err) => (check.clone(), false, err),
            }
        })
        .collect()
}

fn verify_package(
    root: &Path,
    package: &str,
    a: &Args,
    checks: &[String],
    capture_build: bool,
) -> Result<VerifyResult, String> {
    if skip_build(a, package) {
        info!("{package}: build skipped (no-build)");
        return Ok(VerifyResult {
            build_ok: None,
            build_log: String::new(),
            check_results: Vec::new(),
        });
    }
    let (ok, build_log) = if capture_build {
        nix::build_package_with_log(root, package, None)?
    } else {
        (nix::build_package(root, package)?, String::new())
    };
    let check_results = if ok && !checks.is_empty() {
        run_related_checks(root, checks)
    } else {
        Vec::new()
    };
    Ok(VerifyResult { build_ok: Some(ok), build_log, check_results })
}

fn post_bump_ai_phase(verify: &VerifyResult, diff: String) -> ai::AiPhase {
    if verify.failed() {
        let failed_checks = verify
            .check_results
            .iter()
            .filter(|(_, ok, _)| !*ok)
            .map(|(n, _, l)| (n.clone(), l.clone()))
            .collect();
        ai::AiPhase::RepairBuild { build_log: verify.build_log.clone(), diff, failed_checks }
    } else {
        let passed_checks = verify
            .check_results
            .iter()
            .filter(|(_, ok, _)| *ok)
            .map(|(n, _, _)| n.clone())
            .collect();
        ai::AiPhase::AuditBump { build_log: verify.build_log.clone(), diff, passed_checks }
    }
}

/// Tracked diff + changed/untracked path list, so newly created untracked files
/// (e.g. patch files) are detected alongside tracked edits.
fn worktree_snapshot(root: &Path) -> Result<(Vec<String>, String), String> {
    Ok((git::changed_paths(root)?, git::diff_text(root)?))
}

fn remote_branch_covers_bump(root: &Path, main_branch: &str, branch: &str, title: &str) -> bool {
    git::remote_branch_subjects(root, main_branch, branch)
        .iter()
        .any(|s| s == title)
}

fn remote_branch_covers_from_version(
    root: &Path,
    main_branch: &str,
    branch: &str,
    package: &str,
    old_version: &str,
) -> bool {
    let prefix = format!("feat({package}): {} -> ", shown(old_version));
    git::remote_branch_subjects(root, main_branch, branch)
        .iter()
        .any(|s| s.starts_with(&prefix))
}

fn ai_commit_body(outcome: &ai::AiOutcome) -> String {
    let mut parts = Vec::new();
    if let Some(body) = outcome.commit_body.as_deref().or(outcome.pr_description.as_deref()) {
        parts.push(body.trim().to_string());
    }
    if let Some(note) = outcome.needs_nixpkgs_bump.as_deref() {
        parts.push(format!("Needs nixpkgs bump: {}", note.trim()));
    }
    if !outcome.urls_consulted.is_empty() {
        parts.push(format!("References:\n{}", outcome.urls_consulted.join("\n")));
    }
    parts.join("\n\n")
}

fn log_ai_summary(package: &str, outcome: &ai::AiOutcome) {
    info!("{package}: AI finished ({} turn(s), {} build(s))", outcome.turns, outcome.builds);
    if !outcome.urls_consulted.is_empty() {
        debug!("{package}: AI consulted: {}", outcome.urls_consulted.join(", "));
    }
}

fn abandon_branch(root: &Path, main_branch: &str, branch: &str) -> Result<&'static str, String> {
    git::checkout_branch(root, main_branch)?;
    let _ = git::delete_branch(root, branch);
    Ok(NO_CHANGES)
}

/// Commit-mode: branch off main, update in-place, build, commit (plus an optional
/// second AI conventional commit on top), optionally push & PR.
fn commit_update_one(
    root: &Path,
    main_branch: &str,
    package: &str,
    a: &Args,
    ai_cfg: Option<&ai::AiConfig>,
) -> Result<&'static str, String> {
    git::checkout_branch(root, main_branch)?;
    let branch = format!("{}{package}", a.branch_prefix);
    // Remove any leftover branch from a previous run.
    let _ = git::delete_branch(root, &branch);
    git::create_branch(root, &branch)?;

    let before = nix::package_info(root, package)?;
    let update_res = run_update_script(root, package, &before, ai_cfg.is_some());

    let mut after: nix::PackageInfo;
    let mut verify: VerifyResult;
    let mut ai_outcome: Option<ai::AiOutcome> = None;
    let mut ai_edited = false;
    let mut cached_pr_body: Option<String> = None;

    match update_res {
        Ok(()) => {
            let changed_paths = git::changed_paths(root)?;
            if changed_paths.is_empty() {
                return abandon_branch(root, main_branch, &branch);
            }
            after = updated_info(root, package, &before)?;
            let bump_title = pr_title(package, &before, &after);
            if crate::verbose() {
                git::print_diff_stat(root)?;
            }

            let scope = match ai_cfg {
                Some(_) => Some(ai::discover_scope(
                    root,
                    package,
                    after.file.as_deref().or(before.file.as_deref()),
                )?),
                None => None,
            };
            let checks = scope.as_ref().map_or(&[][..], |s| s.related_checks.as_slice());
            verify = verify_package(root, package, a, checks, true)?;

            let need_ai = match ai_cfg.map(|c| c.mode) {
                Some(ai::AiMode::Always) => true,
                Some(ai::AiMode::OnFailure) => verify.failed(),
                None => false,
            };

            if need_ai
                && let Some(cfg) = ai_cfg
                && !cfg.force
                && remote_branch_covers_bump(root, main_branch, &branch, &bump_title)
            {
                info!(
                    "{package}: remote branch `{branch}` already covers `{bump_title}`; \
                     skipping AI (pass --ai-force to re-run)"
                );
                return abandon_branch(root, main_branch, &branch);
            }

            // Commit 1: Bumpkin's deterministic version/hash bump. When AI will
            // not run, compute the full PR body once and reuse it for the PR.
            let commit1_body = if need_ai {
                format!("Update `{package}` from `{}` to `{}`.", shown(&before.version), shown(&after.version))
            } else {
                let body = pr_body(
                    root,
                    package,
                    &before,
                    &after,
                    verify.build_ok,
                    &verify.build_log,
                    &PrExtras { ai: None, check_results: &verify.check_results },
                );
                cached_pr_body = Some(body.clone());
                body
            };
            commit(root, &changed_paths, &bump_title, &commit1_body, a)?;

            if need_ai
                && let (Some(cfg), Some(scope)) = (ai_cfg, scope.as_ref())
            {
                let bump_diff = git::head_diff_text(root).unwrap_or_default();
                let phase = post_bump_ai_phase(&verify, bump_diff);
                info!("{package}: running AI ({})...", cfg.model);
                match ai::run_session(cfg, root, package, &before, Some(&after), scope, phase) {
                    Ok(outcome) => {
                        log_ai_summary(package, &outcome);
                        let ai_paths = git::changed_paths(root)?;
                        if ai_paths.is_empty() {
                            ai_outcome = Some(outcome);
                        } else {
                            if let Err(err) = scope.verify_changed_paths(&ai_paths) {
                                let _ = git::discard_uncommitted(root);
                                return Err(err);
                            }
                            let edited = updated_info(root, package, &before).and_then(|info| {
                                Ok((info, verify_package(root, package, a, &scope.related_checks, true)?))
                            });
                            let rejected = match edited {
                                Ok((_, result)) if result.failed() && !verify.failed() => {
                                    Some("a build or check that passed now fails".to_string())
                                }
                                Ok((info, result)) => {
                                    (after, verify) = (info, result);
                                    None
                                }
                                Err(err) => Some(err),
                            };
                            if let Some(reason) = rejected {
                                warn!("{package}: discarding the AI edits: {reason}");
                                git::discard_uncommitted(root)?;
                            } else {
                                if crate::verbose() {
                                    git::print_diff_stat(root)?;
                                }
                                // Commit 2: AI modifications on top in nix-flavoured conventional commits.
                                let ai_title = ai::normalize_commit_title(
                                    outcome.commit_title.as_deref(),
                                    package,
                                    shown(&after.version),
                                );
                                commit(root, &ai_paths, &ai_title, &ai_commit_body(&outcome), a)?;
                                ai_edited = true;
                                ai_outcome = Some(outcome);
                            }
                        }
                    }
                    Err(err) => {
                        warn!("{package}: AI session failed: {err}");
                        let _ = git::discard_uncommitted(root);
                    }
                }
            }
        }
        Err(err) => {
            let Some(cfg) = ai_cfg else {
                return Err(err);
            };
            if !cfg.force
                && remote_branch_covers_from_version(root, main_branch, &branch, package, &before.version)
            {
                info!(
                    "{package}: remote branch `{branch}` already covers an update from `{}`; \
                     skipping AI (pass --ai-force to re-run)",
                    shown(&before.version)
                );
                return abandon_branch(root, main_branch, &branch);
            }

            let scope = ai::discover_scope(root, package, before.file.as_deref())?;
            let partial_diff = git::diff_text(root).unwrap_or_default();
            info!("{package}: deterministic updater failed; running AI ({})...", cfg.model);
            let outcome = ai::run_session(
                cfg,
                root,
                package,
                &before,
                None,
                &scope,
                ai::AiPhase::RepairUpdate { error: err, diff: partial_diff },
            )?;
            log_ai_summary(package, &outcome);

            let ai_paths = git::changed_paths(root)?;
            if ai_paths.is_empty() {
                if let Some(note) = outcome.needs_nixpkgs_bump.as_deref() {
                    warn!("{package}: needs nixpkgs bump: {note}");
                }
                return abandon_branch(root, main_branch, &branch);
            }
            if let Err(scope_err) = scope.verify_changed_paths(&ai_paths) {
                let _ = git::discard_uncommitted(root);
                return Err(scope_err);
            }
            after = updated_info(root, package, &before)?;
            if crate::verbose() {
                git::print_diff_stat(root)?;
            }
            verify = verify_package(root, package, a, &scope.related_checks, true)?;
            ai_outcome = Some(outcome);
            let title = pr_title(package, &before, &after);
            let body = pr_body(
                root,
                package,
                &before,
                &after,
                verify.build_ok,
                &verify.build_log,
                &PrExtras { ai: ai_outcome.as_ref(), check_results: &verify.check_results },
            );
            commit(root, &ai_paths, &title, &body, a)?;
            cached_pr_body = Some(body);
            ai_edited = true;
        }
    }

    let title = pr_title(package, &before, &after);
    let body = cached_pr_body.unwrap_or_else(|| {
        pr_body(
            root,
            package,
            &before,
            &after,
            verify.build_ok,
            &verify.build_log,
            &PrExtras { ai: ai_outcome.as_ref(), check_results: &verify.check_results },
        )
    });

    // Skip the force-push when the remote branch already has this exact
    // content, so an open PR is not churned on every run.
    let pushed = a.push
        && (git::matches_remote(root, &branch)
            || git::push_branch(root, &branch)
                .map_err(|err| warn!("{package}: push failed: {err}"))
                .is_ok());
    if pushed && a.pr {
        let forge = git::remote_url(root).and_then(|remote| {
            let token = env::var("GITHUB_TOKEN").ok();
            forge::resolve(&a.forge, a.forge_api_url.as_deref(), token.as_deref(), &remote)
        });
        let pr = forge.as_ref().map_err(String::clone).and_then(|forge| {
            forge.create_pr(root, &branch, main_branch, &title, &body)
        });
        match pr {
            Ok(url) => {
                info!("{package}: PR created: {url}");
                if a.merge {
                    if ai_edited {
                        info!("{package}: skipping --merge because AI modified files");
                    } else {
                        match forge.and_then(|forge| forge.merge_pr(&url)) {
                            Ok(()) => info!("{package}: PR merged or scheduled to merge"),
                            Err(err) => warn!("{package}: PR merge failed: {err}"),
                        }
                    }
                }
            }
            Err(err) if err.contains("already exists") => {
                info!("{package}: PR already exists, branch is up to date")
            }
            Err(err) => warn!("{package}: PR creation failed: {err}"),
        }
    }

    // Return to main. Only drop the per-package branch once its commit is
    // durably stored on the remote; otherwise keep it so the commit survives.
    git::checkout_branch(root, main_branch)?;
    if pushed {
        let _ = git::delete_branch(root, &branch);
    } else if a.push {
        warn!("{package}: keeping branch {branch} (commit not on remote)");
    } else {
        info!("{package}: committed on branch {branch}");
    }
    Ok(verify.outcome_label())
}

struct DirUpdate {
    before: nix::PackageInfo,
    after: nix::PackageInfo,
    verify: VerifyResult,
    ai_outcome: Option<ai::AiOutcome>,
    ai_edited: bool,
}

/// Shared non-commit update + optional AI repair/audit pipeline (used by both
/// dry-run worktrees and single-package in-place updates).
fn update_in_dir(
    root: &Path,
    package: &str,
    a: &Args,
    ai_cfg: Option<&ai::AiConfig>,
) -> Result<Option<DirUpdate>, String> {
    let before = nix::package_info(root, package)?;
    match run_update_script(root, package, &before, ai_cfg.is_some()) {
        Ok(()) => {
            if git::clean(root)? {
                return Ok(None);
            }
            let mut after = updated_info(root, package, &before)?;
            let scope = match ai_cfg {
                Some(_) => Some(ai::discover_scope(
                    root,
                    package,
                    after.file.as_deref().or(before.file.as_deref()),
                )?),
                None => None,
            };
            let checks = scope.as_ref().map_or(&[][..], |s| s.related_checks.as_slice());
            let mut verify = verify_package(root, package, a, checks, ai_cfg.is_some())?;
            let mut ai_outcome = None;
            let mut ai_edited = false;

            if let (Some(cfg), Some(scope)) = (ai_cfg, scope.as_ref())
                && (cfg.mode == ai::AiMode::Always || verify.failed())
            {
                let before_ai = worktree_snapshot(root)?;
                info!("{package}: running AI ({})...", cfg.model);
                let phase = post_bump_ai_phase(&verify, before_ai.1.clone());
                let outcome =
                    ai::run_session(cfg, root, package, &before, Some(&after), scope, phase)?;
                log_ai_summary(package, &outcome);
                if let Some(note) = outcome.needs_nixpkgs_bump.as_deref() {
                    warn!("{package}: needs nixpkgs bump: {note}");
                }
                let after_ai = worktree_snapshot(root)?;
                scope.verify_changed_paths(&after_ai.0)?;
                ai_edited = after_ai != before_ai;
                if ai_edited {
                    after = updated_info(root, package, &before)?;
                    verify = verify_package(root, package, a, &scope.related_checks, true)?;
                }
                ai_outcome = Some(outcome);
            }
            Ok(Some(DirUpdate { before, after, verify, ai_outcome, ai_edited }))
        }
        Err(err) => {
            let Some(cfg) = ai_cfg else {
                return Err(err);
            };
            let scope = ai::discover_scope(root, package, before.file.as_deref())?;
            let partial_diff = git::diff_text(root).unwrap_or_default();
            info!("{package}: deterministic updater failed; running AI ({})...", cfg.model);
            let outcome = ai::run_session(
                cfg,
                root,
                package,
                &before,
                None,
                &scope,
                ai::AiPhase::RepairUpdate { error: err, diff: partial_diff },
            )?;
            log_ai_summary(package, &outcome);
            let changed = git::changed_paths(root)?;
            if changed.is_empty() {
                if let Some(note) = outcome.needs_nixpkgs_bump.as_deref() {
                    warn!("{package}: needs nixpkgs bump: {note}");
                }
                return Ok(None);
            }
            scope.verify_changed_paths(&changed)?;
            let after = updated_info(root, package, &before)?;
            let verify = verify_package(root, package, a, &scope.related_checks, true)?;
            Ok(Some(DirUpdate {
                before,
                after,
                verify,
                ai_outcome: Some(outcome),
                ai_edited: true,
            }))
        }
    }
}

/// Update and build in a temp worktree, leaving the checkout untouched.
fn worktree_update_one(
    root: &Path,
    package: &str,
    a: &Args,
    ai_cfg: Option<&ai::AiConfig>,
) -> Result<&'static str, String> {
    let worktree = TempWorktree::create(root)?;
    let wt = worktree.path();
    let Some(res) = update_in_dir(wt, package, a, ai_cfg)? else {
        return Ok(NO_CHANGES);
    };
    // git writes the diff straight to stdout, so gate it on the log level.
    if crate::verbose() {
        git::print_diff_stat(wt)?;
        git::print_diff(wt)?;
    }
    Ok(res.verify.outcome_label())
}

/// Single package: with `--commit` the per-package branch flow (same as batch
/// mode); without it, update in place and print the PR text.
pub fn update_package(
    root: &Path,
    package: &str,
    a: &Args,
    ai_cfg: Option<&ai::AiConfig>,
) -> Result<(), String> {
    ensure_clean(root)?;

    if a.commit {
        let main_branch = git::current_branch(root)?;
        ensure_on_branch(&main_branch)?;
        let result = commit_update_one(root, &main_branch, package, a, ai_cfg);
        let _ = git::checkout_branch(root, &main_branch);
        log_outcome(package, result?);
        return Ok(());
    }

    let Some(res) = update_in_dir(root, package, a, ai_cfg)? else {
        info!("{package}: {NO_CHANGES}");
        return Ok(());
    };
    info!("--- suggested PR title ---\n{}", pr_title(package, &res.before, &res.after));
    if res.ai_edited && let Some(outcome) = res.ai_outcome.as_ref() {
        info!(
            "--- suggested AI commit title ---\n{}",
            ai::normalize_commit_title(outcome.commit_title.as_deref(), package, shown(&res.after.version))
        );
    }
    git::print_diff_stat(root)?;

    let body = pr_body(
        root,
        package,
        &res.before,
        &res.after,
        res.verify.build_ok,
        &res.verify.build_log,
        &PrExtras { ai: res.ai_outcome.as_ref(), check_results: &res.verify.check_results },
    );
    info!("--- suggested PR body ---\n{body}");
    if res.verify.failed() {
        return Err("build/checks failed; leaving changes in working tree".to_string());
    }
    info!("Changes left in the working tree. Re-run with --commit for a commit on a branch.");
    Ok(())
}

fn dir_is_writable(dir: &Path) -> bool {
    // Mode-bit checks lie for group-writable dirs like /nix/store (1775).
    // Probe with an actual create, which respects the effective uid.
    let probe = dir.join(".bumpkin-write-probe");
    let created = fs::OpenOptions::new().write(true).create_new(true).open(&probe);
    created.is_ok() && fs::remove_file(&probe).is_ok()
}

/// Pure-flake evaluation flattens bare-path updateScripts (e.g. `./update.sh`)
/// into a single read-only store file named after the source tree, so scripts
/// that write next to themselves fail. If the checkout's package directory
/// contains a file with identical content, return that copy - writable
/// directory, same script. This mirrors how nixpkgs' update.py runs scripts
/// from the checkout rather than the store.
fn writable_script_copy(package_file: Option<&Path>, store_script: &Path) -> Option<PathBuf> {
    if !store_script.is_file() || dir_is_writable(store_script.parent()?) {
        return None;
    }
    let store_bytes = fs::read(store_script).ok()?;
    let entries = fs::read_dir(package_file?.parent()?).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || path.extension().is_some_and(|ext| ext == "nix") {
            continue;
        }
        if fs::read(&path).is_ok_and(|bytes| bytes == store_bytes) {
            return Some(path);
        }
    }
    None
}

fn update_script_status(command: &mut Command, timeout: Duration) -> io::Result<ExitStatus> {
    let mut child = command.process_group(0).spawn()?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }

    // A negative PID targets the script's entire group, not just its shell.
    let group = format!("-{}", child.id());
    if !Command::new("kill").args(["-KILL", &group]).status().is_ok_and(|s| s.success()) {
        warn!("could not stop process group {group}, stopping only the updateScript");
        child.kill()?;
    }
    child.wait()?;
    Err(io::Error::new(io::ErrorKind::TimedOut, format!("updateScript timed out after {timeout:?}")))
}

/// Run the package's updateScript, or the native updater when it has none.
fn run_update_script(
    root: &Path,
    package: &str,
    info: &nix::PackageInfo,
    capture_output: bool,
) -> Result<(), String> {
    debug!("{package}: trying updateScript...");
    match nix::build_update_script(root, package) {
        Ok(script_out) => {
            let script = find_executable_in_output(Path::new(&script_out))?;
            let script = writable_script_copy(info.file.as_deref(), &script).unwrap_or(script);
            // Same environment as nixpkgs' `maintainers/scripts/update.py`
            // (nix-update reads the attr path from it).
            let env = [
                ("UPDATE_NIX_ATTR_PATH", package),
                ("UPDATE_NIX_NAME", &info.name),
                ("UPDATE_NIX_PNAME", &info.pname),
                ("UPDATE_NIX_OLD_VERSION", &info.version),
            ];
            let mut command = Command::new(&script);
            command
                .current_dir(root)
                .envs(env.into_iter().filter(|(_, value)| !value.is_empty()));

            let capture_path = if capture_output {
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let path = env::temp_dir()
                    .join(format!("bumpkin-upscript-{}-{stamp}.log", std::process::id()));
                let file = fs::File::create(&path)
                    .map_err(|e| format!("create updateScript log {}: {e}", path.display()))?;
                let file_err = file
                    .try_clone()
                    .map_err(|e| format!("clone updateScript log handle: {e}"))?;
                command.stdout(Stdio::from(file)).stderr(Stdio::from(file_err));
                Some(path)
            } else {
                None
            };

            let status_res = update_script_status(&mut command, Duration::from_secs(30 * 60));
            let captured = capture_path
                .as_ref()
                .map(|p| {
                    let text = fs::read_to_string(p).unwrap_or_default();
                    let _ = fs::remove_file(p);
                    text
                })
                .unwrap_or_default();
            if crate::verbose() && !captured.is_empty() {
                eprint!("{captured}");
            }

            let status = status_res.map_err(|e| format!("run {}: {e}", script.display()))?;
            // No native fallback here: a broken updateScript should surface,
            // not be papered over by a different update path.
            if status.success() {
                Ok(())
            } else if captured.trim().is_empty() {
                Err(format!(
                    "updateScript {} exited with {status}; native updater not attempted",
                    script.display()
                ))
            } else {
                Err(format!(
                    "updateScript {} exited with {status}; native updater not attempted\n{captured}",
                    script.display()
                ))
            }
        }
        Err(err) => {
            debug!("{package}: no runnable updateScript:\n{err}");
            native_fetcher_update(root, package, info)
        }
    }
}

/// Native fetcher update, driven by Nix instead of per-forge implementations:
///
/// 1. `nix eval` the package's `src` to find where the source actually lives
///    (`gitRepoUrl` / `urls`) - no .nix text scraping for the source location.
/// 2. `git ls-remote --tags` against that URL works for any git host
///    (GitHub, GitLab, sourcehut, Codeberg, Gitea, ...).
/// 3. Rewrite the version, set the src + dependency hashes to the fake hash,
///    and let `nix build` report the real ones - Nix runs the fetcher itself,
///    so this supports every fetcher without bot-side prefetch logic.
/// 4. The host cannot run the fetchers of other systems, so download their
///    sources (per-system hashes of binary releases) to hash them.
fn native_fetcher_update(root: &Path, package: &str, info: &nix::PackageInfo) -> Result<(), String> {
    debug!("{package}: trying native fetcher...");
    let Some(file) = info.file.as_deref() else {
        return Err(unsupported("no package file (meta.position) inside the flake"));
    };
    let original = fs::read_to_string(file).map_err(|e| format!("read {}: {e}", file.display()))?;
    let Some(old_version) = extract_assignment(&original, "version") else {
        return Err(unsupported("could not find a version assignment"));
    };

    // The src must be derived from the version (rev/tag/url referencing
    // ${version}); otherwise bumping the version would not change the source.
    // Look in the src fetcher first so an unrelated url (patches, etc.) can't
    // win; fall back to the whole file for src attrs bound elsewhere.
    let Some(prefix) = version_linked_prefix(src_scope(&original), &old_version)
        .or_else(|| version_linked_prefix(&original, &old_version))
    else {
        return Err(unsupported(
            "src is not version-linked (no rev/tag/url containing ${version})",
        ));
    };
    let Some(git_url) = git_url_from_src(&info.git_repo_url, &info.urls) else {
        return Err(unsupported("could not derive a git URL from the evaluated src"));
    };

    debug!("{package}: listing tags on {git_url}");
    let tags = ls_remote_tags(&git_url)?;
    let latest = best_version(&tags, &prefix, &old_version);
    if latest == old_version {
        debug!("{package}: already at latest version {latest}");
        return Ok(());
    }
    debug!("{package}: {old_version} -> {latest}");

    // The src hashes are found by their evaluated values, so a table of
    // per-system hashes works as well as a literal in the fetcher. Systems
    // that share the current system's src are refreshed with it.
    let other_srcs = validate_system_srcs(
        &original,
        &info.src_hash,
        &info.src_flat_url,
        nix::other_system_srcs(root, package)?,
    )?;

    let old_version_assignment = format!("version = \"{old_version}\";");
    if !original.contains(&old_version_assignment) {
        return Err("could not replace version assignment safely".to_string());
    }
    let mut bumped = original.replacen(
        &old_version_assignment,
        &format!("version = \"{latest}\";"),
        1,
    );

    // Keep rev/tag in sync when it is a literal (not a template or
    // bare variable reference).  Only rewrite when the old value equals
    // `prefix + old_version`.
    for key in ["rev", "tag"] {
        let Some(value) = extract_assignment(src_scope(&bumped), key) else {
            continue;
        };
        if value == format!("{prefix}{old_version}") {
            let old_assignment = format!("{key} = \"{value}\";");
            let new_assignment = format!("{key} = \"{prefix}{latest}\";");
            let (start, end) = src_block_range(&bumped).unwrap_or((0, bumped.len()));
            let scope = bumped[start..end].replacen(&old_assignment, &new_assignment, 1);
            bumped.replace_range(start..end, &scope);
        }
    }

    // Resolve the host src hash before faking dependency hashes so repeated
    // literals for systems sharing the host's src are all refreshed in one
    // build without confusing `refresh_fake_hashes`. Restore the original file
    // if any post-write step fails so in-place updates stay consistent.
    with_file_rollback(file, &original, || {
        let new_src_hash = resolve_src_hash(root, package, file, &bumped, &info.src_hash)?;
        let text = replace_hash_in_scope(&bumped, &info.src_hash, &new_src_hash)?;
        let with_fake_deps = replace_dep_hashes_with_fake(&text);
        fs::write(file, &with_fake_deps).map_err(|e| format!("write {}: {e}", file.display()))?;
        if with_fake_deps != text {
            refresh_fake_hashes(root, package, file)?;
        }
        refresh_other_src_hashes(root, package, file, &other_srcs)
    })
}

/// Run `action`; if it fails, restore `file` to `original` so in-place updates
/// do not leave half-updated versions or stale per-system hashes behind.
fn with_file_rollback(
    file: &Path,
    original: &str,
    action: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let result = action();
    if result.is_err()
        && let Err(restore_err) = fs::write(file, original)
    {
        warn!("failed to restore {} after error: {restore_err}", file.display());
    }
    result
}

/// Check that every available system's src hash is present in the package file,
/// that no two systems share an old hash while pointing to different URLs, and
/// that systems with hashes different from the host's are single-file downloads.
/// Returns those other systems (ones sharing the host's hash are refreshed with it).
fn validate_system_srcs(
    text: &str,
    host_hash: &str,
    host_flat_url: &str,
    other_srcs: Vec<nix::SystemSrc>,
) -> Result<Vec<nix::SystemSrc>, String> {
    if std::iter::once(host_hash)
        .chain(other_srcs.iter().map(|src| src.hash.as_str()))
        .any(|hash| hash.is_empty() || !text.contains(&format!("\"{hash}\"")))
    {
        return Err(unsupported("src hash not found in the package file"));
    }
    let mut url_by_hash: HashMap<&str, &str> = HashMap::from([(host_hash, host_flat_url)]);
    for src in &other_srcs {
        if let Some(&prev_url) = url_by_hash.get(src.hash.as_str()) {
            if prev_url != src.url {
                return Err(unsupported(
                    "multiple systems share a src hash with different URLs",
                ));
            }
        } else {
            url_by_hash.insert(&src.hash, &src.url);
        }
    }
    let other_srcs: Vec<nix::SystemSrc> =
        other_srcs.into_iter().filter(|src| src.hash != host_hash).collect();
    if other_srcs.iter().any(|src| src.url.is_empty()) {
        return Err(unsupported("src of another system is not a single-file download"));
    }
    Ok(other_srcs)
}

/// Build once with `old_hash` replaced by `FAKE_HASH` so Nix reports the real
/// hash of the updated host source.
fn resolve_src_hash(
    root: &Path,
    package: &str,
    file: &Path,
    bumped: &str,
    old_hash: &str,
) -> Result<String, String> {
    let faked = replace_hash_in_scope(bumped, old_hash, FAKE_HASH)?;
    fs::write(file, faked).map_err(|e| format!("write {}: {e}", file.display()))?;
    debug!("{package}: building to compute src hash...");
    let (built, log) = nix::build_package_with_log(root, package, None)?;
    extract_wanted_hashes(&log).into_iter().next().ok_or_else(|| {
        if built {
            "build did not report a hash mismatch for the fake src hash".to_string()
        } else {
            format!("could not extract wanted hash from build output\n{log}")
        }
    })
}

/// The well-known fake hash accepted by all Nix fetchers.
const FAKE_HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

/// Repeatedly build the package, replacing fake hashes with the hashes Nix
/// reports it wanted. Nix typically reports one fixed-output mismatch per
/// build (later fetches depend on earlier ones), so loop until none remain.
fn refresh_fake_hashes(root: &Path, package: &str, file: &Path) -> Result<(), String> {
    loop {
        let mut text =
            fs::read_to_string(file).map_err(|e| format!("read {}: {e}", file.display()))?;
        let remaining = text.matches(FAKE_HASH).count();
        if remaining == 0 {
            return Ok(());
        }
        debug!("{package}: building to compute {remaining} remaining hash(es)...");
        let (built, log) = nix::build_package_with_log(root, package, None)?;
        let wanted = extract_wanted_hashes(&log);
        if wanted.is_empty() {
            return Err(if built {
                "build did not report a hash mismatch for the remaining fake hash(es)".to_string()
            } else {
                format!("could not extract wanted hash from build output\n{log}")
            });
        }
        for hash in &wanted {
            text = text.replacen(FAKE_HASH, hash, 1);
        }
        fs::write(file, &text).map_err(|e| format!("write {}: {e}", file.display()))?;
    }
}

/// Match each pre-update other-system src to its post-update download URL,
/// deduplicated by old hash so systems sharing a source are prefetched once.
fn plan_other_src_updates<'a>(
    before: &'a [nix::SystemSrc],
    after: &'a [nix::SystemSrc],
) -> Result<Vec<(&'a str, &'a str, &'a str)>, String> {
    let mut plan: Vec<(&str, &str, &str)> = Vec::new();
    let mut url_by_old_hash: HashMap<&str, &str> = HashMap::new();
    for old in before {
        let new = after
            .iter()
            .find(|src| src.system == old.system && !src.url.is_empty())
            .ok_or_else(|| format!("no single-file src for {} after the update", old.system))?;
        if let Some(&prev_url) = url_by_old_hash.get(old.hash.as_str()) {
            if prev_url != new.url {
                return Err(format!(
                    "systems sharing src hash {} diverged to different URLs after the update",
                    old.hash
                ));
            }
            continue;
        }
        url_by_old_hash.insert(&old.hash, &new.url);
        plan.push((&old.system, &old.hash, &new.url));
    }
    Ok(plan)
}

/// Nix reports only the hashes of what the current system fetches, so the
/// updated sources of the other systems are downloaded to hash them.
fn refresh_other_src_hashes(
    root: &Path,
    package: &str,
    file: &Path,
    before: &[nix::SystemSrc],
) -> Result<(), String> {
    if before.is_empty() {
        return Ok(());
    }
    let after = nix::other_system_srcs(root, package)?;
    let plan = plan_other_src_updates(before, &after)?;
    let mut text = fs::read_to_string(file).map_err(|e| format!("read {}: {e}", file.display()))?;
    for (system, old_hash, new_url) in plan {
        debug!("{package}: downloading the {system} src to hash it");
        text = replace_hash_in_scope(&text, old_hash, &nix::prefetch_file(new_url)?)?;
    }
    fs::write(file, text).map_err(|e| format!("write {}: {e}", file.display()))
}

/// Find the tag prefix from the first rev/tag/url assignment that references
/// the version, e.g. `rev = "v${version}"` -> "v",
/// `url = ".../releases/download/app-${version}/x.tar.gz"` -> "app-".
fn version_linked_prefix(text: &str, old_version: &str) -> Option<String> {
    for key in ["rev", "tag", "url"] {
        let Some(template) = extract_assignment(text, key) else {
            continue;
        };
        // Template-linked: ${version} or ${finalAttrs.version} placeholder.
        for placeholder in ["${version}", "${finalAttrs.version}"] {
            if let Some((before, _)) = template.split_once(placeholder) {
                let prefix = before.rsplit(['/', '=']).next().unwrap_or(before);
                return Some(prefix.to_string());
            }
        }
        // Bare variable reference: rev = version; or rev = finalAttrs.version;
        if template == "version" || template == "finalAttrs.version" {
            return Some(String::new());
        }
        // Literal rev/tag: the value ends with the current version (e.g.
        // "v1.2.3" with version "1.2.3" -> prefix "v").
        if let Some(prefix) = template.strip_suffix(old_version) {
            return Some(prefix.to_string());
        }
    }
    None
}

/// Pick the git URL for tag discovery from the evaluated src info.
fn git_url_from_src(git_repo_url: &str, urls: &[String]) -> Option<String> {
    if !git_repo_url.is_empty() {
        return Some(git_repo_url.to_string());
    }
    urls.iter().find_map(|url| git_url_from_archive_url(url))
}

/// Map a resolved source/archive URL to the git repository URL it came from.
fn git_url_from_archive_url(url: &str) -> Option<String> {
    let url = url.strip_prefix("git+").unwrap_or(url);
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/')?;

    // GitLab API archive: https://host/api/v4/projects/owner%2Frepo/repository/archive...
    if let Some(p) = path.strip_prefix("api/v4/projects/") {
        let project = p.split('/').next()?;
        let project = project.replace("%2F", "/").replace("%2f", "/");
        return Some(format!("https://{host}/{project}.git"));
    }

    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() < 2 || segments[0].is_empty() || segments[1].is_empty() {
        return None;
    }
    let owner = segments[0];
    let repo = segments[1].trim_end_matches(".git");

    // sourcehut keeps the ~ in the owner and dislikes a .git suffix.
    if host == "git.sr.ht" {
        return Some(format!("https://git.sr.ht/{owner}/{repo}"));
    }
    // A plain repo URL (e.g. from fetchgit) - but not a two-segment tarball URL.
    if segments.len() == 2 {
        let is_archive = [".tar.gz", ".tgz", ".tar.xz", ".tar.bz2", ".tar.zst", ".zip"]
            .iter()
            .any(|ext| segments[1].ends_with(ext));
        if is_archive {
            return None;
        }
        return Some(format!("https://{host}/{owner}/{repo}.git"));
    }
    // Forge archive/release layouts:
    //   GitHub:         /owner/repo/archive/..., /owner/repo/releases/download/...
    //   GitLab web:     /owner/repo/-/archive/...
    //   Gitea/Codeberg: /owner/repo/archive/...
    //   Bitbucket:      /owner/repo/get/...
    match segments[2] {
        "archive" | "releases" | "get" | "-" => Some(format!("https://{host}/{owner}/{repo}.git")),
        _ => None,
    }
}

/// List tag names on any git remote. Works for every git host, which is why
/// there are no per-forge tag API clients here.
fn ls_remote_tags(url: &str) -> Result<Vec<String>, String> {
    let out = Command::new("git")
        .args(["ls-remote", "--tags", "--refs", url])
        .output()
        .map_err(|e| format!("git ls-remote {url}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git ls-remote {url}: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split('\t').nth(1))
        .filter_map(|r| r.strip_prefix("refs/tags/"))
        .map(str::to_string)
        .collect())
}

/// Highest numeric version among tags matching the prefix; falls back to
/// `current` when nothing newer is found. Non-numeric tags (rc, beta, ...)
/// are skipped.
fn best_version(tags: &[String], prefix: &str, current: &str) -> String {
    let mut best = current.to_string();
    for tag in tags {
        let Some(version) = tag.strip_prefix(prefix) else {
            continue;
        };
        if parse_version(version).is_some() && version_gt(version, &best) {
            best = version.to_string();
        }
    }
    best
}

fn find_executable_in_output(out: &Path) -> Result<PathBuf, String> {
    let bin = out.join("bin");
    if bin.is_dir() {
        for entry in fs::read_dir(&bin).map_err(|e| format!("read {}: {e}", bin.display()))? {
            let path = entry.map_err(|e| format!("read bin entry: {e}"))?.path();
            if path.is_file() {
                return Ok(path);
            }
        }
    }
    if out.is_file() {
        return Ok(out.to_path_buf());
    }
    Err(format!("could not find executable in {}", out.display()))
}

/// Byte offset just past the first `name = ` that starts at an attribute
/// boundary, so e.g. `rev` does not match `prev`.
fn assignment_value_start(text: &str, name: &str) -> Option<usize> {
    let needle = format!("{name} = ");
    let mut from = 0;
    while let Some(pos) = text[from..].find(&needle) {
        let abs = from + pos;
        let at_boundary = abs == 0
            || !matches!(
                text.as_bytes()[abs - 1],
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b'\''
            );
        if at_boundary {
            return Some(abs + needle.len());
        }
        from = abs + needle.len();
    }
    None
}

/// Extract the value of a `name = "value";` assignment.
fn extract_assignment(text: &str, name: &str) -> Option<String> {
    let start = assignment_value_start(text, name)?;
    let rest = &text[start..];
    let after = rest.trim_start();
    let leading_ws = rest.len() - after.len();
    if after.starts_with('"') {
        // Quoted string assignment: name = "..."
        let inner_start = start + leading_ws + 1;
        let end = text[inner_start..].find('"')?;
        return Some(text[inner_start..inner_start + end].to_string());
    }
    // Bare variable reference: name = ident;
    // Match a single Nix identifier (letters, digits, dots, underscores).
    for (i, c) in after.char_indices() {
        if !matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '.') {
            return Some(after[..i].to_string());
        }
    }
    Some(after.to_string())
}

/// Byte range of the `{ ... }` argument of `src = fetcher { ... }`, so lookups
/// of rev/tag/url/hash do not pick up patches or other fetchers in the file.
/// `None` when src is not a fetcher call with an inline attrset.
fn src_block_range(text: &str) -> Option<(usize, usize)> {
    let start = assignment_value_start(text, "src")?;
    let open = start + text[start..].find('{')?;
    if text[start..open].contains(';') {
        return None;
    }
    let mut depth = 0usize;
    for (i, ch) in text[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open, open + i + 1));
                }
            }
            _ => {}
        }
    }
    None
}

/// The src fetcher's attrset if there is one, otherwise the whole file.
fn src_scope(text: &str) -> &str {
    src_block_range(text).map_or(text, |(start, end)| &text[start..end])
}

/// Replace every quoted occurrence of `old_hash` with `new_hash`, preferring
/// the `src = fetcher { ... }` attrset when the hash appears there and falling
/// back to the whole file (e.g. a `let` hash table outside `src`).
fn replace_hash_in_scope(text: &str, old_hash: &str, new_hash: &str) -> Result<String, String> {
    if old_hash.is_empty() {
        return Err(unsupported("src hash not found in the package file"));
    }
    let needle = format!("\"{old_hash}\"");
    let replacement = format!("\"{new_hash}\"");
    let (start, end) = src_block_range(text)
        .filter(|&(s, e)| text[s..e].contains(&needle))
        .unwrap_or((0, text.len()));
    if !text[start..end].contains(&needle) {
        return Err(unsupported("src hash not found in the package file"));
    }
    let mut out = text.to_string();
    let replaced = text[start..end].replace(&needle, &replacement);
    out.replace_range(start..end, &replaced);
    Ok(out)
}

const DEPENDENCY_HASH_KEYS: [&str; 9] = [
    "cargoHash",
    "vendorHash",
    "npmDepsHash",
    "yarnHash",
    "pomHash",
    "mvnHash",
    "mixHash",
    "nugetHash",
    "dotnetHash",
];

fn replace_dep_hashes_with_fake(text: &str) -> String {
    let mut out = text.to_string();
    for key in DEPENDENCY_HASH_KEYS {
        let needle = format!("{key} = \"");
        if let Some(pos) = out.find(&needle) {
            let start = pos + needle.len();
            if let Some(end_rel) = out[start..].find('"') {
                out.replace_range(start..start + end_rel, FAKE_HASH);
            }
        }
    }
    out
}

fn extract_wanted_hashes(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("got:"))
        .map(str::trim)
        .filter(|hash| hash.starts_with("sha256-"))
        .map(str::to_string)
        .collect()
}

fn parse_version(version: &str) -> Option<Vec<u64>> {
    version.split('.').map(|p| p.parse().ok()).collect()
}

/// Numeric comparison where missing trailing components count as 0, so
/// `1.2.0` is not newer than `1.2`. Non-numeric versions sort lowest.
fn version_gt(a: &str, b: &str) -> bool {
    match (parse_version(a), parse_version(b)) {
        (Some(mut a), Some(mut b)) => {
            let len = a.len().max(b.len());
            a.resize(len, 0);
            b.resize(len, 0);
            a > b
        }
        (a, b) => a > b,
    }
}

/// Package info after an update; refuses numeric downgrades (a misbehaving updateScript).
fn updated_info(
    root: &Path,
    package: &str,
    before: &nix::PackageInfo,
) -> Result<nix::PackageInfo, String> {
    let after = nix::package_info(root, package)?;
    let (old, new) = (&before.version, &after.version);
    if parse_version(old).is_some() && parse_version(new).is_some() && version_gt(old, new) {
        return Err(format!("update would downgrade {old} -> {new}; refusing"));
    }
    Ok(after)
}

/// Best-effort upstream compare link between the old and new version tags.
fn compare_url(info: &nix::PackageInfo, old: &str) -> Option<String> {
    let text = fs::read_to_string(info.file.as_ref()?).ok()?;
    let prefix = version_linked_prefix(src_scope(&text), &info.version)?;
    let git_url = git_url_from_src(&info.git_repo_url, &info.urls)?;
    compare_link(&git_url, &prefix, old, &info.version)
}

fn compare_link(git_url: &str, prefix: &str, old: &str, new: &str) -> Option<String> {
    let repo = git_url.trim_end_matches(".git");
    let path = match repo {
        _ if old == new || repo.contains("git.sr.ht") => return None,
        _ if repo.contains("gitlab") => "/-/compare/",
        _ => "/compare/",
    };
    Some(format!("{repo}{path}{prefix}{old}...{prefix}{new}"))
}

fn shown(version: &str) -> &str {
    if version.is_empty() { "unknown" } else { version }
}

fn pr_title(package: &str, before: &nix::PackageInfo, after: &nix::PackageInfo) -> String {
    format!("feat({package}): {} -> {}", shown(&before.version), shown(&after.version))
}

#[derive(Default)]
struct PrExtras<'a> {
    ai: Option<&'a ai::AiOutcome>,
    check_results: &'a [(String, bool, String)],
}

/// `build_ok` is `None` when the build was skipped (no-build list).
fn pr_body(
    root: &Path,
    package: &str,
    before: &nix::PackageInfo,
    after: &nix::PackageInfo,
    build_ok: Option<bool>,
    build_log: &str,
    extras: &PrExtras<'_>,
) -> String {
    let version_check_cmd = if build_ok == Some(true) {
        nix::version_check(root, package)
    } else {
        None
    };
    let rebuilds = nix::dependents(root, package);
    let nixpkgs_rev = nix::nixpkgs_rev(root);
    let compare = compare_url(after, &before.version).unwrap_or_default();
    let old_out = Path::new(&before.out_path);
    let closure_diff = if build_ok == Some(true) && old_out.is_absolute() && old_out.exists() {
        nix::closure_diff(&before.out_path, &after.out_path)
    } else {
        String::new()
    };

    format_pr_body(
        package,
        before,
        after,
        build_ok,
        build_log,
        extras,
        version_check_cmd.as_deref(),
        &compare,
        &rebuilds,
        nixpkgs_rev,
        &closure_diff,
    )
}

#[allow(clippy::too_many_arguments)]
fn format_pr_body(
    package: &str,
    before: &nix::PackageInfo,
    after: &nix::PackageInfo,
    build_ok: Option<bool>,
    build_log: &str,
    extras: &PrExtras<'_>,
    version_check_cmd: Option<&str>,
    compare: &str,
    rebuilds: &[String],
    nixpkgs_rev: &str,
    closure_diff: &str,
) -> String {
    let os = if env::consts::OS == "macos" { "darwin" } else { env::consts::OS };
    let (check, note) = match build_ok {
        Some(true) => ("x", ""),
        Some(false) => (" ", " failed ⚠️"),
        None => (" ", " skipped ⏩ (in no-build list)"),
    };
    let (old, new) = (shown(&before.version), shown(&after.version));

    let mut body = format!("Update `{package}` from `{old}` to `{new}`.");
    if let Some(ai) = extras.ai {
        if let Some(desc) = ai.pr_description.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            body.push('\n');
            body.push_str(desc);
        }
        if let Some(bump_note) = ai.needs_nixpkgs_bump.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            body.push_str(&format!("\n\n> **Note:** Updating `nixpkgs` is required: {bump_note}"));
        }
    }
    body.push_str("\n\n");

    let mut verifications: Vec<String> = Vec::new();
    if build_ok == Some(true) {
        verifications.push(match version_check_cmd {
            Some(command) => format!("- [x] `{command}` prints `{new}`"),
            None => "- [ ] no binary printed the version (`--version`, `-V`, `--help`)".to_string(),
        });
    }
    for (name, ok, _) in extras.check_results {
        let mark = if *ok { "x" } else { " " };
        let status = if *ok { "passed" } else { "failed" };
        verifications.push(format!("- [{mark}] `{name}` {status}"));
    }
    if let Some(ai) = extras.ai {
        for item in &ai.verifications {
            let item = item.trim();
            let text = item.strip_prefix("- ").unwrap_or(item);
            let has_box = text.starts_with("[ ] ") || text.starts_with("[x] ");
            verifications.push(if has_box { format!("- {text}") } else { format!("- [x] {text}") });
        }
    }
    if !verifications.is_empty() {
        body.push_str(&verifications.join("\n"));
        body.push_str("\n\n");
    }

    body.push_str(&format!(
        "## **Built on platform:**\n\n- [{check}] `{}-{os}`{note}\n\n",
        env::consts::ARCH
    ));

    let code = |text: &str| if text.is_empty() { String::new() } else { format!("`{text}`") };
    let rebuild_list: Vec<String> = rebuilds.iter().map(|n| code(n)).collect();
    let link_lines: Vec<String> = [
        ("Changes", compare.to_string()),
        ("Changelog", after.changelog.clone()),
        ("Homepage", after.homepage.clone()),
        ("Also rebuilds", rebuild_list.join(", ")),
    ]
    .into_iter()
    .filter(|(_, value)| !value.is_empty())
    .map(|(label, value)| format!("**{label}:** {value}"))
    .collect();
    if !link_lines.is_empty() {
        body.push_str(&link_lines.join("\n"));
        body.push_str("\n\n");
    }

    if !nixpkgs_rev.is_empty() {
        body.push_str(&format!("**nixpkgs:** `{nixpkgs_rev}`\n\n"));
    }

    body.push_str("Generated by [bumpkin](https://github.com/74k1/bumpkin).");

    let mut details = |summary: &str, text: &str| {
        if !text.is_empty() {
            body.push_str(&format!(
                "\n\n<details>\n<summary>{summary}</summary>\n\n```\n{text}\n```\n</details>\n"
            ));
        }
    };
    if !closure_diff.is_empty() {
        details("Closure diff", closure_diff);
    }
    if build_ok == Some(false) {
        let lines: Vec<&str> = build_log.lines().collect();
        details("Build log (last 20 lines)", &lines[lines.len().saturating_sub(20)..].join("\n"));
    }
    for (name, ok, log) in extras.check_results {
        if !*ok {
            let lines: Vec<&str> = log.lines().collect();
            details(
                &format!("Check `{name}` log (last 20 lines)"),
                &lines[lines.len().saturating_sub(20)..].join("\n"),
            );
        }
    }
    body
}

struct TempWorktree {
    root: PathBuf,
    original: PathBuf,
}

impl TempWorktree {
    fn create(root: &Path) -> Result<Self, String> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| format!("system time: {e}"))?
            .as_nanos();
        let temp = env::temp_dir().join(format!("bumpkin-{}-{stamp}", std::process::id()));
        let path = temp.to_str().ok_or("non-utf8 temp path")?;
        git::run(root, &["worktree", "add", "--quiet", "--detach", path, "HEAD"])?;
        copy_tracked_working_changes(root, &temp)?;
        Ok(Self {
            root: temp,
            original: root.to_path_buf(),
        })
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

fn copy_tracked_working_changes(from: &Path, to: &Path) -> Result<(), String> {
    let diff = Command::new("git")
        .args(["diff", "--binary", "HEAD"])
        .current_dir(from)
        .output()
        .map_err(|e| format!("read working tree diff: {e}"))?;
    if !diff.status.success() {
        return Err(String::from_utf8_lossy(&diff.stderr).into_owned());
    }
    if diff.stdout.is_empty() {
        return Ok(());
    }
    let mut apply = Command::new("git")
        .args(["apply", "--index"])
        .current_dir(to)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("start git apply: {e}"))?;
    apply
        .stdin
        .take()
        .ok_or("git apply stdin unavailable")?
        .write_all(&diff.stdout)
        .map_err(|e| format!("write git apply diff: {e}"))?;
    let status = apply
        .wait()
        .map_err(|e| format!("wait for git apply: {e}"))?;
    if !status.success() {
        return Err(format!("git apply exited with {status}"));
    }
    let identity = ["-c", "user.name=bumpkin", "-c", "user.email=bumpkin@example.invalid"];
    git::run(to, &[&identity[..], &["commit", "--quiet", "-m", "bumpkin dry-run baseline"]].concat())
}

impl Drop for TempWorktree {
    fn drop(&mut self) {
        let path = self.root.to_str().unwrap_or("");
        let _ = git::run(&self.original, &["worktree", "remove", "--force", path]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_script_timeout_stops_the_process_group() {
        let (reader, writer) = io::pipe().unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", "(sleep 1; echo survived) & wait"]).stdout(writer);
        let result = update_script_status(&mut command, Duration::from_millis(100));
        drop(command);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(io::read_to_string(reader).unwrap(), "");
    }

    #[test]
    fn update_script_preserves_exit_status() {
        let mut command = Command::new("sh");
        command.args(["-c", "exit 124"]);
        let status = update_script_status(&mut command, Duration::from_secs(5)).unwrap();
        assert_eq!(status.code(), Some(124));
    }

    #[test]
    fn version_linked_prefix_from_rev_tag_and_url() {
        assert_eq!(
            version_linked_prefix(r#"rev = "v${version}";"#, "1.0").as_deref(),
            Some("v")
        );
        assert_eq!(
            version_linked_prefix(r#"tag = "release-${finalAttrs.version}";"#, "1.0").as_deref(),
            Some("release-")
        );
        assert_eq!(
            version_linked_prefix(
                r#"url = "https://github.com/o/r/releases/download/app-${version}/x.tar.gz";"#,
                "1.0",
            )
            .as_deref(),
            Some("app-")
        );
        // SHA rev (not version-linked at all).
        assert_eq!(version_linked_prefix(r#"rev = "deadbeef";"#, "1.0"), None);
        // Literal rev ending with the version: recover prefix.
        assert_eq!(version_linked_prefix(r#"rev = "v1.2.3";"#, "1.2.3").as_deref(), Some("v"));
        assert_eq!(version_linked_prefix(r#"rev = "1.2.3";"#, "1.2.3").as_deref(), Some(""));
        // Bare variable reference (rev = version; without quotes).
        assert_eq!(
            version_linked_prefix(r#"rev = version;"#, "1.0").as_deref(),
            Some("")
        );
        assert_eq!(
            version_linked_prefix(r#"rev = finalAttrs.version;"#, "1.0").as_deref(),
            Some("")
        );
    }

    #[test]
    fn git_urls_derived_from_archive_urls() {
        assert_eq!(
            git_url_from_archive_url("https://github.com/o/r/archive/v1.0.tar.gz").as_deref(),
            Some("https://github.com/o/r.git")
        );
        assert_eq!(
            git_url_from_archive_url("https://github.com/o/r/releases/download/v1/x.tar.gz")
                .as_deref(),
            Some("https://github.com/o/r.git")
        );
        assert_eq!(
            git_url_from_archive_url(
                "https://gitlab.com/api/v4/projects/o%2Fr/repository/archive.tar.gz?sha=v1"
            )
            .as_deref(),
            Some("https://gitlab.com/o/r.git")
        );
        assert_eq!(
            git_url_from_archive_url("https://gitlab.com/o/r/-/archive/v1/r-v1.tar.gz").as_deref(),
            Some("https://gitlab.com/o/r.git")
        );
        assert_eq!(
            git_url_from_archive_url("https://git.sr.ht/~o/r/archive/v1.tar.gz").as_deref(),
            Some("https://git.sr.ht/~o/r")
        );
        assert_eq!(
            git_url_from_archive_url("https://codeberg.org/o/r/archive/v1.tar.gz").as_deref(),
            Some("https://codeberg.org/o/r.git")
        );
        assert_eq!(
            git_url_from_archive_url("https://gitea.example.com/o/r.git").as_deref(),
            Some("https://gitea.example.com/o/r.git")
        );
        assert_eq!(
            git_url_from_archive_url("https://example.com/dist/foo-1.0.tar.gz"),
            None
        );
    }

    #[test]
    fn best_version_compares_numerically() {
        let tags: Vec<String> = ["v9.9.9", "v10.0.0", "v10.1.0-rc1", "other"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(best_version(&tags, "v", "9.0.0"), "10.0.0");
        assert_eq!(best_version(&tags, "v", "10.0.0"), "10.0.0");
        assert_eq!(best_version(&tags, "v", "11.0.0"), "11.0.0");
    }

    #[test]
    fn ls_remote_tag_names_keep_slashes() {
        // best_version operates on full tag names, so tags with slashes must
        // survive parsing (refs/tags/releases/v1.2 -> releases/v1.2).
        let tags: Vec<String> = ["releases/1.2.0", "releases/1.10.0"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(best_version(&tags, "releases/", "1.2.0"), "1.10.0");
    }

    #[test]
    fn extract_assignment_respects_attribute_boundaries() {
        assert_eq!(
            extract_assignment(r#"prev = "x"; rev = "v${version}";"#, "rev").as_deref(),
            Some("v${version}")
        );
        assert_eq!(
            extract_assignment(r#"version = "1.2.3";"#, "version").as_deref(),
            Some("1.2.3")
        );
    }

    #[test]
    fn extract_assignment_handles_bare_variable_reference() {
        assert_eq!(
            extract_assignment(r#"rev = version;"#, "rev").as_deref(),
            Some("version")
        );
        assert_eq!(
            extract_assignment(r#"rev = finalAttrs.version;"#, "rev").as_deref(),
            Some("finalAttrs.version")
        );
    }

    // A patch (or any other fetcher) after `src = ` must not be mistaken
    // for the src.
    const SRC_WITH_PATCH: &str = r#"
  src = fetchFromGitHub {
    owner = "o";
    repo = "r";
    rev = "v1.0";
    hash = "sha256-src";
  };
  patches = [
    (fetchpatch {
      url = "https://example.com/fix-${version}.patch";
      hash = "sha256-patch";
    })
  ];
"#;


    #[test]
    fn src_scope_prefers_src_fetcher_over_patch_urls() {
        // The patch url references ${version}, but the src rev is the link.
        assert_eq!(
            version_linked_prefix(src_scope(SRC_WITH_PATCH), "1.0").as_deref(),
            Some("v")
        );
        assert_eq!(src_block_range("src = ./.;\nfoo = { };"), None);
    }

    #[test]
    fn hash_replacement_prefers_src_block_and_falls_back_to_file() {
        let with_comment = format!("# old: \"sha256-src\"\n{SRC_WITH_PATCH}");
        let replaced = replace_hash_in_scope(&with_comment, "sha256-src", "sha256-new").unwrap();
        assert!(replaced.contains("# old: \"sha256-src\""));
        assert!(replaced.contains("hash = \"sha256-new\""));
        assert!(replaced.contains("hash = \"sha256-patch\""));

        let let_table = r#"
let
  hashes = {
    x86_64-linux = "sha256-linux";
    x86_64-darwin = "sha256-mac";
    aarch64-darwin = "sha256-mac";
  };
in
stdenv.mkDerivation {
  src = fetchurl {
    url = "https://example.com/app.tar.gz";
    hash = hashes.${system};
  };
}
"#;
        let updated = replace_hash_in_scope(let_table, "sha256-mac", "sha256-mac-new").unwrap();
        assert_eq!(updated.matches("\"sha256-mac-new\"").count(), 2);
        assert!(!updated.contains("\"sha256-mac\""));
        assert!(updated.contains("x86_64-linux = \"sha256-linux\""));
        assert!(replace_hash_in_scope(let_table, "sha256-missing", "sha256-x").is_err());
    }

    #[test]
    fn hash_replacement_updates_duplicate_literals_inside_src_block() {
        let inline_table = r#"
  src = fetchurl {
    url = "https://example.com/app.tar.gz";
    hash = {
      x86_64-darwin = "sha256-mac";
      aarch64-darwin = "sha256-mac";
      x86_64-linux = "sha256-linux";
    }.${system};
  };
"#;
        let updated = replace_hash_in_scope(inline_table, "sha256-mac", "sha256-mac-new").unwrap();
        assert_eq!(updated.matches("\"sha256-mac-new\"").count(), 2);
        assert!(updated.contains("x86_64-linux = \"sha256-linux\""));
    }

    #[test]
    fn validate_system_srcs_handles_shared_and_rejects_conflicting_hashes() {
        let sys = |system: &str, hash: &str, url: &str| nix::SystemSrc {
            system: system.to_string(),
            hash: hash.to_string(),
            url: url.to_string(),
        };
        let file = r#"
  hashes = {
    x86_64-darwin = "sha256-mac";
    aarch64-darwin = "sha256-mac";
    x86_64-linux = "sha256-linux";
  };
"#;
        // Same hash + same URL as host: filtered out (refreshed with host).
        let others = validate_system_srcs(
            file,
            "sha256-mac",
            "https://example.com/universal.dmg",
            vec![
                sys("aarch64-darwin", "sha256-mac", "https://example.com/universal.dmg"),
                sys("x86_64-linux", "sha256-linux", "https://example.com/linux.tar.gz"),
            ],
        )
        .unwrap();
        assert_eq!(others.len(), 1);
        assert_eq!(others[0].system, "x86_64-linux");

        // Same hash as host but different URL: ambiguous, rejected.
        let conflict = validate_system_srcs(
            file,
            "sha256-mac",
            "https://example.com/x64.dmg",
            vec![sys("aarch64-darwin", "sha256-mac", "https://example.com/arm64.dmg")],
        );
        assert!(conflict.unwrap_err().starts_with(UNSUPPORTED));

        // Two other systems sharing a hash with different URLs: rejected.
        let other_conflict = validate_system_srcs(
            file,
            "sha256-linux",
            "https://example.com/linux.tar.gz",
            vec![
                sys("x86_64-darwin", "sha256-mac", "https://example.com/x64.dmg"),
                sys("aarch64-darwin", "sha256-mac", "https://example.com/arm64.dmg"),
            ],
        );
        assert!(other_conflict.unwrap_err().starts_with(UNSUPPORTED));

        // Non-flat other system with different hash: rejected.
        let non_flat = validate_system_srcs(
            file,
            "sha256-mac",
            "https://example.com/universal.dmg",
            vec![sys("x86_64-linux", "sha256-linux", "")],
        );
        assert!(non_flat.unwrap_err().starts_with(UNSUPPORTED));
    }

    #[test]
    fn plan_other_src_updates_dedups_shared_and_rejects_divergence() {
        let sys = |system: &str, hash: &str, url: &str| nix::SystemSrc {
            system: system.to_string(),
            hash: hash.to_string(),
            url: url.to_string(),
        };
        let before = vec![
            sys("x86_64-darwin", "sha256-mac", "https://example.com/v1/universal.dmg"),
            sys("aarch64-darwin", "sha256-mac", "https://example.com/v1/universal.dmg"),
            sys("aarch64-linux", "sha256-arm", "https://example.com/v1/arm.tar.gz"),
        ];
        let after = vec![
            sys("x86_64-darwin", "sha256-mac", "https://example.com/v2/universal.dmg"),
            sys("aarch64-darwin", "sha256-mac", "https://example.com/v2/universal.dmg"),
            sys("aarch64-linux", "sha256-arm", "https://example.com/v2/arm.tar.gz"),
        ];
        let plan = plan_other_src_updates(&before, &after).unwrap();
        assert_eq!(
            plan,
            vec![
                ("x86_64-darwin", "sha256-mac", "https://example.com/v2/universal.dmg"),
                ("aarch64-linux", "sha256-arm", "https://example.com/v2/arm.tar.gz"),
            ]
        );

        let diverged = vec![
            sys("x86_64-darwin", "sha256-mac", "https://example.com/v2/x64.dmg"),
            sys("aarch64-darwin", "sha256-mac", "https://example.com/v2/arm64.dmg"),
            sys("aarch64-linux", "sha256-arm", "https://example.com/v2/arm.tar.gz"),
        ];
        assert!(plan_other_src_updates(&before, &diverged).is_err());
    }

    #[test]
    fn file_rollback_restores_original_on_error() {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = env::temp_dir().join(format!("bumpkin-rollback-{}-{stamp}", std::process::id()));
        let original = "version = \"1.0\";\nhash = \"sha256-old\";\n";
        fs::write(&path, original).unwrap();

        let err = with_file_rollback(&path, original, || {
            fs::write(&path, "version = \"2.0\";\nhash = \"sha256-half\";\n").unwrap();
            Err("prefetch failed".to_string())
        });
        assert!(err.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let ok = with_file_rollback(&path, original, || {
            fs::write(&path, "version = \"2.0\";\nhash = \"sha256-new\";\n").unwrap();
            Ok(())
        });
        assert!(ok.is_ok());
        assert!(fs::read_to_string(&path).unwrap().contains("2.0"));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn wanted_hashes_are_extracted_from_nix_output() {
        let hashes = extract_wanted_hashes(
            "\nerror: hash mismatch\n  specified: sha256-xxx\n       got:    sha256-abc123=\n",
        );
        assert_eq!(hashes, vec!["sha256-abc123=".to_string()]);
    }

    #[test]
    fn compare_links_per_forge() {
        assert_eq!(
            compare_link("https://github.com/o/r.git", "v", "1.0", "1.1").as_deref(),
            Some("https://github.com/o/r/compare/v1.0...v1.1")
        );
        assert_eq!(
            compare_link("https://gitlab.com/o/r.git", "", "1.0", "1.1").as_deref(),
            Some("https://gitlab.com/o/r/-/compare/1.0...1.1")
        );
        assert_eq!(compare_link("https://git.sr.ht/~o/r", "v", "1.0", "1.1"), None);
        assert_eq!(compare_link("https://github.com/o/r.git", "v", "1.0", "1.0"), None);
    }

    #[test]
    fn numeric_version_ordering_works() {
        assert!(version_gt("1.10.0", "1.9.9"));
        assert!(!version_gt("1.0.0", "1.0.1"));
        assert!(!version_gt("1.2.0", "1.2"));
        assert!(version_gt("1.2.1", "1.2"));
        assert_eq!(parse_version("1.2.3"), Some(vec![1, 2, 3]));
        assert_eq!(parse_version("1.2-beta"), None);
    }

    #[test]
    fn pr_body_formats_template_with_ai_notes_and_verifications() {
        let before = nix::PackageInfo { version: "0.22.0".into(), ..Default::default() };
        let after = nix::PackageInfo {
            version: "0.22.1".into(),
            changelog: "https://example.com/releases/tag/v0.22.1".into(),
            homepage: "https://example.com/example".into(),
            ..Default::default()
        };
        let ai_outcome = ai::AiOutcome {
            pr_description: Some(
                "Update `nixosModules/example` to match new [config options](https://example.com/config)\n\n\
                 BREAKING: option `services.example.old` replaced with `services.example.new`."
                    .into(),
            ),
            verifications: vec![
                "`version_string` in nixosModules/example shows `0.22.1`".into(),
                "- [ ] module test was not run".into(),
            ],
            needs_nixpkgs_bump: Some("upstream requires Go 1.28".into()),
            ..Default::default()
        };
        let checks = vec![("module-nixos-services-example-basic".into(), true, String::new())];
        let body = format_pr_body(
            "example",
            &before,
            &after,
            Some(true),
            "",
            &PrExtras { ai: Some(&ai_outcome), check_results: &checks },
            Some("example --version"),
            "https://example.com/compare/v0.22.0...v0.22.1",
            &[],
            "c555305170f8bdcc9d420912c04cdf3d6d61d08c",
            "",
        );

        assert!(body.starts_with(
            "Update `example` from `0.22.0` to `0.22.1`.\n\
             Update `nixosModules/example` to match new [config options](https://example.com/config)\n\n\
             BREAKING: option `services.example.old` replaced with `services.example.new`.\n\n\
             > **Note:** Updating `nixpkgs` is required: upstream requires Go 1.28\n\n\
             - [x] `example --version` prints `0.22.1`\n\
             - [x] `module-nixos-services-example-basic` passed\n\
             - [x] `version_string` in nixosModules/example shows `0.22.1`\n\
             - [ ] module test was not run\n\n\
             ## **Built on platform:**\n\n"
        ));
        assert!(body.contains(
            "**Changes:** https://example.com/compare/v0.22.0...v0.22.1\n\
             **Changelog:** https://example.com/releases/tag/v0.22.1\n\
             **Homepage:** https://example.com/example\n\n\
             **nixpkgs:** `c555305170f8bdcc9d420912c04cdf3d6d61d08c`\n\n\
             Generated by [bumpkin](https://github.com/74k1/bumpkin)."
        ));
    }
}
