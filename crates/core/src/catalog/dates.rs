//! Calendar dates as filters: what a typed date means against `photos.capture_time`.
//!
//! `capture_time` is local-clock ISO text (`2026-01-05T09:30:00`) and is compared as text. A
//! bare date is therefore *less* than every moment of its own day, so a range that compared
//! with its end date would lose that whole day. A day is `>= day` and `< the day after`.

use super::{CatalogError, Result};
use rusqlite::ToSql;

/// A typed date as `YYYY-MM-DD`, or `None` when it is not a calendar date in that order.
/// One-digit months and days are padded (`2026-1-5` → `2026-01-05`): an unpadded date would
/// compare wrongly as text.
pub fn normalize_date(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw.trim().split('-').collect();
    let [y, m, d] = parts[..] else { return None };
    let digits =
        |s: &str, len: std::ops::RangeInclusive<usize>| len.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(y, 4..=4) || !digits(m, 1..=2) || !digits(d, 1..=2) {
        return None;
    }
    let date = chrono::NaiveDate::from_ymd_opt(y.parse().ok()?, m.parse().ok()?, d.parse().ok()?)?;
    Some(date.format("%Y-%m-%d").to_string())
}

/// The day after a `YYYY-MM-DD` date; `None` after the last day this text can hold (the year
/// 10000 has a digit more, and would sort before all the others).
fn day_after(date: &str) -> Option<String> {
    let date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    Some(date.succ_opt()?.format("%Y-%m-%d").to_string()).filter(|day| day.len() == 10)
}

/// A date, or a full local time, as it is compared; anything else is refused, because as text
/// it would still compare, and match photos at random.
pub(super) fn moment(raw: &str) -> Result<String> {
    let raw = raw.trim();
    normalize_date(raw)
        .or_else(|| chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S").ok().map(|_| raw.to_string()))
        .ok_or_else(|| CatalogError::Validation(format!("not a date: {raw}")))
}

/// `p.capture_time` is a time at all: a camera whose clock was never set writes zeros, which as
/// text come before everything.
pub(super) const CLOCK_WAS_SET: &str = "p.capture_time >= '0001'";

/// Restrict `p.capture_time` to `from`..=`to`, either of which may be open. An end given as a
/// date includes all of that day.
pub(super) fn capture_range(
    from: Option<&str>,
    to: Option<&str>,
    wheres: &mut Vec<String>,
    binds: &mut Vec<Box<dyn ToSql>>,
) -> Result<()> {
    if let Some(from) = from {
        wheres.push("p.capture_time >= ?".into());
        binds.push(Box::new(moment(from)?));
    } else if to.is_some() {
        wheres.push(CLOCK_WAS_SET.into());
    }
    if let Some(to) = to {
        let to = moment(to)?;
        let is_day = normalize_date(&to).is_some();
        if let Some(next) = day_after(&to).filter(|_| is_day) {
            wheres.push("p.capture_time < ?".into());
            binds.push(Box::new(next));
        } else if !is_day {
            wheres.push("p.capture_time <= ?".into());
            binds.push(Box::new(to));
        }
        // Else the last day there is: nothing is later.
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_date_is_normalized_or_refused() {
        assert_eq!(normalize_date(" 2026-1-5 ").as_deref(), Some("2026-01-05"));
        assert_eq!(normalize_date("2024-02-29").as_deref(), Some("2024-02-29"));
        for bad in [
            "2026-02-29", "2026-13-01", "2026-00-10", "2026-01-32", "26-01-05", "05/01/2026", "2026-01-05T10:00",
            "2026-01", "2026--5", "January 5", "+2026-01-05", "",
        ] {
            assert_eq!(normalize_date(bad), None, "{bad}");
        }
        assert!(moment("2026-01-05T10:00:00").is_ok(), "a rule may name a moment");
        assert!(moment("yesterday").is_err() && moment("2026-02-30").is_err());
    }

    #[test]
    fn the_day_after_crosses_months_and_years() {
        assert_eq!(day_after("2025-12-31").as_deref(), Some("2026-01-01"));
        assert_eq!(day_after("2024-02-28").as_deref(), Some("2024-02-29"));
        assert_eq!(day_after("9999-12-31"), None);
    }
}
