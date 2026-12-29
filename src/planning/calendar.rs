use chrono::{Datelike, Months, NaiveDate};
use serde_json::{Value, json};

use super::{
    DatasetProfile, Planner, PlanningContext, PlanningError, RequestMap, Result, TimeRange,
};
use super::{ensure_absent, ensure_months_bounded, is_non_item_key};

#[derive(Default)]
pub(super) struct CalendarEstimateScratch {
    days: Vec<i64>,
    months: Vec<i64>,
    years: Vec<i64>,
}

struct CalendarAxes {
    years: Vec<String>,
    months: Vec<String>,
    days: Option<Vec<String>>,
}

impl CalendarAxes {
    fn is_full_year(&self) -> bool {
        self.months.len() == 12 && self.days.as_ref().is_none_or(|days| days.len() == 31)
    }
}

pub(super) fn build_maps(
    base: &RequestMap,
    time: &TimeRange,
    profile: DatasetProfile,
    planner: Planner,
) -> Result<Vec<RequestMap>> {
    let monthly = profile == DatasetProfile::Era5Monthly;
    ensure_absent(base, &["year", "month", "day"])?;
    if !monthly || !time.times().is_empty() {
        ensure_absent(base, &["time"])?;
    }
    let max_requests = planner.max_requests.get();
    if profile == DatasetProfile::Era5LandHourly {
        ensure_months_bounded(time.start(), time.end(), max_requests)?;
    }
    let mut times = (profile != DatasetProfile::Era5Daily && !time.times().is_empty())
        .then(|| json!(time.provider_times().collect::<Vec<_>>()));
    let axes = if monthly {
        monthly_rectangles(time.start(), time.end())
    } else {
        calendar_rectangles(time.start(), time.end(), profile)?
    };
    let mut maps = Vec::new();
    let group_count = axes.len();
    for (index, axes) in axes.into_iter().enumerate() {
        let mut request = base.clone();
        request.insert("year".into(), json!(axes.years));
        request.insert("month".into(), json!(axes.months));
        if let Some(days) = axes.days {
            request.insert("day".into(), json!(days));
        }
        if let Some(times) = &mut times {
            let value = if index + 1 == group_count {
                times.take()
            } else {
                times.clone()
            };
            request.insert("time".into(), value);
        }
        extend_bounded(
            &mut maps,
            split_calendar_map(request, profile, planner.max_items.get(), max_requests)?,
            max_requests,
        )?;
    }
    Ok(maps)
}

fn monthly_rectangles(start: NaiveDate, end: NaiveDate) -> Vec<CalendarAxes> {
    let rectangles = (start.year()..=end.year())
        .map(|year| {
            let first = if year == start.year() {
                start.month()
            } else {
                1
            };
            let last = if year == end.year() { end.month() } else { 12 };
            CalendarAxes {
                years: vec![format!("{year:04}")],
                months: (first..=last).map(|month| format!("{month:02}")).collect(),
                days: None,
            }
        })
        .collect();
    merge_full_years(rectangles)
}

fn calendar_rectangles(
    start: NaiveDate,
    end: NaiveDate,
    profile: DatasetProfile,
) -> Result<Vec<CalendarAxes>> {
    let by_month = profile == DatasetProfile::Era5LandHourly;
    let mut rectangles: Vec<CalendarAxes> = Vec::new();
    let mut cursor = start;
    loop {
        let first_of_month = cursor.with_day(1).expect("day one is always valid");
        let next_month = first_of_month.checked_add_months(Months::new(1));
        let last_of_month = if by_month {
            next_month.and_then(|month| month.pred_opt()).unwrap_or(end)
        } else {
            next_month
                .or_invalid("month range overflows")?
                .pred_opt()
                .expect("a month is never empty")
        };
        let segment_end = end.min(last_of_month);
        let full_month = !by_month && cursor == first_of_month && segment_end == last_of_month;
        let year = format!("{:04}", cursor.year());
        let month = format!("{:02}", cursor.month());
        if full_month
            && let Some(previous) = rectangles.last_mut()
            && previous.years.as_slice() == [year.as_str()]
            && previous.days.as_ref().is_some_and(|days| days.len() == 31)
        {
            previous.months.push(month);
        } else {
            let days = if full_month {
                1..=31
            } else {
                cursor.day()..=segment_end.day()
            };
            rectangles.push(CalendarAxes {
                years: vec![year],
                months: vec![month],
                days: Some(days.map(|day| format!("{day:02}")).collect()),
            });
        }
        if segment_end == end {
            break;
        }
        cursor = segment_end.succ_opt().or_invalid("date range overflows")?;
    }
    if profile == DatasetProfile::Era5Hourly {
        Ok(merge_full_years(rectangles))
    } else {
        Ok(rectangles)
    }
}

fn merge_full_years(rectangles: Vec<CalendarAxes>) -> Vec<CalendarAxes> {
    let mut merged: Vec<CalendarAxes> = Vec::with_capacity(rectangles.len());
    for rectangle in rectangles {
        if rectangle.is_full_year()
            && let Some(previous) = merged.last_mut()
            && previous.is_full_year()
        {
            previous.years.extend(rectangle.years);
        } else {
            merged.push(rectangle);
        }
    }
    merged
}

fn parse_numeric_axis(value: Option<&Value>, target: &mut Vec<i64>) -> bool {
    target.clear();
    let Some(values) = value.and_then(Value::as_array) else {
        return false;
    };
    for value in values {
        let parsed = match value {
            Value::Number(number) => number.as_i64(),
            Value::String(value) => value.parse().ok(),
            _ => None,
        };
        let Some(parsed) = parsed else {
            target.clear();
            return false;
        };
        target.push(parsed);
    }
    true
}

fn extend_bounded<T>(
    target: &mut Vec<T>,
    mut additional: Vec<T>,
    max_requests: usize,
) -> Result<()> {
    if additional.len() > max_requests.saturating_sub(target.len()) {
        invalid!("plan exceeds the configured limit of {max_requests} requests");
    }
    target.append(&mut additional);
    Ok(())
}

pub(super) fn split_calendar_map(
    request: RequestMap,
    profile: DatasetProfile,
    max_items: usize,
    max_requests: usize,
) -> Result<Vec<RequestMap>> {
    let mut scratch = CalendarEstimateScratch::default();
    let Some(estimated) = estimate_calendar_items(profile, &request, &mut scratch)? else {
        return Ok(vec![request]);
    };
    split_estimated_calendar_map(
        request,
        profile,
        max_items,
        max_requests,
        estimated,
        &mut scratch,
    )
}

fn split_estimated_calendar_map(
    request: RequestMap,
    profile: DatasetProfile,
    max_items: usize,
    max_requests: usize,
    estimated: usize,
    scratch: &mut CalendarEstimateScratch,
) -> Result<Vec<RequestMap>> {
    if estimated <= max_items {
        return Ok(vec![request]);
    }
    let Some(key) = largest_splittable_axis(profile, &request) else {
        invalid!(
            "request is estimated at {estimated} items but cannot be split below the configured limit of {max_items}"
        );
    };
    let mut base = request;
    let values = base.remove(key).expect("selected axis exists");
    let Value::Array(values) = values else {
        unreachable!("selected axis is an array")
    };
    // Calendar axes include nonexistent dates, so their contribution is not uniform.
    let other_items = estimated.div_ceil(values.len());
    let chunk_size = if other_items <= max_items {
        (max_items / other_items).max(1)
    } else {
        values.len().div_ceil(2)
    };
    let chunks = values.len().div_ceil(chunk_size);
    let mut result = Vec::with_capacity(chunks.min(max_requests));
    let mut values = values.into_iter();
    for index in 0..chunks {
        let chunk = values.by_ref().take(chunk_size).collect::<Vec<_>>();
        let mut part = if index + 1 == chunks {
            std::mem::take(&mut base)
        } else {
            base.clone()
        };
        part.insert(key.into(), Value::Array(chunk));
        let additional = match estimate_calendar_items(profile, &part, scratch)? {
            Some(0) => Vec::new(),
            Some(estimated) => split_estimated_calendar_map(
                part,
                profile,
                max_items,
                max_requests,
                estimated,
                scratch,
            )?,
            None => vec![part],
        };
        extend_bounded(&mut result, additional, max_requests)?;
    }
    Ok(result)
}

fn is_simple_axis_value(value: &Value) -> bool {
    matches!(value, Value::Bool(_) | Value::Number(_))
        || matches!(value, Value::String(text) if !has_expression_separator(text))
}

fn has_expression_separator(value: &str) -> bool {
    value.bytes().any(|byte| matches!(byte, b'/' | b','))
}

pub(super) fn estimate_calendar_items(
    profile: DatasetProfile,
    request: &RequestMap,
    scratch: &mut CalendarEstimateScratch,
) -> Result<Option<usize>> {
    if profile == DatasetProfile::Other {
        return Ok(None);
    }
    let temporal = calendar_temporal_cardinality(profile, request, scratch)?;
    let mut total = temporal.unwrap_or(1);
    for (key, value) in request {
        if profile.calendar_axis(key).is_some() {
            if temporal.is_some() && matches!(key.as_str(), "year" | "month" | "day") {
                continue;
            }
            match value {
                Value::Array(values) if values.iter().all(is_simple_axis_value) => {
                    total = total
                        .checked_mul(values.len())
                        .or_invalid("calendar item count overflows usize")?;
                }
                Value::String(value) if has_expression_separator(value) => return Ok(None),
                Value::Array(_) | Value::Object(_) => return Ok(None),
                _ => {}
            }
        } else if matches!(value, Value::Array(values) if values.len() > 1) && !is_non_item_key(key)
        {
            return Ok(None);
        }
    }
    Ok(Some(total))
}

fn calendar_temporal_cardinality(
    profile: DatasetProfile,
    request: &RequestMap,
    scratch: &mut CalendarEstimateScratch,
) -> Result<Option<usize>> {
    if !parse_numeric_axis(request.get("year"), &mut scratch.years) {
        return Ok(None);
    }
    if !parse_numeric_axis(request.get("month"), &mut scratch.months) {
        return Ok(None);
    }
    if profile == DatasetProfile::Era5Monthly {
        return scratch
            .years
            .len()
            .checked_mul(scratch.months.len())
            .map(Some)
            .or_invalid("calendar item count overflows usize");
    }
    if !parse_numeric_axis(request.get("day"), &mut scratch.days) {
        return Ok(None);
    }
    let years = &scratch.years;
    let months = &scratch.months;
    let days = &scratch.days;
    if years.iter().any(|&year| i32::try_from(year).is_err())
        || months.iter().any(|&month| u32::try_from(month).is_err())
        || days.iter().any(|&day| u32::try_from(day).is_err())
    {
        return Ok(None);
    }
    // Preserve duplicate days while counting each month length only once.
    let mut day_counts = [0_usize; 4];
    for &day in days {
        match day {
            1..=28 => day_counts[0] += 1,
            29 => day_counts[1] += 1,
            30 => day_counts[2] += 1,
            31 => day_counts[3] += 1,
            _ => {}
        }
    }
    let mut cumulative = 0;
    let day_counts = day_counts.map(|count| {
        cumulative += count;
        cumulative
    });
    let mut count = 0_usize;
    for &year in years {
        let year = i32::try_from(year).expect("calendar year was validated");
        for &month in months {
            let month = u32::try_from(month).expect("calendar month was validated");
            let Some(last_day) = calendar_days_in_month(year, month) else {
                continue;
            };
            let valid_days = day_counts[(last_day - 28) as usize];
            count = count
                .checked_add(valid_days)
                .or_invalid("calendar item count overflows usize")?;
        }
    }
    Ok(Some(count))
}

fn calendar_days_in_month(year: i32, month: u32) -> Option<u32> {
    NaiveDate::from_ymd_opt(year, month, 1)?;
    Some(match month {
        4 | 6 | 9 | 11 => 30,
        2 if NaiveDate::from_ymd_opt(year, 2, 29).is_some() => 29,
        2 => 28,
        _ => 31,
    })
}

fn largest_splittable_axis(profile: DatasetProfile, request: &RequestMap) -> Option<&'static str> {
    request
        .iter()
        .filter_map(|(key, value)| match value {
            Value::Array(values) if values.len() > 1 => {
                profile.calendar_axis(key).map(|axis| (axis, values.len()))
            }
            _ => None,
        })
        .max_by_key(|(_, len)| *len)
        .map(|(axis, _)| axis)
}
