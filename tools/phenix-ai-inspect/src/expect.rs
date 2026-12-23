//! Expectations: a path into the state with a value or a rule.
//! The Canvas scenario files use the same rules.
use serde_json::{Map, Value};

const RULES: [&str; 4] = ["at_least", "at_most", "contains", "not"];

fn at<'a>(state: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(state, |value, part| match value {
        Value::Array(items) => {
            let index: isize = part.parse().ok()?;
            let index = if index < 0 {
                items.len().checked_add_signed(index)?
            } else {
                index as usize
            };
            items.get(index)
        }
        _ => value.get(part),
    })
}

fn holds(actual: &Value, wanted: &Value) -> Result<bool, String> {
    let rules = match wanted.as_object() {
        Some(rules) if rules.keys().any(|key| RULES.contains(&key.as_str())) => rules,
        _ => return Ok(actual == wanted),
    };
    let mut ok = true;
    for (rule, value) in rules {
        ok &= match rule.as_str() {
            "at_least" => actual.as_f64().zip(value.as_f64()).is_some_and(|(a, b)| a >= b),
            "at_most" => actual.as_f64().zip(value.as_f64()).is_some_and(|(a, b)| a <= b),
            "contains" => match actual {
                Value::Array(items) => items.contains(value),
                Value::String(text) => value.as_str().is_some_and(|part| text.contains(part)),
                _ => false,
            },
            "not" => !holds(actual, value)?,
            _ => return Err(format!("unknown rule `{rule}`; use {}", RULES.join(", "))),
        };
    }
    Ok(ok)
}

/// Every expectation that does not hold, in one message.
pub fn unmet(state: &Value, expected: &Map<String, Value>) -> Result<(), String> {
    if expected.is_empty() {
        return Err("`expect` needs at least one path".into());
    }
    let mut problems = Vec::new();
    for (path, wanted) in expected {
        // A misspelled path must not satisfy `not`.
        let Some(actual) = at(state, path) else {
            problems.push(format!("there is no `{path}`"));
            continue;
        };
        if !holds(actual, wanted)? {
            problems.push(format!("{path} is {actual}, expected {wanted}"));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(expected: Value) -> Result<(), String> {
        let state = json!({"answer": "fake: abab", "turns": 2, "error": null, "tools": [{"status": "failed"}, {"status": "completed"}]});
        unmet(&state, expected.as_object().unwrap())
    }

    #[test]
    fn values_and_rules() {
        for met in [
            json!({"turns": 2, "error": null}),
            json!({"turns": {"at_least": 2, "at_most": 2}}),
            json!({"answer": {"contains": "abab", "not": "abab"}}),
            json!({"tools.-1.status": "completed", "tools.0.status": {"not": "completed"}}),
            json!({"answer": {"not": {"contains": "secret"}}}),
        ] {
            check(met.clone()).unwrap_or_else(|error| panic!("{met}: {error}"));
        }
        for unmet in [
            json!({"turns": 3}),
            json!({"answer": {"at_least": 1}}),
            json!({"turns": {"contains": "2"}}),
            json!({"turns": {"at_least": 1, "atmost": 5}}),
        ] {
            assert!(check(unmet.clone()).is_err(), "{unmet}");
        }
    }

    #[test]
    fn nothing_passes_by_mistake() {
        assert!(check(json!({})).is_err());
        assert!(check(json!({"anwser": {"not": "x"}})).is_err());
        assert!(check(json!({"tools.7.status": {"not": "failed"}})).is_err());
    }
}
