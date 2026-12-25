use gobby_comms::model::ChannelConfig;
use gobby_comms::store::StoreError;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::TELEGRAM;

const SYSTEM: &str = "System (gobby)";

pub(super) async fn resolve(
    pool: &Pool,
    machine_id: Uuid,
    channel: &ChannelConfig,
    session_id: Option<Uuid>,
) -> Result<Option<String>, StoreError> {
    if channel.channel_type != TELEGRAM {
        return Ok(None);
    }
    let Some(session_id) = session_id else {
        return Ok(Some(SYSTEM.into()));
    };
    let client = pool.get().await?;
    let Some(row) = client
        .query_opt(
            "SELECT s.source, s.seq_num, s.project_id, p.name AS project_name, \
         CASE WHEN jsonb_typeof(v.variables->'_agent_type') = 'string' \
         THEN v.variables->>'_agent_type' END AS seat \
         FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id \
         LEFT JOIN projects p ON p.id = s.project_id \
         WHERE s.id = $1 AND s.machine_id = $2",
            &[&session_id, &machine_id],
        )
        .await?
    else {
        return Ok(Some(SYSTEM.into()));
    };
    let source: String = row.try_get("source")?;
    let seat: Option<String> = row.try_get("seat")?;
    let sequence: Option<i32> = row.try_get("seq_num")?;
    let label = match source.as_str() {
        "comms" | "web-chat" | "web_chat" => "Responder".to_owned(),
        "system" => "System".to_owned(),
        _ => {
            let seat = seat
                .as_deref()
                .filter(|seat| *seat != "default")
                .map(str::trim);
            let label = match seat {
                None | Some("") => provider_label(&source).to_owned(),
                Some(seat) => definition_label(seat),
            };
            label
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(80)
                .collect()
        }
    };
    let reference = if let Some(number) = sequence {
        let project_name: Option<String> = row.try_get("project_name")?;
        match project_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            Some(name) => format!("{name}#{number}"),
            None => {
                let project_id: Uuid = row.try_get("project_id")?;
                format!("{project_id}#{number}")
            }
        }
    } else {
        session_id.to_string()
    };
    Ok(Some(format!("{label} ({reference})")))
}

fn definition_label(name: &str) -> String {
    let mut label = String::new();
    let mut continues_word = false;
    for character in name.chars() {
        match character {
            '-' | '_' => label.push(' '),
            _ if continues_word => label.extend(character.to_lowercase()),
            _ => label.extend(character.to_uppercase()),
        }
        continues_word = character.is_lowercase() || character.is_uppercase();
    }
    label
}

fn provider_label(source: &str) -> &str {
    let source = source.trim();
    match source.to_ascii_lowercase().as_str() {
        "agy" => "Antigravity",
        "claude" => "Claude",
        "claude_code" => "Claude Code",
        "codex" => "Codex",
        "droid" => "Droid",
        "grok" => "Grok",
        "pipeline" => "Pipeline",
        "system" => "System",
        "" | "unknown" => "Unknown",
        _ => source,
    }
}
