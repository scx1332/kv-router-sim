//! Scenario presets: the `*.toml` files of a directory, keyed by file stem
//! (`scenarios/homelab-3pc.toml` -> id `homelab-3pc`).
//!
//! Every file is parsed *and* validated (`build_cluster`) when it is loaded,
//! so a broken preset is reported once, at startup, instead of failing the
//! first time someone clicks it in the dashboard.

use lab_sim::{build_cluster, parse_scenario_toml};
use lab_types::{Scenario, ScenarioMeta};
use std::path::{Path, PathBuf};

/// One loaded preset.
#[derive(Debug, Clone)]
pub struct Preset {
    pub id: String,
    pub path: PathBuf,
    pub scenario: Scenario,
}

/// All presets of a directory, plus the files that failed to load.
#[derive(Debug, Clone, Default)]
pub struct Presets {
    pub dir: PathBuf,
    /// Sorted by id.
    pub list: Vec<Preset>,
    /// `(file, why)` for every `*.toml` that did not parse or validate.
    pub errors: Vec<(PathBuf, String)>,
}

impl Presets {
    /// Load every `*.toml` in `dir`. A missing or unreadable directory is
    /// reported in `errors` (the result is then empty) rather than being
    /// fatal: the server is still useful with inline scenarios.
    pub fn load(dir: &Path) -> Presets {
        let mut out = Presets { dir: dir.to_path_buf(), ..Default::default() };
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) => {
                out.errors.push((dir.to_path_buf(), format!("cannot read directory: {e}")));
                return out;
            }
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "toml") && p.is_file())
            .collect();
        paths.sort();
        for path in paths {
            let Some(id) = path.file_stem().and_then(|s| s.to_str()).map(str::to_string) else {
                out.errors.push((path, "file name is not valid UTF-8".into()));
                continue;
            };
            match load_file(&path) {
                Ok(scenario) => out.list.push(Preset { id, path, scenario }),
                Err(e) => out.errors.push((path, e)),
            }
        }
        out
    }

    pub fn get(&self, id: &str) -> Option<&Preset> {
        self.list.iter().find(|p| p.id == id)
    }

    pub fn ids(&self) -> Vec<&str> {
        self.list.iter().map(|p| p.id.as_str()).collect()
    }

    /// What `GET /api/meta` lists.
    pub fn metas(&self) -> Vec<ScenarioMeta> {
        self.list
            .iter()
            .map(|p| ScenarioMeta {
                id: p.id.clone(),
                name: p.scenario.name.clone(),
                description: p.scenario.description.clone(),
            })
            .collect()
    }
}

/// Read, parse and validate one scenario file.
pub fn load_file(path: &Path) -> Result<Scenario, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let scenario = parse_scenario_toml(&text).map_err(|e| e.to_string())?;
    build_cluster(&scenario).map_err(|e| e.to_string())?;
    Ok(scenario)
}

/// The CLI's `<scenario.toml|id>` argument: an existing file path (or
/// anything ending in `.toml`) is read as a file; anything else is a preset
/// id looked up in `dir`.
pub fn resolve(arg: &str, dir: &Path) -> Result<Scenario, String> {
    let as_path = Path::new(arg);
    if as_path.is_file() || arg.ends_with(".toml") {
        return load_file(as_path);
    }
    let presets = Presets::load(dir);
    match presets.get(arg) {
        Some(p) => Ok(p.scenario.clone()),
        None => {
            let mut msg = format!("unknown scenario `{arg}`");
            if presets.list.is_empty() {
                msg.push_str(&format!(" (no presets found in {})", dir.display()));
            } else {
                msg.push_str(&format!(" (presets in {}: {})", dir.display(), presets.ids().join(", ")));
            }
            if let Some((p, e)) = presets.errors.iter().find(|(p, _)| p.file_stem().is_some_and(|s| s == arg)) {
                msg.push_str(&format!("\n{} failed to load: {e}", p.display()));
            }
            Err(msg)
        }
    }
}

/// Default directories: `./<rel>` when it exists (running from the repo
/// root), otherwise the copy in the source tree this binary was built from
/// (handy for `cargo run` from anywhere and for tests).
pub fn default_dir(rel: &str) -> PathBuf {
    let local = PathBuf::from(rel);
    if local.exists() {
        return local;
    }
    let built = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(rel);
    if built.exists() {
        built
    } else {
        local
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_presets_load() {
        let p = Presets::load(&default_dir("scenarios"));
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert!(p.list.len() >= 6);
        assert!(p.get("steady-chat").is_some());
        assert!(p.get("homelab-3pc").is_some());
        let err = resolve("no-such-preset", &p.dir).unwrap_err();
        assert!(err.contains("homelab-3pc"), "{err}");
    }

    #[test]
    fn broken_files_are_reported_not_fatal() {
        let dir = std::env::temp_dir().join(format!("routerlab-presets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("broken.toml"), "name = 1").unwrap();
        std::fs::copy(default_dir("scenarios").join("homelab-3pc.toml"), dir.join("ok.toml")).unwrap();
        let p = Presets::load(&dir);
        assert_eq!(p.ids(), vec!["ok"]);
        assert_eq!(p.errors.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
        let missing = Presets::load(&dir);
        assert!(missing.list.is_empty() && missing.errors.len() == 1);
    }
}
