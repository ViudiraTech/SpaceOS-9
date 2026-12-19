//
//       user/spk/spk/src/ops.rs
//       High-level install / upgrade / remove / query orchestration
//
//       2026/11/20 By JiTianYu391
//       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
//

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use spk_core::db::{HeldPackage, InstallReason, InstalledPackage};
use spk_core::fsutil::atomic_write;
use spk_core::manifest::{Dependency, Relation};
use spk_core::version::Version;

use crate::check;
use crate::error::{Result, SpkError};
use crate::i18n::{self, Lang};
use crate::journal;
use crate::query;
use crate::repair;
use crate::repo;
use crate::solver::{self, Operation, PkgSpec, Solution};
use crate::state::{lock_exclusive, Paths, State, StateLock};
use crate::transaction::{self, OperationKind, Options};
use crate::util::human_size;

#[derive(Clone, Copy, Debug, Default)]
pub struct ReportOptions {
    pub json: bool,
    pub print: bool,
    pub script_failure_keep: bool,
    pub no_sandbox_scripts: bool,
    pub offline: bool,
    pub allow_unsigned: bool,
    pub refresh: bool,
}

impl ReportOptions {
    fn active(self) -> bool {
        self.json || self.print
    }
}

fn require_root(paths: &Paths, lang: Lang) -> Result<()> {
    if paths.root == std::path::Path::new("/") && unsafe { libc::geteuid() } != 0 {
        return Err(SpkError::Security(i18n::root_required(lang).to_string()));
    }
    Ok(())
}

fn prepare(paths: &Paths, lang: Lang) -> Result<(StateLock, State)> {
    let lock = lock_exclusive(paths)?;
    if let Some(txid) = journal::pending_txid(paths)? {
        return Err(SpkError::General(i18n::unfinished_transaction(lang, &txid)));
    }
    let state = State::load(paths)?;
    Ok((lock, state))
}

/// Read-only dry-run previews (`--print`) inspect state and repos without
/// requiring root or acquiring `/var/lib/spk/lock`.
fn prepare_for_report(
    paths: &Paths,
    read_only: bool,
    lang: Lang,
) -> Result<(Option<StateLock>, State)> {
    if read_only {
        Ok((None, State::load(paths)?))
    } else {
        require_root(paths, lang)?;
        let (lock, state) = prepare(paths, lang)?;
        Ok((Some(lock), state))
    }
}

fn parse_targets(targets: &[String]) -> Result<Vec<PkgSpec>> {
    targets
        .iter()
        .map(|target| solver::parse_spec(target))
        .collect()
}

/// The published catalog only lists the newest release of every package, so
/// an explicitly pinned version such as `foo=1.0.0-3` needs its history file
/// fetched before the solver can see it.
fn load_pinned_histories(
    paths: &Paths,
    repos: &mut [repo::LoadedRepo],
    specs: &[PkgSpec],
) -> Result<()> {
    let names: BTreeSet<String> = specs
        .iter()
        .filter(|spec| spec.version.is_some())
        .map(|spec| spec.name.clone())
        .collect();
    load_histories(paths, repos, &names)
}

fn load_histories(
    paths: &Paths,
    repos: &mut [repo::LoadedRepo],
    names: &BTreeSet<String>,
) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    for loaded in repos.iter_mut() {
        loaded.ensure_history(paths, names)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn install(
    paths: &Paths,
    urls: &[String],
    targets: &[String],
    needed: bool,
    override_hold: bool,
    noconfirm: bool,
    overwrite: &[String],
    report: ReportOptions,
    lang: Lang,
) -> Result<()> {
    if targets.is_empty() {
        return Err(SpkError::Usage(
            "install requires at least one package".into(),
        ));
    }
    let overwrite = crate::overwrite::Overwrite::parse(overwrite)?;
    let (_lock, state) = prepare_for_report(paths, report.print, lang)?;
    if !report.print {
        crate::ui::emit_phase("resolve", i18n::resolving(lang));
    }
    let specs = parse_targets(targets)?;
    let mut repos = repo::load_repos(
        paths,
        urls,
        lang,
        crate::remote::RemoteOptions {
            offline: report.offline,
            allow_unsigned: report.allow_unsigned,
            refresh: report.refresh,
            sync_ttl: None,
        },
    )?;
    load_pinned_histories(paths, &mut repos, &specs)?;
    if !report.json {
        println!("{}", i18n::resolving(lang));
        println!("{}", i18n::looking_for_conflicts(lang));
    }
    let solution = solver::solve(
        &state,
        &repos,
        Operation::Install { specs, needed },
        lang,
        override_hold,
    )?;
    if !report.json {
        print_held_back(&solution, lang);
    }
    if report.active() {
        report_solution("install", &solution, &repos, &state, report, lang)?;
        return Ok(());
    }
    if solution.is_empty() {
        println!("{}", i18n::nothing_to_do(lang));
        return Ok(());
    }
    transaction::execute(
        paths,
        &state,
        solution,
        &repos,
        &Options {
            lang,
            noconfirm,
            purge: false,
            operation: OperationKind::Install,
            script_failure_keep: report.script_failure_keep,
            no_sandbox_scripts: report.no_sandbox_scripts,
            overwrite: overwrite.clone(),
            interactive: !report.active(),
            approved_overwrites: std::cell::RefCell::new(BTreeSet::new()),
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn upgrade(
    paths: &Paths,
    urls: &[String],
    targets: &[String],
    allow_partial: bool,
    override_hold: bool,
    noconfirm: bool,
    overwrite: &[String],
    report: ReportOptions,
    lang: Lang,
) -> Result<()> {
    let overwrite = crate::overwrite::Overwrite::parse(overwrite)?;
    let (_lock, state) = prepare_for_report(paths, report.print, lang)?;
    if !report.print {
        crate::ui::emit_phase("resolve", i18n::resolving(lang));
    }
    if !targets.is_empty() && !allow_partial {
        return Err(SpkError::General(i18n::partial_disabled(lang).to_string()));
    }
    let repos = repo::load_repos(
        paths,
        urls,
        lang,
        crate::remote::RemoteOptions {
            offline: report.offline,
            allow_unsigned: report.allow_unsigned,
            refresh: report.refresh,
            sync_ttl: None,
        },
    )?;
    if !report.json {
        if targets.is_empty() {
            println!("{}", i18n::starting_full_upgrade(lang));
        } else {
            println!("{}", i18n::resolving(lang));
            println!("{}", i18n::looking_for_conflicts(lang));
        }
    }
    let operation = if targets.is_empty() {
        Operation::UpgradeAll
    } else {
        Operation::UpgradeSome(targets.to_vec())
    };
    let solution = solver::solve(&state, &repos, operation, lang, override_hold)?;
    if !report.json {
        print_held_back(&solution, lang);
    }
    if report.active() {
        report_solution("upgrade", &solution, &repos, &state, report, lang)?;
        return Ok(());
    }
    if solution.is_empty() {
        println!("{}", i18n::nothing_to_do(lang));
        return Ok(());
    }
    transaction::execute(
        paths,
        &state,
        solution,
        &repos,
        &Options {
            lang,
            noconfirm,
            purge: false,
            operation: OperationKind::Upgrade,
            script_failure_keep: report.script_failure_keep,
            no_sandbox_scripts: report.no_sandbox_scripts,
            overwrite: overwrite.clone(),
            interactive: !report.active(),
            approved_overwrites: std::cell::RefCell::new(BTreeSet::new()),
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn downgrade(
    paths: &Paths,
    urls: &[String],
    targets: &[String],
    override_hold: bool,
    noconfirm: bool,
    overwrite: &[String],
    report: ReportOptions,
    lang: Lang,
) -> Result<()> {
    if targets.is_empty() {
        return Err(SpkError::Usage(
            "downgrade requires package=<version> targets".into(),
        ));
    }
    let overwrite = crate::overwrite::Overwrite::parse(overwrite)?;
    let (_lock, state) = prepare_for_report(paths, report.print, lang)?;
    if !report.print {
        crate::ui::emit_phase("resolve", i18n::resolving(lang));
    }
    let specs = parse_targets(targets)?;
    let mut repos = repo::load_repos(
        paths,
        urls,
        lang,
        crate::remote::RemoteOptions {
            offline: report.offline,
            allow_unsigned: report.allow_unsigned,
            refresh: report.refresh,
            sync_ttl: None,
        },
    )?;
    load_pinned_histories(paths, &mut repos, &specs)?;
    if !report.json {
        println!("{}", i18n::resolving(lang));
        println!("{}", i18n::looking_for_conflicts(lang));
    }
    let solution = solver::solve(
        &state,
        &repos,
        Operation::Downgrade(specs),
        lang,
        override_hold,
    )?;
    if !report.json {
        print_held_back(&solution, lang);
    }
    if report.active() {
        report_solution("downgrade", &solution, &repos, &state, report, lang)?;
        return Ok(());
    }
    if solution.is_empty() {
        println!("{}", i18n::nothing_to_do(lang));
        return Ok(());
    }
    transaction::execute(
        paths,
        &state,
        solution,
        &repos,
        &Options {
            lang,
            noconfirm,
            purge: false,
            operation: OperationKind::Install,
            script_failure_keep: report.script_failure_keep,
            no_sandbox_scripts: report.no_sandbox_scripts,
            overwrite: overwrite.clone(),
            interactive: !report.active(),
            approved_overwrites: std::cell::RefCell::new(BTreeSet::new()),
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn reinstall(
    paths: &Paths,
    urls: &[String],
    targets: &[String],
    override_hold: bool,
    noconfirm: bool,
    overwrite: &[String],
    report: ReportOptions,
    lang: Lang,
) -> Result<()> {
    if targets.is_empty() {
        return Err(SpkError::Usage(
            "reinstall requires at least one package".into(),
        ));
    }
    let overwrite = crate::overwrite::Overwrite::parse(overwrite)?;
    let (_lock, state) = prepare_for_report(paths, report.print, lang)?;
    if !report.print {
        crate::ui::emit_phase("resolve", i18n::resolving(lang));
    }
    let mut repos = repo::load_repos(
        paths,
        urls,
        lang,
        crate::remote::RemoteOptions {
            offline: report.offline,
            allow_unsigned: report.allow_unsigned,
            refresh: report.refresh,
            sync_ttl: None,
        },
    )?;
    let names: BTreeSet<String> = targets.iter().cloned().collect();
    load_histories(paths, &mut repos, &names)?;
    if !report.json {
        println!("{}", i18n::resolving(lang));
        println!("{}", i18n::looking_for_conflicts(lang));
    }
    let solution = solver::solve(
        &state,
        &repos,
        Operation::Reinstall(targets.to_vec()),
        lang,
        override_hold,
    )?;
    if !report.json {
        print_held_back(&solution, lang);
    }
    if report.active() {
        report_solution("reinstall", &solution, &repos, &state, report, lang)?;
        return Ok(());
    }
    if solution.is_empty() {
        println!("{}", i18n::nothing_to_do(lang));
        return Ok(());
    }
    transaction::execute(
        paths,
        &state,
        solution,
        &repos,
        &Options {
            lang,
            noconfirm,
            purge: false,
            operation: OperationKind::Install,
            script_failure_keep: report.script_failure_keep,
            no_sandbox_scripts: report.no_sandbox_scripts,
            overwrite: overwrite.clone(),
            interactive: !report.active(),
            approved_overwrites: std::cell::RefCell::new(BTreeSet::new()),
        },
    )
}

pub fn remove(
    paths: &Paths,
    targets: &[String],
    recursive: bool,
    purge: bool,
    noconfirm: bool,
    report: ReportOptions,
    lang: Lang,
) -> Result<()> {
    if targets.is_empty() {
        return Err(SpkError::Usage(
            "remove requires at least one package".into(),
        ));
    }
    let (_lock, state) = prepare_for_report(paths, report.print, lang)?;
    if !report.print {
        crate::ui::emit_phase("resolve", i18n::checking_dependencies(lang));
    }
    let mut removal_names = BTreeSet::new();
    for name in targets {
        if !state.installed.packages.contains_key(name) {
            return Err(SpkError::General(i18n::not_installed(lang, name)));
        }
        removal_names.insert(name.clone());
    }
    let mut remaining: BTreeSet<String> = state
        .installed
        .packages
        .keys()
        .filter(|name| !removal_names.contains(*name))
        .cloned()
        .collect();
    if recursive {
        let reachable = reachable(&state, &remaining);
        let orphans: Vec<String> = remaining
            .iter()
            .filter(|name| {
                let package = &state.installed.packages[*name];
                package.install_reason == InstallReason::Dependency && !reachable.contains(*name)
            })
            .cloned()
            .collect();
        for orphan in orphans {
            removal_names.insert(orphan);
        }
        remaining.retain(|name| !removal_names.contains(name));
    }
    if !report.json {
        println!("{}", i18n::checking_dependencies(lang));
    }
    let removals: Vec<InstalledPackage> = removal_names
        .iter()
        .filter_map(|name| state.installed.packages.get(name).cloned())
        .collect();
    check_remove_dependencies(&state, &remaining, &removals, lang)?;
    let solution = Solution {
        assignment: BTreeMap::new(),
        actions: Vec::new(),
        removals,
        explicit: BTreeSet::new(),
        held_back: Vec::new(),
        cleared_holds: BTreeSet::new(),
    };
    if report.active() {
        report_solution("remove", &solution, &[], &state, report, lang)?;
        return Ok(());
    }
    transaction::execute(
        paths,
        &state,
        solution,
        &[],
        &Options {
            lang,
            noconfirm,
            purge,
            operation: OperationKind::Remove,
            script_failure_keep: report.script_failure_keep,
            no_sandbox_scripts: report.no_sandbox_scripts,
            overwrite: crate::overwrite::Overwrite::default(),
            interactive: false,
            approved_overwrites: std::cell::RefCell::new(BTreeSet::new()),
        },
    )
}

fn reachable(state: &State, remaining: &BTreeSet<String>) -> BTreeSet<String> {
    let mut reachable = BTreeSet::new();
    let mut queue: VecDeque<String> = remaining
        .iter()
        .filter(|name| {
            state.world.packages.contains(*name)
                || state.installed.packages[*name].install_reason == InstallReason::Explicit
        })
        .cloned()
        .collect();
    while let Some(name) = queue.pop_front() {
        if !reachable.insert(name.clone()) {
            continue;
        }
        let package = &state.installed.packages[&name];
        for dependency in parse_dependencies(&package.depends) {
            for other in remaining {
                if other == &name || reachable.contains(other) {
                    continue;
                }
                if package_matches(&state.installed.packages[other], &dependency) {
                    queue.push_back(other.clone());
                }
            }
        }
    }
    reachable
}

fn check_remove_dependencies(
    state: &State,
    remaining: &BTreeSet<String>,
    removals: &[InstalledPackage],
    lang: Lang,
) -> Result<()> {
    for name in remaining {
        let package = &state.installed.packages[name];
        for dependency in parse_dependencies(&package.depends) {
            let satisfied = remaining
                .iter()
                .any(|other| package_matches(&state.installed.packages[other], &dependency));
            if !satisfied {
                let removed = removals
                    .iter()
                    .find(|removal| package_matches(removal, &dependency))
                    .map(|removal| removal.name.clone())
                    .unwrap_or_else(|| "?".into());
                return Err(SpkError::Dependency {
                    message: i18n::solver_header_dependencies(lang).to_string(),
                    lines: vec![i18n::removing_breaks(
                        lang,
                        &removed,
                        &display_dependency(&dependency),
                        name,
                    )],
                });
            }
        }
    }
    Ok(())
}

fn parse_dependencies(items: &[String]) -> Vec<Dependency> {
    items
        .iter()
        .filter_map(|item| Dependency::parse(item).ok())
        .collect()
}

fn package_matches(package: &InstalledPackage, spec: &Dependency) -> bool {
    let version = Version::new(package.epoch, package.version.clone(), package.release);
    if spec.name == package.name && spec.matches(&version) {
        return true;
    }
    package.provides.iter().any(|item| {
        let Ok(provision) = Dependency::parse(item) else {
            return false;
        };
        if provision.name != spec.name {
            return false;
        }
        let provided = provision.version;
        match (&spec.version, provided) {
            (None, _) => true,
            (Some(_), Some(version)) => spec.matches(&version),
            (Some(_), None) => false,
        }
    })
}

fn display_dependency(dependency: &Dependency) -> String {
    let name = &dependency.name;
    match (&dependency.relation, &dependency.version) {
        (Some(relation), Some(version)) => {
            let operator = match relation {
                Relation::Eq => "=",
                Relation::Greater => ">",
                Relation::GreaterEq => ">=",
                Relation::Less => "<",
                Relation::LessEq => "<=",
            };
            format!("{name}{operator}{version}")
        }
        _ => name.clone(),
    }
}

fn report_solution(
    operation: &str,
    solution: &Solution,
    repos: &[crate::repo::LoadedRepo],
    state: &State,
    report: ReportOptions,
    lang: Lang,
) -> Result<()> {
    let mut packages = Vec::new();
    let mut actions: Vec<_> = solution.actions.iter().collect();
    actions.sort_by(|a, b| a.to.name.cmp(&b.to.name));
    for action in actions {
        let (repo, filename, sha256, size) = match (&action.to.origin, &action.to.repo_pkg) {
            (solver::Origin::Repo(index), Some(package)) => (
                repos
                    .get(*index)
                    .map(|repo| repo.name.clone())
                    .unwrap_or_default(),
                package.filename.clone(),
                package.sha256.clone(),
                package.size,
            ),
            _ => (String::new(), String::new(), String::new(), 0),
        };
        packages.push(serde_json::json!({
            "name": action.to.name,
            "from": action.from.as_ref().map(|old| format!("{}-{}", old.version, old.release)),
            "to": action.to.version.to_string(),
            "action": match action.kind {
                solver::TargetKind::Install => "install",
                solver::TargetKind::Upgrade => "upgrade",
                solver::TargetKind::Downgrade => "downgrade",
                solver::TargetKind::Reinstall => "reinstall",
            },
            "repo": repo,
            "filename": filename,
            "sha256": sha256,
            "size": size,
        }));
    }
    let mut removals: Vec<serde_json::Value> = solution
        .removals
        .iter()
        .map(|package| {
            serde_json::json!({
                "name": package.name,
                "version": format!("{}-{}", package.version, package.release),
            })
        })
        .collect();
    removals.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let held_back: Vec<serde_json::Value> = solution
        .held_back
        .iter()
        .map(|held| {
            serde_json::json!({
                "name": held.name,
                "installed": held.installed.to_string(),
                "available": held.available.to_string(),
            })
        })
        .collect();
    let total_download_bytes: u64 = solution
        .actions
        .iter()
        .filter_map(|action| action.to.repo_pkg.as_ref().map(|pkg| pkg.size))
        .sum();
    let payload = serde_json::json!({
        "schema": 1,
        "operation": operation,
        "nothing_to_do": solution.is_empty(),
        "total_download_bytes": total_download_bytes,
        "packages": packages,
        "removals": removals,
        "held_back": held_back,
        "final_package_count": if solution.actions.is_empty() && !solution.removals.is_empty() {
            state.installed.packages.len().saturating_sub(solution.removals.len())
        } else if solution.is_empty() {
            state.installed.packages.len()
        } else {
            solution.assignment.len()
        },
    });
    if report.json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }
    println!();
    for action in &solution.actions {
        let from = action
            .from
            .as_ref()
            .map(|old| format!("{}-{} -> ", old.version, old.release))
            .unwrap_or_default();
        let verb = match action.kind {
            solver::TargetKind::Install => "install",
            solver::TargetKind::Upgrade => "upgrade",
            solver::TargetKind::Downgrade => "downgrade",
            solver::TargetKind::Reinstall => "reinstall",
        };
        println!("{verb} {} {from}{}", action.to.name, action.to.version);
    }
    for removal in &solution.removals {
        println!(
            "remove {} {}-{}",
            removal.name, removal.version, removal.release
        );
    }
    if solution.is_empty() {
        println!("{}", i18n::nothing_to_do(lang));
    }
    Ok(())
}

fn print_held_back(solution: &Solution, lang: Lang) {
    for held in &solution.held_back {
        eprintln!(
            "{}",
            i18n::held_back(
                lang,
                &held.name,
                &held.installed.to_string(),
                &held.available.to_string(),
            )
        );
    }
}

fn write_holds(paths: &Paths, holds: &spk_core::db::HoldsDb) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(holds)?;
    bytes.push(b'\n');
    atomic_write(&paths.db_path("holds.json"), &bytes, 0o644)?;
    Ok(())
}

pub fn cache_info(paths: &Paths, json: bool, lang: Lang) -> Result<()> {
    let info = crate::remote::cache_info(paths)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": 1,
                "repository_bytes": info.repository_bytes,
                "package_bytes": info.package_bytes,
                "part_bytes": info.part_bytes,
                "package_count": info.package_count,
                "part_count": info.part_count,
                "snapshot_count": info.snapshot_count,
            }))?
        );
        return Ok(());
    }
    if lang.is_zh() {
        println!(
            "仓库缓存：{}（{} 个快照）",
            human_size(info.repository_bytes),
            info.snapshot_count
        );
        println!(
            "软件包缓存：{}（{} 个文件）",
            human_size(info.package_bytes),
            info.package_count
        );
        println!(
            "未完成下载：{}（{} 个文件）",
            human_size(info.part_bytes),
            info.part_count
        );
    } else {
        println!(
            "repositories: {} ({} snapshots)",
            human_size(info.repository_bytes),
            info.snapshot_count
        );
        println!(
            "packages:     {} ({} files)",
            human_size(info.package_bytes),
            info.package_count
        );
        println!(
            "partial:      {} ({} files)",
            human_size(info.part_bytes),
            info.part_count
        );
    }
    Ok(())
}

pub fn cache_clean(
    paths: &Paths,
    retention_days: u64,
    limit_bytes: u64,
    json: bool,
    lang: Lang,
) -> Result<()> {
    let keep = crate::remote::cached_package_shas(paths)?;
    crate::remote::prune_package_cache_with(paths, &keep, retention_days, limit_bytes)?;
    let info = crate::remote::cache_info(paths)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": 1,
                "ok": true,
                "retention_days": retention_days,
                "limit_bytes": limit_bytes,
                "package_bytes": info.package_bytes,
                "part_bytes": info.part_bytes,
            }))?
        );
    } else if lang.is_zh() {
        println!(
            "缓存清理完成：{} 个软件包，{} 个未完成下载",
            info.package_count, info.part_count
        );
    } else {
        println!(
            "cache cleaned: {} packages, {} partial",
            info.package_count, info.part_count
        );
    }
    Ok(())
}

pub fn verify(paths: &Paths, urls: &[String], report: ReportOptions, lang: Lang) -> Result<()> {
    let repos = repo::load_repos(
        paths,
        urls,
        lang,
        crate::remote::RemoteOptions {
            offline: report.offline,
            allow_unsigned: report.allow_unsigned,
            refresh: report.refresh,
            sync_ttl: None,
        },
    )?;
    if repos.is_empty() {
        return Err(SpkError::General(i18n::no_verify_repositories(lang).into()));
    }
    let mut results = Vec::new();
    for loaded in &repos {
        if !report.json {
            println!(":: {}", i18n::verifying_repo(lang, &loaded.name));
        }
        for package in &loaded.index.packages {
            let path = loaded.ensure_package(package)?;
            let metadata = std::fs::metadata(&path)?;
            if metadata.len() != package.size {
                return Err(SpkError::Check {
                    message: i18n::verify_size_mismatch(
                        lang,
                        &package.name,
                        package.size,
                        metadata.len(),
                    ),
                    lines: vec![format!("{}", path.display())],
                });
            }
            let digest = spk_core::fsutil::sha256_file(&path)?;
            if digest != package.sha256 {
                return Err(SpkError::Check {
                    message: i18n::verify_hash_mismatch(lang, &package.name),
                    lines: vec![format!(
                        "{}: {} != {}",
                        path.display(),
                        package.sha256,
                        digest
                    )],
                });
            }
            spk_core::archive::inspect_spk(&path)?;
            if !report.json {
                println!("   {} {} ... OK", package.name, package.version());
            }
            results.push(serde_json::json!({
                "repository": loaded.name,
                "name": package.name,
                "version": package.version().to_string(),
                "sha256": package.sha256,
                "size": package.size,
                "ok": true,
            }));
        }
    }
    if report.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": 1,
                "repositories": repos.iter().map(|repo| repo.name.clone()).collect::<Vec<_>>(),
                "packages": results,
            }))?
        );
    } else {
        println!("{}", i18n::verify_ok(lang));
    }
    Ok(())
}

pub fn sync(paths: &Paths, urls: &[String], report: ReportOptions, lang: Lang) -> Result<()> {
    let (_lock, _state) = prepare(paths, lang)?;
    crate::ui::emit_phase("sync", i18n::tr(lang, "Synchronizing repositories...", "正在同步软件源索引..."));
    let repos = repo::load_repos(
        paths,
        urls,
        lang,
        crate::remote::RemoteOptions {
            offline: report.offline,
            allow_unsigned: report.allow_unsigned,
            // An explicit `spk sync` is the user asking for fresh data; the
            // freshness TTL only exists to keep ordinary commands quiet.
            refresh: true,
            sync_ttl: None,
        },
    )?;
    if repos.is_empty() {
        return Err(crate::error::SpkError::General(
            "no usable repositories to synchronize".into(),
        ));
    }
    for loaded in &repos {
        if !report.json {
            println!(
                "{}",
                i18n::repo_synced(lang, &loaded.name, loaded.index.packages.len())
            );
        }
    }
    if report.json {
        let packages: usize = repos.iter().map(|repo| repo.index.packages.len()).sum();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": 1,
                "repositories": repos.iter().map(|repo| serde_json::json!({
                    "name": repo.name,
                    "key_id": repo.key_id,
                    "packages": repo.index.packages.len(),
                    "generated_at": repo.index.generated_at,
                })).collect::<Vec<_>>(),
                "packages": packages,
            }))?
        );
    }
    Ok(())
}

pub fn hold(paths: &Paths, targets: &[String], lang: Lang) -> Result<()> {
    hold_with_json(paths, targets, false, lang)
}

pub fn hold_with_json(paths: &Paths, targets: &[String], json: bool, lang: Lang) -> Result<()> {
    if targets.is_empty() {
        return hold_list_with_json(paths, json);
    }
    require_root(paths, lang)?;
    let (_lock, state) = prepare(paths, lang)?;
    let mut holds = state.holds.clone();
    for target in targets {
        let spec = solver::parse_spec(target)?;
        let Some(package) = state.installed.packages.get(&spec.name) else {
            return Err(SpkError::General(i18n::not_installed(lang, &spec.name)));
        };
        let version = Version::new(package.epoch, package.version.clone(), package.release);
        if let Some(wanted) = &spec.version {
            if wanted != &version {
                return Err(SpkError::General(format!(
                    "{} is installed at {version}, not {wanted}",
                    spec.name
                )));
            }
        }
        holds.packages.insert(
            spec.name.clone(),
            HeldPackage {
                epoch: package.epoch,
                version: package.version.clone(),
                release: package.release,
            },
        );
        if !json {
            println!("{} {}", spec.name, version);
        }
    }
    write_holds(paths, &holds)?;
    if json {
        print_holds_json(&holds)?;
    }
    Ok(())
}

pub fn unhold(paths: &Paths, targets: &[String], lang: Lang) -> Result<()> {
    unhold_with_json(paths, targets, false, lang)
}

pub fn unhold_with_json(paths: &Paths, targets: &[String], json: bool, lang: Lang) -> Result<()> {
    if targets.is_empty() {
        return Err(SpkError::Usage(
            "unhold requires at least one package".into(),
        ));
    }
    require_root(paths, lang)?;
    let (_lock, state) = prepare(paths, lang)?;
    let mut holds = state.holds.clone();
    for name in targets {
        if holds.packages.remove(name).is_none() {
            if !json {
                eprintln!("{}", i18n::not_held(lang, name));
            }
        } else if !json {
            println!("{}", name);
        }
    }
    write_holds(paths, &holds)?;
    if json {
        print_holds_json(&holds)?;
    }
    Ok(())
}

pub fn hold_list(paths: &Paths) -> Result<()> {
    hold_list_with_json(paths, false)
}

pub fn hold_list_with_json(paths: &Paths, json: bool) -> Result<()> {
    let state = State::load(paths)?;
    if json {
        return print_holds_json(&state.holds);
    }
    for (name, held) in &state.holds.packages {
        println!("{} {}", name, held.version());
    }
    Ok(())
}

fn print_holds_json(holds: &spk_core::db::HoldsDb) -> Result<()> {
    let rows: Vec<serde_json::Value> = holds
        .packages
        .iter()
        .map(|(name, held)| {
            serde_json::json!({
                "name": name,
                "version": held.version().to_string(),
            })
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "schema": 1,
            "holds": rows,
        }))?
    );
    Ok(())
}

pub fn status(paths: &Paths, json: bool, lang: Lang) -> Result<()> {
    let state = State::load(paths)?;
    let cache = crate::remote::cache_info(paths)?;
    let installed: Vec<_> = state
        .installed
        .packages
        .values()
        .map(|package| {
            serde_json::json!({
                "name": package.name,
                "epoch": package.epoch,
                "version": package.version,
                "release": package.release,
                "arch": package.arch,
                "abi": package.abi,
            })
        })
        .collect();
    let holds: Vec<_> = state.holds.packages.keys().cloned().collect();
    let repos: Vec<_> = state
        .repos
        .repos
        .iter()
        .map(|repo| {
            serde_json::json!({
                "name": repo.name,
                "arch": repo.arch,
                "urls": repo.urls,
                "priority": repo.priority,
                "key_id": repo.key_id,
                "last_sync": repo.last_sync,
                "enabled": repo.enabled,
            })
        })
        .collect();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": 1,
                "installed": installed,
                "holds": holds,
                "repositories": repos,
                "cache": {
                    "repository_bytes": cache.repository_bytes,
                    "package_bytes": cache.package_bytes,
                    "part_bytes": cache.part_bytes,
                    "package_count": cache.package_count,
                    "snapshot_count": cache.snapshot_count,
                },
                "audit_log": paths.root.join("var/log/spk/audit.log").display().to_string(),
            }))?
        );
    } else if lang.is_zh() {
        println!("已安装：{}", installed.len());
        println!("已锁定：{}", holds.len());
        println!("仓库：{}", repos.len());
        println!(
            "缓存：{} 个软件包，{} 个快照",
            cache.package_count, cache.snapshot_count
        );
    } else {
        println!("installed: {}", installed.len());
        println!("holds: {}", holds.len());
        println!("repositories: {}", repos.len());
        println!(
            "cache: {} packages, {} snapshots",
            cache.package_count, cache.snapshot_count
        );
    }
    Ok(())
}

pub fn catalog(paths: &Paths, urls: &[String], report: ReportOptions, lang: Lang) -> Result<()> {
    let state = State::load(paths)?;
    let (repos, statuses) = repo::load_repos_best_effort(
        paths,
        urls,
        lang,
        crate::remote::RemoteOptions {
            offline: report.offline,
            allow_unsigned: report.allow_unsigned,
            refresh: report.refresh,
            sync_ttl: None,
        },
    )?;
    query::catalog(&state, &repos, &statuses, report.json, lang)
}

pub fn search(
    paths: &Paths,
    urls: &[String],
    terms: &[String],
    report: ReportOptions,
    lang: Lang,
) -> Result<()> {
    let state = State::load(paths)?;
    let (repos, _) = repo::load_repos_best_effort(
        paths,
        urls,
        lang,
        crate::remote::RemoteOptions {
            offline: report.offline,
            allow_unsigned: report.allow_unsigned,
            refresh: report.refresh,
            sync_ttl: None,
        },
    )?;
    query::search(&state, &repos, terms, report.json, lang)
}

pub fn list(paths: &Paths) -> Result<()> {
    list_with_json(paths, false)
}

pub fn list_with_json(paths: &Paths, json: bool) -> Result<()> {
    let state = State::load(paths)?;
    query::list_with_json(&state, json)
}

pub fn info(paths: &Paths, name: &str, lang: Lang) -> Result<()> {
    let state = State::load(paths)?;
    query::info(&state, name, lang)
}

pub fn info_with_options(
    paths: &Paths,
    urls: &[String],
    name: &str,
    report: ReportOptions,
    lang: Lang,
) -> Result<()> {
    let state = State::load(paths)?;
    let (repos, _) = repo::load_repos_best_effort(
        paths,
        urls,
        lang,
        crate::remote::RemoteOptions {
            offline: report.offline,
            allow_unsigned: report.allow_unsigned,
            refresh: report.refresh,
            sync_ttl: None,
        },
    )?;
    query::info_with_repos(&state, &repos, name, report.json, lang)
}

pub fn files(paths: &Paths, name: &str, lang: Lang) -> Result<()> {
    files_with_json(paths, name, false, lang)
}

pub fn files_with_json(paths: &Paths, name: &str, json: bool, lang: Lang) -> Result<()> {
    let state = State::load(paths)?;
    query::files_with_json(&state, name, json, lang)
}

pub fn owns(paths: &Paths, path: &str, lang: Lang) -> Result<()> {
    owns_with_json(paths, path, false, lang)
}

pub fn owns_with_json(paths: &Paths, path: &str, json: bool, lang: Lang) -> Result<()> {
    let state = State::load(paths)?;
    query::owns_with_json(&state, path, json, lang)
}

pub fn check_database(paths: &Paths, lang: Lang) -> Result<()> {
    check_database_with_json(paths, false, lang)
}

pub fn check_database_with_json(paths: &Paths, json: bool, lang: Lang) -> Result<()> {
    let state = State::load(paths)?;
    check::check_with_json(paths, &state, json, lang)
}

pub fn repair_database(paths: &Paths, lang: Lang) -> Result<()> {
    repair_database_with_json(paths, false, lang)
}

pub fn repair_database_with_json(paths: &Paths, json: bool, lang: Lang) -> Result<()> {
    repair::repair_with_json(paths, json, lang)
}

pub fn trust_add(paths: &Paths, key: &std::path::Path, lang: Lang) -> Result<()> {
    trust_add_with_json(paths, key, false, lang)
}

pub fn trust_add_with_json(
    paths: &Paths,
    key: &std::path::Path,
    json: bool,
    lang: Lang,
) -> Result<()> {
    let _lock = lock_exclusive(paths)?;
    let key = repo::trust_add(paths, key)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": 1,
                "ok": true,
                "key_id": key.key_id,
                "comment": key.comment,
            }))?
        );
    } else {
        println!("{}", i18n::trust_added(lang, &key.key_id));
    }
    Ok(())
}

pub fn trust_list(paths: &Paths) -> Result<()> {
    trust_list_with_json(paths, false)
}

pub fn trust_list_with_json(paths: &Paths, json: bool) -> Result<()> {
    let keys = repo::trust_list(paths)?;
    if json {
        let rows: Vec<serde_json::Value> = keys
            .iter()
            .map(|key| {
                serde_json::json!({
                    "key_id": key.key_id,
                    "comment": key.comment,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": 1,
                "keys": rows,
            }))?
        );
        return Ok(());
    }
    for key in &keys {
        if key.comment.is_empty() {
            println!("{}", key.key_id);
        } else {
            println!("{} {}", key.key_id, key.comment);
        }
    }
    Ok(())
}

pub fn validate_asset_rel_path(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains("..")
        || trimmed.contains('\\')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err(SpkError::Usage(format!(
            "asset path must be a clean repository-relative path: {raw}"
        )));
    }
    let ext = std::path::Path::new(trimmed)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp") {
        return Err(SpkError::Usage(format!(
            "unsupported asset extension for {trimmed}"
        )));
    }
    Ok(trimmed)
}

fn read_bounded_asset(path: &std::path::Path, max_bytes: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(SpkError::Usage(format!(
            "asset source is not a regular file: {}",
            path.display()
        )));
    }
    let mut out = Vec::new();
    let limit = max_bytes.saturating_add(1);
    file.take(limit).read_to_end(&mut out)?;
    if out.len() as u64 > max_bytes {
        return Err(SpkError::Network(format!(
            "asset {} exceeds {} byte limit",
            path.display(),
            max_bytes
        )));
    }
    Ok(out)
}

/// Download or copy a repository-relative preview image without requiring root
/// or modifying `/var/lib/spk` / `/var/cache/spk`.
pub fn fetch_asset(
    paths: &Paths,
    repos: &[String],
    rel_path: &str,
    out: &std::path::Path,
    report: ReportOptions,
    _lang: Lang,
) -> Result<()> {
    let rel = validate_asset_rel_path(rel_path)?;
    let state = State::load(paths)?;

    let mut urls: Vec<String> = Vec::new();
    if repos.is_empty() {
        let mut enabled: Vec<_> = state
            .repos
            .repos
            .iter()
            .enumerate()
            .filter(|(_, r)| r.enabled)
            .collect();
        enabled.sort_by(|a, b| b.1.priority.cmp(&a.1.priority).then_with(|| a.0.cmp(&b.0)));
        for (_, cfg) in enabled {
            urls.extend(cfg.urls.iter().cloned());
        }
    } else {
        for item in repos {
            if let Some(cfg) = state
                .repos
                .repos
                .iter()
                .find(|r| r.enabled && r.name == *item)
            {
                urls.extend(cfg.urls.iter().cloned());
            } else {
                urls.push(item.clone());
            }
        }
    }

    let mut local_dirs: Vec<std::path::PathBuf> = Vec::new();
    let mut remote_mirrors: Vec<String> = Vec::new();
    for src in urls {
        if repo::is_remote_url(&src) {
            remote_mirrors.push(src);
        } else {
            let local_path = src.strip_prefix("file://").unwrap_or(&src);
            local_dirs.push(std::path::PathBuf::from(local_path));
        }
    }
    let embedded = paths.root.join("var/lib/spk/repo/x86_64");
    if embedded.is_dir() && !local_dirs.iter().any(|p| p == &embedded) {
        local_dirs.push(embedded);
    }

    let mut chosen_bytes: Option<Vec<u8>> = None;
    let mut chosen_src = String::new();
    let mut last_err: Option<SpkError> = None;

    for dir in &local_dirs {
        let candidate = dir.join(rel);
        if candidate.is_file() {
            match read_bounded_asset(&candidate, crate::remote::MAX_ASSET_BYTES) {
                Ok(bytes) => {
                    chosen_src = candidate.display().to_string();
                    chosen_bytes = Some(bytes);
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
    }

    if chosen_bytes.is_none() && !report.offline && !remote_mirrors.is_empty() {
        match crate::remote::fetch_asset_bytes(
            &remote_mirrors,
            rel,
            crate::remote::MAX_ASSET_BYTES,
        ) {
            Ok(bytes) => {
                chosen_src = remote_mirrors.join(", ");
                chosen_bytes = Some(bytes);
            }
            Err(err) => last_err = Some(err),
        }
    }

    let Some(bytes) = chosen_bytes else {
        return Err(last_err.unwrap_or_else(|| {
            SpkError::Network(format!("repository asset not found: {rel}"))
        }));
    };

    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    atomic_write(out, &bytes, 0o644)?;
    if report.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": 1,
                "ok": true,
                "path": rel,
                "out": out.display().to_string(),
                "bytes": bytes.len(),
                "source": chosen_src,
            }))?
        );
    } else {
        println!("{}", out.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!("{name}_{}_{}", std::process::id(), nanos));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fetch_asset_rejects_traversal_and_bad_extensions() {
        assert!(validate_asset_rel_path("../etc/passwd").is_err());
        assert!(validate_asset_rel_path("/etc/passwd.jpg").is_err());
        assert!(validate_asset_rel_path(r"previews\a.jpg").is_err());
        assert!(validate_asset_rel_path("previews/a.jpg?x=1").is_err());
        assert!(validate_asset_rel_path("previews/script.sh").is_err());
        assert_eq!(
            validate_asset_rel_path("previews/theme-winxp.JPG").unwrap(),
            "previews/theme-winxp.JPG"
        );
    }

    #[test]
    fn fetch_asset_reads_local_repo_without_root_and_enforces_size_limit() {
        let root_tmp = TempDir::new("spk_fetch_asset_root");
        let paths = Paths::new(&root_tmp.0).unwrap();
        let embedded = root_tmp.0.join("var/lib/spk/repo/x86_64/previews");
        std::fs::create_dir_all(&embedded).unwrap();
        let sample = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];
        std::fs::write(embedded.join("demo.jpg"), &sample).unwrap();

        let out_file = root_tmp.0.join("cache/out/demo.jpg");
        fetch_asset(
            &paths,
            &[],
            "previews/demo.jpg",
            &out_file,
            ReportOptions {
                offline: true,
                json: false,
                ..Default::default()
            },
            Lang::En,
        )
        .unwrap();
        assert_eq!(std::fs::read(&out_file).unwrap(), sample);

        let too_big = root_tmp.0.join("big.png");
        let f = std::fs::File::create(&too_big).unwrap();
        f.set_len(crate::remote::MAX_ASSET_BYTES + 16).unwrap();
        assert!(read_bounded_asset(&too_big, crate::remote::MAX_ASSET_BYTES).is_err());
    }
}
