use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_core::{
    postgres_pool::Pool,
    project_fence::{ProjectFenceError, ProjectWriteFence},
};
use hdbscan::{DistanceMetric, Hdbscan, HdbscanHyperParams, NnAlgorithm};
use serde_json::{Value, json};
use uuid::Uuid;

use super::writer::{self, GLOBAL_PROJECT, GraphScope};
use crate::{config::GraphRead, store::StoreError};

const DEFAULT_MIN_CLUSTER_SIZE: usize = 5;
const DEFAULT_MIN_SAMPLES: usize = 2;

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("min_cluster_size must be >= 2")]
    MinClusterSize,
    #[error("min_samples must be None or >= 1")]
    MinSamples,
    #[error("min_samples ({samples}) must be at most the number of samples in X ({count})")]
    TooManySamples { samples: usize, count: usize },
    #[error("Knowledge graph clustering failed")]
    Algorithm(#[source] hdbscan::HdbscanError),
    #[error("Project {0} is being purged")]
    ProjectPurging(Uuid),
    #[error("Project {0} is absent or deleted")]
    MissingProject(Uuid),
    #[error("Graph writer admission failed")]
    Fence(#[source] ProjectFenceError),
    #[error("Graph clustering task failed")]
    Task(#[source] tokio::task::JoinError),
    #[error("Knowledge graph storage unavailable")]
    Store(#[source] StoreError),
}

#[derive(Clone, Copy)]
pub(super) struct Settings {
    min_cluster_size: usize,
    min_samples: Option<usize>,
}

impl Settings {
    pub(super) fn new(
        cluster_size: Option<&Value>,
        samples: Option<&Value>,
    ) -> Result<Self, Error> {
        let min_cluster_size = match cluster_size {
            None => DEFAULT_MIN_CLUSTER_SIZE,
            Some(value) => positive_integer(value, 2).ok_or(Error::MinClusterSize)?,
        };
        let min_samples = match samples {
            None => Some(DEFAULT_MIN_SAMPLES),
            Some(Value::Null) => None,
            Some(value) => Some(positive_integer(value, 1).ok_or(Error::MinSamples)?),
        };
        Ok(Self {
            min_cluster_size,
            min_samples,
        })
    }
}

fn positive_integer(value: &Value, minimum: usize) -> Option<usize> {
    usize::try_from(value.as_u64()?)
        .ok()
        .filter(|&number| number >= minimum)
}

pub(super) async fn recluster(
    pool: Arc<Pool>,
    config: GraphRead,
    project: Option<Uuid>,
    settings: Settings,
) -> Result<Value, Error> {
    // Keep the fence held until the blocking graph write finishes even when the caller cancels.
    tokio::spawn(async move {
        let scope = GraphScope::new(project.unwrap_or(GLOBAL_PROJECT), project.is_none());
        let work = async move {
            let rows = writer::graph_operation(config.clone(), move |client| {
                writer::cluster_vectors(client, scope)
            })
            .await
            .map_err(Error::Store)?;
            let clusters = tokio::task::spawn_blocking(move || fit(rows, settings))
                .await
                .map_err(Error::Task)??;
            let mut report = clusters.report(project);
            writer::graph_operation(config, move |client| {
                writer::write_clusters(client, scope, &clusters.labels)
            })
            .await
            .map_err(Error::Store)?;
            report["success"] = json!(true);
            Ok(report)
        };
        let fence = ProjectWriteFence::new(pool);
        match project {
            Some(project) => fence.writer(project, work).await,
            None => fence.global_writer(work).await,
        }
        .map_err(|error| match (project, error) {
            (Some(project), ProjectFenceError::Busy) => Error::ProjectPurging(project),
            (_, ProjectFenceError::MissingProject(project)) => Error::MissingProject(project),
            (_, error) => Error::Fence(error),
        })?
    })
    .await
    .map_err(Error::Task)?
}

struct Clusters {
    labels: BTreeMap<String, Option<usize>>,
    sizes: Vec<usize>,
    valid_count: usize,
    silhouette: Option<f64>,
}

impl Clusters {
    fn report(&self, project: Option<Uuid>) -> Value {
        let entity_count = self.labels.len();
        let invalid_count = entity_count - self.valid_count;
        let clustered_count: usize = self.sizes.iter().sum();
        let noise_count = self.valid_count - clustered_count;
        let clusters: Vec<_> = self
            .sizes
            .iter()
            .enumerate()
            .map(|(id, size)| json!({"cluster_id": id, "entity_count": size}))
            .collect();
        let total = entity_count.max(1) as f64;
        json!({
            "project_id": project,
            "entity_count": entity_count,
            "valid_entity_count": self.valid_count,
            "clustered_entity_count": clustered_count,
            "cluster_count": self.sizes.len(),
            "noise_count": noise_count,
            "invalid_count": invalid_count,
            "clusters": clusters,
            "quality_metrics": {
                "silhouette": self.silhouette,
                "clustered_ratio": clustered_count as f64 / total,
                "noise_ratio": noise_count as f64 / total,
                "invalid_ratio": invalid_count as f64 / total,
                "valid_ratio": self.valid_count as f64 / total,
            },
        })
    }
}

fn fit(rows: Vec<(String, Value)>, settings: Settings) -> Result<Clusters, Error> {
    let mut labels = BTreeMap::new();
    let mut dimensions = BTreeMap::<usize, usize>::new();
    let mut candidates = Vec::new();
    for (key, embedding) in rows {
        if let Some(vector) = unit_vector(&embedding) {
            *dimensions.entry(vector.len()).or_default() += 1;
            candidates.push((key.clone(), vector));
        }
        labels.insert(key, None);
    }
    let dimension = dimensions
        .into_iter()
        .max_by_key(|&(dim, count)| (count, std::cmp::Reverse(dim)))
        .map(|(dim, _)| dim);
    let (keys, matrix): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .filter(|(_, vector)| Some(vector.len()) == dimension)
        .unzip();
    let valid_count = matrix.len();
    if valid_count < settings.min_cluster_size {
        return Ok(Clusters {
            labels,
            sizes: Vec::new(),
            valid_count,
            silhouette: None,
        });
    }

    // Both implementations count the point itself in min_samples.
    let samples = settings.min_samples.unwrap_or(settings.min_cluster_size);
    if samples > valid_count {
        return Err(Error::TooManySamples {
            samples,
            count: valid_count,
        });
    }
    let parameters = HdbscanHyperParams::builder()
        .min_cluster_size(settings.min_cluster_size)
        .min_samples(samples)
        .dist_metric(DistanceMetric::Euclidean)
        .allow_single_cluster(false)
        .epsilon(0.0)
        .nn_algorithm(NnAlgorithm::Auto)
        .build();
    let assigned = Hdbscan::new(&matrix, parameters)
        .cluster()
        .map_err(Error::Algorithm)?;
    let mut member_indexes = BTreeMap::<i32, Vec<usize>>::new();
    for (index, label) in assigned
        .into_iter()
        .enumerate()
        .filter(|(_, label)| *label >= 0)
    {
        member_indexes.entry(label).or_default().push(index);
    }
    let mut groups: Vec<_> = member_indexes.into_values().collect();
    for group in &mut groups {
        group.sort_unstable_by_key(|&index| &keys[index]);
    }
    groups.sort_unstable_by(|left, right| {
        left.iter()
            .map(|&index| &keys[index])
            .cmp(right.iter().map(|&index| &keys[index]))
    });
    for (id, group) in groups.iter().enumerate() {
        for &index in group {
            labels.insert(keys[index].clone(), Some(id));
        }
    }
    let sizes = groups.iter().map(Vec::len).collect();
    let silhouette = silhouette(&matrix, &groups);
    Ok(Clusters {
        labels,
        sizes,
        valid_count,
        silhouette,
    })
}

fn unit_vector(value: &Value) -> Option<Vec<f64>> {
    let mut vector = value
        .as_array()?
        .iter()
        .map(|item| {
            let number = match item {
                Value::Number(number) => number.as_f64(),
                Value::Bool(boolean) => Some(f64::from(u8::from(*boolean))),
                Value::String(text) => text.trim().parse().ok(),
                _ => None,
            }?;
            number.is_finite().then_some(number)
        })
        .collect::<Option<Vec<_>>>()?;
    let norm = vector.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm == 0.0 {
        return None;
    }
    vector.iter_mut().for_each(|x| *x /= norm);
    Some(vector)
}

fn silhouette(matrix: &[Vec<f64>], groups: &[Vec<usize>]) -> Option<f64> {
    let count: usize = groups.iter().map(Vec::len).sum();
    if groups.len() < 2 || count <= groups.len() {
        return None;
    }
    let mut total = 0.0;
    for (own, members) in groups
        .iter()
        .enumerate()
        .filter(|(_, members)| members.len() > 1)
    {
        for &index in members {
            let point = &matrix[index];
            let mut intra = 0.0;
            let mut nearest = f64::INFINITY;
            for (other, group) in groups.iter().enumerate() {
                let sum = group
                    .iter()
                    .map(|&other_index| distance(point, &matrix[other_index]))
                    .sum::<f64>();
                if own == other {
                    intra = sum / (group.len() - 1) as f64;
                } else {
                    nearest = nearest.min(sum / group.len() as f64);
                }
            }
            let scale = intra.max(nearest);
            if scale > 0.0 {
                total += (nearest - intra) / scale;
            }
        }
    }
    Some(total / count as f64)
}

fn distance(left: &[f64], right: &[f64]) -> f64 {
    left.iter()
        .zip(right)
        .map(|(a, b)| (a - b) * (a - b))
        .sum::<f64>()
        .sqrt()
}
