//! Instants as Docker writes them: RFC 3339, UTC, nanoseconds.

use jiff::{SignedDuration, Timestamp, civil::Date};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Time(Timestamp);

impl Time {
    pub fn now() -> Self {
        Self(Timestamp::now())
    }
    pub fn from_unix(seconds: i64, nanos: u32) -> Option<Self> {
        // jiff wants both parts with the same sign.
        Timestamp::from_nanosecond(seconds as i128 * 1_000_000_000 + nanos as i128).ok().map(Self)
    }
    pub fn from_nanos(n: i64) -> Self {
        Self(Timestamp::from_nanosecond(n as i128).unwrap_or_default())
    }
    /// RFC 3339, with any offset.
    pub fn parse(s: &str) -> Option<Self> {
        s.parse().ok().map(Self)
    }
    /// `2026-01-31`, at midnight UTC.
    pub fn parse_date(s: &str) -> Option<Self> {
        Self::parse(&format!("{}T00:00:00Z", Date::strptime("%Y-%m-%d", s).ok()?))
    }
    pub fn unix(self) -> i64 {
        self.0.as_nanosecond().div_euclid(1_000_000_000) as i64
    }
    pub fn nanos(self) -> i64 {
        i64::try_from(self.0.as_nanosecond()).unwrap_or(i64::MAX)
    }
    pub fn seconds_ago(self) -> i64 {
        Timestamp::now().duration_since(self.0).as_secs()
    }
    pub fn before(self, nanos: i64) -> Self {
        Self(self.0.checked_sub(SignedDuration::from_nanos(nanos)).unwrap_or(Timestamp::MIN))
    }
    /// With milliseconds, for people.
    pub fn short(self) -> String {
        format!("{:.3}", self.0)
    }
}
impl std::fmt::Display for Time {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:.9}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::Time;
    #[test]
    fn formats() {
        let t = Time::from_unix(1_700_000_000, 5).unwrap();
        assert_eq!(t.to_string(), "2023-11-14T22:13:20.000000005Z");
        assert_eq!(t.short(), "2023-11-14T22:13:20.000Z");
        assert_eq!(Time::parse("2023-11-14T23:13:20.000000005+01:00"), Some(t));
        assert_eq!(Time::parse(&t.to_string()), Some(t));
        assert_eq!((t.unix(), t.nanos()), (1_700_000_000, 1_700_000_000_000_000_005));
        assert_eq!(Time::parse_date("2023-11-14").unwrap().unix(), 1_699_920_000);
        assert_eq!(Time::parse("0001-01-01T00:00:00Z").unwrap().unix(), -62_135_596_800);
        assert_eq!(t.before(5).to_string(), "2023-11-14T22:13:20.000000000Z");
        assert!(Time::parse("yesterday").is_none() && Time::now().seconds_ago() == 0);
    }
}
