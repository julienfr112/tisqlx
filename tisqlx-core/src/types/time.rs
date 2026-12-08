//! `time` types. The wire format lives in [`super::temporal`].

use time::{Date, Duration, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcDateTime, UtcOffset};

use super::temporal::{DateTimeParts, TimeParts, decode_instant, instant_param, is_date_or_datetime, is_datetime};
use crate::decode::Decode;
use crate::encode::{Encode, IsNull};
use crate::error::BoxDynError;
use crate::row::ValueRef;
use crate::type_info::{ColumnType, TypeInfo};
use crate::types::Type;

fn date_parts(d: Date) -> Result<DateTimeParts, BoxDynError> {
    DateTimeParts::date(d.year(), d.month() as u8, d.day())
}

fn datetime_parts(date: Date, time: Time) -> Result<DateTimeParts, BoxDynError> {
    Ok(date_parts(date)?.with_time(time.hour(), time.minute(), time.second(), time.microsecond()))
}

fn date(p: &DateTimeParts) -> Result<Date, BoxDynError> {
    let invalid = || format!("invalid date {:04}-{:02}-{:02}", p.year, p.month, p.day);
    let month = Month::try_from(p.month).map_err(|_| invalid())?;
    Date::from_calendar_date(p.year as i32, month, p.day).map_err(|_| invalid().into())
}

fn primitive(p: &DateTimeParts) -> Result<PrimitiveDateTime, BoxDynError> {
    let time = Time::from_hms_micro(p.hour, p.minute, p.second, p.micros).map_err(|_| "invalid time of day")?;
    Ok(PrimitiveDateTime::new(date(p)?, time))
}

fn duration(value: &ValueRef<'_>) -> Result<Duration, BoxDynError> {
    let micros = TimeParts::decode(value)?.as_micros();
    Ok(Duration::microseconds(i64::try_from(micros)?))
}

// ---- Date

impl Type for Date {
    fn type_info() -> TypeInfo {
        TypeInfo::new(ColumnType::Date)
    }

    fn compatible(ty: &TypeInfo) -> bool {
        is_date_or_datetime(ty)
    }
}

impl Encode for Date {
    fn encode(&self, buf: &mut Vec<u8>) -> Result<IsNull, BoxDynError> {
        date_parts(*self)?.encode_date(buf);
        Ok(IsNull::No)
    }
}

impl<'r> Decode<'r> for Date {
    fn decode(value: ValueRef<'r>) -> Result<Self, BoxDynError> {
        date(&DateTimeParts::decode_date(&value)?)
    }
}

// ---- PrimitiveDateTime: the wall time in the session zone

impl Type for PrimitiveDateTime {
    fn type_info() -> TypeInfo {
        TypeInfo::new(ColumnType::Datetime)
    }

    fn compatible(ty: &TypeInfo) -> bool {
        is_date_or_datetime(ty)
    }
}

impl Encode for PrimitiveDateTime {
    fn encode(&self, buf: &mut Vec<u8>) -> Result<IsNull, BoxDynError> {
        datetime_parts(self.date(), self.time())?.encode_datetime(buf);
        Ok(IsNull::No)
    }
}

impl<'r> Decode<'r> for PrimitiveDateTime {
    fn decode(value: ValueRef<'r>) -> Result<Self, BoxDynError> {
        primitive(&DateTimeParts::decode(&value)?)
    }
}

// ---- UtcDateTime, OffsetDateTime: instants
//
// DATETIME and TIMESTAMP values travel as wall times in the session `time_zone`; the connection
// converts them from and to UTC (see `TiConnection::reload_time_zone`). A decoded
// `OffsetDateTime` carries the session's offset at that instant.

macro_rules! instant {
    ($ty:ty, |$this:ident| $to_utc:expr, |$utc:ident, $offset:ident| $decode:expr) => {
        impl Type for $ty {
            fn type_info() -> TypeInfo {
                TypeInfo::new(ColumnType::Timestamp)
            }

            fn compatible(ty: &TypeInfo) -> bool {
                is_datetime(ty)
            }
        }

        impl Encode for $ty {
            fn encode(&self, buf: &mut Vec<u8>) -> Result<IsNull, BoxDynError> {
                let $this = *self;
                let utc: UtcDateTime = $to_utc;
                datetime_parts(utc.date(), utc.time())?.encode_datetime(buf);
                Ok(IsNull::No)
            }

            fn produces(&self) -> TypeInfo {
                instant_param()
            }
        }

        impl<'r> Decode<'r> for $ty {
            fn decode(value: ValueRef<'r>) -> Result<Self, BoxDynError> {
                let (parts, $offset) = decode_instant(&value)?;
                let $utc = primitive(&parts)?.as_utc();
                Ok($decode)
            }
        }
    };
}

instant!(UtcDateTime, |this| this, |utc, _offset| utc);
instant!(OffsetDateTime, |this| this.to_utc(), |utc, offset| utc
    .to_offset(UtcOffset::from_whole_seconds(offset).map_err(|_| "invalid offset")?));

// ---- Time (00:00..24:00) / Duration (any TIME, which may be negative or exceed 24h)

impl Type for Time {
    fn type_info() -> TypeInfo {
        TypeInfo::new(ColumnType::Time)
    }
}

impl Encode for Time {
    fn encode(&self, buf: &mut Vec<u8>) -> Result<IsNull, BoxDynError> {
        let (h, m, s, us) = self.as_hms_micro();
        let micros = ((h as i128 * 60 + m as i128) * 60 + s as i128) * 1_000_000 + us as i128;
        TimeParts::from_micros(micros)?.encode(buf);
        Ok(IsNull::No)
    }
}

impl<'r> Decode<'r> for Time {
    fn decode(value: ValueRef<'r>) -> Result<Self, BoxDynError> {
        let d = duration(&value)?;
        if d.is_negative() || d >= Duration::DAY {
            return Err(format!("TIME value {d} is outside 00:00:00..24:00:00; decode as time::Duration").into());
        }
        // `Time + Duration` wraps around midnight; `d` is within a day here.
        Ok(Time::MIDNIGHT + d)
    }
}

impl Type for Duration {
    fn type_info() -> TypeInfo {
        TypeInfo::new(ColumnType::Time)
    }
}

impl Encode for Duration {
    fn encode(&self, buf: &mut Vec<u8>) -> Result<IsNull, BoxDynError> {
        TimeParts::from_micros(self.whole_microseconds())?.encode(buf);
        Ok(IsNull::No)
    }
}

impl<'r> Decode<'r> for Duration {
    fn decode(value: ValueRef<'r>) -> Result<Self, BoxDynError> {
        duration(&value)
    }
}
