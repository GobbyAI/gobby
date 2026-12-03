use gobby_core::{admission::Caller, family::websocket::WsHandlerError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::lifecycle::Request;
use crate::inventory::{
    DEFAULT_STATES, InventoryPage, InventoryQuery, encode_page, owned_machine, parse_state,
};
use crate::repository::State;
use crate::ws_protocol::{
    TERMINAL_LIST_DEFAULT_PAGE_SIZE, TERMINAL_LIST_MAX_PAGE_SIZE, parse_list_cursor,
};

const GLOBAL_PROJECT: Uuid = Uuid::from_u128(2);

pub(super) async fn list(request: Request<'_>) -> Result<(), WsHandlerError> {
    let data = request.data;
    let Ok(before) = parse_list_cursor(data.get("cursor")) else {
        return reply_error(&request, "invalid_cursor").await;
    };
    let snapshot = request
        .lease
        .filter(|_| before.is_none())
        .map(|lease| lease.inventory_snapshot());
    let envelope = Map::from_iter([
        ("type".into(), json!("terminal_list")),
        ("request_id".into(), data["request_id"].clone()),
    ]);
    let mut page = InventoryPage::default();
    if let Some(lease) = request.lease {
        let Some(states) = states(&data["states"]) else {
            return reply_error(&request, "invalid_states").await;
        };
        let caller = &request.connection.caller;
        let projects = match caller {
            Caller::BrowserConfined(confined) => {
                Some(Uuid::parse_str(&confined.project_id).into_iter().collect())
            }
            Caller::Agent(claims) => {
                Some(Uuid::parse_str(&claims.project_id).into_iter().collect())
            }
            _ => data["project_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(|id| {
                    Uuid::parse_str(id)
                        .map_or_else(|_| vec![GLOBAL_PROJECT], |id| vec![id, GLOBAL_PROJECT])
                }),
        };
        if let Ok(machine) = owned_machine(request.context, lease, caller).await {
            let limit = match &data["limit"] {
                Value::Number(n) if n.is_u64() => {
                    n.as_u64()
                        .unwrap_or_default()
                        .clamp(1, TERMINAL_LIST_MAX_PAGE_SIZE as u64) as usize
                }
                Value::Number(n) if n.is_i64() => 1,
                _ => TERMINAL_LIST_DEFAULT_PAGE_SIZE,
            };
            page = lease
                .effects()
                .inventory(InventoryQuery {
                    machine,
                    projects,
                    states,
                    backend: None,
                    before,
                    limit,
                })
                .await
                .map_err(|_| WsHandlerError)?;
        }
    }
    match encode_page(
        request.lease.map(AsRef::as_ref),
        &page,
        snapshot.as_ref(),
        &envelope,
        false,
    )
    .await
    {
        Ok(payload) => {
            let _ = request.reply(&payload).await;
            Ok(())
        }
        Err(_) => reply_error(&request, "terminal_page_too_large").await,
    }
}

fn states(raw: &Value) -> Option<Vec<State>> {
    if raw.is_null() {
        return Some(DEFAULT_STATES.to_vec());
    }
    let states = raw.as_array().filter(|states| !states.is_empty())?;
    states
        .iter()
        .map(|state| parse_state(state.as_str()?))
        .collect()
}

async fn reply_error(request: &Request<'_>, code: &'static str) -> Result<(), WsHandlerError> {
    let _ = request
        .reply(&json!({
            "type": "terminal_error", "code": code, "request_id": request.data["request_id"],
        }))
        .await;
    Ok(())
}
