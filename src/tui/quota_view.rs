//! Presentation of cached quota values. No client or network operations live here.
use std::collections::BTreeMap;

use crate::quota::{
    percentage, reset_time, AccountCheck, CheckStatus, ModelQuota, QuotaBucket, QuotaGroup,
    QuotaWindow,
};

// Only depth suffixes are interchangeable for this presentation. Routing modes
// such as -thinking/-tiered/@default, version suffixes and namespaces stay intact.
const DEPTH_SUFFIXES: [&str; 5] = ["-extra-low", "-xhigh", "-medium", "-high", "-low"];

fn base_id(id: &str) -> (&str, bool) {
    let id = id.trim();
    let lower = id.to_ascii_lowercase();
    for suffix in DEPTH_SUFFIXES {
        if lower.ends_with(suffix) && id.len() > suffix.len() {
            return (&id[..id.len() - suffix.len()], true);
        }
    }
    (id, false)
}

fn base_name(name: &str) -> String {
    let name = name.trim();
    let lower = name.to_ascii_lowercase();
    for depth in ["extra-low", "extra low", "xhigh", "medium", "high", "low"] {
        for suffix in [
            format!(" ({depth})"),
            format!(" [{depth}]"),
            format!("-{depth}"),
            format!(" {depth}"),
        ] {
            if lower.ends_with(&suffix) && name.len() > suffix.len() {
                return name[..name.len() - suffix.len()].trim().to_string();
            }
        }
    }
    name.to_string()
}

// Normalizing a depth suffix is for display only. Model requests use the original ID.
fn group_model(base: &str, members: &[&ModelQuota]) -> ModelQuota {
    let representative = members
        .iter()
        .copied()
        .find(|model| model.id.trim().eq_ignore_ascii_case(base))
        .unwrap_or(members[0]);
    let mut model = representative.clone();
    model.id = base.to_owned();
    if members.iter().any(|model| base_id(&model.id).1) {
        model.display_name = base_name(&model.display_name);
    }
    model
}

fn grouped<'a>(
    models: impl IntoIterator<Item = &'a ModelQuota>,
) -> Vec<(&'a str, Vec<&'a ModelQuota>)> {
    let mut positions: BTreeMap<String, usize> = BTreeMap::new();
    let mut groups: Vec<(&str, Vec<&ModelQuota>)> = Vec::new();
    for model in models {
        let (base, _) = base_id(&model.id);
        // Missing IDs cannot establish model identity; equal names are not keys.
        let existing = (!base.is_empty())
            .then(|| positions.get(&base.to_ascii_lowercase()).copied())
            .flatten();
        if let Some(index) = existing {
            groups[index].1.push(model);
        } else {
            if !base.is_empty() {
                positions.insert(base.to_ascii_lowercase(), groups.len());
            }
            groups.push((base, vec![model]));
        }
    }
    groups
}

pub(super) struct QuotaBar {
    pub label: &'static str,
    pub fraction: Option<f64>,
    pub value: String,
    pub resets: Option<[String; 2]>,
}

const SHARED_BUCKETS: [(&str, &str); 4] = [
    ("gemini-5h", "Gemini 5h"),
    ("gemini-weekly", "Gemini 周额度"),
    ("3p-5h", "Claude & GPT 5h"),
    ("3p-weekly", "Claude & GPT 周额度"),
];

fn shared_group(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "gemini" | "gemini models" | "gemini 模型" => Some("gemini"),
        "3p"
        | "claude and gpt models"
        | "claude and gpt"
        | "claude & gpt models"
        | "claude & gpt"
        | "other models"
        | "其他模型" => Some("3p"),
        _ => None,
    }
}

fn unique_enabled<'a>(buckets: impl Iterator<Item = &'a QuotaBucket>) -> Option<&'a QuotaBucket> {
    let mut enabled = buckets.filter(|bucket| !bucket.disabled);
    let first = enabled.next()?;
    enabled.next().is_none().then_some(first)
}

fn shared_bucket<'a>(groups: &'a [QuotaGroup], id: &str) -> Option<&'a QuotaBucket> {
    let (family, suffix) = id.split_once('-')?;
    let window = QuotaWindow::from_label(suffix)?;
    let mut exact = groups
        .iter()
        .flat_map(|g| &g.buckets)
        .filter(|b| b.id.trim().eq_ignore_ascii_case(id))
        .peekable();
    if exact.peek().is_some() {
        return unique_enabled(exact.filter(|b| b.period() == Some(window)));
    }
    // Older responses may identify only the group and window. An independent
    // model-specific bucket is never a substitute for a shared bucket.
    unique_enabled(
        groups
            .iter()
            .filter(|g| shared_group(&g.name) == Some(family))
            .flat_map(|g| &g.buckets)
            .filter(|b| {
                (b.id.trim().is_empty() || QuotaWindow::from_label(&b.id).is_some())
                    && b.period() == Some(window)
            }),
    )
}

pub(super) fn shared_bars(check: Option<&AccountCheck>) -> [QuotaBar; 4] {
    SHARED_BUCKETS.map(|(id, label)| {
        let bucket = check.and_then(|check| shared_bucket(&check.groups, id));
        let fraction = bucket
            .and_then(|b| b.remaining_fraction)
            .filter(|n| n.is_finite() && (0.0..=1.0).contains(n));
        let resets = bucket
            .and_then(|b| b.reset_time.as_deref())
            .filter(|raw| !raw.trim().is_empty())
            .map(|raw| {
                let full = reset_time(Some(raw));
                let compact = chrono::DateTime::parse_from_rfc3339(raw)
                    .ok()
                    .map(|t| {
                        t.with_timezone(&chrono::Utc)
                            .format("%m-%d %H:%M UTC")
                            .to_string()
                    })
                    .unwrap_or_else(|| full.clone());
                [full, compact]
            });
        QuotaBar {
            label,
            fraction,
            value: percentage(fraction),
            resets,
        }
    })
}

pub(super) fn available_model_list(check: Option<&AccountCheck>) -> String {
    let Some(check) = check else {
        return "尚无模型目录缓存。返回后按 u 刷新。".into();
    };
    if check.models.is_empty()
        && check.endpoints.iter().any(|endpoint| {
            endpoint.operation == "fetchAvailableModels" && endpoint.status != CheckStatus::Ok
        })
    {
        return "上次获取模型目录失败。返回后按 u 重试。".into();
    }

    // Some enabled catalog entries carry no per-model reading. Only an explicit
    // exhaustion or disablement rules out an otherwise valid entry.
    let available = check.models.iter().filter(|model| {
        !model.disabled
            && !model.id.trim().is_empty()
            && model
                .remaining_fraction
                .is_none_or(|value| value > 0.0 && value <= 1.0)
    });
    let entries: Vec<_> = grouped(available)
        .into_iter()
        .map(|(base, members)| {
            let model = group_model(base, &members);
            (model.label(), model.display_id())
        })
        .collect();
    if entries.is_empty() {
        return "缓存中暂无可用模型。返回后按 u 刷新。".into();
    }

    let mut counts = BTreeMap::new();
    for (label, _) in &entries {
        *counts.entry(label.as_str()).or_insert(0) += 1;
    }
    entries
        .iter()
        .map(|(label, id)| {
            if counts[label.as_str()] > 1 && label != id {
                format!("{label} · {id}")
            } else {
                label.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_slots_use_exact_ids_before_group_labels_and_ignore_independent_buckets() {
        let check = serde_json::from_value(serde_json::json!({"groups":[
            {"name":"Gemini Models", "buckets":[
                {"id":"gemini-argon-wtu-weekly","remaining_fraction":0.13},
                {"window":"weekly","remaining_fraction":0.88},
                {"id":"GEMINI-WEEKLY","remaining_fraction":0.943,"reset_time":"2026-12-08T14:41:57+08:00"}
            ]},
            {"name":"其他模型","buckets":[
                {"id":"weekly","remaining_fraction":0.77},
                {"id":"3p-weekly","disabled":true,"remaining_fraction":1.0},
                {"id":"3p-5h","remaining_fraction":0.000001}
            ]},
            {"name":"上游重命名的分组","buckets":[{"id":"gemini-5h","remaining_fraction":0.0}]}
        ]})).unwrap();
        let bars = shared_bars(Some(&check));
        assert_eq!(
            bars.each_ref().map(|b| b.value.as_str()),
            ["0.0%", "94.3%", "<0.1%", "未知"]
        );
        let resets = bars[1].resets.as_ref().unwrap();
        assert_eq!(resets[0], "2026-12-08 06:41:57 UTC");
        assert_eq!(resets[1], "12-08 06:41 UTC");
        assert!(shared_bars(None).iter().all(|b| b.fraction.is_none()));
    }

    #[test]
    fn unambiguous_group_and_window_can_supply_missing_ids() {
        let mut check: AccountCheck = serde_json::from_value(serde_json::json!({"groups":[
            {"name":"GEMINI MODELS", "buckets":[
                {"window":"FIVE_HOURS","remaining_fraction":1.0},
                {"id":"gemini-argon-wtu-weekly","window":"weekly","remaining_fraction":0.33}
            ]},
            {"name":"Claude and GPT models","buckets":[
                {"id":"5h","remaining_fraction":0.2},
                {"window":"5h","remaining_fraction":0.8},
                {"id":"7_days","remaining_fraction":0.7}
            ]},
            {"name":"独立模型分组","buckets":[{"id":"weekly","remaining_fraction":1.0}]}
        ]}))
        .unwrap();
        for name in ["Claude and GPT models", "Claude & GPT", "其他模型"] {
            check.groups[1].name = name.into();
            let bars = shared_bars(Some(&check));
            assert_eq!(bars[3].label, "Claude & GPT 周额度");
            assert_eq!(bars.map(|b| b.fraction), [Some(1.0), None, None, Some(0.7)]);
        }
        assert!(check.weekly_detail().contains("[7_days]  剩余 70.0%"));
    }

    #[test]
    fn conflicting_or_missing_readings_remain_unknown() {
        let check = serde_json::from_value(serde_json::json!({
            "models":[{"id":"gemini-4-carbon","remaining_fraction":1.0}],
            "groups":[{"name":"Gemini", "buckets":[
                {"id":"gemini-5h","window":"weekly","remaining_fraction":0.6},
                {"id":"gemini-weekly","remaining_fraction":0.5},
                {"id":"gemini-weekly","remaining_fraction":0.1},
                {"id":"3p-5h","reset_time":"ya29.HIDDEN_CANARY"},
                {"id":"3p-weekly","remaining_fraction":null}
            ]}]
        }))
        .unwrap();
        let bars = shared_bars(Some(&check));
        assert!(bars.iter().all(|bar| bar.value == "未知"));
        assert!(bars.iter().all(|bar| bar
            .resets
            .iter()
            .flatten()
            .all(|r| !r.contains("HIDDEN_CANARY"))));
        for (raw, expected) in [
            (Some(-0.0), "0.0%"),
            (Some(f64::NAN), "未知"),
            (Some(1.2), "未知"),
        ] {
            assert_eq!(percentage(raw), expected);
        }
    }

    #[test]
    fn catalog_lists_enabled_models_without_known_exhaustion_before_merging_depths() {
        let mut disabled = quota("a", "已禁用基准", Some(1.0));
        disabled.disabled = true;
        let mut only_disabled = quota("c-low", "已禁用 (Low)", None);
        only_disabled.disabled = true;
        let check = AccountCheck {
            models: vec![
                disabled,
                quota("a-high", "可用基础模型 (High)", Some(0.000_001)),
                quota("a-low", "已耗尽的档位", Some(0.0)),
                quota("b", "完全耗尽", Some(0.0)),
                only_disabled,
                quota("d", "", None),
                quota("e", "同名", Some(1.0)),
                quota("f", "同名", Some(0.5)),
            ],
            ..Default::default()
        };
        assert_eq!(
            available_model_list(Some(&check)),
            "可用基础模型\nd\n同名 · e\n同名 · f"
        );
    }

    fn quota(id: &str, name: &str, value: Option<f64>) -> ModelQuota {
        ModelQuota {
            id: id.into(),
            display_name: name.into(),
            remaining_fraction: value,
            reset_time: Some("2033-06-01T08:00:00Z".into()),
            ..Default::default()
        }
    }

    #[test]
    fn identical_depth_readings_collapse_without_changing_order_or_source_ids() {
        let check = AccountCheck {
            models: vec![
                quota("gemini-4-carbon-high", "Gemini 4 Carbon (High)", Some(0.42)),
                quota("gemini-4-argon", "Gemini 4 Argon", Some(0.57)),
                quota("gemini-4-carbon-low", "Gemini 4 Carbon (Low)", Some(0.42)),
                quota("gemini-4-carbon", "Gemini 4 Carbon", Some(0.42)),
                quota(
                    "gemini-4-hydrogen-xhigh",
                    "Gemini 4 Hydrogen (XHigh)",
                    Some(0.68),
                ),
            ],
            ..Default::default()
        };
        let original_ids = check
            .models
            .iter()
            .map(|m| m.id.clone())
            .collect::<Vec<_>>();
        let groups = grouped(check.models.iter());
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].1.len(), 3);
        assert_eq!(
            available_model_list(Some(&check)),
            "Gemini 4 Carbon\nGemini 4 Argon\nGemini 4 Hydrogen"
        );
        assert_eq!(
            original_ids,
            check
                .models
                .iter()
                .map(|m| m.id.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn depth_key_preserves_versions_modes_and_distinct_ids_with_equal_names() {
        for suffix in ["-extra-low", "-low", "-medium", "-high", "-xhigh"] {
            assert_eq!(
                base_id(&format!("gemini-4-model{suffix}")),
                ("gemini-4-model", true)
            );
        }
        assert_eq!(
            base_id("  GEMINI-4-MODEL-EXTRA-LOW  "),
            ("GEMINI-4-MODEL", true)
        );
        assert_eq!(
            base_id("gemini-4-model-high-low"),
            ("gemini-4-model-high", true)
        );
        for id in [
            "gemini-4-model-thinking",
            "gemini-4-model-tiered",
            "gemini-4-model@default",
            "gemini-4-model-high-preview",
            "gemini-4-model-extra",
            "gemini-4-model-flow",
        ] {
            assert_eq!(base_id(id), (id, false));
        }
        let check = AccountCheck {
            models: [
                "gemini-4-model-high",
                "gemini-4.1-model-high",
                "gemini-5-model-high",
                "gemini-4-model-thinking",
                "opaque-a-high",
                "opaque-b-high",
            ]
            .into_iter()
            .map(|id| quota(id, "Gemini 4 Same name (High)", Some(0.42)))
            .collect(),
            ..Default::default()
        };
        assert_eq!(grouped(check.models.iter()).len(), 6);
        let nameless = [
            quota("", "Gemini 4 Same", None),
            quota("", "Gemini 4 Same", None),
        ];
        assert_eq!(grouped(nameless.iter()).len(), 2);
    }

    #[test]
    fn empty_catalog_distinguishes_a_missing_snapshot_from_a_failed_catalog_request() {
        let mut check = AccountCheck::default();
        assert!(available_model_list(None).contains("尚无模型目录缓存"));
        assert!(available_model_list(Some(&check)).contains("暂无可用模型"));
        check.endpoints.push(crate::quota::EndpointResult {
            operation: "fetchAvailableModels".into(),
            status: CheckStatus::Forbidden,
            detail: String::new(),
        });
        assert!(available_model_list(Some(&check)).contains("获取模型目录失败"));
        check.endpoints[0].operation = "retrieveUserQuotaSummary".into();
        check.models.push(quota("exhausted", "已耗尽", Some(0.0)));
        assert!(available_model_list(Some(&check)).contains("暂无可用模型"));
    }

    #[test]
    fn catalog_names_and_ids_stay_redacted_when_grouping_depths() {
        let check = AccountCheck {
            models: vec![
                quota(
                    "1//ID_GROUP_CANARY-high",
                    "Gemini 4 1//NAME_GROUP_CANARY (High)",
                    Some(0.5),
                ),
                quota(
                    "1//ID_GROUP_CANARY-low",
                    "Gemini 4 1//NAME_GROUP_CANARY (Low)",
                    None,
                ),
            ],
            ..Default::default()
        };
        let details = available_model_list(Some(&check));
        assert!(!details.contains("ID_GROUP_CANARY") && !details.contains("NAME_GROUP_CANARY"));
    }
}
