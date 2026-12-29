use std::collections::VecDeque;

use serde_json::Value;

use crate::{Client, CollectionId, RequestCost, Selection};

use super::mars::split_mars_date;
use super::{
    CostedMap, DatasetProfile, Planner, PlanningError, PlanningResult, RequestMap, Result,
    balanced_ranges,
};

enum CostSplit {
    Indivisible(RequestMap),
    Parts(Vec<RequestMap>),
}

fn split_cost_map(
    profile: DatasetProfile,
    mut request: RequestMap,
    suggested_parts: usize,
) -> Result<CostSplit> {
    for &key in profile.cost_split_axes() {
        match request.get(key) {
            Some(Value::Array(values)) if values.len() > 1 => {
                let ranges = balanced_ranges(values.len(), suggested_parts);
                let Some(Value::Array(values)) = request.remove(key) else {
                    unreachable!("selected axis is an array")
                };
                let mut values = values.into_iter();
                let parts =
                    ranges.map(|range| Value::Array(values.by_ref().take(range.len()).collect()));
                return Ok(CostSplit::Parts(expand_axis(request, key, parts)));
            }
            Some(Value::String(expression)) if key == "date" => {
                if let Some(parts) = split_mars_date(expression, suggested_parts)? {
                    request.remove(key);
                    return Ok(CostSplit::Parts(expand_axis(
                        request,
                        key,
                        parts.into_iter(),
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(CostSplit::Indivisible(request))
}

fn expand_axis(
    mut base: RequestMap,
    key: &str,
    parts: impl ExactSizeIterator<Item = Value>,
) -> Vec<RequestMap> {
    let count = parts.len();
    parts
        .enumerate()
        .map(|(index, value)| {
            let mut request = if index + 1 == count {
                std::mem::take(&mut base)
            } else {
                base.clone()
            };
            request.insert(key.into(), value);
            request
        })
        .collect()
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn suggested_part_count(cost: &RequestCost) -> usize {
    if cost.cost() > cost.preferred_limit() {
        (cost.cost() / cost.preferred_limit()).ceil() as usize
    } else {
        2
    }
    .max(2)
}

pub(super) async fn split_by_provider_cost(
    dataset: &CollectionId,
    profile: DatasetProfile,
    planner: Planner,
    client: &Client,
    maps: impl IntoIterator<Item = RequestMap>,
) -> PlanningResult<Vec<CostedMap>> {
    let mut pending: VecDeque<_> = maps.into_iter().collect();
    let mut accepted = Vec::new();
    let mut plan_changed = false;
    while let Some(map) = pending.pop_front() {
        let selection = Selection::from(map);
        let cost = client
            .estimate_cost(dataset, &selection)
            .await
            .map_err(|error| {
                if plan_changed {
                    PlanningError::CostingInterrupted(error)
                } else {
                    PlanningError::CostingUnavailable(error)
                }
            })?;
        let mut map = selection.into_map();
        let target = cost.preferred_limit();
        let needs_split = !cost.is_valid() || cost.cost() > target;
        if needs_split {
            let available_parts = planner
                .max_requests
                .get()
                .saturating_sub(accepted.len() + pending.len());
            let suggested_parts = suggested_part_count(&cost).min(available_parts.max(2));
            match split_cost_map(profile, map, suggested_parts)? {
                CostSplit::Parts(parts) => {
                    if parts.len() > available_parts {
                        return Err(PlanningError::InvalidRequest(format!(
                            "provider-aware plan exceeds the configured limit of {} requests",
                            planner.max_requests
                        )));
                    }
                    for part in parts.into_iter().rev() {
                        pending.push_front(part);
                    }
                    plan_changed = true;
                    continue;
                }
                CostSplit::Indivisible(request) => map = request,
            }
        }
        if !cost.is_valid() {
            return Err(PlanningError::InvalidRequest(format!(
                "provider rejected an indivisible request: {}",
                cost.invalid_reason().unwrap_or("unknown reason")
            )));
        }
        if cost.cost() > cost.limit() {
            return Err(PlanningError::InvalidRequest(format!(
                "provider cost {} exceeds the limit {} and the request cannot be split further",
                cost.cost(),
                cost.limit()
            )));
        }
        accepted.push((map, Some(cost)));
    }
    Ok(accepted)
}
#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn provider_splits_preserve_values_order_and_other_fields() {
        for (profile, axis) in [
            (DatasetProfile::Era5Hourly, "year"),
            (DatasetProfile::Era5Complete, "param"),
        ] {
            let original = json!({axis: [1, 2, 3, 4, 5], "custom": {"nested": [true, "x"]}});
            for suggested_parts in [2, 3, 10] {
                let CostSplit::Parts(parts) = split_cost_map(
                    profile,
                    original.as_object().unwrap().clone(),
                    suggested_parts,
                )
                .unwrap() else {
                    panic!("request should be split");
                };
                assert_eq!(parts.len(), suggested_parts.min(5));
                let values: Vec<_> = parts
                    .iter()
                    .flat_map(|part| part[axis].as_array().unwrap())
                    .collect();
                assert_eq!(
                    values,
                    original[axis]
                        .as_array()
                        .unwrap()
                        .iter()
                        .collect::<Vec<_>>()
                );
                for part in parts {
                    assert_eq!(part["custom"], original["custom"]);
                    assert_eq!(part.len(), 2);
                    assert_ne!(part[axis].as_array().unwrap().as_slice(), &[] as &[Value]);
                }
            }
        }
    }

    #[test]
    fn indivisible_provider_request_is_preserved() {
        let original = json!({"year": [2024], "custom": [1, 2, 3]});
        let CostSplit::Indivisible(request) = split_cost_map(
            DatasetProfile::Era5Hourly,
            original.as_object().unwrap().clone(),
            2,
        )
        .unwrap() else {
            panic!("request should be indivisible");
        };
        assert_eq!(&request, original.as_object().unwrap());
    }

    #[test]
    fn provider_date_splits_preserve_leap_day_and_other_fields() {
        let CostSplit::Parts(parts) = split_cost_map(
            DatasetProfile::Era5Complete,
            json!({"date": "20240228/to/20240302", "param": "129/130"})
                .as_object()
                .unwrap()
                .clone(),
            3,
        )
        .unwrap() else {
            panic!("date range should be split");
        };
        assert_eq!(
            parts,
            [
                json!({"date": "2024-02-28/to/2024-02-29", "param": "129/130"}),
                json!({"date": "2024-03-01", "param": "129/130"}),
                json!({"date": "2024-03-02", "param": "129/130"}),
            ]
            .map(|value| value.as_object().unwrap().clone())
        );
    }
}
