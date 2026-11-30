//! Updates Aplot-owned components using the bundled installer and verified release metadata.
//! The setup wizard's installer installs every version. External installations are never touched.
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::Mutex,
};

const CATALOG: &str = include_str!("../installer/components.json");
const BASALT_REPOSITORY: &str = "jesdga95/basalt";
const LLAMA_REPOSITORY: &str = "ggml-org/llama.cpp";
const CODEX_REPOSITORY: &str = "openai/codex";
const STRATA_REPOSITORY: &str = "Niko1221/Strata";
const HERMES_REPOSITORY: &str = "NousResearch/hermes-agent";
const CLAUDE_RELEASES: &str = "https://downloads.claude.ai/claude-code-releases";
const MAX_HERMES_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
static UPDATING: Mutex<()> = Mutex::const_new(());
const RELEASE_REFRESH_INTERVAL: Duration = Duration::from_secs(10 * 60);
static RELEASE_CATALOG: Mutex<Option<(Instant, Value)>> = Mutex::const_new(None);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentUpdate {
    id: String,
    installed_version: Option<String>,
    available_version: String,
    update_available: bool,
    /// Known only when the component has a single download; Strata picks a GPU-specific build.
    download_bytes: Option<u64>,
    repository: String,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentUpdateState {
    reviewed_at: String,
    installer_available: bool,
    components: Vec<ComponentUpdate>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentUpdateResult {
    id: String,
    previous_version: Option<String>,
    version: String,
    path: String,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateEvent {
    id: String,
    stage: String,
    title: String,
    percent: Option<f64>,
    downloaded: Option<u64>,
    total: Option<u64>,
}

fn catalog() -> Value {
    serde_json::from_str(CATALOG).unwrap_or(Value::Null)
}
fn catalog_item<'a>(catalog: &'a Value, id: &str) -> Option<&'a Value> {
    catalog["components"]
        .as_array()?
        .iter()
        .find(|item| item["id"] == id)
}
fn catalog_item_mut<'a>(catalog: &'a mut Value, id: &str) -> Option<&'a mut Value> {
    catalog["components"]
        .as_array_mut()?
        .iter_mut()
        .find(|item| item["id"] == id)
}
fn stable_release_version(release: &Value) -> Option<&str> {
    if release["draft"] != false || release["prerelease"] != false {
        return None;
    }
    let version = release["tag_name"].as_str()?.strip_prefix('v')?;
    numeric_release_version(version).then_some(version)
}

fn numeric_release_version(version: &str) -> bool {
    let numbers: Vec<_> = version.split('.').collect();
    numbers.len() == 3
        && numbers
            .iter()
            .all(|n| n.bytes().all(|c| c.is_ascii_digit()) && n.parse::<u64>().is_ok())
}

fn apply_basalt_release(catalog: &mut Value, release: &Value) -> Option<()> {
    let version = stable_release_version(release)?;
    let tag = format!("v{version}");
    let filename = format!("basalt-{tag}-windows-x64.zip");
    let artifact = release_asset(release, BASALT_REPOSITORY, &tag, &filename)?;
    apply_binary_release(catalog, "basalt", version, artifact)
}

fn sha256_digest(value: &str) -> Option<String> {
    (value.len() == 64 && value.bytes().all(|c| c.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

fn release_asset(release: &Value, repository: &str, tag: &str, filename: &str) -> Option<Value> {
    let url = format!("https://github.com/{repository}/releases/download/{tag}/{filename}");
    let asset = release["assets"].as_array()?.iter().find(|item| {
        item["name"].as_str() == Some(filename)
            && item["browser_download_url"].as_str() == Some(url.as_str())
    })?;
    let digest = sha256_digest(asset["digest"].as_str()?.strip_prefix("sha256:")?)?;
    let size = asset["size"].as_u64().filter(|size| *size > 0)?;
    Some(serde_json::json!({"url": url, "sha256": digest, "size": size}))
}

fn newer_item<'a>(catalog: &'a mut Value, id: &str, version: &str) -> Option<&'a mut Value> {
    let item = catalog_item_mut(catalog, id)?;
    if !is_newer(version, item["version"].as_str()?) {
        return None;
    }
    Some(item)
}

fn apply_binary_release(
    catalog: &mut Value,
    id: &str,
    version: &str,
    artifact: Value,
) -> Option<()> {
    let item = newer_item(catalog, id, version)?;
    item["version"] = version.into();
    item["artifacts"]["binary"] = artifact;
    Some(())
}

fn apply_hermes_release(catalog: &mut Value, release: &Value) -> Option<()> {
    let version = stable_release_version(release)?;
    let item = newer_item(catalog, "hermes", version)?;
    item["version"] = version.into();
    // GitHub generates the source ZIP. Resolve the tag and materialize it only on install.
    item["artifacts"]["source"] = Value::Null;
    Some(())
}

fn llama_build_tag(tag: &str) -> bool {
    tag.strip_prefix('b').is_some_and(|build| {
        build.bytes().all(|c| c.is_ascii_digit()) && build.parse::<u64>().is_ok()
    })
}

fn apply_llama_release(
    catalog: &mut Value,
    release: &Value,
    stable_pointer: Option<&str>,
) -> Option<()> {
    let tag = release["tag_name"].as_str()?;
    if !llama_build_tag(tag)
        || release["draft"] != false
        || match stable_pointer {
            Some(expected) => tag != expected,
            None => release["prerelease"] != false,
        }
    {
        return None;
    }
    let filename = format!("llama-{tag}-bin-win-vulkan-x64.zip");
    let artifact = release_asset(release, LLAMA_REPOSITORY, tag, &filename)?;
    apply_binary_release(catalog, "llama_cpp", tag, artifact)
}

fn apply_codex_release(catalog: &mut Value, release: &Value) -> Option<()> {
    if release["draft"] != false || release["prerelease"] != false {
        return None;
    }
    let tag = release["tag_name"].as_str()?;
    let version = tag.strip_prefix("rust-v")?;
    if !numeric_release_version(version) {
        return None;
    }
    let artifact = release_asset(
        release,
        CODEX_REPOSITORY,
        tag,
        "codex-package-x86_64-pc-windows-msvc.tar.gz",
    )?;
    let item = newer_item(catalog, "codex", version)?;
    item["version"] = version.into();
    item["artifacts"]["binary"] = artifact;
    item["entry"] = "codex.exe".into();
    Some(())
}

fn apply_claude_manifest(catalog: &mut Value, version: &str, manifest: &Value) -> Option<()> {
    if !numeric_release_version(version) || manifest["version"] != version {
        return None;
    }
    let windows = manifest.pointer("/platforms/win32-x64")?;
    if windows["binary"] != "claude.exe" {
        return None;
    }
    let digest = sha256_digest(windows["checksum"].as_str()?)?;
    let size = windows["size"].as_u64().filter(|size| *size > 0)?;
    let url = format!("{CLAUDE_RELEASES}/{version}/win32-x64/claude.exe");
    let artifact = serde_json::json!({"url": url, "sha256": digest, "size": size});
    apply_binary_release(catalog, "claude", version, artifact)
}

const STRATA_ENGINE_VARIANTS: [(&str, &str); 5] = [
    ("cuda12", "cuda-cuda12"),
    ("cuda13", "cuda-cuda13"),
    ("hip-rdna2", "hip-rdna2"),
    ("hip-rdna3", "hip-rdna3"),
    ("hip-rx9070", "hip-rx9070"),
];

fn apply_strata_release(
    catalog: &mut Value,
    release: &Value,
    install_manifest: &str,
) -> Option<()> {
    stable_release_version(release)?;
    let tag = release["tag_name"].as_str()?;
    // The release tag identifies the desktop app. The installer manifest identifies Control.
    let mut windows = install_manifest.lines().filter_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        match fields.as_slice() {
            ["windows-x86_64", version, name, sha, size] => Some((*version, *name, *sha, *size)),
            _ => None,
        }
    });
    let (version, filename, sha, size) = windows.next()?;
    if windows.next().is_some()
        || !numeric_release_version(version)
        || filename != format!("strata-control-{version}-windows-x86_64.zip")
    {
        return None;
    }
    let control = release_asset(release, STRATA_REPOSITORY, tag, filename)?;
    if control["sha256"] != sha256_digest(sha)?
        || control["size"].as_u64()? != size.parse::<u64>().ok()?
    {
        return None;
    }
    // Accept a coherent set of GPU binaries from the same release. Engine and Control versions can differ.
    let cuda13_suffix = "-windows-x86_64-cuda-cuda13.tar.gz";
    let engine = release["assets"]
        .as_array()?
        .iter()
        .filter_map(|asset| {
            asset["name"]
                .as_str()?
                .strip_prefix("strata-engine-")?
                .strip_suffix(cuda13_suffix)
        })
        .filter(|version| numeric_release_version(version))
        .max_by_key(|version| version_key(version))?;
    let mut artifacts = serde_json::Map::from_iter([("source".into(), control)]);
    for (key, variant) in STRATA_ENGINE_VARIANTS {
        let filename = format!("strata-engine-{engine}-windows-x86_64-{variant}.tar.gz");
        artifacts.insert(
            key.into(),
            release_asset(release, STRATA_REPOSITORY, tag, &filename)?,
        );
    }
    let item = newer_item(catalog, "strata", version)?;
    item["version"] = version.into();
    item["method"] = "strata-control".into();
    item["artifacts"] = Value::Object(artifacts);
    Some(())
}

async fn latest_release(client: &reqwest::Client, repository: &str) -> Option<Value> {
    github_release(client, repository, "latest").await
}

async fn github_release(
    client: &reqwest::Client,
    repository: &str,
    endpoint: &str,
) -> Option<Value> {
    client
        .get(format!(
            "https://api.github.com/repos/{repository}/releases/{endpoint}"
        ))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()
}

async fn verified_release_text(
    client: &reqwest::Client,
    artifact: Value,
    limit: u64,
) -> Option<String> {
    let size = artifact["size"].as_u64().filter(|size| *size <= limit)?;
    let mut response = client
        .get(artifact["url"].as_str()?)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let mut bytes = Vec::with_capacity(size as usize);
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > size as usize - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.len() != size as usize || artifact["sha256"] != format!("{:x}", Sha256::digest(&bytes))
    {
        return None;
    }
    String::from_utf8(bytes).ok()
}

async fn llama_release(client: &reqwest::Client) -> Option<(Value, Option<String>)> {
    let release = latest_release(client, LLAMA_REPOSITORY).await?;
    if release["draft"] != false || release["prerelease"] != false {
        return None;
    }
    let tag = release["tag_name"].as_str()?;
    if llama_build_tag(tag) {
        return Some((release, None));
    }
    stable_release_version(&release)?;
    let pointer = release_asset(&release, LLAMA_REPOSITORY, tag, "nightly-tag.txt")?;
    let body = verified_release_text(client, pointer, 64).await?;
    let build = body.trim();
    if !llama_build_tag(build) {
        return None;
    }
    let build_release = github_release(client, LLAMA_REPOSITORY, &format!("tags/{build}")).await?;
    Some((build_release, Some(build.into())))
}

async fn claude_release(client: &reqwest::Client) -> Option<(String, Value)> {
    let body = client
        .get(format!("{CLAUDE_RELEASES}/stable"))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .text()
        .await
        .ok()?;
    let version = body.trim();
    if !numeric_release_version(version) {
        return None;
    }
    let manifest = client
        .get(format!("{CLAUDE_RELEASES}/{version}/manifest.json"))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    Some((version.into(), manifest))
}

async fn strata_release(client: &reqwest::Client) -> Option<(Value, String)> {
    let release = latest_release(client, STRATA_REPOSITORY).await?;
    stable_release_version(&release)?;
    let tag = release["tag_name"].as_str()?;
    let artifact = release_asset(&release, STRATA_REPOSITORY, tag, "install-manifest.txt")?;
    let manifest = verified_release_text(client, artifact, 4096).await?;
    Some((release, manifest))
}

async fn release_catalog() -> Value {
    // Preload, the Components tab, and its actions share a single refresh.
    // Start from the last verified catalog so a failed feed never hides a known update.
    let mut cache = RELEASE_CATALOG.lock().await;
    if let Some((checked, catalog)) = cache.as_ref() {
        if checked.elapsed() < RELEASE_REFRESH_INTERVAL {
            return catalog.clone();
        }
    }
    let previous = cache
        .as_ref()
        .map(|(_, catalog)| catalog.clone())
        .unwrap_or_else(catalog);
    let refreshed = refresh_catalog(previous).await;
    *cache = Some((Instant::now(), refreshed.clone()));
    refreshed
}

async fn refresh_catalog(mut catalog: Value) -> Value {
    let Ok(client) = reqwest::Client::builder()
        .user_agent("Aplot-Control-LLM")
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return catalog;
    };
    let (basalt, hermes, llama, codex, claude, strata) = tokio::join!(
        latest_release(&client, BASALT_REPOSITORY),
        latest_release(&client, HERMES_REPOSITORY),
        llama_release(&client),
        latest_release(&client, CODEX_REPOSITORY),
        claude_release(&client),
        strata_release(&client),
    );
    if let Some(release) = basalt {
        apply_basalt_release(&mut catalog, &release);
    }
    if let Some(release) = hermes {
        apply_hermes_release(&mut catalog, &release);
    }
    if let Some((release, pointer)) = llama {
        apply_llama_release(&mut catalog, &release, pointer.as_deref());
    }
    if let Some(release) = codex {
        apply_codex_release(&mut catalog, &release);
    }
    if let Some((version, manifest)) = claude {
        apply_claude_manifest(&mut catalog, &version, &manifest);
    }
    if let Some((release, manifest)) = strata {
        apply_strata_release(&mut catalog, &release, &manifest);
    }
    catalog
}

struct InstallerCatalog(PathBuf);

impl InstallerCatalog {
    fn write(root: &std::path::Path, catalog: &Value) -> Result<Self, String> {
        std::fs::create_dir_all(root).map_err(|error| error.to_string())?;
        let file = Self(root.join(format!(".component-catalog-{}.json", uuid::Uuid::new_v4())));
        std::fs::write(&file.0, catalog.to_string()).map_err(|error| error.to_string())?;
        Ok(file)
    }
}

impl Drop for InstallerCatalog {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn prepare_hermes_archive(
    app: &AppHandle,
    root: &std::path::Path,
    version: &str,
) -> Result<Value, String> {
    if !numeric_release_version(version) {
        return Err("Invalid Hermes release version".into());
    }
    let error = |e: reqwest::Error| format!("Hermes download: {e}");
    let client = reqwest::Client::builder()
        .user_agent("Aplot-Control-LLM")
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(300))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 4
                && attempt.url().scheme() == "https"
                && matches!(attempt.url().host_str(), Some("codeload.github.com"))
                && attempt
                    .url()
                    .path()
                    .starts_with("/NousResearch/hermes-agent/zip/")
            {
                attempt.follow()
            } else {
                attempt.error("unexpected Hermes archive redirect")
            }
        }))
        .build()
        .map_err(error)?;
    let tag: Value = client
        .get(format!(
            "https://api.github.com/repos/{HERMES_REPOSITORY}/commits/v{version}"
        ))
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(error)?
        .error_for_status()
        .map_err(error)?
        .json()
        .await
        .map_err(error)?;
    let commit = tag["sha"]
        .as_str()
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or("Invalid Hermes release commit")?;
    let url = format!("https://github.com/{HERMES_REPOSITORY}/archive/{commit}.zip");
    let mut response = client
        .get(&url)
        .send()
        .await
        .map_err(error)?
        .error_for_status()
        .map_err(error)?;
    let total = response.content_length();
    if total.is_some_and(|n| n > MAX_HERMES_ARCHIVE_BYTES) {
        return Err("Hermes source archive exceeds the download limit".into());
    }
    let downloads = root.join("downloads");
    std::fs::create_dir_all(&downloads).map_err(|e| e.to_string())?;
    let staging =
        InstallerCatalog(downloads.join(format!(".hermes-{}.partial", uuid::Uuid::new_v4())));
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging.0)
        .map_err(|e| e.to_string())?;
    let mut sha = Sha256::new();
    let mut size = 0_u64;
    let mut last_progress = None::<std::time::Instant>;
    while let Some(chunk) = response.chunk().await.map_err(error)? {
        size += chunk.len() as u64;
        if size > MAX_HERMES_ARCHIVE_BYTES {
            return Err("Hermes source archive exceeds the download limit".into());
        }
        output.write_all(&chunk).map_err(|e| e.to_string())?;
        sha.update(&chunk);
        if last_progress.is_none_or(|at| at.elapsed() >= Duration::from_millis(200)) {
            last_progress = Some(std::time::Instant::now());
            let total = total.filter(|n| *n > 0);
            let _ = app.emit(
                "components://update",
                UpdateEvent {
                    id: "hermes".into(),
                    stage: "download".into(),
                    title: "Загружаем архив Hermes".into(),
                    percent: total.map(|n| 100.0 * size as f64 / n as f64),
                    downloaded: Some(size),
                    total,
                },
            );
        }
    }
    output.sync_all().map_err(|e| e.to_string())?;
    drop(output);
    if size == 0 || total.is_some_and(|expected| expected != size) {
        return Err("Incomplete Hermes source archive".into());
    }
    {
        let file = std::fs::File::open(&staging.0).map_err(|e| e.to_string())?;
        let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
        for entry in ["pyproject.toml", "uv.lock", "tui_gateway/entry.py"] {
            let file = zip
                .by_name(&format!("hermes-agent-{commit}/{entry}"))
                .map_err(|e| format!("Hermes source archive does not contain {entry}: {e}"))?;
            if !file.is_file() || file.size() == 0 {
                return Err(format!("Invalid Hermes source entry {entry}"));
            }
        }
    }
    // The origin and commit establish identity. The installer rechecks these exact bytes.
    let digest = format!("{:x}", sha.finalize());
    let cached = downloads.join(format!("{digest}.zip"));
    if cached.is_file() {
        let mut existing = std::fs::File::open(&cached).map_err(|e| e.to_string())?;
        let mut cached_sha = Sha256::new();
        std::io::copy(&mut existing, &mut cached_sha).map_err(|e| e.to_string())?;
        if format!("{:x}", cached_sha.finalize()) != digest {
            drop(existing);
            std::fs::remove_file(&cached).map_err(|e| e.to_string())?;
        }
    }
    if !cached.is_file() {
        std::fs::rename(&staging.0, &cached).map_err(|e| e.to_string())?;
    }
    Ok(serde_json::json!({"url": url, "sha256": digest, "size": size}))
}
/// "b11723", "v0.1.50" and "2.1.292" compare by their numeric parts.
fn version_key(version: &str) -> Option<Vec<u64>> {
    let parts: Vec<u64> = version
        .trim_start_matches(|c: char| c.is_ascii_alphabetic())
        .split(['.', '-', '+'])
        .map_while(|part| part.parse().ok())
        .collect();
    (!parts.is_empty()).then_some(parts)
}
fn is_newer(available: &str, installed: &str) -> bool {
    match (version_key(available), version_key(installed)) {
        (Some(a), Some(b)) => a > b,
        _ => available != installed,
    }
}
/// The active Aplot-owned version. "existing" marks a reused external installation.
fn installed_version(id: &str) -> Option<String> {
    crate::components::managed_locations()
        .into_iter()
        .find(|item| item.id == id)
        .filter(|item| !item.version.is_empty() && item.version != "existing")
        .map(|item| {
            if id == "strata" {
                if let Some(version) = strata_package_version(std::path::Path::new(&item.path)) {
                    return version;
                }
            }
            item.version
        })
}

// Legacy stores sometimes named the installation after the GPU engine. Read
// the same build metadata as Strata's own terminal without spawning Python.
pub(crate) fn strata_package_version(root: &std::path::Path) -> Option<String> {
    let read_json =
        |name| serde_json::from_slice::<Value>(&std::fs::read(root.join(name)).ok()?).ok();
    let version = |value: &Value, key: &str| {
        value[key]
            .as_str()
            .filter(|s| numeric_release_version(s))
            .map(str::to_owned)
    };
    if let Some(build) = read_json("BUNDLE.json")
        .filter(|bundle| bundle["component"] == "strata-control")
        .and_then(|bundle| version(&bundle, "version"))
    {
        return Some(build);
    }
    if let Ok(text) = std::fs::read_to_string(root.join("VERSION")) {
        let build = text.trim();
        if numeric_release_version(build) {
            return Some(build.to_owned());
        }
    }
    if let Ok(cmake) = std::fs::read_to_string(root.join("CMakeLists.txt")) {
        if let Some(build) = cmake_strata_version(&cmake) {
            return Some(build.to_owned());
        }
    }
    read_json("aplot-component.json").and_then(|marker| version(&marker, "packageVersion"))
}

fn cmake_strata_version(cmake: &str) -> Option<&str> {
    let (_, project) = cmake.split_once("project(")?;
    let (declaration, _) = project.split_once(')')?;
    let mut tokens = declaration.split_whitespace();
    if !tokens.next()?.eq_ignore_ascii_case("strata") {
        return None;
    }
    let version = tokens.skip_while(|token| *token != "VERSION").nth(1)?;
    numeric_release_version(version).then_some(version)
}
fn installer_dir(app: &AppHandle) -> Option<PathBuf> {
    let has_script = |dir: &PathBuf| dir.join("Install-Components.ps1").is_file();
    app.path()
        .resource_dir()
        .ok()
        .map(|dir| dir.join("installer"))
        .filter(has_script)
        .or_else(|| {
            cfg!(debug_assertions)
                .then(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("installer"))
                .filter(has_script)
        })
}
fn state_for(catalog: &Value, installer_available: bool) -> ComponentUpdateState {
    let components = catalog["components"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = item["id"].as_str()?.to_string();
                    let available = item["version"].as_str()?.to_string();
                    let installed = installed_version(&id);
                    let artifacts = item["artifacts"].as_object();
                    let download_bytes = artifacts
                        .filter(|map| map.len() == 1)
                        .and_then(|map| map.values().next()?["size"].as_u64())
                        .filter(|size| *size > 0);
                    Some(ComponentUpdate {
                        update_available: installed
                            .as_deref()
                            .is_some_and(|current| is_newer(&available, current)),
                        installed_version: installed,
                        available_version: available,
                        download_bytes,
                        repository: item["repository"].as_str().unwrap_or_default().into(),
                        id,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    ComponentUpdateState {
        reviewed_at: catalog["reviewedAt"].as_str().unwrap_or_default().into(),
        installer_available,
        components,
    }
}

#[tauri::command]
pub async fn component_update_state(app: AppHandle) -> Result<ComponentUpdateState, String> {
    let available = installer_dir(&app).is_some();
    let catalog = if available {
        release_catalog().await
    } else {
        catalog()
    };
    tauri::async_runtime::spawn_blocking(move || state_for(&catalog, available))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn update_component(
    app: AppHandle,
    operations: State<'_, crate::strata_engine_update::StrataEngineOperationLock>,
    legacy: State<'_, crate::process::ProcessState>,
    runs: State<'_, crate::runs::RunManager>,
    id: String,
) -> Result<ComponentUpdateResult, String> {
    let _busy = UPDATING
        .try_lock()
        .map_err(|_| "component-maintenance-busy")?;
    let catalog = release_catalog().await;
    let item = catalog_item(&catalog, &id).ok_or("component-unknown")?;
    let version = item["version"].as_str().unwrap_or_default().to_string();
    let previous = installed_version(&id).ok_or("component-not-owned")?;
    if !is_newer(&version, &previous) {
        return Err("component-up-to-date".into());
    }
    let path = run_installer(&app, &operations, &legacy, &runs, &id, &catalog).await?;
    Ok(ComponentUpdateResult {
        id,
        previous_version: Some(previous),
        version,
        path,
    })
}

/// Installs an Aplot-managed copy. Any external installation stays on disk.
#[tauri::command]
pub async fn install_component(
    app: AppHandle,
    operations: State<'_, crate::strata_engine_update::StrataEngineOperationLock>,
    legacy: State<'_, crate::process::ProcessState>,
    runs: State<'_, crate::runs::RunManager>,
    id: String,
) -> Result<ComponentUpdateResult, String> {
    let _busy = UPDATING
        .try_lock()
        .map_err(|_| "component-maintenance-busy")?;
    let catalog = release_catalog().await;
    let item = catalog_item(&catalog, &id).ok_or("component-unknown")?;
    let version = item["version"].as_str().unwrap_or_default().to_string();
    if installed_version(&id).is_some() {
        return Err("component-already-installed".into());
    }
    let path = run_installer(&app, &operations, &legacy, &runs, &id, &catalog).await?;
    Ok(ComponentUpdateResult {
        id,
        previous_version: None,
        version,
        path,
    })
}

/// Runs Install-Components.ps1 for one component and returns the installed path.
async fn run_installer(
    app: &AppHandle,
    operations: &crate::strata_engine_update::StrataEngineOperationLock,
    legacy: &crate::process::ProcessState,
    runs: &crate::runs::RunManager,
    id: &str,
    releases: &Value,
) -> Result<String, String> {
    let script = installer_dir(app)
        .ok_or("component-installer-missing")?
        .join("Install-Components.ps1");
    let root = crate::components::store_root().ok_or("component-store-unavailable")?;
    let mut installer_catalog = catalog();
    let item = catalog_item_mut(&mut installer_catalog, id).ok_or("component-unknown")?;
    *item = catalog_item(releases, id)
        .ok_or("component-unknown")?
        .clone();
    if id == "hermes" && item["artifacts"]["source"].is_null() {
        let version = item["version"].as_str().ok_or("Invalid Hermes version")?;
        item["artifacts"]["source"] = prepare_hermes_archive(app, &root, version).await?;
    }
    let release_catalog = InstallerCatalog::write(&root, &installer_catalog)?;
    // Strata's runtime files and shared Python must not change under a running server.
    let _strata_lease = if id == "strata" {
        crate::strata_engine_update::ensure_strata_stopped(legacy, runs).await?;
        Some(operations.try_update()?)
    } else {
        None
    };
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // Windows PowerShell 5.1, as in the NSIS installer. PSModulePath inherited from a
    // PowerShell 7 parent hides 5.1's built-in modules (Get-FileHash fails to load).
    let powershell = std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"));
    let mut command = Command::new(powershell);
    command
        .env_remove("PSModulePath")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .args(["-Fresh", "-Components", id, "-InstallRoot"])
        .arg(&root)
        .arg("-CacheRoot")
        .arg(&root)
        .arg("-AppPath")
        .arg(&exe)
        .arg("-CatalogPath")
        .arg(&release_catalog.0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    let mut child = command
        .spawn()
        .map_err(|e| format!("component-installer-start: {e}"))?;
    let job = crate::owned_job::OwnedJob::assign(&child).inspect_err(|_| {
        let _ = child.start_kill();
    })?;
    let stdout = child.stdout.take().ok_or("installer output unavailable")?;
    let stderr = child.stderr.take().ok_or("installer output unavailable")?;
    let (app_events, event_id) = (app.clone(), id.to_string());
    let stdout_task = tokio::spawn(async move {
        let mut tail = Vec::new();
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(json) = line.strip_prefix("APLOT_PROGRESS ") {
                if let Ok(value) = serde_json::from_str::<Value>(json) {
                    let _ =
                        app_events.emit("components://update", progress_event(&event_id, &value));
                }
                continue;
            }
            tail.push(line);
            if tail.len() > 40 {
                tail.remove(0);
            }
        }
        tail
    });
    let stderr_task = tokio::spawn(async move {
        let mut text = String::new();
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if text.len() < 16 * 1024 {
                text.push_str(&line);
                text.push('\n');
            }
        }
        text
    });
    let exit = child.wait().await.map_err(|e| e.to_string())?;
    drop(job);
    let tail = stdout_task.await.unwrap_or_default();
    let errors = stderr_task.await.unwrap_or_default();
    let outcome = std::fs::read_to_string(root.join("last-result.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| {
            value["components"]
                .as_array()?
                .iter()
                .find(|entry| entry["id"] == id)
                .cloned()
        });
    let installed = outcome
        .as_ref()
        .filter(|entry| entry["status"] == "installed")
        .and_then(|entry| entry["path"].as_str().map(str::to_string));
    match installed {
        Some(path) if exit.success() => {
            let _ = app.emit(
                "components://update",
                UpdateEvent {
                    id: id.to_string(),
                    stage: "complete".into(),
                    title: String::new(),
                    percent: Some(100.0),
                    downloaded: None,
                    total: None,
                },
            );
            Ok(path)
        }
        _ => {
            let reason = outcome
                .as_ref()
                .and_then(|entry| entry["error"].as_str().map(str::to_string))
                .unwrap_or_default();
            Err(format!(
                "component-update-failed ({exit}): {reason}\n{}\n{}",
                tail.join("\n"),
                errors.trim()
            )
            .trim()
            .to_string())
        }
    }
}

fn progress_event(id: &str, value: &Value) -> UpdateEvent {
    UpdateEvent {
        id: id.into(),
        stage: value["stage"].as_str().unwrap_or_default().into(),
        title: value["title"].as_str().unwrap_or_default().into(),
        percent: value["percent"].as_f64(),
        downloaded: value["downloaded"].as_f64().map(|n| n as u64),
        total: value["total"].as_f64().map(|n| n as u64).filter(|n| *n > 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn github_asset(repository: &str, tag: &str, filename: &str) -> Value {
        json!({
            "name": filename,
            "browser_download_url": format!("https://github.com/{repository}/releases/download/{tag}/{filename}"),
            "digest": format!("sha256:{}", "a".repeat(64)),
            "size": 123
        })
    }

    #[test]
    fn llama_nightly_requires_the_stable_pointer_for_that_exact_vulkan_build() {
        let mut catalog = catalog();
        let mut release = json!({
            "tag_name": "b50000", "draft": false, "prerelease": true,
            "assets": [github_asset(LLAMA_REPOSITORY, "b50000", "llama-b50000-bin-win-vulkan-x64.zip")]
        });
        assert!(apply_llama_release(&mut catalog, &release, None).is_none());
        assert!(apply_llama_release(&mut catalog, &release, Some("b49999")).is_none());
        release["draft"] = true.into();
        assert!(apply_llama_release(&mut catalog, &release, Some("b50000")).is_none());
        release["draft"] = false.into();
        assert!(apply_llama_release(&mut catalog, &release, Some("b50000")).is_some());
        assert_eq!(
            catalog_item(&catalog, "llama_cpp").unwrap()["version"],
            "b50000"
        );
    }

    #[test]
    fn codex_uses_the_verified_complete_windows_bundle() {
        let mut catalog = catalog();
        let tag = "rust-v2.3.4";
        let mut release = json!({
            "tag_name": tag, "draft": false, "prerelease": false,
            "assets": [github_asset(CODEX_REPOSITORY, tag, "codex-x86_64-pc-windows-msvc.exe.zip")]
        });
        assert!(apply_codex_release(&mut catalog, &release).is_none());
        let bundle = "codex-package-x86_64-pc-windows-msvc.tar.gz";
        release["assets"][0] = github_asset(CODEX_REPOSITORY, tag, bundle);
        assert!(apply_codex_release(&mut catalog, &release).is_some());
        let item = catalog_item(&catalog, "codex").unwrap();
        assert_eq!(item["version"], "2.3.4");
        assert_eq!(item["entry"], "codex.exe");
        assert!(item["artifacts"]["binary"]["url"]
            .as_str()
            .unwrap()
            .ends_with(bundle));
    }

    #[test]
    fn claude_requires_the_stable_version_and_the_windows_checksum() {
        let mut catalog = catalog();
        let version = "9.1.2";
        let mut manifest = json!({
            "version": version,
            "platforms": {"win32-x64": {"binary": "claude.exe", "checksum": "invalid", "size": 123}}
        });
        assert!(apply_claude_manifest(&mut catalog, version, &manifest).is_none());
        manifest["platforms"]["win32-x64"]["checksum"] = "b".repeat(64).into();
        assert!(apply_claude_manifest(&mut catalog, "9.1.3", &manifest).is_none());
        assert!(apply_claude_manifest(&mut catalog, version, &manifest).is_some());
        assert_eq!(
            catalog_item(&catalog, "claude").unwrap()["version"],
            version
        );
    }

    #[test]
    fn strata_uses_the_control_manifest_and_matching_windows_engine_assets() {
        let mut catalog = catalog();
        let tag = "v0.2.99";
        let name = "strata-control-0.1.99-windows-x86_64.zip";
        let mut assets = vec![github_asset(STRATA_REPOSITORY, tag, name)];
        assets.extend(STRATA_ENGINE_VARIANTS.into_iter().map(|(_, variant)| {
            github_asset(
                STRATA_REPOSITORY,
                tag,
                &format!("strata-engine-0.1.98-windows-x86_64-{variant}.tar.gz"),
            )
        }));
        let mut release =
            json!({"tag_name": tag, "draft": false, "prerelease": false, "assets": assets});
        let manifest = format!("windows-x86_64 0.1.99 {name} {} 123\n", "a".repeat(64));
        assert!(
            apply_strata_release(&mut catalog, &release, &manifest.replace("123", "124")).is_none()
        );
        release["assets"][5]["digest"] = Value::Null;
        assert!(apply_strata_release(&mut catalog, &release, &manifest).is_none());
        release["assets"][5]["digest"] = format!("sha256:{}", "a".repeat(64)).into();
        assert!(apply_strata_release(&mut catalog, &release, &manifest).is_some());
        let item = catalog_item(&catalog, "strata").unwrap();
        assert_eq!(item["version"], "0.1.99");
        assert_eq!(item["method"], "strata-control");
        assert!(item["artifacts"]["cuda13"]["url"]
            .as_str()
            .unwrap()
            .contains("strata-engine-0.1.98"));
    }

    #[test]
    fn strata_legacy_checkout_reports_its_build_instead_of_the_engine_folder() {
        let cmake = "cmake_minimum_required(VERSION 3.24)\nproject(\n  strata VERSION 0.1.51 LANGUAGES CXX\n)";
        assert_eq!(cmake_strata_version(cmake), Some("0.1.51"));
        assert_eq!(
            cmake_strata_version("project(example VERSION 0.1.70)"),
            None
        );
    }

    #[test]
    fn compares_release_tags_numerically() {
        assert!(is_newer("b11723", "b9800"));
        assert!(is_newer("0.1.50", "0.1.45"));
        assert!(is_newer("v2.1.292", "2.1.30"));
        assert!(!is_newer("0.1.45", "0.1.50"));
        assert!(!is_newer("0.22.2", "0.22.2"));
        assert!(is_newer("nightly", "stable"));
    }

    #[test]
    fn bundled_catalog_lists_every_removable_module() {
        let catalog = catalog();
        for id in ["llama_cpp", "strata", "basalt", "hermes", "codex", "claude"] {
            let item = catalog_item(&catalog, id).expect(id);
            assert!(
                version_key(item["version"].as_str().unwrap()).is_some(),
                "{id}"
            );
        }
    }

    #[test]
    fn basalt_release_requires_a_newer_stable_verified_windows_asset() {
        let mut catalog = catalog();
        let current = catalog_item(&catalog, "basalt").unwrap()["version"].clone();
        let digest = "2".repeat(64);
        let mut release = serde_json::json!({
            "tag_name": "v1.2.3",
            "draft": false,
            "prerelease": false,
            "assets": [{
                "name": "basalt-v1.2.3-windows-x64.zip",
                "browser_download_url": "https://github.com/jesdga95/basalt/releases/download/v1.2.3/basalt-v1.2.3-windows-x64.zip",
                "digest": format!("sha256:{digest}"),
                "size": 123
            }]
        });
        release["prerelease"] = true.into();
        assert!(apply_basalt_release(&mut catalog, &release).is_none());
        release["prerelease"] = false.into();
        let url = release["assets"][0]["browser_download_url"].clone();
        release["assets"][0]["browser_download_url"] = "https://example.com/anything.zip".into();
        assert!(apply_basalt_release(&mut catalog, &release).is_none());
        assert_eq!(
            catalog_item(&catalog, "basalt").unwrap()["version"],
            current
        );
        release["assets"][0]["browser_download_url"] = url;
        assert!(apply_basalt_release(&mut catalog, &release).is_some());
        let item = catalog_item(&catalog, "basalt").unwrap();
        assert_eq!(item["version"], "1.2.3");
        assert_eq!(item["artifacts"]["binary"]["sha256"], digest);
        assert_eq!(item["artifacts"]["binary"]["size"], 123);
        assert!(apply_basalt_release(&mut catalog, &release).is_none());
    }

    #[test]
    fn hermes_discovers_new_stable_source_releases_without_an_asset() {
        let mut catalog = catalog();
        let bundled = catalog_item(&catalog, "hermes").unwrap().clone();
        let mut release = serde_json::json!({
            "tag_name": "v1.2.3",
            "draft": false,
            "prerelease": true,
            "assets": [],
        });
        assert!(apply_hermes_release(&mut catalog, &release).is_none());
        release["prerelease"] = false.into();
        for tag in ["v1.2.3-rc.1", "v1.2", "v0.0.1"] {
            release["tag_name"] = tag.into();
            assert!(apply_hermes_release(&mut catalog, &release).is_none());
        }
        assert_eq!(catalog_item(&catalog, "hermes"), Some(&bundled));
        release["tag_name"] = "v1.2.3".into();
        assert!(apply_hermes_release(&mut catalog, &release).is_some());
        let item = catalog_item(&catalog, "hermes").unwrap();
        assert_eq!(item["version"], "1.2.3");
        assert!(item["artifacts"]["source"].is_null());
        assert!(apply_hermes_release(&mut catalog, &release).is_none());
    }

    #[test]
    fn reads_installer_progress_lines() {
        let value = serde_json::json!({"stage":"download","title":"Загружаем архив","percent":42.5,"downloaded":1024.0,"total":0});
        let event = progress_event("llama_cpp", &value);
        assert_eq!(event.percent, Some(42.5));
        assert_eq!(event.downloaded, Some(1024));
        assert_eq!(event.total, None);
    }
}
