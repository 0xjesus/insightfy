//! Time helpers. Formatting a timestamp happens once per event, so it is done
//! by hand instead of through a general-purpose formatter.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Days since 1970-01-01 to (year, month, day). Howard Hinnant's algorithm.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `year * 12 + month` of a timestamp: the bucket the visitor hash rotates on.
pub fn month_index(ms: i64) -> i64 {
    let (y, m, _) = civil(ms.div_euclid(86_400_000));
    y * 12 + i64::from(m)
}

/// `YYYY-MM-DD hh:mm:ss.mmm` in UTC, the text form ClickHouse reads into a
/// DateTime64(3) without any input-format setting.
pub fn fmt_ts(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, mo, d) = civil(days);
    let (h, mi, s, milli) = (rem / 3_600_000, rem / 60_000 % 60, rem / 1_000 % 60, rem % 1_000);
    let mut out = String::with_capacity(23);
    push_num(&mut out, y as u64, 4);
    out.push('-');
    push_num(&mut out, u64::from(mo), 2);
    out.push('-');
    push_num(&mut out, u64::from(d), 2);
    out.push(' ');
    push_num(&mut out, h as u64, 2);
    out.push(':');
    push_num(&mut out, mi as u64, 2);
    out.push(':');
    push_num(&mut out, s as u64, 2);
    out.push('.');
    push_num(&mut out, milli as u64, 3);
    out
}

fn push_num(out: &mut String, n: u64, width: u32) {
    let mut div = 10u64.pow(width - 1);
    let mut n = n % (div * 10);
    while div > 0 {
        out.push((b'0' + (n / div) as u8) as char);
        n %= div;
        div /= 10;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn formats_like_a_reference_implementation() {
        // Leap day, year boundary, the epoch, and a far date.
        for ms in [0, 1_709_164_799_999, 1_709_164_800_000, 1_735_689_599_999, 1_796_095_778_530, 4_102_444_799_000] {
            let expected = Utc.timestamp_millis_opt(ms).unwrap().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
            assert_eq!(fmt_ts(ms), expected, "{ms}");
        }
    }

    #[test]
    fn month_index_changes_exactly_at_month_boundaries() {
        let end_of_feb = 1_709_251_199_999; // 2024-02-29 23:59:59.999
        assert_eq!(month_index(end_of_feb), 2024 * 12 + 2);
        assert_eq!(month_index(end_of_feb + 1), 2024 * 12 + 3);
    }
}
