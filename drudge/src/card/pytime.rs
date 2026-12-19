//! `datetime.fromisoformat` for the timestamps the door hands back (`observed_at`): a date, an
//! optional time and an optional offset, in the extended (`2026-10-05T12:00:00.5+09:00`) or the
//! basic (`20261005T120000Z`) form.

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};

/// Seoul is UTC+9, with no daylight saving.
pub const KST_HOURS: i64 = 9;

/// What `fromisoformat` returns: a moment with an offset, or a clock reading without one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Moment {
    Aware(DateTime<Utc>),
    Naive(NaiveDateTime),
}

fn digits(s: &str, from: usize, n: usize) -> Option<u32> {
    let part = s.get(from..from + n)?;
    part.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| part.parse().ok())
        .flatten()
}

/// `s` is at `at` followed by a `HH[:MM[:SS[.f]]]` / `HH[MM[SS[.f]]]` clock; returns the time and
/// where it ended.
fn clock(s: &str, at: usize) -> Option<(NaiveTime, usize)> {
    let hour = digits(s, at, 2)?;
    let mut end = at + 2;
    let extended = s.as_bytes().get(end) == Some(&b':');
    let mut minute = 0;
    let mut second = 0;
    let mut micros = 0;
    let part = |end: &mut usize| -> Option<Option<u32>> {
        let at = if extended {
            if s.as_bytes().get(*end) != Some(&b':') {
                return Some(None);
            }
            *end + 1
        } else {
            *end
        };
        match digits(s, at, 2) {
            Some(v) => {
                *end = at + 2;
                Some(Some(v))
            }
            None if extended => None,
            None => Some(None),
        }
    };
    if let Some(m) = part(&mut end)? {
        minute = m;
        if let Some(sec) = part(&mut end)? {
            second = sec;
            if matches!(s.as_bytes().get(end), Some(b'.' | b',')) {
                let frac: String = s[end + 1..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                if frac.is_empty() {
                    return None;
                }
                end += 1 + frac.len();
                let six: String = frac.chars().chain("000000".chars()).take(6).collect();
                micros = six.parse().ok()?;
            }
        }
    }
    Some((
        NaiveTime::from_hms_micro_opt(hour, minute, second, micros)?,
        end,
    ))
}

/// The offset in seconds at `at` (`Z`, `+HH`, `+HH:MM`, `+HHMM`, with optional seconds).
fn offset(s: &str, at: usize) -> Option<i64> {
    let rest = s.get(at..)?;
    if rest == "Z" {
        return Some(0);
    }
    let sign = match rest.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let body = &rest[1..];
    let compact: String = body.chars().filter(|c| *c != ':').collect();
    if !compact.bytes().take(6).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (hh, mm, ss) = match compact.len() {
        2 => (digits(&compact, 0, 2)?, 0, 0),
        4 => (digits(&compact, 0, 2)?, digits(&compact, 2, 2)?, 0),
        6 => (
            digits(&compact, 0, 2)?,
            digits(&compact, 2, 2)?,
            digits(&compact, 4, 2)?,
        ),
        _ => return None,
    };
    if hh > 23 || mm > 59 || ss > 59 {
        return None;
    }
    Some(sign * i64::from(hh * 3600 + mm * 60 + ss))
}

/// `datetime.fromisoformat(s)`; `Err` is the `ValueError` text.
pub fn from_iso(s: &str) -> Result<Moment, String> {
    let bad = || {
        format!(
            "Invalid isoformat string: {}",
            crate::verdict_window::py_repr(s)
        )
    };
    let (date, after_date) = if s.as_bytes().get(4) == Some(&b'-') {
        let y = digits(s, 0, 4).ok_or_else(bad)?;
        let m = digits(s, 5, 2).ok_or_else(bad)?;
        if s.as_bytes().get(7) != Some(&b'-') {
            return Err(bad());
        }
        let d = digits(s, 8, 2).ok_or_else(bad)?;
        (
            NaiveDate::from_ymd_opt(i32::try_from(y).map_err(|_| bad())?, m, d),
            10,
        )
    } else {
        let y = digits(s, 0, 4).ok_or_else(bad)?;
        let m = digits(s, 4, 2).ok_or_else(bad)?;
        let d = digits(s, 6, 2).ok_or_else(bad)?;
        (
            NaiveDate::from_ymd_opt(i32::try_from(y).map_err(|_| bad())?, m, d),
            8,
        )
    };
    let date = date.ok_or_else(bad)?;
    if s.len() == after_date {
        return Ok(Moment::Naive(date.and_time(NaiveTime::MIN)));
    }
    // one character of any kind separates the date from the time
    let sep_len = s[after_date..].chars().next().map_or(0, char::len_utf8);
    let time_at = after_date + sep_len;
    let (time, end) = clock(s, time_at).ok_or_else(bad)?;
    if end == s.len() {
        return Ok(Moment::Naive(date.and_time(time)));
    }
    let seconds = offset(s, end).ok_or_else(bad)?;
    let local: NaiveDateTime = date.and_time(time);
    let utc = local.and_utc() - chrono::Duration::seconds(seconds);
    Ok(Moment::Aware(utc))
}

/// `datetime.fromisoformat(at.replace("Z", "+00:00")).astimezone(KST).date()`. A reading without
/// an offset is the machine's own time, as `astimezone` takes it. `Err` is the `ValueError` text.
pub fn kst_date(at: &str) -> Result<NaiveDate, String> {
    let utc = utc_of(from_iso(&at.replace('Z', "+00:00"))?)?;
    Ok((utc + chrono::Duration::hours(KST_HOURS)).date_naive())
}

/// `datetime.fromisoformat(at).astimezone(KST).strftime("%Y-%m-%d %H:%M")`: the minute a stored
/// instant falls in on a Seoul clock. A reading without an offset is the machine's own time.
pub fn kst_minute(at: &str) -> Result<String, String> {
    let utc = utc_of(from_iso(at)?)?;
    Ok((utc + chrono::Duration::hours(KST_HOURS))
        .format("%Y-%m-%d %H:%M")
        .to_string())
}

/// The instant a moment names; one without an offset is read in the machine's own zone, as
/// `astimezone` does.
fn utc_of(moment: Moment) -> Result<DateTime<Utc>, String> {
    match moment {
        Moment::Aware(t) => Ok(t),
        Moment::Naive(n) => Ok(n
            .and_local_timezone(chrono::Local)
            .earliest()
            .ok_or_else(|| format!("no local time for {n}"))?
            .with_timezone(&Utc)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aware(s: &str) -> Option<String> {
        match from_iso(s) {
            Ok(Moment::Aware(t)) => Some(t.to_rfc3339()),
            _ => None,
        }
    }

    #[test]
    fn the_forms_the_door_writes_are_read() {
        assert_eq!(
            aware("2026-10-05T12:00:00Z").as_deref(),
            Some("2026-10-05T12:00:00+00:00")
        );
        assert_eq!(
            aware("2026-10-05T12:00:00.123456+09:00").as_deref(),
            Some("2026-10-05T03:00:00.123456+00:00")
        );
        assert_eq!(
            aware("2026-10-05 12:00:00.5-0130").as_deref(),
            Some("2026-10-05T13:30:00.500+00:00")
        );
        assert_eq!(
            aware("20261005T120000Z").as_deref(),
            Some("2026-10-05T12:00:00+00:00")
        );
        let clock = |h, m| {
            NaiveDate::from_ymd_opt(2026, 10, 5)
                .and_then(|d| d.and_hms_opt(h, m, 0))
                .map(Moment::Naive)
        };
        assert_eq!(from_iso("2026-10-05T12:00:00").ok(), clock(12, 0));
        assert_eq!(from_iso("2026-10-05").ok(), clock(0, 0));
    }

    #[test]
    fn what_is_not_a_timestamp_is_the_value_error_text() {
        assert_eq!(
            from_iso("yesterday"),
            Err("Invalid isoformat string: 'yesterday'".to_owned())
        );
        assert_eq!(
            from_iso("2026-13-40T00:00:00Z"),
            Err("Invalid isoformat string: '2026-13-40T00:00:00Z'".to_owned())
        );
    }
}
