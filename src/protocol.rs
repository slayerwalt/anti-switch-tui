//! The small protobuf envelope used by existing Antigravity SQLite records.
//! Only named login entries are replaced; unknown topic fields are retained.

use std::collections::BTreeMap;

use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::STANDARD, Engine};

use crate::{account::client_project_id, model::Credential};

pub const OAUTH_KEY: &str = "antigravityUnifiedStateSync.oauthToken";
pub const USER_KEY: &str = "antigravityUnifiedStateSync.userStatus";
pub const PROJECT_KEY: &str = "antigravityUnifiedStateSync.enterprisePreferences";
pub const DB_KEYS: [&str; 3] = [OAUTH_KEY, USER_KEY, PROJECT_KEY];
pub type Rows = BTreeMap<String, Option<String>>;

#[derive(Clone, Copy)]
pub(crate) enum Value<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    Fixed,
}

pub(crate) struct Field<'a> {
    pub number: u64,
    pub value: Value<'a>,
    encoded: &'a [u8],
}

pub(crate) fn varint(mut value: u64) -> Vec<u8> {
    let mut result = Vec::new();
    while value >= 128 {
        result.push((value as u8 & 127) | 128);
        value >>= 7;
    }
    result.push(value as u8);
    result
}

pub(crate) fn read_varint(input: &[u8], cursor: &mut usize) -> Result<u64> {
    let mut value = 0_u64;
    for shift in (0..70).step_by(7) {
        let byte = *input
            .get(*cursor)
            .ok_or_else(|| anyhow!("客户端 Protobuf 登录记录被截断。"))?;
        *cursor += 1;
        if shift == 63 && byte > 1 {
            bail!("客户端 Protobuf 登录记录整数溢出。");
        }
        value |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Ok(value);
        }
    }
    bail!("客户端 Protobuf 登录记录整数无效。")
}

pub(crate) fn fields(input: &[u8]) -> Result<Vec<Field<'_>>> {
    if input.len() > 8 * 1024 * 1024 {
        bail!("客户端登录记录超出允许大小。");
    }
    any_fields(input)
}

/// Splits a message of any size. Conversation records can hold whole prompts.
pub(crate) fn any_fields(input: &[u8]) -> Result<Vec<Field<'_>>> {
    let mut cursor = 0;
    let mut result = Vec::new();
    while cursor < input.len() {
        let start = cursor;
        let tag = read_varint(input, &mut cursor)?;
        let number = tag >> 3;
        if number == 0 || number >= 1 << 29 {
            bail!("客户端 Protobuf 登录记录字段编号无效。");
        }
        let value = match tag & 7 {
            0 => Value::Number(read_varint(input, &mut cursor)?),
            wire @ (1 | 2 | 5) => {
                let length = match wire {
                    1 => 8,
                    5 => 4,
                    _ => usize::try_from(read_varint(input, &mut cursor)?)
                        .map_err(|_| anyhow!("客户端登录记录长度无效。"))?,
                };
                let end = cursor
                    .checked_add(length)
                    .filter(|end| *end <= input.len())
                    .ok_or_else(|| anyhow!("客户端 Protobuf 登录记录被截断。"))?;
                let value = if wire == 2 {
                    Value::Bytes(&input[cursor..end])
                } else {
                    Value::Fixed
                };
                cursor = end;
                value
            }
            _ => bail!("客户端登录记录采用了暂不支持的 Protobuf 格式。"),
        };
        result.push(Field {
            number,
            value,
            encoded: &input[start..cursor],
        });
    }
    Ok(result)
}

fn bytes(input: &[u8], number: u64) -> Result<Option<Vec<u8>>> {
    for field in fields(input)? {
        if field.number == number {
            return match field.value {
                Value::Bytes(value) => Ok(Some(value.to_vec())),
                _ => bail!("客户端登录记录的字段类型无效。"),
            };
        }
    }
    Ok(None)
}

fn number(input: &[u8], wanted: u64) -> Result<u64> {
    for field in fields(input)? {
        if field.number == wanted {
            return match field.value {
                Value::Number(value) => Ok(value),
                _ => bail!("客户端登录记录的整数字段类型无效。"),
            };
        }
    }
    Ok(0)
}

fn string(input: &[u8], number: u64) -> Result<String> {
    String::from_utf8(bytes(input, number)?.unwrap_or_default())
        .map_err(|_| anyhow!("客户端登录记录包含无效文本。"))
}

pub(crate) fn blob(number: u64, value: &[u8]) -> Vec<u8> {
    let mut result = varint(number * 8 + 2);
    result.extend(varint(value.len() as u64));
    result.extend(value);
    result
}

fn decode(value: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(value)
        .map_err(|_| anyhow!("客户端登录记录包含无效的 Base64 数据。"))
}

fn read_topic(topic: Option<&str>, sentinel: &str) -> Result<Option<Vec<u8>>> {
    let Some(topic) = topic.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let mut found = None;
    for field in fields(&decode(topic)?)? {
        if field.number != 1 {
            continue;
        }
        let Value::Bytes(entry) = field.value else {
            bail!("客户端登录 Topic 的数据类型无效。");
        };
        if string(entry, 1)? != sentinel {
            continue;
        }
        if found.is_some() {
            bail!("客户端登录 Topic 含有重复的身份条目，请先修复客户端登录状态。");
        }
        let row = bytes(entry, 2)?.ok_or_else(|| anyhow!("客户端登录记录缺少 Row。"))?;
        let encoded = string(&row, 1)?;
        if encoded.is_empty() {
            bail!("客户端登录记录缺少凭据数据。");
        }
        found = Some(decode(&encoded)?);
    }
    Ok(found)
}

fn replace_topic(topic: Option<&str>, sentinel: &str, payload: Option<&[u8]>) -> Result<String> {
    // Reading validates the entry before replacement, instead of hiding damage.
    let _ = read_topic(topic, sentinel)?;
    let mut result = Vec::new();
    if let Some(topic) = topic.filter(|s| !s.is_empty()) {
        for field in fields(&decode(topic)?)? {
            let remove = if field.number == 1 {
                let Value::Bytes(entry) = field.value else {
                    bail!("客户端登录 Topic 的数据类型无效。");
                };
                string(entry, 1)? == sentinel
            } else {
                false
            };
            if !remove {
                result.extend(field.encoded);
            }
        }
    }
    if let Some(payload) = payload {
        let row = blob(1, STANDARD.encode(payload).as_bytes());
        let mut entry = blob(1, sentinel.as_bytes());
        entry.extend(blob(2, &row));
        result.extend(blob(1, &entry));
    }
    Ok(STANDARD.encode(result))
}

pub fn credential_from_rows(rows: &Rows) -> Result<Option<Credential>> {
    let oauth = rows.get(OAUTH_KEY).and_then(|value| value.as_deref());
    let Some(payload) = read_topic(oauth, "oauthTokenInfoSentinelKey")? else {
        return Ok(None);
    };
    let refresh_token = string(&payload, 3)?;
    if refresh_token.trim().is_empty() {
        bail!("客户端数据库登录记录缺少 refresh_token。");
    }
    let user = read_topic(
        rows.get(USER_KEY).and_then(|value| value.as_deref()),
        "userStatusSentinelKey",
    )?
    .unwrap_or_default();
    let project = read_topic(
        rows.get(PROJECT_KEY).and_then(|value| value.as_deref()),
        "enterpriseGcpProjectId",
    )?
    .unwrap_or_default();
    let timestamp = bytes(&payload, 4)?.unwrap_or_default();
    let expiry = i64::try_from(number(&timestamp, 1)?)
        .map_err(|_| anyhow!("客户端登录记录的时间超出范围。"))?;
    let id_token = string(&payload, 5)?;
    // Desktop profiles may keep a display name in one of the two user-status fields.
    let mut email = String::new();
    for field in [3, 7] {
        let text = string(&user, field)?;
        if crate::account::is_email(&text) {
            email = text;
            break;
        }
    }
    if email.is_empty() {
        email = crate::account::email_from_id_token(&id_token).unwrap_or_default();
    }
    // The upstream stringValue oneof is protobuf field 3, not field 1.
    let project_id = string(&project, 3)?;
    let credential = Credential {
        access_token: string(&payload, 1)?,
        refresh_token,
        expires_at: expiry,
        email,
        id_token: (!id_token.is_empty()).then_some(id_token),
        auth_method: "consumer".into(),
        oauth_client_key: None,
        project_id: (!project_id.is_empty()).then_some(project_id),
        is_gcp_tos: number(&payload, 6)? != 0,
    };
    crate::account::validate_credential(&credential)?;
    Ok(Some(credential))
}

pub fn updated_rows(rows: &Rows, credential: &Credential) -> Result<Rows> {
    if credential.refresh_token.is_empty() || credential.expires_at < 0 {
        bail!("待写入的账号凭据无效。");
    }
    // Validate all recognized entries before changing any of them.
    let _ = credential_from_rows(rows)?;
    let mut payload = blob(1, credential.access_token.as_bytes());
    payload.extend(blob(2, b"Bearer"));
    payload.extend(blob(3, credential.refresh_token.as_bytes()));
    let mut timestamp = varint(8);
    timestamp.extend(varint(credential.expires_at as u64));
    timestamp.extend([16, 0]);
    payload.extend(blob(4, &timestamp));
    if let Some(id_token) = &credential.id_token {
        payload.extend(blob(5, id_token.as_bytes()));
    }
    if credential.is_gcp_tos {
        payload.extend([48, 1]);
    }
    let mut result = rows.clone();
    result.insert(
        OAUTH_KEY.into(),
        Some(replace_topic(
            rows.get(OAUTH_KEY).and_then(|value| value.as_deref()),
            "oauthTokenInfoSentinelKey",
            Some(&payload),
        )?),
    );
    // Clear an old user's status even if imported metadata lacks an email.
    let mut user = blob(3, credential.email.as_bytes());
    user.extend(blob(7, credential.email.as_bytes()));
    result.insert(
        USER_KEY.into(),
        Some(replace_topic(
            rows.get(USER_KEY).and_then(|value| value.as_deref()),
            "userStatusSentinelKey",
            Some(&user),
        )?),
    );
    let previous = rows.get(PROJECT_KEY).and_then(|value| value.as_deref());
    let project_id = client_project_id(credential);
    if previous.is_some() || project_id.is_some() {
        let project = project_id.map(|value| blob(3, value.as_bytes()));
        result.insert(
            PROJECT_KEY.into(),
            Some(replace_topic(
                previous,
                "enterpriseGcpProjectId",
                project.as_deref(),
            )?),
        );
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn credential(label: &str) -> Credential {
        Credential {
            access_token: format!("access-{label}"),
            refresh_token: format!("refresh-{label}"),
            expires_at: 2_000_000_000,
            email: format!("{label}@example.test"),
            id_token: Some(format!("id-{label}")),
            auth_method: "consumer".into(),
            oauth_client_key: None,
            project_id: None,
            is_gcp_tos: false,
        }
    }

    #[test]
    fn oauth_fixture_uses_expected_wire_fields() {
        let rows = updated_rows(&Rows::new(), &credential("one")).unwrap();
        let value = credential_from_rows(&rows).unwrap().unwrap();
        assert_eq!(value.email, "one@example.test");
        assert_eq!(value.access_token, "access-one");
        assert_eq!(value.refresh_token, "refresh-one");
        assert_eq!(value.expires_at, 2_000_000_000);
    }

    #[test]
    fn desktop_email_uses_the_address_instead_of_a_display_name() {
        let mut rows = updated_rows(&Rows::new(), &credential("one")).unwrap();
        let user = [blob(3, b"Display Name"), blob(7, b"one@example.test")].concat();
        rows.insert(
            USER_KEY.into(),
            Some(replace_topic(None, "userStatusSentinelKey", Some(&user)).unwrap()),
        );
        assert_eq!(
            credential_from_rows(&rows).unwrap().unwrap().email,
            "one@example.test"
        );
    }

    #[test]
    fn oauth_wire_matches_a_literal_protocol_fixture() {
        let mut value = credential("fixture");
        value.access_token = "a".into();
        value.refresh_token = "r".into();
        value.expires_at = 1;
        value.id_token = None;
        let rows = updated_rows(&Rows::new(), &value).unwrap();
        let payload = read_topic(rows[OAUTH_KEY].as_deref(), "oauthTokenInfoSentinelKey")
            .unwrap()
            .unwrap();
        assert_eq!(
            payload,
            vec![
                0x0a, 1, b'a', 0x12, 6, b'B', b'e', b'a', b'r', b'e', b'r', 0x1a, 1, b'r', 0x22, 4,
                8, 1, 16, 0,
            ]
        );
    }

    #[test]
    fn enterprise_project_reads_upstream_field_three_literal() {
        // Independently specified upstream stringValue bytes: tag (3 << 3 | 2),
        // length 9, then "project-x". Do not use our project encoder here.
        let payload = b"\x1a\x09project-x";
        let mut rows = updated_rows(&Rows::new(), &credential("enterprise")).unwrap();
        rows.insert(
            PROJECT_KEY.into(),
            Some(replace_topic(None, "enterpriseGcpProjectId", Some(payload)).unwrap()),
        );
        let decoded = credential_from_rows(&rows).unwrap().unwrap();
        assert_eq!(decoded.project_id.as_deref(), Some("project-x"));
    }

    #[test]
    fn enterprise_project_writes_upstream_field_three_literal() {
        let mut value = credential("enterprise");
        value.project_id = Some("project-x".into());
        let rows = updated_rows(&Rows::new(), &value).unwrap();
        let payload = read_topic(rows[PROJECT_KEY].as_deref(), "enterpriseGcpProjectId")
            .unwrap()
            .unwrap();
        assert_eq!(payload, b"\x1a\x09project-x");
    }

    #[test]
    fn consumer_project_removes_enterprise_override_and_preserves_other_preferences() {
        let mut old = credential("old");
        old.project_id = Some("old-project".into());
        old.is_gcp_tos = true;
        let mut rows = updated_rows(&Rows::new(), &old).unwrap();
        rows.insert(
            PROJECT_KEY.into(),
            Some(
                replace_topic(
                    rows[PROJECT_KEY].as_deref(),
                    "unrelated-preference",
                    Some(b"keep me"),
                )
                .unwrap(),
            ),
        );
        let mut personal = credential("personal");
        personal.project_id = Some("aicode-consumers".into());
        let changed = updated_rows(&rows, &personal).unwrap();
        assert!(
            read_topic(changed[PROJECT_KEY].as_deref(), "enterpriseGcpProjectId")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            read_topic(changed[PROJECT_KEY].as_deref(), "unrelated-preference").unwrap(),
            Some(b"keep me".to_vec())
        );
        let loaded = credential_from_rows(&changed).unwrap().unwrap();
        assert!(loaded.project_id.is_none());
        assert!(!loaded.is_gcp_tos);
    }

    #[test]
    fn switching_preserves_other_topic_entries_and_unknown_outer_fields() {
        let unrelated = replace_topic(None, "unrelated", Some(b"keep me")).unwrap();
        let mut raw = decode(&unrelated).unwrap();
        raw.extend(blob(17, b"future metadata"));
        let mut rows = Rows::new();
        rows.insert(OAUTH_KEY.into(), Some(STANDARD.encode(raw)));
        let changed = updated_rows(&rows, &credential("new")).unwrap();
        let value = changed[OAUTH_KEY].as_deref();
        assert_eq!(
            read_topic(value, "unrelated").unwrap(),
            Some(b"keep me".to_vec())
        );
        assert_eq!(
            bytes(&decode(value.unwrap()).unwrap(), 17).unwrap(),
            Some(b"future metadata".to_vec())
        );
    }

    #[test]
    fn replacing_account_removes_old_project_and_identity() {
        let mut old = credential("old");
        old.project_id = Some("old-project".into());
        old.is_gcp_tos = true;
        let rows = updated_rows(&Rows::new(), &old).unwrap();
        let mut new = credential("new");
        new.id_token = None;
        new.email.clear();
        let changed = updated_rows(&rows, &new).unwrap();
        let loaded = credential_from_rows(&changed).unwrap().unwrap();
        assert!(loaded.id_token.is_none());
        assert!(loaded.project_id.is_none());
        assert!(loaded.email.is_empty());
        assert!(!loaded.is_gcp_tos);
    }

    #[test]
    fn malformed_wire_and_base64_fail_without_echoing_input() {
        let overflow = [vec![8], vec![0x80; 10]].concat();
        for data in [vec![0], vec![10, 12, 1], overflow, vec![11]] {
            assert!(fields(&data).is_err());
        }
        let mut rows = Rows::new();
        rows.insert(OAUTH_KEY.into(), Some("SENSITIVE-not-base64".into()));
        let error = updated_rows(&rows, &credential("new"))
            .err()
            .unwrap()
            .to_string();
        assert!(!error.contains("SENSITIVE"));
    }
}
