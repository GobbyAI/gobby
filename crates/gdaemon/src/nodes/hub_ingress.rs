use axum::{body::Body, http::StatusCode};

use crate::node_commands::{CheckoutBody, ReportBody};

type Rejection = (StatusCode, &'static str);

pub async fn read_report(_body: Body, _max_request_bytes: usize) -> Result<ReportBody, Rejection> {
    Err((StatusCode::UNPROCESSABLE_ENTITY, "invalid_body"))
}

pub async fn read_checkout(
    _body: Body,
    _max_request_bytes: usize,
) -> Result<CheckoutBody, Rejection> {
    Err((StatusCode::UNPROCESSABLE_ENTITY, "invalid_body"))
}
