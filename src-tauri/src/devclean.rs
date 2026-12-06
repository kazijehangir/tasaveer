//! Developer cache cleanup: finds regenerable iOS / Android build artefacts and
//! caches (Xcode DerivedData, simulators, Gradle caches, AVDs, project `build/`
//! folders, …) and removes the ones the user selects.
//!
//! Safety model:
//! - The scan only ever proposes *children* of a fixed set of well-known cache
//!   roots, or project folders that match a strict build-output rule (e.g. a
//!   `build/` directory that sits next to a `build.gradle`).
//! - `clean_dev_caches` re-validates every path against those same rules on the
//!   backend before touching it, so the frontend can't be used to delete an
//!   arbitrary path.
//! - Simulators are removed through `xcrun simctl delete` so CoreSimulator's
//!   device set stays consistent.
//! - Default removal is Move-to-Trash; permanent deletion is opt-in.

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tauri::Emitter;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Risk {
    /// Pure cache / build output; rebuilt automatically on next build.
    Safe,
    /// Regenerable, but costs something (re-download, lost emulator data, dSYMs).
    Caution,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevCacheItem {
    pub path: String,
    pub label: String,
    pub size_bytes: u64,
    pub risk: Risk,
    pub note: Option<String>,
    /// Set for simulator devices; they are removed via `simctl delete`.
    pub udid: Option<String>,
    /// Last-modified time of the item itself (unix seconds), to tell stale entries apart.
    pub modified_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevCacheCategory {
    pub id: String,
    pub title: String,
    /// "ios" | "android" | "other"
    pub platform: String,
    pub description: String,
    /// How the data comes back if you delete it.
    pub regenerates: String,
    pub items: Vec<DevCacheItem>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevScanReport {
    pub categories: Vec<DevCacheCategory>,
    pub total_bytes: u64,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanTarget {
    pub category_id: String,
    pub path: String,
    pub udid: Option<String>,
    /// Size reported by the scan; used only for the "freed" total.
    #[serde(default)]
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DevCleanResult {
    pub removed_count: usize,
    pub freed_bytes: u64,
    pub skipped: Vec<String>,
    pub errors: Vec<String>,
    pub permanent: bool,
}

#[derive(Debug, Clone, Serialize)]
struct DevCleanProgress {
    id: String,
    phase: String,
    current: usize,
    total: usize,
    current_file: String,
}

// ---------------------------------------------------------------------------
// Well-known locations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DevPaths {
    pub home: PathBuf,
    pub android_sdk: Option<PathBuf>,
}

impl DevPaths {
    pub fn detect() -> Result<Self, String> {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .ok_or("Could not determine home directory")?;

        let mut sdk_candidates: Vec<PathBuf> = Vec::new();
        for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
            if let Some(v) = std::env::var_os(var) {
                sdk_candidates.push(PathBuf::from(v));
            }
        }
        sdk_candidates.push(home.join("Library/Android/sdk"));
        sdk_candidates.push(home.join("Android/Sdk"));
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            sdk_candidates.push(PathBuf::from(local).join("Android").join("Sdk"));
        }
        let android_sdk = sdk_candidates.into_iter().find(|p| p.is_dir());

        Ok(Self { home, android_sdk })
    }

    fn simulator_devices_root(&self) -> PathBuf {
        self.home.join("Library/Developer/CoreSimulator/Devices")
    }

    fn container_root(&self) -> PathBuf {
        self.home.join("Library/Application Support/com.apple.container")
    }

    fn avd_root(&self) -> PathBuf {
        self.home.join(".android/avd")
    }
}

/// How items are listed under a category root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Listing {
    /// Each direct child of the root is an item.
    Children,
    /// Each grandchild is an item (Xcode Archives: `<date>/<name>.xcarchive`).
    Grandchildren,
    /// Direct children ending in `.avd` (companion `.ini` handled on delete).
    AvdDirs,
}

struct FixedCategory {
    id: &'static str,
    title: &'static str,
    platform: &'static str,
    description: &'static str,
    regenerates: &'static str,
    risk: Risk,
    roots: Vec<PathBuf>,
    listing: Listing,
}

fn fixed_categories(p: &DevPaths) -> Vec<FixedCategory> {
    let h = &p.home;
    let xcode = h.join("Library/Developer/Xcode");
    let mut cats = vec![
        FixedCategory {
            id: "xcode_derived_data",
            title: "Xcode DerivedData",
            platform: "ios",
            description: "Intermediate build products, indexes and logs for every project Xcode has built.",
            regenerates: "Rebuilt on the next build (first build will be slower).",
            risk: Risk::Safe,
            roots: vec![xcode.join("DerivedData")],
            listing: Listing::Children,
        },
        FixedCategory {
            id: "xcode_archives",
            title: "Xcode Archives",
            platform: "ios",
            description: "Archived app builds from Product → Archive. Includes dSYMs used to symbolicate crash reports.",
            regenerates: "Not regenerated. Keep archives for builds you shipped if you still need their crash symbols.",
            risk: Risk::Caution,
            roots: vec![xcode.join("Archives")],
            listing: Listing::Grandchildren,
        },
        FixedCategory {
            id: "xcode_device_support",
            title: "Device Support files",
            platform: "ios",
            description: "Debug symbols copied from each iOS / watchOS / tvOS version of devices you've plugged in.",
            regenerates: "Re-copied automatically the next time you connect a device running that OS.",
            risk: Risk::Safe,
            roots: vec![
                xcode.join("iOS DeviceSupport"),
                xcode.join("watchOS DeviceSupport"),
                xcode.join("tvOS DeviceSupport"),
                xcode.join("visionOS DeviceSupport"),
            ],
            listing: Listing::Children,
        },
        FixedCategory {
            id: "xcode_previews",
            title: "SwiftUI Previews",
            platform: "ios",
            description: "Simulator devices and build products used by SwiftUI / #Preview canvases.",
            regenerates: "Rebuilt the next time a preview is rendered.",
            risk: Risk::Safe,
            roots: vec![xcode.join("UserData/Previews")],
            listing: Listing::Children,
        },
        FixedCategory {
            id: "xcode_caches",
            title: "Xcode & Simulator caches",
            platform: "ios",
            description: "Xcode's own cache folder plus CoreSimulator caches (dyld shared caches etc.).",
            regenerates: "Recreated automatically by Xcode and the Simulator.",
            risk: Risk::Safe,
            roots: vec![
                h.join("Library/Caches/com.apple.dt.Xcode"),
                h.join("Library/Developer/CoreSimulator/Caches"),
            ],
            listing: Listing::Children,
        },
        FixedCategory {
            id: "ios_dependency_caches",
            title: "CocoaPods / Carthage / SwiftPM caches",
            platform: "ios",
            description: "Downloaded dependency sources cached by iOS package managers.",
            regenerates: "Re-downloaded on the next `pod install`, `carthage` or package resolve.",
            risk: Risk::Safe,
            roots: vec![
                h.join("Library/Caches/CocoaPods"),
                h.join("Library/Caches/org.carthage.CarthageKit"),
                h.join("Library/Caches/org.swift.swiftpm"),
            ],
            listing: Listing::Children,
        },
        FixedCategory {
            id: "gradle_caches",
            title: "Gradle caches",
            platform: "android",
            description: "Downloaded dependencies, transformed artifacts and per-version Gradle caches.",
            regenerates: "Re-downloaded on the next Gradle build (needs network; first build slower).",
            risk: Risk::Safe,
            roots: vec![h.join(".gradle/caches")],
            listing: Listing::Children,
        },
        FixedCategory {
            id: "gradle_wrapper",
            title: "Gradle wrapper distributions",
            platform: "android",
            description: "Full Gradle distributions downloaded by `gradlew`, one per version your projects have used.",
            regenerates: "Re-downloaded by `gradlew` when a project needs that version.",
            risk: Risk::Safe,
            roots: vec![h.join(".gradle/wrapper/dists")],
            listing: Listing::Children,
        },
        FixedCategory {
            id: "gradle_daemon",
            title: "Gradle daemon logs",
            platform: "android",
            description: "Log files written by Gradle daemons.",
            regenerates: "Nothing to regenerate — logs only.",
            risk: Risk::Safe,
            roots: vec![h.join(".gradle/daemon")],
            listing: Listing::Children,
        },
        FixedCategory {
            id: "android_cache",
            title: "Android SDK cache",
            platform: "android",
            description: "Temporary downloads and metadata cached by the Android SDK tools.",
            regenerates: "Recreated automatically by the SDK manager.",
            risk: Risk::Safe,
            roots: vec![h.join(".android/cache")],
            listing: Listing::Children,
        },
        FixedCategory {
            id: "android_avds",
            title: "Android emulators (AVDs)",
            platform: "android",
            description: "Virtual devices, including their disk images, snapshots and installed apps.",
            regenerates: "Recreate the device in Android Studio's Device Manager; its data and snapshots are lost.",
            risk: Risk::Caution,
            roots: vec![p.avd_root()],
            listing: Listing::AvdDirs,
        },
        FixedCategory {
            id: "other_dev_caches",
            title: "npm / Yarn / Homebrew caches",
            platform: "other",
            description: "Package-manager download caches (used by React Native, Flutter tooling, etc.).",
            regenerates: "Re-downloaded on the next install.",
            risk: Risk::Safe,
            roots: vec![
                h.join(".npm/_cacache"),
                h.join("Library/Caches/Yarn"),
                h.join("Library/Caches/Homebrew"),
            ],
            listing: Listing::Children,
        },
    ];

    cats.push(FixedCategory {
        id: "python_caches",
        title: "Python caches (uv / pip)",
        platform: "other",
        description: "Wheels, source archives and environments cached by uv and pip.",
        regenerates: "Re-downloaded on the next install (`uv cache clean` does the same).",
        risk: Risk::Safe,
        roots: vec![h.join(".cache/uv"), h.join("Library/Caches/pip"), h.join(".cache/pip")],
        listing: Listing::Children,
    });
    cats.push(FixedCategory {
        id: "browser_test_caches",
        title: "Playwright / Puppeteer browsers",
        platform: "other",
        description: "Headless browser builds downloaded for automated testing.",
        regenerates: "Re-downloaded by `npx playwright install` or Puppeteer on the next run.",
        risk: Risk::Safe,
        roots: vec![
            h.join("Library/Caches/ms-playwright"),
            h.join(".cache/ms-playwright"),
            h.join(".cache/puppeteer"),
        ],
        listing: Listing::Children,
    });
    cats.push(FixedCategory {
        id: "user_logs",
        title: "Logs",
        platform: "other",
        description: "Log files apps and developer tools write to `~/Library/Logs`.",
        regenerates: "Nothing to regenerate — logs only.",
        risk: Risk::Safe,
        roots: vec![h.join("Library/Logs")],
        listing: Listing::Children,
    });

    if let Some(sdk) = &p.android_sdk {
        cats.push(FixedCategory {
            id: "android_system_images",
            title: "Android system images",
            platform: "android",
            description: "Emulator OS images downloaded through the SDK Manager.",
            regenerates: "Re-download from Android Studio's SDK Manager. Emulators using an image won't boot without it.",
            risk: Risk::Caution,
            roots: vec![sdk.join("system-images")],
            listing: Listing::Children,
        });
    }
    cats
}

const PROJECT_ANDROID: &str = "android_project_builds";
const PROJECT_IOS: &str = "ios_project_builds";
const PROJECT_UNITY: &str = "unity_project_caches";
const PROJECT_RUST: &str = "rust_project_builds";
const PROJECT_JS: &str = "js_project_deps";
const PROJECT_CATEGORIES: &[&str] = &[PROJECT_ANDROID, PROJECT_IOS, PROJECT_UNITY, PROJECT_RUST, PROJECT_JS];
const SIMULATORS: &str = "ios_simulators";
const SIM_RUNTIMES: &str = "ios_sim_runtimes";
const APPLE_CONTAINER: &str = "apple_container";

/// (title, platform, description, regenerates) for project-folder categories.
fn project_category_meta(id: &str) -> (&'static str, &'static str, &'static str, &'static str) {
    match id {
        PROJECT_ANDROID => (
            "Android project builds",
            "android",
            "`build/`, `.gradle/` and `.cxx/` folders inside your Android / Gradle (and Flutter) projects.",
            "Recreated by the next Gradle build of that project.",
        ),
        PROJECT_IOS => (
            "iOS project builds",
            "ios",
            "Local `build/`, `DerivedData/`, `.build/` and `Pods/` folders inside your Xcode projects.",
            "Recreated by the next build (`pod install` for Pods).",
        ),
        PROJECT_UNITY => (
            "Unity project caches",
            "other",
            "Unity's `Library/` import cache inside each Unity project (used for your iOS / Android game builds).",
            "Unity re-imports every asset the next time the project is opened — this can take a long time.",
        ),
        PROJECT_RUST => (
            "Rust build output",
            "other",
            "`target/` folders next to a `Cargo.toml` (debug and release builds, incremental caches).",
            "Recreated by the next `cargo build` (first build is slow).",
        ),
        _ => (
            "JavaScript dependencies & build caches",
            "other",
            "`node_modules/` and framework caches (`.next/`, `.turbo/`, …) next to a `package.json`.",
            "`npm install` (or yarn / pnpm) restores dependencies; caches rebuild on the next dev/build run.",
        ),
    }
}

// ---------------------------------------------------------------------------
// Project build-output rules
// ---------------------------------------------------------------------------

fn has_any(dir: &Path, names: &[&str]) -> bool {
    names.iter().any(|n| dir.join(n).exists())
}

fn has_extension_child(dir: &Path, exts: &[&str]) -> bool {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten().any(|e| {
                e.path()
                    .extension()
                    .and_then(|x| x.to_str())
                    .map(|x| exts.contains(&x))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

/// If `dir` is a regenerable build-output folder inside a project,
/// returns (category_id, risk, note).
pub fn classify_project_dir(dir: &Path) -> Option<(&'static str, Risk, Option<&'static str>)> {
    let name = dir.file_name()?.to_str()?;
    let parent = dir.parent()?;
    const GRADLE_BUILD: &[&str] = &["build.gradle", "build.gradle.kts"];
    const GRADLE_SETTINGS: &[&str] = &[
        "settings.gradle",
        "settings.gradle.kts",
        "gradlew",
        "build.gradle",
        "build.gradle.kts",
    ];

    match name {
        "build" if has_any(parent, GRADLE_BUILD) => Some((PROJECT_ANDROID, Risk::Safe, None)),
        "build" | ".dart_tool" if has_any(parent, &["pubspec.yaml"]) => Some((
            PROJECT_ANDROID,
            Risk::Safe,
            Some("Flutter build output (Android + iOS) — `flutter build` recreates it"),
        )),
        ".gradle" if has_any(parent, GRADLE_SETTINGS) => Some((PROJECT_ANDROID, Risk::Safe, None)),
        ".cxx" if has_any(parent, GRADLE_BUILD) => {
            Some((PROJECT_ANDROID, Risk::Safe, Some("Native (NDK/CMake) build output")))
        }
        "Pods" if has_any(parent, &["Podfile"]) => Some((
            PROJECT_IOS,
            Risk::Caution,
            Some("Restore with `pod install` (check it isn't committed to git)"),
        )),
        "build" | "DerivedData" if has_extension_child(parent, &["xcodeproj", "xcworkspace"]) => {
            Some((PROJECT_IOS, Risk::Safe, None))
        }
        ".build" if has_any(parent, &["Package.swift"]) => {
            Some((PROJECT_IOS, Risk::Safe, Some("Swift Package Manager build output")))
        }
        "Library" if parent.join("Assets").is_dir() && parent.join("ProjectSettings").is_dir() => Some((
            PROJECT_UNITY,
            Risk::Caution,
            Some("Unity re-imports all assets next time this project opens"),
        )),
        "target" if has_any(parent, &["Cargo.toml"]) => Some((PROJECT_RUST, Risk::Safe, None)),
        "node_modules" if has_any(parent, &["package.json"]) => Some((
            PROJECT_JS,
            Risk::Caution,
            Some("Run `npm install` (or yarn / pnpm) to restore"),
        )),
        ".next" | ".nuxt" | ".turbo" | ".parcel-cache" | ".svelte-kit" | ".angular"
            if has_any(parent, &["package.json"]) =>
        {
            Some((PROJECT_JS, Risk::Safe, None))
        }
        _ => None,
    }
}

// Only skipped when they *don't* match a rule above (e.g. a `Library/` that isn't Unity's).
const SKIP_DIRS: &[&str] = &["node_modules", ".git", ".svn", ".hg", ".idea", ".venv", "venv", "Library"];

fn find_project_build_dirs(roots: &[PathBuf], cancel: &AtomicBool) -> Vec<(PathBuf, PathBuf)> {
    let mut found = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let mut it = walkdir::WalkDir::new(root)
            .follow_links(false)
            .max_depth(8)
            .into_iter();
        while let Some(entry) = it.next() {
            if cancel.load(Ordering::Relaxed) {
                return found;
            }
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            if !entry.file_type().is_dir() || entry.depth() == 0 {
                continue;
            }
            // Matched build outputs are recorded and never descended into.
            if classify_project_dir(entry.path()).is_some() {
                found.push((root.clone(), entry.path().to_path_buf()));
                it.skip_current_dir();
                continue;
            }
            let name = entry.file_name().to_string_lossy();
            // Other hidden folders and unmatched heavy trees aren't worth walking.
            if SKIP_DIRS.contains(&name.as_ref()) || name.starts_with('.') {
                it.skip_current_dir();
            }
        }
    }
    found
}

// ---------------------------------------------------------------------------
// Sizing
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn disk_usage(md: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    md.blocks() * 512
}

#[cfg(not(unix))]
fn disk_usage(md: &fs::Metadata) -> u64 {
    md.len()
}

/// On-disk size of a file or directory tree. Never follows symlinks; counts
/// hard-linked files once.
pub fn path_size(path: &Path, cancel: &AtomicBool) -> u64 {
    let md = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    if !md.is_dir() {
        return disk_usage(&md);
    }
    let mut total = 0u64;
    #[cfg(unix)]
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    for entry in walkdir::WalkDir::new(path).follow_links(false).into_iter().flatten() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let md = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if md.is_file() && md.nlink() > 1 && !seen_inodes.insert((md.dev(), md.ino())) {
                continue;
            }
        }
        total += disk_usage(&md);
    }
    total
}

// ---------------------------------------------------------------------------
// Listing helpers
// ---------------------------------------------------------------------------

const IGNORED_CHILDREN: &[&str] = &[".DS_Store", "CACHEDIR.TAG"];

fn list_children(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    out.retain(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .map(|n| !IGNORED_CHILDREN.contains(&n))
            .unwrap_or(false)
    });
    out.sort();
    out
}

fn list_items(root: &Path, listing: Listing) -> Vec<PathBuf> {
    match listing {
        Listing::Children => list_children(root),
        Listing::Grandchildren => list_children(root)
            .into_iter()
            .filter(|p| p.is_dir() && !fs::symlink_metadata(p).map(|m| m.file_type().is_symlink()).unwrap_or(true))
            .flat_map(|d| list_children(&d))
            .collect(),
        Listing::AvdDirs => list_children(root)
            .into_iter()
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("avd") && p.is_dir())
            .collect(),
    }
}

/// `MyApp-bkqzfjtzyxcfxbaskjxmvgukrlwj` → `MyApp`
fn strip_derived_data_hash(name: &str) -> String {
    if let Some(pos) = name.rfind('-') {
        let suffix = &name[pos + 1..];
        if suffix.len() == 28 && suffix.chars().all(|c| c.is_ascii_lowercase()) {
            return name[..pos].to_string();
        }
    }
    name.to_string()
}

fn read_ini(path: &Path) -> HashMap<String, String> {
    fs::read_to_string(path)
        .map(|s| {
            s.lines()
                .filter_map(|l| {
                    let (k, v) = l.split_once('=')?;
                    Some((k.trim().to_string(), v.trim().to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Map of system-image API folder (e.g. `android-36.1`) → AVD display names using it.
fn system_image_usage(avd_root: &Path) -> HashMap<String, Vec<String>> {
    let mut usage: HashMap<String, Vec<String>> = HashMap::new();
    for avd in list_items(avd_root, Listing::AvdDirs) {
        let cfg = read_ini(&avd.join("config.ini"));
        let name = cfg
            .get("avd.ini.displayname")
            .cloned()
            .unwrap_or_else(|| avd.file_stem().unwrap_or_default().to_string_lossy().to_string());
        if let Some(sysdir) = cfg.get("image.sysdir.1") {
            let mut parts = sysdir.trim_matches('/').split(['/', '\\']);
            if parts.next() == Some("system-images") {
                if let Some(api) = parts.next() {
                    usage.entry(api.to_string()).or_default().push(name);
                }
            }
        }
    }
    usage
}

fn label_for(cat_id: &str, root: &Path, item: &Path) -> String {
    let name = item.file_name().unwrap_or_default().to_string_lossy().to_string();
    match cat_id {
        "xcode_derived_data" => strip_derived_data_hash(&name),
        "xcode_archives" => {
            let date = item
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            format!("{} · {}", date, name.trim_end_matches(".xcarchive"))
        }
        "android_avds" => read_ini(&item.join("config.ini"))
            .get("avd.ini.displayname")
            .cloned()
            .unwrap_or_else(|| name.trim_end_matches(".avd").replace('_', " ")),
        _ => {
            // Multi-root categories: prefix with the root's name for context.
            let root_name = root.file_name().unwrap_or_default().to_string_lossy();
            match cat_id {
                "xcode_device_support" | "xcode_caches" | "ios_dependency_caches"
                | "other_dev_caches" => format!("{} / {}", root_name, name),
                _ => name,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Simulators
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct SimDevice {
    pub udid: String,
    pub name: String,
    pub runtime: String,
    /// Raw id, e.g. `com.apple.CoreSimulator.SimRuntime.iOS-27-1`.
    pub runtime_id: String,
    pub is_available: bool,
    pub state: String,
}

/// `com.apple.CoreSimulator.SimRuntime.iOS-26-5` → `iOS 26.5`
fn pretty_runtime(id: &str) -> String {
    let tail = id.rsplit('.').next().unwrap_or(id);
    match tail.split_once('-') {
        Some((os, ver)) => format!("{} {}", os, ver.replace('-', ".")),
        None => tail.to_string(),
    }
}

pub fn parse_simctl_devices(json: &str) -> Result<Vec<SimDevice>, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let devices = v
        .get("devices")
        .and_then(|d| d.as_object())
        .ok_or("simctl output has no `devices` object")?;
    let mut out = Vec::new();
    for (runtime, list) in devices {
        for d in list.as_array().into_iter().flatten() {
            let udid = d.get("udid").and_then(|x| x.as_str()).unwrap_or_default();
            if !is_valid_udid(udid) {
                continue;
            }
            out.push(SimDevice {
                udid: udid.to_string(),
                name: d.get("name").and_then(|x| x.as_str()).unwrap_or("Simulator").to_string(),
                runtime: pretty_runtime(runtime),
                runtime_id: runtime.clone(),
                is_available: d.get("isAvailable").and_then(|x| x.as_bool()).unwrap_or(true),
                state: d.get("state").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            });
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq)]
pub struct SimRuntime {
    /// Disk-image UUID passed to `simctl runtime delete`.
    pub identifier: String,
    pub runtime_id: String,
    pub label: String,
    pub path: String,
    pub size_bytes: u64,
}

/// Parses `xcrun simctl runtime list -j`; only deletable runtimes are returned.
pub fn parse_simctl_runtimes(json: &str) -> Result<Vec<SimRuntime>, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let obj = v.as_object().ok_or("simctl runtime output is not an object")?;
    let mut out = Vec::new();
    for r in obj.values() {
        let s = |k: &str| r.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
        let identifier = s("identifier");
        if !is_valid_udid(&identifier) || r.get("deletable").and_then(|x| x.as_bool()) == Some(false) {
            continue;
        }
        let runtime_id = s("runtimeIdentifier");
        let build = s("build");
        let mut label = pretty_runtime(&runtime_id);
        if !build.is_empty() {
            label = format!("{} ({})", label, build);
        }
        out.push(SimRuntime {
            path: Some(s("path")).filter(|p| !p.is_empty()).unwrap_or_else(|| format!("/simruntime/{}", identifier)),
            identifier,
            runtime_id,
            label,
            size_bytes: r.get("sizeBytes").and_then(|x| x.as_u64()).unwrap_or(0),
        });
    }
    out.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(out)
}

fn list_sim_runtimes() -> Result<Vec<SimRuntime>, String> {
    let out = std::process::Command::new("xcrun")
        .args(["simctl", "runtime", "list", "-j"])
        .output()
        .map_err(|e| format!("xcrun not available: {}", e))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    parse_simctl_runtimes(&String::from_utf8_lossy(&out.stdout))
}

pub fn is_valid_udid(s: &str) -> bool {
    s.len() == 36
        && s.chars().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn list_simulators() -> Result<Vec<SimDevice>, String> {
    let out = std::process::Command::new("xcrun")
        .args(["simctl", "list", "devices", "-j"])
        .output()
        .map_err(|e| format!("xcrun not available: {}", e))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    parse_simctl_devices(&String::from_utf8_lossy(&out.stdout))
}

// ---------------------------------------------------------------------------
// Scan
// ---------------------------------------------------------------------------

struct Pending {
    cat_idx: usize,
    path: PathBuf,
    label: String,
    risk: Risk,
    note: Option<String>,
    udid: Option<String>,
    /// Size reported by a tool (skips walking `path`).
    known_size: Option<u64>,
    /// Extra folders whose size counts towards this item.
    extra_size: Vec<PathBuf>,
}

fn running_tool_warnings() -> Vec<String> {
    let mut warnings = Vec::new();
    if !cfg!(unix) {
        return warnings;
    }
    let checks: [(&[&str], &str); 4] = [
        (&["-x", "Xcode"], "Xcode is running — quit it before clearing DerivedData or Xcode caches."),
        (&["-x", "Simulator"], "Simulator is running — booted simulators can't be deleted."),
        (&["-f", "Android Studio"], "Android Studio is running — quit it before clearing Gradle or AVD data."),
        (&["-f", "GradleDaemon"], "A Gradle daemon is running — run `./gradlew --stop` before clearing Gradle caches."),
    ];
    for (args, msg) in checks {
        if let Ok(out) = std::process::Command::new("pgrep").args(args).output() {
            if out.status.success() {
                warnings.push(msg.to_string());
            }
        }
    }
    warnings
}

pub fn scan_dev_caches_internal(
    paths: &DevPaths,
    project_roots: &[PathBuf],
    simulators: Option<Result<Vec<SimDevice>, String>>,
    runtimes: Option<Result<Vec<SimRuntime>, String>>,
    on_progress: impl Fn(&str, usize, usize, &str) + Sync,
    cancel: &AtomicBool,
) -> Result<DevScanReport, String> {
    let mut warnings = Vec::new();
    let mut categories: Vec<DevCacheCategory> = Vec::new();
    let mut pending: Vec<Pending> = Vec::new();

    on_progress("discovering", 0, 0, "Looking for developer caches...");

    // 1. Fixed, well-known cache locations.
    let image_usage = system_image_usage(&paths.avd_root());
    for cat in fixed_categories(paths) {
        let cat_idx = categories.len();
        let mut any = false;
        for root in &cat.roots {
            for item in list_items(root, cat.listing) {
                any = true;
                let (mut risk, mut note) = (cat.risk, None);
                if cat.id == "android_system_images" {
                    let api = item.file_name().unwrap_or_default().to_string_lossy().to_string();
                    match image_usage.get(&api) {
                        Some(avds) => note = Some(format!("Used by: {}", avds.join(", "))),
                        None => {
                            risk = Risk::Safe;
                            note = Some("Not used by any emulator".into());
                        }
                    }
                }
                pending.push(Pending {
                    cat_idx,
                    label: label_for(cat.id, root, &item),
                    path: item,
                    risk,
                    note,
                    udid: None,
                    known_size: None,
                    extra_size: vec![],
                });
            }
        }
        if any {
            categories.push(DevCacheCategory {
                id: cat.id.into(),
                title: cat.title.into(),
                platform: cat.platform.into(),
                description: cat.description.into(),
                regenerates: cat.regenerates.into(),
                items: Vec::new(),
                total_bytes: 0,
            });
        }
    }

    // 2. iOS simulators (via simctl so names/runtimes are meaningful).
    let mut runtime_users: HashMap<String, usize> = HashMap::new();
    if let Some(Ok(devs)) = &simulators {
        for d in devs {
            *runtime_users.entry(d.runtime_id.clone()).or_default() += 1;
        }
    }
    if let Some(sims) = simulators {
        match sims {
            Ok(devs) if !devs.is_empty() => {
                let cat_idx = categories.len();
                categories.push(DevCacheCategory {
                    id: SIMULATORS.into(),
                    title: "iOS Simulators".into(),
                    platform: "ios".into(),
                    description: "Simulator devices with their installed apps and data. Devices whose runtime was removed can no longer boot.".into(),
                    regenerates: "Deleted via `simctl delete`. Recreate from Xcode → Devices and Simulators; app data is lost.".into(),
                    items: Vec::new(),
                    total_bytes: 0,
                });
                let root = paths.simulator_devices_root();
                for d in devs {
                    let (risk, note) = if !d.is_available {
                        (Risk::Safe, Some("Runtime no longer installed — this simulator can't boot".to_string()))
                    } else if d.state == "Booted" {
                        (Risk::Caution, Some("Currently booted — shut it down first".to_string()))
                    } else {
                        (Risk::Caution, Some("Erases the apps and data on this simulator".to_string()))
                    };
                    pending.push(Pending {
                        cat_idx,
                        path: root.join(&d.udid),
                        label: format!("{} ({})", d.name, d.runtime),
                        risk,
                        note,
                        udid: Some(d.udid),
                        known_size: None,
                        extra_size: vec![],
                    });
                }
            }
            Ok(_) => {}
            Err(e) => warnings.push(format!("Couldn't list iOS simulators: {}", e)),
        }
    }

    // 2b. Simulator runtimes (multi-GB disk images managed by CoreSimulator).
    match runtimes {
        Some(Ok(rts)) if !rts.is_empty() => {
            let cat_idx = categories.len();
            categories.push(DevCacheCategory {
                id: SIM_RUNTIMES.into(),
                title: "Simulator runtimes".into(),
                platform: "ios".into(),
                description: "Downloaded iOS / watchOS / tvOS simulator OS images. Each one is several GB.".into(),
                regenerates: "Deleted via `simctl runtime delete`. Re-download from Xcode → Settings → Components; simulators on that runtime stop booting until you do.".into(),
                items: Vec::new(),
                total_bytes: 0,
            });
            for r in rts {
                let users = runtime_users.get(&r.runtime_id).copied().unwrap_or(0);
                let (risk, note) = if users == 0 {
                    (Risk::Safe, "No simulators use this runtime".to_string())
                } else {
                    (Risk::Caution, if users == 1 {
                        "1 simulator uses this runtime".to_string()
                    } else {
                        format!("{} simulators use this runtime", users)
                    })
                };
                pending.push(Pending {
                    cat_idx,
                    path: PathBuf::from(&r.path),
                    label: r.label,
                    risk,
                    note: Some(note),
                    udid: Some(r.identifier),
                    known_size: Some(r.size_bytes),
                    extra_size: vec![],
                });
            }
        }
        Some(Err(e)) => warnings.push(format!("Couldn't list simulator runtimes: {}", e)),
        _ => {}
    }

    // 2c. Apple `container` runtime — pruned with its own CLI so its state stays consistent.
    let croot = paths.container_root();
    if croot.is_dir() {
        let cat_idx = categories.len();
        categories.push(DevCacheCategory {
            id: APPLE_CONTAINER.into(),
            title: "Apple container runtime".into(),
            platform: "other".into(),
            description: "Containers and OCI images stored by Apple's `container` tool. Sizes are upper bounds — running containers and images in use are kept.".into(),
            regenerates: "Pruned with `container prune` / `container image prune --all` (needs `container system start`). Images re-pull on next use.".into(),
            items: Vec::new(),
            total_bytes: 0,
        });
        pending.push(Pending {
            cat_idx,
            path: croot.join("containers"),
            label: "Stopped containers".into(),
            risk: Risk::Caution,
            note: Some("Removed with `container prune`".into()),
            udid: None,
            known_size: None,
            extra_size: vec![],
        });
        pending.push(Pending {
            cat_idx,
            path: croot.join("content"),
            label: "Unused images".into(),
            risk: Risk::Caution,
            note: Some("Removed with `container image prune --all`".into()),
            udid: None,
            known_size: None,
            extra_size: vec![croot.join("snapshots")],
        });
    }

    // 3. Build outputs inside the user's project folders.
    for root in project_roots {
        if !root.is_dir() {
            warnings.push(format!("Project folder not found: {}", root.display()));
        }
    }
    on_progress("discovering", 0, 0, "Searching project folders for build outputs...");
    let mut project_cat: HashMap<&'static str, usize> = HashMap::new();
    for (root, dir) in find_project_build_dirs(project_roots, cancel) {
        let Some((cat_id, risk, note)) = classify_project_dir(&dir) else { continue };
        let cat_idx = *project_cat.entry(cat_id).or_insert_with(|| {
            let (title, platform, description, regenerates) = project_category_meta(cat_id);
            categories.push(DevCacheCategory {
                id: cat_id.into(),
                title: title.into(),
                platform: platform.into(),
                description: description.into(),
                regenerates: regenerates.into(),
                items: Vec::new(),
                total_bytes: 0,
            });
            categories.len() - 1
        });
        let rel = dir.strip_prefix(&root).unwrap_or(&dir);
        let root_name = root.file_name().unwrap_or_default().to_string_lossy();
        pending.push(Pending {
            cat_idx,
            label: format!("{}/{}", root_name, rel.to_string_lossy()),
            path: dir,
            risk,
            note: note.map(String::from),
            udid: None,
            known_size: None,
            extra_size: vec![],
        });
    }

    if cancel.load(Ordering::Relaxed) {
        return Err("Scan cancelled".into());
    }

    // 4. Size everything in parallel.
    let total = pending.len();
    let done = AtomicUsize::new(0);
    let sizes: Vec<u64> = pending
        .par_iter()
        .map(|p| {
            if cancel.load(Ordering::Relaxed) {
                return 0;
            }
            let s = match p.known_size {
                Some(k) => k,
                None => path_size(&p.path, cancel) + p.extra_size.iter().map(|x| path_size(x, cancel)).sum::<u64>(),
            };
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            on_progress("sizing", n, total, &p.label);
            s
        })
        .collect();

    if cancel.load(Ordering::Relaxed) {
        return Err("Scan cancelled".into());
    }

    for (p, size) in pending.into_iter().zip(sizes) {
        if size == 0 {
            continue;
        }
        let modified_secs = fs::symlink_metadata(&p.path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        let cat = &mut categories[p.cat_idx];
        cat.total_bytes += size;
        cat.items.push(DevCacheItem {
            path: p.path.to_string_lossy().to_string(),
            label: p.label,
            size_bytes: size,
            risk: p.risk,
            note: p.note,
            udid: p.udid,
            modified_secs,
        });
    }

    categories.retain(|c| !c.items.is_empty());
    for c in &mut categories {
        c.items.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));
    }
    categories.sort_by(|a, b| b.total_bytes.cmp(&a.total_bytes));
    let total_bytes = categories.iter().map(|c| c.total_bytes).sum();

    Ok(DevScanReport { categories, total_bytes, warnings })
}

// ---------------------------------------------------------------------------
// Validation + clean
// ---------------------------------------------------------------------------

fn is_clean_absolute(p: &Path) -> bool {
    p.is_absolute()
        && p.components().all(|c| !matches!(c, Component::ParentDir | Component::CurDir))
}

/// Re-checks on the backend that `target` is something the scan could have
/// proposed. Returns the validated path.
pub fn validate_target(paths: &DevPaths, target: &CleanTarget) -> Result<PathBuf, String> {
    let path = PathBuf::from(&target.path);
    if !is_clean_absolute(&path) {
        return Err(format!("Refusing non-normalised path: {}", target.path));
    }

    // Runtimes live in system locations; only the UUID matters (simctl does the work).
    if target.category_id == SIM_RUNTIMES {
        return match target.udid.as_deref() {
            Some(id) if is_valid_udid(id) => Ok(path),
            _ => Err(format!("Invalid simulator runtime target: {}", target.path)),
        };
    }

    if !path.starts_with(&paths.home) || path == paths.home {
        return Err(format!("Refusing path outside home folder: {}", target.path));
    }

    if target.category_id == SIMULATORS {
        let udid = target.udid.as_deref().unwrap_or_default();
        if !is_valid_udid(udid) || path != paths.simulator_devices_root().join(udid) {
            return Err(format!("Invalid simulator target: {}", target.path));
        }
        return Ok(path);
    }

    if target.category_id == APPLE_CONTAINER {
        let root = paths.container_root();
        return if path == root.join("containers") || path == root.join("content") {
            Ok(path)
        } else {
            Err(format!("Invalid container target: {}", target.path))
        };
    }

    if PROJECT_CATEGORIES.contains(&target.category_id.as_str()) {
        let md = fs::symlink_metadata(&path).map_err(|e| format!("{}: {}", target.path, e))?;
        if md.file_type().is_symlink() || !md.is_dir() {
            return Err(format!("Not a build folder: {}", target.path));
        }
        return match classify_project_dir(&path) {
            Some((cat, _, _)) if cat == target.category_id => Ok(path),
            _ => Err(format!("Not a recognised build-output folder: {}", target.path)),
        };
    }

    let cat = fixed_categories(paths)
        .into_iter()
        .find(|c| c.id == target.category_id)
        .ok_or_else(|| format!("Unknown category: {}", target.category_id))?;

    let parent = path.parent().ok_or("Path has no parent")?;
    let ok = cat.roots.iter().any(|root| match cat.listing {
        Listing::Children => parent == root,
        Listing::Grandchildren => parent.parent() == Some(root.as_path()),
        Listing::AvdDirs => {
            parent == root && path.extension().and_then(|e| e.to_str()) == Some("avd")
        }
    });
    if !ok {
        return Err(format!("{} is not inside {}", target.path, cat.title));
    }
    Ok(path)
}

/// AVDs live as `<name>.avd/` plus a sibling `.ini` whose `path=` points at it.
fn avd_companion_inis(avd_dir: &Path) -> Vec<PathBuf> {
    let Some(root) = avd_dir.parent() else { return vec![] };
    list_children(root)
        .into_iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("ini"))
        .filter(|ini| {
            let cfg = read_ini(ini);
            let by_path = cfg.get("path").map(|p| Path::new(p) == avd_dir).unwrap_or(false);
            let by_rel = cfg
                .get("path.rel")
                .map(|p| Path::new(p).file_name() == avd_dir.file_name())
                .unwrap_or(false);
            let by_stem = ini.file_stem() == avd_dir.file_stem();
            by_path || by_rel || by_stem
        })
        .collect()
}

fn remove_path(path: &Path, permanent: bool) -> Result<(), String> {
    let md = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if permanent {
        if md.is_dir() {
            fs::remove_dir_all(path).map_err(|e| e.to_string())
        } else {
            fs::remove_file(path).map_err(|e| e.to_string())
        }
    } else {
        trash::delete(path).map_err(|e| e.to_string())
    }
}

/// The CLI invocation that removes a tool-managed item, or None for plain paths.
fn tool_command(paths: &DevPaths, t: &CleanTarget, path: &Path) -> Option<Vec<String>> {
    let v = |a: &[&str]| Some(a.iter().map(|s| s.to_string()).collect());
    let id = t.udid.as_deref().unwrap_or_default();
    match t.category_id.as_str() {
        SIMULATORS => v(&["xcrun", "simctl", "delete", id]),
        SIM_RUNTIMES => v(&["xcrun", "simctl", "runtime", "delete", id]),
        APPLE_CONTAINER if path == paths.container_root().join("containers") => v(&["container", "prune"]),
        APPLE_CONTAINER => v(&["container", "image", "prune", "--all"]),
        _ => None,
    }
}

fn run_tool(argv: &[String]) -> Result<(), String> {
    let out = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

pub fn clean_dev_caches_internal(
    paths: &DevPaths,
    targets: &[CleanTarget],
    permanent: bool,
    run_tool: impl Fn(&[String]) -> Result<(), String>,
    on_progress: impl Fn(usize, usize, &str),
    cancel: &AtomicBool,
) -> DevCleanResult {
    let mut result = DevCleanResult { permanent, ..Default::default() };
    let total = targets.len();

    for (i, t) in targets.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            result.skipped.extend(targets[i..].iter().map(|t| format!("{} (cancelled)", t.path)));
            break;
        }
        on_progress(i, total, &t.path);

        let path = match validate_target(paths, t) {
            Ok(p) => p,
            Err(e) => {
                result.skipped.push(e);
                continue;
            }
        };
        let tool = tool_command(paths, t, &path);
        if tool.is_none() && fs::symlink_metadata(&path).is_err() {
            result.skipped.push(format!("{} (already gone)", t.path));
            continue;
        }

        let outcome = if let Some(argv) = tool {
            // Tool-managed items are always removed permanently; there is no Trash option.
            run_tool(&argv).map_err(|e| format!("`{}` failed: {}", argv.join(" "), e))
        } else {
            let companions = if t.category_id == "android_avds" {
                avd_companion_inis(&path)
            } else {
                vec![]
            };
            remove_path(&path, permanent).and_then(|_| {
                for ini in companions {
                    remove_path(&ini, permanent)?;
                }
                Ok(())
            })
        };

        match outcome {
            Ok(()) => {
                result.removed_count += 1;
                result.freed_bytes += t.size_bytes;
            }
            Err(e) => result.errors.push(format!("{}: {}", t.path, e)),
        }
    }
    on_progress(total, total, "");
    result
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

fn emit_progress(app: &tauri::AppHandle, id: &str, phase: &str, current: usize, total: usize, file: &str) {
    let _ = app.emit(
        "devclean-progress",
        DevCleanProgress {
            id: id.to_string(),
            phase: phase.to_string(),
            current,
            total,
            current_file: file.to_string(),
        },
    );
}

/// Common places people keep code; only the ones that exist are returned.
pub fn default_project_roots_for(home: &Path) -> Vec<String> {
    ["dev", "Developer", "Projects", "projects", "code", "Code", "src", "repos", "workspace"]
        .iter()
        .map(|d| home.join(d))
        .filter(|p| p.is_dir())
        .map(|p| p.to_string_lossy().to_string())
        .collect()
}

#[tauri::command]
pub fn default_project_roots() -> Result<Vec<String>, String> {
    Ok(default_project_roots_for(&DevPaths::detect()?.home))
}

#[tauri::command]
pub async fn scan_dev_caches(
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, crate::state::AppState>,
    project_roots: Vec<String>,
    operation_id: String,
) -> Result<DevScanReport, String> {
    let cancel: Arc<AtomicBool> = state.register_token(&operation_id);
    let app = app_handle.clone();
    let op = operation_id.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        let paths = DevPaths::detect()?;
        let roots: Vec<PathBuf> = project_roots.iter().map(PathBuf::from).collect();
        let mac = cfg!(target_os = "macos");
        let sims = if mac { Some(list_simulators()) } else { None };
        let runtimes = if mac { Some(list_sim_runtimes()) } else { None };
        let mut report = scan_dev_caches_internal(
            &paths,
            &roots,
            sims,
            runtimes,
            |phase, cur, total, file| emit_progress(&app, &op, phase, cur, total, file),
            &cancel,
        )?;
        let mut w = running_tool_warnings();
        w.append(&mut report.warnings);
        report.warnings = w;
        Ok(report)
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    state.remove_token(&operation_id);
    res
}

#[tauri::command]
pub async fn clean_dev_caches(
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, crate::state::AppState>,
    targets: Vec<CleanTarget>,
    permanent: bool,
    operation_id: String,
) -> Result<DevCleanResult, String> {
    let cancel = state.register_token(&operation_id);
    let app = app_handle.clone();
    let op = operation_id.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        let paths = DevPaths::detect()?;
        Ok::<_, String>(clean_dev_caches_internal(
            &paths,
            &targets,
            permanent,
            run_tool,
            |cur, total, file| emit_progress(&app, &op, "cleaning", cur, total, file),
            &cancel,
        ))
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    state.remove_token(&operation_id);
    res
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use tempfile::tempdir;

    fn write(path: &Path, bytes: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![7u8; bytes]).unwrap();
    }

    fn fake_paths(home: &Path) -> DevPaths {
        DevPaths { home: home.to_path_buf(), android_sdk: Some(home.join("Library/Android/sdk")) }
    }

    fn no_progress(_: &str, _: usize, _: usize, _: &str) {}

    fn target(cat: &str, path: &Path) -> CleanTarget {
        CleanTarget { category_id: cat.into(), path: path.to_string_lossy().into(), udid: None, size_bytes: 10 }
    }

    #[test]
    fn parses_simctl_runtimes() {
        let json = r#"{
          "E187C80A-3B29-4B86-84E7-6F89A395544B": {"build":"24A94425","deletable":true,"identifier":"E187C80A-3B29-4B86-84E7-6F89A395544B",
            "path":"/System/Library/AssetsV2/x/AssetData","runtimeIdentifier":"com.apple.CoreSimulator.SimRuntime.iOS-27-1","sizeBytes":7874743137},
          "11111111-2222-3333-4444-555555555555": {"deletable":false,"identifier":"11111111-2222-3333-4444-555555555555",
            "runtimeIdentifier":"com.apple.CoreSimulator.SimRuntime.iOS-18-0","sizeBytes":1},
          "bad": {"deletable":true,"identifier":"not-a-uuid","sizeBytes":1}
        }"#;
        let rts = parse_simctl_runtimes(json).unwrap();
        assert_eq!(rts.len(), 1);
        assert_eq!(rts[0].label, "iOS 27.1 (24A94425)");
        assert_eq!(rts[0].size_bytes, 7_874_743_137);
        assert!(parse_simctl_runtimes("[]").is_err());
    }

    #[test]
    fn tool_managed_targets_validate_and_map_to_commands() {
        let dir = tempdir().unwrap();
        let p = fake_paths(dir.path());
        let mut rt = target(SIM_RUNTIMES, Path::new("/System/Library/AssetsV2/x"));
        rt.udid = Some("E187C80A-3B29-4B86-84E7-6F89A395544B".into());
        let path = validate_target(&p, &rt).unwrap();
        assert_eq!(
            tool_command(&p, &rt, &path).unwrap().join(" "),
            "xcrun simctl runtime delete E187C80A-3B29-4B86-84E7-6F89A395544B"
        );
        rt.udid = Some("; rm -rf ~".into());
        assert!(validate_target(&p, &rt).is_err());

        let croot = p.container_root();
        let c = target(APPLE_CONTAINER, &croot.join("containers"));
        assert_eq!(tool_command(&p, &c, &validate_target(&p, &c).unwrap()).unwrap().join(" "), "container prune");
        let i = target(APPLE_CONTAINER, &croot.join("content"));
        assert_eq!(
            tool_command(&p, &i, &validate_target(&p, &i).unwrap()).unwrap().join(" "),
            "container image prune --all"
        );
        assert!(validate_target(&p, &target(APPLE_CONTAINER, &croot.join("kernels"))).is_err());
        assert!(validate_target(&p, &target(APPLE_CONTAINER, &croot)).is_err());

        // Plain path categories have no tool command.
        let dd = target("xcode_derived_data", &dir.path().join("Library/Developer/Xcode/DerivedData/A"));
        assert!(tool_command(&p, &dd, Path::new(&dd.path)).is_none());
    }

    #[test]
    fn classifies_unity_rust_and_js_dirs() {
        let dir = tempdir().unwrap();
        let unity = dir.path().join("game");
        fs::create_dir_all(unity.join("Assets")).unwrap();
        fs::create_dir_all(unity.join("ProjectSettings")).unwrap();
        fs::create_dir_all(unity.join("Library")).unwrap();
        let (cat, risk, _) = classify_project_dir(&unity.join("Library")).unwrap();
        assert_eq!((cat, risk), (PROJECT_UNITY, Risk::Caution));

        let plain = dir.path().join("plain/Library");
        fs::create_dir_all(&plain).unwrap();
        assert!(classify_project_dir(&plain).is_none());

        let rust = dir.path().join("tool");
        write(&rust.join("Cargo.toml"), 1);
        fs::create_dir_all(rust.join("target")).unwrap();
        assert_eq!(classify_project_dir(&rust.join("target")).unwrap().0, PROJECT_RUST);
        fs::create_dir_all(dir.path().join("java/target")).unwrap();
        assert!(classify_project_dir(&dir.path().join("java/target")).is_none());

        let web = dir.path().join("web");
        write(&web.join("package.json"), 1);
        fs::create_dir_all(web.join("node_modules")).unwrap();
        fs::create_dir_all(web.join(".next")).unwrap();
        assert_eq!(classify_project_dir(&web.join("node_modules")).unwrap().1, Risk::Caution);
        assert_eq!(classify_project_dir(&web.join(".next")).unwrap().1, Risk::Safe);

        // Validation uses the same rules for every project category.
        let p = fake_paths(dir.path());
        assert!(validate_target(&p, &target(PROJECT_UNITY, &unity.join("Library"))).is_ok());
        assert!(validate_target(&p, &target(PROJECT_UNITY, &plain)).is_err());
        assert!(validate_target(&p, &target(PROJECT_RUST, &web.join("node_modules"))).is_err());
    }

    #[test]
    fn default_roots_only_existing() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("dev")).unwrap();
        fs::write(dir.path().join("code"), "file, not dir").unwrap();
        let roots = default_project_roots_for(dir.path());
        assert_eq!(roots, vec![dir.path().join("dev").to_string_lossy().to_string()]);
    }

    #[test]
    fn strips_derived_data_hash() {
        assert_eq!(strip_derived_data_hash("MyApp-bkqzfjtzyxcfxbaskjxmvgukrlwj"), "MyApp");
        assert_eq!(strip_derived_data_hash("ModuleCache.noindex"), "ModuleCache.noindex");
        assert_eq!(strip_derived_data_hash("my-app"), "my-app");
    }

    #[test]
    fn udid_validation() {
        assert!(is_valid_udid("5A65BD22-6205-463A-9D83-563B7FCAFBF6"));
        assert!(!is_valid_udid("5A65BD22-6205-463A-9D83-563B7FCAFBF"));
        assert!(!is_valid_udid("../../../../../../etc/passwd-aaaaaaaaaaa"));
        assert!(!is_valid_udid("5A65BD22x6205-463A-9D83-563B7FCAFBF6"));
    }

    #[test]
    fn parses_simctl_json() {
        let json = r#"{"devices":{
            "com.apple.CoreSimulator.SimRuntime.iOS-26-5":[
              {"udid":"076665EB-64BE-4EF5-8E3E-C546B4602BE8","isAvailable":false,"state":"Shutdown","name":"iPhone 17 Pro"}],
            "com.apple.CoreSimulator.SimRuntime.iOS-27-1":[
              {"udid":"5A65BD22-6205-463A-9D83-563B7FCAFBF6","isAvailable":true,"state":"Booted","name":"iPhone Duo"},
              {"udid":"bogus","isAvailable":true,"state":"Shutdown","name":"Bad"}]
        }}"#;
        let mut devs = parse_simctl_devices(json).unwrap();
        devs.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].name, "iPhone 17 Pro");
        assert_eq!(devs[0].runtime, "iOS 26.5");
        assert!(!devs[0].is_available);
        assert_eq!(devs[1].state, "Booted");
        assert!(parse_simctl_devices("not json").is_err());
    }

    #[test]
    fn classifies_project_build_dirs() {
        let dir = tempdir().unwrap();
        let android = dir.path().join("myapp-android");
        write(&android.join("settings.gradle.kts"), 1);
        write(&android.join("app/build.gradle.kts"), 1);
        fs::create_dir_all(android.join("app/build")).unwrap();
        fs::create_dir_all(android.join(".gradle")).unwrap();
        fs::create_dir_all(android.join("app/src/build")).unwrap(); // no gradle file next to it

        let ios = dir.path().join("myapp-ios");
        fs::create_dir_all(ios.join("MyApp.xcodeproj")).unwrap();
        write(&ios.join("Podfile"), 1);
        fs::create_dir_all(ios.join("build")).unwrap();
        fs::create_dir_all(ios.join("Pods")).unwrap();

        let flutter = dir.path().join("flutterapp");
        write(&flutter.join("pubspec.yaml"), 1);
        fs::create_dir_all(flutter.join("build")).unwrap();
        assert_eq!(classify_project_dir(&flutter.join("build")).unwrap().0, PROJECT_ANDROID);

        let lone = dir.path().join("docs/build");
        fs::create_dir_all(&lone).unwrap();

        assert_eq!(classify_project_dir(&android.join("app/build")).unwrap().0, PROJECT_ANDROID);
        assert_eq!(classify_project_dir(&android.join(".gradle")).unwrap().0, PROJECT_ANDROID);
        assert!(classify_project_dir(&android.join("app/src/build")).is_none());
        assert_eq!(classify_project_dir(&ios.join("build")).unwrap().0, PROJECT_IOS);
        let pods = classify_project_dir(&ios.join("Pods")).unwrap();
        assert_eq!(pods.1, Risk::Caution);
        assert!(classify_project_dir(&lone).is_none());
    }

    #[test]
    fn scan_finds_caches_projects_and_simulators() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let p = fake_paths(home);

        write(&home.join("Library/Developer/Xcode/DerivedData/MyApp-bkqzfjtzyxcfxbaskjxmvgukrlwj/Build/x.o"), 5000);
        write(&home.join("Library/Developer/Xcode/Archives/2026-11-10/MyApp 1.0.xcarchive/Info.plist"), 3000);
        write(&home.join(".gradle/caches/modules-2/files/a.jar"), 4000);
        write(&home.join(".gradle/caches/CACHEDIR.TAG"), 10);
        write(&home.join(".android/avd/Pixel_9a.avd/config.ini"),
              0);
        fs::write(
            home.join(".android/avd/Pixel_9a.avd/config.ini"),
            "avd.ini.displayname=Pixel 9a\nimage.sysdir.1=system-images/android-37/google_apis/arm64-v8a/\n",
        )
        .unwrap();
        write(&home.join(".android/avd/Pixel_9a.avd/userdata.img"), 8000);
        write(&home.join("Library/Android/sdk/system-images/android-37/google_apis/system.img"), 6000);
        write(&home.join("Library/Android/sdk/system-images/android-30/default/system.img"), 6000);
        write(&home.join("Library/Developer/CoreSimulator/Devices/076665EB-64BE-4EF5-8E3E-C546B4602BE8/data/x"), 2000);

        write(&home.join("Library/Application Support/com.apple.container/containers/c1/rootfs.img"), 2000);
        write(&home.join("Library/Application Support/com.apple.container/content/blobs/x"), 2000);
        write(&home.join("Library/Application Support/com.apple.container/snapshots/s/x"), 2000);
        write(&home.join(".cache/uv/wheels-v5/pkg.whl"), 3000);

        let projects = home.join("dev");
        write(&projects.join("cool/package.json"), 1);
        write(&projects.join("game/Assets/a.png"), 1);
        write(&projects.join("game/ProjectSettings/p.asset"), 1);
        write(&projects.join("game/Library/ArtifactDB"), 9000);
        write(&projects.join("notes/Library/x"), 9000); // not Unity: ignored
        write(&projects.join("tool/Cargo.toml"), 1);
        write(&projects.join("tool/target/debug/tool"), 9000);
        write(&projects.join("cool/app/build.gradle"), 1);
        write(&projects.join("cool/app/build/outputs/app.apk"), 7000);
        write(&projects.join("cool/node_modules/pkg/build.gradle"), 1);
        write(&projects.join("cool/node_modules/pkg/build/x"), 7000);

        let sims = vec![SimDevice {
            udid: "076665EB-64BE-4EF5-8E3E-C546B4602BE8".into(),
            name: "iPhone 17 Pro".into(),
            runtime: "iOS 26.5".into(),
            runtime_id: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".into(),
            is_available: false,
            state: "Shutdown".into(),
        }];

        let report = scan_dev_caches_internal(
            &p,
            &[projects.clone()],
            Some(Ok(sims)),
            Some(Ok(vec![
                SimRuntime {
                    identifier: "E187C80A-3B29-4B86-84E7-6F89A395544B".into(),
                    runtime_id: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".into(),
                    label: "iOS 26.5 (X)".into(),
                    path: "/System/Library/AssetsV2/a".into(),
                    size_bytes: 9_000,
                },
                SimRuntime {
                    identifier: "E07961D5-FE13-4055-9D85-1A230EC0013D".into(),
                    runtime_id: "com.apple.CoreSimulator.SimRuntime.iOS-27-0".into(),
                    label: "iOS 27.0 (Y)".into(),
                    path: "/System/Library/AssetsV2/b".into(),
                    size_bytes: 8_000,
                },
            ])),
            no_progress,
            &AtomicBool::new(false),
        )
        .unwrap();

        let cat = |id: &str| report.categories.iter().find(|c| c.id == id).unwrap_or_else(|| panic!("missing {}", id));

        assert_eq!(cat("xcode_derived_data").items[0].label, "MyApp");
        assert_eq!(cat("xcode_archives").items[0].label, "2026-11-10 · MyApp 1.0");
        assert!(cat("gradle_caches").items.iter().all(|i| !i.path.ends_with("CACHEDIR.TAG")));
        assert_eq!(cat("android_avds").items[0].label, "Pixel 9a");

        let images = &cat("android_system_images").items;
        let used = images.iter().find(|i| i.label == "android-37").unwrap();
        let unused = images.iter().find(|i| i.label == "android-30").unwrap();
        assert_eq!(used.risk, Risk::Caution);
        assert!(used.note.as_deref().unwrap().contains("Pixel 9a"));
        assert_eq!(unused.risk, Risk::Safe);

        let sim = &cat(SIMULATORS).items[0];
        assert_eq!(sim.risk, Risk::Safe);
        assert_eq!(sim.udid.as_deref(), Some("076665EB-64BE-4EF5-8E3E-C546B4602BE8"));

        let rts = &cat(SIM_RUNTIMES).items;
        let used = rts.iter().find(|r| r.label.starts_with("iOS 26.5")).unwrap();
        let unused = rts.iter().find(|r| r.label.starts_with("iOS 27.0")).unwrap();
        assert_eq!((used.risk, used.size_bytes), (Risk::Caution, 9_000));
        assert_eq!(used.note.as_deref(), Some("1 simulator uses this runtime"));
        assert_eq!(unused.risk, Risk::Safe);

        let container = &cat(APPLE_CONTAINER).items;
        assert_eq!(container.len(), 2);
        let images = container.iter().find(|i| i.label == "Unused images").unwrap();
        assert!(images.size_bytes >= 3000, "content + snapshots counted: {}", images.size_bytes);

        assert_eq!(cat(PROJECT_UNITY).items[0].label, "dev/game/Library");
        assert_eq!(cat(PROJECT_RUST).items[0].label, "dev/tool/target");
        let js: Vec<_> = cat(PROJECT_JS).items.iter().map(|i| i.label.clone()).collect();
        assert!(js.contains(&"dev/cool/node_modules".to_string()), "{:?}", js);
        assert!(!js.iter().any(|l| l.contains("node_modules/")), "nested matches must not be listed: {:?}", js);
        assert!(cat("python_caches").items.iter().any(|i| i.label.ends_with("wheels-v5")));

        let builds = &cat(PROJECT_ANDROID).items;
        assert_eq!(builds.len(), 1, "builds inside node_modules must not be listed: {:?}", builds);
        assert!(report.categories.iter().all(|c| c.items.iter().all(|i| !i.path.contains("notes/Library"))));
        assert_eq!(builds[0].label, "dev/cool/app/build");

        assert_eq!(report.total_bytes, report.categories.iter().map(|c| c.total_bytes).sum::<u64>());
        assert!(report.total_bytes > 0);
    }

    #[test]
    fn validate_rejects_paths_outside_known_roots() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let p = fake_paths(home);
        let dd = home.join("Library/Developer/Xcode/DerivedData");
        write(&dd.join("A-x/f"), 10);
        write(&home.join("Documents/important.txt"), 10);

        assert!(validate_target(&p, &target("xcode_derived_data", &dd.join("A-x"))).is_ok());
        // Root itself is never a target.
        assert!(validate_target(&p, &target("xcode_derived_data", &dd)).is_err());
        // Wrong category for the path.
        assert!(validate_target(&p, &target("gradle_caches", &dd.join("A-x"))).is_err());
        // Escape attempts.
        assert!(validate_target(&p, &target("xcode_derived_data", &dd.join("../../../../Documents"))).is_err());
        assert!(validate_target(&p, &target("xcode_derived_data", &home.join("Documents"))).is_err());
        assert!(validate_target(&p, &target(PROJECT_ANDROID, &home.join("Documents"))).is_err());
        assert!(validate_target(&p, &target("made_up", &dd.join("A-x"))).is_err());
        assert!(validate_target(&p, &target("xcode_derived_data", Path::new("/etc/A-x"))).is_err());

        // Simulators must match udid + devices root.
        let udid = "076665EB-64BE-4EF5-8E3E-C546B4602BE8";
        let mut sim = target(SIMULATORS, &p.simulator_devices_root().join(udid));
        sim.udid = Some(udid.into());
        assert!(validate_target(&p, &sim).is_ok());
        sim.path = home.join("Documents").to_string_lossy().into();
        assert!(validate_target(&p, &sim).is_err());
    }

    #[test]
    fn clean_removes_valid_targets_and_skips_invalid() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let p = fake_paths(home);

        let dd_item = home.join("Library/Developer/Xcode/DerivedData/A-x");
        write(&dd_item.join("f"), 10);
        let avd = home.join(".android/avd/Pixel_9a.avd");
        write(&avd.join("userdata.img"), 10);
        fs::write(home.join(".android/avd/Pixel_9a_API_37.ini"), format!("path={}\n", avd.display())).unwrap();
        fs::write(home.join(".android/avd/Other.ini"), "path=/elsewhere/Other.avd\n").unwrap();
        let precious = home.join("Documents/keep");
        write(&precious.join("f"), 10);

        let udid = "076665EB-64BE-4EF5-8E3E-C546B4602BE8";
        let mut sim = target(SIMULATORS, &p.simulator_devices_root().join(udid));
        sim.udid = Some(udid.into());

        let deleted_sims = RefCell::new(Vec::new());
        let res = clean_dev_caches_internal(
            &p,
            &[
                target("xcode_derived_data", &dd_item),
                target("android_avds", &avd),
                target("xcode_derived_data", &precious),
                sim,
            ],
            true,
            |argv| {
                deleted_sims.borrow_mut().push(argv.join(" "));
                Ok(())
            },
            |_, _, _| {},
            &AtomicBool::new(false),
        );

        assert_eq!(res.removed_count, 3, "{:?}", res);
        assert_eq!(res.freed_bytes, 30);
        assert_eq!(res.skipped.len(), 1);
        assert!(res.errors.is_empty());
        assert!(!dd_item.exists());
        assert!(!avd.exists());
        assert!(!home.join(".android/avd/Pixel_9a_API_37.ini").exists());
        assert!(home.join(".android/avd/Other.ini").exists());
        assert!(precious.exists());
        assert_eq!(deleted_sims.borrow().as_slice(), [format!("xcrun simctl delete {}", udid)]);
    }

    #[test]
    fn clean_honours_cancellation() {
        let dir = tempdir().unwrap();
        let p = fake_paths(dir.path());
        let item = dir.path().join(".gradle/caches/modules-2");
        write(&item.join("f"), 10);
        let res = clean_dev_caches_internal(
            &p,
            &[target("gradle_caches", &item)],
            true,
            |_: &[String]| Ok(()),
            |_, _, _| {},
            &AtomicBool::new(true),
        );
        assert_eq!(res.removed_count, 0);
        assert_eq!(res.skipped.len(), 1);
        assert!(item.exists());
    }

    #[test]
    fn path_size_counts_tree_and_ignores_symlink_targets() {
        let dir = tempdir().unwrap();
        let tree = dir.path().join("tree");
        write(&tree.join("a"), 10_000);
        write(&tree.join("sub/b"), 10_000);
        let outside = dir.path().join("outside");
        write(&outside.join("big"), 100_000);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, tree.join("link")).unwrap();

        let size = path_size(&tree, &AtomicBool::new(false));
        assert!(size >= 20_000, "size {}", size);
        assert!(size < 100_000, "followed a symlink: {}", size);
    }
}

