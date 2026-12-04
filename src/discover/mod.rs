use crate::cache;
use crate::size;
use crate::types::{Config, CrateUnit, Edition, Error, Result, UnknownEdition};
use cargo_metadata::MetadataCommand;
use crossbeam_channel::Sender;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

mod warnings;

/// Run the producer.
///
/// For each workspace member we emit one [`CrateUnit`] containing the
/// crate's *target entry points* (one path per target — `src/lib.rs`,
/// `src/bin/foo.rs`, `tests/it.rs`, …). rustfmt itself walks the `mod`
/// tree from each entry point. This matches what `cargo fmt` does,
/// including handling of `#[path = "…"]` attributes and skipping of
/// files that aren't declared as `mod` (e.g. trybuild ui fixtures).
///
/// The producer thread owns the `Sender`; dropping it when that closure exits
/// signals end-of-stream to the coalescer once discovery finishes.
pub(crate) fn run(cfg: &Config, tx: &Sender<CrateUnit>) -> Result<Option<cache::Cache>> {
    let mut cmd = MetadataCommand::new();
    cmd.no_deps();
    if let Some(p) = &cfg.manifest_path {
        cmd.manifest_path(p);
    }
    let metadata = cmd.exec()?;
    let ws_root = metadata.workspace_root.as_std_path().to_path_buf();
    let ws_roots = WsRoots::new(&ws_root);

    let mut cache_opt = if cfg.experimental_cache {
        cache::Cache::load(&cfg.rustfmt_args)
    } else {
        None
    };

    let workspace_members: HashSet<&cargo_metadata::PackageId> =
        metadata.workspace_members.iter().collect();

    let at_root = at_workspace_root(cfg, metadata.workspace_root.as_std_path());
    let selected = select_packages(cfg, &metadata, &workspace_members, at_root)?;
    validate_editions(&metadata.packages, &selected)?;

    let mut claimed: HashMap<PathBuf, ClaimSite> = HashMap::new();
    let mut editions_seen: HashMap<Edition, String> = HashMap::new();
    let mut governed: HashMap<PathBuf, Vec<(String, Edition)>> = HashMap::new();
    let mut implicit_2015: Vec<String> = Vec::new();

    for pkg in &metadata.packages {
        if !selected.contains(&pkg.id) {
            continue;
        }

        let pkg_edition = parse_edition(pkg.edition, &pkg.name)?;
        let manifest_dir = manifest_dir_of(pkg)?;
        let nearest_cfg = (cfg.warnings || cache_opt.is_some())
            .then(|| find_nearest_config(&manifest_dir, &ws_root))
            .flatten();
        if cfg.warnings
            && pkg_edition == Edition::E2015
            && !cargo_toml_declares_edition(pkg.manifest_path.as_std_path())
        {
            implicit_2015.push(pkg.name.to_string());
        }
        let by_edition = collect_entry_points(pkg, &mut claimed, cfg.warnings, &ws_roots)?;
        record_governance(
            pkg,
            pkg_edition,
            &by_edition,
            nearest_cfg.as_deref(),
            cfg.warnings,
            &mut editions_seen,
            &mut governed,
        );
        if by_edition.is_empty() {
            continue;
        }

        let size_bytes = if let Some(c) = cache_opt.as_mut() {
            let editions: Vec<Edition> = by_edition.iter().map(|(e, _)| *e).collect();
            let salt = c.crate_salt(&editions, nearest_cfg.as_deref());
            let built = cache::build(&manifest_dir);
            if c.matches(&manifest_dir, salt, &built.fingerprint) {
                continue;
            }
            c.stage(manifest_dir.clone(), salt, built.fingerprint);
            built.size_bytes
        } else {
            size::estimate(&manifest_dir)
        };
        for (edition, files) in by_edition {
            let unit = CrateUnit {
                edition,
                manifest_dir: manifest_dir.clone(),
                files,
                size_bytes,
            };
            if tx.send(unit).is_err() {
                return Err(Error::SendClosed);
            }
        }
    }

    if cfg.warnings && editions_seen.len() > 1 {
        warnings::emit_multi_edition_warning(&editions_seen);
    }
    if cfg.warnings {
        warnings::emit_shadow_config_warning(&ws_roots, &governed);
        warnings::emit_config_edition_warning(&ws_roots, &governed);
        warnings::emit_implicit_edition_warning(&implicit_2015);
    }

    Ok(cache_opt)
}

/// Validate every selected package's and target's edition up front (pure
/// in-memory scan) so an `UnsupportedEdition` error fails cleanly before any
/// crate is dispatched to workers and mutated on disk.
fn validate_editions(
    packages: &[cargo_metadata::Package],
    selected: &HashSet<&cargo_metadata::PackageId>,
) -> Result<()> {
    for pkg in packages {
        if !selected.contains(&pkg.id) {
            continue;
        }
        parse_edition(pkg.edition, &pkg.name)?;
        for tgt in &pkg.targets {
            parse_edition(tgt.edition, &pkg.name)?;
        }
    }
    Ok(())
}

fn manifest_dir_of(pkg: &cargo_metadata::Package) -> Result<PathBuf> {
    pkg.manifest_path
        .parent()
        .map(|p| p.as_std_path().to_path_buf())
        .ok_or_else(|| {
            Error::Io(std::io::Error::other(format!(
                "manifest_path has no parent: {}",
                pkg.manifest_path
            )))
        })
}

fn record_governance(
    pkg: &cargo_metadata::Package,
    pkg_edition: Edition,
    by_edition: &[(Edition, Vec<PathBuf>)],
    nearest_cfg: Option<&Path>,
    emit_warnings: bool,
    editions_seen: &mut HashMap<Edition, String>,
    governed: &mut HashMap<PathBuf, Vec<(String, Edition)>>,
) {
    let mut record = |ed: Edition| {
        editions_seen
            .entry(ed)
            .or_insert_with(|| pkg.name.to_string());
        if emit_warnings && let Some(cfg_file) = nearest_cfg {
            governed
                .entry(cfg_file.to_path_buf())
                .or_default()
                .push((pkg.name.to_string(), ed));
        }
    };
    if by_edition.is_empty() {
        record(pkg_edition);
    } else {
        for &(ed, _) in by_edition {
            record(ed);
        }
    }
}

fn parse_edition(raw: cargo_metadata::Edition, package: &str) -> Result<Edition> {
    raw.try_into()
        .map_err(|UnknownEdition(year)| Error::UnsupportedEdition {
            edition: year,
            package: package.to_string(),
        })
}

/// Canonicalize each of `pkg`'s target entry-point paths, claim them, and group
/// them by target edition (Cargo allows per-target edition overrides). The
/// first crate to claim a file keeps it; a later claimant from a different
/// crate triggers a collision warning when `emit_warnings` is set. Returns
/// `(edition, files)` groups sorted deterministically by edition.
fn collect_entry_points(
    pkg: &cargo_metadata::Package,
    claimed: &mut HashMap<PathBuf, ClaimSite>,
    emit_warnings: bool,
    roots: &WsRoots,
) -> Result<Vec<(Edition, Vec<PathBuf>)>> {
    let mut by_edition: Vec<(Edition, Vec<PathBuf>)> = Vec::new();
    for tgt in &pkg.targets {
        let tgt_edition = parse_edition(tgt.edition, &pkg.name)?;
        let raw = tgt.src_path.as_std_path().to_path_buf();
        let canon = raw.canonicalize().unwrap_or(raw);
        let claim_site = ClaimSite {
            name: pkg.name.to_string(),
            edition: tgt_edition,
            manifest_path: pkg.manifest_path.as_std_path().to_path_buf(),
        };
        match claimed.entry(canon.clone()) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(claim_site);
                if let Some((_, files)) = by_edition.iter_mut().find(|(e, _)| *e == tgt_edition) {
                    files.push(canon);
                } else {
                    by_edition.push((tgt_edition, vec![canon]));
                }
            }
            std::collections::hash_map::Entry::Occupied(o) => {
                if emit_warnings && o.get().manifest_path != claim_site.manifest_path {
                    warnings::emit_claim_collision_warning(roots, &canon, o.get(), &claim_site);
                }
            }
        }
    }
    if by_edition.len() > 1 {
        by_edition.sort_by_key(|(e, _)| e.as_str());
    }
    Ok(by_edition)
}

/// Resolve which workspace packages to format. Precedence (matches `cargo fmt`):
///   1. `--all` → format every workspace member. `-p` is ignored
///      (even unknown values), matching `cargo fmt --all -p foo`.
///   2. `-p PKG` (`cfg.packages`) → format exactly those; unknown
///      names error.
///   3. running at the workspace root → every workspace member.
///      `cargo fmt`'s quirk: when the effective manifest is the
///      workspace root's manifest, it ignores both `default-members`
///      and a root `[package]` and formats every member. Reproducing
///      this is necessary for byte-equivalence on workspaces like
///      reth (`default-members = ["bin/reth"]`) and bevy (root
///      package `bevy` plus 87 sub-crates).
///   4. otherwise → format the package implicitly selected by
///      `--manifest-path` (or cwd). For a virtual workspace with no
///      implicit package, fall back to `workspace.default-members`.
fn select_packages<'a>(
    cfg: &Config,
    metadata: &'a cargo_metadata::Metadata,
    workspace_members: &HashSet<&'a cargo_metadata::PackageId>,
    at_root: bool,
) -> Result<HashSet<&'a cargo_metadata::PackageId>> {
    Ok(if cfg.all {
        workspace_members.clone()
    } else if !cfg.packages.is_empty() {
        let member_names: HashSet<&str> = metadata
            .packages
            .iter()
            .filter(|p| workspace_members.contains(&p.id))
            .map(|p| p.name.as_str())
            .collect();
        let mut seen_unknown: HashSet<&str> = HashSet::new();
        let unknown: Vec<String> = cfg
            .packages
            .iter()
            .filter(|n| !member_names.contains(n.as_str()) && seen_unknown.insert(n.as_str()))
            .cloned()
            .collect();
        if !unknown.is_empty() {
            return Err(Error::UnknownPackages(unknown));
        }
        let names: HashSet<&str> = cfg.packages.iter().map(String::as_str).collect();
        metadata
            .packages
            .iter()
            .filter(|p| workspace_members.contains(&p.id) && names.contains(p.name.as_str()))
            .map(|p| &p.id)
            .collect()
    } else if at_root {
        workspace_members.clone()
    } else if let Some(root) = metadata.root_package() {
        std::iter::once(&root.id).collect()
    } else {
        metadata
            .workspace_default_packages()
            .into_iter()
            .map(|p| &p.id)
            .collect()
    })
}

/// True when the effective manifest path (`--manifest-path` if given,
/// else the nearest `Cargo.toml` walking up from cwd) equals the
/// workspace's root `Cargo.toml`. Mirrors `cargo-fmt`'s `in_workspace_root`
/// flag, which it uses to expand the implicit selection to every member.
fn at_workspace_root(cfg: &Config, ws_root: &Path) -> bool {
    let Ok(ws_manifest) = ws_root.join("Cargo.toml").canonicalize() else {
        return false;
    };
    let effective = match &cfg.manifest_path {
        Some(p) => p.canonicalize().ok(),
        None => std::env::current_dir()
            .ok()
            .and_then(|cwd| find_manifest_upward(&cwd)),
    };
    effective.is_some_and(|m| m == ws_manifest)
}

fn find_manifest_upward(start: &Path) -> Option<PathBuf> {
    let mut p = start.canonicalize().ok()?;
    loop {
        let cand = p.join("Cargo.toml");
        if cand.is_file() {
            return cand.canonicalize().ok();
        }
        if !p.pop() {
            return None;
        }
    }
}

/// Walk up from `start` (inclusive) to `root` (inclusive) looking for a
/// rustfmt config. rustfmt resolves config per file by walking up from
/// the file's directory and uses the nearest one it finds. If `start` lies
/// outside `root` (e.g. a sibling workspace member like `../other`), check
/// `start` itself without escaping upward into unrelated parent directories.
fn find_nearest_config(start: &Path, root: &Path) -> Option<PathBuf> {
    let within_root = start.starts_with(root);
    let mut dir = start;
    loop {
        for name in [".rustfmt.toml", "rustfmt.toml"] {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
        if !within_root || dir == root {
            return None;
        }
        dir = dir.parent()?;
    }
}

/// True if `manifest_path` declares a `[package]` `edition` key — an explicit
/// value, `edition.workspace = true`, or a `[package.edition]` table. When
/// absent, cargo defaults to 2015. On read failure we assume it's declared, to
/// avoid a false warning. Best-effort line scan, like the other Cargo.toml
/// helpers here.
fn cargo_toml_declares_edition(manifest_path: &Path) -> bool {
    let Ok(content) = std::fs::read_to_string(manifest_path) else {
        return true;
    };
    cargo_toml_content_declares_edition(&content)
}

fn cargo_toml_content_declares_edition(content: &str) -> bool {
    let mut in_package = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            let header = trimmed
                .split_once('#')
                .map_or(trimmed, |(before, _)| before)
                .trim();
            let table = header
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .filter(|inner| !inner.starts_with('['))
                .map(str::trim);
            if table == Some("package.edition") {
                return true;
            }
            in_package = table == Some("package");
            continue;
        }
        if !in_package {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("edition") else {
            continue;
        };
        let rest = rest.trim_start();
        if rest.starts_with('=') || rest.starts_with('.') {
            return true;
        }
    }
    false
}

/// Where a crate declared a target — captured so the collision warning
/// can show both claim sites with line numbers in `Cargo.toml`.
struct ClaimSite {
    name: String,
    edition: Edition,
    manifest_path: PathBuf,
}

/// Workspace root in both raw and canonicalized form. Used by the warning
/// emitters to display paths relative to the workspace root instead of as long
/// absolutes. On macOS the two often differ (`/tmp` vs `/private/tmp`); cargo
/// hands us raw paths but we canonicalize the file targets ourselves, so we
/// strip against either.
///
/// Built once per `run` and threaded into the emitters — deliberately *not* a
/// process global, so repeated in-process `run` calls each see their own root.
pub(super) struct WsRoots {
    raw: PathBuf,
    canon: PathBuf,
}

impl WsRoots {
    fn new(raw: &Path) -> Self {
        Self {
            raw: raw.to_path_buf(),
            canon: raw.canonicalize().unwrap_or_else(|_| raw.to_path_buf()),
        }
    }

    /// The raw (non-canonicalized) workspace root, as cargo reported it.
    pub(super) fn raw(&self) -> &Path {
        &self.raw
    }

    /// The canonicalized workspace root.
    pub(super) fn canon(&self) -> &Path {
        &self.canon
    }

    /// Strip the workspace-root prefix from `p` if possible, falling back to
    /// the absolute path when neither the raw nor canonical root matches.
    pub(super) fn rel<'p>(&self, p: &'p Path) -> &'p Path {
        p.strip_prefix(&self.raw)
            .or_else(|_| p.strip_prefix(&self.canon))
            .unwrap_or(p)
    }
}

#[cfg(test)]
mod tests {
    // Tests assert by panicking; `unwrap` is the idiomatic way to fail loudly.
    #![allow(clippy::unwrap_used)]

    use super::{WsRoots, cargo_toml_declares_edition, find_nearest_config};
    use std::path::PathBuf;

    fn unique_tmp(prefix: &str) -> PathBuf {
        std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()))
    }

    #[test]
    fn cargo_toml_declares_edition_detects_explicit_and_inherited_keys() {
        let dir = unique_tmp("ff-disc-edition");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let explicit = dir.join("explicit.toml");
        std::fs::write(&explicit, "[package]\nname = \"x\"\nedition = \"2021\"\n").unwrap();
        assert!(cargo_toml_declares_edition(&explicit));

        let inherited = dir.join("inherited.toml");
        std::fs::write(&inherited, "[package]\nedition.workspace = true\n").unwrap();
        assert!(cargo_toml_declares_edition(&inherited));

        let absent = dir.join("absent.toml");
        std::fs::write(&absent, "[package]\nname = \"x\"\n").unwrap();
        assert!(!cargo_toml_declares_edition(&absent));

        // An `edition` key in another table (`[workspace.package]`, `[[bin]]`)
        // does not count as `[package].edition`.
        let other_section = dir.join("other-section.toml");
        std::fs::write(
            &other_section,
            "[package]\nname = \"x\"\n\n[workspace.package]\nedition = \"2021\"\n\n[[bin]]\nname = \"b\"\nedition = \"2024\"\n",
        )
        .unwrap();
        assert!(!cargo_toml_declares_edition(&other_section));

        let subtable = dir.join("subtable.toml");
        std::fs::write(
            &subtable,
            "[package]\nname = \"x\"\n[package.edition]\nworkspace = true\n",
        )
        .unwrap();
        assert!(cargo_toml_declares_edition(&subtable));

        // An unreadable manifest is assumed to declare an edition, so we never
        // emit a false "implicit 2015" warning on a read error.
        assert!(cargo_toml_declares_edition(&dir.join("missing.toml")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_nearest_config_walks_up_and_prefers_the_closest() {
        let root = unique_tmp("ff-disc-config");
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("crates").join("a");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join("rustfmt.toml"), "edition = \"2021\"\n").unwrap();

        // From a nested crate, the walk reaches the workspace-root config.
        assert_eq!(
            find_nearest_config(&nested, &root),
            Some(root.join("rustfmt.toml"))
        );

        // A crate-local config shadows the root one (closest wins).
        std::fs::write(nested.join(".rustfmt.toml"), "").unwrap();
        assert_eq!(
            find_nearest_config(&nested, &root),
            Some(nested.join(".rustfmt.toml"))
        );

        // A sibling member outside `ws_root` must not walk above `ws_root` into
        // an unrelated parent directory's rustfmt.toml.
        let parent = root.join("parent");
        let ws = parent.join("ws");
        let sibling = parent.join("sibling");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(parent.join("rustfmt.toml"), "max_width = 80\n").unwrap();
        assert_eq!(find_nearest_config(&sibling, &ws), None);
        std::fs::write(sibling.join("rustfmt.toml"), "max_width = 90\n").unwrap();
        assert_eq!(
            find_nearest_config(&sibling, &ws),
            Some(sibling.join("rustfmt.toml"))
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ws_roots_rel_strips_the_workspace_prefix() {
        let roots = WsRoots::new(&PathBuf::from("/ws"));
        assert_eq!(
            roots.rel(&PathBuf::from("/ws/crates/a/Cargo.toml")),
            PathBuf::from("crates/a/Cargo.toml")
        );
        // A path outside the workspace is returned unchanged.
        assert_eq!(
            roots.rel(&PathBuf::from("/elsewhere/x")),
            PathBuf::from("/elsewhere/x")
        );
    }
}
