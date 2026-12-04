//! Experimental skip cache. Records `manifest_dir → (salt, {*.rs file → mtime_ns})`
//! across runs; on subsequent runs, crates whose salt and fingerprint are
//! unchanged are not dispatched to rustfmt at all. Works for both `--check` and
//! write mode — in write mode, the run that actually rewrites a file
//! invalidates that crate (mtimes shift), so the next run re-dispatches
//! once and then re-caches.
//!
//! Soundness rests on the assumption that every file rustfmt would
//! format for a crate lives under that crate's `manifest_dir` (excluding
//! `target/`). This holds for typical workspaces but breaks for
//! cross-crate `#[path = "../other/foo.rs"]` constructs (the polkadot
//! `malus` case). Caller opts in via `--ff-experimental-cache`.
//!
//! Salting: each crate's record carries a 64-bit salt hashing `rustfmt
//! --version`, forwarded `rustfmt_args`, the crate's target edition(s), and
//! the nearest governing `rustfmt.toml` / `.rustfmt.toml`. Any change to any
//! of those invalidates only the affected crate(s), and multiple workspaces
//! coexist in the same cache file without clobbering one another.

use crate::size;
use crate::types::Edition;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

const VERSION_TAG: &str = "ff-cache-v4";
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Sorted file → mtime (ns since epoch). `BTreeMap` so equality is structural
/// and serialization is deterministic.
pub(crate) type Fingerprint = BTreeMap<PathBuf, u128>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct CrateRecord {
    salt: u64,
    fingerprint: Fingerprint,
}

pub(crate) struct Cache {
    path: Option<PathBuf>,
    base_tool_hash: u64,
    config_hashes: HashMap<PathBuf, u64>,
    retained: HashMap<PathBuf, CrateRecord>,
    pending: HashMap<PathBuf, CrateRecord>,
}

impl Cache {
    /// Load the skip cache for an invocation with `rustfmt_args`. Returns
    /// `None` when `rustfmt_args` includes flags that require rustfmt to run
    /// and produce output even on clean files (e.g. `--verbose`, `--emit`).
    pub fn load(rustfmt_args: &[String]) -> Option<Self> {
        if has_uncacheable_rustfmt_args(rustfmt_args) {
            return None;
        }
        let path = cache_path();
        let base_tool_hash = compute_base_tool_hash(rustfmt_args);
        let retained = path
            .as_deref()
            .and_then(|p| read_entries(p).ok())
            .unwrap_or_default();
        Some(Self {
            path,
            base_tool_hash,
            config_hashes: HashMap::new(),
            retained,
            pending: HashMap::new(),
        })
    }

    /// Compute the salt for a crate given its target edition(s) and its
    /// nearest governing rustfmt config file (if any).
    pub fn crate_salt(&mut self, editions: &[Edition], nearest_config: Option<&Path>) -> u64 {
        let mut h = self.base_tool_hash;
        let mut sorted: Vec<&str> = editions.iter().map(|e| e.as_str()).collect();
        sorted.sort_unstable();
        sorted.dedup();
        for ed in sorted {
            h = fnv1a(h, b"\x00ed\x00");
            h = fnv1a(h, ed.as_bytes());
        }
        if let Some(cfg_path) = nearest_config {
            let cfg_hash = *self
                .config_hashes
                .entry(cfg_path.to_path_buf())
                .or_insert_with(|| hash_config_file(cfg_path));
            h = fnv1a(h, b"\x00cfg\x00");
            h = fnv1a(h, &cfg_hash.to_le_bytes());
        } else {
            h = fnv1a(h, b"\x00nocfg\x00");
        }
        h
    }

    pub fn matches(&self, manifest_dir: &Path, salt: u64, current: &Fingerprint) -> bool {
        self.retained
            .get(manifest_dir)
            .is_some_and(|rec| rec.salt == salt && &rec.fingerprint == current)
    }

    pub fn stage(&mut self, manifest_dir: PathBuf, salt: u64, fingerprint: Fingerprint) {
        self.pending
            .insert(manifest_dir, CrateRecord { salt, fingerprint });
    }

    pub fn invalidate(&mut self, manifest_dir: &Path) {
        self.retained.remove(manifest_dir);
        self.pending.remove(manifest_dir);
    }

    pub fn commit_and_save(mut self) -> io::Result<()> {
        for (k, v) in self.pending.drain() {
            self.retained.insert(k, v);
        }
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = path.file_name().map_or_else(
            || "fingerprints.tsv".to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let tmp = path.with_file_name(format!("{file_name}.{}.{seq}.tmp", std::process::id()));

        let write_res = (|| -> io::Result<()> {
            let f = fs::File::create(&tmp)?;
            let mut w = BufWriter::new(f);
            writeln!(w, "{VERSION_TAG}")?;
            for (dir, rec) in &self.retained {
                let ds = dir.to_string_lossy();
                if has_tsv_unsafe_char(&ds)
                    || rec
                        .fingerprint
                        .keys()
                        .any(|f| has_tsv_unsafe_char(&f.to_string_lossy()))
                {
                    continue;
                }
                writeln!(w, "C\t{ds}\t{:016x}", rec.salt)?;
                for (file, mtime) in &rec.fingerprint {
                    let fs_ = file.to_string_lossy();
                    writeln!(w, "F\t{fs_}\t{mtime}")?;
                }
            }
            w.flush()
        })();

        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }
}

fn has_tsv_unsafe_char(s: &str) -> bool {
    s.contains(['\t', '\n', '\r'])
}

/// True if `rustfmt_args` requests output or side effects that must happen
/// even for already-formatted crates (so skipping rustfmt would drop output).
fn has_uncacheable_rustfmt_args(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-v" | "--verbose"
                | "--emit"
                | "--print-config"
                | "-h"
                | "--help"
                | "-V"
                | "--version"
                | "--backup"
        ) || a.starts_with("--emit=")
            || a.starts_with("--print-config=")
    })
}

/// A crate's freshly-walked state: the per-file mtime [`Fingerprint`] plus the
/// `*.rs` byte total used as the work-size proxy.
pub(crate) struct Build {
    pub fingerprint: Fingerprint,
    pub size_bytes: u64,
}

/// Walk all `*.rs` files under `manifest_dir` (excluding `target/`), returning
/// the per-file mtime fingerprint plus the byte total clamped to
/// [`size::HUGE_CUTOFF_BYTES`]. Reading the cutoff here (rather than taking it
/// as a parameter) keeps the cached and uncached size proxies — `cache::build`
/// and `size::estimate` — clamped to the *same* value, which is what makes the
/// coalescer's `>= solo_threshold` comparison exact for both paths.
pub(crate) fn build(manifest_dir: &Path) -> Build {
    let mut fingerprint = BTreeMap::new();
    let mut total: u64 = 0;
    let walker = walkdir::WalkDir::new(manifest_dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| e.file_name() != "target");
    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.path().extension().is_none_or(|x| x != "rs") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        total = total.saturating_add(meta.len());
        if let Ok(mt) = meta.modified()
            && let Ok(d) = mt.duration_since(UNIX_EPOCH)
        {
            fingerprint.insert(entry.path().to_path_buf(), d.as_nanos());
        }
    }
    Build {
        fingerprint,
        size_bytes: total.min(size::HUGE_CUTOFF_BYTES),
    }
}

fn read_entries(path: &Path) -> io::Result<HashMap<PathBuf, CrateRecord>> {
    let f = fs::File::open(path)?;
    let mut lines = BufReader::new(f).lines();
    let header = lines.next().transpose()?.unwrap_or_default();
    if header != VERSION_TAG {
        return Ok(HashMap::new());
    }

    let mut out: HashMap<PathBuf, CrateRecord> = HashMap::new();
    let mut current_dir: Option<PathBuf> = None;

    for line in lines {
        let line = line?;
        let mut parts = line.splitn(3, '\t');
        let Some(kind) = parts.next() else { continue };
        match kind {
            "C" => {
                let (Some(dir), Some(salt_hex)) = (parts.next(), parts.next()) else {
                    current_dir = None;
                    continue;
                };
                let Ok(salt) = u64::from_str_radix(salt_hex, 16) else {
                    current_dir = None;
                    continue;
                };
                let dir_buf = PathBuf::from(dir);
                out.insert(
                    dir_buf.clone(),
                    CrateRecord {
                        salt,
                        fingerprint: BTreeMap::new(),
                    },
                );
                current_dir = Some(dir_buf);
            }
            "F" => {
                let Some(dir) = &current_dir else { continue };
                let (Some(file), Some(mtime)) = (parts.next(), parts.next()) else {
                    continue;
                };
                let Ok(mtime) = mtime.parse() else { continue };
                if let Some(rec) = out.get_mut(dir) {
                    rec.fingerprint.insert(PathBuf::from(file), mtime);
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn cache_path() -> Option<PathBuf> {
    let mut p = if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        PathBuf::from(xdg)
    } else {
        let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
        let mut base = PathBuf::from(home);
        base.push(".cache");
        base
    };
    p.push("cargo-ff");
    p.push("fingerprints.tsv");
    Some(p)
}

/// FNV-1a 64-bit. Deterministic across runs (unlike `DefaultHasher`).
fn fnv1a(seed: u64, bytes: &[u8]) -> u64 {
    let mut h = seed;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn compute_base_tool_hash(rustfmt_args: &[String]) -> u64 {
    let mut h = FNV_OFFSET_BASIS;
    if let Ok(out) = Command::new(crate::rustfmt_bin()).arg("--version").output() {
        h = fnv1a(h, &out.stdout);
    }
    for arg in rustfmt_args {
        h = fnv1a(h, b"\x00arg\x00");
        h = fnv1a(h, arg.as_bytes());
    }
    h
}

fn hash_config_file(path: &Path) -> u64 {
    let mut h = FNV_OFFSET_BASIS;
    h = fnv1a(h, path.to_string_lossy().as_bytes());
    h = fnv1a(h, b"\x00");
    if let Ok(bytes) = fs::read(path) {
        h = fnv1a(h, &bytes);
    }
    h
}

#[cfg(test)]
mod tests {
    // Tests assert by panicking; `unwrap` is the idiomatic way to fail loudly.
    #![allow(clippy::unwrap_used)]

    use super::{
        Build, Cache, CrateRecord, Fingerprint, build, has_uncacheable_rustfmt_args, read_entries,
    };
    use crate::types::Edition;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn unique_tmp(prefix: &str) -> PathBuf {
        std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()))
    }

    #[test]
    fn build_fingerprints_only_rs_files_and_sums_their_bytes() {
        let dir = unique_tmp("ff-cache-build");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), b"fn a() {}\n").unwrap(); // 10 bytes
        std::fs::write(dir.join("b.rs"), b"fn b() {}\n").unwrap(); // 10 bytes
        std::fs::write(dir.join("README.md"), b"ignored").unwrap();

        let Build {
            fingerprint,
            size_bytes,
        } = build(&dir);
        assert_eq!(
            fingerprint.len(),
            2,
            "only the two .rs files are fingerprinted"
        );
        assert_eq!(
            size_bytes, 20,
            "size proxy sums the .rs bytes, not the .md file"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_then_load_roundtrips_and_salt_guards_against_tool_changes() {
        let dir = unique_tmp("ff-cache-roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tsv = dir.join("fingerprints.tsv");

        let manifest_a = PathBuf::from("/ws-a/crate-a");
        let mut fp_a = Fingerprint::new();
        fp_a.insert(PathBuf::from("/ws-a/crate-a/src/lib.rs"), 42u128);

        let manifest_b = PathBuf::from("/ws-b/crate-b");
        let mut fp_b = Fingerprint::new();
        fp_b.insert(PathBuf::from("/ws-b/crate-b/src/lib.rs"), 99u128);

        let mut cache = Cache {
            path: Some(tsv.clone()),
            base_tool_hash: 0x1111,
            config_hashes: HashMap::new(),
            retained: HashMap::new(),
            pending: HashMap::new(),
        };
        cache.stage(manifest_a.clone(), 0xdead_beef, fp_a.clone());
        cache.commit_and_save().unwrap();

        // A second workspace with a different salt coexists without clobbering ws-a.
        let retained = read_entries(&tsv).unwrap();
        let mut cache2 = Cache {
            path: Some(tsv.clone()),
            base_tool_hash: 0x2222,
            config_hashes: HashMap::new(),
            retained,
            pending: HashMap::new(),
        };
        assert!(cache2.matches(&manifest_a, 0xdead_beef, &fp_a));
        assert!(
            !cache2.matches(&manifest_a, 0x0bad_f00d, &fp_a),
            "a salt mismatch must invalidate that crate"
        );
        cache2.stage(manifest_b.clone(), 0xfeed_face, fp_b.clone());
        cache2.commit_and_save().unwrap();

        let reloaded = read_entries(&tsv).unwrap();
        assert_eq!(
            reloaded.get(&manifest_a),
            Some(&CrateRecord {
                salt: 0xdead_beef,
                fingerprint: fp_a,
            })
        );
        assert_eq!(
            reloaded.get(&manifest_b),
            Some(&CrateRecord {
                salt: 0xfeed_face,
                fingerprint: fp_b,
            })
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crate_salt_changes_on_edition_or_local_config_change() {
        let dir = unique_tmp("ff-cache-salt");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_file = dir.join("rustfmt.toml");
        std::fs::write(&cfg_file, "max_width = 100\n").unwrap();

        let mut cache1 = Cache {
            path: None,
            base_tool_hash: 1,
            config_hashes: HashMap::new(),
            retained: HashMap::new(),
            pending: HashMap::new(),
        };
        let s_2021 = cache1.crate_salt(&[Edition::E2021], Some(&cfg_file));
        let s_2024 = cache1.crate_salt(&[Edition::E2024], Some(&cfg_file));
        let s_no_cfg = cache1.crate_salt(&[Edition::E2021], None);
        assert_ne!(s_2021, s_2024, "edition change must change salt");
        assert_ne!(s_2021, s_no_cfg, "config presence must change salt");

        // Mutating the governing rustfmt.toml must produce a different salt on next run.
        std::fs::write(&cfg_file, "max_width = 80\n").unwrap();
        let mut cache2 = Cache {
            path: None,
            base_tool_hash: 1,
            config_hashes: HashMap::new(),
            retained: HashMap::new(),
            pending: HashMap::new(),
        };
        let s_2021_updated = cache2.crate_salt(&[Edition::E2021], Some(&cfg_file));
        assert_ne!(
            s_2021, s_2021_updated,
            "editing crate-local rustfmt.toml must change salt"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uncacheable_rustfmt_args_disable_cache() {
        assert!(!has_uncacheable_rustfmt_args(&[]));
        assert!(!has_uncacheable_rustfmt_args(&[
            "--config".to_string(),
            "max_width=80".to_string(),
        ]));
        assert!(has_uncacheable_rustfmt_args(&["--verbose".to_string()]));
        assert!(has_uncacheable_rustfmt_args(&["-v".to_string()]));
        assert!(has_uncacheable_rustfmt_args(&["--emit=stdout".to_string()]));
        assert!(has_uncacheable_rustfmt_args(&[
            "--print-config".to_string(),
            "default".to_string(),
        ]));
    }
}
