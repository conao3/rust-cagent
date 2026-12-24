//! Five-field cron expressions. `proofs/Cagent/Cron.lean` models this parser and matcher.

const MINUTE: (u32, u32) = (0, 59);
const HOUR: (u32, u32) = (0, 23);
const DAY: (u32, u32) = (1, 31);
const MONTH: (u32, u32) = (1, 12);
/// Both 0 and 7 mean Sunday.
const WEEKDAY: (u32, u32) = (0, 7);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CronTime {
    pub minute: u32,
    pub hour: u32,
    pub day: u32,
    pub month: u32,
    /// Days since Sunday.
    pub weekday: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Field {
    /// Bit `n` is set when the field selects the value `n`.
    values: u64,
    /// The field starts with `*`.
    wildcard: bool,
}

impl Field {
    fn contains(self, value: u32) -> bool {
        self.values >> value & 1 == 1
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpression {
    minute: Field,
    hour: Field,
    day: Field,
    month: Field,
    weekday: Field,
}

fn parse_number(text: &str) -> Option<u32> {
    if text.is_empty() || text.len() > 4 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Parses `*`, `a`, or `a-b`, where `*` and `a-b` accept a `/step` suffix.
fn parse_item(item: &str, (min, max): (u32, u32)) -> Option<u64> {
    let (range, step) = match item.split_once('/') {
        Some((range, step)) => (range, Some(parse_number(step)?)),
        None => (item, None),
    };
    let (low, high) = if range == "*" {
        (min, max)
    } else if let Some((low, high)) = range.split_once('-') {
        (parse_number(low)?, parse_number(high)?)
    } else if step.is_none() {
        let value = parse_number(range)?;
        (value, value)
    } else {
        return None;
    };
    let step = step.unwrap_or(1);
    if step == 0 || low < min || high > max || low > high {
        return None;
    }
    Some(
        (low..=high)
            .step_by(step as usize)
            .fold(0, |values, value| values | 1 << value),
    )
}

fn parse_field(name: &str, text: &str, range: (u32, u32)) -> Result<Field, String> {
    let mut values = 0;
    for item in text.split(',') {
        values |= parse_item(item, range).ok_or_else(|| {
            format!(
                "{name} field {text:?} must be a comma-separated list of `*`, `a`, `a-b`, `*/step`, or `a-b/step` within {}-{}",
                range.0, range.1
            )
        })?;
    }
    Ok(Field {
        values,
        wildcard: text.starts_with('*'),
    })
}

impl CronExpression {
    pub fn parse(text: &str) -> Result<Self, String> {
        let fields: Vec<&str> = text.split_ascii_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err(format!(
                "expected 5 fields (minute hour day-of-month month day-of-week), found {}",
                fields.len()
            ));
        };
        Ok(Self {
            minute: parse_field("minute", minute, MINUTE)?,
            hour: parse_field("hour", hour, HOUR)?,
            day: parse_field("day-of-month", day, DAY)?,
            month: parse_field("month", month, MONTH)?,
            weekday: parse_field("day-of-week", weekday, WEEKDAY)?,
        })
    }

    /// When neither day field starts with `*`, a day matching either of them is selected.
    pub fn matches(&self, time: &CronTime) -> bool {
        let day = self.day.contains(time.day);
        let weekday = self.weekday.contains(time.weekday)
            || (time.weekday == 0 && self.weekday.contains(WEEKDAY.1));
        let date = if self.day.wildcard || self.weekday.wildcard {
            day && weekday
        } else {
            day || weekday
        };
        self.minute.contains(time.minute)
            && self.hour.contains(time.hour)
            && self.month.contains(time.month)
            && date
    }
}

#[cfg(test)]
impl CronExpression {
    /// Selected values and wildcard flag of each field, for comparison with the Lean model.
    pub fn describe(&self) -> [(Vec<u32>, bool); 5] {
        [self.minute, self.hour, self.day, self.month, self.weekday].map(|field| {
            let values = (0..u64::BITS).filter(|value| field.contains(*value));
            (values.collect(), field.wildcard)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(expression: &str, time: (u32, u32, u32, u32, u32)) -> bool {
        let (minute, hour, day, month, weekday) = time;
        CronExpression::parse(expression)
            .expect(expression)
            .matches(&CronTime {
                minute,
                hour,
                day,
                month,
                weekday,
            })
    }

    #[test]
    fn matches_lists_ranges_and_steps() {
        assert!(matches("* * * * *", (59, 23, 31, 12, 6)));
        assert!(matches("*/5 9-17 * * 1-5", (55, 17, 1, 1, 5)));
        assert!(!matches("*/5 9-17 * * 1-5", (56, 17, 1, 1, 5)));
        assert!(!matches("*/5 9-17 * * 1-5", (55, 18, 1, 1, 5)));
        assert!(!matches("*/5 9-17 * * 1-5", (55, 17, 1, 1, 6)));
        assert!(matches("1,10-20/5 * * * *", (15, 0, 1, 1, 0)));
        assert!(!matches("1,10-20/5 * * * *", (16, 0, 1, 1, 0)));
        assert!(matches("0 0 1 */3 *", (0, 0, 1, 4, 0)));
    }

    #[test]
    fn restricted_day_fields_are_alternatives() {
        assert!(matches("0 0 13 * 5", (0, 0, 13, 1, 1)));
        assert!(matches("0 0 13 * 5", (0, 0, 2, 1, 5)));
        assert!(!matches("0 0 13 * 5", (0, 0, 2, 1, 1)));
        assert!(!matches("0 0 */2 * 5", (0, 0, 2, 1, 5)));
        assert!(matches("0 0 */2 * 5", (0, 0, 3, 1, 5)));
    }

    #[test]
    fn sunday_is_zero_or_seven() {
        for expression in ["0 0 * * 0", "0 0 * * 7", "0 0 * * 5-7"] {
            assert!(matches(expression, (0, 0, 1, 1, 0)), "{expression}");
            assert!(!matches(expression, (0, 0, 1, 1, 1)), "{expression}");
        }
    }

    #[test]
    fn rejects_malformed_expressions() {
        for expression in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "5-1 * * * *",
            "*/0 * * * *",
            "5/10 * * * *",
            "1, * * * *",
            "+1 * * * *",
            "-1 * * * *",
            "** * * * *",
            "* * * JAN *",
            "00000 * * * *",
        ] {
            assert!(
                CronExpression::parse(expression).is_err(),
                "must reject {expression:?}"
            );
        }
    }
}
