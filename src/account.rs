//! Credential format compatibility without coupling to a desktop framework.

use std::collections::BTreeSet;

use anyhow::{anyhow, bail, ensure, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};

use crate::model::{Credential, MAX_RT_IMPORT_BYTES};

const MAX_TOKEN_BYTES: usize = 1024 * 1024;
const MAX_EXPIRY: i64 = 253_402_300_799;

const MAX_REFRESH_TOKEN_BYTES: usize = 4096;
const MAX_REFRESH_TOKEN_COUNT: usize = 100;

fn extract_refresh_tokens(
    text: &str,
    seen: &mut BTreeSet<String>,
    output: &mut Vec<String>,
) -> Result<()> {
    let bytes = text.as_bytes();
    let mut cursor = 0;
    while cursor + 3 <= bytes.len() {
        if &bytes[cursor..cursor + 3] != b"1//" {
            cursor += 1;
            continue;
        }
        let start = cursor;
        cursor += 3;
        let body_start = cursor;
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric() || matches!(bytes[cursor], b'_' | b'-'))
        {
            cursor += 1;
        }
        if cursor == body_start {
            continue;
        }
        if cursor - start > MAX_REFRESH_TOKEN_BYTES {
            bail!("单个 Refresh Token 超过 4096 字节限制。");
        }
        // All matched bytes are ASCII, so both offsets are UTF-8 boundaries.
        let token = &text[start..cursor];
        if seen.insert(token.to_owned()) {
            if output.len() >= MAX_REFRESH_TOKEN_COUNT {
                bail!("一次最多导入 100 个不同的 Refresh Token。");
            }
            output.push(token.to_owned());
        }
    }
    Ok(())
}

fn collect_json_refresh_tokens(
    value: &Value,
    seen: &mut BTreeSet<String>,
    output: &mut Vec<String>,
) -> Result<()> {
    match value {
        Value::String(text) => extract_refresh_tokens(text, seen, output)?,
        Value::Array(values) => {
            for value in values {
                collect_json_refresh_tokens(value, seen, output)?;
            }
        }
        Value::Object(values) => {
            // serde_json preserve_order retains the input's object field order.
            for value in values.values() {
                collect_json_refresh_tokens(value, seen, output)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Extract pasted Google refresh tokens without making requests or storing data.
/// JSON is decoded first so escaped slash sequences work as well as plain text.
/// Parsing confirms shape only; OAuth validation is a separate mandatory step.
pub fn parse_refresh_tokens(input: &str) -> Result<Vec<String>> {
    if input.len() > MAX_RT_IMPORT_BYTES {
        bail!("Refresh Token 输入超过 1 MiB 限制。");
    }
    if input
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        bail!("Refresh Token 输入含有不支持的控制字符。");
    }
    let mut output = Vec::new();
    let mut seen = BTreeSet::new();
    match serde_json::from_str::<Value>(input.trim()) {
        Ok(value) => collect_json_refresh_tokens(&value, &mut seen, &mut output)?,
        Err(_) => extract_refresh_tokens(input, &mut seen, &mut output)?,
    }
    if output.is_empty() {
        bail!("没有找到有效格式的 Refresh Token；请粘贴以 1// 开头的完整 RT。");
    }
    Ok(output)
}

/// Names are display aliases, never file names. Reject terminal control text.
pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.chars().count() > 96
        || name.trim() != name
        || matches!(name, "." | "..")
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
    {
        bail!("账号别名需为 1–96 个字符，不能包含控制字符、路径分隔符或首尾空白。");
    }
    Ok(())
}

fn object(value: &Value) -> Result<&Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| anyhow!("凭据必须是 JSON 对象。"))
}

fn optional_text(map: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            if value.len() > MAX_TOKEN_BYTES || value.chars().any(char::is_control) {
                bail!("凭据字段 {key} 包含无效字符或超出长度限制。");
            }
            Ok((!value.trim().is_empty()).then(|| value.trim().to_owned()))
        }
        _ => bail!("凭据字段 {key} 必须是字符串。"),
    }
}

fn first_text(maps: &[&Map<String, Value>], key: &str) -> Result<Option<String>> {
    let mut first = None;
    for map in maps {
        let value = optional_text(map, key)?;
        if first.is_none() {
            first = value;
        }
    }
    Ok(first)
}

fn parse_expiry(value: &Value) -> Result<i64> {
    let number = match value {
        Value::Null => return Ok(0),
        Value::Number(number) => number.as_f64(),
        Value::String(text) if text.trim().is_empty() => return Ok(0),
        Value::String(text) => {
            if let Ok(number) = text.parse::<f64>() {
                Some(number)
            } else {
                let date = DateTime::parse_from_rfc3339(text)
                    .map_err(|_| anyhow!("Token 过期时间格式无效，需要带时区的 RFC3339 时间。"))?;
                let stamp = date.timestamp();
                if !(0..=MAX_EXPIRY).contains(&stamp) {
                    bail!("Token 过期时间超出支持范围。");
                }
                return Ok(stamp);
            }
        }
        _ => None,
    }
    .ok_or_else(|| anyhow!("Token 过期时间必须是时间戳或 RFC3339 字符串。"))?;
    if !number.is_finite() || number < 0.0 {
        bail!("Token 过期时间超出支持范围。");
    }
    let seconds = if number > 10_000_000_000.0 {
        number / 1000.0
    } else {
        number
    };
    if seconds > MAX_EXPIRY as f64 {
        bail!("Token 过期时间超出支持范围。");
    }
    Ok(seconds.floor() as i64)
}

pub(crate) fn is_email(email: &str) -> bool {
    email.len() <= 320
        && !email.chars().any(|c| c.is_control() || c.is_whitespace())
        && email.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty() && !domain.is_empty() && !domain.contains('@')
        })
}

/// JWT decoding supplies display metadata only, never signature validation.
pub(crate) fn email_from_id_token(token: &str) -> Option<String> {
    let segment = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(segment.trim_end_matches('=')).ok()?;
    let payload: Value = serde_json::from_slice(&bytes).ok()?;
    let email = payload.get("email")?.as_str()?;
    is_email(email).then(|| email.to_owned())
}

pub fn parse_credential(value: &Value) -> Result<Credential> {
    let outer = object(value)?;
    let source = match outer.get("credential").or_else(|| outer.get("credentials")) {
        Some(value) => object(value)?,
        None => outer,
    };
    let token = match source.get("token") {
        Some(value) => object(value)?,
        None => source,
    };
    let maps = [token, source, outer];
    let refresh_token = first_text(&maps, "refresh_token")?.ok_or_else(|| {
        anyhow!("凭据中缺少 refresh_token；请导入完整账号文件或保存已登录的客户端。")
    })?;
    let access_token = first_text(&maps, "access_token")?.unwrap_or_default();
    let id_token = first_text(&maps, "id_token")?;
    let email = first_text(&[source, outer, token], "email")?
        .or(first_text(&[source, outer, token], "id_token_email")?)
        .or_else(|| id_token.as_deref().and_then(email_from_id_token))
        .unwrap_or_default();
    if email.len() > 320 {
        bail!("账号邮箱超出长度限制。");
    }
    let expiry = ["expires_at", "expiry_timestamp", "expiry_date", "expiry"]
        .into_iter()
        .find_map(|key| token.get(key).or_else(|| source.get(key)))
        .map(parse_expiry)
        .transpose()?
        .unwrap_or(0);
    // expires_in alone is relative to an unknown capture time. Treat it as expired.
    let is_gcp_tos = match token.get("is_gcp_tos").or_else(|| source.get("is_gcp_tos")) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        _ => bail!("is_gcp_tos 必须是布尔值。"),
    };
    Ok(Credential {
        access_token,
        refresh_token,
        expires_at: expiry,
        email,
        id_token,
        auth_method: first_text(&maps, "auth_method")?.unwrap_or_else(|| "consumer".into()),
        oauth_client_key: first_text(&maps, "oauth_client_key")?,
        project_id: first_text(&maps, "project_id")?,
        is_gcp_tos,
    })
}

/// The consumer routing project is metadata, not a caller-owned billing project.
/// Keep custom projects, including legacy credentials without enterprise markers.
pub(crate) fn client_project_id(credential: &Credential) -> Option<&str> {
    credential
        .project_id
        .as_deref()
        .filter(|project| *project != "aicode-consumers")
}

pub fn native_payload(credential: &Credential, previous: Option<&Value>) -> Result<Value> {
    validate_credential(credential)?;
    if credential.access_token.is_empty() || credential.expires_at == 0 {
        bail!("缺少可写入客户端的 access_token 或过期时间，请先刷新账号凭据。");
    }
    let mut output = match previous {
        None => Map::new(),
        Some(value) => object(value)?.clone(),
    };
    let mut token = match output.remove("token") {
        None => Map::new(),
        Some(Value::Object(value)) => value,
        Some(_) => bail!("原生凭据的 token 字段无效，已停止覆盖。"),
    };
    // Preserve unrelated fields, but never carry forward an old account identity.
    for field in [
        // These wrappers take precedence over `token` in parse_credential.
        // Native output has a single authoritative token object.
        "credential",
        "credentials",
        "access_token",
        "refresh_token",
        "token_type",
        "expiry",
        "expires_in",
        "expires_at",
        "expiry_timestamp",
        "expiry_date",
        "id_token",
        "email",
        "id_token_email",
        "project_id",
        "oauth_client_key",
        "is_gcp_tos",
        "auth_method",
    ] {
        output.remove(field);
        token.remove(field);
    }
    let expiry = DateTime::<Utc>::from_timestamp(credential.expires_at, 0)
        .ok_or_else(|| anyhow!("Token 过期时间超出支持范围。"))?
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    token.insert("access_token".into(), json!(credential.access_token));
    token.insert("refresh_token".into(), json!(credential.refresh_token));
    token.insert("token_type".into(), json!("Bearer"));
    token.insert("expiry".into(), json!(expiry));
    token.insert(
        "expires_in".into(),
        json!((credential.expires_at - Utc::now().timestamp()).max(0)),
    );
    output.insert("token".into(), Value::Object(token));
    output.insert("auth_method".into(), json!(credential.auth_method));
    if !credential.email.is_empty() {
        output.insert("id_token_email".into(), json!(credential.email));
    }
    if let Some(id_token) = &credential.id_token {
        output.insert("id_token".into(), json!(id_token));
    }
    if let Some(project_id) = client_project_id(credential) {
        output.insert("project_id".into(), json!(project_id));
    }
    let result = Value::Object(output);
    let decoded = parse_credential(&result)?;
    ensure!(
        decoded.access_token == credential.access_token
            && decoded.refresh_token == credential.refresh_token
            && decoded.expires_at == credential.expires_at
            && decoded.project_id.as_deref() == client_project_id(credential)
            && (credential.email.is_empty() || decoded.email == credential.email),
        "原生凭据编码后回读不一致，已停止写入。"
    );
    Ok(result)
}

pub(crate) fn validate_credential(credential: &Credential) -> Result<()> {
    let value = serde_json::to_value(credential).map_err(|_| anyhow!("无法编码账号凭据。"))?;
    parse_credential(&value)?;
    if credential.refresh_token.trim() != credential.refresh_token
        || credential.access_token.trim() != credential.access_token
        || credential.auth_method.trim().is_empty()
        || credential.email.trim() != credential.email
        || credential
            .id_token
            .as_deref()
            .is_some_and(|token| token.trim().is_empty())
    {
        bail!("账号库中的凭据字段未规范化，请重新导入或保存账号。");
    }
    if credential.expires_at < 0 || credential.expires_at > MAX_EXPIRY {
        bail!("Token 过期时间超出支持范围。");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Account;

    fn sample() -> Credential {
        parse_credential(&json!({"email":"work@example.test", "access_token":"fake-access", "refresh_token":"fake-refresh", "expires_at":2_000_000_000})).unwrap()
    }

    #[test]
    fn parses_native_manager_and_flat_formats() {
        let native = parse_credential(&json!({"token":{"access_token":"a","refresh_token":"r","expiry":"2033-05-18T03:33:20Z"},"id_token_email":"a@example.test"})).unwrap();
        let manager = parse_credential(&json!({"email":"a@example.test","token":{"access_token":"a","refresh_token":"r","expiry_timestamp":2_000_000_000}})).unwrap();
        let flat = parse_credential(
            &json!({"access_token":"a","refresh_token":"r","expiry_date":2_000_000_000_000_i64}),
        )
        .unwrap();
        assert_eq!(native.expires_at, manager.expires_at);
        assert_eq!(flat.expires_at, manager.expires_at);
        assert_eq!(native.email, manager.email);
    }

    #[test]
    fn normalized_account_roundtrip_and_relative_expiry_stays_unknown() {
        let original = sample();
        let account = Account {
            weekly_history: vec![],
            check: None,
            name: "工作".into(),
            credential: original,
            saved_at: 1,
        };
        let parsed = parse_credential(&serde_json::to_value(account).unwrap()).unwrap();
        assert_eq!(parsed.refresh_token, "fake-refresh");
        let relative = parse_credential(&json!({"refresh_token":"r","expires_in":3600})).unwrap();
        assert_eq!(relative.expires_at, 0);
    }

    #[test]
    fn invalid_input_errors_do_not_echo_values() {
        for value in [
            json!({"refresh_token":{},"access_token":"sensitive-test-access"}),
            json!({"refresh_token":"sensitive-test-refresh","expiry":"sensitive-test-expiry"}),
            json!({"refresh_token":"sensitive-test-refresh","email":"bad\u{001b}[2J"}),
            json!({"refresh_token":"r","is_gcp_tos":"sensitive-test-mode"}),
        ] {
            let error = parse_credential(&value).err().unwrap().to_string();
            assert!(!error.contains("sensitive-test"));
        }
    }

    #[test]
    fn native_update_preserves_unrelated_fields_and_clears_old_identity() {
        let old = json!({"opaque":{"keep":true}, "email":"old@example.test", "id_token":"old-id", "project_id":"old-project", "token":{"refresh_token":"old-r","email":"old@example.test","id_token":"nested-old","server_extension":17}});
        let next = native_payload(&sample(), Some(&old)).unwrap();
        assert_eq!(next["opaque"]["keep"], true);
        assert_eq!(next["token"]["server_extension"], 17);
        assert!(next.get("id_token").is_none());
        assert!(next.get("project_id").is_none());
        assert!(next["token"].get("email").is_none());
        assert!(next["token"].get("id_token").is_none());
        assert_eq!(next["id_token_email"], "work@example.test");
    }

    #[test]
    fn native_omits_consumer_project_and_clears_previous_overrides() {
        let mut credential = sample();
        credential.project_id = Some("aicode-consumers".into());
        let previous = json!({
            "project_id": "aicode-consumers",
            "token": {"project_id": "old-project", "server_extension": 17},
            "opaque": {"keep": true}
        });
        for previous in [None, Some(&previous)] {
            let next = native_payload(&credential, previous).unwrap();
            assert!(next.get("project_id").is_none());
            assert!(next["token"].get("project_id").is_none());
            assert!(parse_credential(&next).unwrap().project_id.is_none());
            if previous.is_some() {
                assert_eq!(next["token"]["server_extension"], 17);
                assert_eq!(next["opaque"]["keep"], true);
            }
        }
        assert_eq!(credential.project_id.as_deref(), Some("aicode-consumers"));
    }

    #[test]
    fn native_update_normalizes_legacy_wrappers_before_semantic_readback() {
        let credential = sample();
        let old = json!({
            "access_token": "old-access",
            "refresh_token": "old-refresh",
            "expires_at": 1_000_000_000,
            "email": "old@example.test",
            "id_token": "old-id-token",
            "project_id": "old-project"
        });
        for wrapper in ["credential", "credentials"] {
            let mut previous = json!({
                "opaque": {"keep": true},
                "token": {"server_extension": 17, "refresh_token": "old-token-refresh"},
                "email": "old-root@example.test"
            });
            previous[wrapper] = old.clone();
            let next = native_payload(&credential, Some(&previous)).unwrap();
            let decoded = parse_credential(&next).unwrap();
            assert_eq!(decoded.access_token, credential.access_token);
            assert_eq!(decoded.refresh_token, credential.refresh_token);
            assert_eq!(decoded.expires_at, credential.expires_at);
            assert_eq!(decoded.email, credential.email);
            assert!(decoded.id_token.is_none());
            assert!(decoded.project_id.is_none());
            assert!(next.get("credential").is_none());
            assert!(next.get("credentials").is_none());
            assert_eq!(next["opaque"]["keep"], true);
            assert_eq!(next["token"]["server_extension"], 17);
            assert!(!next.to_string().contains("old-refresh"));
        }
    }

    #[test]
    fn native_update_removes_both_wrappers_when_they_coexist() {
        let previous = json!({
            "credential": {"token": {"refresh_token": "first-old", "expiry": "2001-01-01T00:00:00Z"}},
            "credentials": {"refresh_token": "second-old", "expiry_date": 900_000_000_000_i64},
            "application_extension": [1, 2, 3]
        });
        let credential = sample();
        let next = native_payload(&credential, Some(&previous)).unwrap();
        let decoded = parse_credential(&next).unwrap();
        assert_eq!(decoded.refresh_token, credential.refresh_token);
        assert_eq!(decoded.expires_at, credential.expires_at);
        assert_eq!(next["application_extension"], json!([1, 2, 3]));
        assert!(next.get("credential").is_none());
        assert!(next.get("credentials").is_none());
    }

    #[test]
    fn empty_refresh_and_non_object_previous_are_rejected() {
        assert!(parse_credential(&json!({"refresh_token":"  "})).is_err());
        assert!(native_payload(&sample(), Some(&json!([]))).is_err());
        assert!(native_payload(&sample(), Some(&json!({"token":[]}))).is_err());
    }

    #[test]
    fn refresh_token_paste_preserves_first_appearance_and_deduplicates() {
        let parsed =
            parse_refresh_tokens(" 1//token_z\n1//token_a\r\n1//token_z, 1//token_b-2_3 ").unwrap();
        assert_eq!(parsed, vec!["1//token_z", "1//token_a", "1//token_b-2_3"]);
    }

    #[test]
    fn refresh_token_json_handles_nested_and_escaped_values() {
        let parsed = parse_refresh_tokens(
            r#"{"accounts":[{"refresh_token":"1\/\/escaped_a"},{"token":{"refresh_token":"1//plain_b"}},{"credential":{"refresh_token":"1//escaped_a"}}]}"#,
        ).unwrap();
        assert_eq!(parsed, vec!["1//escaped_a", "1//plain_b"]);
        let strings = parse_refresh_tokens(r#"["1//array_a", "1//array_b"]"#).unwrap();
        assert_eq!(strings, vec!["1//array_a", "1//array_b"]);
    }

    #[test]
    fn refresh_token_parse_errors_never_repeat_pasted_input() {
        for input in [
            "",
            "sensitive_invalid_paste",
            "1//",
            "private_marker\u{001b}[2J 1//fixture",
        ] {
            let error = parse_refresh_tokens(input).unwrap_err().to_string();
            assert!(!error.contains("sensitive_invalid_paste"));
            assert!(!error.contains("private_marker"));
            assert!(!error.contains("1//fixture"));
        }
    }

    #[test]
    fn refresh_token_parser_bounds_input_token_size_and_unique_count() {
        assert!(parse_refresh_tokens(&"x".repeat(MAX_RT_IMPORT_BYTES + 1)).is_err());
        let too_long = format!("1//{}", "x".repeat(MAX_REFRESH_TOKEN_BYTES));
        assert!(parse_refresh_tokens(&too_long).is_err());
        let many = (0..=MAX_REFRESH_TOKEN_COUNT)
            .map(|index| format!("1//fixture_{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(parse_refresh_tokens(&many).is_err());
        let repeated = "1//one_fixture\n".repeat(MAX_REFRESH_TOKEN_COUNT + 1);
        assert_eq!(parse_refresh_tokens(&repeated).unwrap().len(), 1);
    }
}
