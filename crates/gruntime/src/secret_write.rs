//! Global and project-scoped secret writes inside a caller's transaction:
//! `SecretStore.set`, `.get`, `.delete` and `.find_persisted_secret_references`.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use regex::Regex;
use uuid::Uuid;

use crate::pystr::{lower, strip};
use crate::reserved_names::{RESERVED, is_reserved};
use crate::secrets::{SecretError, SecretStore};

/// The encrypted value of `$1` for the nullable project `$2`: the project's own row
/// first, else the global row. A null `$2` matches the global row alone.
pub(crate) const SCOPED_READ: &str = "SELECT encrypted_value, id, updated_at FROM secrets \
     WHERE name = $1 \
       AND project_id IN (COALESCE($2::uuid, '00000000-0000-0000-0000-000000000002'::uuid), \
                          '00000000-0000-0000-0000-000000000002'::uuid) \
     ORDER BY project_id = '00000000-0000-0000-0000-000000000002'::uuid \
     LIMIT 1";

/// Sorted, as the refusal and the secret list give them.
pub(crate) const CATEGORIES: [&str; 5] = ["general", "integration", "llm", "mcp_server", "memory"];

#[derive(Debug, thiserror::Error)]
pub enum SecretWriteError {
    /// Python's `ValueError`, with its text.
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Store(#[from] SecretError),
    #[error(transparent)]
    Database(#[from] TransactionError),
}

/// `normalize_secret_name`.
pub fn normalize_secret_name(name: &str) -> String {
    lower(strip(name))
}

/// `normalize_and_validate_secret_name`: a name a `$secret:NAME` reference can hold.
pub fn normalize_and_validate_secret_name(name: &str) -> Result<String, SecretWriteError> {
    let name = normalize_secret_name(name);
    let valid = name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_');
    if !valid {
        return Err(SecretWriteError::Invalid(
            "Invalid secret name: must start with a letter or underscore and contain only \
             letters, digits, and underscores"
                .to_string(),
        ));
    }
    Ok(name)
}

/// The plaintext of the global secret `name`, as `tx` sees it.
pub async fn get(
    tx: &Transaction<'_>,
    store: &SecretStore,
    name: &str,
) -> Result<Option<String>, SecretWriteError> {
    get_scoped(tx, store, name, None).await
}

/// The plaintext of `name` for `project_id`, as `tx` sees it: the project's own secret,
/// else the global one. `None` reads the global secret alone.
pub async fn get_scoped(
    tx: &Transaction<'_>,
    store: &SecretStore,
    name: &str,
    project_id: Option<Uuid>,
) -> Result<Option<String>, SecretWriteError> {
    let row = tx
        .query_opt(SCOPED_READ, &[&normalize_secret_name(name), &project_id])
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let encrypted: String = row.try_get(0).map_err(TransactionError::from)?;
    Ok(Some(store.decrypt_in(tx, &encrypted).await?))
}

/// Encrypts and upserts the global secret `name`. On a hub with no key material, `tx`
/// creates that too.
pub async fn set(
    tx: &Transaction<'_>,
    store: &SecretStore,
    name: &str,
    plaintext: &str,
    category: &str,
    description: Option<&str>,
) -> Result<(), SecretWriteError> {
    set_scoped(tx, store, name, plaintext, category, description, None).await
}

/// Encrypts and upserts `name` in exactly `project_id`'s scope, the global one for
/// `None`. On a hub with no key material, `tx` creates that too.
pub async fn set_scoped(
    tx: &Transaction<'_>,
    store: &SecretStore,
    name: &str,
    plaintext: &str,
    category: &str,
    description: Option<&str>,
    project_id: Option<Uuid>,
) -> Result<(), SecretWriteError> {
    let (name, encrypted) = validated_ciphertext(tx, store, name, plaintext, category).await?;
    tx.execute(
        UPSERT,
        &[&name, &encrypted, &category, &description, &project_id],
    )
    .await?;
    Ok(())
}

/// Inserts `$1` in the nullable project `$5`'s exact scope, or on its conflict replaces the
/// row's value, category and description.
const UPSERT: &str = "INSERT INTO secrets \
         (id, name, encrypted_value, category, description, project_id) \
     VALUES (gen_random_uuid(), $1, $2, $3, $4, \
             COALESCE($5::uuid, '00000000-0000-0000-0000-000000000002'::uuid)) \
     ON CONFLICT (name, project_id) DO UPDATE SET \
         encrypted_value = EXCLUDED.encrypted_value, \
         category = EXCLUDED.category, \
         description = EXCLUDED.description, \
         updated_at = EXCLUDED.updated_at";

/// The normalized `name` and the ciphertext of `plaintext`, after Python's category and
/// name refusals.
async fn validated_ciphertext(
    tx: &Transaction<'_>,
    store: &SecretStore,
    name: &str,
    plaintext: &str,
    category: &str,
) -> Result<(String, String), SecretWriteError> {
    if !CATEGORIES.contains(&category) {
        return Err(SecretWriteError::Invalid(format!(
            "Invalid category '{category}'. Must be one of: ['{}']",
            CATEGORIES.join("', '")
        )));
    }
    let name = normalize_and_validate_secret_name(name)?;
    if is_reserved(&name) {
        return Err(SecretWriteError::Invalid(format!(
            "Invalid secret name: {RESERVED}"
        )));
    }
    let encrypted = store.encrypt_in(tx, plaintext).await?;
    Ok((name, encrypted))
}

/// Encrypts and writes `name` in exactly `project_id`'s scope, the global one for `None`,
/// as the slot owned by `expected_marker`: an absent row is inserted carrying the marker
/// as its description, and a present row is updated only when its description equals
/// the marker exactly. A stored null description belongs to no one.
///
/// `false` means owned-slot refusal, row untouched; consumers must treat `false` as a
/// refusal and publish nothing.
#[must_use = "false is an owned-slot refusal"]
pub async fn set_owned_scoped(
    tx: &Transaction<'_>,
    store: &SecretStore,
    name: &str,
    plaintext: &str,
    category: &str,
    expected_marker: &str,
    project_id: Option<Uuid>,
) -> Result<bool, SecretWriteError> {
    let (name, encrypted) = validated_ciphertext(tx, store, name, plaintext, category).await?;
    // The marker check rides on the conflict arm of the one statement, so a row another
    // transaction committed after any earlier read is judged by its stored marker: a
    // foreign or null description makes the update arm a no-op and returns no row.
    let written = tx
        .query_opt(
            &format!("{UPSERT} WHERE secrets.description = EXCLUDED.description RETURNING id"),
            &[&name, &encrypted, &category, &expected_marker, &project_id],
        )
        .await?;
    Ok(written.is_some())
}

/// Deletes `name` in exactly `project_id`'s scope, the global one for `None`, only when
/// its description equals `expected_marker` exactly.
///
/// `false` means owned-slot refusal, row untouched; consumers must treat `false` as a
/// refusal and publish nothing.
#[must_use = "false is an owned-slot refusal"]
pub async fn delete_owned_scoped(
    tx: &Transaction<'_>,
    name: &str,
    expected_marker: &str,
    project_id: Option<Uuid>,
) -> Result<bool, SecretWriteError> {
    let deleted = tx
        .execute(
            "DELETE FROM secrets WHERE name = $1 \
             AND project_id = COALESCE($2::uuid, '00000000-0000-0000-0000-000000000002'::uuid) \
             AND description = $3",
            &[&normalize_secret_name(name), &project_id, &expected_marker],
        )
        .await?;
    Ok(deleted > 0)
}

/// Deletes the global secret `name`, and says whether there was one.
pub async fn delete_global(tx: &Transaction<'_>, name: &str) -> Result<bool, SecretWriteError> {
    delete_scoped(tx, name, None).await
}

/// Deletes `name` in exactly `project_id`'s scope, the global one for `None`, and says
/// whether there was one there.
pub async fn delete_scoped(
    tx: &Transaction<'_>,
    name: &str,
    project_id: Option<Uuid>,
) -> Result<bool, SecretWriteError> {
    let deleted = tx
        .execute(
            "DELETE FROM secrets WHERE name = $1 \
             AND project_id = COALESCE($2::uuid, '00000000-0000-0000-0000-000000000002'::uuid)",
            &[&normalize_secret_name(name), &project_id],
        )
        .await?;
    Ok(deleted > 0)
}

/// The normalized names `text` references.
pub(crate) fn referenced_names(text: &str) -> impl Iterator<Item = String> {
    static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\$secret:([A-Za-z_][A-Za-z0-9_]*)").expect("a literal pattern")
    });
    REFERENCE
        .captures_iter(text)
        .map(|found| normalize_secret_name(&found[1]))
}

/// The normalized names every config row and every project's MCP servers reference.
/// Config values are scanned as stored text, server documents in each string value.
pub async fn find_persisted_secret_references(
    tx: &Transaction<'_>,
) -> Result<BTreeSet<String>, SecretWriteError> {
    find_scoped_persisted_secret_references(tx, None).await
}

pub(crate) async fn find_scoped_persisted_secret_references(
    tx: &Transaction<'_>,
    project_id: Option<Uuid>,
) -> Result<BTreeSet<String>, SecretWriteError> {
    let rows = tx
        .query(
            r#"SELECT value FROM config_store
               UNION ALL
               SELECT held.value #>> '{}'
               FROM mcp_servers
               CROSS JOIN LATERAL (VALUES (env), (headers)) AS document(body)
               CROSS JOIN LATERAL
                   jsonb_path_query(body, 'strict $.** ? (@.type() == "string")') AS held(value)
               WHERE $1::uuid IS NULL OR mcp_servers.project_id = $1"#,
            &[&project_id],
        )
        .await?;
    let mut names = BTreeSet::new();
    for row in rows {
        let text: String = row.try_get(0).map_err(TransactionError::from)?;
        names.extend(referenced_names(&text));
    }
    Ok(names)
}
