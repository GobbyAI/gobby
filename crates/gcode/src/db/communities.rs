use std::collections::{HashMap, HashSet};

use anyhow::{Context as _, anyhow};
use postgres::{Client, GenericClient, Row, Transaction, types::ToSql};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::communities::{LabelSource, StoredCommunity, stored_content_changed};

use super::id_param;

// Bound both the payload and PostgreSQL's parameter count (20 per row).
const COMMUNITY_INSERT_BATCH_SIZE: usize = 256;

#[derive(Deserialize, Serialize)]
struct BoundaryRow {
    other_community_id: i32,
    import_count: usize,
}

fn insert_community_batch(
    tx: &mut Transaction<'_>,
    machine_id: &Uuid,
    project_id: &Uuid,
    rows: &[StoredCommunity],
) -> anyhow::Result<()> {
    let encoded = rows
        .iter()
        .map(|row| {
            Ok((
                i32::try_from(row.member_count)
                    .context("community member_count exceeds PostgreSQL integer")?,
                i32::try_from(row.internal_edges)
                    .context("community internal_edges exceeds PostgreSQL integer")?,
                serde_json::to_string(
                    &row.boundary
                        .iter()
                        .map(|&(other_community_id, import_count)| BoundaryRow {
                            other_community_id,
                            import_count,
                        })
                        .collect::<Vec<_>>(),
                )?,
                row.label_source.as_str(),
            ))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut sql = String::from(
        "INSERT INTO code_communities (
            machine_id, project_id, community_id, member_count, members,
            representatives, internal_edges, cohesion, boundary, member_signature,
            label_deterministic, label, label_source, label_confidence, label_model,
            label_candidates, labeled_signature, labeled_at, label_attempted_at,
            refreshed_at
         ) VALUES ",
    );
    let mut params: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(rows.len() * 20);
    for (index, (row, (member_count, internal_edges, boundary, label_source))) in
        rows.iter().zip(&encoded).enumerate()
    {
        if index != 0 {
            sql.push(',');
        }
        sql.push('(');
        for column in 1..=20 {
            if column != 1 {
                sql.push(',');
            }
            sql.push_str(&format!("${}", index * 20 + column));
            if column == 9 {
                sql.push_str("::text::jsonb");
            }
        }
        sql.push(')');
        params.extend_from_slice(&[
            machine_id,
            project_id,
            &row.community_id,
            member_count,
            &row.members,
            &row.representatives,
            internal_edges,
            &row.cohesion,
            boundary,
            &row.member_signature,
            &row.label_deterministic,
            &row.label,
            label_source,
            &row.label_confidence,
            &row.label_model,
            &row.label_candidates,
            &row.labeled_signature,
            &row.labeled_at,
            &row.label_attempted_at,
            &row.refreshed_at,
        ]);
    }
    tx.execute(&sql, &params)?;
    Ok(())
}

#[allow(dead_code, reason = "consumed by the stored-community read surfaces")]
pub fn read_project_communities(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
) -> anyhow::Result<Vec<StoredCommunity>> {
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    read_rows(conn, &machine_id, &project_id, false)
}

fn read_rows(
    conn: &mut impl GenericClient,
    machine_id: &Uuid,
    project_id: &Uuid,
    for_update: bool,
) -> anyhow::Result<Vec<StoredCommunity>> {
    let suffix = if for_update { " FOR UPDATE" } else { "" };
    let sql = format!(
        "SELECT machine_id::text, project_id::text, community_id, member_count,
                members, representatives, internal_edges, cohesion, boundary::text,
                member_signature, label_deterministic, label, label_source,
                label_confidence, label_model, label_candidates, labeled_signature,
                labeled_at, label_attempted_at, refreshed_at
         FROM code_communities
         WHERE machine_id = $1 AND project_id = $2
         ORDER BY community_id{suffix}"
    );
    conn.query(&sql, &[machine_id, project_id])?
        .into_iter()
        .map(|row| stored_community_from_row(&row, 0))
        .collect()
}

pub(crate) fn stored_community_from_row(
    row: &Row,
    offset: usize,
) -> anyhow::Result<StoredCommunity> {
    let label_source_value: String = row.get(offset + 12);
    let label_source = LabelSource::parse(&label_source_value)
        .ok_or_else(|| anyhow!("invalid stored community label source {label_source_value:?}"))?;
    let boundary_json: String = row.get(offset + 8);
    let boundary = serde_json::from_str::<Vec<BoundaryRow>>(&boundary_json)
        .with_context(|| format!("invalid stored community boundary {boundary_json:?}"))?
        .into_iter()
        .map(|edge| (edge.other_community_id, edge.import_count))
        .collect();
    let member_count: i32 = row.get(offset + 3);
    let internal_edges: i32 = row.get(offset + 6);
    Ok(StoredCommunity {
        machine_id: row.get(offset),
        project_id: row.get(offset + 1),
        community_id: row.get(offset + 2),
        member_count: usize::try_from(member_count)
            .context("stored community member_count is negative")?,
        members: row.get(offset + 4),
        representatives: row.get(offset + 5),
        internal_edges: usize::try_from(internal_edges)
            .context("stored community internal_edges is negative")?,
        cohesion: row.get(offset + 7),
        boundary,
        member_signature: row.get(offset + 9),
        label_deterministic: row.get(offset + 10),
        label: row.get(offset + 11),
        label_source,
        label_confidence: row.get(offset + 13),
        label_model: row.get(offset + 14),
        label_candidates: row.get(offset + 15),
        labeled_signature: row.get(offset + 16),
        labeled_at: row.get(offset + 17),
        label_attempted_at: row.get(offset + 18),
        refreshed_at: row.get(offset + 19),
        label_stale: false,
    })
}

#[allow(dead_code, reason = "consumed by the stored-community read surfaces")]
pub fn read_partition_signature(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
) -> anyhow::Result<Option<String>> {
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    Ok(conn
        .query_opt(
            "SELECT partition_signature
             FROM code_indexed_project_states
             WHERE machine_id = $1 AND project_id = $2",
            &[&machine_id, &project_id],
        )?
        .and_then(|row| row.get(0)))
}

pub struct ReplaceTxn<'a> {
    tx: Transaction<'a>,
    lease: Option<&'a super::IndexLease>,
    machine_id: Uuid,
    project_id: Uuid,
    prior: Vec<StoredCommunity>,
    /// Set when `prior` holds the parent's rows for id matching, so the project has no stored
    /// rows of its own and every refreshed row is inserted.
    seeded: bool,
    watermark: i32,
    partition_signature: Option<String>,
    input_digest: Option<String>,
}

pub fn begin_community_refresh<'a>(
    conn: &'a mut Client,
    machine_id: &str,
    project_id: &str,
) -> anyhow::Result<ReplaceTxn<'a>> {
    let tx = super::transaction(conn, None)?;
    lock_refresh_state(tx, machine_id, project_id, None)
}

pub(crate) fn begin_bounded_community_refresh<'a>(
    conn: &'a mut Client,
    machine_id: &str,
    project_id: &str,
    lease: Option<&'a super::IndexLease>,
) -> anyhow::Result<ReplaceTxn<'a>> {
    let tx = if lease.is_some() {
        super::transaction(conn, lease)?
    } else {
        // The preliminary read holds no fence, but a blocked worker must still stop promptly.
        let mut tx = super::read_committed_transaction(conn)?;
        super::bound_index_lock_wait(&mut tx)?;
        tx
    };
    lock_refresh_state(tx, machine_id, project_id, lease)
}

fn lock_refresh_state<'a>(
    mut tx: Transaction<'a>,
    machine_id: &str,
    project_id: &str,
    lease: Option<&'a super::IndexLease>,
) -> anyhow::Result<ReplaceTxn<'a>> {
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    let state = tx
        .query_opt(
            "SELECT community_id_watermark, partition_signature, community_input_digest
             FROM code_indexed_project_states
             WHERE machine_id = $1 AND project_id = $2
             FOR UPDATE",
            &[&machine_id, &project_id],
        )?
        .ok_or_else(|| anyhow!("indexed project state is missing for community replacement"))?;
    let watermark = state.get(0);
    let partition_signature = state.get(1);
    let input_digest = state.get(2);
    Ok(ReplaceTxn {
        tx,
        lease,
        machine_id,
        project_id,
        prior: Vec::new(),
        seeded: false,
        watermark,
        partition_signature,
        input_digest,
    })
}

impl ReplaceTxn<'_> {
    fn check_lease(&self) -> anyhow::Result<()> {
        if let Some(lease) = self.lease {
            lease.check()?;
        }
        Ok(())
    }

    pub fn load_prior(&mut self) -> anyhow::Result<()> {
        self.prior = read_rows(&mut self.tx, &self.machine_id, &self.project_id, true)?;
        Ok(())
    }

    pub fn input_digest(&self) -> Option<&str> {
        self.input_digest.as_deref()
    }

    pub fn community_count(&mut self) -> anyhow::Result<usize> {
        let row = self.tx.query_one(
            "SELECT COUNT(*) FROM code_communities WHERE machine_id = $1 AND project_id = $2",
            &[&self.machine_id, &self.project_id],
        )?;
        Ok(usize::try_from(row.get::<_, i64>(0))?)
    }

    pub fn commit_input_digest(mut self, input_digest: &str) -> anyhow::Result<()> {
        self.tx.execute(
            "UPDATE code_indexed_project_states SET community_input_digest = $3
             WHERE machine_id = $1 AND project_id = $2",
            &[&self.machine_id, &self.project_id, &input_digest],
        )?;
        self.check_lease()?;
        self.tx.commit()?;
        Ok(())
    }
    pub fn prior(&self) -> &[StoredCommunity] {
        &self.prior
    }

    pub fn watermark(&self) -> i32 {
        self.watermark
    }

    pub fn partition_signature(&self) -> Option<&str> {
        self.partition_signature.as_deref()
    }

    pub fn seed_from_parent(&mut self, parent_project_id: &str) -> anyhow::Result<()> {
        if !self.prior.is_empty() || self.partition_signature.is_some() {
            return Ok(());
        }
        let parent_project_id = id_param(parent_project_id)?;
        let rows = self.tx.query(
            "SELECT s.community_id_watermark,
                    c.machine_id::text, c.project_id::text, c.community_id, c.member_count,
                    c.members, c.representatives, c.internal_edges, c.cohesion,
                    c.boundary::text, c.member_signature, c.label_deterministic, c.label,
                    c.label_source, c.label_confidence, c.label_model, c.label_candidates,
                    c.labeled_signature, c.labeled_at, c.label_attempted_at, c.refreshed_at
             FROM code_indexed_project_states AS s
             LEFT JOIN code_communities AS c
               ON c.machine_id = s.machine_id AND c.project_id = s.project_id
             WHERE s.machine_id = $1 AND s.project_id = $2
             ORDER BY c.community_id",
            &[&self.machine_id, &parent_project_id],
        )?;
        let state = rows
            .first()
            .ok_or_else(|| anyhow!("parent indexed project state is missing for overlay seed"))?;
        let parent_watermark: i32 = state.get(0);
        self.prior = rows
            .iter()
            .filter(|row| row.get::<_, Option<i32>>(3).is_some())
            .map(|row| stored_community_from_row(row, 1))
            .collect::<anyhow::Result<_>>()?;
        self.seeded = true;
        self.watermark = self.watermark.max(parent_watermark);
        Ok(())
    }

    pub fn commit_with_input_digest(
        mut self,
        rows: Vec<StoredCommunity>,
        watermark: i32,
        partition_signature: &str,
        input_digest: Option<&str>,
    ) -> anyhow::Result<()> {
        // Rows equal to their locked stored version stay in place; retired and changed rows are
        // deleted, and changed and new rows are inserted.
        let stored: HashMap<i32, &StoredCommunity> = if self.seeded {
            HashMap::new()
        } else {
            self.prior
                .iter()
                .map(|prior| (prior.community_id, prior))
                .collect()
        };
        let (kept, writes): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| {
            stored
                .get(&row.community_id)
                .is_some_and(|prior| !stored_content_changed(prior, row))
        });
        let kept_ids: HashSet<i32> = kept.iter().map(|row| row.community_id).collect();
        let deleted_ids: Vec<i32> = stored
            .keys()
            .filter(|id| !kept_ids.contains(id))
            .copied()
            .collect();
        if !deleted_ids.is_empty() {
            self.tx.execute(
                "DELETE FROM code_communities
                 WHERE machine_id = $1 AND project_id = $2 AND community_id = ANY($3)",
                &[&self.machine_id, &self.project_id, &deleted_ids],
            )?;
        }
        for batch in writes.chunks(COMMUNITY_INSERT_BATCH_SIZE) {
            insert_community_batch(&mut self.tx, &self.machine_id, &self.project_id, batch)?;
        }
        self.tx.execute(
            "UPDATE code_indexed_project_states
             SET community_id_watermark = $3, partition_signature = $4,
                 community_input_digest = $5
             WHERE machine_id = $1 AND project_id = $2",
            &[
                &self.machine_id,
                &self.project_id,
                &watermark,
                &partition_signature,
                &input_digest,
            ],
        )?;
        self.check_lease()?;
        self.tx.commit()?;
        Ok(())
    }

    pub fn skip(self) -> anyhow::Result<()> {
        self.tx.rollback()?;
        Ok(())
    }
}

#[cfg(all(test, gcode_postgres_tests))]
pub fn begin_replace<'a>(
    conn: &'a mut Client,
    machine_id: &str,
    project_id: &str,
) -> anyhow::Result<ReplaceTxn<'a>> {
    let mut replace = begin_community_refresh(conn, machine_id, project_id)?;
    replace.load_prior()?;
    Ok(replace)
}

#[cfg(all(test, gcode_postgres_tests))]
impl ReplaceTxn<'_> {
    pub fn commit(
        self,
        rows: Vec<StoredCommunity>,
        watermark: i32,
        partition_signature: &str,
    ) -> anyhow::Result<()> {
        self.commit_with_input_digest(rows, watermark, partition_signature, None)
    }
}
