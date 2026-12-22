//! Pairing token view, rotation and pairing request approvals.

use crate::control::access::pairing::PairingRequest;
use crate::control::nodes::discovery::advertise_host;
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use qrcodegen::{QrCode, QrCodeEcc};
use serde::{Deserialize, Serialize};

use crate::{
    api::{
        auth::authorize,
        errors::{ControlError, conflict},
    },
    state::AppState,
};

#[derive(Debug, Clone, Serialize)]
pub struct PairingView {
    pub router_id: String,
    pub router_name: String,
    /// Host the phone should dial.
    pub host: String,
    /// Worker gRPC port.
    pub port: u16,
    pub endpoint: String,
    pub secret: String,
    pub expires_unix: u64,
    pub now_unix: u64,
    /// The exact QR payload text (JSON).
    pub payload: String,
    /// Clipboard-friendly `bicycle://pair?payload=…` link for the app.
    pub pair_url: String,
    /// Rendered QR code, ready to embed as an SVG data URL.
    pub qr_svg: String,
    pub fingerprint: Option<String>,
}

/// `GET /control/pairing`: QR payload and rendered SVG for the phone to scan.
pub async fn pairing(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<PairingView>, Response> {
    authorize(&state, &headers)?;
    Ok(Json(pairing_view(&state)))
}

/// `POST /control/pairing/rotate`: invalidate the current QR and issue a new one.
pub async fn rotate_pairing(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<PairingView>, Response> {
    authorize(&state, &headers)?;
    state.pairing.consume_pairing_secret().map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ControlError {
                error: err.to_string(),
            }),
        )
            .into_response()
    })?;
    Ok(Json(pairing_view(&state)))
}

/// `GET /control/pairing/requests`: phones waiting for console approval.
pub async fn pairing_requests(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<PairingRequest>>, Response> {
    authorize(&state, &headers)?;
    Ok(Json(state.pairing.approvals().list()))
}

#[derive(Debug, Clone, Deserialize)]
pub struct PairingDecisionBody {
    pub approve: bool,
}

/// `POST /control/pairing/requests/{id}` with `{ "approve": true }`.
pub async fn decide_pairing_request(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<PairingDecisionBody>,
) -> Result<Json<serde_json::Value>, Response> {
    authorize(&state, &headers)?;
    if !state.pairing.approvals().decide(&id, body.approve) {
        return Err(conflict(&format!(
            "pairing request {id:?} is no longer pending"
        )));
    }
    Ok(Json(serde_json::json!({
        "id": id,
        "approved": body.approve,
    })))
}

fn pairing_view(state: &AppState) -> PairingView {
    let host = advertise_host(&state.config);
    let port = state.config.worker_port;
    let payload = state.pairing.qr_payload(host.clone(), port);
    let payload_text = payload.to_qr_string();
    let pair_url = payload.to_pair_url();
    let (secret, expires_unix) = state.pairing.pairing_secret();
    PairingView {
        router_id: payload.router_id.clone(),
        router_name: payload.router_name.clone(),
        endpoint: format!("{host}:{port}"),
        host,
        port,
        fingerprint: payload.fingerprint.clone(),
        qr_svg: qr_svg(&payload_text),
        payload: payload_text,
        pair_url,
        secret,
        expires_unix,
        now_unix: crate::control::access::pairing::now_unix(),
    }
}

/// Render text as an SVG QR code: one rect per horizontal run of modules.
fn qr_svg(text: &str) -> String {
    let Ok(code) = QrCode::encode_text(text, QrCodeEcc::Medium) else {
        return String::new();
    };
    const BORDER: i32 = 2;
    let size = code.size() + BORDER * 2;
    let mut svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}" shape-rendering="crispEdges"><rect width="{size}" height="{size}" fill="#ffffff"/>"##
    );
    for y in 0..code.size() {
        let mut x = 0;
        while x < code.size() {
            if !code.get_module(x, y) {
                x += 1;
                continue;
            }
            let start = x;
            while x < code.size() && code.get_module(x, y) {
                x += 1;
            }
            svg.push_str(&format!(
                r##"<rect x="{}" y="{}" width="{}" height="1" fill="#000000"/>"##,
                start + BORDER,
                y + BORDER,
                x - start
            ));
        }
    }
    svg.push_str("</svg>");
    svg
}

#[cfg(test)]
mod tests {
    use super::*;
    use bicycle_protocol::{pairing::PairingPayload, version::PROTOCOL_VERSION};

    #[test]
    fn qr_svg_renders_modules() {
        let svg = qr_svg(r#"{"hello":"world"}"#);
        assert!(svg.starts_with("<svg"));
        assert!(svg.ends_with("</svg>"));
        assert!(svg.contains("<rect"));
    }

    #[test]
    fn pairing_payload_roundtrips_through_the_scanner() {
        let payload = PairingPayload {
            v: PROTOCOL_VERSION,
            router_id: "id".into(),
            router_name: "PC".into(),
            host: "192.168.1.10".into(),
            port: 8444,
            token: "a".repeat(64),
            fingerprint: None,
        };
        let qr = payload.to_qr_string();
        assert_eq!(PairingPayload::from_qr_string(&qr).unwrap(), payload);
        assert!(qr_svg(&qr).len() > 100);
    }
}
