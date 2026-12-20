//! Shared helpers for turning SQL column values into JSON without losing them.

use serde_json::Value;

/// The error for a column whose (non-null) value cannot be read. A value that
/// cannot be decoded must stop the read: passing it on as `null` would
/// overwrite good data at the destination while the run reports success.
pub(crate) fn unreadable_column(
    column: &str,
    type_name: &str,
    error: impl std::fmt::Display,
) -> crate::Error {
    crate::Error::ConnectorError(format!(
        "cannot read column \"{column}\" of type {type_name}: {error}"
    ))
}

/// Convert the text form of an exact decimal to JSON: a number when a JSON
/// number holds every digit, otherwise the text itself, so it is never rounded.
pub(crate) fn decimal_to_json(text: &str) -> Value {
    if let Ok(i) = text.parse::<i64>() {
        return Value::from(i);
    }
    if let Ok(u) = text.parse::<u64>() {
        return Value::from(u);
    }
    match text.parse::<f64>() {
        // `{}` prints the shortest decimal that reads back as the same f64,
        // and never uses an exponent.
        Ok(f) if f.is_finite() && canonical(&format!("{f}")) == canonical(text) => Value::from(f),
        _ => Value::from(text),
    }
}

/// Drop the zeros that don't change a plain decimal's value.
fn canonical(text: &str) -> String {
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    if whole.is_empty() && fraction.is_empty() {
        return "0".to_string();
    }
    format!("{sign}{whole}.{fraction}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decimals_that_fit_become_numbers() {
        assert_eq!(decimal_to_json("42"), json!(42));
        assert_eq!(decimal_to_json("1234.50"), json!(1234.5));
        assert_eq!(decimal_to_json("-0.10"), json!(-0.1));
        assert_eq!(decimal_to_json("0.00"), json!(0.0));
        assert_eq!(decimal_to_json("100.00"), json!(100.0));
        assert_eq!(
            decimal_to_json("18446744073709551615"),
            json!(18446744073709551615u64)
        );
    }

    #[test]
    fn decimals_that_would_be_rounded_stay_text() {
        for text in [
            "12345678901234567890.123456789",
            "0.12345678901234567890",
            "99999999999999999999999",
            "NaN",
            "Infinity",
        ] {
            assert_eq!(decimal_to_json(text), json!(text));
        }
    }
}
