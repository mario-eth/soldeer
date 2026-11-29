//! Remappings management.
use crate::{
    config::{Dependency, Paths, SoldeerConfig, read_config_deps},
    errors::{LockError, RemappingsError},
    lock::{LockEntry, read_lockfile},
    utils::path_matches,
};
use log::{debug, info};
use path_slash::PathExt as _;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Write as _,
    path::{Path, PathBuf},
};
use toml_edit::{Array, DocumentMut, value};

pub type Result<T> = std::result::Result<T, RemappingsError>;

/// Action to perform on the remappings.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum RemappingsAction {
    /// Add a dependency to the remappings.
    Add(Dependency),

    /// Remove a dependency from the remappings.
    Remove(Dependency),

    /// Update the remappings according to the config file.
    Update,
}

/// Location where to store the remappings, either in `remappings.txt` or the config file
/// (foundry/soldeer).
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum RemappingsLocation {
    /// Store the remappings in a dedicated `remappings.txt` file.
    #[default]
    Txt,

    /// Store the remappings in the `foundry.toml` config file.
    ///
    /// Note that remappings are never stored in the `soldeer.toml` file because foundry wouldn't
    /// be able to read them from there.
    Config,
}

/// Generate the remappings for storing into the `remappings.txt` file.
///
/// If the `remappings_regenerate` option is set to `true`, then any existing remappings are
/// discarded and the remappings are generated from the dependencies in the config file.
///
/// Otherwise, existing remappings are kept, and depending on the action, a remapping entry is added
/// or removed. For the [`RemappingsAction::Update`] action, the existing remappings are merged with
/// the dependencies in the config file.
pub fn remappings_txt(
    action: &RemappingsAction,
    paths: &Paths,
    soldeer_config: &SoldeerConfig,
) -> Result<()> {
    if soldeer_config.remappings_regenerate && paths.remappings.exists() {
        fs::remove_file(&paths.remappings)?;
        debug!(path:? = paths.remappings; "removed existing remappings file");
    }
    let contents = if paths.remappings.exists() {
        debug!(path:? = paths.remappings; "reading existing remappings from remappings.txt file");
        fs::read_to_string(&paths.remappings)?
    } else {
        String::new()
    };
    let existing_remappings: Vec<_> = contents.lines().filter_map(|r| r.split_once('=')).collect();

    let new_remappings = generate_remappings(action, paths, soldeer_config, &existing_remappings)?;

    let mut file = File::create(&paths.remappings)?;
    for remapping in new_remappings {
        writeln!(file, "{remapping}")?;
    }
    debug!(path:? = paths.remappings; "updated remappings.txt file");
    Ok(())
}

/// Generate the remappings for storing into the `foundry.toml` config file.
///
/// If the `remappings_regenerate` option is set to `true`, then any existing remappings are
/// discarded and the remappings are generated from the dependencies in the config file.
///
/// Otherwise, existing remappings are kept, and depending on the action, a remapping entry is added
/// or removed. For the [`RemappingsAction::Update`] action, the existing remappings are merged with
/// the dependencies in the config file.
///
/// The remappings are added to the default profile in all cases, and to any other profile that
/// already has a `remappings key`. If the profile doesn't have a remappings key, it is left
/// untouched.
pub fn remappings_foundry(
    action: &RemappingsAction,
    paths: &Paths,
    soldeer_config: &SoldeerConfig,
) -> Result<()> {
    let contents = fs::read_to_string(&paths.config)?;
    let mut doc: DocumentMut =
        contents.parse::<DocumentMut>().expect("config file should be valid toml");
    let Some(profiles) = doc["profile"].as_table_mut() else {
        // we don't add remappings if there are no profiles
        debug!("no config profile found, skipping remappings generation");
        return Ok(());
    };

    for (name, profile) in profiles.iter_mut() {
        // we normally only edit remappings of profiles which already have a remappings key
        match profile.get_mut("remappings").map(|v| v.as_array_mut()) {
            Some(Some(remappings)) => {
                debug!(name:% = name; "updating remappings for profile");
                let existing_remappings: Vec<_> = remappings
                    .iter()
                    .filter_map(|r| r.as_str())
                    .filter_map(|r| r.split_once('='))
                    .collect();
                let new_remappings =
                    generate_remappings(action, paths, soldeer_config, &existing_remappings)?;
                remappings.clear();
                for remapping in new_remappings {
                    remappings.push(remapping);
                }
                format_array(remappings);
            }
            _ => {
                if name == "default" {
                    debug!("updating remappings for default profile");
                    // except the default profile, where we always add the remappings
                    let new_remappings = generate_remappings(action, paths, soldeer_config, &[])?;
                    let mut array = new_remappings.into_iter().collect::<Array>();
                    format_array(&mut array);
                    profile["remappings"] = value(array);
                }
            }
        }
    }

    fs::write(&paths.config, doc.to_string())?;
    debug!(path:? = paths.config; "remappings updated in config file");

    Ok(())
}

/// Edit the remappings according to the action and the configuration.
///
/// Depending on the configuration, the remappings are either stored in a `remappings.txt` file or
/// in the `foundry.toml` config file.
///
/// Note that if the config is stored in a dedicated `soldeer.toml` file, then the
/// `remappings_location` setting is ignored and the remappings are always stored in a
/// `remappings.txt` file.
pub fn edit_remappings(
    action: &RemappingsAction,
    config: &SoldeerConfig,
    paths: &Paths,
) -> Result<()> {
    if config.remappings_generate {
        if paths.config.to_string_lossy().contains("foundry.toml") {
            match config.remappings_location {
                RemappingsLocation::Txt => {
                    debug!("updating remappings.txt according to config option");
                    remappings_txt(action, paths, config)?;
                }
                RemappingsLocation::Config => {
                    debug!("updating foundry.toml remappings according to config option");
                    if paths.remappings.exists() {
                        fs::remove_file(&paths.remappings)?;
                        info!(path:? = paths.remappings; "removed inactive remappings.txt file");
                    }
                    remappings_foundry(action, paths, config)?;
                }
            }
        } else {
            debug!("updating remappings.txt because config file is soldeer.toml");
            remappings_txt(action, paths, config)?;
        }
    } else {
        debug!("skipping remappings update according to config option");
    }
    Ok(())
}

/// Format the default left part (alias) for a remappings entry.
///
/// The optional `remappings_prefix` setting is prepended to the dependency name, and the
/// version requirement string is appended (after a hyphen) if the `remappings_version` setting is
/// set to `true`. Finally, a trailing slash is added to the alias.
pub fn format_remap_name(soldeer_config: &SoldeerConfig, dependency: &Dependency) -> String {
    let version_suffix = if soldeer_config.remappings_version {
        &format!("-{}", dependency.version_req().replace('=', ""))
    } else {
        ""
    };
    format!("{}{}{}/", soldeer_config.remappings_prefix, dependency.name(), version_suffix)
}

/// Generate the remappings for a given action.
///
/// If the `remappings_regenerate` option is set to `true`, then any existing remappings are
/// discarded and the remappings are generated from the dependencies in the config file.
///
/// Otherwise, existing remappings are kept, and depending on the action, a remapping entry is added
/// or removed. For the [`RemappingsAction::Update`] action, the existing remappings are merged with
/// the dependencies in the config file.
///
/// Dependencies are sorted alphabetically for consistency.
fn generate_remappings(
    action: &RemappingsAction,
    paths: &Paths,
    soldeer_config: &SoldeerConfig,
    existing_remappings: &[(&str, &str)],
) -> Result<Vec<String>> {
    let mut new_remappings = Vec::new();
    // the lockfile is read once here and the entries are reused for all dependencies
    let locked = locked_entries(paths)?;
    if soldeer_config.remappings_regenerate {
        debug!("ignoring existing remappings and recreating from config");
        let (dependencies, _) = read_config_deps(&paths.config)?;
        new_remappings = remappings_from_deps(&dependencies, paths, soldeer_config, &locked)?
            .into_iter()
            .map(|i| i.remapping_string)
            .collect();
    } else {
        match &action {
            RemappingsAction::Remove(remove_dep) => {
                debug!(dep:% = remove_dep; "trying to remove dependency from remappings");
                // only keep items not matching the dependency to remove
                if let Ok(remove_og) = get_install_dir_relative(remove_dep, paths, &locked) {
                    // compare the install directories component-wise: a string prefix
                    // match would also drop another version's remapping (e.g. removing
                    // `lib1-1.0.0` would drop `lib1-1.0.0-rc.1`'s remapping)
                    let remove_install_dir = PathBuf::from(&remove_og);
                    let n_components = install_dir_component_count(paths);
                    for (existing_remapped, existing_og) in existing_remappings {
                        // TODO: make the detection smarter, and match on any path where the version
                        // is semver-compatible too.
                        let existing_install_dir: PathBuf =
                            PathBuf::from(existing_og).components().take(n_components).collect();
                        if existing_install_dir != remove_install_dir {
                            new_remappings.push(format!("{existing_remapped}={existing_og}"));
                        } else {
                            debug!(dep:% = remove_dep; "found existing remapping corresponding to dependency to remove");
                        }
                    }
                } else {
                    debug!(dep:% = remove_dep; "could not find a directory matching the dependency to remove");
                    for (remapped, og) in existing_remappings {
                        new_remappings.push(format!("{remapped}={og}"));
                    }
                }
            }
            RemappingsAction::Add(add_dep) => {
                debug!(dep:% = add_dep; "adding remapping for dependency if necessary");
                // we only add the remapping if it's not already existing, otherwise we keep the old
                // remapping
                let add_remapping = remapping_for_dep(add_dep, paths, soldeer_config, &locked)?;
                let add_dep_og = add_remapping.install_dir.clone();
                let mut found = false; // whether a remapping existed for that dep already
                let n_components = install_dir_component_count(paths);
                for (existing_remapped, existing_og) in existing_remappings {
                    new_remappings.push(format!("{existing_remapped}={existing_og}"));
                    let existing_install_dir: PathBuf =
                        PathBuf::from(existing_og).components().take(n_components).collect();
                    let add_install_dir: PathBuf =
                        PathBuf::from(&add_dep_og).components().take(n_components).collect();
                    if existing_install_dir == add_install_dir {
                        debug!(dep:% = add_dep; "remapping exists already, skipping");
                        found = true;
                    }
                }
                if !found {
                    debug!(dep:% = add_dep; "remapping not found, adding it");
                    new_remappings.push(add_remapping.remapping_string);
                }
            }
            RemappingsAction::Update => {
                // This is where we end up in the `update` command if we don't want to re-generate
                // all remappings. We need to merge existing remappings with the full list of deps.
                // We generate all remappings from the dependencies, then replace existing items.
                debug!(
                    "updating remappings, merging existing ones with the ones generated from config"
                );
                let (dependencies, _) = read_config_deps(&paths.config)?;
                let new_remappings_info =
                    remappings_from_deps(&dependencies, paths, soldeer_config, &locked)?;
                if existing_remappings.is_empty() {
                    debug!("no existing remappings, using the ones from config");
                    new_remappings =
                        new_remappings_info.into_iter().map(|i| i.remapping_string).collect();
                } else {
                    let mut existing_remappings = Vec::from(existing_remappings);
                    for RemappingInfo { remapping_string: item, dependency: dep, install_dir } in
                        new_remappings_info
                    {
                        debug!(dep:% = dep; "trying to find a matching existing remapping for config item");
                        let (_, item_og) =
                            item.split_once('=').expect("remappings should have two parts");
                        // try to find all existing items pointing to a matching dependency folder
                        let mut found = false;
                        let n_components = install_dir_component_count(paths);
                        existing_remappings.retain(|(existing_remapped, existing_og)| {
                            // only keep the components corresponding to the dependency's install
                            // directory (the dependencies folder and the dependency folder)
                            let path: PathBuf =
                                PathBuf::from(existing_og).components().take(n_components).collect();
                            // if path matches, we should update the item's path with the new
                            // one and add it to the final list
                            if path_matches(&dep, &path) {
                                debug!(path = existing_og; "existing remapping matches the config item");
                                let path: PathBuf = PathBuf::from(existing_og)
                                    .components()
                                    .take(n_components)
                                    .collect();
                                // The part of the existing remapping below the install
                                // directory, if any, is a source directory suffix
                                // (e.g. `src/`). With source directory inference enabled,
                                // a suffix whose directory no longer exists in the newly
                                // installed version is stale: drop it and use the freshly
                                // inferred remapping instead, so `foo-1.0.0/src/` does not
                                // become a broken `foo-1.1.0/src/`. Any other existing
                                // suffix is preserved verbatim, including a suffix the
                                // user removed by hand (inference is not permanent).
                                let existing_suffix: PathBuf = PathBuf::from(existing_og)
                                    .components()
                                    .skip(n_components)
                                    .collect();
                                let suffix_stale =
                                    soldeer_config.remappings_infer_source_dir
                                        && !existing_suffix.as_os_str().is_empty()
                                        && !paths
                                            .root
                                            .join(&install_dir)
                                            .join(&existing_suffix)
                                            .is_dir();
                                if suffix_stale {
                                    debug!(path = existing_og; "existing source directory suffix is stale, using the freshly inferred remapping");
                                    new_remappings
                                        .push(format!("{existing_remapped}={item_og}"));
                                } else {
                                    let existing_og_updated = existing_og.replace(
                                        path.to_slash_lossy().as_ref(),
                                        install_dir.as_str(),
                                    );
                                    debug!(new_path = existing_og_updated; "updated remapping path");
                                    new_remappings
                                        .push(format!("{existing_remapped}={existing_og_updated}"));
                                }
                                found = true;
                                // we remove this item from the existing remappings list as it's
                                // been processed
                                return false;
                            }
                            // keep this item to add it to the remappings again later
                            true
                        });
                        if !found {
                            debug!(dep:% = dep;"no existing remapping found for config item, adding it");
                            new_remappings.push(item);
                        }
                    }
                    // add extra existing remappings back
                    for (existing_remapped, existing_og) in existing_remappings {
                        debug!(path = existing_og; "adding extra remapping which was existing but didn't match a config item");
                        new_remappings.push(format!("{existing_remapped}={existing_og}"));
                    }
                }
            }
        }
    }

    // sort the remappings
    new_remappings.sort_unstable();
    Ok(new_remappings)
}

#[derive(Debug, Clone)]
struct RemappingInfo {
    remapping_string: String,
    dependency: Dependency,
    /// Path of the dependency's install directory, relative to the project root, without a
    /// source directory suffix or trailing slash.
    install_dir: String,
}

/// Generate remappings from the dependencies list.
///
/// The remappings are generated in the form `alias/=path/`, where `alias` is the dependency name
/// with an optional prefix and version requirement suffix, and `path` is the relative path to the
/// dependency folder. With `remappings_infer_source_dir` enabled, `path` additionally includes
/// the detected source directory, like `forge remappings` does.
fn remappings_from_deps(
    dependencies: &[Dependency],
    paths: &Paths,
    soldeer_config: &SoldeerConfig,
    locked: &HashMap<String, LockEntry>,
) -> Result<Vec<RemappingInfo>> {
    dependencies
        .par_iter()
        .map(|dependency| remapping_for_dep(dependency, paths, soldeer_config, locked))
        .collect::<Result<Vec<RemappingInfo>>>()
}

/// Build the remapping for a single dependency.
///
/// With `remappings_infer_source_dir` enabled, the detected source directory is appended to the
/// install directory, like `forge remappings` does; otherwise the remapping points at the
/// install directory itself. This is the single shared generation path for the Add branch and
/// [`remappings_from_deps`], so both always produce the same shape.
fn remapping_for_dep(
    dependency: &Dependency,
    paths: &Paths,
    soldeer_config: &SoldeerConfig,
    locked: &HashMap<String, LockEntry>,
) -> Result<RemappingInfo> {
    let dependency_name_formatted = format_remap_name(soldeer_config, dependency); // contains trailing slash
    let relative_path = get_install_dir_relative(dependency, paths, locked)?;
    let mut target = relative_path.clone();
    if soldeer_config.remappings_infer_source_dir {
        let install_dir = paths.root.join(&relative_path);
        if let Some(suffix) = infer_source_dir_suffix(&install_dir) {
            target = format!("{relative_path}/{}", suffix.to_slash_lossy());
        }
    }
    Ok(RemappingInfo {
        remapping_string: format!("{dependency_name_formatted}={target}/"),
        dependency: dependency.clone(),
        install_dir: relative_path,
    })
}

/// Directory names that open a new remapping window (vendored dependencies).
///
/// A `.sol` file found below one of these directories belongs to a nested dependency, not to the
/// package itself, so it must not qualify the package's own source directory (Forge's
/// `lib`/`node_modules` barriers).
const REMAPPING_WINDOW_BARRIERS: [&str; 2] = ["lib", "node_modules"];

/// Directory names that are never scanned for source files (Forge's `no_recurse`).
const NO_RECURSE_DIRS: [&str; 3] = ["test", "tests", "demo"];

/// Infer the source directory suffix for a dependency's install directory, like `forge
/// remappings` does.
///
/// Returns the path of the source directory relative to `install_dir` (`src`, `contracts`,
/// `contracts/src`, …), or `None` if the remapping should point at the install directory
/// itself.
///
/// This is a port of Forge's candidate detection (`Remapping::find_many` in foundry-core): a
/// directory directly containing a `.sol` file is a candidate; a single `src` candidate wins,
/// multiple candidates merge up to their common directory; a merged source ending in
/// `contracts` or `contracts/src` more than one level below the install directory collapses
/// to the install directory itself, because the canonical import path already contains it
/// (the `@chainlink/contracts` case: `contracts/src/v0.8/...`).
///
/// Directories below a `lib`/`node_modules` barrier belong to vendored dependencies and never
/// qualify the top-level suffix. `test`/`tests`/`demo` directories and hidden entries are
/// skipped, symlinks are followed with cycle protection, and directory entries are visited in
/// sorted order so the result is deterministic.
pub fn infer_source_dir_suffix(install_dir: &Path) -> Option<PathBuf> {
    let candidates = collect_source_candidates(install_dir);
    if candidates.is_empty() {
        return None;
    }
    let mut common: Option<PathBuf> = None;
    for candidate in &candidates {
        common = Some(match &common {
            None => candidate.clone(),
            Some(current) => common_path_prefix(current, candidate),
        });
    }
    let common = common?;
    if common.as_os_str().is_empty() {
        return None;
    }
    let components: Vec<String> = common
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    // A source directory ending in `contracts` or `contracts/src` more than one level below
    // the install directory collapses to the install directory itself: the canonical import
    // path already contains it.
    if components.len() > 2 {
        let ends_in_contracts = components.last().is_some_and(|c| c == "contracts");
        let ends_in_contracts_src = components.len() >= 2 &&
            components[components.len() - 2] == "contracts" &&
            components[components.len() - 1] == "src";
        let starts_with_contracts_src = components[0] == "contracts" && components[1] == "src";
        if ends_in_contracts || ends_in_contracts_src || starts_with_contracts_src {
            return None;
        }
    }
    Some(common)
}

/// Collect the directories directly containing a `.sol` file below `install_dir`, as paths
/// relative to `install_dir`.
fn collect_source_candidates(install_dir: &Path) -> Vec<PathBuf> {
    let Ok(root) = fs::canonicalize(install_dir) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(canonical_dir) = fs::canonicalize(&dir) else {
            continue;
        };
        if !visited.insert(canonical_dir) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.filter_map(|entry| entry.ok()).collect();
        entries.sort_by_key(|entry| entry.file_name());
        let mut has_sol = false;
        for entry in &entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let is_file = file_type.is_file() || file_type.is_symlink() && entry.path().is_file();
            if is_file &&
                entry.path().extension().is_some_and(|ext| ext.eq_ignore_ascii_case("sol"))
            {
                has_sol = true;
            }
        }
        if has_sol {
            let relative =
                dir.strip_prefix(&root).map(|path| path.to_path_buf()).unwrap_or_default();
            candidates.push(relative);
        }
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if NO_RECURSE_DIRS.contains(&lower.as_str()) ||
                REMAPPING_WINDOW_BARRIERS.contains(&lower.as_str())
            {
                continue;
            }
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            // only follow symlinks that stay inside the install directory
            if let Ok(canonical) = fs::canonicalize(&path) &&
                !canonical.starts_with(&root)
            {
                continue;
            }
            stack.push(path);
        }
    }
    candidates.sort();
    candidates.dedup();
    candidates
}

/// Longest common path prefix of two relative paths.
fn common_path_prefix(first: &Path, second: &Path) -> PathBuf {
    first
        .components()
        .zip(second.components())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a)
        .collect()
}

/// Map each dependency name found in the lockfile to its entry.
fn locked_entries(paths: &Paths) -> Result<HashMap<String, LockEntry>> {
    Ok(read_lockfile(&paths.lock)?
        .entries
        .into_iter()
        .map(|entry| (entry.name().to_string(), entry))
        .collect())
}

/// Find the install path (relative to project root) for a dependency that was already installed.
///
/// The path is always derived from the lockfile entry, after checking that the entry describes the
/// dependency declared in the config.
///
/// # Errors
/// If the dependency has no lockfile entry, if the entry disagrees with the config, or if the
/// install folder is missing from disk.
fn get_install_dir_relative(
    dependency: &Dependency,
    paths: &Paths,
    locked_entries: &HashMap<String, LockEntry>,
) -> Result<String> {
    let entry = locked_entries
        .get(dependency.name())
        .ok_or_else(|| RemappingsError::DependencyNotFound(dependency.to_string()))?;
    entry
        .matches(dependency)
        .map_err(|source| LockError::Mismatch { dep: dependency.to_string(), source })?;
    let path = entry.install_path(&paths.dependencies);
    if !path.exists() {
        return Err(RemappingsError::DependencyNotFound(dependency.to_string()));
    }
    let path = dunce::canonicalize(path)?;
    Ok(path
        .strip_prefix(&paths.root) // already canonicalized
        .map_err(|_| RemappingsError::DependencyNotFound(dependency.to_string()))?
        .to_slash_lossy()
        .to_string())
}

/// Number of path components of a dependency's install directory relative to the project root.
///
/// This is the number of components of the dependencies folder relative to the project root, plus
/// one for the dependency's own folder. Truncating a remapping path to that many components yields
/// the install directory of the dependency it points to, regardless of how deep the dependencies
/// folder is located.
fn install_dir_component_count(paths: &Paths) -> usize {
    paths.dependencies.strip_prefix(&paths.root).map(|p| p.components().count()).unwrap_or(1) + 1
}

/// Format a TOML array as a multi-line array with indentation in case there is more than one
/// element.
///
/// # Examples
///
/// ```toml
/// [profile.default]
/// remappings = []
/// ```
///
/// ```toml
/// [profile.default]
/// remappings = ["lib1-1.0.0/=dependencies/lib1-1.0.0/"]
/// ```
///
/// ```toml
/// [profile.default]
/// remappings = [
///     "lib1-1.0.0/=dependencies/lib1-1.0.0/",
///     "lib2-2.0.0/=dependencies/lib2-2.0.0/",
/// ]
/// ```
fn format_array(array: &mut Array) {
    array.fmt();
    if (0..=1).contains(&array.len()) {
        array.set_trailing("");
        array.set_trailing_comma(false);
    } else {
        for item in array.iter_mut() {
            item.decor_mut().set_prefix("\n    ");
        }
        array.set_trailing("\n");
        array.set_trailing_comma(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GitDependency, HttpDependency};
    use testdir::testdir;

    #[test]
    fn test_get_install_dir_relative() {
        let dir = testdir!();
        fs::write(dir.join("soldeer.toml"), "[dependencies]\n").unwrap();
        let dependencies_dir = dir.join("dependencies");
        fs::create_dir_all(&dependencies_dir).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::write(
            &paths.lock,
            format!("{}{}", lockfile_contents("dep1", "1.1.1"), git_lockfile_contents("dep2")),
        )
        .unwrap();
        let locked = locked_entries(&paths).unwrap();

        fs::create_dir_all(dependencies_dir.join("dep1-1.1.1")).unwrap();
        let dependency =
            HttpDependency::builder().name("dep1").version_req("^1.0.0").build().into();
        let res = get_install_dir_relative(&dependency, &paths, &locked);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), "dependencies/dep1-1.1.1");

        fs::create_dir_all(dependencies_dir.join("dep2-2.0.0")).unwrap();
        let dependency = GitDependency::builder()
            .name("dep2")
            .version_req("2.0.0")
            .git("git@github.com:test/test.git")
            .build()
            .into();
        let res = get_install_dir_relative(&dependency, &paths, &locked);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), "dependencies/dep2-2.0.0");

        let dependency = HttpDependency::builder().name("dep3").version_req("3.0.0").build().into();
        let res = get_install_dir_relative(&dependency, &paths, &locked);
        assert!(res.is_err(), "{res:?}");
    }

    #[test]
    fn test_get_install_dir_relative_uses_locked_version() {
        let dir = testdir!();
        fs::write(dir.join("soldeer.toml"), "[dependencies]\n").unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("dep1-1.1.1")).unwrap();
        fs::create_dir_all(paths.dependencies.join("dep1-1.2.0")).unwrap();
        fs::write(&paths.lock, lockfile_contents("dep1", "1.2.0")).unwrap();
        let dependency =
            HttpDependency::builder().name("dep1").version_req("^1.0.0").build().into();

        let res = get_install_dir_relative(&dependency, &paths, &locked_entries(&paths).unwrap());
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), "dependencies/dep1-1.2.0");
    }

    #[test]
    fn test_get_install_dir_relative_locked_version_missing() {
        let dir = testdir!();
        fs::write(dir.join("soldeer.toml"), "[dependencies]\n").unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        // a compatible folder is present on disk but it is not the locked one, so it must not be
        // picked up
        fs::create_dir_all(paths.dependencies.join("dep1-1.1.1")).unwrap();
        fs::write(&paths.lock, lockfile_contents("dep1", "1.2.0")).unwrap();
        let dependency =
            HttpDependency::builder().name("dep1").version_req("^1.0.0").build().into();

        let res = get_install_dir_relative(&dependency, &paths, &locked_entries(&paths).unwrap());
        assert!(matches!(res, Err(RemappingsError::DependencyNotFound(_))), "{res:?}");
    }

    #[test]
    fn test_get_install_dir_relative_rejects_mismatched_lock() {
        let dir = testdir!();
        fs::write(dir.join("soldeer.toml"), "[dependencies]\n").unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("dep1-1.2.0")).unwrap();
        fs::write(&paths.lock, lockfile_contents("dep1", "1.2.0")).unwrap();
        // the config requires a version the lockfile entry does not satisfy
        let dependency =
            HttpDependency::builder().name("dep1").version_req("^2.0.0").build().into();

        let res = get_install_dir_relative(&dependency, &paths, &locked_entries(&paths).unwrap());
        assert!(
            matches!(res, Err(RemappingsError::LockError(LockError::Mismatch { .. }))),
            "{res:?}"
        );
    }

    #[test]
    fn test_locked_entries() {
        let dir = testdir!();
        fs::write(dir.join("soldeer.toml"), "[dependencies]\n").unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::write(
            &paths.lock,
            format!("{}{}", lockfile_contents("dep1", "1.2.0"), lockfile_contents("dep2", "2.0.0")),
        )
        .unwrap();

        let res = locked_entries(&paths).unwrap();
        assert_eq!(res.len(), 2);
        assert_eq!(res.get("dep1").map(LockEntry::version), Some("1.2.0"));
        assert_eq!(res.get("dep2").map(LockEntry::version), Some("2.0.0"));
    }

    fn lockfile_contents(name: &str, version: &str) -> String {
        format!(
            r#"[[dependencies]]
name = "{name}"
version = "{version}"
url = "https://example.com/{name}.zip"
checksum = "checksum"
integrity = "integrity"
"#
        )
    }

    /// Write a lockfile containing one HTTP entry per `(name, version)` pair.
    fn write_lock(paths: &Paths, deps: &[(&str, &str)]) {
        let contents: String =
            deps.iter().map(|(name, version)| lockfile_contents(name, version)).collect();
        fs::write(&paths.lock, contents).unwrap();
    }

    fn git_lockfile_contents(name: &str) -> String {
        git_lockfile_contents_version(name, "2.0.0")
    }

    fn git_lockfile_contents_version(name: &str, version: &str) -> String {
        format!(
            r#"[[dependencies]]
name = "{name}"
version = "{version}"
git = "git@github.com:test/test.git"
rev = "78c2f6a1a54db26bab6c3f501854a1564eb3707f"
"#
        )
    }

    #[test]
    fn test_format_remap_name() {
        let dependency =
            HttpDependency::builder().name("dep1").version_req("^1.0.0").build().into();
        let res = format_remap_name(
            &SoldeerConfig {
                remappings_version: false,
                remappings_prefix: String::new(),
                ..Default::default()
            },
            &dependency,
        );
        assert_eq!(res, "dep1/");
        let res = format_remap_name(
            &SoldeerConfig {
                remappings_version: true,
                remappings_prefix: String::new(),
                ..Default::default()
            },
            &dependency,
        );
        assert_eq!(res, "dep1-^1.0.0/");
        let res = format_remap_name(
            &SoldeerConfig {
                remappings_version: false,
                remappings_prefix: "@".to_string(),
                ..Default::default()
            },
            &dependency,
        );
        assert_eq!(res, "@dep1/");
        let res = format_remap_name(
            &SoldeerConfig {
                remappings_version: true,
                remappings_prefix: "@".to_string(),
                ..Default::default()
            },
            &dependency,
        );
        assert_eq!(res, "@dep1-^1.0.0/");

        let dependency =
            HttpDependency::builder().name("dep1").version_req("=1.0.0").build().into();
        let res = format_remap_name(
            &SoldeerConfig {
                remappings_version: true,
                remappings_prefix: String::new(),
                ..Default::default()
            },
            &dependency,
        );
        assert_eq!(res, "dep1-1.0.0/");
    }

    fn write_file(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn test_infer_source_dir_suffix_forge_std() {
        let dir = testdir!();
        let install_dir = dir.join("forge-std-1.9.4");
        write_file(&install_dir.join("src").join("Script.sol"), "pragma solidity ^0.8.0;");
        write_file(&install_dir.join("src").join("Test.sol"), "pragma solidity ^0.8.0;");
        assert_eq!(infer_source_dir_suffix(&install_dir), Some(PathBuf::from("src")));
    }

    #[test]
    fn test_infer_source_dir_suffix_openzeppelin() {
        let dir = testdir!();
        let install_dir = dir.join("openzeppelin-5.0.2");
        write_file(
            &install_dir.join("contracts").join("token").join("ERC20").join("ERC20.sol"),
            "pragma solidity ^0.8.0;",
        );
        write_file(
            &install_dir.join("contracts").join("utils").join("Address.sol"),
            "pragma solidity ^0.8.0;",
        );
        assert_eq!(infer_source_dir_suffix(&install_dir), Some(PathBuf::from("contracts")));
    }

    #[test]
    fn test_infer_source_dir_suffix_flat() {
        let dir = testdir!();
        let install_dir = dir.join("flat-1.0.0");
        write_file(&install_dir.join("Flat.sol"), "pragma solidity ^0.8.0;");
        assert_eq!(infer_source_dir_suffix(&install_dir), None);
    }

    #[test]
    fn test_infer_source_dir_suffix_chainlink() {
        let dir = testdir!();
        let install_dir = dir.join("chainlink-1.0.0");
        write_file(
            &install_dir.join("contracts").join("src").join("v0.8").join("LinkToken.sol"),
            "pragma solidity ^0.8.0;",
        );
        // imports already contain `contracts/src/`, so the remapping points at the root
        assert_eq!(infer_source_dir_suffix(&install_dir), None);
    }

    #[test]
    fn test_infer_source_dir_suffix_monorepo() {
        let dir = testdir!();
        let install_dir = dir.join("monorepo-1.0.0");
        write_file(
            &install_dir.join("contracts").join("src").join("MyContract.sol"),
            "pragma solidity ^0.8.0;",
        );
        assert_eq!(infer_source_dir_suffix(&install_dir), Some(PathBuf::from("contracts/src")));
    }

    #[test]
    fn test_infer_source_dir_suffix_no_sol() {
        let dir = testdir!();
        let install_dir = dir.join("js-1.0.0");
        // a `src/` folder without any `.sol` file is not a source directory
        write_file(&install_dir.join("src").join("index.js"), "module.exports = {};");
        assert_eq!(infer_source_dir_suffix(&install_dir), None);
    }

    #[test]
    fn test_infer_source_dir_suffix_test_only() {
        let dir = testdir!();
        let install_dir = dir.join("pkg-1.0.0");
        write_file(&install_dir.join("test").join("MyTest.t.sol"), "pragma solidity ^0.8.0;");
        write_file(&install_dir.join("tests").join("Other.t.sol"), "pragma solidity ^0.8.0;");
        write_file(&install_dir.join("demo").join("Demo.sol"), "pragma solidity ^0.8.0;");
        write_file(&install_dir.join(".hidden").join("Hidden.sol"), "pragma solidity ^0.8.0;");
        assert_eq!(infer_source_dir_suffix(&install_dir), None);
    }

    #[test]
    fn test_infer_source_dir_suffix_capitalised_src() {
        let dir = testdir!();
        let install_dir = dir.join("pkg-1.0.0");
        write_file(&install_dir.join("Src").join("MyContract.sol"), "pragma solidity ^0.8.0;");
        // case-insensitive match, but the on-disk name is emitted
        assert_eq!(infer_source_dir_suffix(&install_dir), Some(PathBuf::from("Src")));
    }

    #[test]
    fn test_infer_source_dir_suffix_vendored_lib_ignored() {
        let dir = testdir!();
        let install_dir = dir.join("pkg-1.0.0");
        write_file(
            &install_dir.join("lib").join("nested").join("src").join("Nested.sol"),
            "pragma solidity ^0.8.0;",
        );
        // only a vendored dependency has sources: no top-level suffix
        assert_eq!(infer_source_dir_suffix(&install_dir), None);
        // with a top-level src/ as well, the vendored dep does not change it
        write_file(&install_dir.join("src").join("MyContract.sol"), "pragma solidity ^0.8.0;");
        assert_eq!(infer_source_dir_suffix(&install_dir), Some(PathBuf::from("src")));
    }

    #[test]
    #[cfg(unix)]
    fn test_infer_source_dir_suffix_symlink_loop() {
        use std::os::unix::fs::symlink;
        let dir = testdir!();
        let install_dir = dir.join("pkg-1.0.0");
        write_file(&install_dir.join("src").join("MyContract.sol"), "pragma solidity ^0.8.0;");
        // a symlink inside src/ pointing back at the install root must not loop
        symlink(&install_dir, install_dir.join("src").join("loop")).unwrap();
        assert_eq!(infer_source_dir_suffix(&install_dir), Some(PathBuf::from("src")));
    }

    #[test]
    #[cfg(unix)]
    fn test_infer_source_dir_suffix_symlinked_src() {
        use std::os::unix::fs::symlink;
        let dir = testdir!();
        let install_dir = dir.join("pkg-1.0.0");
        write_file(&install_dir.join("real-src").join("MyContract.sol"), "pragma solidity ^0.8.0;");
        symlink(install_dir.join("real-src"), install_dir.join("src")).unwrap();
        assert_eq!(infer_source_dir_suffix(&install_dir), Some(PathBuf::from("src")));
    }

    #[test]
    fn test_remappings_from_deps() {
        let dir = testdir!();
        let config = r#"[dependencies]
dep1 = "^1.0.0"
dep2 = "2.0.0"
dep3 = { version = "foobar", git = "git@github.com:test/test.git", branch = "foobar" }
"#;
        fs::write(dir.join("soldeer.toml"), config).unwrap();
        let dependencies_dir = dir.join("dependencies");
        fs::create_dir_all(&dependencies_dir).unwrap();
        let paths = Paths::from_root(&dir).unwrap();

        fs::create_dir_all(dependencies_dir.join("dep1-1.1.1")).unwrap();
        fs::create_dir_all(dependencies_dir.join("dep2-2.0.0")).unwrap();
        fs::create_dir_all(dependencies_dir.join("dep3-foobar")).unwrap();
        fs::write(
            &paths.lock,
            format!(
                "{}{}{}",
                lockfile_contents("dep1", "1.1.1"),
                lockfile_contents("dep2", "2.0.0"),
                git_lockfile_contents_version("dep3", "foobar")
            ),
        )
        .unwrap();

        let (dependencies, _) = read_config_deps(&paths.config).unwrap();
        let locked = locked_entries(&paths).unwrap();
        let res = remappings_from_deps(&dependencies, &paths, &SoldeerConfig::default(), &locked);
        assert!(res.is_ok(), "{res:?}");
        let res = res.unwrap();
        assert_eq!(res.len(), 3);
        assert_eq!(res[0].remapping_string, "dep1-^1.0.0/=dependencies/dep1-1.1.1/");
        assert_eq!(res[1].remapping_string, "dep2-2.0.0/=dependencies/dep2-2.0.0/");
        assert_eq!(res[2].remapping_string, "dep3-foobar/=dependencies/dep3-foobar/");
    }

    #[test]
    fn test_generate_remappings_add() {
        let dir = testdir!();
        fs::write(dir.join("soldeer.toml"), "[dependencies]\n").unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0"), ("lib2", "1.1.1")]);
        let config = SoldeerConfig::default();
        // empty existing remappings
        let existing_deps = vec![];
        let dep = HttpDependency::builder().name("lib1").version_req("1.0.0").build().into();
        let res = generate_remappings(&RemappingsAction::Add(dep), &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/"]);

        // existing remappings not matching new one
        let existing_deps = vec![("lib1-1.0.0/", "dependencies/lib1-1.0.0/")];
        fs::create_dir_all(paths.dependencies.join("lib2-1.1.1")).unwrap();
        let dep = HttpDependency::builder().name("lib2").version_req("^1.0.0").build().into();
        let res = generate_remappings(&RemappingsAction::Add(dep), &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            res.unwrap(),
            vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/", "lib2-^1.0.0/=dependencies/lib2-1.1.1/"]
        );

        // existing remappings matching the new one
        let existing_deps = vec![("@lib1-1.0.0/foo", "dependencies/lib1-1.0.0/src")];
        let dep = HttpDependency::builder().name("lib1").version_req("1.0.0").build().into();
        let res = generate_remappings(&RemappingsAction::Add(dep), &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), vec!["@lib1-1.0.0/foo=dependencies/lib1-1.0.0/src"]);

        // a pre-release install is not the same dependency directory as the stable install
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0-evil")).unwrap();
        let existing_deps = vec![("lib1/", "dependencies/lib1-1.0.0-evil")];
        let dep = HttpDependency::builder().name("lib1").version_req("1.0.0").build().into();
        let config = SoldeerConfig { remappings_version: false, ..Default::default() };
        let res = generate_remappings(&RemappingsAction::Add(dep), &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            res.unwrap(),
            vec!["lib1/=dependencies/lib1-1.0.0-evil", "lib1/=dependencies/lib1-1.0.0/"]
        );
    }

    #[test]
    fn test_generate_remappings_remove() {
        let dir = testdir!();
        fs::write(dir.join("soldeer.toml"), "[dependencies]\n").unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib2-2.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0"), ("lib2", "2.0.0")]);
        let config = SoldeerConfig::default();
        let existing_deps = vec![
            ("lib1-1.0.0/", "dependencies/lib1-1.0.0/"),
            ("lib2-2.0.0/", "dependencies/lib2-2.0.0/"),
        ];
        let dep = HttpDependency::builder().name("lib1").version_req("1.0.0").build().into();
        let res =
            generate_remappings(&RemappingsAction::Remove(dep), &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), vec!["lib2-2.0.0/=dependencies/lib2-2.0.0/"]);

        // dep does not exist, no error
        let dep = HttpDependency::builder().name("lib3").version_req("1.0.0").build().into();
        let res =
            generate_remappings(&RemappingsAction::Remove(dep), &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            res.unwrap(),
            vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/", "lib2-2.0.0/=dependencies/lib2-2.0.0/"]
        );
    }

    #[test]
    fn test_generate_remappings_update() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "1.0.0"
lib2 = "2.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib2-2.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0"), ("lib2", "2.0.0")]);
        let config = SoldeerConfig::default();
        // all entries are customized
        let existing_deps = vec![
            ("lib1-1.0.0/", "dependencies/lib1-1.0.0/src/"),
            ("lib2/", "dependencies/lib2-2.0.0/"),
        ];
        let res = generate_remappings(&RemappingsAction::Update, &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            res.unwrap(),
            vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/src/", "lib2/=dependencies/lib2-2.0.0/"]
        );

        // one entry is missing
        let existing_deps = vec![("lib1-1.0.0/", "dependencies/lib1-1.0.0/")];
        let res = generate_remappings(&RemappingsAction::Update, &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            res.unwrap(),
            vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/", "lib2-2.0.0/=dependencies/lib2-2.0.0/"]
        );

        // extra entries are kep
        let existing_deps = vec![
            ("lib1-1.0.0/", "dependencies/lib1-1.0.0/"),
            ("lib2-2.0.0/", "dependencies/lib2-2.0.0/"),
            ("lib3/", "dependencies/lib3/"),
        ];
        let res = generate_remappings(&RemappingsAction::Update, &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            res.unwrap(),
            vec![
                "lib1-1.0.0/=dependencies/lib1-1.0.0/",
                "lib2-2.0.0/=dependencies/lib2-2.0.0/",
                "lib3/=dependencies/lib3/"
            ]
        );
    }

    #[test]
    fn test_generate_remappings_add_infers_source_dir() {
        let dir = testdir!();
        fs::write(dir.join("soldeer.toml"), "[dependencies]\n").unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        write_file(
            &paths.dependencies.join("lib1-1.0.0").join("src").join("Lib.sol"),
            "pragma solidity ^0.8.0;",
        );
        write_lock(&paths, &[("lib1", "1.0.0")]);
        let existing_deps = vec![];
        let dep = HttpDependency::builder().name("lib1").version_req("1.0.0").build().into();
        // flag on: the detected source directory is appended
        let config = SoldeerConfig { remappings_infer_source_dir: true, ..Default::default() };
        let res = generate_remappings(&RemappingsAction::Add(dep), &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/src/"]);

        // flag off (default): byte-identical to today
        let dep = HttpDependency::builder().name("lib1").version_req("1.0.0").build().into();
        let res = generate_remappings(
            &RemappingsAction::Add(dep),
            &paths,
            &SoldeerConfig::default(),
            &existing_deps,
        );
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/"]);
    }

    #[test]
    fn test_generate_remappings_update_keeps_user_removed_source_suffix() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "1.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        write_file(
            &paths.dependencies.join("lib1-1.0.0").join("src").join("Lib.sol"),
            "pragma solidity ^0.8.0;",
        );
        write_lock(&paths, &[("lib1", "1.0.0")]);
        let config = SoldeerConfig { remappings_infer_source_dir: true, ..Default::default() };
        // the user removed the inferred suffix by hand: it must never come back
        let existing_deps = vec![("lib1-1.0.0/", "dependencies/lib1-1.0.0/")];
        let res = generate_remappings(&RemappingsAction::Update, &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/"]);
    }

    #[test]
    fn test_generate_remappings_update_keeps_valid_source_suffix() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "^1.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        write_file(
            &paths.dependencies.join("lib1-1.0.0").join("src").join("Lib.sol"),
            "pragma solidity ^0.8.0;",
        );
        write_file(
            &paths.dependencies.join("lib1-1.2.0").join("src").join("Lib.sol"),
            "pragma solidity ^0.8.0;",
        );
        write_lock(&paths, &[("lib1", "1.2.0")]);
        let config = SoldeerConfig { remappings_infer_source_dir: true, ..Default::default() };
        // the new version still has src/: the existing suffix is kept
        let existing_deps = vec![("lib1-1.0.0/", "dependencies/lib1-1.0.0/src/")];
        let res = generate_remappings(&RemappingsAction::Update, &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), vec!["lib1-1.0.0/=dependencies/lib1-1.2.0/src/"]);
    }

    #[test]
    fn test_generate_remappings_update_drops_stale_source_suffix() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "^1.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        write_file(
            &paths.dependencies.join("lib1-1.0.0").join("src").join("Lib.sol"),
            "pragma solidity ^0.8.0;",
        );
        // the new version moved its sources from src/ to contracts/
        write_file(
            &paths.dependencies.join("lib1-1.2.0").join("contracts").join("Lib.sol"),
            "pragma solidity ^0.8.0;",
        );
        write_lock(&paths, &[("lib1", "1.2.0")]);
        let config = SoldeerConfig { remappings_infer_source_dir: true, ..Default::default() };
        let existing_deps = vec![("lib1-1.0.0/", "dependencies/lib1-1.0.0/src/")];
        let res = generate_remappings(&RemappingsAction::Update, &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), vec!["lib1-1.0.0/=dependencies/lib1-1.2.0/contracts/"]);
    }

    #[test]
    fn test_generate_remappings_update_drops_stale_source_suffix_flat() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "^1.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        write_file(
            &paths.dependencies.join("lib1-1.0.0").join("src").join("Lib.sol"),
            "pragma solidity ^0.8.0;",
        );
        // the new version has no source directory at all (flat layout)
        write_file(
            &paths.dependencies.join("lib1-1.2.0").join("Lib.sol"),
            "pragma solidity ^0.8.0;",
        );
        write_lock(&paths, &[("lib1", "1.2.0")]);
        let config = SoldeerConfig { remappings_infer_source_dir: true, ..Default::default() };
        let existing_deps = vec![("lib1-1.0.0/", "dependencies/lib1-1.0.0/src/")];
        let res = generate_remappings(&RemappingsAction::Update, &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), vec!["lib1-1.0.0/=dependencies/lib1-1.2.0/"]);
    }

    #[test]
    fn test_remappings_txt_regenerate_reinfers_source_suffix() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "1.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        write_file(
            &paths.dependencies.join("lib1-1.0.0").join("src").join("Lib.sol"),
            "pragma solidity ^0.8.0;",
        );
        write_lock(&paths, &[("lib1", "1.0.0")]);
        fs::write(dir.join("remappings.txt"), "lib1/=dependencies/lib1-1.0.0/\n").unwrap();
        let config = SoldeerConfig {
            remappings_regenerate: true,
            remappings_infer_source_dir: true,
            ..Default::default()
        };
        let res = remappings_txt(&RemappingsAction::Update, &paths, &config);
        assert!(res.is_ok(), "{res:?}");
        let contents = fs::read_to_string(&paths.remappings).unwrap();
        assert_eq!(contents, "lib1-1.0.0/=dependencies/lib1-1.0.0/src/\n");
    }

    #[test]
    fn test_generate_remappings_remove_keeps_prerelease() {
        let dir = testdir!();
        fs::write(dir.join("soldeer.toml"), "[dependencies]\n").unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0-rc.1")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0")]);
        let config = SoldeerConfig::default();
        let existing_deps = vec![
            ("lib1-1.0.0/", "dependencies/lib1-1.0.0/"),
            ("lib1-1.0.0-rc.1/", "dependencies/lib1-1.0.0-rc.1/"),
        ];
        let dep = HttpDependency::builder().name("lib1").version_req("1.0.0").build().into();
        let res =
            generate_remappings(&RemappingsAction::Remove(dep), &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(res.unwrap(), vec!["lib1-1.0.0-rc.1/=dependencies/lib1-1.0.0-rc.1/"]);
    }

    #[test]
    fn test_remappings_foundry_default_profile_empty() {
        let dir = testdir!();
        let contents = r#"[profile.default]

[dependencies]
lib1 = "1.0.0"
"#;
        fs::write(dir.join("foundry.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0")]);
        let config = SoldeerConfig::default();
        let res = remappings_foundry(&RemappingsAction::Update, &paths, &config);
        assert!(res.is_ok(), "{res:?}");
        let contents = fs::read_to_string(&paths.config).unwrap();
        let doc: DocumentMut = contents.parse::<DocumentMut>().unwrap();
        assert_eq!(
            doc["profile"]["default"]["remappings"]
                .as_array()
                .unwrap()
                .into_iter()
                .map(|i| i.as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/"]
        );
    }

    #[test]
    fn test_remappings_foundry_second_profile_empty() {
        let dir = testdir!();
        let contents = r#"[profile.default]

[profile.local]

[dependencies]
lib1 = "1.0.0"
"#;
        fs::write(dir.join("foundry.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0")]);
        let config = SoldeerConfig::default();
        // should only add remappings to the default profile
        let res = remappings_foundry(&RemappingsAction::Update, &paths, &config);
        assert!(res.is_ok(), "{res:?}");
        let contents = fs::read_to_string(&paths.config).unwrap();
        let doc: DocumentMut = contents.parse::<DocumentMut>().unwrap();
        assert_eq!(
            doc["profile"]["default"]["remappings"]
                .as_array()
                .unwrap()
                .into_iter()
                .map(|i| i.as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/"]
        );
        assert!(!doc["profile"]["local"].as_table().unwrap().contains_key("remappings"));
    }

    #[test]
    fn test_remappings_foundry_two_profiles() {
        let dir = testdir!();
        let contents = r#"[profile.default]
remappings = []

[profile.local]
remappings = []

[dependencies]
lib1 = "1.0.0"
"#;
        fs::write(dir.join("foundry.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0")]);
        let config = SoldeerConfig::default();
        let res = remappings_foundry(&RemappingsAction::Update, &paths, &config);
        assert!(res.is_ok(), "{res:?}");
        let contents = fs::read_to_string(&paths.config).unwrap();
        let doc: DocumentMut = contents.parse::<DocumentMut>().unwrap();
        assert_eq!(
            doc["profile"]["default"]["remappings"]
                .as_array()
                .unwrap()
                .into_iter()
                .map(|i| i.as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/"]
        );
        assert_eq!(
            doc["profile"]["local"]["remappings"]
                .as_array()
                .unwrap()
                .into_iter()
                .map(|i| i.as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["lib1-1.0.0/=dependencies/lib1-1.0.0/"]
        );
    }

    #[test]
    fn test_remappings_foundry_keep_existing() {
        let dir = testdir!();
        let contents = r#"[profile.default]
remappings = ["lib1/=dependencies/lib1-1.0.0/src/"]

[dependencies]
lib1 = "1.0.0"
"#;
        fs::write(dir.join("foundry.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0")]);
        let config = SoldeerConfig::default();
        let res = remappings_foundry(&RemappingsAction::Update, &paths, &config);
        assert!(res.is_ok(), "{res:?}");
        let contents = fs::read_to_string(&paths.config).unwrap();
        let doc: DocumentMut = contents.parse::<DocumentMut>().unwrap();
        assert_eq!(
            doc["profile"]["default"]["remappings"]
                .as_array()
                .unwrap()
                .into_iter()
                .map(|i| i.as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["lib1/=dependencies/lib1-1.0.0/src/"]
        );
    }

    #[test]
    fn test_remappings_txt_keep() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "1.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0")]);
        let remappings = "lib1/=dependencies/lib1-1.0.0/src/\n";
        fs::write(dir.join("remappings.txt"), remappings).unwrap();
        let config = SoldeerConfig::default();
        let res = remappings_txt(&RemappingsAction::Update, &paths, &config);
        assert!(res.is_ok(), "{res:?}");
        let contents = fs::read_to_string(&paths.remappings).unwrap();
        assert_eq!(contents, remappings);
    }

    #[test]
    fn test_remappings_txt_regenerate() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "1.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0")]);
        let remappings = "lib1/=dependencies/lib1-1.0.0/src/\n";
        fs::write(dir.join("remappings.txt"), remappings).unwrap();
        let config = SoldeerConfig { remappings_regenerate: true, ..Default::default() };
        let res = remappings_txt(&RemappingsAction::Update, &paths, &config);
        assert!(res.is_ok(), "{res:?}");
        let contents = fs::read_to_string(&paths.remappings).unwrap();
        assert_eq!(contents, "lib1-1.0.0/=dependencies/lib1-1.0.0/\n");
    }

    #[test]
    fn test_remappings_txt_regenerate_stale_dir() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "^1.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        // other compatible versions are still present on disk but the lockfile resolved to 1.2.0
        for version in ["1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0"] {
            fs::create_dir_all(paths.dependencies.join(format!("lib1-{version}"))).unwrap();
        }
        fs::write(&paths.lock, lockfile_contents("lib1", "1.2.0")).unwrap();
        fs::write(dir.join("remappings.txt"), "lib1/=dependencies/lib1-1.0.0/\n").unwrap();
        let config = SoldeerConfig { remappings_regenerate: true, ..Default::default() };

        let res = remappings_txt(&RemappingsAction::Update, &paths, &config);
        assert!(res.is_ok(), "{res:?}");
        let contents = fs::read_to_string(&paths.remappings).unwrap();
        assert_eq!(contents, "lib1-^1.0.0/=dependencies/lib1-1.2.0/\n");
    }

    #[test]
    fn test_remappings_txt_update_stale_dir() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "^1.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        for version in ["1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0"] {
            fs::create_dir_all(paths.dependencies.join(format!("lib1-{version}"))).unwrap();
        }
        fs::write(&paths.lock, lockfile_contents("lib1", "1.2.0")).unwrap();
        // the existing remapping points to the stale folder and must be re-targeted
        fs::write(dir.join("remappings.txt"), "lib1/=dependencies/lib1-1.0.0/src/\n").unwrap();

        let res = remappings_txt(&RemappingsAction::Update, &paths, &SoldeerConfig::default());
        assert!(res.is_ok(), "{res:?}");
        let contents = fs::read_to_string(&paths.remappings).unwrap();
        assert_eq!(contents, "lib1/=dependencies/lib1-1.2.0/src/\n");
    }

    #[test]
    fn test_remappings_txt_missing() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "1.0.0"
lib2 = "2.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib2-2.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0"), ("lib2", "2.0.0")]);
        let remappings = "lib1/=dependencies/lib1-1.0.0/src/\n";
        fs::write(dir.join("remappings.txt"), remappings).unwrap();
        let config = SoldeerConfig::default();
        let res = remappings_txt(&RemappingsAction::Update, &paths, &config);
        assert!(res.is_ok(), "{res:?}");
        let contents = fs::read_to_string(&paths.remappings).unwrap();
        assert_eq!(
            contents,
            "lib1/=dependencies/lib1-1.0.0/src/\nlib2-2.0.0/=dependencies/lib2-2.0.0/\n"
        );
    }

    #[test]
    fn test_edit_remappings_soldeer_config() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "1.0.0"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0")]);
        // the config gets ignored in this case
        let config =
            SoldeerConfig { remappings_location: RemappingsLocation::Config, ..Default::default() };
        let res = edit_remappings(&RemappingsAction::Update, &config, &paths);
        assert!(res.is_ok(), "{res:?}");
        let contents = fs::read_to_string(&paths.remappings).unwrap();
        assert_eq!(contents, "lib1-1.0.0/=dependencies/lib1-1.0.0/\n");
    }

    #[test]
    fn test_edit_remappings_config_removes_legacy_file() {
        let dir = testdir!();
        let contents = r#"[profile.default]
remappings = []

[dependencies]
lib1 = "1.0.0"
"#;
        fs::write(dir.join("foundry.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib1-1.0.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.0.0")]);
        fs::write(&paths.remappings, "lib1/=dependencies/lib1-old/\n").unwrap();
        let config =
            SoldeerConfig { remappings_location: RemappingsLocation::Config, ..Default::default() };

        edit_remappings(&RemappingsAction::Update, &config, &paths).unwrap();

        assert!(!paths.remappings.exists());
        let foundry = fs::read_to_string(&paths.config).unwrap();
        assert!(foundry.contains("lib1-1.0.0/=dependencies/lib1-1.0.0/"));
    }

    #[test]
    fn test_generate_remappings_update_semver_custom() {
        let dir = testdir!();
        let contents = r#"[dependencies]
lib1 = "1"
lib2 = "2"
"#;
        fs::write(dir.join("soldeer.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        // libs have been updated to newer versions
        fs::create_dir_all(paths.dependencies.join("lib1-1.2.0")).unwrap();
        fs::create_dir_all(paths.dependencies.join("lib2-2.1.0")).unwrap();
        write_lock(&paths, &[("lib1", "1.2.0"), ("lib2", "2.1.0")]);
        let config = SoldeerConfig::default();
        // all entries are customized, using an old version of the libs
        let existing_deps = vec![
            ("lib1-1/", "dependencies/lib1-1.1.1/src/"), // customize right part
            ("lib2/", "dependencies/lib2-2.0.1/src/"),   // customize both sides
        ];
        let res = generate_remappings(&RemappingsAction::Update, &paths, &config, &existing_deps);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            res.unwrap(),
            vec!["lib1-1/=dependencies/lib1-1.2.0/src/", "lib2/=dependencies/lib2-2.1.0/src/"]
        );
    }

    #[test]
    fn test_generate_remappings_duplicates() {
        let dir = testdir!();
        let contents = r#"[profile.default]
remappings = [
    "@openzeppelin-contracts/=dependencies/@openzeppelin-contracts-5.0.2/",
    "@openzeppelin/contracts/=dependencies/@openzeppelin-contracts-5.0.2/",
    "foo/=bar/",
]
libs = ["dependencies"]

[dependencies]
"@openzeppelin-contracts" = "5.0.2"
"#;
        fs::write(dir.join("foundry.toml"), contents).unwrap();
        let paths = Paths::from_root(&dir).unwrap();
        fs::create_dir_all(paths.dependencies.join("@openzeppelin-contracts-5.0.2")).unwrap();
        write_lock(&paths, &[("@openzeppelin-contracts", "5.0.2")]);
        let res = remappings_foundry(
            &RemappingsAction::Update,
            &paths,
            &SoldeerConfig {
                remappings_location: RemappingsLocation::Config,
                ..Default::default()
            },
        );
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(fs::read_to_string(dir.join("foundry.toml")).unwrap(), contents);
    }
}
