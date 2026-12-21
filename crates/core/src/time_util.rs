use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;

/// Fixed-width UTC format: `2026-12-14T10:00:00.123Z`.
///
/// Fixed width matters: timestamps are compared lexically in SQLite (queue
/// ordering), and RFC 3339 formatters drop trailing fractional zeros, which
/// would make `…:00.5Z` sort after `…:00.51Z`.
const FORMAT: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");

/// Current UTC time, fixed-width millisecond precision.
pub fn now_rfc3339() -> String {
    format_rfc3339(OffsetDateTime::now_utc())
}

pub fn format_rfc3339(t: OffsetDateTime) -> String {
    t.to_offset(time::UtcOffset::UTC)
        .format(&FORMAT)
        .unwrap_or_else(|_| "1970-01-01T00:00:00.000Z".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::format_description::well_known::Rfc3339;

    #[test]
    fn is_utc_fixed_width_and_parses() {
        let s = now_rfc3339();
        assert!(s.ends_with('Z'), "{s}");
        assert_eq!(s.len(), "2026-12-14T10:00:00.000Z".len());
        assert!(OffsetDateTime::parse(&s, &Rfc3339).is_ok());
    }

    #[test]
    fn lexical_order_matches_chronological_order() {
        let base = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let ms = |n: i64| format_rfc3339(base + time::Duration::milliseconds(n));
        assert_eq!(ms(500), ms(500).to_string());
        assert!(ms(500) < ms(510), "{} {}", ms(500), ms(510));
        assert!(ms(250) < ms(437));
        assert!(ms(0) < ms(1));
        assert!(ms(999) < ms(1000));
        let mut v: Vec<String> = (0..2000).step_by(7).map(ms).collect();
        let sorted = {
            let mut s = v.clone();
            s.sort();
            s
        };
        v.dedup();
        assert_eq!(v, sorted);
    }
}
