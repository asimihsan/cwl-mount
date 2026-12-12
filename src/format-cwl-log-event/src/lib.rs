use jiff::Timestamp;
use pest::Parser;

include!(concat!(env!("OUT_DIR"), "/format_cwl_log_event_parser.rs"));

#[derive(thiserror::Error, Debug)]
pub enum FormatCwlLogEventError {
    #[error(transparent)]
    CompileError(#[from] pest::error::Error<Rule>),

    #[error(
        "unknown format variable '{0}', choose one from 'log_group_name', 'event_id', 'ingestion_time', 'log_stream_name', 'message', 'timestamp'"
    )]
    UnknownFormatVariable(String),

    #[error("unknown format error")]
    Unknown,
}

/// Format an instant as RFC 3339 in UTC with exactly three fractional digits and a `Z` suffix, e.g.
/// `2026-12-12T10:11:12.340Z`. Sub-millisecond digits are truncated (towards the past, also before the
/// epoch), never rounded. jiff's own `Display` is not used because it drops trailing zeros.
fn format_timestamp(time: Timestamp) -> String {
    time.strftime("%Y-%m-%dT%H:%M:%S.%3fZ").to_string()
}

#[derive(Clone, Debug)]
pub struct FilteredLogEvent {
    pub log_group_name: String,
    pub event_id: String,
    pub ingestion_time: Timestamp,
    pub log_stream_name: String,
    pub message: String,
    pub timestamp: Timestamp,

    ingestion_time_rfc3339: String,
    timestamp_rfc3339: String,
}

impl FilteredLogEvent {
    pub fn new(
        log_group_name: impl Into<String>,
        event_id: impl Into<String>,
        ingestion_time: Timestamp,
        log_stream_name: impl Into<String>,
        message: impl Into<String>,
        timestamp: Timestamp,
    ) -> Self {
        Self {
            log_group_name: log_group_name.into(),
            event_id: event_id.into(),
            ingestion_time,
            ingestion_time_rfc3339: format_timestamp(ingestion_time),
            log_stream_name: log_stream_name.into(),
            message: message.into(),
            timestamp,
            timestamp_rfc3339: format_timestamp(timestamp),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Hash, Eq)]
enum FilteredLogEventVariable {
    LogGroupName,
    EventId,
    IngestionTime,
    LogStreamName,
    Message,
    Timestamp,
}

impl TryFrom<&str> for FilteredLogEventVariable {
    type Error = FormatCwlLogEventError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "log_group_name" => Ok(FilteredLogEventVariable::LogGroupName),
            "event_id" => Ok(FilteredLogEventVariable::EventId),
            "ingestion_time" => Ok(FilteredLogEventVariable::IngestionTime),
            "log_stream_name" => Ok(FilteredLogEventVariable::LogStreamName),
            "message" => Ok(FilteredLogEventVariable::Message),
            "timestamp" => Ok(FilteredLogEventVariable::Timestamp),
            _ => Err(FormatCwlLogEventError::UnknownFormatVariable(String::from(value))),
        }
    }
}

#[derive(PartialEq, Hash, Clone, Debug, Eq)]
enum FormatValue<T> {
    EscapedDelimeter,
    Variable(T),
    Literal(String),
}

#[derive(Clone, Debug, PartialEq, Hash, Eq)]
pub struct LogFormatter {
    instructions: Vec<FormatValue<FilteredLogEventVariable>>,
}

impl LogFormatter {
    pub fn new(format: impl AsRef<str>) -> Result<LogFormatter, FormatCwlLogEventError> {
        let parser = FormatCwlLogEventParser::parse(Rule::format, format.as_ref())?;
        let mut instructions = vec![];
        for pair in parser.into_iter() {
            match pair.as_rule() {
                Rule::escaped_delimiter => {
                    let value = FormatValue::EscapedDelimeter;
                    instructions.push(value);
                }
                Rule::variable => {
                    let identifier = pair.into_inner().next().unwrap().as_str();
                    let variable = identifier.try_into()?;
                    let value = FormatValue::Variable(variable);
                    instructions.push(value);
                }
                Rule::literal => {
                    let value = FormatValue::Literal(String::from(pair.as_str()));
                    instructions.push(value)
                }
                Rule::EOI => {}
                _ => unreachable!(),
            }
        }

        Ok(Self { instructions })
    }

    pub fn format(&self, event: FilteredLogEvent) -> String {
        let mut output = String::with_capacity(128);
        for instruction in self.instructions.iter() {
            output.push_str(match instruction {
                FormatValue::EscapedDelimeter => "$",
                FormatValue::Variable(identifier) => match identifier {
                    FilteredLogEventVariable::LogGroupName => &event.log_group_name,
                    FilteredLogEventVariable::EventId => &event.event_id,
                    FilteredLogEventVariable::IngestionTime => &event.ingestion_time_rfc3339,
                    FilteredLogEventVariable::LogStreamName => &event.log_stream_name,
                    FilteredLogEventVariable::Message => &event.message,
                    FilteredLogEventVariable::Timestamp => &event.timestamp_rfc3339,
                },
                FormatValue::Literal(value) => value,
            });
        }
        output
    }
}

pub fn clap_validate_output_format<T: Into<String>>(output_format: T) -> Result<(), String> {
    let output_format = output_format.into();
    match LogFormatter::new(output_format.clone()) {
        Ok(_) => Ok(()),
        Err(err) => Err(format!("\n{}", err)),
    }
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use jiff::civil::DateTime;
    use jiff::civil::date;
    use jiff::tz::Offset;

    use crate::FilteredLogEvent;
    use crate::LogFormatter;
    use crate::format_timestamp;

    fn at(datetime: DateTime) -> Timestamp {
        Offset::UTC.to_timestamp(datetime).unwrap()
    }

    fn get_test_event_1() -> FilteredLogEvent {
        FilteredLogEvent::new(
            "/aws/logs/log-group",
            "event-id",
            at(date(2014, 7, 8).at(9, 10, 11, 123456789)),
            "log-stream-name",
            "message",
            at(date(2014, 7, 8).at(9, 10, 10, 789101234)),
        )
    }

    #[test]
    fn default_format_passes() {
        let formatter =
            LogFormatter::new("[${log_stream_name}] ${message}").expect("default format should pass");
        let actual_output = formatter.format(get_test_event_1());
        assert_eq!("[log-stream-name] message", actual_output);
    }

    #[test]
    fn default_format_without_braces_passes() {
        let formatter = LogFormatter::new("[$log_stream_name] $message")
            .expect("default format without braces should pass");
        let actual_output = formatter.format(get_test_event_1());
        assert_eq!("[log-stream-name] message", actual_output);
    }

    #[test]
    fn timestamp_format_passes() {
        let formatter = LogFormatter::new("$timestamp - $message").expect("timestamp format should pass");
        let actual_output = formatter.format(get_test_event_1());
        assert_eq!("2014-07-08T09:10:10.789Z - message", actual_output);
    }

    #[test]
    fn just_escaped_delimiter_passes() {
        let formatter = LogFormatter::new("$$").expect("escaped delimiter should pass");
        let actual_output = formatter.format(get_test_event_1());
        assert_eq!("$", actual_output);
    }

    #[test]
    fn just_delimiter_fails() {
        let formatter = LogFormatter::new("$");
        assert!(formatter.is_err());
    }

    #[test]
    fn timestamp_has_exactly_three_fraction_digits_and_a_z() {
        let cases: [(Timestamp, &str); 9] = [
            (
                at(date(2026, 12, 12).at(10, 11, 12, 0)),
                "2026-12-12T10:11:12.000Z",
            ),
            (
                at(date(2026, 12, 12).at(10, 11, 12, 340_000_000)),
                "2026-12-12T10:11:12.340Z",
            ),
            (
                at(date(2026, 12, 12).at(10, 11, 12, 1_000_000)),
                "2026-12-12T10:11:12.001Z",
            ),
            (
                at(date(2026, 12, 12).at(10, 11, 12, 999_000_000)),
                "2026-12-12T10:11:12.999Z",
            ),
            (Timestamp::UNIX_EPOCH, "1970-01-01T00:00:00.000Z"),
            // One millisecond before the epoch.
            (
                Timestamp::from_millisecond(-1).unwrap(),
                "1969-12-31T23:59:59.999Z",
            ),
            (
                Timestamp::from_millisecond(-86_400_000).unwrap(),
                "1969-12-31T00:00:00.000Z",
            ),
            (
                at(date(2000, 2, 29).at(23, 59, 59, 5_000_000)),
                "2000-02-29T23:59:59.005Z",
            ),
            (at(date(1, 1, 1).at(0, 0, 0, 0)), "0001-01-01T00:00:00.000Z"),
        ];
        for (time, expected) in cases {
            assert_eq!(format_timestamp(time), expected);
        }
    }

    #[test]
    fn timestamp_at_the_maximum_instant_is_year_9999() {
        // The last instant jiff can represent is 9999-12-30T22:00:00.999999999Z; 9999-12-31 is out of range.
        assert_eq!(format_timestamp(Timestamp::MAX), "9999-12-30T22:00:00.999Z");
        assert_eq!(
            format_timestamp(at(date(9999, 12, 30).at(22, 0, 0, 0))),
            "9999-12-30T22:00:00.000Z"
        );
        assert!(
            Offset::UTC
                .to_timestamp(date(9999, 12, 31).at(23, 59, 59, 999_000_000))
                .is_err()
        );
    }

    #[test]
    fn timestamp_sub_millisecond_digits_are_truncated_not_rounded() {
        let at_nanos = |nanos: i32| format_timestamp(Timestamp::new(1, nanos).unwrap());
        assert_eq!(at_nanos(0), "1970-01-01T00:00:01.000Z");
        assert_eq!(at_nanos(999_999), "1970-01-01T00:00:01.000Z");
        assert_eq!(at_nanos(1_000_000), "1970-01-01T00:00:01.001Z");
        assert_eq!(at_nanos(340_999_999), "1970-01-01T00:00:01.340Z");
        assert_eq!(at_nanos(999_999_999), "1970-01-01T00:00:01.999Z");
        // Before the epoch the fraction counts forward from the whole second below, so
        // -0.0000005 s is 23:59:59.999 (floor), not 00:00:00.000 (rounding).
        let before = format_timestamp(Timestamp::new(0, -500).unwrap());
        assert_eq!(before, "1969-12-31T23:59:59.999Z");
        // The MAX nanoseconds are truncated too.
        assert_eq!(format_timestamp(Timestamp::MAX), "9999-12-30T22:00:00.999Z");
        assert_eq!(format_timestamp(Timestamp::MIN), "-9999-01-02T01:59:59.000Z");
    }

    #[test]
    fn ingestion_time_and_timestamp_variables_use_the_fixed_format() {
        let event = FilteredLogEvent::new(
            "g",
            "e",
            at(date(2026, 12, 12).at(10, 11, 12, 0)),
            "s",
            "m",
            at(date(2026, 12, 12).at(10, 11, 12, 340_000_000)),
        );
        let formatter = LogFormatter::new("${timestamp}|${ingestion_time}").unwrap();
        assert_eq!(
            formatter.format(event),
            "2026-12-12T10:11:12.340Z|2026-12-12T10:11:12.000Z"
        );
    }
}
