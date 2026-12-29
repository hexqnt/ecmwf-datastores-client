use serde_json::{Value, json};

use crate::{Client, CollectionId, Selection};

use super::{
    CostedMap, DatasetProfile, Plan, PlannedRequest, Planner, PlanningError, PlanningRequest,
    PlanningResult, RequestMap, Result, ensure_absent,
};
use super::{
    calendar::{self, CalendarEstimateScratch, estimate_calendar_items, split_calendar_map},
    costing::split_by_provider_cost,
    mars::{estimate_mars_items, split_mars_requests},
};

pub(super) fn build_local_plan(spec: &PlanningRequest, planner: Planner) -> Result<Plan> {
    validate_request(spec)?;
    let mut base = spec.request().as_map().clone();
    apply_area(spec, &mut base)?;
    let maps = match (spec.profile(), spec.time()) {
        (DatasetProfile::Era5Complete | DatasetProfile::Other, None) => vec![base],
        (profile, None) => split_calendar_map(
            base,
            profile,
            planner.max_items.get(),
            planner.max_requests.get(),
        )?,
        (DatasetProfile::Era5Complete, Some(time)) => {
            ensure_absent(&base, &["date"])?;
            if !time.times().is_empty() {
                ensure_absent(&base, &["time"])?;
            }
            split_mars_requests(
                &base,
                time,
                planner.max_items.get(),
                planner.max_requests.get(),
            )?
        }
        (DatasetProfile::Other, Some(_)) => {
            unreachable!("unsupported structured ranges are rejected while parsing")
        }
        (profile, Some(time)) => calendar::build_maps(&base, time, profile, planner)?,
    };
    finish_maps(
        spec.dataset().clone(),
        spec.profile(),
        planner,
        maps.into_iter().map(|map| (map, None)),
    )
}

fn apply_area(spec: &PlanningRequest, request: &mut RequestMap) -> Result<()> {
    let Some(area) = spec.area() else {
        return Ok(());
    };
    ensure_absent(request, &["area"])?;
    let [north, west, south, east] = area.cds_order();
    if spec.profile() == DatasetProfile::Era5Complete {
        request.insert(
            "area".into(),
            Value::String(format!(
                "{}/{}/{}/{}",
                format_coord(north),
                format_coord(west),
                format_coord(south),
                format_coord(east)
            )),
        );
    } else {
        request.insert("area".into(), json!([north, west, south, east]));
    }
    Ok(())
}

fn finish_maps(
    dataset: CollectionId,
    profile: DatasetProfile,
    planner: Planner,
    maps: impl ExactSizeIterator<Item = CostedMap>,
) -> Result<Plan> {
    ensure_request_limit(maps.len(), planner)?;
    let mut scratch = CalendarEstimateScratch::default();
    let plan = maps
        .map(|(map, provider_cost)| {
            let estimated_items = if profile == DatasetProfile::Era5Complete {
                estimate_mars_items(&map)?
            } else {
                estimate_calendar_items(profile, &map, &mut scratch)?
            };
            Ok(PlannedRequest {
                estimated_items,
                selection: Selection::from(map),
                provider_cost,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(items) = plan
        .iter()
        .filter_map(|request| request.estimated_items)
        .find(|&items| items > planner.max_items.get())
    {
        invalid!(
            "request is estimated at {} items but cannot be safely split below the configured limit of {}; use [time] for ERA5 ranges or reduce the raw request",
            items,
            planner.max_items
        );
    }
    Ok(Plan {
        dataset,
        profile,
        requests: plan,
    })
}

fn format_coord(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

fn ensure_request_limit(requests: usize, planner: Planner) -> Result<()> {
    if requests > planner.max_requests.get() {
        invalid!(
            "plan contains {requests} requests but the configured limit is {}",
            planner.max_requests
        );
    }
    Ok(())
}

fn validate_request(spec: &PlanningRequest) -> Result<()> {
    let profile = spec.profile();
    if spec.time().is_some() && profile == DatasetProfile::Other {
        invalid!(
            "structured time ranges are not supported for collection `{}`",
            spec.dataset()
        );
    }
    if spec.area().is_some() && profile == DatasetProfile::Other {
        invalid!(
            "structured areas are not supported for collection `{}`",
            spec.dataset()
        );
    }
    if matches!(
        profile,
        DatasetProfile::Era5Hourly | DatasetProfile::Era5LandHourly
    ) && spec.time().is_some_and(|time| time.times().is_empty())
    {
        invalid!("hourly ERA5 ranges must contain at least one time of day");
    }
    if profile == DatasetProfile::Era5Daily
        && spec.time().is_some_and(|time| !time.times().is_empty())
    {
        invalid!("daily ERA5 ranges do not accept times of day");
    }
    Ok(())
}

pub(super) async fn refine_plan(
    client: &Client,
    plan: &Plan,
    planner: Planner,
) -> PlanningResult<Plan> {
    ensure_request_limit(plan.requests.len(), planner)?;
    let profile = plan.profile;
    let maps = plan
        .requests
        .iter()
        .map(|request| request.selection.as_map().clone());
    let costed = split_by_provider_cost(&plan.dataset, profile, planner, client, maps).await?;
    finish_maps(plan.dataset.clone(), profile, planner, costed.into_iter())
}
