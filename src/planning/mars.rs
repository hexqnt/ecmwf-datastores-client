use chrono::{Datelike, Months, NaiveDate};
use serde_json::Value;

use super::{
    DatasetProfile, PlanningContext, PlanningError, RequestMap, Result, TimeRange, balanced_ranges,
    ensure_months_bounded, is_non_item_key,
};

fn format_mars_range(start: NaiveDate, end: NaiveDate) -> String {
    if start == end {
        start.to_string()
    } else {
        format!("{start}/to/{end}")
    }
}

fn parse_mars_date(value: &str) -> Result<NaiveDate> {
    value
        .parse::<NaiveDate>()
        .or_else(|_| NaiveDate::parse_from_str(value, "%Y%m%d"))
        .map_err(|_| {
            PlanningError::InvalidRequest(format!(
                "unsupported MARS date `{value}`; use YYYY-MM-DD or YYYYMMDD"
            ))
        })
}

pub(super) fn split_mars_date(
    expression: &str,
    suggested_parts: usize,
) -> Result<Option<Vec<Value>>> {
    let mut parts = expression.split('/');
    let (Some(start), Some("to"), Some(end), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Ok(None);
    };
    let start = parse_mars_date(start)?;
    let end = parse_mars_date(end)?;
    let day_count = (end - start).num_days() + 1;
    if day_count < 2 {
        return Ok(None);
    }
    let values = balanced_ranges(usize::try_from(day_count)?, suggested_parts)
        .map(|range| {
            let part_start = start
                .checked_add_days(chrono::Days::new(u64::try_from(range.start)?))
                .or_invalid("MARS date range overflows")?;
            let part_end = start
                .checked_add_days(chrono::Days::new(u64::try_from(range.end - 1)?))
                .or_invalid("MARS date range overflows")?;
            Ok(Value::String(format_mars_range(part_start, part_end)))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(values))
}

pub(super) fn split_mars_requests(
    base: &RequestMap,
    time: &TimeRange,
    max_items: usize,
    max_requests: usize,
) -> Result<Vec<RequestMap>> {
    if has_unknown_mars_array(base) {
        invalid!("cannot split a MARS request with an unknown multi-value array");
    }
    let times = if time.times().is_empty() {
        base.get("time").map_or(Ok(1), value_cardinality)?
    } else {
        time.times().len()
    };
    let factor = mars_factor(base)?
        .checked_mul(times)
        .or_invalid("MARS item count overflows usize")?;
    if factor > max_items {
        invalid!(
            "one day is estimated at {factor} MARS items, above the configured limit of {max_items}; reduce parameters or levels"
        );
    }
    let dates_per_request = max_items / factor;
    ensure_months_bounded(time.start(), time.end(), max_requests)?;
    let mut requests = Vec::new();
    let provider_time = (!time.times().is_empty())
        .then(|| Value::String(time.provider_times().collect::<Vec<_>>().join("/")));
    let mut start = time.start();
    loop {
        let month_end = start
            .with_day(1)
            .expect("day one is always valid")
            .checked_add_months(Months::new(1))
            .and_then(|next_month| next_month.pred_opt())
            .map_or_else(|| time.end(), |last_day| last_day.min(time.end()));
        loop {
            if requests.len() == max_requests {
                invalid!("plan exceeds the configured limit of {max_requests} requests");
            }
            let remaining = usize::try_from((month_end - start).num_days())? + 1;
            let chunk_days = remaining.min(dates_per_request);
            let end = start
                .checked_add_days(chrono::Days::new(u64::try_from(chunk_days - 1)?))
                .or_invalid("date range overflows")?;
            let mut request = base.clone();
            request.insert("date".into(), Value::String(format_mars_range(start, end)));
            if let Some(value) = &provider_time {
                request.insert("time".into(), value.clone());
            }
            requests.push(request);
            if end == time.end() {
                return Ok(requests);
            }
            start = end.succ_opt().or_invalid("date range overflows")?;
            if end == month_end {
                break;
            }
        }
    }
}

fn value_cardinality(value: &Value) -> Result<usize> {
    match value {
        Value::Array(values) if values.is_empty() => {
            invalid!("MARS axes must contain at least one value");
        }
        Value::Array(values) => Ok(values.len()),
        Value::String(value) => mars_expression_cardinality(value),
        _ => Ok(1),
    }
}

fn mars_factor(request: &RequestMap) -> Result<usize> {
    const AXES: &[&str] = &["param", "levelist", "type", "stream", "number", "step"];
    AXES.iter()
        .filter_map(|key| request.get(*key))
        .map(value_cardinality)
        .try_fold(1_usize, |total, count| {
            total
                .checked_mul(count?)
                .or_invalid("MARS item count overflows usize")
        })
}

fn mars_ordinal(value: &str) -> Option<usize> {
    if let Some((hour, minute)) = value.split_once(':') {
        return hour
            .parse::<usize>()
            .ok()?
            .checked_mul(60)?
            .checked_add(minute.parse::<usize>().ok()?);
    }
    value.parse().ok()
}

fn mars_date_cardinality(value: &Value) -> Result<usize> {
    let expression = value.as_str().or_invalid("MARS date must be a string")?;
    let parts = expression.split('/');
    let count = parts.clone().count();
    let mut range = parts.clone();
    let first = range.next().expect("split always yields at least one item");
    if matches!(count, 3 | 5) && range.next() == Some("to") {
        let start = parse_mars_date(first)?;
        let end = parse_mars_date(range.next().expect("range has at least three items"))?;
        let step = if count == 5 && range.next() == Some("by") {
            range
                .next()
                .expect("range has five items")
                .parse::<i64>()
                .or_invalid("invalid MARS date step")?
        } else if count == 3 {
            1
        } else {
            invalid!("unsupported MARS date expression `{expression}`");
        };
        if step <= 0 || end < start {
            invalid!("invalid MARS date range `{expression}`");
        }
        return Ok(usize::try_from((end - start).num_days() / step + 1)?);
    }
    if parts.clone().any(|part| part == "to" || part == "by") {
        invalid!("unsupported MARS date expression `{expression}`");
    }
    for part in parts {
        parse_mars_date(part)?;
    }
    Ok(count)
}

fn mars_expression_cardinality(value: &str) -> Result<usize> {
    let parts = value.split('/');
    let Some(to_index) = parts.clone().position(|part| part == "to") else {
        if parts.clone().any(|part| part.is_empty() || part == "by") {
            invalid!("unsupported MARS expression `{value}`");
        }
        return Ok(parts.count());
    };
    let mut range = parts;
    let (first, _, last, by, step, extra) = (
        range.next(),
        range.next(),
        range.next(),
        range.next(),
        range.next(),
        range.next(),
    );
    let (Some(first), Some(last), None) = (first, last, extra) else {
        invalid!("unsupported MARS expression `{value}`");
    };
    if to_index != 1 || !matches!((by, step), (None, None) | (Some("by"), Some(_))) {
        invalid!("unsupported MARS expression `{value}`");
    }
    let start = mars_ordinal(first).or_invalid("invalid MARS range start")?;
    let end = mars_ordinal(last).or_invalid("invalid MARS range end")?;
    let step = if let Some(value) = step {
        let step = mars_ordinal(value).or_invalid("invalid MARS range step")?;
        if first.contains(':') && last.contains(':') && !value.contains(':') {
            step.checked_mul(60)
                .or_invalid("MARS range step overflows")?
        } else {
            step
        }
    } else {
        1
    };
    if end < start || step == 0 {
        invalid!("invalid MARS range `{value}`");
    }
    ((end - start) / step)
        .checked_add(1)
        .or_invalid("MARS item count overflows usize")
}

pub(super) fn estimate_mars_items(request: &RequestMap) -> Result<Option<usize>> {
    if has_unknown_mars_array(request) {
        return Ok(None);
    }
    let dates = request.get("date").map_or(Ok(1), mars_date_cardinality)?;
    let times = request.get("time").map_or(Ok(1), value_cardinality)?;
    let factor = mars_factor(request)?;
    Ok(Some(
        factor
            .checked_mul(dates)
            .and_then(|count| count.checked_mul(times))
            .or_invalid("MARS item count overflows usize")?,
    ))
}

fn has_unknown_mars_array(request: &RequestMap) -> bool {
    request.iter().any(|(key, value)| {
        matches!(value, Value::Array(values) if values.len() > 1)
            && DatasetProfile::Era5Complete.known_axis(key).is_none()
            && !is_non_item_key(key)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expression_cardinality_preserves_lists_and_hour_steps() {
        for (expression, count) in [
            ("129/130/131", 3),
            ("0/to/6/by/3", 3),
            ("00:00/to/06:00/by/3", 3),
            ("00:00/to/06:00/by/00:30", 13),
        ] {
            assert_eq!(mars_expression_cardinality(expression).unwrap(), count);
        }
        for expression in ["", "1//2", "1/to/5/by", "1/to/5/by/0", "1/to/5/by/2/extra"] {
            assert!(
                mars_expression_cardinality(expression).is_err(),
                "{expression}"
            );
        }
    }

    #[test]
    fn date_cardinality_preserves_leap_days_and_date_steps() {
        for (expression, count) in [
            ("20240228/to/20240302", 4),
            ("2024-02-28/to/2024-03-02/by/2", 2),
            ("20240228/20240229/20240301", 3),
        ] {
            assert_eq!(
                mars_date_cardinality(&Value::String(expression.into())).unwrap(),
                count
            );
        }
        for expression in [
            "",
            "20240228/to/20240302/by",
            "20240228/to/20240302/by/0",
            "20240230",
        ] {
            assert!(
                mars_date_cardinality(&Value::String(expression.into())).is_err(),
                "{expression}"
            );
        }
    }
}
