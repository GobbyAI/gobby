use std::path::Path;

use gobby_assets::BUNDLED;
use gobby_core::postgres_pool::{FenceCapture, Pool};

use super::agents::{AgentFile, AgentSyncReport, sync_bundled_agents_with_extractor};
use super::detection::{DetectionFile, DetectionSyncReport, sync_bundled_detection_manifests};
use super::mcp_templates::sync_embedded_mcp_templates;
use super::pipelines::{PipelineSyncReport, sync_embedded_pipelines};
use super::prompts::{PromptFile, PromptSyncReport, sync_bundled_prompts};
use super::rule_store::RegexExtractor;
use super::rules::{
    RuleScan, RuleSyncReport, sync_bundled_rules_with_extractor, sync_embedded_rules_with_extractor,
};
use super::variables::{VariableSyncReport, sync_embedded_variables};

/// A missing directory was not scanned. A present empty slice is a complete scan.
#[derive(Default)]
pub struct StartupFiles<'a> {
    pub agents: Option<&'a [AgentFile<'a>]>,
    pub detection: Option<&'a [DetectionFile<'a>]>,
    pub prompts: Option<&'a [PromptFile<'a>]>,
    pub rules: Option<RuleScan<'a>>,
}

/// Publish the embedded agents with the caller's definition extractor.
pub async fn sync_embedded_agents(pool: &Pool, extract: RegexExtractor) -> AgentSyncReport {
    sync_bundled_agents_with_extractor(pool, &embedded_agents(), extract).await
}

/// Publish the embedded prompts. `shared_root` is stored as provenance and never read.
pub async fn sync_embedded_prompts(pool: &Pool, shared_root: &Path) -> PromptSyncReport {
    let sources: Vec<_> = BUNDLED
        .under("prompts")
        .map(|(key, bytes)| (Path::new(key), shared_root.join(key), bytes))
        .collect();
    let prompts: Vec<_> = sources
        .iter()
        .map(|(relative_path, source_path, bytes)| PromptFile {
            relative_path,
            source_path,
            contents: asset_text(bytes),
        })
        .collect();
    sync_bundled_prompts(pool, &prompts).await
}

/// Publish the embedded detection manifests.
pub async fn sync_embedded_detection(pool: &Pool) -> Result<DetectionSyncReport, String> {
    sync_bundled_detection_manifests(pool, &embedded_detection()).await
}

/// Publish the bundled template kinds owned by native startup.
pub async fn sync_startup_content(pool: &Pool, files: StartupFiles<'_>) {
    sync_provided_content(pool, files, None).await;
}

/// Publish provided startup content with the caller's definition extractor.
pub async fn sync_startup_content_with_extractor(
    pool: &Pool,
    files: StartupFiles<'_>,
    extract: RegexExtractor,
) -> Vec<StartupIssue> {
    sync_provided_content(pool, files, Some(extract)).await
}

async fn sync_provided_content(
    pool: &Pool,
    files: StartupFiles<'_>,
    extract: Option<RegexExtractor>,
) -> Vec<StartupIssue> {
    let fence = FenceCapture::current().unwrap_or_else(|| pool.capture_fence());
    fence
        .scope(publish_content(
            pool,
            files,
            ContentSource::Provided,
            extract,
        ))
        .await
}

/// A publication kind can report errors without stopping the remaining kinds.
#[derive(Debug)]
pub struct StartupIssue {
    pub kind: &'static str,
    pub message: String,
}

/// Publish embedded content using a capture from the shared pool's admitted lifetime.
/// The synthetic shared root is stored as provenance and never read from disk.
pub async fn sync_no_worker_startup_content(
    pool: &Pool,
    admitted: FenceCapture,
    home: &Path,
) -> Vec<StartupIssue> {
    sync_no_worker_content(pool, admitted, home, None).await
}

/// Publish embedded content after admission with the caller's definition extractor.
pub async fn sync_no_worker_startup_content_with_extractor(
    pool: &Pool,
    admitted: FenceCapture,
    home: &Path,
    extract: RegexExtractor,
) -> Vec<StartupIssue> {
    sync_no_worker_content(pool, admitted, home, Some(extract)).await
}

async fn sync_no_worker_content(
    pool: &Pool,
    admitted: FenceCapture,
    home: &Path,
    extract: Option<RegexExtractor>,
) -> Vec<StartupIssue> {
    let shared_root = std::path::absolute(home)
        .ok()
        .map(|home| home.join("embedded").join("shared"));
    admitted
        .scope(sync_embedded_content(pool, shared_root.as_deref(), extract))
        .await
}

/// Publish embedded content. The shared root supplies stored provenance only.
pub async fn sync_embedded_startup_content(
    pool: &Pool,
    shared_root: Option<&Path>,
) -> Vec<StartupIssue> {
    sync_embedded_content(pool, shared_root, None).await
}

/// Publish embedded content with the caller's definition extractor.
pub async fn sync_embedded_startup_content_with_extractor(
    pool: &Pool,
    shared_root: Option<&Path>,
    extract: RegexExtractor,
) -> Vec<StartupIssue> {
    sync_embedded_content(pool, shared_root, Some(extract)).await
}

async fn sync_embedded_content(
    pool: &Pool,
    shared_root: Option<&Path>,
    extract: Option<RegexExtractor>,
) -> Vec<StartupIssue> {
    let fence = FenceCapture::current().unwrap_or_else(|| pool.capture_fence());
    let shared_root = shared_root.filter(|path| path.is_absolute());
    let prompt_assets: Vec<_> = BUNDLED
        .under("prompts")
        .filter_map(|(key, bytes)| Some((Path::new(key), shared_root?.join(key), bytes)))
        .collect();
    let prompts: Vec<_> = prompt_assets
        .iter()
        .map(|(relative_path, source_path, bytes)| PromptFile {
            relative_path,
            source_path,
            contents: asset_text(bytes),
        })
        .collect();
    let detection = embedded_detection();
    let agents: Vec<_> = if extract.is_some() {
        embedded_agents()
    } else {
        Vec::new()
    };
    let files = StartupFiles {
        agents: (!agents.is_empty()).then_some(agents.as_slice()),
        prompts: (!prompts.is_empty()).then_some(prompts.as_slice()),
        detection: (!detection.is_empty()).then_some(detection.as_slice()),
        ..StartupFiles::default()
    };
    fence
        .scope(publish_content(
            pool,
            files,
            ContentSource::Embedded(shared_root),
            extract,
        ))
        .await
}

/// Reports from the bundled writers selected by workflow reload.
pub struct BundledWorkflowSync {
    pub agents: AgentSyncReport,
    pub rules: RuleSyncReport,
    pub pipelines: PipelineSyncReport,
    pub variables: VariableSyncReport,
    pub detection: Result<DetectionSyncReport, String>,
}

/// Refresh the bundled definitions and manifests used by workflow reload.
pub async fn sync_embedded_workflow_content(
    pool: &Pool,
    extract: RegexExtractor,
) -> BundledWorkflowSync {
    let fence = FenceCapture::current().unwrap_or_else(|| pool.capture_fence());
    fence
        .scope(async {
            BundledWorkflowSync {
                agents: sync_bundled_agents_with_extractor(pool, &embedded_agents(), extract).await,
                rules: sync_embedded_rules_with_extractor(pool, extract).await,
                pipelines: sync_embedded_pipelines(pool).await,
                variables: sync_embedded_variables(pool).await,
                detection: sync_bundled_detection_manifests(pool, &embedded_detection()).await,
            }
        })
        .await
}

pub(super) fn embedded_agents() -> Vec<AgentFile<'static>> {
    BUNDLED
        .under("workflows/agents")
        .map(|(key, bytes)| AgentFile {
            relative_path: Path::new(key),
            contents: asset_text(bytes),
        })
        .collect()
}

fn embedded_detection() -> Vec<DetectionFile<'static>> {
    BUNDLED
        .under("detection")
        .map(|(key, bytes)| DetectionFile {
            relative_path: Path::new(key),
            contents: asset_text(bytes),
        })
        .collect()
}

fn asset_text(bytes: &[u8]) -> Result<&str, &str> {
    std::str::from_utf8(bytes).map_err(|_| "bundled asset is not UTF-8")
}

enum ContentSource<'a> {
    Provided,
    Embedded(Option<&'a Path>),
}

async fn publish_content(
    pool: &Pool,
    files: StartupFiles<'_>,
    source: ContentSource<'_>,
    extract: Option<RegexExtractor>,
) -> Vec<StartupIssue> {
    let mut issues = Vec::new();
    let mut report = |kind, errors: Vec<String>| {
        issues.extend(
            errors
                .into_iter()
                .map(|message| StartupIssue { kind, message }),
        );
    };
    if let Some(prompts) = files.prompts {
        report("prompts", sync_bundled_prompts(pool, prompts).await.errors);
    } else if let ContentSource::Embedded(None) = source {
        report(
            "prompts",
            vec!["bundled content provenance is unavailable".to_owned()],
        );
    }
    if let Some(extract) = extract {
        if let Some(agents) = files.agents {
            report(
                "agents",
                sync_bundled_agents_with_extractor(pool, agents, extract)
                    .await
                    .errors,
            );
        }
        if let Some(rules) = files.rules {
            report(
                "rules",
                sync_bundled_rules_with_extractor(pool, rules, extract)
                    .await
                    .errors,
            );
        } else if let ContentSource::Embedded(_) = source {
            report(
                "rules",
                sync_embedded_rules_with_extractor(pool, extract)
                    .await
                    .errors,
            );
        }
    }
    if let ContentSource::Embedded(_) = source {
        report("pipelines", sync_embedded_pipelines(pool).await.errors);
        report("variables", sync_embedded_variables(pool).await.errors);
    }
    if let Some(manifests) = files.detection {
        let errors = match sync_bundled_detection_manifests(pool, manifests).await {
            Ok(report) => report.errors,
            Err(error) => vec![error],
        };
        report("detection_manifests", errors);
    }
    if let ContentSource::Embedded(root) = source {
        let errors = match root {
            Some(root) => sync_embedded_mcp_templates(pool, root).await.errors,
            None => vec!["bundled content provenance is unavailable".to_owned()],
        };
        report("mcp_templates", errors);
    }
    issues
}
