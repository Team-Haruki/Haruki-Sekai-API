use base64::Engine;
use serde::Deserialize;

use crate::error::AppError;

#[derive(Deserialize)]
struct JwtPayload {
    // userId appears as either a JSON string or a number depending on the
    // token source, same as in account files (see null_or_number_to_string).
    #[serde(
        alias = "userId",
        alias = "user_id",
        default,
        deserialize_with = "super::account::null_or_number_to_string"
    )]
    user_id: String,
}

#[derive(Deserialize)]
struct NuverseTokenPayload {
    sdk_open_id: Option<String>,
    // Decode the device claim separately to preserve legacy user ID extraction
    // even for local account files with unexpected device claim types.
    device_id: Option<serde_json::Value>,
}

pub fn extract_user_id_from_jwt(token: &str) -> Result<String, AppError> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err(AppError::ParseError("Invalid JWT format".to_string()));
    }
    let payload_b64 = parts[1];
    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(payload_b64))
        .map_err(|e| AppError::ParseError(format!("JWT base64 decode error: {}", e)))?;
    let payload: JwtPayload = sonic_rs::from_slice(&payload_bytes)
        .map_err(|e| AppError::ParseError(format!("JWT payload parse error: {}", e)))?;
    if payload.user_id.is_empty() {
        return Err(AppError::ParseError("userId not found in JWT".to_string()));
    }
    Ok(payload.user_id)
}

pub fn extract_user_id_from_nuverse_token(token: &str) -> Result<String, AppError> {
    nuverse_token_payload(token)?
        .sdk_open_id
        .ok_or_else(|| AppError::ParseError("sdk_open_id not found in token".to_string()))
}

pub(super) fn provider_login_claims(token: &str) -> Result<(String, String), AppError> {
    let payload = nuverse_token_payload(token)?;
    let user_id = payload
        .sdk_open_id
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|&id| id > 0)
        .ok_or_else(|| AppError::ParseError("Invalid Provider sdk_open_id".to_string()))?;
    let device_id = payload
        .device_id
        .and_then(|value| match value {
            serde_json::Value::Number(number) => number.as_u64(),
            serde_json::Value::String(text) => text.parse::<u64>().ok(),
            _ => None,
        })
        .filter(|&id| id > 0)
        .ok_or_else(|| AppError::ParseError("Invalid Provider device_id".to_string()))?;
    Ok((user_id.to_string(), device_id.to_string()))
}

fn nuverse_token_payload(token: &str) -> Result<NuverseTokenPayload, AppError> {
    let decoded_jwt = base64::engine::general_purpose::STANDARD
        .decode(token)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(token))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(token))
        .map_err(|e| AppError::ParseError(format!("Nuverse token base64 decode error: {}", e)))?;
    let jwt_str = String::from_utf8(decoded_jwt)
        .map_err(|e| AppError::ParseError(format!("Nuverse token UTF-8 error: {}", e)))?;
    let parts: Vec<&str> = jwt_str.split('.').collect();
    if parts.len() != 3 {
        return Err(AppError::ParseError(
            "Invalid Nuverse JWT format".to_string(),
        ));
    }
    let payload_b64 = parts[1];
    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(payload_b64))
        .map_err(|e| AppError::ParseError(format!("Nuverse JWT payload decode error: {}", e)))?;
    serde_json::from_slice(&payload_bytes)
        .map_err(|_| AppError::ParseError("Invalid Nuverse token payload".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_user_id_from_jwt() {
        let payload = r#"{"userId":"12345"}"#;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
        let jwt = format!("header.{}.signature", encoded);
        let result = extract_user_id_from_jwt(&jwt);
        assert_eq!(result.unwrap(), "12345");
    }

    #[test]
    fn test_extract_numeric_user_id_from_jwt() {
        let payload = r#"{"userId":12345}"#;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
        let jwt = format!("header.{}.signature", encoded);
        let result = extract_user_id_from_jwt(&jwt);
        assert_eq!(result.unwrap(), "12345");
    }

    #[test]
    fn test_extract_user_id_from_nuverse_token() {
        let jwt_payload = r#"{"sdk_open_id":"67890","device_id":123}"#;
        let jwt_payload_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(jwt_payload);
        let jwt = format!("header.{}.signature", jwt_payload_b64);
        let encoded = base64::engine::general_purpose::STANDARD.encode(&jwt);
        let result = extract_user_id_from_nuverse_token(&encoded);
        assert_eq!(result.unwrap(), "67890");
    }
}
